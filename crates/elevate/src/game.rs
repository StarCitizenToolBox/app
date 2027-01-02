//! Names and places in the game's folder. Windows' rules, as text: the helper
//! also looks at what is really there.

use crate::operation::{Invalid, invalid};
use std::path::Path;

const MAX_PATH: usize = 1024;
const MAX_RELATIVE: usize = 400;
const MAX_DEPTH: usize = 12;

/// A file the tool may change in the game's folder, as its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target<'a>(Vec<&'a str>);

impl<'a> Target<'a> {
    /// Nothing that is or loads a program, and not `Data.p4k`: whoever can
    /// change those in a folder of the administrator controls what runs later.
    pub fn parse(path: &'a str) -> Result<Self, Invalid> {
        if path.len() > MAX_RELATIVE {
            return invalid("a path is too long");
        }
        let parts: Vec<&str> = path.split(['/', '\\']).collect();
        if parts.len() > MAX_DEPTH {
            return invalid(format!("{path:?} is too deep"));
        }
        for part in &parts {
            check_name(part)?;
            // Short names (`GLOBAL~1.INI`) are second names for other files.
            if part.contains('~') {
                return invalid(format!("{part:?} could be a short name"));
            }
        }
        let lower: Vec<String> = parts.iter().map(|part| part.to_ascii_lowercase()).collect();
        let allowed = match lower.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["user.cfg"] | ["data", "system.cfg"] => true,
            ["data", "localization", .., file] => file.ends_with(".ini"),
            ["user", .., file] => file.ends_with(".xml"),
            _ => false,
        };
        if allowed { Ok(Self(parts)) } else { invalid(format!("{path:?} is not a file the tool changes")) }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn folders(&self) -> &[&'a str] {
        &self.0[..self.0.len() - 1]
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn file(&self) -> &'a str {
        self.0[self.0.len() - 1]
    }

    /// The path below `game`.
    pub fn below(&self, game: &Path) -> std::path::PathBuf {
        self.0.iter().fold(game.to_owned(), |path, part| path.join(part))
    }
}

/// One name as Windows takes it literally: no stream (`a:b`), no device, no
/// end that it drops (`a.`, `a `).
fn check_name(name: &str) -> Result<(), Invalid> {
    let forbidden = |c: char| c.is_control() || "<>:\"/\\|?*".contains(c);
    if name.is_empty() || name.encode_utf16().count() > 255 || name.contains(forbidden) || name.ends_with(['.', ' ']) {
        return invalid(format!("{name:?} is not a file name"));
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    let numbered = |prefix| {
        stem.strip_prefix(prefix).is_some_and(|rest| {
            let mut rest = rest.chars();
            matches!((rest.next(), rest.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
        })
    };
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str());
    if device || numbered("COM") || numbered("LPT") {
        return invalid(format!("{name:?} is a device"));
    }
    Ok(())
}

/// A full path on a drive (`C:\…`), already in its plain form.
pub(crate) fn check_full(path: &Path) -> Result<Vec<&str>, Invalid> {
    let Some(text) = path.to_str() else { return invalid("a path isn't Unicode") };
    let refused = || invalid(format!("{text:?} is not a full path on a drive"));
    if text.len() > MAX_PATH || !text.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        return refused();
    }
    let Some(rest) = text.get(1..).and_then(|rest| rest.strip_prefix(":\\").or(rest.strip_prefix(":/"))) else {
        return refused();
    };
    let rest = rest.strip_suffix(['\\', '/']).unwrap_or(rest);
    let parts: Vec<&str> = rest.split(['\\', '/']).collect();
    parts.iter().try_for_each(|part| check_name(part))?;
    Ok(parts)
}

/// Never a drive itself or a folder directly on it.
pub(crate) fn check_folder(folder: &Path) -> Result<(), Invalid> {
    if check_full(folder)?.len() < 2 {
        return invalid(format!("{} is not a folder of the game", folder.display()));
    }
    Ok(())
}

/// To open a folder to everybody, its marks are not enough: there are folders
/// of the system (`Windows\Temp`) in which everybody can put them. None of
/// those is in one called `StarCitizen`, as every channel of the launcher is.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn check_library(folder: &Path) -> Result<(), Invalid> {
    match check_full(folder)?[..] {
        [.., library, _] if library.eq_ignore_ascii_case("StarCitizen") => Ok(()),
        _ => invalid(format!("{} is not in a folder called StarCitizen", folder.display())),
    }
}

pub(crate) fn check_launcher(launcher: &Path) -> Result<(), Invalid> {
    match check_full(launcher)?[..] {
        [_, .., file] if file.eq_ignore_ascii_case("RSI Launcher.exe") => Ok(()),
        _ => invalid(format!("{} is not the RSI launcher", launcher.display())),
    }
}

