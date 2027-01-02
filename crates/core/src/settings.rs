//! This app's settings: one JSON file in its own folder. What the Flutter app
//! had is read from its Hive box once, and never written.

use crate::edition;
use crate::files;
use crate::hive::HiveBox;
use crate::localization::Language;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const FILE: &str = "settings.json";
const OLD_BOX: &str = "app_conf.hive";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `zh_CN`, `en`, …; `None` follows the system.
    pub locale: Option<String>,
    /// The player's own choice of the `StarCitizen` folder.
    pub game_folder: Option<PathBuf>,
    /// The folder the RSI Launcher is in.
    pub launcher_folder: Option<PathBuf>,
    pub wine: Wine,
    /// Looks host names up with a public service instead of the system's.
    pub internal_dns: bool,
    pub still_background: bool,
    /// The version of the announcement that was closed last.
    pub closed_placard: Option<String>,
    /// Random; tells installs apart in the usage count.
    pub install_id: Option<String>,
    pub localization: Localization,
    pub input_method: InputMethod,
    pub downloads: Downloads,
    /// The player typed that this program is free.
    pub knows_it_is_free: bool,
    /// The newest terms the player agreed to; 0 is none.
    pub terms_version: u64,
    /// The newest notice on translated web pages the player agreed to; 0 is none.
    pub web_notice: u64,
    /// The newest first-run guide the player went through; 0 is none.
    pub guide_version: u64,
    /// Names the player gave to joysticks.
    pub joystick_aliases: BTreeMap<String, String>,
    /// The Flutter app's settings were looked for.
    pub old_settings_imported: bool,
    /// Keys of other versions, kept as they are.
    #[serde(flatten)]
    other: Map<String, Value>,
}

/// What the player set for the game's Wine or Proton; the rest is found.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wine {
    pub prefix: Option<PathBuf>,
    /// `drive_c/users/<name>` of whoever plays.
    pub user: Option<PathBuf>,
    /// The command that starts the RSI Launcher.
    pub launch: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Localization {
    pub language: Language,
    /// The files picked last.
    pub extensions: Vec<String>,
    pub number_vehicles: bool,
    /// Keys, in the player's order.
    pub vehicle_order: Vec<String>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

/// The window that writes for the game's chat.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputMethod {
    /// Copies by itself when the player stops typing.
    pub auto_copy: bool,
    /// A key for it in every program.
    pub hotkey_enabled: bool,
    /// `ctrl+alt+enter`; `None` is the one it comes with.
    pub hotkey: Option<String>,
    /// Adds the line in English.
    pub translate: bool,
    /// Translates without XNNPACK, which not every computer gets on with.
    pub without_xnnpack: bool,
    pub quick: QuickInput,
    #[serde(flatten)]
    other: Map<String, Value>,
}

/// The field over the game that writes into its chat, on Windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickInput {
    pub enabled: bool,
    /// `None` is the one it comes with.
    pub hotkey: Option<Keys>,
    pub game_only: bool,
    /// Presses Enter after the text.
    pub send: bool,
    pub chat: Chat,
    /// Where the player left it, in pixels of the screen.
    pub position: Option<(i32, i32)>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Default for QuickInput {
    fn default() -> Self {
        Self {
            enabled: false,
            hotkey: None,
            game_only: true,
            send: true,
            chat: Chat::Open,
            position: None,
            other: Map::new(),
        }
    }
}

/// A key by Windows' code, and what is held with it. The Flutter app wrote the
/// same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keys {
    pub vk: u32,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub win: bool,
}

/// Who opens the game's chat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Chat {
    /// Enter before the text does.
    #[default]
    Open,
    /// The player did, and it opens again after sending.
    KeepOpen,
    /// The player did; sending closes it.
    Close,
}

/// In bytes a second; 0 is no limit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Downloads {
    pub upload_limit: u64,
    pub download_limit: u64,
    #[serde(flatten)]
    other: Map<String, Value>,
}

/// This app's folder: settings, downloads, logs. The Store's edition has it in
/// its package: in %APPDATA% Windows would write changes to files of the other
/// edition and keep new files elsewhere, where the file manager doesn't see them.
pub fn folder() -> Option<PathBuf> {
    if let Some(family) = edition::family() {
        return Some(packages()?.join(family).join("LocalState/SCToolBox"));
    }
    Some(data_folder()?.join(if cfg!(windows) { "SCToolBox" } else { "sctoolbox" }))
}

