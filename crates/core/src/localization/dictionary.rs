//! Looking up what the game's texts are called in the other language.

use super::advanced::{class_ids, class_of, read_entries};
use anyhow::Result;
use std::collections::{HashMap, HashSet};

/// What some of the game's keys say in both languages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Every key that says just this, in the game's order.
    pub keys: Vec<String>,
    /// `None`: only the translation has it.
    pub english: Option<String>,
    /// `None`: not translated.
    pub translated: Option<String>,
    /// The ids of its keys' classes in the localization by class, those of
    /// names first.
    pub classes: Vec<&'static str>,
}

/// Classes that are mostly names: what one looks up in a dictionary.
const NAMES: [&str; 3] = ["vehicle", "thing", "location"];

/// Which texts are searched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Side {
    #[default]
    Any,
    English,
    Translated,
    Key,
}

struct Folded {
    english: String,
    translated: String,
    keys: String,
}

pub struct Dictionary {
    entries: Vec<Entry>,
    folded: Vec<Folded>,
    by_key: HashMap<String, usize>,
}

impl Dictionary {
    /// From the game's English global.ini, if there is one, and a translation.
    pub fn new(english: Option<&str>, translated: &str) -> Result<Self> {
        let (english_keys, english) = read_entries(english.unwrap_or_default());
        let (translated_keys, translated) = read_entries(translated);
        let only_translated = translated_keys.into_iter().filter(|key| !english.contains_key(key));
        let mut entries: Vec<Entry> = Vec::new();
        let mut same: HashMap<(Option<&str>, Option<&str>), usize> = HashMap::new();
        let mut by_key = HashMap::new();
        for key in english_keys.into_iter().chain(only_translated) {
            let (from, to) = (english.get(&key).map(String::as_str), translated.get(&key).map(String::as_str));
            let class = class_of(&key)?;
            let at = *same.entry((from, to)).or_insert_with(|| {
                let owned = |text: Option<&str>| text.map(str::to_owned);
                entries.push(Entry {
                    keys: Vec::new(),
                    english: owned(from),
                    translated: owned(to),
                    classes: Vec::new(),
                });
                entries.len() - 1
            });
            by_key.insert(key.to_lowercase(), at);
            entries[at].keys.push(key);
            if !entries[at].classes.contains(&class) {
                entries[at].classes.push(class);
            }
        }
        entries.iter_mut().for_each(|entry| entry.classes.sort_by_key(|class| !NAMES.contains(class)));
        let fold_text = |text: &Option<String>| text.as_deref().map(fold).unwrap_or_default();
        let fold_entry = |entry: &Entry| Folded {
            english: fold_text(&entry.english),
            translated: fold_text(&entry.translated),
            // Keys apart, so that nothing is found across two.
            keys: entry.keys.iter().map(|key| fold(key)).collect::<Vec<_>>().join("\n"),
        };
        let folded = entries.iter().map(fold_entry).collect();
        Ok(Self { entries, folded, by_key })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The classes there are, in their own order, and how many entries each has.
    pub fn classes(&self) -> Result<Vec<(&'static str, usize)>> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        self.entries.iter().flat_map(|entry| &entry.classes).for_each(|class| *counts.entry(class).or_default() += 1);
        Ok(class_ids()?.filter_map(|id| Some((id, *counts.get(id)?))).collect())
    }

    /// What has `query` in it, the closest first: all of it, then at the start,
    /// then anywhere, then its words apart; of these names first, and short texts
    /// before long ones. Case, spaces and punctuation don't matter. Without
    /// classes, in all of them.
    pub fn search(&self, query: &str, side: Side, classes: &[String]) -> Vec<&Entry> {
        let whole = fold(query);
        if whole.is_empty() {
            return Vec::new();
        }
        let words: Vec<String> = query.split_whitespace().map(fold).filter(|word| !word.is_empty()).collect();
        let rank = |folded: &Folded| -> Option<(u8, usize)> {
            let in_text = |text: &str| {
                let found = text.find(&whole)?;
                let rank = if text.len() == whole.len() { 0 } else { 1 + u8::from(found > 0) };
                Some((rank, text.chars().count()))
            };
            let in_keys = || folded.keys.contains(&whole).then(|| (3, folded.keys.lines().next().map_or(0, str::len)));
            let whole = match side {
                Side::English => in_text(&folded.english),
                Side::Translated => in_text(&folded.translated),
                Side::Key => in_keys(),
                Side::Any => {
                    in_text(&folded.english).into_iter().chain(in_text(&folded.translated)).min().or_else(in_keys)
                }
            };
            let apart = || {
                let texts: &[&str] = match side {
                    Side::Any => &[&folded.english, &folded.translated, &folded.keys],
                    Side::English => &[&folded.english],
                    Side::Translated => &[&folded.translated],
                    Side::Key => &[&folded.keys],
                };
                let all = words.len() > 1 && words.iter().all(|word| texts.iter().any(|text| text.contains(word)));
                all.then(|| (4, folded.english.chars().count().max(folded.translated.chars().count())))
            };
            whole.or_else(apart)
        };
        let of_class =
            |entry: &Entry| classes.is_empty() || classes.iter().any(|class| entry.classes.contains(&&**class));
        let entries = self.entries.iter().zip(&self.folded).filter(|(entry, _)| of_class(entry));
        let mut found: Vec<_> = entries.filter_map(|(entry, folded)| Some((rank(folded)?, entry))).collect();
        found.sort_by_key(|((rank, length), entry)| {
            let is_name = entry.classes.first().is_some_and(|class| NAMES.contains(class));
            (*rank, !is_name, *length)
        });
        found.into_iter().map(|(_, entry)| entry).collect()
    }

    pub fn by_key(&self, key: &str) -> Option<&Entry> {
        Some(&self.entries[*self.by_key.get(&key.to_lowercase())?])
    }

    /// For each text the entries that say just this, in either language.
    pub fn exact(&self, texts: &[String]) -> Vec<Vec<&Entry>> {
        let wanted: Vec<String> = texts.iter().map(|text| fold(text)).collect();
        let any: HashSet<&str> = wanted.iter().map(String::as_str).filter(|text| !text.is_empty()).collect();
        let mut found: HashMap<&str, Vec<&Entry>> = HashMap::new();
        for (entry, folded) in self.entries.iter().zip(&self.folded) {
            let (english, translated) = (folded.english.as_str(), folded.translated.as_str());
            for text in [Some(english), (english != translated).then_some(translated)].into_iter().flatten() {
                if any.contains(text) {
                    found.entry(text).or_default().push(entry);
                }
            }
        }
        wanted.iter().map(|text| found.get(text.as_str()).cloned().unwrap_or_default()).collect()
    }
}

/// Letters and digits only, in lower case and half width; without the game's
/// `<EM4>` and `\n`.
fn fold(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("\\n").or_else(|| after_tag(rest)) {
            rest = after;
            continue;
        }
        rest = &rest[c.len_utf8()..];
        let half = match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            c => c,
        };
        folded.extend(half.to_lowercase().filter(|c| c.is_alphanumeric()));
    }
    folded
}

