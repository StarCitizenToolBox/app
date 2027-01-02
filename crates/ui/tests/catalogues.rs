//! Holds the languages against `zh-CN.json`, and that against the sources.

#![allow(clippy::unwrap_used)]

use sctoolbox_ui::i18n::{Catalogue, Text, catalogues, keys};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

type Texts = HashMap<String, Text>;

/// The texts by `group.name`.
fn texts(json: &str, locale: &str) -> Texts {
    let catalogue: Catalogue = serde_json::from_str(json).unwrap_or_else(|error| panic!("{locale}: {error}"));
    let groups = catalogue.texts.into_iter();
    groups
        .flat_map(|(group, texts)| texts.into_iter().map(move |(name, text)| (format!("{group}.{name}"), text)))
        .collect()
}

fn values(text: &str) -> BTreeSet<&str> {
    text.split('{').skip(1).filter_map(|rest| Some(rest.split_once('}')?.0)).collect()
}

/// What is wrong with a translation of `source`.
fn fault(source: &Text, text: &Text) -> Option<&'static str> {
    match (source, text) {
        (Text::One(source), Text::One(text)) => (values(source) != values(text)).then_some("has other {values}"),
        (Text::One(_), Text::Plural(_)) => Some("has plural forms, but names no number"),
        // A language may do with one form for every number.
        (Text::Plural(source), Text::One(text)) => {
            (values(&source["other"]) != values(text)).then_some("has other {values}")
        }
        (Text::Plural(source), Text::Plural(forms)) => {
            // One form may do without the number: "one file".
            let allowed = values(&source["other"]);
            let fits = forms.values().all(|form| values(form).is_subset(&allowed));
            (!fits || !forms.contains_key("other")).then_some("has the wrong plural forms")
        }
    }
}

#[test]
fn every_language_fits() {
    let all: HashMap<&str, Texts> = catalogues().iter().map(|(locale, json)| (*locale, texts(json, locale))).collect();
    let source = &all["zh-CN"];
    assert_eq!(source.len(), keys().len());
    let mut problems = Vec::new();
    for (locale, texts) in &all {
        for (key, text) in texts {
            match source.get(key) {
                None => problems.push(format!("{locale}: {key} is not in zh-CN.json")),
                Some(source) => problems.extend(fault(source, text).map(|fault| format!("{locale}: {key} {fault}"))),
            }
        }
        let missing: Vec<_> = keys().iter().filter(|key| !texts.contains_key(**key)).collect();
        println!("{locale}: {} of {} texts, without {missing:?}", texts.len(), keys().len());
        if *locale == "en" && !missing.is_empty() {
            problems.push("en has to have every text".into());
        }
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

fn rust_files(folder: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

#[test]
fn every_text_is_used() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in fs::read_dir(crates).unwrap().flatten().filter(|entry| entry.path().join("src").is_dir()) {
        rust_files(&entry.path().join("src"), &mut files);
    }
    let mut used = BTreeSet::new();
    for file in files {
        let source = fs::read_to_string(file).unwrap();
        let word = |c: char| !(c.is_alphanumeric() || c == '_');
        for (at, _) in source.match_indices("t::").filter(|(at, _)| source[..*at].ends_with(word)) {
            let path = &source[at + 3..];
            let Some((group, rest)) = path.split_once("::") else { continue };
            used.insert(format!("{group}.{}", rest.split(word).next().unwrap()));
        }
    }
    let unused: Vec<_> = keys().iter().filter(|key| !used.contains(**key)).collect();
    assert!(unused.is_empty(), "{unused:?}");
}

/// Where a word is usual in the language but wrong for a game's players.
#[test]
fn words_to_avoid() {
    let texts = include_str!("../locales/zh-TW.json");
    assert!(!texts.contains("外掛"), "players in Taiwan call cheats so: 擴充功能");
    assert!(!texts.contains("漢化盒子"), "the program is called SC工具箱 there");
}
