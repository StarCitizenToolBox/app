//! The game's folder (`...\StarCitizen\LIVE`): what the tool reads from it
//! and writes to it.

use super::input::{Device, product_name};
use super::profile::DefaultProfile;
use super::rebinds::ProfileDocument;
use crate::files;
use crate::p4k::Archive;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// How files get into the game's folder, those that belong together at once:
/// [`files::write_all`], or that and something for when it fails.
pub type Put<'a> = &'a dyn Fn(&[(PathBuf, Vec<u8>)]) -> Result<()>;

/// Why writing into the game's folder failed.
#[derive(Debug)]
pub enum SaveError {
    /// The folder belongs to an administrator.
    AccessDenied(anyhow::Error),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for SaveError {
    fn from(error: anyhow::Error) -> Self {
        let denied = |cause: &(dyn std::error::Error + 'static)| {
            let io = cause.downcast_ref::<std::io::Error>();
            io.is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
        };
        if error.chain().any(denied) { Self::AccessDenied(error) } else { Self::Other(error) }
    }
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::AccessDenied(error) | Self::Other(error)) = self;
        write!(f, "{error:#}")
    }
}

impl std::error::Error for SaveError {}

const DEFAULT_PROFILE: &str = r"Data\Libs\Config\defaultProfile.xml";
const ENGLISH: &str = r"Data\Localization\english\global.ini";
const PRESETS: &str = r"libs\config\mappings\";

/// What the game says about its actions.
#[derive(Debug, Clone, Default)]
pub struct GameData {
    pub profile: DefaultProfile,
    /// global.ini by lower-case key: the game's language over English.
    strings: HashMap<String, String>,
    pub language: String,
    pub version: String,
}

impl GameData {
    /// From file contents; `localized` goes over `english`.
    pub fn parse(profile: &str, english: &str, localized: Option<&str>) -> Result<Self> {
        let mut strings = parse_ini(english);
        strings.extend(localized.map(parse_ini).unwrap_or_default());
        Ok(Self { profile: DefaultProfile::parse(profile)?, strings, ..Self::default() })
    }

    /// The text for an `@ui_xxx` key, if the game has one.
    pub fn text(&self, key: &str) -> Option<String> {
        let key = key.trim().trim_start_matches('@');
        let key = key.split(',').next().unwrap_or(key).to_lowercase();
        let text = self.strings.get(&key)?;
        (!text.trim().is_empty()).then(|| text.replace("\\n", "\n"))
    }
}

fn parse_ini(text: &str) -> HashMap<String, String> {
    let entry = |line: &str| {
        let (key, value) = line.split_once('=')?;
        // Keys may carry a suffix: `ui_CIMiningMode,P=Toggle Mining Mode`.
        let key = key.split(',').next().unwrap_or(key).trim().to_lowercase();
        (!key.is_empty()).then(|| (key, value.to_owned()))
    };
    text.lines().filter_map(entry).collect()
}

/// One of the game's own layouts.
#[derive(Debug, Clone)]
pub struct Preset {
    pub file_name: String,
    /// Localization keys.
    pub label: String,
    pub description: String,
    pub document: ProfileDocument,
}

impl Preset {
    pub fn name(&self, data: &GameData) -> String {
        let profile = || self.document.attribute("profileName").filter(|n| !n.is_empty()).map(str::to_owned);
        data.text(&self.label).or_else(profile).unwrap_or_else(|| self.file_name.clone())
    }

    /// The sticks it was made for, by number.
    pub fn joysticks(&self) -> BTreeMap<u32, String> {
        let options = self.document.options().into_iter().filter(|o| o.device == Device::Joystick);
        options.filter_map(|o| Some((o.instance, product_name(&o.product?).to_owned()))).collect()
    }
}

#[derive(Debug, Clone)]
pub struct Repository {
    game: PathBuf,
    cache: PathBuf,
}

impl Repository {
    /// `cache` is the app's own folder; what is unpacked from Data.p4k is kept
    /// there by channel and game version.
    pub fn new(game: impl Into<PathBuf>, cache: impl Into<PathBuf>) -> Self {
        Self { game: game.into(), cache: cache.into() }
    }

    /// The installation.
    pub fn game(&self) -> &Path {
        &self.game
    }

