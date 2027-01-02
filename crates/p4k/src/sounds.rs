//! The archive's sounds: finding them by what the game calls them, and
//! playing them.

use crate::module::careful;
use regex::{Regex, RegexBuilder, escape};
use sctoolbox_core::p4k::{Archive, Dir, Item, SoundNames};
use sctoolbox_core::sound;
use sctoolbox_plugins::kept::Content;
use sctoolbox_plugins::module::HostError;
use serde_json::{Value as Json, json};
use std::sync::atomic::AtomicBool;

/// Names of one sound in a row: a footstep has a hundred.
const MOST_NAMES: usize = 20;

/// The files of a kind below a folder whose name matches, or of whose other
/// names one has every word of the query. `None` when it was cancelled.
pub fn find(
    archive: &Archive,
    kind: &str,
    query: &str,
    within: Dir,
    cancel: &AtomicBool,
    names: impl Fn(&str) -> Vec<String>,
) -> Option<Vec<Item>> {
    let mut found = archive.search(kind, within, cancel)?;
    found.retain(|item| matches!(item, Item::File(_)));
    if !query.is_empty() {
        let asked = Asked::of(query);
        found.retain(|item| asked.is(archive.name(*item), &names(archive.path(*item))));
    }
    Some(found)
}

struct Asked {
    name: Option<Regex>,
    words: Vec<String>,
}

impl Asked {
    fn of(query: &str) -> Self {
        let regex = |pattern: &str| RegexBuilder::new(pattern).case_insensitive(true).build();
        // As in the files: an expression, or what it is when it is none.
        let name = regex(query).or_else(|_| regex(&escape(query))).ok();
        Self { name, words: query.split_whitespace().map(str::to_lowercase).collect() }
    }

    fn is(&self, name: &str, events: &[String]) -> bool {
        let called = |event: &String| {
            let event = event.to_lowercase();
            self.words.iter().all(|word| event.contains(word))
        };
        self.name.as_ref().is_some_and(|regex| regex.is_match(name)) || events.iter().any(called)
    }
}

/// What the game calls a sound, for its row.
pub fn events(names: &SoundNames, path: &str) -> Json {
    let names = names.of(path);
    json!(&names[..names.len().min(MOST_NAMES)])
}

/// Keeps it for `<audio>`. What holds no sound is nothing to show.
pub fn show(archive: &Archive, file: u32, keep: &dyn Fn(Content) -> String) -> Result<Json, HostError> {
    let wem = careful(|| archive.read_raw(file))?;
    let Some(seconds) = sound::seconds(&wem) else { return Ok(json!({ "type": "none" })) };
    Ok(json!({ "type": "audio", "source": keep(Content::Sound(wem.into())), "seconds": seconds }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn finds_sounds_by_any_of_their_names() {
        let events = ["Play_SSEN_Gladius_Engine".to_string(), "Play_Global_Music".into()];
        let is = |query: &str| Asked::of(query).is("441146440.wem", &events);
        assert!(is("engine gladius") && is("MUSIC") && is("4411") && is("^44.*wem$"));
        // Every word in the same name; and no expression is no error.
        assert!(!is("gladius music") && !is("hornet") && !is("(4411"));
    }

    #[test]
    fn a_listing_of_one_kind_has_nothing_else() {
        use crate::archive::{ListArgs, Opened};
        use sctoolbox_core::p4k::Entry;
        let entry = |name: &str| Entry {
            name: name.into(),
            compressed_size: 1,
            uncompressed_size: 1,
            compression_method: 0,
            is_encrypted: false,
            offset: 0,
            crc32: 0,
            last_modified: 0,
            has_local_header: true,
        };
        let entries = [
            r"Data\a.xml",
            r"Data\Sounds\7.wem",
            r"Data\Sounds\English(US)\71.WEM",
            r"Data\Sounds\7.bnk",
            r"Data\Ships\Gladius\hull.cga",
            r"Data\Ships\Gladius\hull.cgam",
            r"Data\Ships\Gladius\hull_LOD2.cga",
            r"Data\Ships\Hornet\hull.cgf",
            r"Data\Ships\Hornet\hull.mtl",
        ];
        let archive = Archive::in_memory(entries.map(entry).into(), Default::default());
        let opened = Opened::new(archive, "Data.p4k".into());
        let names = |args: Json| {
            let args_only = args["only"].clone();
            let (view, about) = opened.list(&serde_json::from_value::<ListArgs>(args).unwrap()).unwrap();
            assert_eq!(about["files"], view.items.len());
            let rows = view.rows(0, 9);
            let sounds = args_only == "audio";
            rows.as_array().unwrap().iter().for_each(|row| assert_eq!(row.get("events").is_some(), sounds));
            rows.as_array().unwrap().iter().map(|row| row["name"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        assert_eq!(names(json!({ "only": "audio" })), ["7.wem", "71.WEM"]);
        assert_eq!(names(json!({ "only": "audio", "query": "^71" })), ["71.WEM"]);
        assert_eq!(names(json!({ "only": "audio", "folder": "Data/Sounds/English(US)" })), ["71.WEM"]);
        let mut models = names(json!({ "only": "model" }));
        models.sort();
        assert_eq!(models, ["hull.cga", "hull.cgf"]);
        // The folder it is in says what it is.
        assert_eq!(names(json!({ "only": "model", "query": "hull gladius" })), ["hull.cga"]);
        assert_eq!(names(json!({ "only": "model", "query": "cgf$" })), ["hull.cgf"]);
    }
}
