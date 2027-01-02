//! The RSI Launcher in other languages and with more downloads at a time: a
//! changed page script, published for each of its versions, goes into its
//! `app.asar`. How, without touching anything else, is `sctoolbox_asar`'s.

use crate::files;
use crate::install::{below, local_path, wine_prefix};
use crate::localization::read_members;
use anyhow::{Context, Result, ensure};
use sctoolbox_asar::{Archive, MARK, MAX_SCRIPT};
use std::fs::File;
use std::path::{Path, PathBuf};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, Signal, System, UpdateKind};

/// In the launcher's folder.
const ARCHIVE: &str = "resources/app.asar";
pub const PROGRAM: &str = "RSI Launcher.exe";
const INSTALLED: &str = "Roberts Space Industries/RSI Launcher";
/// Below `%ProgramData%`.
const SHORTCUT: &str = "Microsoft/Windows/Start Menu/Programs/Roberts Space Industries/RSI Launcher.lnk";

/// How the lines of the script start that hold the player's choices.
const LANGUAGE: &str = "const SC_TOOLBOX_ENABLED_LOCALIZATION = ";
const BOOST: &str = "const SC_TOOLBOX_ENABLE_DOWNLOADER_BOOST = ";

/// What the launcher can be shown in. Not the languages of the game's texts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    English,
    Simplified,
    Traditional,
    French,
}

impl Language {
    pub const ALL: [Self; 4] = [Self::English, Self::Simplified, Self::Traditional, Self::French];

    /// As the script calls it.
    pub fn id(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Simplified => "zh_CN",
            Self::Traditional => "zh_TW",
            Self::French => "fr",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::Simplified => "简体中文",
            Self::Traditional => "繁體中文",
            Self::French => "Français",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.id() == id)
    }
}

/// The player's choices. `None` is what a script has no choice for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    pub language: Option<Language>,
    /// Lets the launcher load more files at a time.
    pub boost: Option<bool>,
}

impl Options {
    pub fn read(script: &str) -> Self {
        let value = |start: &str| {
            let value = script.lines().find_map(|line| line.trim().strip_prefix(start))?;
            Some(value.trim_end_matches(';').trim_matches('"'))
        };
        Self {
            language: value(LANGUAGE).map(|id| Language::from_id(id).unwrap_or_default()),
            boost: value(BOOST).map(|value| value == "true"),
        }
    }

    /// What this one doesn't say is taken from `other`.
    pub fn or(self, other: Self) -> Self {
        Self { language: self.language.or(other.language), boost: self.boost.or(other.boost) }
    }

    /// The script with these choices.
    pub fn write(self, script: &str) -> String {
        let line = |line: &str| {
            let (indent, text) = line.split_at(line.len() - line.trim_start().len());
            let end = &text[text.trim_end().len()..];
            match (self.language, self.boost) {
                (Some(language), _) if text.starts_with(LANGUAGE) => {
                    format!("{indent}{LANGUAGE}\"{}\";{end}", language.id())
                }
                (_, Some(boost)) if text.starts_with(BOOST) => format!("{indent}{BOOST}{boost};{end}"),
                _ => line.to_owned(),
            }
        };
        script.split_inclusive('\n').map(line).collect()
    }
}

/// The script in a downloaded archive.
pub fn read_script(path: &Path) -> Result<String> {
    let script = read_members(path, "main.js")?.into_iter().next().context("no main.js in the archive")?;
    ensure!(script.contains(MARK) && script.len() <= MAX_SCRIPT, "its main.js is no script for the launcher");
    Ok(script)
}

/// An installed launcher.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launcher {
    pub folder: PathBuf,
    /// Of its page: a hash, not what it calls its version.
    pub version: String,
    pub patched: bool,
    /// Whether [`restore`] can take the change back.
    pub restorable: bool,
    pub options: Options,
}

impl Launcher {
    pub fn read(folder: &Path) -> Result<Self> {
        let path = folder.join(ARCHIVE);
        let read = || -> Result<Self> {
            let mut archive = Archive::open(File::open(&path)?)?;
            let script = archive.script()?;
            Ok(Self {
                folder: folder.to_owned(),
                version: archive.version().to_owned(),
                patched: script.contains(MARK),
                restorable: archive.has_original(),
                options: Options::read(&script),
            })
        };
        read().with_context(|| format!("reading {}", path.display()))
    }

    /// Puts a script for its version in. Look for
    /// [`files::system_error`]: the folder mostly belongs to the administrator.
    pub fn patch(&self, script: &str) -> Result<()> {
        self.rewrite(|archive, new| {
            ensure!(archive.version() == self.version, "the launcher was updated in the meantime");
            Ok(archive.patch(script, new)?)
        })
    }

    /// Puts the launcher's own script back.
    pub fn restore(&self) -> Result<()> {
        self.rewrite(|archive, new| Ok(archive.restore(new)?))
    }

