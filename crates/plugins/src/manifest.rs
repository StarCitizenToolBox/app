//! `manifest.json`: what a plugin is, and everything it may do.

use crate::locale::Localized;
use crate::module::{Risk, Text};
use crate::modules::Modules;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

/// Where plugins are made.
const REPOSITORY: &str = "https://github.com/StarCitizenToolBox/plugins";

/// The plugin interface: what a plugin may call, draw and declare. `1.3` has
/// all of `1.2` and something new; `2.0` broke something.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Api {
    pub major: u16,
    pub minor: u16,
}

/// The interfaces this app speaks: of each major version the last minor one.
/// When a new major version comes, the old one stays here for a year at least,
/// with its `runtime.js` translating.
pub const APIS: &[Api] = &[Api { major: 1, minor: 0 }];

/// Why a plugin doesn't fit this app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Misfit {
    /// It was made for a later app.
    AppTooOld(Api),
    /// It uses an interface that is gone.
    PluginTooOld(Api),
}

impl Api {
    pub fn check(self) -> Result<(), Misfit> {
        self.check_in(APIS)
    }

    fn check_in(self, spoken: &[Api]) -> Result<(), Misfit> {
        match spoken.iter().find(|api| api.major == self.major) {
            Some(api) if self.minor <= api.minor => Ok(()),
            None if spoken.iter().all(|api| api.major > self.major) => Err(Misfit::PluginTooOld(self)),
            _ => Err(Misfit::AppTooOld(self)),
        }
    }

    /// The one a plugin made for `self` runs on.
    pub fn spoken(self) -> Option<Self> {
        APIS.iter().copied().find(|api| api.major == self.major && api.minor >= self.minor)
    }
}

impl std::fmt::Display for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl std::str::FromStr for Api {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let number = |part: &str| part.parse().ok().filter(|number: &u16| number.to_string() == part);
        let parts = text.split_once('.').and_then(|(major, minor)| Some((number(major)?, number(minor)?)));
        let (major, minor) = parts.ok_or_else(|| format!("bad api version {text:?}, it is like \"1.0\""))?;
        Ok(Self { major, minor })
    }
}

impl Serialize for Api {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Api {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

/// Why a manifest was refused.
#[derive(Clone, Debug, PartialEq)]
pub enum ManifestError {
    Misfit(Misfit),
    Bad(String),
}

impl From<String> for ManifestError {
    fn from(text: String) -> Self {
        Self::Bad(text)
    }
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bad(text) => f.write_str(text),
            Self::Misfit(Misfit::AppTooOld(api)) => write!(f, "needs plugin interface {api}, a newer app has it"),
            Self::Misfit(Misfit::PluginTooOld(api)) => write!(f, "needs plugin interface {api}, which is gone"),
        }
    }
}

/// Which builds of a plugin to follow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Stable,
    Beta,
    /// An unsigned folder in developer mode. Never in a package.
    Dev,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Dev => "dev",
        }
    }
}

/// Whether everyone can read what its scripts are made from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// It is in the plugins' repository, whose CI builds the package from it.
    #[default]
    Open,
    /// The author delivers finished WebAssembly, which nobody can review.
    Closed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    /// Lowercase letters, digits and `-`.
    pub id: String,
    pub name: Localized,
    pub description: Localized,
    pub version: Version,
    /// The lowest interface it works with.
    pub api: Api,
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    /// One of the app's icons, or `asset:<file>.svg`: one colour, in the lists
    /// and in the navigation.
    pub icon: String,
    /// The page's script in the package.
    pub main: String,
    #[serde(default)]
    pub source: Source,
    /// Why nobody may read it, in the author's words. Only with `closed`, and
    /// then in each of the app's languages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_reason: Option<Localized>,
    #[serde(default)]
    pub view: View,
    #[serde(default)]
    pub capabilities: Vec<Declared>,
    #[serde(default)]
    pub workers: Vec<WorkerEntry>,
    /// What it shows over the game. Needs `overlay.show`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<OverlayEntry>,
    /// What it offers phones in the local network: the page in the folder `web`
    /// of its package. Needs `server.listen`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ServerEntry>,
    /// Where it works; everywhere when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
    /// Where it has a way in besides the plugins page. Counts only for what
    /// comes with the app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub places: Vec<Place>,
    /// Written by the build, and so signed: a beta package can't pass as
    /// stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<Channel>,
    /// The commit it was built from. Written by the build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Place {
    /// A card at the bottom of the home page.
    Home,
    /// In the navigation from the start, until the user takes it out.
    Tabs,
}