fn absolute(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from).filter(|path| path.is_absolute())
}

fn packages() -> Option<PathBuf> {
    Some(absolute("LOCALAPPDATA")?.join("Packages"))
}

fn data_folder() -> Option<PathBuf> {
    if cfg!(windows) {
        return absolute("APPDATA");
    }
    absolute("XDG_DATA_HOME").or_else(|| Some(absolute("HOME")?.join(".local/share")))
}

/// What the Flutter app kept beside its settings: downloads, models.
pub fn old_folder() -> Option<PathBuf> {
    Some(old_box()?.parent()?.parent()?.to_owned())
}

/// The Flutter app's box: that of the same edition, else of the other.
pub fn old_box() -> Option<PathBuf> {
    let data = data_folder()?;
    if !cfg!(windows) {
        return newest_box(&[data.join("com.starcitizen_doctor/db")]);
    }
    // Windows gives store apps a copy of %APPDATA%.
    let copy = packages().map(|packages| packages.join("56575xkeyC.MSE_bsn1nexg8e4qe/LocalCache/Roaming"));
    let [own, other] = old_databases(&data, copy.as_deref(), edition::is_store());
    newest_box(&own).or_else(|| newest_box(&other))
}

/// Where the Flutter app had its databases on Windows: of the same edition, and
/// of the other. Its last versions for the Store had `db_store`.
fn old_databases(data: &Path, copy: Option<&Path>, store: bool) -> [Vec<PathBuf>; 2] {
    let app = Path::new("com.xkeyc.tools.starcitizen.doctor/starcitizen_doctor");
    let all = |name: &str| {
        [Some(data), copy].into_iter().flatten().map(|folder| folder.join(app).join(name)).collect::<Vec<_>>()
    };
    if store {
        return [all("db_store"), all("db")];
    }
    let own = data.join(app).join("db");
    let other = all("db_store").into_iter().chain(all("db")).filter(|path| *path != own).collect();
    [vec![own], other]
}

fn newest_box(databases: &[PathBuf]) -> Option<PathBuf> {
    let boxes = databases.iter().map(|folder| folder.join(OLD_BOX));
    boxes.filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path))).max().map(|(_, path)| path)
}

impl Settings {
    /// The settings in `folder`, or new ones. A file that is no settings is
    /// moved aside, to the path returned with them.
    pub fn load(folder: &Path) -> Result<(Self, Option<PathBuf>)> {
        let path = folder.join(FILE);
        let Some(text) = files::read_text(&path)? else { return Ok(Default::default()) };
        let error = match serde_json::from_str(&text) {
            Ok(settings) => return Ok((settings, None)),
            Err(error) => error,
        };
        let taken = |n: &u32| folder.join(format!("settings.broken-{n}.json")).exists();
        let number = (1..).find(|n| !taken(n)).unwrap_or(1);
        let aside = folder.join(format!("settings.broken-{number}.json"));
        tracing::warn!("{} is broken ({error}), moving it to {}", path.display(), aside.display());
        std::fs::rename(&path, &aside).with_context(|| format!("moving {} aside", path.display()))?;
        Ok((Self::default(), Some(aside)))
    }

    pub fn save(&self, folder: &Path) -> Result<()> {
        files::write_atomic(&folder.join(FILE), &serde_json::to_vec_pretty(self)?)
    }