/// What follows `<EM4>` or `</EM4>`.
fn after_tag(text: &str) -> Option<&str> {
    let (name, after) = text.strip_prefix('<')?.split_once('>')?;
    let name = name.strip_prefix('/').unwrap_or(name);
    (!name.is_empty() && name.len() <= 8 && name.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGLISH: &str = "vehicle_NameAEGS_Gladius=Aegis Gladius\nvehicle_NameAEGS_Gladius_short=Gladius\n\
        item_Namebehr_rifle_ballistic_01=P4-AR Rifle\nitem_Nameblack=P4-AR Rifle\n\
        item_Desc=<EM4>Made</EM4> by Behring.\\nThe Gladius carries it.\nStanton1=Hurston\nnew=Not yet\n";
    const CHINESE: &str = "vehicle_NameAEGS_Gladius=圣盾 短剑\nvehicle_NameAEGS_Gladius_short=短剑\n\
        item_Namebehr_rifle_ballistic_01=P4-AR 步枪\nitem_Nameblack=P4-AR 步枪\n\
        item_Desc=由贝林制造。\\n短剑带着它。\nStanton1=赫斯顿\nonly=仅译文\n";

    fn first(dictionary: &Dictionary, query: &str) -> Option<String> {
        let found = dictionary.search(query, Side::Any, &[]);
        found.first().and_then(|entry| entry.keys.first().cloned())
    }

    #[test]
    fn finds_either_language_closest_first() {
        let dictionary = Dictionary::new(Some(ENGLISH), CHINESE).unwrap();
        for query in ["gladius", "短剑"] {
            let found = dictionary.search(query, Side::Any, &[]);
            let keys: Vec<&str> = found.iter().map(|entry| entry.keys[0].as_str()).collect();
            assert_eq!(keys, ["vehicle_NameAEGS_Gladius_short", "vehicle_NameAEGS_Gladius", "item_Desc"], "{query}");
        }
        // However it is written on some page.
        for query in ["圣盾短剑", "圣盾·短剑", "AEGIS  gladius", "Ａｅｇｉｓ", "gladius aegis", "圣盾 gladius"]
        {
            assert_eq!(first(&dictionary, query).as_deref(), Some("vehicle_NameAEGS_Gladius"), "{query}");
        }
        assert_eq!(first(&dictionary, "em4"), None);
        assert_eq!(first(&dictionary, " -·"), None);
    }

    #[test]
    fn same_texts_are_one_entry() {
        let dictionary = Dictionary::new(Some(ENGLISH), CHINESE).unwrap();
        let found = dictionary.search("p4ar", Side::Any, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].keys, ["item_Namebehr_rifle_ballistic_01", "item_Nameblack"]);
        assert_eq!(dictionary.by_key("ITEM_NAMEBLACK"), Some(found[0]));
    }

    #[test]
    fn sides_and_classes_narrow_it() {
        let dictionary = Dictionary::new(Some(ENGLISH), CHINESE).unwrap();
        let count = |query, side, classes: &[String]| dictionary.search(query, side, classes).len();
        assert_eq!((count("gladius", Side::English, &[]), count("gladius", Side::Translated, &[])), (3, 0));
        assert_eq!((count("stanton1", Side::Key, &[]), count("stanton1", Side::English, &[])), (1, 0));
        let class = dictionary.by_key("Stanton1").unwrap().classes[0].to_owned();
        assert_eq!(
            (count("hurston", Side::Any, std::slice::from_ref(&class)), count("gladius", Side::Any, &[class])),
            (1, 0)
        );
        assert_eq!(dictionary.classes().unwrap().iter().map(|(_, count)| count).sum::<usize>(), dictionary.len());
    }

    #[test]
    fn names_come_before_other_texts() {
        let text = "Event_GLADIUS=Gladius\nvehicle_NameGladius=Gladius\nEvent_X=Arrow\nvehicle_NameX=ARROW\n";
        let dictionary = Dictionary::new(Some(text), "").unwrap();
        let gladius = dictionary.by_key("event_gladius").unwrap();
        assert_eq!((gladius.keys.len(), gladius.classes[0], gladius.classes.len()), (2, "vehicle", 2));
        assert_eq!(dictionary.search("arrow", Side::Any, &[])[0].keys, ["vehicle_NameX"]);
    }

    #[test]
    fn exact_texts_and_missing_ones() {
        let dictionary = Dictionary::new(Some(ENGLISH), CHINESE).unwrap();
        let found = dictionary.exact(&["hurston".into(), "短剑".into(), "Hurst".into(), "-".into()]);
        assert_eq!(found.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1, 0, 0]);
        assert_eq!(dictionary.by_key("new").unwrap().translated, None);
        assert_eq!(dictionary.by_key("only").unwrap().english, None);
        let without_game = Dictionary::new(None, CHINESE).unwrap();
        assert_eq!(without_game.by_key("Stanton1").unwrap().translated.as_deref(), Some("赫斯顿"));
    }
}
