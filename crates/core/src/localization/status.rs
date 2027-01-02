//! A translation in a game folder.

use super::config;
use super::ini::{Content, InputMethod, Notes, input_method_table, read_notes, replace_input_method};
use super::target::{Change, apply};
use super::version::{Language, Version};
use crate::files::{self, resolve};
use anyhow::{Context, Result};
use sctoolbox_text::decode_all;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// What the old app called the player's own file, in each of its languages.
const CUSTOM: [&str; 5] = ["自定义文件", "自訂文件", "Custom Files", "カスタムファイル", "Пользовательские файлы"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Installed {
    /// Nothing; the game has its own.
    #[default]
    BuiltIn,
    /// A file not from us.
    Custom,
    /// A published one, by name.
    Version(String),
}

impl Installed {
    fn from_note(note: Option<&str>) -> Self {
        match note.map(str::trim).filter(|name| !CUSTOM.contains(name)) {
            Some(name) => Self::Version(name.to_owned()),
            None => Self::Custom,
        }
    }

    /// The old app reads this one back.
    pub(super) fn note(&self) -> &str {
        match self {
            Self::Version(name) => name,
            Self::BuiltIn | Self::Custom => CUSTOM[0],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// The game is set to show it.
    pub enabled: bool,
    pub installed: Installed,
    pub advanced: bool,
    /// The community input method's version.
    pub input_method: Option<String>,
    /// By file; no version in the oldest installs.
    pub extensions: BTreeMap<String, Option<String>>,
}

impl Status {
    /// Whether a published translation is installed that is no longer in
    /// `all`, the whole list for its language.
    pub fn is_outdated(&self, all: &[Version]) -> bool {
        matches!(&self.installed, Installed::Version(name)
            if self.enabled && !all.is_empty() && !all.iter().any(|v| v.name == *name))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionUpdate {
    pub file: String,
    pub old: Option<String>,
    pub new: String,
}

/// The installed extensions with another version in `available` (file,
/// version).
pub fn extension_updates<'a>(
    status: &Status,
    available: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<ExtensionUpdate> {
    let changed = |(file, new): (&str, &str)| {
        let old = status.extensions.get(file).filter(|old| old.as_deref() != Some(new))?.clone();
        Some(ExtensionUpdate { file: file.to_owned(), old, new: new.to_owned() })
    };
    available.into_iter().filter_map(changed).collect()
}

/// One language in one game folder (`...\StarCitizen\LIVE`).
#[derive(Debug, Clone)]
pub struct Installation {
    pub game: PathBuf,
    language: Language,
}

impl Installation {
    pub fn new(game: impl Into<PathBuf>, language: Language) -> Self {
        Self { game: game.into(), language }
    }

    pub fn language(&self) -> Language {
        self.language
    }

    pub fn ini_file(&self) -> PathBuf {
        resolve(&self.game, &["data", "Localization", self.language.id(), "global.ini"])
    }

    fn system_file(&self) -> PathBuf {
        resolve(&self.game, &["data", "system.cfg"])
    }

    fn user_file(&self) -> PathBuf {
        resolve(&self.game, &["USER.cfg"])
    }

    pub fn status(&self) -> Result<Status> {
        let system = files::read_text(&self.system_file())?.unwrap_or_default();
        let enabled = config::is_enabled(&system, self.language);
        let Some(text) = files::read_text(&self.ini_file())? else {
            return Ok(Status { enabled, ..Status::default() });
        };
        let Notes { version, advanced, input_method, extensions } = read_notes(&text);
        let extension = |(file, version): (&str, Option<&str>)| (file.to_owned(), version.map(str::to_owned));
        Ok(Status {
            enabled,
            installed: Installed::from_note(version),
            advanced,
            input_method: input_method.map(str::to_owned),
            extensions: extensions.into_iter().map(extension).collect(),
        })
    }

    /// Writes the translation and sets the game to it.
    pub fn install(&self, content: &Content) -> Result<()> {
        let write = Change::Write { path: self.ini_file(), text: content.compose() };
        apply([write].into_iter().chain(self.switch(true)?).collect())
    }

    /// Takes the translation out and sets the game back.
    pub fn uninstall(&self) -> Result<()> {
        // First the setting: without its file the game would show bare keys.
        let remove = Change::Remove { path: self.ini_file() };
        // The game may show another that is installed as well.
        let other = config::shows_other(&self.read_config(&self.system_file())?, self.language);
        let switch = if other { None } else { self.switch(false)? };
        apply(switch.into_iter().chain([remove]).collect())
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        apply(self.switch(enabled)?.into_iter().collect())
    }

    fn switch(&self, enabled: bool) -> Result<Option<Change>> {
        let path = self.system_file();
        let system = self.read_config(&path)?;
        let text = config::with_language(&system, enabled.then_some(self.language));
        let as_wanted = if enabled { config::is_enabled(&system, self.language) } else { text == normal(&system) };
        Ok((!as_wanted).then_some(Change::Write { path, text }))
    }

    /// The installed input method's codes by character, for
    /// [`encode`](super::encode). `None` without one.
    pub fn input_method_codes(&self) -> Result<Option<HashMap<String, String>>> {
        Ok(files::read_text(&self.ini_file())?.as_deref().and_then(input_method_table))
    }

    /// Puts a newer input method into an install that has one. Returns whether
    /// it had.
    pub fn update_input_method(&self, method: &InputMethod) -> Result<bool> {
        let path = self.ini_file();
        let text = self.read_config(&path)?;
        let text = text.trim_start_matches('\u{feff}');
        let Some(text) = replace_input_method(text, method) else { return Ok(false) };
        apply(vec![Change::Write { path, text: format!("\u{feff}{text}") }])?;
        Ok(true)
    }

    /// Whether the player's USER.cfg keeps the game from showing this
    /// language.
    pub fn is_overridden(&self) -> Result<bool> {
        let user = files::read_text(&self.user_file())?;
        Ok(user.is_some_and(|text| config::overrides(&text, self.language)))
    }

    /// The player's USER.cfg, as [`decode_all`] reads it; empty when there
    /// is none.
    pub fn user_config(&self) -> Result<String> {
        self.read_config(&self.user_file())
    }

    /// One to change: the player's other lines stay as they are, to the byte.
    fn read_config(&self, path: &Path) -> Result<String> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(decode_all(&bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn set_user_config(&self, text: String) -> Result<()> {
        apply(vec![Change::Write { path: self.user_file(), text }])
    }

    /// Takes the language out of the player's USER.cfg.
    pub fn clear_override(&self) -> Result<()> {
        let path = self.user_file();
        let text = self.read_config(&path)?;
        if text.is_empty() {
            return Ok(());
        }
        apply(vec![Change::Write { text: config::without_language(&text), path }])
    }
}

/// With the line ends we write.
fn normal(text: &str) -> String {
    text.lines().flat_map(|line| [line, "\n"]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localization::ini::Extension;

    const ZH: Language = Language::Simplified;

    fn game() -> (tempfile::TempDir, Installation) {
        let dir = tempfile::tempdir().unwrap();
        let installation = Installation::new(dir.path().join("LIVE"), ZH);
        (dir, installation)
    }

    fn content() -> Content {
        Content {
            text: "a=一\n".into(),
            version: Some("5.0(PU)_CN_V1".into()),
            input_method: Some(InputMethod { version: "1".into(), table: "A=你".into() }),
            extensions: vec![Extension { file: "ore.ini".into(), version: "1.2".into(), text: "a=+".into() }],
            ..Content::default()
        }
    }

    fn published(names: &[&str]) -> Vec<Version> {
        names.iter().map(|n| Version { name: (*n).into(), ..Version::default() }).collect()
    }

    /// Notepad's mark, and another voice than the one we set.
    #[test]
    fn a_language_set_by_hand_goes_with_its_file() {
        let (_dir, installation) = game();
        installation.install(&content()).unwrap();
        let system = format!("\u{feff}g_language={}\ng_languageAudio=german\n", ZH.id());
        files::write_atomic(&installation.system_file(), system.as_bytes()).unwrap();
        installation.uninstall().unwrap();
        assert!(!files::read_text(&installation.system_file()).unwrap().unwrap_or_default().contains("g_language"));
        files::write_atomic(&installation.user_file(), "\u{feff}g_language=english\na=1\n".as_bytes()).unwrap();
        assert!(installation.is_overridden().unwrap());
        installation.clear_override().unwrap();
        assert!(!installation.is_overridden().unwrap());
    }

    #[test]
    fn nothing_installed() {
        let (dir, installation) = game();
        assert_eq!(installation.status().unwrap(), Status::default());
        installation.uninstall().unwrap();
        // Looking and removing nothing leaves no files.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn installing_and_removing() {
        let (_dir, installation) = game();
        files::write_atomic(&installation.system_file(), b"sys_spec = 4\n").unwrap();
        installation.install(&content()).unwrap();
        let status = installation.status().unwrap();
        assert!(status.enabled && !status.advanced);
        assert_eq!(status.installed, Installed::Version("5.0(PU)_CN_V1".into()));
        assert_eq!(status.input_method.as_deref(), Some("1"));
        assert_eq!(status.extensions, BTreeMap::from([("ore.ini".into(), Some("1.2".into()))]));

        installation.uninstall().unwrap();
        assert_eq!(installation.status().unwrap(), Status::default());
        assert_eq!(files::read_text(&installation.system_file()).unwrap().unwrap(), "sys_spec = 4\n");
    }

    #[test]
    fn removing_one_leaves_another_shown() {
        let (_dir, installation) = game();
        installation.install(&content()).unwrap();
        let other = config::with_language("sys_spec = 4\n", Some(Language::Traditional));
        files::write_atomic(&installation.system_file(), other.as_bytes()).unwrap();
        installation.uninstall().unwrap();
        assert!(!installation.ini_file().exists());
        assert_eq!(files::read_text(&installation.system_file()).unwrap().unwrap(), other);
    }

    #[test]
    fn the_switch_keeps_the_file() {
        let (_dir, installation) = game();
        installation.install(&content()).unwrap();
        installation.set_enabled(false).unwrap();
        let status = installation.status().unwrap();
        assert_eq!((status.enabled, status.installed), (false, Installed::Version("5.0(PU)_CN_V1".into())));
        installation.set_enabled(true).unwrap();
        assert!(installation.status().unwrap().enabled);
    }

    #[test]
    fn own_files_are_custom_whoever_installed_them() {
        let (_dir, installation) = game();
        installation.install(&Content { version: None, ..content() }).unwrap();
        assert_eq!(installation.status().unwrap().installed, Installed::Custom);
        for text in ["a=b\n", "_starcitizen_doctor_localization_version=Custom Files"] {
            std::fs::write(installation.ini_file(), text).unwrap();
            assert_eq!(installation.status().unwrap().installed, Installed::Custom, "{text}");
        }
    }

    #[test]
    fn a_newer_input_method_replaces_only_itself() {
        let (_dir, installation) = game();
        let newer = InputMethod { version: "2".into(), table: "B=好".into() };
        assert!(!installation.update_input_method(&newer).unwrap());
        let advanced = Content { advanced: true, ..content() };
        installation.install(&advanced).unwrap();
        assert!(installation.update_input_method(&newer).unwrap());
        assert_eq!(installation.input_method_codes().unwrap().unwrap()["好"], "B");
        let expected = Content { input_method: Some(newer), ..advanced }.compose();
        assert_eq!(std::fs::read_to_string(installation.ini_file()).unwrap(), expected);
    }

    #[test]
    fn outdated_means_published_and_gone_from_the_list() {
        let version =
            |name: &str, enabled| Status { enabled, installed: Installed::Version(name.into()), ..Status::default() };
        let all = published(&["V2", "V3"]);
        assert!(version("V1", true).is_outdated(&all));
        assert!(!version("V1", false).is_outdated(&all));
        assert!(!version("V2", true).is_outdated(&all));
        // The list failed to load: that says nothing.
        assert!(!version("V1", true).is_outdated(&[]));
        assert!(!Status { enabled: true, installed: Installed::Custom, ..Status::default() }.is_outdated(&all));
    }

    #[test]
    fn extension_updates_name_old_and_new() {
        let extensions = BTreeMap::from([
            ("a.ini".to_owned(), Some("1".to_owned())),
            ("b.ini".to_owned(), Some("1".to_owned())),
            ("c.ini".to_owned(), None),
        ]);
        let status = Status { extensions, ..Status::default() };
        let updates = extension_updates(&status, [("a.ini", "1"), ("b.ini", "2"), ("c.ini", "1"), ("d.ini", "1")]);
        let pairs: Vec<_> = updates.iter().map(|u| (u.file.as_str(), u.old.as_deref(), u.new.as_str())).collect();
        assert_eq!(pairs, [("b.ini", Some("1"), "2"), ("c.ini", None, "1")]);
    }

    #[test]
    fn user_cfg_is_cleaned_on_request() {
        let (dir, installation) = game();
        assert!(!installation.is_overridden().unwrap());
        // Another case than ours, as on a Wine prefix.
        let user = dir.path().join("LIVE/user.cfg");
        files::write_atomic(&user, b"g_language = english\nr_width=1920\n").unwrap();
        assert!(installation.is_overridden().unwrap());
        installation.clear_override().unwrap();
        assert!(!installation.is_overridden().unwrap());
        assert_eq!(std::fs::read_to_string(&user).unwrap(), "r_width=1920\n");
    }

    #[cfg(not(windows))]
    #[test]
    fn existing_folders_are_used_whatever_their_case() {
        let (dir, installation) = game();
        files::write_atomic(&dir.path().join("LIVE/Data/System.cfg"), b"sys_spec=4\n").unwrap();
        installation.install(&content()).unwrap();
        assert!(!dir.path().join("LIVE/data").exists());
        assert!(dir.path().join("LIVE/Data/Localization/chinese_(simplified)/global.ini").exists());
        assert!(installation.status().unwrap().enabled);
    }
}
