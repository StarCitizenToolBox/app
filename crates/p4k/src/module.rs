//! The operations, and who may call them.

use crate::archive::{ListArgs, Opened, View, row};
use crate::convert::convert;
use crate::database::{Database, RecordArgs, Records};
use crate::models::Models;
use crate::shelf::{Shelf, lock};
use sctoolbox_core::dcb::{DataCore, Xml};
use sctoolbox_core::p4k::{Archive, Converted, Item, Kind, Preview};
use sctoolbox_core::sound::SoundForm;
use sctoolbox_plugins::kept::Content;
use sctoolbox_plugins::module::{Caller, Capability, ErrorKind, HostError, Module, Op, Risk, Text};
use sctoolbox_plugins::modules::only_keys;
use sctoolbox_plugins::pictures::Raster;
use sctoolbox_plugins::places::{App, Pick};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::io::ErrorKind as Io;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The game's database inside Data.p4k.
const GAME_DATABASE: &str = r"Data\Game2.dcb";
const READ: Option<&str> = Some("p4k.read");
const EXPORT: Option<&str> = Some("p4k.export");
/// Rows at once, and paths.
const MAX_ROWS: usize = 1_000;
/// Of a search, whose lines are counted for the page.
const MANY_ROWS: usize = 20_000;
const MAX_PATHS: usize = 10_000;
/// Bytes of a record that are shown. One of the game takes gigabytes as XML, and the
/// texts and pictures of a page are 256 MB at most.
const MOST_SHOWN: usize = 64 << 20;
/// Problems of an export that are named; the rest is counted.
const MAX_PROBLEMS: usize = 200;

pub struct P4k {
    app: Arc<dyn App>,
    archives: Shelf<Opened>,
    views: Shelf<View>,
    databases: Shelf<Database>,
    records: Shelf<Records>,
    models: Models,
    /// The export of a page that runs: one at a time.
    exports: Mutex<BTreeMap<u64, Arc<AtomicBool>>>,
}

