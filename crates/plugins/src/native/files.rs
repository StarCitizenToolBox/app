//! Files below the folders a manifest declares.
//!
//! Every path is checked three times: as text (relative, no way up, nothing a
//! system reads in its own way), against the manifest's patterns, and again
//! after the system resolved its links. All access goes through a handle on
//! the scope's folder (`cap-std`), which the system itself doesn't let out of
//! it, also when a link is swapped in between.

use super::small::need_press;
use super::storage::plugin_data;
use crate::module::{Caller, Capability, ErrorKind, HostError, Module, Op, Risk, Text};
use crate::modules::{only_keys, strings, text};
use crate::places::{Elevate, FileChange, Pick, SharedApp};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, Metadata, OpenOptions};
use sctoolbox_text::{decode_all, encode_all};
use serde_json::{Value as Json, json};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

const MAX_READ: u64 = 16 << 20;
const MAX_WRITE: usize = 16 << 20;
const MAX_ENTRIES: usize = 20_000;

/// What a system or the game would run: never written by a plugin.
const PROGRAMS: &[&str] = &[
    "exe", "dll", "com", "scr", "msi", "sys", "bat", "cmd", "ps1", "vbs", "js", "jse", "wsf", "hta", "lnk", "reg",
    "url", "asar", "so", "sh", "desktop",
];

pub struct Files {
    app: SharedApp,
    elevate: Arc<dyn Elevate>,
    data: PathBuf,
    /// What users picked, by session and the name the plugin got.
    picked: Mutex<HashMap<(u64, String), Picked>>,
    /// How many there were: no name comes twice.
    picks: AtomicU64,
}

#[derive(Clone)]
struct Picked {
    path: PathBuf,
    write: bool,
}

impl Files {
    pub fn new(app: SharedApp, elevate: Arc<dyn Elevate>, data: &Path) -> Self {
        Self { app, elevate, data: data.to_path_buf(), picked: Mutex::default(), picks: AtomicU64::default() }
    }

    /// The scope's folder. `number`: which installation, for `games`.
    fn folder(&self, scope: &str, number: usize, plugin: &str) -> Result<PathBuf, HostError> {
        let folder = match scope {
            "game" | "games" => self.app.installs().into_iter().nth(number).map(|install| install.path),
            "launcher" => self.app.launcher_folder(),
            "shaders" => self.app.shader_folder(),
            "own" => {
                let folder = plugin_data(&self.data, plugin).join("files");
                std::fs::create_dir_all(&folder).map_err(HostError::failed)?;
                Some(folder)
            }
            _ => return Err(HostError::invalid(format!("there is no scope {scope:?}"))),
        };
        folder.ok_or_else(|| not_found(scope))
    }

    /// The scope's folder and the checked path in it.
    fn resolve(&self, args: &Json, caller: &Caller) -> Result<(Dir, String), HostError> {
        let scope = text(args, "scope")?;
        let path = checked(text(args, "path")?)?;
        let (number, path) = if scope == "games" { numbered(&path)? } else { (0, path) };
        // A plugin's own folder is open to it once it is declared at all.
        let patterns: Vec<&str> = (caller.grants.iter().filter(|grant| grant["scope"] == scope))
            .flat_map(|grant| strings(grant, "paths").unwrap_or_default())
            .collect();
        let allowed = |path: &str| patterns.iter().any(|pattern| matches(pattern, path));
        let denied = || HostError::denied(format!("the manifest doesn't declare {path:?} in {scope:?}"));
        if !allowed(&path) {
            return Err(denied());
        }
        let folder = self.folder(scope, number, &caller.plugin)?;
        let root = Dir::open_ambient_dir(folder, ambient_authority()).map_err(|_| not_found(scope))?;
        // Where links lead: of the path, or of the nearest folder that exists.
        let (mut existing, mut rest) = (path.as_str(), "");
        let real = loop {
            match root.canonicalize(if existing.is_empty() { "." } else { existing }) {
                Ok(real) => break real,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !existing.is_empty() => {
                    let cut = existing.rfind('/').unwrap_or(0);
                    (existing, rest) = (&path[..cut], &path[cut..]);
                }
                Err(_) => return Err(denied()),
            }
        };
        let real = real.to_str().ok_or_else(denied)?.replace('\\', "/");
        let real = if real == "." { String::new() } else { real };
        let real = format!("{real}{rest}");
        if allowed(real.trim_start_matches('/')) { Ok((root, path)) } else { Err(denied()) }
    }