    /// `LIVE`, `PTU`, …
    pub fn channel(&self) -> String {
        self.game.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// The same for a channel next to this one.
    pub fn sibling(&self, channel: &str) -> Self {
        Self { game: self.game.with_file_name(channel), cache: self.cache.clone() }
    }

    /// The installed channels, this one first.
    pub fn channels(&self) -> Vec<String> {
        let own = self.channel();
        let entries = self.game.parent().and_then(|dir| std::fs::read_dir(dir).ok());
        let mut others: Vec<String> = entries
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().join("Data.p4k").exists() || e.path().join("user").is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| *name != own && !name.starts_with('.'))
            .collect();
        others.sort();
        others.insert(0, own);
        others
    }

    fn user_dir(&self) -> PathBuf {
        files::resolve(&self.game, &["user", "client", "0"])
    }

    pub fn action_maps_file(&self) -> PathBuf {
        files::resolve(&self.user_dir(), &["Profiles", "default", "actionmaps.xml"])
    }

    pub fn backup_dir(&self) -> PathBuf {
        files::resolve(&self.user_dir(), &["Profiles", "default", "sctoolbox_backup"])
    }

    pub fn layouts_dir(&self) -> PathBuf {
        files::resolve(&self.user_dir(), &["Controls", "Mappings"])
    }

    pub fn layout_file(&self, name: &str) -> PathBuf {
        self.layouts_dir().join(format!("{name}.xml"))
    }

    /// Reads what the game says about its actions. `unpacking` is called when
    /// that needs Data.p4k, which takes a while.
    pub fn load(&self, unpacking: impl FnOnce()) -> Result<GameData> {
        let archive = self.game.join("Data.p4k");
        let cache = self.cache_dir(&archive)?;
        let (profile, english) = (cache.join("defaultProfile.xml"), cache.join("global_english.ini"));
        if !profile.exists() || !english.exists() {
            unpacking();
            let archive = Archive::open(&archive)?;
            files::write_atomic(&profile, &archive.read(DEFAULT_PROFILE)?)?;
            files::write_atomic(&english, &archive.read(ENGLISH)?)?;
            drop_other_versions(&cache);
        }
        let text = |path: &Path| files::read_text(path)?.with_context(|| format!("{} is gone", path.display()));
        let language = self.language();
        let localized = match language.as_str() {
            "english" => None,
            other => files::read_text(&self.game.join("data/Localization").join(other).join("global.ini"))?,
        };
        let mut data = GameData::parse(&text(&profile)?, &text(&english)?, localized.as_deref())?;
        data.language = language;
        data.version = self.version().unwrap_or_default();
        Ok(data)
    }

    /// The game's English texts, unpacked once per version.
    pub fn english(&self, unpacking: impl FnOnce()) -> Result<String> {
        let archive = self.game.join("Data.p4k");
        let cache = self.cache_dir(&archive)?;
        let english = cache.join("global_english.ini");
        if !english.exists() {
            unpacking();
            files::write_atomic(&english, &Archive::open(&archive)?.read(ENGLISH)?)?;
            drop_other_versions(&cache);
        }
        files::read_text(&english)?.with_context(|| format!("{} is gone", english.display()))
    }

    /// The game's own layouts, unpacked once per version.
    pub fn presets(&self, unpacking: impl FnOnce()) -> Result<Vec<Preset>> {
        let archive = self.game.join("Data.p4k");
        let dir = self.cache_dir(&archive)?.join("presets");
        let done = dir.join(".done");
        if !done.exists() {
            unpacking();
            let archive = Archive::open(&archive)?;
            let wanted = |name: &&str| name.contains(PRESETS) && name.ends_with(".xml");
            let names: Vec<String> = archive.names().filter(wanted).map(str::to_owned).collect();
            for name in names {
                let file = name.rsplit('\\').next().unwrap_or(&name);
                files::write_atomic(&dir.join(file), &archive.read(&name)?)?;
            }
            files::write_atomic(&done, b"ok")?;
        }
        let mut presets: Vec<Preset> = xml_files(&dir)?.iter().filter_map(|path| read_preset(path)).collect();
        presets.sort_by(|a, b| a.file_name.cmp(&b.file_name));
        Ok(presets)
    }

    fn cache_dir(&self, archive: &Path) -> Result<PathBuf> {
        let about = std::fs::metadata(archive).with_context(|| format!("no {}", archive.display()))?;
        let version = format!("{}_{}", about.len(), millis(about.modified()?));
        Ok(self.cache.join("keybinding_cache").join(self.channel()).join(version))
    }

    /// The live profile's text; `None` before the game wrote one.
    pub fn action_maps_text(&self) -> Result<Option<String>> {
        files::read_text(&self.action_maps_file())
    }

