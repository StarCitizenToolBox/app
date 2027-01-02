//! `localization`: what the game's texts are called in English and in the
//! published translations. Only reads; a translation that isn't there yet is
//! downloaded into the app's own cache.

use sctoolbox_core::localization::{
    Channel, Dictionary, Entry, Installation, Language, Side, Version, class_name, custom_text,
};
use sctoolbox_plugins::module::{Caller, Capability, ErrorKind, HostError, Module, Op, Risk, Text};
use sctoolbox_plugins::modules::only_keys;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

/// What the module needs from the app.
pub trait Library: Send + Sync {
    /// Every published translation, and whether they are those of an earlier
    /// time because the server can't be reached.
    fn versions(&self, language: Language) -> anyhow::Result<(Vec<Version>, bool)>;
    fn is_kept(&self, name: &str) -> bool;
    fn translation(&self, name: &str, progress: &mut dyn FnMut(u64, Option<u64>)) -> anyhow::Result<String>;
    /// The chosen one first.
    fn games(&self) -> Vec<PathBuf>;
    fn english(&self, game: PathBuf, unpacking: &mut dyn FnMut()) -> anyhow::Result<String>;
    /// The app's language, for the names of classes.
    fn locale(&self) -> String;
}

/// What a dictionary is made from; the same is only made once.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Recipe {
    translation: String,
    /// The game, and how large and how old its data is.
    english: Option<(PathBuf, u64, Option<std::time::SystemTime>)>,
}

pub struct Localization {
    library: Arc<dyn Library>,
    /// By session and number.
    open: Mutex<HashMap<(u64, u64), Arc<Dictionary>>>,
    made: Mutex<HashMap<Recipe, Weak<Dictionary>>>,
    /// One is made at a time: the second often wants the same.
    making: Mutex<u64>,
}

