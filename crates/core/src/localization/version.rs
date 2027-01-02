//! The published translations, and which of them a game folder is offered.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::path::Path;

/// A language the game is translated into, named as the game's folder is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Language {
    #[default]
    #[serde(rename = "chinese_(simplified)")]
    Simplified,
    #[serde(rename = "chinese_(traditional)")]
    Traditional,
}

impl Language {
    pub const ALL: [Self; 2] = [Self::Simplified, Self::Traditional];

    /// As in `g_language` and `data\Localization\`.
    pub fn id(self) -> &'static str {
        match self {
            Self::Simplified => "chinese_(simplified)",
            Self::Traditional => "chinese_(traditional)",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.id().eq_ignore_ascii_case(id))
    }

    /// In itself.
    pub fn name(self) -> &'static str {
        match self {
            Self::Simplified => "简体中文",
            Self::Traditional => "繁體中文",
        }
    }
}

/// Which of the published translations a game folder takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The live game: `PU`.
    Live,
    /// Any test server.
    Test,
}

impl Channel {
    /// By the folder's own name, so that `D:\LIVE\StarCitizen\PTU` is a test
    /// server.
    pub fn of(game: &Path) -> Self {
        let live = game.file_name().is_some_and(|name| name.eq_ignore_ascii_case("LIVE"));
        if live { Self::Live } else { Self::Test }
    }
}

/// A published translation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Version {
    pub enable: bool,
    /// `4.10.3(PU)_CN_SEARCH_V0.2`: game version, channel, type, revision.
    #[serde(rename = "versionName")]
    pub name: String,
    #[serde(rename = "updateAt")]
    pub updated: String,
    /// Its title.
    pub info: String,
    /// `PU` or `PTU`.
    pub game_channel: String,
    pub note: Option<String>,
    /// Same for one translation across channels; otherwise the name has it.
    pub type_id: Option<String>,
}

impl Version {
    /// Game version and type.
    fn parts(&self) -> Option<(&str, &str)> {
        let (game, rest) = self.name.trim().split_once('(')?;
        let (channel, rest) = rest.split_once(")_")?;
        let (kind, revision) = rest.rsplit_once("_V")?;
        let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        let letters = !channel.is_empty() && channel.bytes().all(|b| b.is_ascii_alphabetic());
        let dotted = game.split('.').all(|part| !part.is_empty());
        (number(game) && dotted && letters && !kind.is_empty() && number(revision)).then_some((game, kind))
    }

    /// What makes it the same translation in another channel or version.
    fn kind(&self) -> Option<&str> {
        let explicit = self.type_id.as_deref().map(str::trim).filter(|id| !id.is_empty());
        explicit.or_else(|| self.parts().map(|(_, kind)| kind))
    }

    /// Whether a test server is better off with this live translation than
    /// with `test`: made for a newer game, or for the same and updated later.
    fn replaces(&self, test: &Self) -> bool {
        let (Some((own, _)), Some((other, _))) = (self.parts(), test.parts()) else { return false };
        let order = compare_game_versions(own, other).then_with(|| self.updated.cmp(&test.updated));
        self.enable && order == Ordering::Greater
    }
}

/// 4.10.3 > 4.9, 5.0 = 5.0.0.
fn compare_game_versions(a: &str, b: &str) -> Ordering {
    let numbers = |version: &str| -> Vec<u32> { version.split('.').map(|n| n.parse().unwrap_or(0)).collect() };
    let (mut a, mut b) = (numbers(a), numbers(b));
    let length = a.len().max(b.len());
    a.resize(length, 0);
    b.resize(length, 0);
    a.cmp(&b)
}