    /// Writes the live profile after copying the current one to the backups.
    /// Returns where.
    pub fn write_action_maps(&self, document: &ProfileDocument, put: Put) -> Result<Option<PathBuf>, SaveError> {
        let file = self.action_maps_file();
        let backup = match std::fs::read(&file) {
            Ok(current) => {
                let name = format!("actionmaps_{}.xml", timestamp(SystemTime::now()));
                Some((self.backup_dir().join(name), current))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(anyhow::Error::new(error).context(format!("backing up {}", file.display())).into());
            }
        };
        let to = backup.as_ref().map(|(to, _)| to.clone());
        put(&backup.into_iter().chain([(file, document.to_xml()?.into_bytes())]).collect::<Vec<_>>())?;
        Ok(to)
    }

    pub fn write_layout(&self, name: &str, xml: &str, put: Put) -> Result<PathBuf, SaveError> {
        let file = self.layout_file(name);
        put(&[(file.clone(), xml.as_bytes().to_vec())])?;
        Ok(file)
    }

    pub fn read_document(path: &Path) -> Result<ProfileDocument> {
        ProfileDocument::parse(&files::read_text(path)?.with_context(|| format!("no {}", path.display()))?)
    }

    /// Newest first.
    pub fn layouts(&self) -> Result<Vec<PathBuf>> {
        newest_first(&self.layouts_dir())
    }

    /// Newest first.
    pub fn backups(&self) -> Result<Vec<PathBuf>> {
        newest_first(&self.backup_dir())
    }

    fn language(&self) -> String {
        let set = |file: &str| {
            let text = files::read_text(&self.game.join(file)).ok()??;
            let value = |line: &str| {
                let (key, value) = line.split_once('=')?;
                (key.trim() == "g_language").then(|| value.trim().to_lowercase())
            };
            text.lines().find_map(value).filter(|v| !v.is_empty())
        };
        set("user.cfg").or_else(|| set("USER.cfg")).or_else(|| set("data/system.cfg")).unwrap_or("english".into())
    }

    fn version(&self) -> Option<String> {
        let text = files::read_text(&self.game.join("build_manifest.id")).ok()??;
        let manifest: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(manifest["Data"]["Version"].as_str()?.to_owned())
    }
}

fn read_preset(path: &Path) -> Option<Preset> {
    let document = Repository::read_document(path)
        .inspect_err(|error| tracing::warn!(%error, path = %path.display(), "preset skipped"))
        .ok()?;
    let header = |name| document.header(name).unwrap_or_default().to_owned();
    let file_name = path.file_name()?.to_string_lossy().into_owned();
    Some(Preset { label: header("label"), description: header("description"), file_name, document })
}

fn millis(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis())
}

/// UTC, fit for a file name: `2026-01-02T03-10-00-123Z`. The milliseconds
/// keep two saves in a row apart.
fn timestamp(time: SystemTime) -> String {
    let millis = millis(time);
    let (seconds, millis) = (millis / 1000, millis % 1000);
    let (days, second) = (seconds / 86400, seconds % 86400);
    // Howard Hinnant's civil_from_days: years that start in March.
    let shifted = days + 719_468;
    let (era, day) = (shifted / 146_097, shifted % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u128::from(month <= 2);
    let (hour, minute, second) = (second / 3600, second / 60 % 60, second % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}-{millis:03}Z")
}

fn xml_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("listing {}", dir.display())),
    };
    let paths = entries.filter_map(Result::ok).map(|e| e.path());
    Ok(paths.filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("xml"))).collect())
}

fn newest_first(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = xml_files(dir)?;
    let modified = |path: &PathBuf| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    files.sort_by_key(|path| (std::cmp::Reverse(modified(path)), std::cmp::Reverse(path.clone())));
    Ok(files)
}