    /// A change that failed, once more as administrator: only of the game's
    /// files, where the folder often belongs to one.
    fn with_rights(
        &self,
        done: std::io::Result<()>,
        args: &Json,
        change: FileChange<'_>,
        caller: &Caller,
    ) -> Result<Json, HostError> {
        let Err(error) = done else { return Ok(Json::Null) };
        let game = self.app.installs().into_iter().next().filter(|_| args["scope"] == "game");
        let again = game
            .and_then(|game| caller.ask_rights(|| self.elevate.change_game_files(&game.path, &[change], error.kind())));
        again.unwrap_or_else(|| Err(io(error))).map(|()| Json::Null)
    }

    fn pick(&self, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        need_press(caller)?;
        let own = |key: &str| args[key].as_str().unwrap_or_default().to_string();
        let extensions = args["extensions"].as_array().into_iter().flatten();
        let extensions = extensions.filter_map(|item| item.as_str().map(str::to_string)).collect();
        let (pick, write) = match text(args, "type")? {
            "file" => (Pick::File { title: own("title"), extensions }, false),
            "folder" => (Pick::Folder { title: own("title") }, false),
            "save" => (Pick::Save { title: own("title"), name: own("name") }, true),
            other => return Err(HostError::invalid(format!("there is no picking a {other:?}"))),
        };
        let Some(path) = self.app.pick(pick) else { return Ok(Json::Null) };
        if write && is_program(&path.to_string_lossy()) {
            return Err(HostError::denied("programs and scripts can't be written"));
        }
        let mut picked = self.picked.lock().unwrap_or_else(PoisonError::into_inner);
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let name = format!("{}/{name}", self.picks.fetch_add(1, Ordering::Relaxed) + 1);
        picked.insert((caller.session, name.clone()), Picked { path, write });
        Ok(Json::String(name))
    }

    /// A picked file as a handle on its folder and its name there; within a
    /// picked folder, a path below it.
    fn resolve_picked(&self, args: &Json, caller: &Caller) -> Result<(Dir, String, bool), HostError> {
        let wanted = text(args, "path")?;
        let picked = self.picked.lock().unwrap_or_else(PoisonError::into_inner);
        let found = (picked.iter()).find_map(|((session, name), picked)| {
            let rest = wanted.strip_prefix(name.as_str())?;
            (*session == caller.session && (rest.is_empty() || rest.starts_with('/'))).then(|| (picked.clone(), rest))
        });
        let (picked, rest) = found.ok_or_else(|| HostError::denied("the user didn't pick that"))?;
        let open = |folder: &Path| Dir::open_ambient_dir(folder, ambient_authority()).map_err(HostError::failed);
        if picked.path.is_dir() {
            return Ok((open(&picked.path)?, checked(rest.trim_start_matches('/'))?, false));
        }
        match (rest, picked.path.parent(), picked.path.file_name()) {
            ("", Some(folder), Some(name)) => Ok((open(folder)?, name.to_string_lossy().into_owned(), picked.write)),
            _ => Err(HostError::denied("that is a file")),
        }
    }
}