/// The page that calls, as far as the operations need it.
struct Page<'a> {
    session: u64,
    progress: &'a dyn Fn(Json),
    keep: &'a dyn Fn(Content) -> String,
    pressed: bool,
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum From {
    Game,
    Pick,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenArgs {
    from: From,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DatabaseArgs {
    /// In this archive, at `path`; else a file, as `from` says.
    archive: Option<u64>,
    path: Option<String>,
    from: Option<From>,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RowsArgs {
    view: u64,
    from: usize,
    to: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileArgs {
    archive: u64,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportArgs {
    archive: u64,
    #[serde(default)]
    paths: Vec<String>,
    /// All of a listing instead.
    view: Option<u64>,
    /// Pictures as PNG, models as GLB, sounds as `sounds` says.
    #[serde(default)]
    convert: bool,
    #[serde(default)]
    sounds: SoundForm,
    /// All in one folder.
    #[serde(default)]
    flat: bool,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportRecordsArgs {
    database: u64,
    /// All in one file, or one each.
    #[serde(default)]
    merged: bool,
    /// Only this one.
    record: Option<usize>,
    #[serde(default)]
    title: String,
}

fn read<T: DeserializeOwned>(args: &Json) -> Result<T, HostError> {
    T::deserialize(args).map_err(|error| HostError::invalid(error.to_string()))
}

/// One argument, and the rest for an operation's own type.
fn split(args: &Json, key: &str) -> Result<(u64, Json), HostError> {
    let mut rest = args.as_object().cloned().unwrap_or_default();
    let number = rest.remove(key).and_then(|number| number.as_u64());
    Ok((number.ok_or_else(|| HostError::invalid(format!("{key} is missing")))?, rest.into()))
}

/// The usual reasons by kind, so that a page can say what to do about them.
pub(crate) fn failed(error: anyhow::Error) -> HostError {
    let kind = match error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).map(std::io::Error::kind) {
        Some(Io::PermissionDenied) => ErrorKind::Denied,
        Some(Io::NotFound) => ErrorKind::Missing,
        Some(Io::StorageFull) => ErrorKind::Limit,
        _ => ErrorKind::Failed,
    };
    HostError::new(kind, format!("{error:#}"))
}

/// By the name; the game's `.mtl` and some others are XML.
fn language(path: &str, text: &str) -> Option<&'static str> {
    match path.rsplit_once('.').map_or("", |(_, suffix)| suffix).to_lowercase().as_str() {
        "json" => Some("json"),
        "lua" => Some("lua"),
        "ini" | "cfg" => Some("ini"),
        _ => text.trim_start_matches('\u{feff}').trim_start().starts_with('<').then_some("xml"),
    }
}

/// Made for the game, not for us: a decoder may trip over a file.
pub(crate) fn careful<T>(decode: impl FnOnce() -> anyhow::Result<T>) -> Result<T, HostError> {
    let decoded = std::panic::catch_unwind(AssertUnwindSafe(decode));
    decoded.unwrap_or_else(|_| Err(anyhow::anyhow!("the decoder failed"))).map_err(failed)
}

impl P4k {
    pub fn new(app: Arc<dyn App>) -> Self {
        Self {
            app,
            archives: Shelf::new("archive", 2),
            // One in sight, and one or two that are on their way out.
            views: Shelf::new("listing", 4),
            databases: Shelf::new("database", 1),
            records: Shelf::new("listing", 4),
            models: Models::default(),
            exports: Mutex::default(),
        }
    }

    /// Only after a press: a dialog must not come from nowhere.
    fn pick(&self, page: &Page, what: Pick) -> Result<Option<PathBuf>, HostError> {
        if !page.pressed {
            return Err(HostError::denied("the user has to press something first"));
        }
        Ok(self.app.pick(what))
    }

    fn game(&self) -> Result<PathBuf, HostError> {
        let game = self.app.installs().into_iter().next();
        let none = || HostError::new(ErrorKind::Unavailable, "no installation is chosen");
        Ok(game.ok_or_else(none)?.path.join("Data.p4k"))
    }

    fn open(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let args: OpenArgs = read(args)?;
        let path = match args.from {
            From::Game => self.game()?,
            From::Pick => {
                let what = Pick::File { title: args.title, extensions: vec!["p4k".into()] };
                let Some(path) = self.pick(page, what)? else { return Ok(Json::Null) };
                (page.progress)(json!({ "file": path }));
                path
            }
        };
        let start = Instant::now();
        let archive = Archive::open(&path).map_err(failed)?;
        let files = archive.index();
        let opened = Arc::new(Opened::new(archive, path));
        let about = json!({ "file": opened.path, "files": files, "ms": start.elapsed().as_millis() as u64 });
        Ok(with_id(about, self.archives.add(page.session, opened)))
    }

    fn list(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let (archive, rest) = split(args, "archive")?;
        let (view, about) = self.archives.get(page.session, archive)?.list(&read::<ListArgs>(&rest)?)?;
        Ok(with_id(about, self.views.add(page.session, Arc::new(view))))
    }

    fn rows(args: &Json) -> Result<RowsArgs, HostError> {
        let args: RowsArgs = read(args)?;
        if args.to.saturating_sub(args.from) > MAX_ROWS {
            return Err(HostError::new(ErrorKind::Limit, format!("at most {MAX_ROWS} rows at once")));
        }
        Ok(args)
    }

    fn find(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let FileArgs { archive, path } = read(args)?;
        let archive = &self.archives.get(page.session, archive)?.archive;
        Ok(archive.find(&path).map_or(Json::Null, |item| row(archive, item)))
    }

    fn show(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let FileArgs { archive, path } = read(args)?;
        // A page shows one thing: what it asked for before isn't wanted now.
        self.models.stop(page.session);
        let opened = self.archives.get(page.session, archive)?;
        let file = opened.file(&path)?;
        if Kind::of(&path) == Kind::Model {
            return self.models.show(page.session, &opened, file, page.progress, page.keep);
        }
        if Kind::of(&path) == Kind::Audio {
            return crate::sounds::show(&opened.archive, file, page.keep);
        }
        if !matches!(Kind::of(&path), Kind::Text | Kind::Image) {
            return Ok(json!({ "type": "none" }));
        }
        Ok(match careful(|| opened.archive.preview(file))? {
            Preview::Text(text) => {
                let (size, lines) = (text.len(), text.lines().count());
                let source = (page.keep)(Content::Text { language: language(&path, &text), text: text.into() });
                json!({ "type": "text", "source": source, "size": size, "lines": lines })
            }
            Preview::Image { pixels, size } => {
                let (width, height) = pixels.dimensions();
                let source = (page.keep)(Content::Image(Arc::new(Raster { width, height, rgba: pixels.into_raw() })));
                json!({ "type": "image", "source": source, "width": size.0, "height": size.1 })
            }
        })
    }

    /// Runs an export, of which a page has one at a time.
    fn exporting<T>(
        &self,
        page: &Page,
        export: impl FnOnce(&AtomicBool) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut exports = lock(&self.exports);
            if exports.contains_key(&page.session) {
                return Err(HostError::new(ErrorKind::Limit, "an export is running"));
            }
            exports.insert(page.session, cancel.clone());
        }
        let result = export(&cancel);
        lock(&self.exports).remove(&page.session);
        result
    }

    fn export(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let args: ExportArgs = read(args)?;
        if args.paths.len() > MAX_PATHS {
            return Err(HostError::new(ErrorKind::Limit, format!("at most {MAX_PATHS} paths at once")));
        }
        let opened = self.archives.get(page.session, args.archive)?;
        let items = match args.view {
            Some(view) => {
                let view = self.views.get(page.session, view)?;
                if !Arc::ptr_eq(&view.archive, &opened.archive) {
                    return Err(HostError::invalid("the listing is of another archive"));
                }
                view.items.clone()
            }
            None => opened.items(&args.paths)?,
        };
        let archive = &opened.archive;
        if items.is_empty() {
            return Err(HostError::invalid("nothing to export"));
        }
        // A file of its own gets a name, everything else a folder.
        if let [Item::File(file)] = items[..] {
            let converted = args.convert.then(|| archive.usual_name(file, args.sounds)).flatten();
            let (own, name) = (converted.is_none(), converted.unwrap_or_else(|| archive.name(items[0]).into()));
            let Some(path) = self.pick(page, Pick::Save { title: args.title, name })? else { return Ok(Json::Null) };
            if own {
                archive.save(file, &path).map_err(failed)?;
                return Ok(done(&path, 1, &[], 0, false));
            }
            return self.exporting(page, |cancel| {
                // A model takes seconds.
                Reporter::new(page.progress).say(0, 1, archive.path(items[0]));
                let made = convert(&opened, file, args.sounds, self.models.making(), cancel).map_err(failed)?;
                if let Some(made) = &made {
                    sctoolbox_core::files::write_atomic(&path, made).map_err(failed)?;
                }
                Ok(done(&path, usize::from(made.is_some()), &[], 0, made.is_none()))
            });
        }
        let Some(target) = self.pick(page, Pick::Folder { title: args.title })? else { return Ok(Json::Null) };
        self.exporting(page, |cancel| {
            let report = Reporter::new(page.progress);
            let step = |progress: sctoolbox_core::p4k::Progress| {
                report.say(progress.done, progress.total, progress.path);
            };
            let result = if args.convert {
                let form = Converted { flat: args.flat, sounds: args.sounds };
                let convert = |file| convert(&opened, file, args.sounds, self.models.making(), cancel);
                archive.extract_converted(&items, &target, form, cancel, convert, step)
            } else {
                archive.extract(&items, &target, args.flat, cancel, step)
            };
            let result = result.map_err(failed)?;
            let problems: Vec<Json> = (result.failed.iter().take(MAX_PROBLEMS))
                .map(|(path, error)| json!({ "path": path, "error": format!("{error:#}") }))
                .collect();
            Ok(done(&target, result.written, &problems, result.failed.len(), result.cancelled))
        })
    }

    fn open_database(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let args: DatabaseArgs = read(args)?;
        let data = match (args.archive, args.path, args.from) {
            (Some(archive), Some(path), None) => {
                let opened = self.archives.get(page.session, archive)?;
                opened.archive.read_raw(opened.file(&path)?)
            }
            (None, None, Some(From::Game)) => Archive::open(&self.game()?).and_then(|a| a.read(GAME_DATABASE)),
            (None, None, Some(From::Pick)) => {
                let what = Pick::File { title: args.title, extensions: vec!["dcb".into()] };
                let Some(path) = self.pick(page, what)? else { return Ok(Json::Null) };
                (page.progress)(json!({ "file": path }));
                std::fs::read(path).map_err(Into::into)
            }
            _ => return Err(HostError::invalid("either archive and path, or from")),
        };
        let data = data.map_err(failed)?;
        let size = data.len();
        let database = Database::new(careful(|| DataCore::open(data))?);
        let about = json!({ "records": database.core.records().len(), "size": size });
        Ok(with_id(about, self.databases.add(page.session, Arc::new(database))))
    }

    fn records(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let (database, rest) = split(args, "database")?;
        let records = self.databases.get(page.session, database)?.list(&read::<RecordArgs>(&rest)?)?;
        let mut about = json!({ "total": records.len() });
        // How many lines each row has, for lists with rows that fit: told only
        // while that is a short message.
        if let Some(lines) = (records.len() <= MANY_ROWS).then(|| records.lines()).flatten() {
            about["lines"] = lines.into();
        }
        Ok(with_id(about, self.records.add(page.session, Arc::new(records))))
    }

    fn record(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let (database, rest) = split(args, "database")?;
        let record = split(&rest, "record")?.0 as usize;
        let core = &self.databases.get(page.session, database)?.core;
        if record >= core.records().len() {
            return Err(HostError::new(ErrorKind::Missing, "there is no such record"));
        }
        let Xml { text, cut } = careful(|| core.xml(record, MOST_SHOWN))?;
        let lines = text.lines().count();
        let source = (page.keep)(Content::Text { text: text.into(), language: Some("xml") });
        Ok(json!({ "source": source, "lines": lines, "cut": cut }))
    }

    fn export_records(&self, args: &Json, page: &Page) -> Result<Json, HostError> {
        let args: ExportRecordsArgs = read(args)?;
        let core = self.databases.get(page.session, args.database)?.core.clone();
        if let Some(record) = args.record {
            if args.merged || record >= core.records().len() {
                return Err(HostError::invalid("either merged, or a record that there is"));
            }
            // `000012_libs/.../gladius.xml::EntityClassDefinition.AEGS_Gladius`
            let path = core.path(record).map_err(failed)?;
            let name = path.rsplit("::").next().unwrap_or_default();
            let name = format!("{}.xml", name.replace(|c: char| !(c.is_alphanumeric() || "-_. ".contains(c)), "_"));
            let Some(target) = self.pick(page, Pick::Save { title: args.title, name })? else { return Ok(Json::Null) };
            return self.exporting(page, |cancel| {
                Reporter::new(page.progress).say(0, 1, &path);
                let finished = careful(|| core.export_record(record, &target, cancel))?;
                Ok(done(&target, usize::from(finished), &[], 0, !finished))
            });
        }
        let what = if args.merged {
            Pick::Save { title: args.title, name: "dataforge.xml".into() }
        } else {
            Pick::Folder { title: args.title }
        };
        let Some(target) = self.pick(page, what)? else { return Ok(Json::Null) };
        self.exporting(page, |cancel| {
            let steps = std::sync::mpsc::channel::<(usize, usize)>();
            // Records are written on every core, and the page is told from one.
            let finished = std::thread::scope(|scope| {
                let (send, receive) = steps;
                let writing = scope.spawn(move || {
                    let report = move |done, total| _ = send.send((done, total));
                    if args.merged {
                        core.export_merged(&target, cancel, report).map(|finished| (finished, target))
                    } else {
                        let report = Mutex::new(report);
                        let report = |done, total| lock(&report)(done, total);
                        core.export_split(&target, cancel, report).map(|finished| (finished, target))
                    }
                });
                let report = Reporter::new(page.progress);
                receive.iter().for_each(|(done, total)| report.say(done, total, ""));
                writing.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the export failed")))
            });
            let (finished, target) = finished.map_err(failed)?;
            Ok(done(&target, usize::from(finished), &[], 0, !finished))
        })
    }
}

fn with_id(mut about: Json, id: u64) -> Json {
    about["id"] = id.into();
    about
}

fn done(target: &Path, written: usize, problems: &[Json], failed: usize, cancelled: bool) -> Json {
    json!({ "target": target, "written": written, "problems": problems, "failed": failed, "cancelled": cancelled })
}

/// Tells a page how far an export is, a few times a second.
struct Reporter<'a> {
    progress: &'a dyn Fn(Json),
    last: std::cell::Cell<Option<Instant>>,
}

impl<'a> Reporter<'a> {
    fn new(progress: &'a dyn Fn(Json)) -> Self {
        Self { progress, last: std::cell::Cell::new(None) }
    }

    fn say(&self, done: usize, total: usize, path: &str) {
        if self.last.get().is_none_or(|last| last.elapsed() > Duration::from_millis(60)) {
            self.last.set(Some(Instant::now()));
            (self.progress)(json!({ "done": done, "total": total, "path": path }));
        }
    }
}

impl Module for P4k {
    fn name(&self) -> &'static str {
        "p4k"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![
            Capability {
                name: "p4k.read",
                describe: |params| {
                    only_keys(params, &[])?;
                    Ok(Text::new("p4k_read"))
                },
                risk: |_| Risk::Low,
            },
            Capability {
                name: "p4k.export",
                describe: |params| {
                    only_keys(params, &[])?;
                    Ok(Text::new("p4k_export"))
                },
                risk: |_| Risk::Medium,
            },
        ]
    }

    fn ops(&self) -> &'static [Op] {
        &[
            Op { name: "open", needs: READ },
            Op { name: "close", needs: READ },
            Op { name: "list", needs: READ },
            Op { name: "rows", needs: READ },
            Op { name: "find", needs: READ },
            Op { name: "show", needs: READ },
            Op { name: "openDatabase", needs: READ },
            Op { name: "closeDatabase", needs: READ },
            Op { name: "records", needs: READ },
            Op { name: "recordRows", needs: READ },
            Op { name: "record", needs: READ },
            Op { name: "export", needs: EXPORT },
            Op { name: "exportRecords", needs: EXPORT },
            Op { name: "cancelShow", needs: READ },
            Op { name: "cancel", needs: EXPORT },
        ]
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let (progress, keep) = (caller.progress(), |content| caller.keep(content));
        let page = Page { session: caller.session, progress: &*progress, keep: &keep, pressed: caller.pressed };
        self.run(op, args, &page)
    }

    fn close(&self, session: u64) {
        self.models.stop(session);
        if let Some(export) = lock(&self.exports).get(&session) {
            export.store(true, Relaxed);
        }
        self.views.close(session);
        self.records.close(session);
        self.archives.close(session);
        self.databases.close(session);
    }
}