/// `"pu"`, or `{ "version": name }`.
#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum From {
    Version { version: String },
    Named(Named),
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Named {
    Pu,
    Ptu,
    Installed,
    English,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenArgs {
    source: Option<From>,
    language: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SearchArgs {
    dictionary: u64,
    query: String,
    side: Option<String>,
    #[serde(default)]
    classes: Vec<String>,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FindArgs {
    dictionary: u64,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    texts: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Listed<'a> {
    version: &'a str,
    title: &'a str,
    /// `PU` or `PTU`.
    channel: &'a str,
    updated: &'a str,
    /// Meant for the game as it is now.
    current: bool,
    /// It needn't be downloaded.
    kept: bool,
}

const MAX_OPEN: usize = 4;
const MAX_RESULTS: usize = 200;
const MAX_KEYS: usize = 20;
const READ: Option<&str> = Some("localization.read");

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read<T: DeserializeOwned>(args: &Json) -> Result<T, HostError> {
    T::deserialize(args).map_err(|error| HostError::invalid(error.to_string()))
}

fn language(name: Option<&str>) -> Result<Language, HostError> {
    match name {
        None | Some("zh-CN") => Ok(Language::Simplified),
        Some("zh-TW") => Ok(Language::Traditional),
        Some(other) => Err(HostError::invalid(format!("there are no translations into {other:?}"))),
    }
}

/// The first of a channel, one for the game as it is now before others.
fn first(versions: &[Version], channel: Channel) -> Option<&Version> {
    let name = if channel == Channel::Live { "PU" } else { "PTU" };
    let of = || versions.iter().filter(|version| version.game_channel == name);
    of().find(|version| version.enable).or_else(|| of().next())
}

fn shown(entry: &Entry) -> Json {
    json!({
        "keys": entry.keys.iter().take(MAX_KEYS).collect::<Vec<_>>(),
        "keyCount": entry.keys.len(),
        "english": entry.english,
        "translated": entry.translated,
        "classes": entry.classes,
    })
}

impl Localization {
    pub fn new(library: Arc<dyn Library>) -> Self {
        Self { library, open: Mutex::default(), made: Mutex::default(), making: Mutex::default() }
    }

    fn versions(&self, name: Option<&str>) -> Result<(Vec<Version>, bool), HostError> {
        let found = self.library.versions(language(name)?);
        found.map_err(|e| HostError::new(ErrorKind::Unavailable, format!("the list of translations: {e:#}")))
    }

    fn sources(&self, args: &Json) -> Result<Json, HostError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            language: Option<String>,
        }
        let (versions, offline) = self.versions(read::<Args>(args)?.language.as_deref())?;
        let listed = versions.iter().map(|version| Listed {
            version: &version.name,
            title: &version.info,
            channel: &version.game_channel,
            updated: &version.updated,
            current: version.enable,
            kept: self.library.is_kept(&version.name),
        });
        Ok(json!({ "versions": listed.collect::<Vec<_>>(), "offline": offline }))
    }

    /// `emit` hears how far it is.
    fn make(&self, args: &Json, session: u64, emit: &dyn Fn(Json)) -> Result<Json, HostError> {
        let OpenArgs { source, language: named } = read(args)?;
        let told = language(named.as_deref())?;
        let say = |stage: &str, done: Option<u64>, total: Option<u64>| {
            emit(json!({ "stage": stage, "done": done, "total": total }));
        };
        let games = self.library.games();
        let failed = |error: anyhow::Error| HostError::failed(format!("{error:#}"));

        let mut making = lock(&self.making);
        let own = matches!(source, Some(From::Named(Named::Installed | Named::English)));
        let (version, offline, text, channel) = if own {
            let game = games.first().ok_or_else(|| HostError::new(ErrorKind::Unavailable, "no game is chosen"))?;
            let text = if matches!(source, Some(From::Named(Named::English))) {
                String::new()
            } else {
                let text = custom_text(&Installation::new(game, told).ini_file()).map_err(failed)?;
                text.ok_or_else(|| HostError::new(ErrorKind::Missing, "no translation is installed"))?
            };
            (None, false, text, Channel::of(game))
        } else {
            say("versions", None, None);
            let (versions, offline) = self.versions(named.as_deref())?;
            let found = match &source {
                Some(From::Version { version }) => versions.iter().find(|other| other.name == *version),
                Some(From::Named(Named::Ptu)) => first(&versions, Channel::Test),
                _ => first(&versions, Channel::Live),
            };
            let version = found.ok_or_else(|| HostError::new(ErrorKind::Missing, "there is no such translation"))?;
            let mut last: Option<Instant> = None;
            let text = self.library.translation(&version.name, &mut |done, total| {
                if last.is_none_or(|last| last.elapsed() > Duration::from_millis(100)) {
                    last = Some(Instant::now());
                    say("download", Some(done), total);
                }
            });
            let text = text.map_err(|e| HostError::new(ErrorKind::Unavailable, format!("{}: {e:#}", version.name)))?;
            let channel = if version.game_channel == "PU" { Channel::Live } else { Channel::Test };
            (Some(version.clone()), offline, text, channel)
        };

        // The English of the same channel, or of what the user plays.
        let game = games.iter().find(|game| Channel::of(game) == channel).or(games.first());
        let (english, problem) = match game {
            None => (None, Some("no game is installed".to_string())),
            Some(game) => match self.library.english(game.clone(), &mut || say("english", None, None)) {
                Ok(text) => (Some((game, text)), None),
                Err(error) => {
                    tracing::warn!("the game's English texts: {error:#}");
                    (None, Some(format!("{error:#}")))
                }
            },
        };
        let recipe = Recipe {
            translation: version.as_ref().map(|version| version.name.clone()).unwrap_or_default(),
            english: english.as_ref().map(|(game, _)| {
                let data = std::fs::metadata(game.join("Data.p4k")).ok();
                ((*game).clone(), data.as_ref().map_or(0, std::fs::Metadata::len), data.and_then(|d| d.modified().ok()))
            }),
        };
        let known = || lock(&self.made).get(&recipe).and_then(Weak::upgrade);
        // What the user has installed may be another every time.
        let dictionary = match (!own).then(known).flatten() {
            Some(dictionary) => dictionary,
            None => {
                say("index", None, None);
                let english = english.as_ref().map(|(_, text)| text.as_str());
                let dictionary = Arc::new(Dictionary::new(english, &text).map_err(failed)?);
                let mut made = lock(&self.made);
                made.retain(|_, other| other.strong_count() > 0);
                if !own {
                    made.insert(recipe, Arc::downgrade(&dictionary));
                }
                dictionary
            }
        };

        *making += 1;
        let number = *making;
        let locale = self.library.locale();
        let classes = dictionary.classes().map_err(failed)?.into_iter();
        let classes = classes
            .map(|(id, count)| json!({ "id": id, "name": class_name(id, &locale).unwrap_or(id), "count": count }));
        let answer = json!({
            "id": number,
            "version": version.as_ref().map(|version| &version.name),
            "title": version.as_ref().map(|version| &version.info),
            "updated": version.as_ref().map(|version| &version.updated),
            "channel": if channel == Channel::Live { "PU" } else { "PTU" },
            "english": english.as_ref().and_then(|(game, _)| game.file_name()).map(|name| name.to_string_lossy()),
            "problem": problem,
            "offline": offline,
            "count": dictionary.len(),
            "classes": classes.collect::<Vec<_>>(),
        });
        let mut open = lock(&self.open);
        let mut own: Vec<u64> = open.keys().filter(|(other, _)| *other == session).map(|(_, n)| *n).collect();
        own.sort_unstable();
        // The oldest makes room: a page that switches between translations
        // doesn't have to close them.
        for old in own.iter().rev().skip(MAX_OPEN - 1) {
            open.remove(&(session, *old));
        }
        open.insert((session, number), dictionary);
        Ok(answer)
    }

    fn dictionary(&self, session: u64, number: u64) -> Result<Arc<Dictionary>, HostError> {
        let found = lock(&self.open).get(&(session, number)).cloned();
        found.ok_or_else(|| HostError::new(ErrorKind::Missing, "this dictionary is closed: open it again"))
    }

    fn search(&self, args: &Json, session: u64) -> Result<Json, HostError> {
        let args: SearchArgs = read(args)?;
        let side = match args.side.as_deref() {
            None | Some("any") => Side::Any,
            Some("english") => Side::English,
            Some("translated") => Side::Translated,
            Some("key") => Side::Key,
            Some(other) => return Err(HostError::invalid(format!("there is no side {other:?}"))),
        };
        let dictionary = self.dictionary(session, args.dictionary)?;
        let found = dictionary.search(&args.query, side, &args.classes);
        let limit = args.limit.unwrap_or(50).min(MAX_RESULTS);
        let entries: Vec<Json> = found.iter().skip(args.offset).take(limit).map(|entry| shown(entry)).collect();
        Ok(json!({ "total": found.len(), "entries": entries }))
    }

    fn find(&self, args: &Json, session: u64) -> Result<Json, HostError> {
        let args: FindArgs = read(args)?;
        if args.keys.len() + args.texts.len() > MAX_RESULTS {
            return Err(HostError::new(ErrorKind::Limit, format!("at most {MAX_RESULTS} at once")));
        }
        let dictionary = self.dictionary(session, args.dictionary)?;
        let keys: Vec<Json> = args.keys.iter().map(|key| json!(dictionary.by_key(key).map(shown))).collect();
        let texts = dictionary.exact(&args.texts).into_iter();
        let texts: Vec<Vec<Json>> = texts.map(|found| found.into_iter().take(MAX_KEYS).map(shown).collect()).collect();
        Ok(json!({ "keys": keys, "texts": texts }))
    }
}

impl Module for Localization {
    fn name(&self) -> &'static str {
        "localization"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![Capability {
            name: "localization.read",
            describe: |params| {
                only_keys(params, &[])?;
                Ok(Text::new("localization_read"))
            },
            risk: |_| Risk::Low,
        }]
    }

    fn ops(&self) -> &'static [Op] {
        &[
            Op { name: "sources", needs: READ },
            Op { name: "open", needs: READ },
            Op { name: "search", needs: READ },
            Op { name: "find", needs: READ },
        ]
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        match op {
            "sources" => self.sources(args),
            "open" => {
                let progress = caller.progress();
                self.make(args, caller.session, &*progress)
            }
            "search" => self.search(args, caller.session),
            _ => self.find(args, caller.session),
        }
    }

    fn close(&self, session: u64) {
        lock(&self.open).retain(|(other, _), _| *other != session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Two games, and translations for three.
    #[derive(Default)]
    struct Shelf {
        loads: AtomicUsize,
        no_game: bool,
    }

    impl Library for Shelf {
        fn versions(&self, _: Language) -> anyhow::Result<(Vec<Version>, bool)> {
            let version = |name: &str, channel: &str, enable| Version {
                name: name.into(),
                game_channel: channel.into(),
                enable,
                ..Version::default()
            };
            Ok((vec![version("old", "PU", false), version("live", "PU", true), version("test", "PTU", true)], false))
        }

        fn is_kept(&self, name: &str) -> bool {
            name == "live"
        }

        fn translation(&self, name: &str, progress: &mut dyn FnMut(u64, Option<u64>)) -> anyhow::Result<String> {
            self.loads.fetch_add(1, Ordering::Relaxed);
            progress(1, Some(2));
            Ok(format!("Stanton1=赫斯顿\nfrom={name}\n"))
        }

        fn games(&self) -> Vec<PathBuf> {
            if self.no_game { Vec::new() } else { ["SC/LIVE", "SC/PTU"].map(PathBuf::from).to_vec() }
        }

        fn english(&self, game: PathBuf, unpacking: &mut dyn FnMut()) -> anyhow::Result<String> {
            unpacking();
            Ok(format!("Stanton1=Hurston\nfrom={}\n", game.display()))
        }

        fn locale(&self) -> String {
            "zh-CN".into()
        }
    }

    fn found(module: &Localization, source: Json) -> (Json, Json) {
        let opened = module.make(&json!({ "source": source }), 1, &|_| ()).unwrap();
        let args = json!({ "dictionary": opened["id"], "keys": ["from"], "texts": ["hurston", "x"] });
        let found = module.find(&args, 1).unwrap();
        (opened, found)
    }

    #[test]
    fn the_first_live_one_unless_told_otherwise() {
        let module = Localization::new(Arc::new(Shelf::default()));
        for (source, version, english) in [
            (Json::Null, "live", "SC/LIVE"),
            (json!("pu"), "live", "SC/LIVE"),
            (json!("ptu"), "test", "SC/PTU"),
            (json!({ "version": "old" }), "old", "SC/LIVE"),
        ] {
            let (opened, found) = found(&module, source);
            assert_eq!(opened["version"], version);
            assert_eq!(
                (&found["keys"][0]["translated"], &found["keys"][0]["english"]),
                (&json!(version), &json!(english))
            );
            assert_eq!(found["texts"][0][0]["translated"], "赫斯顿");
            assert_eq!(found["texts"][1], json!([]));
        }
        let wrong = module.make(&json!({ "source": { "version": "x" } }), 1, &|_| ());
        assert_eq!(wrong.unwrap_err().kind, ErrorKind::Missing);
    }

    #[test]
    fn english_alone_needs_no_translation() {
        let shelf = Arc::new(Shelf::default());
        let (opened, found) = found(&Localization::new(shelf.clone()), json!("english"));
        assert_eq!((&opened["version"], &opened["english"]), (&Json::Null, &json!("LIVE")));
        assert_eq!((&found["keys"][0]["english"], &found["keys"][0]["translated"]), (&json!("SC/LIVE"), &Json::Null));
        assert_eq!(shelf.loads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn works_without_the_game() {
        let module = Localization::new(Arc::new(Shelf { no_game: true, ..Shelf::default() }));
        let (opened, found) = found(&module, Json::Null);
        assert_eq!((&opened["english"], &opened["problem"]), (&Json::Null, &json!("no game is installed")));
        assert_eq!(found["keys"][0]["english"], Json::Null);
    }

    #[test]
    fn pages_share_what_they_read_but_not_what_they_opened() {
        let module = Localization::new(Arc::new(Shelf::default()));
        let (opened, _) = found(&module, Json::Null);
        let args = json!({ "dictionary": opened["id"], "query": "hurston" });
        assert_eq!(module.search(&args, 1).unwrap()["total"], 1);
        assert_eq!(module.search(&args, 2).unwrap_err().kind, ErrorKind::Missing);
        module.make(&json!({}), 2, &|_| ()).unwrap();
        let all: Vec<_> = lock(&module.open).values().cloned().collect();
        assert!(Arc::ptr_eq(&all[0], &all[1]));
        for _ in 0..6 {
            module.make(&json!({}), 1, &|_| ()).unwrap();
        }
        assert_eq!(lock(&module.open).len(), MAX_OPEN + 1);
        assert_eq!(module.search(&args, 1).unwrap_err().kind, ErrorKind::Missing);
        module.close(1);
        assert_eq!(lock(&module.open).len(), 1);
    }
}
