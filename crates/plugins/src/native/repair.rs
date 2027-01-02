//! What keeps the game from being installed or started, and the repairs that
//! need no administrator. Every path is the app's or read from the game's own
//! files; a plugin names none that isn't on a list from here.

use super::drive::{letter, sector_size};
use super::small::need_press;
use crate::module::{Caller, Capability, ErrorKind, HostError, Module, Op, Risk, Text};
use crate::modules::{only_keys, text};
use crate::places::{Elevate, SharedApp};
use serde_json::{Value as Json, json};
use std::collections::BTreeSet;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Repair(pub SharedApp, pub Arc<dyn Elevate>);

impl Module for Repair {
    fn name(&self) -> &'static str {
        "repair"
    }

    fn capabilities(&self) -> Vec<Capability> {
        macro_rules! capability {
            ($name:literal, $text:literal, $risk:expr) => {
                Capability {
                    name: $name,
                    describe: |params| {
                        only_keys(params, &[])?;
                        Ok(Text::new($text))
                    },
                    risk: |_| $risk,
                }
            };
        }
        vec![
            capability!("repair.check", "repair_check", Risk::Low),
            capability!("repair.folders", "repair_folders", Risk::Medium),
            capability!("repair.anti-cheat", "repair_anti_cheat", Risk::High),
        ]
    }

    fn ops(&self) -> &'static [Op] {
        &[
            Op { name: "check", needs: Some("repair.check") },
            Op { name: "makeFolder", needs: Some("repair.folders") },
            Op { name: "removeAntiCheat", needs: Some("repair.anti-cheat") },
        ]
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        match op {
            "check" => Ok(self.check()),
            "makeFolder" => {
                need_press(caller)?;
                let wanted = text(args, "path")?;
                let missing = self.0.missing_installs();
                let folder = missing.iter().find(|folder| folder.to_string_lossy() == wanted);
                let folder = folder.ok_or_else(|| HostError::invalid("the launcher knows no such folder"))?;
                std::fs::create_dir_all(folder).map_err(io)?;
                Ok(Json::Null)
            }
            _ => {
                need_press(caller)?;
                let game =
                    self.game().ok_or_else(|| HostError::new(ErrorKind::Missing, "no installation is chosen"))?;
                let remove = || remove_anti_cheat(&game, self.app_data().as_deref());
                let Err(error) = remove() else { return Ok(Json::Null) };
                // Below `Program Files` the folder may be the administrator's.
                let refused = error.kind == ErrorKind::Denied;
                match refused.then(|| caller.ask_rights(|| self.1.open_game_folder(&game))).flatten() {
                    Some(opened) => opened.and_then(|()| remove()).map(|()| Json::Null),
                    None => Err(error),
                }
            }
        }
    }
}

impl Repair {
    fn game(&self) -> Option<PathBuf> {
        self.0.installs().into_iter().next().map(|install| install.path)
    }

    /// `AppData/Roaming` of whoever plays.
    fn app_data(&self) -> Option<PathBuf> {
        Some(self.0.launcher_folder()?.parent()?.to_path_buf())
    }

    fn check(&self) -> Json {
        let missing = self.0.missing_installs();
        let installs = self.0.installs().into_iter().map(|install| install.path);
        let games: BTreeSet<_> = installs.chain(missing.iter().cloned()).filter_map(|path| letter(&path)).collect();
        // One that the game is still to go to counts as well.
        let disks = sysinfo::Disks::new_with_refreshed_list().ok();
        let disks = disks.iter().flat_map(|disks| disks.iter()).filter_map(|disk| letter(disk.mount_point()));
        let drives: BTreeSet<_> = disks.chain(games.iter().copied()).collect();
        let sectors = drives.into_iter().filter_map(|drive| {
            Some(json!({ "drive": drive, "size": sector_size(drive)?, "game": games.contains(&drive) }))
        });
        // C:\Users\<name>\AppData\Roaming
        let app_data = self.app_data();
        let user = app_data.as_deref().and_then(|folder| folder.ancestors().nth(2)?.file_name());
        json!({
            "antiCheat": self.game().map(|game| anti_cheat(&game, app_data.as_deref())),
            "sectors": sectors.collect::<Vec<_>>(),
            // As the launcher and the game take them without trouble.
            "plainUserName": user.is_none_or(|name| name.to_string_lossy().chars().all(|c| c <= '\u{FF}')),
            "missingFolders": missing,
            "limits": limits(),
        })
    }
}

/// What Linux lets one program have at most, which for some systems is less
/// than the game needs.
#[cfg(target_os = "linux")]
fn limits() -> Json {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    json!({
        "memoryMaps": read("/proc/sys/vm/max_map_count").trim().parse::<u64>().ok(),
        "openFiles": open_files(&read("/proc/self/limits")),
    })
}

#[cfg(not(target_os = "linux"))]
fn limits() -> Json {
    Json::Null
}

/// The hard limit: a program may raise its own up to that.
#[cfg(any(target_os = "linux", test))]
fn open_files(limits: &str) -> Option<u64> {
    let hard = limits.lines().find_map(|line| line.strip_prefix("Max open files"))?.split_whitespace().nth(1)?;
    if hard == "unlimited" { Some(u64::from(u32::MAX)) } else { hard.parse().ok() }
}

