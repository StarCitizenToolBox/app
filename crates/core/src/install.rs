//! Finding the game: its folders (`...\StarCitizen\LIVE`) from the RSI
//! Launcher's log and the player's own setting, on Windows and under Wine.

use crate::files;
use crate::wine::Place;
use anyhow::Result;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Those known without asking the server.
pub const CHANNELS: [&str; 6] = ["LIVE", "4.0_PREVIEW", "PTU", "EPTU", "TECH-PREVIEW", "HOTFIX"];

/// What [`learn_channels`] added.
static LEARNED: OnceLock<Vec<String>> = OnceLock::new();

/// Every channel the game may be installed in.
pub fn channels() -> Vec<&'static str> {
    CHANNELS.into_iter().chain(LEARNED.get().into_iter().flatten().map(String::as_str)).collect()
}

/// Takes the server's list of channels over, once. Whether it has new ones,
/// which makes another look for games worth it.
pub fn learn_channels(listed: Vec<String>) -> bool {
    let new = new_channels(listed);
    !new.is_empty() && LEARNED.set(new).is_ok()
}

/// Only what can be the name of a folder.
fn new_channels(listed: Vec<String>) -> Vec<String> {
    let known = |name: &str| CHANNELS.iter().any(|channel| channel.eq_ignore_ascii_case(name));
    let is_name = |name: &str| {
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
        name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(plain)
    };
    listed.into_iter().filter(|name| is_name(name) && !known(name)).collect()
}

/// The channel a game folder holds, by its name.
pub fn channel_of<'a>(game: &Path, channels: &[&'a str]) -> Option<&'a str> {
    let name = game.file_name()?;
    channels.iter().copied().find(|channel| name.eq_ignore_ascii_case(channel))
}

/// Whether the game's program and data are there.
pub fn is_game(folder: &Path) -> bool {
    folder.join("Bin64/StarCitizen.exe").is_file() && folder.join("Data.p4k").is_file()
}

/// The Wine prefix a path is in: what comes before `drive_c`.
pub fn wine_prefix(path: &Path) -> Option<&Path> {
    path.ancestors().find(|p| p.file_name().is_some_and(|name| name == "drive_c"))?.parent()
}

/// Every installed game: the player's setting first, then what the log
/// mentions, by channel and latest first, then other channels beside those.
///
/// `chosen` is the `StarCitizen` folder, the one it is in or one of the
/// channels in it.
pub fn find_games(chosen: Option<&Path>, log: &str, prefix: Option<&Path>, channels: &[&str]) -> Result<Vec<PathBuf>> {
    let library = chosen.map(|path| match channel_of(path, channels) {
        Some(_) => path.parent().unwrap_or(path),
        None => path,
    });
    let mut games: Vec<PathBuf> = Vec::new();
    let mut add = |library: &Path, channel: &str| {
        let Some(game) = child(library, channel).filter(|game| is_game(game)) else { return };
        if !games.iter().any(|other| same_path(other, &game)) {
            games.push(game);
        }
    };
    let logged = logged_games(log, channels)?;
    let logged: Vec<PathBuf> = logged.iter().filter_map(|path| local_path(path, prefix)).collect();
    if let Some(library) = library {
        let below = child(library, "StarCitizen");
        for library in std::iter::once(library).chain(below.as_deref()) {
            channels.iter().for_each(|channel| add(library, channel));
        }
    }
    for game in &logged {
        if let (Some(library), Some(channel)) = (game.parent(), channel_of(game, channels)) {
            add(library, channel);
        }
    }
    for library in logged.iter().filter_map(|game| game.parent()) {
        channels.iter().for_each(|channel| add(library, channel));
    }
    Ok(games)
}

/// [`find_games`] with the launcher's log read from its place, and with what is
/// where the launcher installs by itself.
pub fn find_installed(chosen: Option<&Path>, place: &Place, channels: &[&str]) -> Result<Vec<PathBuf>> {
    let log = place.log().map(|path| files::read_text(&path)).transpose()?.flatten().unwrap_or_default();
    let games = find_games(chosen, &log, place.prefix.as_deref(), channels)?;
    if games.is_empty() && chosen.is_none() {
        return find_games(place.library().as_deref(), "", None, channels);
    }
    Ok(games)
}

