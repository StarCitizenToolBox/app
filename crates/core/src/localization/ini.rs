//! What goes into the installed global.ini: the translation, and after it,
//! each on its own line under [`MARKER`], what was installed with it. The
//! old app reads and writes the same notes.

use super::status::Installed;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};

/// Every line of ours starts with this.
pub(super) const MARKER: &str = "_starcitizen_doctor_localization_";
const INPUT_METHOD: &str = "community_input_method_version=";
const ADVANCED: &str = "advanced=true";
const EXTENSION: &str = "extensions_";
const OLD_EXTENSIONS: &str = "extensions=";
const VERSION: &str = "version=";

/// A title this short gets an extension's text in front.
const SHORT_TITLE: usize = 10;

/// Lines added to the game's texts: blueprints, ore, prices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extension {
    pub file: String,
    pub version: String,
    /// `key=value` lines.
    pub text: String,
}

/// The community's way to type Chinese in the game's chat: a table of codes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct InputMethod {
    pub version: String,
    /// `code=character` lines.
    pub table: String,
}

/// A translation and what to install with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Content {
    pub text: String,
    /// The published name; `None` for the player's own file.
    pub version: Option<String>,
    /// Put together by class.
    pub advanced: bool,
    pub input_method: Option<InputMethod>,
    pub extensions: Vec<Extension>,
}

impl Content {
    /// The file the game reads.
    pub fn compose(&self) -> String {
        let mut text = String::from("\u{feff}");
        push_lines(&mut text, &with_extensions(&self.text, &self.extensions));
        if let Some(method) = &self.input_method {
            push_input_method(&mut text, method);
        }
        if self.advanced {
            text.push_str(&format!("{MARKER}{ADVANCED}\n"));
        }
        for Extension { file, version, .. } in &self.extensions {
            text.push_str(&format!("{MARKER}{EXTENSION}{file}={version}\n"));
        }
        let version = self.version.clone().map_or(Installed::Custom, Installed::Version);
        text.push_str(&format!("{MARKER}{VERSION}{}\n", version.note()));
        text
    }
}

fn push_lines(text: &mut String, lines: &str) {
    for line in lines.trim().lines() {
        text.push_str(line);
        text.push('\n');
    }
}

fn push_input_method(text: &mut String, method: &InputMethod) {
    text.push_str(&format!("{MARKER}{INPUT_METHOD}{}\n", method.version));
    push_lines(text, &method.table);
}

/// Adds each extension's text to the lines there are; others are dropped.
fn with_extensions(text: &str, extensions: &[Extension]) -> String {
    if extensions.is_empty() {
        return text.to_owned();
    }
    let mut added = HashMap::<&str, Vec<&str>>::new();
    for (key, value) in extensions.iter().flat_map(|e| e.text.lines()).filter_map(|line| line.split_once('=')) {
        added.entry(key.trim_start_matches('\u{feff}')).or_default().push(value);
    }
    let line = |line: &str| {
        let entry = line.split_once('=').and_then(|(key, value)| Some((key, value, added.get(key)?)));
        let Some((key, value, additions)) = entry else { return format!("{line}\n") };
        let title = key.to_lowercase().contains("_title");
        let mut value = value.to_owned();
        for addition in additions {
            let chinese = value.chars().filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c)).count();
            value = if title && chinese <= SHORT_TITLE {
                format!("{addition}{value}")
            } else {
                format!("{value}{addition}")
            };
        }
        format!("{key}={value}\n")
    };
    text.lines().map(line).collect()
}

/// The notes in an installed global.ini.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Notes<'a> {
    pub version: Option<&'a str>,
    pub advanced: bool,
    pub input_method: Option<&'a str>,
    /// By file; the version is unknown in the oldest form.
    pub extensions: BTreeMap<&'a str, Option<&'a str>>,
}

pub(super) fn read_notes(text: &str) -> Notes<'_> {
    let mut notes = Notes::default();
    for note in text.lines().filter_map(|line| line.trim().strip_prefix(MARKER)) {
        if let Some(version) = note.strip_prefix(VERSION) {
            notes.version = Some(version);
        } else if let Some(version) = note.strip_prefix(INPUT_METHOD) {
            notes.input_method = Some(version);
        } else if note == ADVANCED {
            notes.advanced = true;
        } else if let Some(files) = note.strip_prefix(OLD_EXTENSIONS) {
            notes.extensions.extend(files.split(',').filter(|f| !f.is_empty()).map(|file| (file, None)));
        } else if let Some((file, version)) = note.strip_prefix(EXTENSION).and_then(|e| e.split_once('=')) {
            notes.extensions.insert(file, Some(version).filter(|v| !v.is_empty()));
        }
    }
    notes
}