/// The product of EasyAntiCheat's `Settings.json`, which becomes an argument
/// of its setup: 32 hexadecimal digits and nothing else.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn anti_cheat_product(settings: &[u8]) -> Result<String, Invalid> {
    let settings = settings.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(settings);
    let settings: serde_json::Value = match serde_json::from_slice(settings) {
        Ok(settings) => settings,
        Err(error) => return invalid(format!("EasyAntiCheat's Settings.json: {error}")),
    };
    let product = settings["productid"].as_str().map(str::trim).unwrap_or_default();
    if product.len() != 32 || !product.bytes().all(|b| b.is_ascii_hexdigit()) {
        return invalid("EasyAntiCheat's Settings.json has no valid productid");
    }
    Ok(product.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_files_the_tool_changes() {
        for path in [
            "USER.cfg",
            "data/system.cfg",
            r"data\Localization\chinese_(simplified)\global.ini",
            "user/client/0/Profiles/default/actionmaps.xml",
            "user/client/0/Profiles/default/sctoolbox_backup/actionmaps_2027-01-02T10-00-00.xml",
            "user/client/0/Controls/Mappings/我的 布局.xml",
        ] {
            assert!(Target::parse(path).is_ok(), "{path}");
        }
        let target = Target::parse(r"data\Localization\english/global.ini").unwrap();
        assert_eq!((target.folders(), target.file()), (&["data", "Localization", "english"][..], "global.ini"));
    }

    #[test]
    fn only_a_channel_is_opened_to_everybody() {
        assert!(check_library(Path::new(r"D:\Games\StarCitizen\LIVE")).is_ok());
        assert!(check_library(Path::new(r"D:\starcitizen\PTU")).is_ok());
        for path in [r"C:\Windows\Temp", r"C:\StarCitizen", r"C:\StarCitizen\LIVE\user", r"C:\StarCitizen\..\Windows"] {
            assert!(check_library(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn nothing_else() {
        for path in [
            "",
            "/",
            "/user.cfg",
            "./user.cfg",
            "../PTU/user.cfg",
            r"data\Localization\..\..\Bin64\a.ini",
            r"C:\Windows\win.ini",
            "C:user.cfg",
            r"\\server\share\user.cfg",
            r"\\?\C:\user.cfg",
            "user.cfg/",
            "user.cfg ",
            "user.cfg.",
            "user.cfg:stream",
            "user.cfg\0",
            "data//system.cfg",
            "Data.p4k",
            "Bin64/dbghelp.dll",
            "Bin64/StarCitizen.exe",
            "EasyAntiCheat/Settings.json",
            "data/Localization/x.dll",
            "data/Localization/a.ini:b.ini",
            "data/Localization/CON.ini",
            "data/Localization/com1 .ini",
            "data/Localization/LPT².ini",
            "data/Localization/GLOBAL~1.INI",
            "data/Localization/a?.ini",
            "user/a.exe",
            "data",
        ] {
            assert!(Target::parse(path).is_err(), "{path:?}");
        }
        let deep = format!("user/{}a.xml", "a/".repeat(MAX_DEPTH));
        assert!(Target::parse(&deep).is_err());
        assert!(Target::parse(&format!("user/{}.xml", "a".repeat(MAX_RELATIVE))).is_err());
        // Names that only look like devices.
        assert!(Target::parse("user/console.xml").is_ok() && Target::parse("user/com10.xml").is_ok());
    }

    #[test]
    fn folders_are_full_paths_on_a_drive() {
        let check = |path: &str| check_folder(Path::new(path)).is_ok();
        assert!(check(r"C:\Program Files\Roberts Space Industries\StarCitizen\LIVE"));
        assert!(check(r"d:\游戏\StarCitizen\PTU\"));
        assert!(check("D:/SC/StarCitizen/LIVE"));
        for path in [
            "",
            "C:",
            r"C:\",
            r"C:\LIVE",
            r"C:LIVE\a",
            r"\StarCitizen\LIVE",
            r"StarCitizen\LIVE",
            r"\\server\share\StarCitizen\LIVE",
            r"\\?\C:\StarCitizen\LIVE",
            r"\\.\C:\StarCitizen\LIVE",
            r"C:\StarCitizen\..\Windows\System32",
            r"C:\StarCitizen\\LIVE",
            r"C:\StarCitizen\LIVE.",
            "é:\\StarCitizen\\LIVE",
            "/home/a/StarCitizen/LIVE",
        ] {
            assert!(!check(path), "{path:?}");
        }
    }

    #[test]
    fn only_the_launcher_by_name() {
        let check = |path: &str| check_launcher(Path::new(path)).is_ok();
        assert!(check(r"C:\Program Files\Roberts Space Industries\RSI Launcher\rsi launcher.exe"));
        assert!(!check(r"C:\Windows\System32\cmd.exe"));
        assert!(!check(r"C:\RSI Launcher\RSI Launcher.exe:cmd.exe"));
        assert!(!check("RSI Launcher.exe"));
        assert!(!check(r"C:\RSI Launcher.exe"));
    }

    #[test]
    fn the_product_is_an_argument_and_nothing_more() {
        let read = |product: &str| anti_cheat_product(format!(r#"{{"productid":"{product}"}}"#).as_bytes());
        let id = "0123456789abcdef0123456789ABCDEF";
        assert_eq!(read(id).unwrap(), id);
        assert_eq!(read(&format!(" {id} ")).unwrap(), id);
        assert!(read("").is_err() && read("install").is_err() && read(&format!("{id} /x")).is_err());
        assert!(anti_cheat_product(b"{}").is_err() && anti_cheat_product(b"no").is_err());
    }
}