impl Module for Files {
    fn name(&self) -> &'static str {
        "files"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![
            Capability {
                name: "files.read",
                describe: |params| describe(params, Text::new("files_read_all"), Text::new("files_read")),
                risk: |params| if params["scope"] == "own" { Risk::Low } else { Risk::Medium },
            },
            Capability {
                name: "files.write",
                describe: |params| {
                    describe(only_the_chosen(params)?, Text::new("files_write_all"), Text::new("files_write"))
                },
                risk: |params| if params["scope"] == "own" { Risk::Low } else { Risk::High },
            },
            Capability {
                name: "files.delete",
                describe: |params| {
                    describe(only_the_chosen(params)?, Text::new("files_delete_all"), Text::new("files_delete"))
                },
                risk: |params| if params["scope"] == "own" { Risk::Low } else { Risk::High },
            },
            Capability {
                name: "files.pick",
                describe: |params| {
                    only_keys(params, &[])?;
                    Ok(Text::new("files_pick"))
                },
                risk: |_| Risk::Low,
            },
        ]
    }

    fn ops(&self) -> &'static [Op] {
        const fn op(name: &'static str, needs: &'static str) -> Op {
            Op { name, needs: Some(needs) }
        }
        const OPS: &[Op] = &[
            op("list", "files.read"),
            op("stat", "files.read"),
            op("size", "files.read"),
            op("readText", "files.read"),
            op("reveal", "files.read"),
            op("writeText", "files.write"),
            op("remove", "files.delete"),
            op("pick", "files.pick"),
            op("listPicked", "files.pick"),
            op("statPicked", "files.pick"),
            op("readTextPicked", "files.pick"),
            op("writeTextPicked", "files.pick"),
        ];
        OPS
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        if op == "pick" {
            return self.pick(args, caller);
        }
        if let Some(op) = op.strip_suffix("Picked") {
            let (root, path, writable) = self.resolve_picked(args, caller)?;
            return match op {
                "list" => list(&root, &path, text(args, "path")?),
                "stat" => stat(&root, &path, &path),
                "readText" => read(&root, &path, args),
                _ if writable => {
                    let content = content(&path, args)?;
                    write(&root, &path, content).map_err(io).map(|()| Json::Null)
                }
                _ => Err(HostError::denied("that was picked for reading")),
            };
        }
        let (root, path) = self.resolve(args, caller)?;
        let shown = text(args, "path")?.trim_end_matches('/');
        match op {
            "list" => list(&root, &path, shown),
            "stat" => stat(&root, &path, shown),
            "size" => size(&root, &path, caller).map(Json::from),
            "readText" => read(&root, &path, args),
            "writeText" => {
                let content = content(&path, args)?;
                let written = write(&root, &path, content);
                self.with_rights(written, args, (&path, Some(content)), caller)
            }
            "remove" if path.is_empty() => Err(HostError::denied("the folder itself stays")),
            "remove" => self.with_rights(remove(&root, &path), args, (&path, None), caller),
            _ => {
                need_press(caller)?;
                let scope = text(args, "scope")?;
                let number = if scope == "games" { numbered(shown)?.0 } else { 0 };
                self.app.reveal(self.folder(scope, number, &caller.plugin)?.join(path));
                Ok(Json::Null)
            }
        }
    }

    fn open(&self, source: &Json, caller: &Caller) -> Result<std::fs::File, HostError> {
        let (root, path) = if source["scope"] == "picked" {
            let (root, path, _) = self.resolve_picked(source, caller)?;
            (root, path)
        } else {
            self.resolve(source, caller)?
        };
        // A pipe would never answer.
        if !root.metadata(here(&path)).map_err(io)?.is_file() {
            return Err(HostError::invalid("that is no file"));
        }
        Ok(root.open(path).map_err(io)?.into_std())
    }

    fn close(&self, session: u64) {
        self.picked.lock().unwrap_or_else(PoisonError::into_inner).retain(|(owner, _), _| *owner != session);
    }
}

/// `all` for the whole folder, `some` for the paths named.
fn describe(params: &Json, all: Text, some: Text) -> Result<Text, String> {
    only_keys(params, &["scope", "paths"])?;
    let scope = params["scope"].as_str().unwrap_or_default();
    let place = match scope {
        "game" => Text::new("place_game"),
        "launcher" => Text::new("place_launcher"),
        "games" => Text::new("place_games"),
        "shaders" => Text::new("place_shaders"),
        "own" => Text::new("place_own"),
        _ => return Err(format!("there is no scope {scope:?}")),
    };
    let paths = strings(params, "paths")?;
    for path in &paths {
        if checked(path).is_err() {
            return Err(format!("bad path {path:?}"));
        }
    }
    let text = if paths.contains(&"**") { all } else { some.with("paths", paths.join(", ")) };
    Ok(text.with("place", place))
}

/// A change in one of many installations would be easy to get wrong.
fn only_the_chosen(params: &Json) -> Result<&Json, String> {
    if params["scope"] == "games" { Err("`games` is only for reading".into()) } else { Ok(params) }
}

fn not_found(scope: &str) -> HostError {
    HostError::new(ErrorKind::Missing, format!("the folder for {scope:?} was not found"))
}

/// `1/logbackups/a.log`: the second installation, and the path in it.
fn numbered(path: &str) -> Result<(usize, String), HostError> {
    let (number, rest) = path.split_once('/').unwrap_or((path, ""));
    let number = number.parse().map_err(|_| HostError::invalid("a path in `games` begins with a number"))?;
    Ok((number, rest.into()))
}