    /// Takes over what the Flutter app had, the first time only. Returns its
    /// keys that were used.
    pub fn import_old(&mut self, old_box: Option<&Path>) -> Result<Vec<&'static str>> {
        if self.old_settings_imported {
            return Ok(Vec::new());
        }
        let old = old_box.map(HiveBox::read).transpose()?.flatten();
        self.old_settings_imported = true;
        Ok(old.map_or_else(Vec::new, |old| self.take_over(&old)))
    }

    fn take_over(&mut self, old: &HiveBox) -> Vec<&'static str> {
        let text = |key| old.string(key).map(str::trim).filter(|text| !text.is_empty());
        let limit = |key| text(key).map(parse_limit);
        let mut used = Vec::new();
        let mut take = |key: &'static str, found: bool| {
            if found {
                used.push(key);
            }
        };
        take("app_locale", set(&mut self.locale, text("app_locale").map(|v| Some(v.to_owned()))));
        take("custom_game_path", set(&mut self.game_folder, text("custom_game_path").map(|v| Some(v.into()))));
        take(
            "custom_launcher_path",
            set(&mut self.launcher_folder, text("custom_launcher_path").map(|v| Some(v.into()))),
        );
        take("isUseInternalDNS", set(&mut self.internal_dns, old.bool("isUseInternalDNS")));
        take("install_id", set(&mut self.install_id, text("install_id").map(|v| Some(v.to_owned()))));
        let localization = &mut self.localization;
        let language = text("localization_selectedLanguage").and_then(Language::from_id);
        take("localization_selectedLanguage", set(&mut localization.language, language));
        take("localization_extensions", set(&mut localization.extensions, old.strings("localization_extensions")));
        take("vehicle_sorting", set(&mut localization.number_vehicles, old.bool("vehicle_sorting")));
        take("sorted_vehicles", set(&mut localization.vehicle_order, old.strings("sorted_vehicles")));
        take("enableAutoCopy", set(&mut self.input_method.auto_copy, old.bool("enableAutoCopy")));
        take("isEnableAutoTranslate_v2", set(&mut self.input_method.translate, old.bool("isEnableAutoTranslate_v2")));
        let without = old.bool("isEnableOnnxXnnPack").map(|with| !with);
        take("isEnableOnnxXnnPack", set(&mut self.input_method.without_xnnpack, without));
        let quick = &mut self.input_method.quick;
        let entry = |key| old.entries.get(key).cloned();
        take("input_method_hotkey_enabled", set(&mut quick.enabled, old.bool("input_method_hotkey_enabled")));
        let keys = entry("input_method_hotkey").and_then(|keys| serde_json::from_value(keys).ok());
        take("input_method_hotkey", set(&mut quick.hotkey, keys.map(Some)));
        take("input_method_hotkey_game_only", set(&mut quick.game_only, old.bool("input_method_hotkey_game_only")));
        take("input_method_hotkey_auto_send", set(&mut quick.send, old.bool("input_method_hotkey_auto_send")));
        let chat = text("input_method_hotkey_chat_mode").and_then(|mode| match mode {
            "openBeforeSend" => Some(Chat::Open),
            "keepOpen" => Some(Chat::KeepOpen),
            "closeAfterSend" => Some(Chat::Close),
            _ => None,
        });
        take("input_method_hotkey_chat_mode", set(&mut quick.chat, chat));
        let position = entry("input_method_hotkey_window_pos").and_then(|place| serde_json::from_value(place).ok());
        take("input_method_hotkey_window_pos", set(&mut quick.position, position.map(Some)));
        let guide = old.entries.get("guide_version").and_then(Value::as_u64);
        take("guide_version", set(&mut self.guide_version, guide));
        let free = old.bool("splash_free_software_notice_accepted");
        take("splash_free_software_notice_accepted", set(&mut self.knows_it_is_free, free));
        let terms = old.entries.get("splash_alert_info_version").and_then(Value::as_u64);
        take("splash_alert_info_version", set(&mut self.terms_version, terms));
        let web = old.entries.get("skip_web_localization_tip_version").and_then(Value::as_u64);
        take("skip_web_localization_tip_version", set(&mut self.web_notice, web));
        take("downloader_up_limit", set(&mut self.downloads.upload_limit, limit("downloader_up_limit")));
        take("downloader_down_limit", set(&mut self.downloads.download_limit, limit("downloader_down_limit")));
        let aliases = old.entries.get("keybinding_joystick_alias").and_then(Value::as_object).map(|aliases| {
            let alias = |(key, name): (&String, &Value)| Some((key.clone(), name.as_str()?.to_owned()));
            aliases.iter().filter_map(alias).collect()
        });
        take("keybinding_joystick_alias", set(&mut self.joystick_aliases, aliases));
        used
    }
}

fn set<T>(setting: &mut T, value: Option<T>) -> bool {
    let found = value.is_some();
    if let Some(value) = value {
        *setting = value;
    }
    found
}