/// The text before the input method, its lines, and what follows them.
fn split_input_method(text: &str) -> Option<(&str, &str, &str)> {
    let start = text.find(&format!("{MARKER}{INPUT_METHOD}"))?;
    let (before, block) = text.split_at(start);
    let head = block.find('\n').map_or(block.len(), |at| at + 1);
    let end = block[head..].find(MARKER).map_or(block.len(), |at| head + at);
    Some((before, &block[head..end], &block[end..]))
}

/// The installed input method's codes by character. `None` without one.
pub(super) fn input_method_table(text: &str) -> Option<HashMap<String, String>> {
    let (_, table, _) = split_input_method(text)?;
    let entry = |line: &str| line.trim().split_once('=').map(|(code, c)| (c.to_owned(), code.to_owned()));
    Some(table.lines().filter_map(entry).collect())
}

/// An installed global.ini with another input method; everything else stays.
/// `None` when it has none to replace.
pub(super) fn replace_input_method(text: &str, method: &InputMethod) -> Option<String> {
    let (before, _, after) = split_input_method(text)?;
    let mut text = before.to_owned();
    push_input_method(&mut text, method);
    text.push_str(after);
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn method(version: &str) -> InputMethod {
        InputMethod { version: version.into(), table: "IH=你\r\n1P8=，\n\n".into() }
    }

    fn extension(file: &str, text: &str) -> Extension {
        Extension { file: file.into(), version: "1.2".into(), text: text.into() }
    }

    fn content() -> Content {
        Content {
            text: "a=一\nq_title=任务\n".into(),
            version: Some("5.0(PU)_CN_V1".into()),
            input_method: Some(method("0.1")),
            extensions: vec![extension("ore.ini", "a=+\r\nq_title=[矿]\nmissing=x\n")],
            ..Content::default()
        }
    }

    #[test]
    fn the_whole_file() {
        let expected = "\u{feff}a=一+\nq_title=[矿]任务\n\
             _starcitizen_doctor_localization_community_input_method_version=0.1\nIH=你\n1P8=，\n\
             _starcitizen_doctor_localization_extensions_ore.ini=1.2\n\
             _starcitizen_doctor_localization_version=5.0(PU)_CN_V1\n";
        assert_eq!(content().compose(), expected);
        let notes = read_notes(expected);
        assert_eq!((notes.version, notes.input_method, notes.advanced), (Some("5.0(PU)_CN_V1"), Some("0.1"), false));
        assert_eq!(notes.extensions, BTreeMap::from([("ore.ini", Some("1.2"))]));
    }

    #[test]
    fn long_titles_and_other_texts_get_it_at_the_end() {
        let text = with_extensions(
            "x_Title_1=一二三四五六七八九十\ny_title=一二三四五六七八九十十\nz=一\n",
            &[extension("a", "x_Title_1=<\ny_title=<\nz=<"), extension("b", "x_Title_1=[二]")],
        );
        assert_eq!(text, "x_Title_1=[二]<一二三四五六七八九十\ny_title=一二三四五六七八九十十<\nz=一<\n");
    }

    #[test]
    fn old_notes_are_understood() {
        let notes = read_notes(
            "_starcitizen_doctor_localization_version=x\r\n\
             _starcitizen_doctor_localization_extensions=a.ini,,b.ini\r\n\
             _starcitizen_doctor_localization_extensions_c.ini=\n\
             _starcitizen_doctor_localization_advanced=true\n",
        );
        // The first line counts as well.
        assert_eq!((notes.version, notes.advanced), (Some("x"), true));
        assert_eq!(notes.extensions, BTreeMap::from([("a.ini", None), ("b.ini", None), ("c.ini", None)]));
        assert_eq!(read_notes("a=b"), Notes::default());
    }

    #[test]
    fn a_new_input_method_keeps_every_note() {
        let old = Content { advanced: true, ..content() };
        let new =
            Content { input_method: Some(InputMethod { version: "0.2".into(), table: "X=好".into() }), ..old.clone() };
        let replaced = replace_input_method(&old.compose(), new.input_method.as_ref().unwrap()).unwrap();
        assert_eq!(replaced, new.compose());
        assert_eq!(replace_input_method("a=b\n", &method("0.2")), None);
    }

    #[test]
    fn the_table_ends_at_the_next_note() {
        let table = input_method_table(&Content { advanced: true, ..content() }.compose()).unwrap();
        let expected = [("你", "IH"), ("，", "1P8")].map(|(a, b)| (a.to_owned(), b.to_owned()));
        assert_eq!(table, HashMap::from(expected));
        assert_eq!(input_method_table("a=b\n"), None);
    }
}