    /// A crash or a full disk leaves the old archive.
    fn rewrite(&self, change: impl FnOnce(&mut Archive<File>, &mut File) -> Result<()>) -> Result<()> {
        let path = self.folder.join(ARCHIVE);
        let write = || -> Result<()> {
            // Where it is a link, what it leads to changes.
            let path = path.canonicalize()?;
            let mut archive = Archive::open(File::open(&path)?)?;
            let mut new = files::temporary(path.parent().context("a file without a folder")?)?;
            change(&mut archive, new.as_file_mut())?;
            // Windows doesn't replace open files.
            drop(archive);
            files::replace(&path, new)
        };
        write().with_context(|| format!("writing {}", path.display()))
    }
}

/// Whether it runs, or its setup: then its files had better stay.
pub fn is_running() -> bool {
    let Ok(mut system) = System::new() else { return false };
    let what = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always);
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, what);
    system.processes().values().any(|process| {
        let program = process.cmd().first().map(|program| program.to_string_lossy());
        is_launcher(&process.name().to_string_lossy()) || program.is_some_and(|program| is_launcher(&program))
    })
}

/// Ends it, for the one that is about to be started: a second one only brings
/// the first to the front. Not its setup.
pub fn close() {
    let Ok(mut system) = System::new() else { return };
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let all = system.processes().values();
    // Linux keeps 15 letters of a name.
    let name = if cfg!(windows) { PROGRAM } else { &PROGRAM[..15] };
    let running: Vec<_> = all.filter(|process| process.name().to_string_lossy() == name).collect();
    running.iter().for_each(|process| {
        if process.kill_with(Signal::Term).is_none() {
            process.kill();
        }
    });
    let pids: Vec<_> = running.iter().map(|process| process.pid()).collect();
    for _ in 0..30 {
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, ProcessRefreshKind::nothing());
        if pids.iter().all(|pid| system.process(*pid).is_none()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Under Wine a program is one of its name, cut after 15 letters, or of its
/// Windows path.
fn is_launcher(program: &str) -> bool {
    program.rsplit(['/', '\\']).next().is_some_and(|name| name.starts_with("RSI Launcher"))
}

/// The folder the launcher is in. `chosen` is that folder, the program in it
/// or a Wine prefix; `game` a folder of the game; `prefix` where Wine has it.
pub fn find(chosen: Option<&Path>, game: Option<&Path>, prefix: Option<&Path>) -> Option<PathBuf> {
    let set = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|path| path.is_absolute());
    if cfg!(windows) {
        let installed = shortcut(&set("ProgramData")?, None).into_iter();
        let installed = installed.chain(set("ProgramFiles").map(|programs| programs.join(INSTALLED)));
        return find_in(chosen, game, None, installed);
    }
    find_in(chosen, game, prefix, [])
}

/// Only where the player points to, for a choice that has to be right.
pub fn find_at(chosen: &Path) -> Option<PathBuf> {
    find_in(Some(chosen), None, None, [])
}

fn find_in(
    chosen: Option<&Path>,
    game: Option<&Path>,
    prefix: Option<&Path>,
    installed: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    let chosen_places = chosen.into_iter().flat_map(|path| {
        let around = [Some(path), path.parent()].into_iter().flatten().map(Path::to_owned);
        around.chain(below(path, "RSI Launcher")).chain(in_prefix(path))
    });
    // `…/Roberts Space Industries/StarCitizen/LIVE` is beside the launcher.
    let beside = game.into_iter().flat_map(Path::ancestors).skip(1).take(4);
    let beside =
        beside.flat_map(|folder| ["RSI Launcher", INSTALLED].into_iter().filter_map(|name| below(folder, name)));
    let own = [chosen, game].into_iter().flatten().filter_map(wine_prefix);
    let prefixes = own.chain(prefix).flat_map(in_prefix);
    let mut places = chosen_places.chain(beside).chain(prefixes).chain(installed);
    places.find(|folder| folder.join(ARCHIVE).is_file())
}

fn in_prefix(prefix: &Path) -> impl Iterator<Item = PathBuf> {
    let drive = prefix.join("drive_c");
    let linked = below(&drive, "ProgramData").and_then(|data| shortcut(&data, Some(prefix)));
    linked.into_iter().chain(below(&drive, &format!("Program Files/{INSTALLED}")))
}

/// Where the start menu's shortcut leads.
fn shortcut(program_data: &Path, prefix: Option<&Path>) -> Option<PathBuf> {
    let link = std::fs::read(below(program_data, SHORTCUT)?).ok()?;
    local_path(&working_folder(&link)?, prefix)
}

/// The folder a shortcut (MS-SHLLINK) starts its program in: for the
/// launcher the one it is in, and unlike the program's path always Unicode.
fn working_folder(link: &[u8]) -> Option<String> {
    let number = |at: usize, size: usize| {
        let bytes = link.get(at..at.checked_add(size)?)?;
        Some(bytes.iter().rev().fold(0, |number, byte| number << 8 | usize::from(*byte)))
    };
    let flags = number(0x14, 4)?;
    let has = |flag: usize| flags & flag != 0;
    if number(0, 4)? != 0x4C || !has(0x10) || !has(0x80) {
        return None;
    }
    let mut at = 0x4C;
    if has(0x01) {
        at += 2 + number(at, 2)?;
    }
    if has(0x02) {
        at += number(at, 4)?;
    }
    // A name and a relative path come first.
    for _ in [0x04, 0x08].into_iter().filter(|flag| has(*flag)) {
        at += 2 + 2 * number(at, 2)?;
    }
    let length = 2 * number(at, 2)?;
    let text: Vec<u16> =
        link.get(at + 2..at + 2 + length)?.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    const SCRIPT: &str = "(() => {\r\n    const SC_TOOLBOX_ENABLED_LOCALIZATION = \"en\";\r\n  const SC_TOOLBOX_ENABLE_DOWNLOADER_BOOST = false;\n\nlet a = `const SC_TOOLBOX`;";
    const PAGE: &str = "app/launcher/static/js/index.b2243dcc.js";

    /// An archive with a page and another file after it.
    fn archive(page: &str) -> Vec<u8> {
        let mut header = format!(
            r#"{{"size":{},"offset":"0"}},"z.js":{{"size":4,"offset":"{}"}},"n.node":{{"size":9,"unpacked":true}}"#,
            page.len(),
            page.len()
        );
        header = format!(r#"{{"files":{{"index.b2243dcc.js":{header}}}}}"#);
        for folder in PAGE.split('/').rev().skip(1) {
            header = format!(r#"{{"files":{{"{folder}":{header}}}}}"#);
        }
        header += &" ".repeat(header.len().next_multiple_of(4) - header.len());
        let sizes = [4, header.len() + 8, header.len() + 4, header.len()].map(|size| (size as u32).to_le_bytes());
        [&sizes.concat(), header.as_bytes(), page.as_bytes(), b"rest"].concat()
    }

    fn install(folder: &Path, page: &str) -> PathBuf {
        files::write_atomic(&folder.join(ARCHIVE), &archive(page)).unwrap();
        folder.to_owned()
    }

    #[test]
    fn a_launcher_is_changed_and_changed_back() {
        let dir = tempfile::tempdir().unwrap();
        let folder = install(dir.path(), "original");
        let path = folder.join(ARCHIVE);
        let before = std::fs::read(&path).unwrap();
        let found = Launcher::read(&folder).unwrap();
        let untouched = Launcher { folder: folder.clone(), version: "b2243dcc".into(), ..Launcher::default() };
        assert_eq!(found, untouched);

        let options = Options { language: Some(Language::Simplified), boost: Some(true) };
        found.patch(&options.write(SCRIPT)).unwrap();
        let patched = Launcher { patched: true, restorable: true, options, ..untouched.clone() };
        assert_eq!(Launcher::read(&folder).unwrap(), patched);

        // For another version, or none at all.
        let other = Launcher { version: "1".into(), ..untouched.clone() };
        assert!(other.patch(SCRIPT).is_err() && found.patch("<html>").is_err());
        assert_eq!(Launcher::read(&folder).unwrap(), patched);

        patched.restore().unwrap();
        assert!(patched.restore().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // Nothing temporary stays.
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_damaged_archive_stays_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = install(dir.path(), "original").join(ARCHIVE);
        let whole = std::fs::read(&path).unwrap();
        let half = &whole[..whole.len() / 2];
        std::fs::write(&path, half).unwrap();
        assert!(Launcher::read(dir.path()).is_err());
        let launcher = Launcher { folder: dir.path().into(), version: "b2243dcc".into(), ..Launcher::default() };
        let error = launcher.patch(SCRIPT).unwrap_err();
        assert_ne!(files::system_error(&error), Some(ErrorKind::PermissionDenied), "{error:#}");
        assert_eq!(std::fs::read(&path).unwrap(), half);
    }

    /// Needs a user that permissions apply to.
    #[cfg(unix)]
    #[test]
    fn permissions_stay_and_missing_ones_are_told() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = install(dir.path(), "original").join(ARCHIVE);
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // Another name of the file, as in a backup, keeps the original.
        let second = dir.path().join("second");
        std::fs::hard_link(&path, &second).unwrap();
        mode(&path, 0o750);
        let launcher = Launcher::read(dir.path()).unwrap();
        launcher.patch(SCRIPT).unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o750);
        assert_eq!(std::fs::read(&second).unwrap(), archive("original"));

        let resources = path.parent().unwrap();
        mode(resources, 0o555);
        let error = launcher.patch(SCRIPT).unwrap_err();
        mode(resources, 0o755);
        assert_eq!(files::system_error(&error), Some(ErrorKind::PermissionDenied), "{error:#}");
    }

    #[test]
    fn choices_are_lines_of_the_script() {
        let english = Options { language: Some(Language::English), boost: Some(false) };
        assert_eq!(Options::read(SCRIPT), english);
        assert_eq!(english.write(SCRIPT), SCRIPT);
        for language in Language::ALL {
            for boost in [false, true] {
                let options = Options { language: Some(language), boost: Some(boost) };
                let script = options.write(SCRIPT);
                assert_eq!(Options::read(&script), options);
                assert_eq!(english.write(&script), SCRIPT);
            }
        }
        // A script that knows less, and one of a later time.
        assert_eq!(Options::read("let a;"), Options::default());
        assert_eq!(english.write("let a;"), "let a;");
        assert_eq!(Options::default().write(SCRIPT), SCRIPT);
        let unknown = Options::read("const SC_TOOLBOX_ENABLED_LOCALIZATION = \"xx\";");
        assert_eq!(unknown, Options { language: Some(Language::English), boost: None });
        assert_eq!(unknown.or(Options { language: None, boost: Some(true) }).boost, Some(true));
    }

    /// A shortcut as the launcher's setup makes it.
    fn link(folder: &str) -> Vec<u8> {
        let mut link = vec![0; 0x4C];
        link[0] = 0x4C;
        link[0x14] = 0xF7;
        link.extend([3, 0, 1, 2, 3]); // The target for the shell.
        link.extend([6, 0, 0, 0, 9, 9]); // The target's path, maybe not Unicode.
        for text in ["RSI Launcher", folder, "", "icon"] {
            link.extend((text.encode_utf16().count() as u16).to_le_bytes());
            link.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        }
        link
    }

    #[test]
    fn a_shortcut_leads_to_the_launcher() {
        let good = link(r"D:\游戏\RSI Launcher");
        assert_eq!(working_folder(&good).as_deref(), Some(r"D:\游戏\RSI Launcher"));
        for length in 0..good.len() - 30 {
            working_folder(&good[..length]);
        }
        assert_eq!(working_folder(&good[..0x60]), None);
        assert_eq!(working_folder(&[0xFF; 200]), None);
        assert_eq!(working_folder(b""), None);
    }

    #[test]
    fn finds_the_launcher_beside_the_game_or_where_told() {
        let dir = tempfile::tempdir().unwrap();
        let games = dir.path().join("Roberts Space Industries");
        let launcher = install(&games.join("RSI Launcher"), "x");
        let game = games.join("StarCitizen/LIVE");
        let find = |chosen: Option<&Path>, game| find_in(chosen, game, None, []);
        assert_eq!(find(None, Some(&game)), Some(launcher.clone()));
        assert_eq!(find(None, None), None);
        for chosen in [launcher.clone(), launcher.join(PROGRAM), games.clone()] {
            assert_eq!(find(Some(&chosen), None), Some(launcher.clone()), "{}", chosen.display());
        }
        // The player's choice comes first, unless it is gone.
        let other = install(&dir.path().join("other"), "x");
        assert_eq!(find(Some(&other), Some(&game)), Some(other));
        assert_eq!(find(Some(&dir.path().join("gone")), Some(&game)), Some(launcher));
    }

    #[cfg(not(windows))]
    #[test]
    fn finds_the_launcher_in_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("star-citizen");
        let drive = prefix.join("drive_c");
        let launcher = install(&drive.join("Program Files").join(INSTALLED), "x");
        let game = drive.join("Games/StarCitizen/LIVE");
        assert_eq!(find_in(None, Some(&game), None, []), Some(launcher.clone()));
        assert_eq!(find_in(Some(&prefix), None, None, []), Some(launcher.clone()));
        assert_eq!(find_in(None, None, Some(&prefix), []), Some(launcher));
        // Its shortcut knows better.
        let moved = install(&drive.join("游戏/RSI Launcher"), "x");
        files::write_atomic(&drive.join("ProgramData").join(SHORTCUT), &link(r"C:\游戏\RSI Launcher")).unwrap();
        assert_eq!(find_in(None, None, Some(&prefix), []), Some(moved));
    }

    #[test]
    fn the_launcher_is_known_by_its_name() {
        for name in
            ["RSI Launcher.ex", r"C:\Program Files\RSI Launcher\RSI Launcher.exe", "RSI Launcher-Setup-2.19.2.exe"]
        {
            assert!(is_launcher(name), "{name}");
        }
        for name in ["", "/RSI Launcher/game.exe", r"C:\RSI Launcher\resources\LauncherSupport.exe", "bash"] {
            assert!(!is_launcher(name), "{name}");
        }
    }
}