/// Relative, with `/`, and the same file on every system. Empty is the folder
/// itself. Patterns pass as well.
fn checked(path: &str) -> Result<String, HostError> {
    let bad = || HostError::denied(format!("{path:?} is not a plain relative path"));
    if path.len() > 1000 || path.starts_with('/') {
        return Err(bad());
    }
    let path = path.trim_end_matches('/');
    for part in path.split('/').filter(|_| !path.is_empty()) {
        let stem = part.split('.').next().unwrap_or_default().to_ascii_lowercase();
        let numbered =
            ["com", "lpt"].iter().any(|port| stem.strip_prefix(port).is_some_and(|n| n.chars().count() == 1));
        let device = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul" | "conin$" | "conout$") || numbered;
        let odd = |c: char| c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?');
        // Windows drops trailing dots and spaces.
        if part.is_empty() || part.ends_with(['.', ' ']) || device || part.contains(odd) {
            return Err(bad());
        }
    }
    Ok(path.into())
}

/// `*` stands for any part of one name, `**` for any number of folders and
/// files, none included: `logs/**` is `logs` with all in it.
fn matches(pattern: &str, path: &str) -> bool {
    fn parts(pattern: &[&str], path: &[&str]) -> bool {
        match (pattern.split_first(), path.split_first()) {
            (None, None) => true,
            (Some((&"**", rest)), _) => (0..=path.len()).any(|skipped| parts(rest, &path[skipped..])),
            (Some((first, pattern)), Some((name, path))) => part(first, name) && parts(pattern, path),
            _ => false,
        }
    }
    fn part(pattern: &str, name: &str) -> bool {
        let same = |a: &str, b: &str| if cfg!(windows) { a.to_lowercase() == b.to_lowercase() } else { a == b };
        let Some((before, after)) = pattern.split_once('*') else { return same(pattern, name) };
        let Some((head, tail)) = name.split_at_checked(before.len()) else { return false };
        same(before, head) && tail.char_indices().map(|(i, _)| i).chain([tail.len()]).any(|i| part(after, &tail[i..]))
    }
    fn names(path: &str) -> Vec<&str> {
        path.split('/').filter(|part| !part.is_empty()).collect()
    }
    parts(&names(pattern), &names(path))
}

fn is_program(path: &str) -> bool {
    let extension = path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase());
    extension.is_some_and(|extension| PROGRAMS.contains(&extension.as_str()))
}

fn io(error: std::io::Error) -> HostError {
    let kind = match error.kind() {
        std::io::ErrorKind::NotFound => ErrorKind::Missing,
        std::io::ErrorKind::PermissionDenied => ErrorKind::Denied,
        _ => ErrorKind::Failed,
    };
    HostError::new(kind, error.to_string())
}

fn here(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

fn entry(name: &str, path: String, metadata: &Metadata) -> Json {
    let kind = match metadata.file_type() {
        kind if kind.is_file() => "file",
        kind if kind.is_dir() => "folder",
        _ => "other",
    };
    let modified = metadata.modified().ok().and_then(|time| time.into_std().duration_since(UNIX_EPOCH).ok());
    json!({
        "name": name,
        "path": path,
        "type": kind,
        "size": metadata.len(),
        "modified": modified.map(|time| time.as_millis() as u64).unwrap_or_default(),
    })
}

/// `shown` is the folder's path as the plugin knows it.
fn list(root: &Dir, path: &str, shown: &str) -> Result<Json, HostError> {
    let mut entries = Vec::new();
    for item in root.read_dir(here(path)).map_err(io)? {
        let item = item.map_err(io)?;
        let name = item.file_name().to_string_lossy().into_owned();
        // Gone again, or not ours to see.
        let Ok(metadata) = item.metadata() else { continue };
        if entries.len() == MAX_ENTRIES {
            return Err(HostError::new(ErrorKind::Limit, format!("more than {MAX_ENTRIES} entries")));
        }
        let path = if shown.is_empty() { name.clone() } else { format!("{shown}/{name}") };
        entries.push(entry(&name, path, &metadata));
    }
    Ok(Json::Array(entries))
}

fn stat(root: &Dir, path: &str, shown: &str) -> Result<Json, HostError> {
    match root.metadata(here(path)) {
        Ok(metadata) => Ok(entry(path.rsplit('/').next().unwrap_or_default(), shown.into(), &metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Json::Null),
        Err(error) => Err(io(error)),
    }
}

/// Links count for nothing and are not followed.
fn size(root: &Dir, path: &str, caller: &Caller) -> Result<u64, HostError> {
    if !root.symlink_metadata(here(path)).map_err(io)?.is_dir() {
        return Ok(root.metadata(path).map_err(io)?.len());
    }
    let mut total = 0;
    let mut folders = vec![root.open_dir(here(path)).map_err(io)?];
    while let Some(folder) = folders.pop() {
        if caller.stopped() {
            return Err(HostError::new(ErrorKind::Cancelled, "stopped"));
        }
        for item in folder.entries().map_err(io)?.flatten() {
            let Ok(kind) = item.file_type() else { continue };
            if kind.is_dir() {
                folders.extend(item.open_dir());
            } else if kind.is_file() {
                total += item.metadata().map_or(0, |metadata| metadata.len());
            }
        }
    }
    Ok(total)
}

fn read(root: &Dir, path: &str, args: &Json) -> Result<Json, HostError> {
    let mut file = root.open(path).map_err(io)?;
    let metadata = file.metadata().map_err(io)?;
    if !metadata.is_file() {
        return Err(HostError::invalid("that is not a file"));
    }
    let offset = args["offset"].as_u64().unwrap_or(0).min(metadata.len());
    let length = args["length"].as_u64().unwrap_or(u64::MAX).min(metadata.len() - offset);
    if length > MAX_READ {
        return Err(HostError::new(ErrorKind::Limit, format!("more than {} MB at once", MAX_READ >> 20)));
    }
    file.seek(SeekFrom::Start(offset)).map_err(io)?;
    let mut data = Vec::new();
    file.take(length).read_to_end(&mut data).map_err(io)?;
    let data = data.strip_prefix(b"\xEF\xBB\xBF").filter(|_| offset == 0).map(<[u8]>::to_vec).unwrap_or(data);
    // A plugin may write it back: what is no UTF-8 must come out of it again.
    Ok(Json::String(String::from_utf8(data).unwrap_or_else(|error| decode_all(error.as_bytes()))))
}

/// The text to write, if it may be written there.
fn content<'a>(path: &str, args: &'a Json) -> Result<&'a str, HostError> {
    let content = text(args, "text")?;
    if content.len() > MAX_WRITE {
        return Err(HostError::new(ErrorKind::Limit, format!("more than {} MB", MAX_WRITE >> 20)));
    }
    if path.is_empty() || is_program(path) {
        return Err(HostError::denied("programs and scripts can't be written"));
    }
    Ok(content)
}