impl P4k {
    fn run(&self, op: &str, args: &Json, page: &Page) -> Result<Json, HostError> {
        let session = page.session;
        match op {
            "open" => self.open(args, page),
            "close" => {
                self.archives.remove(session, split(args, "archive")?.0);
                Ok(Json::Null)
            }
            "list" => self.list(args, page),
            "rows" => {
                let RowsArgs { view, from, to } = Self::rows(args)?;
                Ok(self.views.get(session, view)?.rows(from, to))
            }
            "find" => self.find(args, page),
            "show" => self.show(args, page),
            "openDatabase" => self.open_database(args, page),
            "closeDatabase" => {
                self.databases.remove(session, split(args, "database")?.0);
                Ok(Json::Null)
            }
            "records" => self.records(args, page),
            "recordRows" => {
                let RowsArgs { view, from, to } = Self::rows(args)?;
                Ok(self.records.get(session, view)?.rows(from, to))
            }
            "record" => self.record(args, page),
            "export" => self.export(args, page),
            "exportRecords" => self.export_records(args, page),
            "cancelShow" => {
                self.models.stop(session);
                Ok(Json::Null)
            }
            _ => {
                if let Some(export) = lock(&self.exports).get(&session) {
                    export.store(true, Relaxed);
                }
                Ok(Json::Null)
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use sctoolbox_core::p4k::Entry;
    use sctoolbox_plugins::testing::FakeApp;
    use std::collections::HashMap;

    fn entry(name: &str, size: u64, date: (u32, u32, u32)) -> Entry {
        let day = u32::from(sctoolbox_core::p4k::day(date.0, date.1, date.2).unwrap());
        Entry {
            name: name.into(),
            compressed_size: size,
            uncompressed_size: size,
            compression_method: 0,
            is_encrypted: false,
            offset: 0,
            crc32: 0,
            last_modified: day << 16,
            has_local_header: true,
        }
    }

    fn bench(picks: Vec<PathBuf>) -> (P4k, u64) {
        let entries = vec![
            entry(r"Data\Libs\a.xml", 30, (2025, 1, 2)),
            entry(r"Data\Libs\Ships\gladius.xml", 5_000, (2025, 3, 4)),
            entry(r"Data\Libs\Ships\gladius.dds", 9_000, (2024, 3, 4)),
            entry(r"Data\b.cfg", 1, (2023, 3, 4)),
        ];
        let contents = HashMap::from([(0, b"<a/>\n<b/>".to_vec()), (1, b"<ship/>".to_vec()), (3, b"x = 1".to_vec())]);
        let app = FakeApp { picks: Mutex::new(picks), ..FakeApp::default() };
        let module = P4k::new(Arc::new(app));
        let archive = Archive::in_memory(entries, contents);
        let id = module.archives.add(1, Arc::new(Opened::new(archive, "Data.p4k".into())));
        (module, id)
    }

    fn call(module: &P4k, op: &str, args: Json) -> Result<Json, HostError> {
        let keep = |content| match content {
            Content::Text { text, language } => format!("{}:{text}", language.unwrap_or_default()),
            Content::Image(_) => "image".into(),
            Content::Sound(_) => "audio".into(),
            Content::Model(_) => "model".into(),
        };
        module.run(op, &args, &Page { session: 1, progress: &|_| (), keep: &keep, pressed: true })
    }

    fn names(module: &P4k, args: Json) -> Vec<String> {
        let view = call(module, "list", args).unwrap();
        let rows = call(module, "rows", json!({ "view": view["id"], "from": 0, "to": 100 })).unwrap();
        assert_eq!(rows.as_array().unwrap().len() as u64, view["total"].as_u64().unwrap());
        rows.as_array().unwrap().iter().map(|row| row["name"].as_str().unwrap().into()).collect()
    }

    #[test]
    fn lists_filters_and_sorts() {
        let (module, archive) = bench(vec![]);
        assert_eq!(names(&module, json!({ "archive": archive })), ["Data"]);
        assert_eq!(
            names(&module, json!({ "archive": archive, "folder": "data/libs", "sort": "largest" })),
            ["Ships", "a.xml"]
        );
        let all = json!({ "archive": archive, "query": "gladius|b\\.cfg", "sort": "largest" });
        assert_eq!(names(&module, all.clone()), ["gladius.dds", "gladius.xml", "b.cfg"]);
        let mut some = all.clone();
        some["suffixes"] = json!([".xml"]);
        assert_eq!(names(&module, some), ["gladius.xml"]);
        let mut some = all.clone();
        (some["size"], some["days"]) = (json!([null, 9_000]), json!(["2024-01-01", null]));
        assert_eq!(names(&module, some), ["gladius.dds", "gladius.xml"]);
        let mut wrong = all;
        wrong["days"] = json!(["2024-02-31", null]);
        assert_eq!(call(&module, "list", wrong).unwrap_err().kind, ErrorKind::Invalid);
        let gone = call(&module, "list", json!({ "archive": archive, "folder": "data/none" }));
        assert_eq!(gone.unwrap_err().kind, ErrorKind::Missing);
    }

    #[test]
    fn shows_texts_without_giving_them_to_the_script() {
        let (module, archive) = bench(vec![]);
        let shown = call(&module, "show", json!({ "archive": archive, "path": "data/libs/A.XML" })).unwrap();
        assert_eq!((&shown["source"], &shown["lines"]), (&json!("xml:<a/>\n<b/>"), &json!(2)));
        let found = call(&module, "find", json!({ "archive": archive, "path": "data/libs" })).unwrap();
        assert_eq!((&found["kind"], &found["path"]), (&json!("folder"), &json!(r"Data\Libs")));
        assert_eq!(call(&module, "find", json!({ "archive": archive, "path": "x" })).unwrap(), Json::Null);
        assert!(call(&module, "show", json!({ "archive": archive, "path": "data" })).is_err());
    }

    #[test]
    fn exports_to_where_the_user_says() {
        let target = tempfile::tempdir().unwrap();
        // The last one is picked first.
        let (module, archive) = bench(vec![target.path().into(), target.path().join("one.xml")]);
        let one = json!({ "archive": archive, "paths": ["data/libs/a.xml"] });
        assert_eq!(call(&module, "export", one.clone()).unwrap()["written"], 1);
        assert_eq!(std::fs::read_to_string(target.path().join("one.xml")).unwrap(), "<a/>\n<b/>");

        let view = call(&module, "list", json!({ "archive": archive, "query": "gladius" })).unwrap();
        let result = call(&module, "export", json!({ "archive": archive, "view": view["id"] })).unwrap();
        // The texture has no content here.
        assert_eq!((&result["written"], &result["failed"]), (&json!(1), &json!(1)));
        assert!(target.path().join("Data/Libs/Ships/gladius.xml").exists());

        // Decided against it.
        assert_eq!(call(&module, "export", one).unwrap(), Json::Null);
    }

    #[test]
    fn exports_what_other_programs_open() {
        let target = tempfile::tempdir().unwrap();
        // One green pixel.
        let mut bmp = b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\x18\0".to_vec();
        bmp.resize(54, 0);
        bmp.extend([0, 0xFF, 0, 0]);
        let entries = vec![entry(r"Data\a.xml", 4, (2025, 1, 2)), entry(r"Data\Dot.bmp", 58, (2025, 1, 2))];
        let contents = HashMap::from([(0, b"<a/>".to_vec()), (1, bmp)]);
        let picks = vec![target.path().into(), target.path().join("a.xml"), target.path().join("dot")];
        let app = FakeApp { picks: Mutex::new(picks), ..FakeApp::default() };
        let module = P4k::new(Arc::new(app));
        let opened = Arc::new(Opened::new(Archive::in_memory(entries, contents), "Data.p4k".into()));
        let archive = module.archives.add(1, opened.clone());
        let export = |paths: Json| {
            call(&module, "export", json!({ "archive": archive, "paths": paths, "convert": true })).unwrap()
        };
        let is_png = |file: &str| std::fs::read(target.path().join(file)).unwrap().starts_with(b"\x89PNG");
        assert_eq!(opened.archive.usual_name(1, SoundForm::Wav).as_deref(), Some("Dot.png"));
        assert_eq!(export(json!([r"Data\Dot.bmp"]))["written"], 1);
        assert!(is_png("dot"));
        // Has no other form.
        assert_eq!(export(json!([r"Data\a.xml"]))["written"], 1);
        assert_eq!(std::fs::read_to_string(target.path().join("a.xml")).unwrap(), "<a/>");
        assert_eq!(export(json!(["Data"]))["written"], 2);
        assert!(is_png("Data/Dot.png") && target.path().join("Data/a.xml").exists());

        let stopped = convert(&opened, 1, SoundForm::Wav, module.models.making(), &AtomicBool::new(true)).unwrap();
        assert!(stopped.is_none() && lock(&module.exports).is_empty());
    }

    #[test]
    fn closing_a_page_closes_what_it_opened() {
        let (module, archive) = bench(vec![]);
        let view = call(&module, "list", json!({ "archive": archive })).unwrap();
        module.close(1);
        for (op, args) in
            [("list", json!({ "archive": archive })), ("rows", json!({ "view": view["id"], "from": 0, "to": 1 }))]
        {
            assert_eq!(call(&module, op, args).unwrap_err().kind, ErrorKind::Missing);
        }
    }
}
