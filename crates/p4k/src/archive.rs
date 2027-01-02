//! Listings of an archive: a folder or what a search found, filtered and
//! sorted.

use crate::shelf::lock;
use crate::sounds;
use sctoolbox_core::p4k::{Archive, Dir, Filter, Item, Kind, ROOT, Sort, SoundNames, day, modified};
use sctoolbox_plugins::module::{ErrorKind, HostError};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

pub struct Opened {
    pub archive: Arc<Archive>,
    pub path: PathBuf,
    /// What was listed last, before filters and order.
    last: Mutex<Option<(Source, Arc<[Item]>)>>,
    /// Ends the search that runs, when another listing is asked for.
    search: Mutex<Arc<AtomicBool>>,
    /// Read when sounds are first asked for.
    sounds: OnceLock<Arc<SoundNames>>,
}

/// Rows a page can ask for.
pub struct View {
    pub archive: Arc<Archive>,
    pub items: Vec<Item>,
    /// For a listing of sounds.
    pub sounds: Option<Arc<SoundNames>>,
}

#[derive(Clone, PartialEq)]
struct Source {
    within: Dir,
    query: String,
    only: Option<Only>,
}

/// What a listing can be of.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Only {
    Audio,
    Model,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListArgs {
    #[serde(default)]
    pub folder: String,
    /// A piece of a name, or a regular expression. Empty: the folder itself.
    #[serde(default)]
    pub query: String,
    /// All of these below the folder, and nothing else; of models not the
    /// versions for afar. A query finds models by
    /// any words of their path as well, and sounds by what the game calls them.
    #[serde(default)]
    pub only: Option<Only>,
    #[serde(default)]
    pub suffixes: BTreeSet<String>,
    /// Bytes, from and to, each as wanted.
    #[serde(default)]
    pub size: (Option<f64>, Option<f64>),
    /// `2025-12-31`, likewise.
    #[serde(default)]
    pub days: (Option<String>, Option<String>),
    #[serde(default)]
    pub sort: Order,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Order {
    #[default]
    Default,
    Smallest,
    Largest,
    Oldest,
    Newest,
}

impl ListArgs {
    fn filter(&self) -> Result<Filter, HostError> {
        let parse = |text: &String| {
            let mut parts = text.split('-').map(|part| part.parse::<u32>().ok());
            let (Some(Some(y)), Some(Some(m)), Some(Some(d)), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(HostError::invalid(format!("{text:?} is not a day such as 2025-12-31")));
            };
            day(y, m, d).ok_or_else(|| HostError::invalid(format!("there is no day {text}")))
        };
        let (from, to) = (self.days.0.as_ref().map(parse).transpose()?, self.days.1.as_ref().map(parse).transpose()?);
        let (least, most) = (self.size.0.map(|size| size as u64), self.size.1.map(|size| size as u64));
        Ok(Filter {
            suffixes: self.suffixes.iter().map(|suffix| suffix.to_lowercase()).collect(),
            size: (least.is_some() || most.is_some()).then(|| least.unwrap_or(0)..=most.unwrap_or(u64::MAX)),
            days: (from.is_some() || to.is_some()).then(|| from.unwrap_or(0)..=to.unwrap_or(u16::MAX)),
        })
    }
}

/// A model as it is shown from afar, `hull_lod3.cga`: mostly an empty file next
/// to the one that has it all.
fn coarse(name: &str) -> bool {
    let name = name.rsplit_once('.').map_or(name, |(name, _)| name);
    let name = name.trim_end_matches(|digit: char| digit.is_ascii_digit());
    name.len() > 4 && name.get(name.len() - 4..).is_some_and(|end| end.eq_ignore_ascii_case("_lod"))
}

impl Opened {
    pub fn new(archive: Archive, path: PathBuf) -> Self {
        Self {
            archive: Arc::new(archive),
            path,
            last: Mutex::default(),
            search: Mutex::default(),
            sounds: OnceLock::new(),
        }
    }

    /// The rows, and what a page shows around them.
    pub fn list(&self, args: &ListArgs) -> Result<(View, Json), HostError> {
        let archive = &self.archive;
        let filter = args.filter()?;
        let Some(Item::Dir(within)) = archive.find(&args.folder) else {
            return Err(HostError::new(ErrorKind::Missing, format!("there is no folder {:?}", args.folder)));
        };
        let source = Source { within, query: args.query.trim().into(), only: args.only };
        let cancel = Arc::new(AtomicBool::new(false));
        std::mem::replace(&mut *lock(&self.search), cancel.clone()).store(true, Relaxed);

        let known = lock(&self.last).as_ref().filter(|(last, _)| *last == source).map(|(_, items)| items.clone());
        let listing = match known {
            Some(items) => items,
            None => {
                let found = match (source.only, source.query.as_str()) {
                    (Some(Only::Audio), query) => {
                        let names = self.sounds();
                        sounds::find(archive, r"\.wem$", query, within, &cancel, |path| names.of(path).to_vec())
                    }
                    (Some(Only::Model), query) => {
                        let found =
                            sounds::find(archive, r"\.cg[af]$", query, within, &cancel, |path| vec![path.into()]);
                        found.map(|mut found| {
                            found.retain(|item| !coarse(archive.name(*item)));
                            found
                        })
                    }
                    (None, "") => Some(archive.list(within)),
                    (None, query) => archive.search(query, within, &cancel),
                };
                let found = found.ok_or_else(|| HostError::new(ErrorKind::Cancelled, "another listing was asked for"));
                let items: Arc<[Item]> = found?.into();
                *lock(&self.last) = Some((source.clone(), items.clone()));
                items
            }
        };
        let sort = match args.sort {
            Order::Default => Sort::Newest,
            Order::Smallest => Sort::Smallest,
            Order::Largest => Sort::Largest,
            Order::Oldest => Sort::OldestDate,
            Order::Newest => Sort::NewestDate,
        };
        let items = archive.arrange(&listing, &filter, sort, !source.query.is_empty());
        let about = json!({
            "folder": archive.path(Item::Dir(within)),
            "total": items.len(),
            "files": items.iter().filter(|item| matches!(item, Item::File(_))).count(),
            "suffixes": archive.suffixes(&listing),
        });
        let sounds = (source.only == Some(Only::Audio)).then(|| self.sounds().clone());
        Ok((View { archive: archive.clone(), items, sounds }, about))
    }

    fn sounds(&self) -> &Arc<SoundNames> {
        self.sounds.get_or_init(|| Arc::new(self.archive.sound_names()))
    }

    /// What is at each path.
    pub fn items(&self, paths: &[String]) -> Result<Vec<Item>, HostError> {
        let find = |path: &String| {
            let missing = || HostError::new(ErrorKind::Missing, format!("there is no {path:?} in the archive"));
            self.archive.find(path).ok_or_else(missing)
        };
        paths.iter().map(find).collect()
    }

    pub fn file(&self, path: &str) -> Result<u32, HostError> {
        match self.archive.find(path) {
            Some(Item::File(file)) => Ok(file),
            _ => Err(HostError::new(ErrorKind::Missing, format!("there is no file {path:?} in the archive"))),
        }
    }
}

impl View {
    pub fn rows(&self, from: usize, to: usize) -> Json {
        let to = to.min(self.items.len());
        let row = |&item: &Item| {
            let mut row = row(&self.archive, item);
            if let Some(sounds) = &self.sounds {
                row["events"] = sounds::events(sounds, self.archive.path(item));
            }
            row
        };
        self.items.get(from.min(to)..to).unwrap_or_default().iter().map(row).collect()
    }
}

pub fn row(archive: &Archive, item: Item) -> Json {
    let (path, name) = (archive.path(item), archive.name(item));
    let Item::File(file) = item else {
        let name = if item == Item::Dir(ROOT) { "" } else { name };
        return json!({ "path": path, "name": name, "kind": "folder", "size": null, "modified": "" });
    };
    let entry = archive.entry(file);
    let kind = match Kind::of(path) {
        Kind::Text => "text",
        Kind::Image => "image",
        Kind::DataCore => "database",
        Kind::Model => "model",
        Kind::Audio => "audio",
        Kind::Other => "other",
    };
    json!({ "path": path, "name": name, "kind": kind, "size": entry.uncompressed_size, "modified": modified(entry) })
}