fn write(root: &Dir, path: &str, content: &str) -> std::io::Result<()> {
    if let Some((folder, _)) = path.rsplit_once('/') {
        root.create_dir_all(folder)?;
    }
    // Two calls may write the same file at once.
    let mut number = [0; 8];
    getrandom::fill(&mut number).map_err(std::io::Error::other)?;
    let part = format!("{path}.{:016x}.sctoolbox-part", u64::from_le_bytes(number));
    let write = || {
        let mut file = root.open_with(&part, OpenOptions::new().write(true).create_new(true))?;
        file.write_all(&encode_all(content))?;
        // Else the name may be there before the content, when the power goes.
        file.sync_all()
    };
    let done = write().and_then(|()| root.rename(&part, root, path));
    done.inspect_err(|_| {
        // The half-written file is of no use; the first error says why.
        let _ = root.remove_file(&part);
    })
}

fn remove(root: &Dir, path: &str) -> std::io::Result<()> {
    let metadata = match root.symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() { root.remove_dir_all(path) } else { root.remove_file(path) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for (pattern, path, expected) in [
            ("Game.log", "Game.log", true),
            ("Game.log", "Game.log.bak", false),
            ("logbackups/**", "logbackups", true),
            ("logbackups/**", "logbackups/a/b.log", true),
            ("logbackups/**", "logbackups2/a", false),
            ("starcitizen_*/**", "starcitizen_1/x/y", true),
            ("starcitizen_*/**", "other/x", false),
            ("*.cfg", "user.cfg", true),
            ("*.cfg", "data/user.cfg", false),
            ("**", "", true),
            ("**/*.log", "a/b/c.log", true),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "aXcYb", false),
            ("日志*", "日志1", true),
        ] {
            assert_eq!(matches(pattern, path), expected, "{pattern} on {path}");
        }
    }

    #[test]
    fn only_plain_relative_paths() {
        for path in [
            "../x",
            "a/../b",
            "/etc/passwd",
            "C:/x",
            "a\\b",
            "a//b",
            "a/.",
            "x.txt:stream",
            "NUL",
            "com1.log",
            "a. ",
            "a\0b",
        ] {
            assert!(checked(path).is_err(), "{path:?}");
        }
        for path in ["", "a", "a/b.c", "a/", "Star Citizen/日志.log", "command.log", ".hidden"] {
            assert!(checked(path).is_ok(), "{path:?}");
        }
    }
}