/// Where the page opens: as much room as its content needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    #[serde(default)]
    pub kind: Form,
    /// In points, for a window or dialog. A dialog without a height is as high
    /// as what is in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Form {
    /// Over the main window.
    #[default]
    Dialog,
    Window,
    /// All of the main window below its title bar, with a way back.
    Full,
}

impl View {
    /// What a page can count on before it is shown.
    pub fn size(&self) -> [f32; 2] {
        let usual = if self.kind == Form::Dialog { [640.0, 560.0] } else { [1000.0, 700.0] };
        [self.width.unwrap_or(usual[0]), self.height.unwrap_or(usual[1])]
    }

    fn check(&self) -> Result<(), String> {
        let fits = |length: Option<f32>, least: f32| length.is_none_or(|length| (least..=4000.0).contains(&length));
        if !fits(self.width, 320.0) || !fits(self.height, 160.0) {
            return Err("bad view size".into());
        }
        if self.kind == Form::Full && (self.width.is_some() || self.height.is_some()) {
            return Err("a full view has no size of its own".into());
        }
        Ok(())
    }
}

/// One entry of `capabilities`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Declared {
    pub name: String,
    /// What the plugin needs it for, in the author's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Localized>,
    #[serde(flatten)]
    pub params: Map<String, Json>,
}

impl Declared {
    /// What was agreed to: the ability without the author's reason.
    pub fn right(&self) -> Right {
        Right { name: self.name.clone(), params: Json::Object(self.params.clone()) }
    }
}