/// The product and the deployment in EasyAntiCheat's settings. Both become
/// names of folders, so they are digits and nothing else.
fn identity(game: &Path) -> Option<(String, String)> {
    let settings = std::fs::read(game.join("EasyAntiCheat/Settings.json")).ok()?;
    let settings: Json = serde_json::from_slice(settings.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&settings)).ok()?;
    let id = |key: &str| {
        let id = settings[key].as_str()?.trim();
        (!id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_string())
    };
    Some((id("productid")?, id("deploymentid")?))
}

/// `incomplete`: files are missing. `unregistered`: it never ran to its end
/// here. Wine has no service to register it with.
fn anti_cheat(game: &Path, app_data: Option<&Path>) -> &'static str {
    let Some((product, deployment)) = identity(game) else { return "incomplete" };
    let log = app_data.map(|folder| folder.join("EasyAntiCheat").join(product).join(deployment));
    let ran = log.is_some_and(|folder| folder.join("anticheatlauncher.log").is_file());
    if ran || !cfg!(windows) { "ready" } else { "unregistered" }
}

/// What the launcher's check of the files brings back, and what it left
/// behind in `app_data`.
fn remove_anti_cheat(game: &Path, app_data: Option<&Path>) -> Result<(), HostError> {
    let gone = |done: std::io::Result<()>| match done {
        Err(error) if error.kind() != NotFound => Err(io(error)),
        _ => Ok(()),
    };
    // Before its settings go, which name it.
    if let (Some((product, _)), Some(app_data)) = (identity(game), app_data) {
        gone(std::fs::remove_dir_all(app_data.join("EasyAntiCheat").join(product)))?;
    }
    gone(std::fs::remove_dir_all(game.join("EasyAntiCheat")))?;
    gone(std::fs::remove_file(game.join("StarCitizen_Launcher.exe")))
}

fn io(error: std::io::Error) -> HostError {
    let denied = error.kind() == std::io::ErrorKind::PermissionDenied;
    HostError::new(if denied { ErrorKind::Denied } else { ErrorKind::Failed }, error.to_string())
}

/// Tells the RSI Launcher that EasyAntiCheat is set up for this channel, where
/// it looks for that: `..\StarCitizen\LIVE`. Without it, it only asks again.
#[cfg(windows)]
pub fn mark_anti_cheat(game: &Path) -> std::io::Result<()> {
    let (Some(channel), Some(library)) = (game.file_name(), game.parent().and_then(Path::file_name)) else {
        return Ok(());
    };
    let (library, channel) = (library.to_string_lossy(), channel.to_string_lossy());
    let key = format!(r"SOFTWARE\Roberts Space Industries\{library}\{channel}");
    let key = windows_registry::CURRENT_USER.create(key).map_err(std::io::Error::other)?;
    key.set_u32("EACServiceInstalled", 1).map_err(std::io::Error::other)
}

#[cfg(not(windows))]
pub fn mark_anti_cheat(_game: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::fs;

    const SETTINGS: &str = r#"{"productid":"0123abcd","deploymentid":"4567ef01","title":"Star Citizen"}"#;

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn anti_cheat_goes_and_nothing_else() {
        let folder = tempfile::tempdir().unwrap();
        let (game, data) = (folder.path().join("LIVE"), folder.path().join("Roaming"));
        write(game.join("EasyAntiCheat/Settings.json"), SETTINGS);
        write(game.join("StarCitizen_Launcher.exe"), "");
        write(game.join("Data.p4k"), "");
        write(data.join("EasyAntiCheat/0123abcd/4567ef01/anticheatlauncher.log"), "");
        write(data.join("EasyAntiCheat/other/a.log"), "");
        assert_eq!(anti_cheat(&game, Some(&data)), "ready");
        remove_anti_cheat(&game, Some(&data)).unwrap();
        assert!(!game.join("EasyAntiCheat").exists() && !game.join("StarCitizen_Launcher.exe").exists());
        assert!(!data.join("EasyAntiCheat/0123abcd").exists());
        assert!(game.join("Data.p4k").exists() && data.join("EasyAntiCheat/other/a.log").exists());
        assert_eq!(anti_cheat(&game, Some(&data)), "incomplete");
        // Once more there is nothing to do.
        remove_anti_cheat(&game, Some(&data)).unwrap();
    }

    #[test]
    fn the_hard_limit_counts() {
        let limits =
            |hard: &str| format!("Limit  Soft Limit  Hard Limit  Units\nMax open files    1024    {hard}    files\n");
        assert_eq!(open_files(&limits("524288")), Some(524_288));
        assert_eq!(open_files(&limits("unlimited")), Some(u64::from(u32::MAX)));
        assert_eq!(open_files(""), None);
    }

    #[test]
    fn a_product_never_leads_elsewhere() {
        let folder = tempfile::tempdir().unwrap();
        let (game, data) = (folder.path().join("LIVE"), folder.path().join("Roaming"));
        write(data.join("keep/a"), "");
        for product in ["..", "../keep", "", "C:"] {
            let settings = format!(r#"{{"productid":"{product}","deploymentid":"00"}}"#);
            write(game.join("EasyAntiCheat/Settings.json"), &settings);
            assert_eq!(identity(&game), None);
            remove_anti_cheat(&game, Some(&data)).unwrap();
            assert!(data.join("keep/a").exists());
        }
    }
}