/// What earlier game versions left in the cache.
fn drop_other_versions(keep: &Path) {
    let entries = keep.parent().and_then(|dir| std::fs::read_dir(dir).ok());
    for entry in entries.into_iter().flatten().filter_map(Result::ok).filter(|e| e.path() != keep) {
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(%error, path = %entry.path().display(), "old cache not removed");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use super::*;

    /// A game folder whose Data.p4k counts as unpacked already.
    pub fn fake_game() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("LIVE");
        let write = |path: PathBuf, text: &[u8]| files::write_atomic(&path, text).unwrap();
        write(game.join("Data.p4k"), b"not a real archive");
        write(game.join("build_manifest.id"), br#"{"Data": {"Version": "4.9.186.58667"}}"#);
        write(game.join("data/system.cfg"), "sys_spec=4\ng_language=chinese_(simplified)\n".as_bytes());
        write(
            game.join("data/Localization/chinese_(simplified)/global.ini"),
            "ui_CIStrafeUp=平移：向上（绝对值）\nui_l=着陆系统（切换）\n".as_bytes(),
        );
        write(
            game.join("user/client/0/Profiles/default/actionmaps.xml"),
            include_bytes!("../../tests/fixtures/actionmaps.xml"),
        );
        let repository = Repository::new(&game, dir.path().join("support"));
        let cache = repository.cache_dir(&game.join("Data.p4k")).unwrap();
        write(cache.join("defaultProfile.xml"), include_bytes!("../../tests/fixtures/defaultProfile.xml"));
        write(
            cache.join("global_english.ini"),
            "\u{feff}ui_CIStrafeUp,P=Strafe Up\nui_j=Jump\\nnow\nui_CGSpaceFlightMovement=Flight - Movement\n\
             ui_CCSpaceFlight=Flight\nui_t=Vehicles - Targeting\nui_a=Lock\nui_b=Pin\nui_empty= \n\
             ui_CGFPSMovement=On Foot - General\nui_x,P=Next Operator Mode\n"
                .as_bytes(),
        );
        (dir, repository)
    }

    #[test]
    fn the_games_language_goes_over_english() {
        let (_dir, repository) = fake_game();
        let data = repository.load(|| panic!("cached")).unwrap();
        assert_eq!((data.version.as_str(), data.language.as_str()), ("4.9.186.58667", "chinese_(simplified)"));
        assert_eq!(data.text("@ui_CIStrafeUp").as_deref(), Some("平移：向上（绝对值）"));
        assert_eq!(data.text("@ui_j").as_deref(), Some("Jump\nnow"));
        assert_eq!(data.text("@ui_empty"), None);
        assert_eq!(data.text("@"), None);
    }

    #[test]
    fn saving_backs_up_first() {
        let (_dir, repository) = fake_game();
        let before = repository.action_maps_text().unwrap().unwrap();
        let backup = repository.write_action_maps(&ProfileDocument::empty(), &files::write_all).unwrap().unwrap();
        assert_eq!(files::read_text(&backup).unwrap().unwrap(), before);
        assert_eq!(repository.backups().unwrap(), [backup]);
        assert_ne!(repository.action_maps_text().unwrap().unwrap(), before);
    }

    #[test]
    fn backup_names_are_dates() {
        let at = |seconds, millis: u32| timestamp(UNIX_EPOCH + std::time::Duration::new(seconds, millis * 1_000_000));
        assert_eq!(at(0, 7), "1970-01-01T00-00-00-007Z");
        assert_eq!(at(951_827_696, 0), "2000-02-29T12-34-56-000Z");
        assert_eq!(at(1_767_323_400, 123), "2026-01-02T03-10-00-123Z");
        assert_eq!(at(4_107_542_399, 999), "2100-02-28T23-59-59-999Z");
    }

    #[test]
    fn presets_fall_back_to_their_own_name() {
        let (_dir, repository) = fake_game();
        let data = repository.load(|| panic!("cached")).unwrap();
        let preset = |label: &str, xml: &str| Preset {
            file_name: "layout_x.xml".into(),
            label: label.into(),
            description: String::new(),
            document: ProfileDocument::parse(xml).unwrap(),
        };
        let named = r#"<ActionMaps profileName="Dual"><options type="joystick" instance="2"
            Product=" VKB L  {0201231D-0000-0000-0000-504944564944}"/><options type="joystick" instance="1"/></ActionMaps>"#;
        assert_eq!(preset("@ui_a", named).name(&data), "Lock");
        assert_eq!(preset("@ui_none", named).name(&data), "Dual");
        assert_eq!(preset("", "<ActionMaps/>").name(&data), "layout_x.xml");
        assert_eq!(preset("", named).joysticks(), BTreeMap::from([(2, "VKB L".to_owned())]));
    }

    #[test]
    fn channels_start_with_this_one() {
        let (dir, repository) = fake_game();
        std::fs::create_dir_all(dir.path().join("EPTU/user")).unwrap();
        std::fs::create_dir_all(dir.path().join("not a channel")).unwrap();
        assert_eq!(repository.channels(), ["LIVE", "EPTU"]);
        assert_eq!(repository.sibling("EPTU").channel(), "EPTU");
    }
}