/// Where the launcher wanted to install the game and there is no folder (any
/// more), which makes its installation fail.
pub fn missing_games(log: &str, prefix: Option<&Path>, channels: &[&str]) -> Result<Vec<PathBuf>> {
    let logged = logged_games(log, channels)?;
    let folders = logged.iter().filter_map(|path| {
        let (library, channel) = path.rsplit_once(['/', '\\'])?;
        let library = local_path(library, prefix)?;
        child(&library, channel).is_none().then(|| library.join(channel))
    });
    Ok(folders.collect())
}

/// The game folders the log mentions, as it writes them but with single
/// separators.
fn logged_games(log: &str, channels: &[&str]) -> Result<Vec<String>> {
    // Nothing that ends a path in the log's JSON may be part of a name.
    const NAMES: &str = r"(?:[\p{L}\p{M}\p{N} ._()-]+(?:/|\\{1,2}))*";
    let mut found: Vec<String> = Vec::new();
    for channel in channels {
        let channel = regex::escape(channel);
        let separator = r"(?:/|\\{1,2})";
        let path = Regex::new(&format!(r"(?i)(?:[a-z]:)?{separator}{NAMES}StarCitizen{separator}{channel}(?-u:\b)"))?;
        for line in log.lines().rev() {
            for path in path.find_iter(line) {
                let path = path.as_str().replace(r"\\", r"\");
                if !found.iter().any(|other| same_text(other, &path)) {
                    found.push(path);
                }
            }
        }
    }
    Ok(found)
}

fn same_text(a: &str, b: &str) -> bool {
    a.replace('\\', "/").to_lowercase() == b.replace('\\', "/").to_lowercase()
}

/// Windows doesn't tell case apart; elsewhere folders can differ by it.
fn same_path(a: &Path, b: &Path) -> bool {
    if cfg!(windows) { same_text(&a.to_string_lossy(), &b.to_string_lossy()) } else { a == b }
}

/// Where a logged path is on this system: under Wine, drives are folders and
/// links in the prefix, and `Z:` is the root.
pub(crate) fn local_path(logged: &str, prefix: Option<&Path>) -> Option<PathBuf> {
    if cfg!(windows) {
        return Some(PathBuf::from(logged));
    }
    let path = logged.replace('\\', "/");
    let Some((drive, rest)) = path.split_once(':') else { return Some(PathBuf::from(path)) };
    let root = match (drive.to_ascii_lowercase().as_str(), prefix) {
        ("z", _) => PathBuf::from("/"),
        ("c", Some(prefix)) => prefix.join("drive_c"),
        (drive, Some(prefix)) => prefix.join(format!("dosdevices/{drive}:")),
        (_, None) => return None,
    };
    below(&root, rest)
}

/// What is at `path` below `dir`, whatever the case of its names.
pub(crate) fn below(dir: &Path, path: &str) -> Option<PathBuf> {
    path.split('/').filter(|name| !name.is_empty()).try_fold(dir.to_owned(), |dir, name| child(&dir, name))
}

/// The entry called `name`, whatever its case.
fn child(dir: &Path, name: &str) -> Option<PathBuf> {
    let exact = dir.join(name);
    if exact.exists() {
        return Some(exact);
    }
    let entries = std::fs::read_dir(dir).ok()?.filter_map(Result::ok);
    entries.map(|e| e.file_name()).find(|n| n.to_string_lossy().eq_ignore_ascii_case(name)).map(|name| dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_folder_names_are_learned() {
        let listed = ["LIVE", "ptu", "5.0_PREVIEW", "", "..", "../x", "a/b", "C:"].map(String::from);
        assert_eq!(new_channels(listed.into()), ["5.0_PREVIEW"]);
        assert_eq!(channels(), CHANNELS);
    }

    /// As in the launcher's log.log, where paths are JSON.
    fn line(path: &str) -> String {
        let path = path.replace('\\', r"\\");
        format!(
            r#"{{ "t":"2025-06-01 09:00:00.000", "[main][info] ": "[Launcher::launch] Launching Star Citizen from ({path})" }},"#
        )
    }

    fn install(library: &Path, channel: &str) -> PathBuf {
        let game = library.join(channel);
        files::write_atomic(&game.join("Bin64/StarCitizen.exe"), b"").unwrap();
        files::write_atomic(&game.join("Data.p4k"), b"").unwrap();
        game
    }

    #[test]
    fn the_log_mentions_each_game_once_latest_first() {
        let live = r"D:\Games\Roberts Space Industries\StarCitizen\LIVE";
        let ptu = r"D:\Games\Roberts Space Industries\StarCitizen\PTU";
        let log = [
            line(r"E:\旧 (2)\StarCitizen\LIVE"),
            line(live),
            format!("Launching from {ptu}"),
            line(&live.replace('\\', "/").to_lowercase()),
            line(r"D:\Games\Other\LIVE"),
            line(r"D:\Games\StarCitizen\LIVELY"),
        ];
        let found = logged_games(&log.join("\r\n"), &["LIVE", "PTU"]).unwrap();
        let lower = live.replace('\\', "/").to_lowercase();
        assert_eq!(found, [lower.as_str(), r"E:\旧 (2)\StarCitizen\LIVE", ptu]);
        assert!(logged_games("header\nunrelated", &CHANNELS).unwrap().is_empty());
    }

    #[test]
    fn channels_are_the_last_folder() {
        let of = |path: &str| channel_of(Path::new(path), &CHANNELS);
        assert_eq!(of("/g/StarCitizen/LIVE"), Some("LIVE"));
        assert_eq!(of("/g/StarCitizen/tech-preview/"), Some("TECH-PREVIEW"));
        assert_eq!(of("/LIVE/StarCitizen/LIVE_backup"), None);
        assert_eq!(of("/g/StarCitizen/XPTU"), None);
        assert_eq!(channel_of(Path::new("/g/new-channel"), &["NEW-CHANNEL"]), Some("NEW-CHANNEL"));
    }

    #[test]
    fn the_players_folder_works_without_a_log() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("StarCitizen");
        let (live, ptu) = (install(&library, "LIVE"), install(&library, "ptu"));
        for chosen in [&library, &live] {
            let found = find_games(Some(chosen), "", None, &CHANNELS).unwrap();
            // On Windows `PTU` is the same folder.
            let same = found.len() == 2 && same_path(&found[0], &live) && same_path(&found[1], &ptu);
            assert!(same, "{found:?}");
        }
        assert!(find_games(None, "", None, &CHANNELS).unwrap().is_empty());
        assert!(find_games(Some(&dir.path().join("gone")), "", None, &CHANNELS).unwrap().is_empty());
    }

    #[test]
    fn logged_folders_need_the_games_files() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("StarCitizen");
        let (live, ptu) = (install(&library, "LIVE"), install(&library, "PTU"));
        files::write_atomic(&library.join("EPTU/Bin64/StarCitizen.exe"), b"").unwrap();
        let eptu = library.join("EPTU");
        // The log may mention only a channel that is gone.
        let log = line(&eptu.to_string_lossy());
        assert_eq!(find_games(None, &log, None, &CHANNELS).unwrap(), [live, ptu]);
    }

    #[cfg(not(windows))]
    #[test]
    fn wine_drives_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("star-citizen");
        let on_c = install(&prefix.join("drive_c/Program Files/StarCitizen"), "LIVE");
        let other = install(&dir.path().join("游戏/StarCitizen"), "PTU");
        std::fs::create_dir(prefix.join("dosdevices")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("游戏"), prefix.join("dosdevices/d:")).unwrap();
        let log =
            [line(r"C:\Program Files\StarCitizen\LIVE"), line(r"d:\starcitizen\ptu"), line(r"F:\StarCitizen\LIVE")]
                .join("\n");
        let found = find_games(None, &log, Some(&prefix), &CHANNELS).unwrap();
        assert_eq!(found, [on_c.clone(), prefix.join("dosdevices/d:/StarCitizen/PTU")]);
        let z = format!("from (Z:{})", other.display());
        assert_eq!(find_games(None, &z, None, &CHANNELS).unwrap(), [other]);

        assert_eq!(wine_prefix(&on_c), Some(prefix.as_path()));
        assert_eq!(wine_prefix(Path::new("/g/StarCitizen")), None);
    }
}