/// A speed as the player types it, in bytes: `100k`, `10m`. Anything else is
/// no limit.
pub fn parse_limit(text: &str) -> u64 {
    let text = text.trim().to_lowercase();
    let (number, unit) = match text.as_bytes().last() {
        Some(b'k') => (&text[..text.len() - 1], 1 << 10),
        Some(b'm') => (&text[..text.len() - 1], 1 << 20),
        _ => (text.as_str(), 1),
    };
    number.parse::<u64>().unwrap_or(0).saturating_mul(unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    fn old(entries: Value) -> HiveBox {
        HiveBox { entries: serde_json::from_value(entries).unwrap(), ..HiveBox::default() }
    }

    #[test]
    fn saving_keeps_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let (new, aside) = Settings::load(dir.path()).unwrap();
        assert_eq!((new, aside), (Settings::default(), None));
        let text = r#"{"locale":"en","future":[1],"localization":{"number_vehicles":true,"later":{"a":1}}}"#;
        std::fs::write(dir.path().join(FILE), text).unwrap();
        let (mut settings, _) = Settings::load(dir.path()).unwrap();
        assert!(settings.localization.number_vehicles);
        settings.downloads.upload_limit = 5;
        settings.save(dir.path()).unwrap();
        assert_eq!(Settings::load(dir.path()).unwrap().0, settings);
        let saved: Value = serde_json::from_slice(&std::fs::read(dir.path().join(FILE)).unwrap()).unwrap();
        assert_eq!(saved["future"], json!([1]));
        assert_eq!(saved["localization"]["later"], json!({"a": 1}));
        assert_eq!(saved["localization"]["language"], json!("chinese_(simplified)"));
    }

    #[test]
    fn a_broken_file_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        for (number, text) in [(1, "{\"locale\":"), (2, ""), (3, "{\"internal_dns\":\"yes\"}")] {
            std::fs::write(dir.path().join(FILE), text).unwrap();
            let (settings, aside) = Settings::load(dir.path()).unwrap();
            assert_eq!(settings, Settings::default());
            let aside = aside.unwrap();
            assert!(aside.ends_with(format!("settings.broken-{number}.json")));
            assert_eq!(std::fs::read_to_string(aside).unwrap(), text);
            assert!(!dir.path().join(FILE).exists());
        }
    }

    #[test]
    fn takes_over_the_flutter_apps_settings() {
        let mut settings = Settings::default();
        let used = settings.take_over(&old(json!({
            "app_locale": "zh_TW",
            "custom_game_path": "/games/StarCitizen",
            "custom_launcher_path": "",
            "isUseInternalDNS": true,
            "install_id": "0000",
            "localization_selectedLanguage": "chinese_(traditional)",
            "localization_extensions": ["a.ini"],
            "vehicle_sorting": true,
            "sorted_vehicles": ["vehicle_NameA"],
            "downloader_up_limit": "100k",
            "downloader_down_limit": "",
            "keybinding_joystick_alias": {"{GUID}": "左手"},
            "enableAutoCopy": true,
            "guide_version": 1,
            "skip_web_localization_tip_version": 2,
            "splash_free_software_notice_accepted": true,
            "splash_alert_info_version": 1,
            "throttling": 3,
        })));
        assert_eq!(used.len(), 15);
        assert!(!used.contains(&"custom_launcher_path") && !used.contains(&"downloader_down_limit"));
        assert_eq!(settings.locale.as_deref(), Some("zh_TW"));
        assert_eq!(settings.game_folder.as_deref(), Some(Path::new("/games/StarCitizen")));
        assert_eq!(settings.launcher_folder, None);
        assert_eq!(settings.localization.language, Language::Traditional);
        assert_eq!(settings.localization.vehicle_order, ["vehicle_NameA"]);
        assert_eq!((settings.downloads.upload_limit, settings.downloads.download_limit), (102_400, 0));
        assert_eq!(settings.joystick_aliases["{GUID}"], "左手");
        assert!(settings.input_method.auto_copy);
        assert_eq!((settings.guide_version, settings.web_notice), (1, 2));
        assert!(settings.knows_it_is_free && settings.terms_version == 1);
    }

    #[test]
    fn takes_over_quick_input_and_translation() {
        let mut settings = Settings::default();
        assert!(!settings.input_method.quick.enabled && settings.input_method.quick.game_only);
        let used = settings.take_over(&old(json!({
            "isEnableAutoTranslate_v2": true,
            "isEnableOnnxXnnPack": false,
            "input_method_hotkey_enabled": true,
            "input_method_hotkey": {"vk": 119, "ctrl": false, "alt": false, "shift": true, "win": false},
            "input_method_hotkey_game_only": false,
            "input_method_hotkey_auto_send": false,
            "input_method_hotkey_chat_mode": "keepOpen",
            "input_method_hotkey_window_pos": [-40, 900],
        })));
        assert_eq!(used.len(), 8);
        let now = &settings.input_method;
        assert!(now.translate && now.without_xnnpack);
        let quick = QuickInput {
            enabled: true,
            hotkey: Some(Keys { vk: 119, ctrl: false, alt: false, shift: true, win: false }),
            game_only: false,
            send: false,
            chat: Chat::KeepOpen,
            position: Some((-40, 900)),
            other: Map::new(),
        };
        assert_eq!(now.quick, quick);
        let saved = serde_json::to_string(&settings).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&saved).unwrap(), settings);

        let odd = json!({"input_method_hotkey": {"vk": "F8"}, "input_method_hotkey_window_pos": [1],
            "input_method_hotkey_chat_mode": "other"});
        assert!(Settings::default().take_over(&old(odd)).is_empty());
    }

    #[test]
    fn odd_values_are_left_out() {
        let mut settings = Settings::default();
        let used = settings.take_over(&old(json!({
            "app_locale": null, "isUseInternalDNS": "yes", "localization_selectedLanguage": "klingon", "sorted_vehicles": 1,
        })));
        assert!(used.is_empty());
        assert_eq!(settings, Settings::default());
    }

    /// The box Hive itself wrote is read once, and its folder stays as it is.
    #[test]
    fn importing_reads_once_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old/db"), dir.path().join("new"));
        std::fs::create_dir_all(&old).unwrap();
        let path = old.join(OLD_BOX);
        std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/app_conf.hive"), &path).unwrap();
        let state = || {
            let entry = |e: std::io::Result<std::fs::DirEntry>| {
                let path = e.unwrap().path();
                (path.clone(), std::fs::read(&path).unwrap(), path.metadata().unwrap().modified().unwrap())
            };
            std::fs::read_dir(&old).unwrap().map(entry).collect::<Vec<_>>()
        };
        let before = state();

        let (mut settings, _) = Settings::load(&new).unwrap();
        let used = settings.import_old(Some(&path)).unwrap();
        let expected =
            ["app_locale", "custom_game_path", "isUseInternalDNS", "localization_extensions", "guide_version"];
        assert_eq!(used, expected);
        assert_eq!(settings.localization.extensions, ["mission_hint.ini", "ore_info.ini"]);
        settings.locale = Some("en".into());
        settings.save(&new).unwrap();

        let (mut again, _) = Settings::load(&new).unwrap();
        assert!(again.import_old(Some(&path)).unwrap().is_empty());
        assert_eq!(again.locale.as_deref(), Some("en"));
        assert_eq!(state(), before);
    }

    #[test]
    fn nothing_to_import_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        for path in [None, Some(dir.path().join("db/app_conf.hive"))] {
            let mut settings = Settings::default();
            assert!(settings.import_old(path.as_deref()).unwrap().is_empty());
            assert!(settings.old_settings_imported);
        }
    }

    #[test]
    fn an_edition_takes_over_its_own_box_first() {
        let dir = tempfile::tempdir().unwrap();
        let (data, copy) = (dir.path().join("data"), dir.path().join("copy"));
        let taken = |store: bool| {
            let [own, other] = old_databases(&data, Some(&copy), store);
            newest_box(&own).or_else(|| newest_box(&other))
        };
        let app = "com.xkeyc.tools.starcitizen.doctor/starcitizen_doctor";
        let put = |folder: &Path, name: &str, age: u64| {
            let path = folder.join(app).join(name).join(OLD_BOX);
            files::write_atomic(&path, b"").unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
            Some(path)
        };
        assert_eq!((taken(true), taken(false)), (None, None));
        let installer = put(&data, "db", 30);
        assert_eq!((taken(true), taken(false)), (installer.clone(), installer.clone()));
        let old_store = put(&copy, "db", 20);
        assert_eq!((taken(true), taken(false)), (old_store, installer.clone()));
        let store = put(&copy, "db_store", 40);
        assert_eq!((taken(true), taken(false)), (store, installer.clone()));
        let newer = put(&data, "db_store", 10);
        assert_eq!((taken(true), taken(false)), (newer, installer));
    }

    #[test]
    fn limits_as_typed() {
        for (text, bytes) in [("", 0), ("0", 0), ("1", 1), ("100k", 102_400), (" 10M ", 10_485_760), ("k", 0), ("x", 0)]
        {
            assert_eq!(parse_limit(text), bytes, "{text}");
        }
    }
}