/// The translations to offer, in the order published. A test server gets its
/// own, each replaced by the live one of its kind where that is better.
pub fn offered(all: &[Version], channel: Channel) -> Vec<Version> {
    let of = |name: &'static str| all.iter().filter(move |v| v.game_channel == name);
    let mut offered: Vec<Version> = Vec::new();
    let mut add = |version: &Version| {
        if !offered.iter().any(|other| other.name == version.name) {
            offered.push(version.clone());
        }
    };
    match channel {
        Channel::Live => of("PU").for_each(add),
        Channel::Test => {
            for test in of("PTU") {
                let same_kind = of("PU").filter(|live| live.kind().is_some() && live.kind() == test.kind());
                let best =
                    same_kind.filter(|live| live.replaces(test)).reduce(|a, b| if b.replaces(a) { b } else { a });
                add(best.unwrap_or(test));
            }
        }
    }
    offered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(name: &str, channel: &str, updated: &str) -> Version {
        let (name, game_channel, updated) = (name.into(), channel.into(), updated.into());
        Version { enable: true, name, game_channel, updated, ..Version::default() }
    }

    fn disabled(name: &str, channel: &str, updated: &str) -> Version {
        Version { enable: false, ..version(name, channel, updated) }
    }

    fn names(all: &[Version], channel: Channel) -> Vec<String> {
        offered(all, channel).into_iter().map(|v| v.name).collect()
    }

    #[test]
    fn names_split_into_parts() {
        let parts = |name: &str| version(name, "PU", "").parts().map(|(a, b)| (a.to_owned(), b.to_owned()));
        let some = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
        assert_eq!(parts("4.10.3(PU)_CN_SEARCH_V0.2"), some("4.10.3", "CN_SEARCH"));
        assert_eq!(parts("5.0(PTU)_CNRSUI_V3"), some("5.0", "CNRSUI"));
        assert_eq!(parts("3.21.1(PU)_CNE_V2"), some("3.21.1", "CNE"));
        for odd in ["", "custom", "5.0(PU)_V1", "5..0(PU)_CN_V1", "x(PU)_CN_V1", "5.0(PU)_CN_Vx"] {
            assert_eq!(parts(odd), None, "{odd}");
        }
    }

    #[test]
    fn game_versions_compare_as_numbers() {
        assert_eq!(compare_game_versions("4.10.3", "4.9"), Ordering::Greater);
        assert_eq!(compare_game_versions("4.10.3", "5.0"), Ordering::Less);
        assert_eq!(compare_game_versions("5.0", "5.0.0"), Ordering::Equal);
    }

    #[test]
    fn a_test_server_keeps_its_own_translations() {
        // No live one of that kind, or one for an older game however recent.
        let all = [
            version("4.10.3(PU)_CN_V0.2", "PU", "2026-11-23 21:55"),
            version("5.0(PTU)_CN_V1", "PTU", "2026-11-13 11:23"),
            version("5.0(PTU)_NEWTYPE_V1", "PTU", "2026-11-13 11:23"),
        ];
        assert_eq!(names(&all, Channel::Test), ["5.0(PTU)_CN_V1", "5.0(PTU)_NEWTYPE_V1"]);
        assert_eq!(names(&all, Channel::Live), ["4.10.3(PU)_CN_V0.2"]);
    }

    #[test]
    fn a_live_translation_for_a_newer_game_replaces_it() {
        let all = [
            version("4.10.0(PU)_TW_V1", "PU", "2026-08-27 14:13"),
            version("4.8.0(PTU)_TW_V2", "PTU", "2026-05-22 19:28"),
        ];
        assert_eq!(names(&all, Channel::Test), ["4.10.0(PU)_TW_V1"]);
    }

    #[test]
    fn for_the_same_game_the_later_one_wins() {
        let test = version("5.0(PTU)_CNE_V1", "PTU", "2026-11-13 11:23");
        let newer = [version("5.0(PU)_CNE_V2", "PU", "2026-12-01 10:00"), test.clone()];
        assert_eq!(names(&newer, Channel::Test), ["5.0(PU)_CNE_V2"]);
        let older = [version("5.0(PU)_CNE_V2", "PU", "2026-11-01 10:00"), test];
        assert_eq!(names(&older, Channel::Test), ["5.0(PTU)_CNE_V1"]);
    }

    #[test]
    fn an_explicit_kind_goes_before_the_name() {
        let live = Version { type_id: Some("CN".into()), ..version("5.1(PU)_CN_FULL_V1", "PU", "2026-12-01 10:00") };
        let all = [live, version("5.0(PTU)_CN_V1", "PTU", "2026-11-13 11:23")];
        assert_eq!(names(&all, Channel::Test), ["5.1(PU)_CN_FULL_V1"]);
    }

    #[test]
    fn a_disabled_live_translation_replaces_and_hides_nothing() {
        let test = version("5.0(PTU)_CN_V1", "PTU", "2026-11-13 11:23");
        let off = disabled("5.2(PU)_CN_V1", "PU", "2026-12-05 10:00");
        assert_eq!(names(&[off.clone(), test.clone()], Channel::Test), ["5.0(PTU)_CN_V1"]);
        let on = version("5.1(PU)_CN_V1", "PU", "2026-12-01 10:00");
        assert_eq!(names(&[off, on, test], Channel::Test), ["5.1(PU)_CN_V1"]);
    }

    #[test]
    fn the_channel_is_the_folders_name() {
        for (path, channel) in [
            ("/g/StarCitizen/LIVE", Channel::Live),
            ("/g/StarCitizen/live/", Channel::Live),
            ("/LIVE/StarCitizen/PTU", Channel::Test),
            ("/g/StarCitizen/HOTFIX", Channel::Test),
        ] {
            assert_eq!(Channel::of(Path::new(path)), channel, "{path}");
        }
    }

    #[test]
    fn reads_what_the_server_sends() {
        let json = r#"[{"enable":true,"versionName":"3.21.1(PU)_CNE_V2","updateAt":"2023-12-03: 14:50:00",
            "info":"半汉化","game_channel":"PU","note":"","new_field":1},{"versionName":"x","note":null}]"#;
        let all: Vec<Version> = serde_json::from_str(json).unwrap();
        assert_eq!((all[0].info.as_str(), all[0].enable), ("半汉化", true));
        assert_eq!((all[1].enable, &all[1].note), (false, &None));
    }
}