/// An ability with its parameters, as the user agreed to it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Right {
    pub name: String,
    pub params: Json,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerEntry {
    pub id: String,
    /// Its script in the package.
    pub main: String,
    pub name: Localized,
    pub triggers: Vec<TriggerEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayEntry {
    /// Its script in the package.
    pub main: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    /// Its script in the package, which runs while the server is on.
    pub main: String,
}

/// The shortest time between two runs of a worker by its interval.
pub const MIN_INTERVAL_MINUTES: u32 = 5;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum TriggerEntry {
    /// When the app starts.
    Start,
    Interval {
        minutes: u32,
    },
    Event {
        name: EventName,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventName {
    InstallChanged,
    GameLogChanged,
}

impl EventName {
    pub fn name(self) -> &'static str {
        match self {
            Self::InstallChanged => "install-changed",
            Self::GameLogChanged => "game-log-changed",
        }
    }
}

/// An ability as the install dialog shows it.
#[derive(Clone, Debug)]
pub struct Shown {
    pub name: String,
    pub text: Text,
    pub reason: Option<Localized>,
    pub risk: Risk,
}

impl Manifest {
    /// Reads and checks it against what this app offers.
    pub fn parse(json: &[u8], modules: &Modules) -> Result<Self, ManifestError> {
        /// What every manifest has, whatever else later ones say.
        #[derive(Deserialize)]
        struct Any {
            api: Api,
        }
        let bad = |error: serde_json::Error| format!("manifest.json: {error}");
        let Any { api } = serde_json::from_slice(json).map_err(bad)?;
        api.check().map_err(ManifestError::Misfit)?;
        let manifest: Manifest = serde_json::from_slice(json).map_err(bad)?;
        manifest.check(modules)?;
        Ok(manifest)
    }

    fn check(&self, modules: &Modules) -> Result<(), String> {
        if !is_id(&self.id) {
            return Err(format!("bad plugin id {:?}", self.id));
        }
        if self.icon.is_empty() {
            return Err("no icon".into());
        }
        self.name.check(60)?;
        self.description.check(600)?;
        for reason in self.capabilities.iter().filter_map(|declared| declared.reason.as_ref()) {
            reason.check(300)?;
        }
        for worker in &self.workers {
            worker.name.check(60)?;
        }
        self.view.check()?;
        for (i, declared) in self.capabilities.iter().enumerate() {
            modules.describe(declared)?;
            if self.capabilities[..i].iter().any(|earlier| earlier.right() == declared.right()) {
                return Err(format!("{} is declared twice", declared.name));
            }
        }
        if self.is_closed() && self.scripts().any(|script| !script.ends_with(".wasm")) {
            return Err("only a plugin whose scripts are all WebAssembly can be closed source".into());
        }
        match &self.closed_reason {
            Some(reason) if self.is_closed() => reason.check_all(300)?,
            None if !self.is_closed() => {}
            _ => return Err("closedReason and closed source belong together".into()),
        }
        let declares = |name| self.declares(name);
        if self.overlay.is_some() != declares("overlay.show") {
            return Err("overlay and the capability overlay.show belong together".into());
        }
        if self.server.is_some() != declares("server.listen") {
            return Err("server and the capability server.listen belong together".into());
        }
        for (i, worker) in self.workers.iter().enumerate() {
            if !is_id(&worker.id)
                || ["overlay", "server"].contains(&worker.id.as_str())
                || self.workers[..i].iter().any(|earlier| earlier.id == worker.id)
            {
                return Err(format!("bad worker id {:?}", worker.id));
            }
            let short = |trigger: &TriggerEntry| matches!(trigger, TriggerEntry::Interval { minutes } if *minutes < MIN_INTERVAL_MINUTES);
            if worker.triggers.iter().any(short) {
                return Err(format!("worker {} runs more often than every {MIN_INTERVAL_MINUTES} minutes", worker.id));
            }
        }
        Ok(())
    }

    pub(crate) fn declares(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|declared| declared.name == capability)
    }

    fn scripts(&self) -> impl Iterator<Item = &String> {
        let scripts = [Some(&self.main), self.overlay.as_ref().map(|entry| &entry.main)].into_iter().flatten();
        let scripts = scripts.chain(self.server.as_ref().map(|entry| &entry.main));
        scripts.chain(self.workers.iter().map(|worker| &worker.main))
    }

    pub fn is_closed(&self) -> bool {
        self.source == Source::Closed
    }

    /// Where its source is, as it was for this package.
    pub fn source_url(&self) -> Option<String> {
        let commit = self.commit.as_ref().filter(|commit| commit.bytes().all(|c| c.is_ascii_hexdigit()))?;
        (!self.is_closed()).then(|| format!("{REPOSITORY}/tree/{commit}/plugins/{}", self.id))
    }

    /// The files that have to be there.
    pub(crate) fn files(&self) -> Vec<String> {
        self.scripts().cloned().chain(self.server.as_ref().map(|_| "web/index.html".into())).collect()
    }

    pub fn rights(&self) -> Vec<Right> {
        self.capabilities.iter().map(Declared::right).collect()
    }

    /// What the user is asked to agree to, the most serious first.
    pub fn shown(&self, modules: &Modules) -> Vec<Shown> {
        let mut shown: Vec<_> =
            self.capabilities.iter().filter_map(|declared| modules.describe(declared).ok()).collect();
        shown.sort_by_key(|item| std::cmp::Reverse(item.risk));
        shown
    }

    pub fn runs_here(&self) -> bool {
        self.platforms.is_empty() || self.platforms.iter().any(|platform| platform == std::env::consts::OS)
    }
}

pub fn is_id(id: &str) -> bool {
    let inner = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-';
    (2..=48).contains(&id.len()) && id.bytes().all(inner) && id.as_bytes()[0].is_ascii_lowercase() && !id.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(text: &str) -> Api {
        text.parse().unwrap_or_else(|error| panic!("{error}"))
    }

    #[test]
    fn versions_have_one_form() {
        assert_eq!(api("1.12").to_string(), "1.12");
        for bad in ["1", "1.0.0", "01.0", "1.", "1.x", "-1.0", "1.+2", ""] {
            assert!(bad.parse::<Api>().is_err(), "{bad}");
        }
        assert!(api("1.10") > api("1.9"));
    }

    #[test]
    fn older_minors_fit_and_newer_ones_dont() {
        let spoken = [api("2.3"), api("3.1")];
        let check = |text| api(text).check_in(&spoken);
        for good in ["2.0", "2.3", "3.1"] {
            assert_eq!(check(good), Ok(()), "{good}");
        }
        for newer in ["2.4", "3.2", "4.0"] {
            assert_eq!(check(newer), Err(Misfit::AppTooOld(api(newer))));
        }
        assert_eq!(check("1.9"), Err(Misfit::PluginTooOld(api("1.9"))));
    }

    #[test]
    fn only_webassembly_can_be_closed() {
        let parse = |main: &str, worker: &str, source: &str| {
            let reason = (source == "closed").then(reason);
            let text = serde_json::json!({ "closedReason": reason, "id": "test", "name": { "en": "Test" }, "description": { "en": "Test" },
                "version": "1.0.0", "api": "1.0", "author": "test", "icon": "puzzle", "main": main, "source": source,
                "workers": [{ "id": "work", "main": worker, "name": { "en": "Work" }, "triggers": [] }], "commit": "0abc" });
            Manifest::parse(text.to_string().as_bytes(), &Modules::default())
        };
        let closed = parse("main.wasm", "main.wasm", "closed").unwrap();
        assert!(closed.is_closed() && closed.source_url().is_none());
        for (main, worker) in [("main.js", "main.wasm"), ("main.wasm", "work.js")] {
            assert!(matches!(parse(main, worker, "closed"), Err(ManifestError::Bad(why)) if why.contains("closed")));
            let open = parse(main, worker, "open").unwrap();
            assert!(open.source_url().unwrap().ends_with("/plugins/tree/0abc/plugins/test"));
        }
        assert!(parse("main.wasm", "main.wasm", "secret").is_err());
    }

    fn reason() -> serde_json::Value {
        serde_json::json!({ "zh-CN": "理由", "zh-TW": "理由", "en": "Why", "ja": "理由", "ru": "Зачем" })
    }

    #[test]
    fn closed_source_has_a_reason_in_every_language() {
        let parse = |source: &str, reason: serde_json::Value| {
            let text = serde_json::json!({ "id": "test", "name": { "en": "Test" }, "description": { "en": "Test" },
                "version": "1.0.0", "api": "1.0", "author": "test", "icon": "puzzle", "main": "main.wasm",
                "source": source, "closedReason": reason });
            Manifest::parse(text.to_string().as_bytes(), &Modules::default())
        };
        let with = |locale: &str, text: &str| {
            let mut all = reason();
            all[locale] = text.into();
            all
        };
        assert_eq!(parse("closed", reason()).unwrap().closed_reason.unwrap().get("ru"), "Зачем");
        assert!(parse("open", serde_json::Value::Null).is_ok());
        assert!(parse("open", reason()).is_err() && parse("closed", serde_json::Value::Null).is_err());
        for (locale, text) in [("ja", " "), ("en", ""), ("ru", &"я".repeat(301)), ("zh-CN", "一\n二")] {
            assert!(parse("closed", with(locale, text)).is_err(), "{locale}");
        }
        assert!(parse("closed", serde_json::json!({ "en": "Why" })).is_err());
    }

    /// A later manifest has fields this app doesn't know: it is told from a
    /// broken one.
    #[test]
    fn a_manifest_of_a_later_interface_is_no_broken_one() {
        let parse = |json: &str| Manifest::parse(json.as_bytes(), &Modules::default());
        let later = parse(r#"{ "api": "99.0", "glasses": ["3d"] }"#);
        assert_eq!(later, Err(ManifestError::Misfit(Misfit::AppTooOld(api("99.0")))));
        assert!(matches!(parse(r#"{ "api": "1.0", "glasses": ["3d"] }"#), Err(ManifestError::Bad(_))));
        assert!(matches!(parse(r#"{ "api": 1 }"#), Err(ManifestError::Bad(_))));
    }
}
