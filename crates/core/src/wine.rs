//! The Windows side of the game: the user's folder with what the launcher and
//! the game keep in it. Elsewhere than on Windows that is in a Wine or Proton
//! prefix, which the community's tools put in places of their own.

use crate::files;
use crate::install::{self, below, wine_prefix};
use crate::settings::Wine;
use regex::Regex;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Below the user's folder.
const LOG: &str = "AppData/Roaming/rsilauncher/logs/log.log";
const INSTALLED: &str = "drive_c/Program Files/Roberts Space Industries";
/// The launcher as a Flatpak, github.com/mactan-sc/rsilauncher.
const FLATPAK: &str = "io.github.mactan_sc.RSILauncher";

/// Where the game's Windows side is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Place {
    /// The folder with `drive_c`; none on Windows.
    pub prefix: Option<PathBuf>,
    /// `C:\Users\<name>` of whoever plays.
    pub user: Option<PathBuf>,
}

impl Place {
    /// What the player set, or what is found. `launcher` and `game` are folders
    /// the player chose, which may be in the prefix.
    pub fn find(set: &Wine, launcher: Option<&Path>, game: Option<&Path>) -> Self {
        if cfg!(windows) {
            return Self { prefix: None, user: std::env::var_os("USERPROFILE").map(PathBuf::from) };
        }
        Self::find_in(set, launcher, game, candidates)
    }

    fn find_in(
        set: &Wine,
        launcher: Option<&Path>,
        game: Option<&Path>,
        others: impl FnOnce() -> Vec<PathBuf>,
    ) -> Self {
        let around = |folder: Option<&Path>| folder.and_then(wine_prefix).and_then(prefix_at);
        let prefix = set.prefix.as_deref().and_then(prefix_at).or_else(|| around(launcher)).or_else(|| around(game));
        let prefix = prefix.or_else(|| best(others(), game));
        let user = set.user.clone().filter(|user| user.is_dir());
        let user = user.or_else(|| user_in(prefix.as_deref()?));
        Self { prefix, user }
    }

    /// The RSI Launcher's.
    pub fn log(&self) -> Option<PathBuf> {
        self.user.as_deref().and_then(|user| below(user, LOG))
    }

    /// A folder below the user's `AppData`, whatever the case of its names.
    /// One that isn't there yet is where it would be.
    pub fn app_data(&self, path: &str) -> Option<PathBuf> {
        let folder = self.user.as_ref()?.join("AppData");
        Some(below(&folder, path).unwrap_or_else(|| folder.join(path)))
    }

    /// Where the launcher puts the game unless it is told otherwise.
    pub(crate) fn library(&self) -> Option<PathBuf> {
        below(self.prefix.as_deref()?, &format!("{INSTALLED}/StarCitizen"))
    }
}

/// The prefix someone means with `path`: itself, something in its `drive_c`, or
/// the folder around it, which Steam (`pfx`) and nix-citizen (`prefix`) have.
pub fn prefix_at(path: &Path) -> Option<PathBuf> {
    let inside = wine_prefix(path).map(Path::to_path_buf);
    let around = ["", "pfx", "prefix"].map(|name| if name.is_empty() { path.to_owned() } else { path.join(name) });
    inside.into_iter().chain(around).find(|prefix| prefix.join("drive_c").is_dir())
}

/// The user's folder someone means with `path`: itself, something in its
/// `AppData`, or a prefix.
pub fn user_at(path: &Path) -> Option<PathBuf> {
    let has = |user: &Path| below(user, "AppData").is_some_and(|data| data.is_dir());
    path.ancestors().find(|user| has(user)).map(Path::to_path_buf).or_else(|| user_in(&prefix_at(path)?))
}

/// Of the prefixes with the launcher in them: the one whose launcher knows the
/// game, otherwise the one that was used last.
fn best(prefixes: Vec<PathBuf>, game: Option<&Path>) -> Option<PathBuf> {
    let used = |prefix: PathBuf| {
        let log = log_in(&prefix);
        let knows = || {
            let (log, game) = (files::read_text(log.as_deref()?).ok()??, game?);
            let games = install::find_games(None, &log, Some(&prefix), &install::channels()).ok()?;
            Some(games.iter().any(|known| known.starts_with(game) || game.starts_with(known)))
        };
        let knows = knows().unwrap_or(false);
        let when = log.as_deref().and_then(changed);
        (when.is_some() || below(&prefix, INSTALLED).is_some()).then_some((knows, when, prefix))
    };
    let mut best: Option<(bool, Option<std::time::SystemTime>, PathBuf)> = None;
    for other in prefixes.into_iter().filter_map(used) {
        // The first one of equals.
        if best.as_ref().is_none_or(|best| (other.0, other.1) > (best.0, best.1)) {
            best = Some(other);
        }
    }
    best.map(|(.., prefix)| prefix)
}

fn changed(path: &Path) -> Option<std::time::SystemTime> {
    path.metadata().ok()?.modified().ok()
}

fn users(prefix: &Path) -> Vec<PathBuf> {
    let users = std::fs::read_dir(prefix.join("drive_c/users")).into_iter().flatten().flatten();
    let mut users: Vec<PathBuf> = users.map(|user| user.path()).filter(|user| user.is_dir()).collect();
    users.sort();
    users
}

fn log_in(prefix: &Path) -> Option<PathBuf> {
    let logs = users(prefix).into_iter().filter_map(|user| below(&user, LOG));
    logs.filter_map(|log| Some((changed(&log)?, log))).max().map(|(_, log)| log)
}

/// The one whose launcher ran last. Before it did: Proton always calls its user
/// `steamuser`, Wine as the system does.
fn user_in(prefix: &Path) -> Option<PathBuf> {
    // <user>/AppData/Roaming/rsilauncher/logs/log.log
    if let Some(log) = log_in(prefix) {
        return log.ancestors().nth(5).map(Path::to_path_buf);
    }
    let named = |name: &str| Some(prefix.join("drive_c/users").join(name)).filter(|user| user.is_dir());
    let own = std::env::var("USER").ok().filter(|name| !name.is_empty() && !name.contains('/'));
    let other = |user: &PathBuf| !["Public", "Default", "All Users"].iter().any(|name| user.ends_with(name));
    named("steamuser").or_else(|| named(&own?)).or_else(|| users(prefix).into_iter().find(other))
}

/// Every prefix the tools for Linux are known to make or to have written down.
pub fn candidates() -> Vec<PathBuf> {
    let folder = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|path| path.is_absolute());
    let Some(home) = folder("HOME") else { return Vec::new() };
    let data = folder("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local/share"));
    let config = folder("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    candidates_in(folder("WINEPREFIX"), &home, &data, &config)
}

fn candidates_in(set: Option<PathBuf>, home: &Path, data: &Path, config: &Path) -> Vec<PathBuf> {
    let flatpak = |app: &str| home.join(".var/app").join(app);
    let (lutris, heroic) = (flatpak("net.lutris.Lutris"), flatpak("com.heroicgameslauncher.hgl"));
    let steam = flatpak("com.valvesoftware.Steam");
    let mut found: Vec<PathBuf> = set.into_iter().collect();
    // LUG Helper: the prefix it was last used with.
    let helper = files::read_text(&config.join("starcitizen-lug/winedir.conf")).ok().flatten();
    found.extend(helper.map(|path| PathBuf::from(path.trim())));
    found.push(flatpak(FLATPAK).join("data/prefix"));
    // Each has a file for every game that names its prefix.
    for folder in [
        data.join("lutris/games"),
        config.join("lutris/games"),
        lutris.join("data/lutris/games"),
        config.join("heroic/GamesConfig"),
        heroic.join("config/heroic/GamesConfig"),
    ] {
        entries(&folder).iter().for_each(|file| found.extend(named_in(file)));
    }
    found.extend(named_in(&data.join("faugus-launcher/games.json")));
    found.extend(named_in(&flatpak("io.github.Faugus.faugus-launcher").join("data/faugus-launcher/games.json")));
    // `~/Games/star-citizen` of LUG Helper and Lutris, `rsi-launcher` and
    // `star-citizen` of nix-citizen, `umu/umu-starcitizen` of umu.
    for folder in [
        home.join("Games"),
        home.join("Games/umu"),
        home.join("Games/Heroic/Prefixes"),
        home.join("Games/Heroic/Prefixes/default"),
        home.join("Faugus"),
        data.join("bottles/bottles"),
        flatpak("com.usebottles.bottles").join("data/bottles/bottles"),
    ] {
        found.extend(entries(&folder));
    }
    let mut libraries = vec![data.join("Steam"), home.join(".steam/steam"), steam.join("data/Steam")];
    libraries.push(steam.join(".local/share/Steam"));
    let more: Vec<PathBuf> = libraries.iter().flat_map(|library| libraries_of(library)).collect();
    libraries.extend(more);
    libraries.iter().for_each(|library| found.extend(entries(&library.join("steamapps/compatdata"))));
    found.push(home.join(".wine"));

    let mut prefixes: Vec<PathBuf> = Vec::new();
    for prefix in found.iter().filter_map(|path| prefix_at(path)) {
        // Links lead to the same one.
        let same = |other: &PathBuf| std::fs::canonicalize(other).ok() == std::fs::canonicalize(&prefix).ok();
        if !prefixes.iter().any(same) {
            prefixes.push(prefix);
        }
    }
    prefixes
}

fn entries(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut entries: Vec<PathBuf> = entries.map(|entry| entry.path()).collect();
    entries.sort();
    entries
}

/// `prefix: /path` in YAML, `"winePrefix": "/path"` or `"prefix": "/path"` in
/// JSON.
fn named_in(file: &Path) -> Vec<PathBuf> {
    paths_in(file, r#"(?m)(?:^\s*prefix:\s*|"(?:winePrefix|prefix)"\s*:\s*)["']?(/[^"'\r\n]+)"#)
}

fn libraries_of(steam: &Path) -> Vec<PathBuf> {
    paths_in(&steam.join("steamapps/libraryfolders.vdf"), r#""path"\s+"(/[^"\r\n]+)""#)
}

fn paths_in(file: &Path, pattern: &str) -> Vec<PathBuf> {
    let (Ok(Some(text)), Ok(pattern)) = (files::read_text(file), Regex::new(pattern)) else { return Vec::new() };
    pattern.captures_iter(&text).map(|found| PathBuf::from(found[1].trim_end())).collect()
}

/// How the launcher in this prefix is started: the command and its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(&'static str, PathBuf)>,
}

impl Start {
    /// The player's own command, or that of the tool that made the prefix.
    pub fn find(set: &Wine, prefix: Option<&Path>, launcher: Option<&Path>) -> Option<Self> {
        let installed = |name: &str| {
            let places = std::env::var_os("PATH")?;
            std::env::split_paths(&places).map(|place| place.join(name)).find(|program| program.is_file())
        };
        if let Some(command) = set.launch.as_deref().map(str::trim).filter(|command| !command.is_empty()) {
            return Some(Self::new("/bin/sh", ["-c", command]));
        }
        Self::find_in(prefix?, launcher, installed)
    }

    fn find_in(prefix: &Path, launcher: Option<&Path>, installed: impl Fn(&str) -> Option<PathBuf>) -> Option<Self> {
        // LUG Helper.
        let script = prefix.join("sc-launch.sh");
        if script.is_file() {
            return Some(Self::new("/bin/sh", ["-c", r#"exec bash "$0""#, script.to_str()?]));
        }
        if prefix.components().any(|part| part.as_os_str() == FLATPAK) {
            return Some(Self::new(installed("flatpak")?, ["run", FLATPAK]));
        }
        // nix-citizen notes its version in the prefix.
        let marked = |folder: &Path| {
            let note = files::read_text(&folder.join(".migration-state")).ok().flatten();
            note.is_some_and(|note| note.contains("nix-citizen"))
        };
        if marked(prefix) || prefix.parent().is_some_and(marked) {
            return installed("rsi-launcher").or_else(|| installed("star-citizen")).map(|own| Self::new(own, []));
        }
        // …/compatdata/<id>/pfx: a game that was added to Steam.
        let parts: Vec<_> = prefix.components().rev().map(|part| part.as_os_str().to_string_lossy()).collect();
        if let [pfx, id, folder, ..] = parts.as_slice()
            && (pfx == "pfx" && folder == "compatdata")
        {
            let id: u64 = id.parse().ok()?;
            let id = if id > u64::from(u32::MAX >> 1) { id << 32 | 0x0200_0000 } else { id };
            return Some(Self::new(installed("steam")?, [format!("steam://rungameid/{id}").as_str()]));
        }
        // Proton leaves its version; umu starts it outside of Steam.
        if ["pfx", "version", "tracked_files"].iter().any(|name| prefix.join(name).exists()) {
            let mut start = Self::new(installed("umu-run")?, [launcher?.join(crate::launcher::PROGRAM).to_str()?]);
            start.env = vec![("WINEPREFIX", prefix.into()), ("GAMEID", "umu-starcitizen".into())];
            return Some(start);
        }
        None
    }

    fn new<const N: usize>(program: impl Into<PathBuf>, args: [&str; N]) -> Self {
        Self { program: program.into(), args: args.map(str::to_owned).to_vec(), env: Vec::new() }
    }

    /// For the player to read.
    pub fn text(&self) -> String {
        // What the shell runs: a script, or the command itself.
        let shell = self.program == Path::new("/bin/sh");
        let script = self.args.last().filter(|_| shell).cloned();
        let words = || {
            let name = self.program.file_name().unwrap_or_default().to_string_lossy().into_owned();
            std::iter::once(name).chain(self.args.iter().cloned()).collect::<Vec<_>>().join(" ")
        };
        script.unwrap_or_else(words)
    }

    /// It lives on when this program ends. `affinity` has a bit for each
    /// processor it may use; Steam, which runs already, starts it on all.
    pub fn run(&self, affinity: Option<u64>) -> std::io::Result<()> {
        let mut command = Command::new(&self.program);
        if let Some(processors) = affinity {
            command = Command::new("taskset");
            command.arg(format!("{processors:x}")).arg(&self.program);
        }
        command.args(&self.args).envs(self.env.iter().map(|(name, value)| (name, value)));
        let none = std::process::Stdio::null;
        command.stdin(none()).stdout(none()).stderr(none());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn()?;
        // Nobody else collects it.
        std::thread::spawn(move || child.wait());
        Ok(())
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn write(path: PathBuf, text: &str) -> PathBuf {
        files::write_atomic(&path, text.as_bytes()).unwrap();
        path
    }

    /// A prefix in which the launcher ran for `user`, and mentioned `game`.
    fn prefix(at: PathBuf, user: &str, game: &str) -> PathBuf {
        write(at.join("drive_c/users").join(user).join(LOG), &format!("Launching Star Citizen from ({game})"));
        at
    }

    fn game(at: PathBuf) -> PathBuf {
        write(at.join("Bin64/StarCitizen.exe"), "");
        write(at.join("Data.p4k"), "");
        at
    }

    fn wine(prefix: &Path) -> Wine {
        Wine { prefix: Some(prefix.into()), ..Wine::default() }
    }

    #[test]
    fn a_prefix_is_known_by_what_is_around_and_in_it() {
        let dir = tempfile::tempdir().unwrap();
        for (folder, name) in [("Games/star-citizen", ""), ("compatdata/123", "pfx"), ("rsi-launcher", "prefix")] {
            let folder = dir.path().join(folder);
            let prefix = if name.is_empty() { folder.clone() } else { folder.join(name) };
            std::fs::create_dir_all(prefix.join("drive_c/users")).unwrap();
            for meant in [folder, prefix.clone(), prefix.join("drive_c"), prefix.join("drive_c/users")] {
                assert_eq!(prefix_at(&meant), Some(prefix.clone()), "{}", meant.display());
            }
        }
        assert_eq!(prefix_at(dir.path()), None);
    }

    #[test]
    fn the_launcher_that_knows_the_game_comes_first() {
        let dir = tempfile::tempdir().unwrap();
        // As the launcher writes it; the folder is called otherwise.
        let live = game(dir.path().join("SC/starcitizen/LIVE"));
        let logged = format!("Z:{}", dir.path().join("SC/StarCitizen/LIVE").display());
        let knows = prefix(dir.path().join("a"), "me", &logged);
        let newer = prefix(dir.path().join("b"), "steamuser", r"C:\Program Files\StarCitizen\LIVE");
        let time = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        let log = log_in(&newer).unwrap();
        std::fs::File::options().write(true).open(&log).unwrap().set_modified(time).unwrap();
        std::fs::create_dir_all(dir.path().join("c/drive_c")).unwrap();
        let all = || vec![dir.path().join("c"), knows.clone(), newer.clone()];
        let find = |set: &Wine, game: Option<&Path>| Place::find_in(set, None, game, all);

        let place = find(&Wine::default(), Some(live.parent().unwrap()));
        assert_eq!(place, Place { prefix: Some(knows.clone()), user: Some(knows.join("drive_c/users/me")) });
        assert_eq!(install::find_installed(None, &place, &install::CHANNELS).unwrap(), [live]);
        assert_eq!(find(&Wine::default(), None).prefix, Some(newer.clone()));
        assert_eq!(find(&wine(&knows), None).prefix, Some(knows.clone()));
        // One the player chose the launcher in needs no setting.
        let launcher = knows.join("drive_c/Program Files");
        assert_eq!(Place::find_in(&Wine::default(), Some(&launcher), None, all).prefix, Some(knows.clone()));
        // A choice that is gone is none.
        assert_eq!(find(&wine(&dir.path().join("gone")), None).prefix, Some(newer.clone()));
        let other = Wine { user: Some(knows.join("drive_c/users/me")), ..wine(&newer) };
        assert_eq!(find(&other, None).log(), log_in(&knows));
        assert_eq!(Place::find_in(&Wine::default(), None, None, Vec::new), Place::default());
    }

    #[test]
    fn the_user_is_found_before_the_launcher_ran() {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("drive_c/users");
        for name in ["Public", "Default", "someone"] {
            std::fs::create_dir_all(users.join(name)).unwrap();
        }
        assert_eq!(user_in(dir.path()), Some(users.join("someone")));
        std::fs::create_dir_all(users.join("steamuser/appdata/local/star citizen")).unwrap();
        assert_eq!(user_in(dir.path()), Some(users.join("steamuser")));
        let user = users.join("steamuser");
        for meant in [&user, &user.join("appdata"), &user.join("appdata/local"), dir.path()] {
            assert_eq!(user_at(meant), Some(user.clone()), "{}", meant.display());
        }
        assert_eq!(user_at(&dir.path().with_file_name("gone")), None);
        let place = Place { prefix: None, user: Some(user) };
        assert_eq!(place.app_data("Roaming/rsilauncher"), Some(users.join("steamuser/AppData/Roaming/rsilauncher")));
        // And the launcher's own folder when nothing was ever logged.
        let live = game(dir.path().join(INSTALLED).join("StarCitizen/LIVE"));
        let place = Place { prefix: Some(dir.path().into()), user: None };
        assert_eq!(install::find_installed(None, &place, &install::CHANNELS).unwrap(), [live]);
    }

    #[test]
    fn every_tool_has_its_places() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let (data, config) = (home.join(".local/share"), home.join(".config"));
        let other = home.join("elsewhere");
        let at = |path: PathBuf| {
            std::fs::create_dir_all(path.join("drive_c")).unwrap();
            path
        };
        let helper = at(other.join("helper"));
        write(config.join("starcitizen-lug/winedir.conf"), &format!("{}\n", helper.display()));
        let lutris = at(other.join("lutris one"));
        let text = format!("game:\n  exe: a.exe\n  prefix: {}\nwine: {{}}\n", lutris.display());
        write(data.join("lutris/games/star-citizen-1.yml"), &text);
        let heroic = at(other.join("heroic"));
        let text = format!(r#"{{ "id": {{ "winePrefix": "{}", "a": 1 }} }}"#, heroic.display());
        write(config.join("heroic/GamesConfig/id.json"), &text);
        let library = other.join("steam");
        let text = format!("\"libraryfolders\"\n{{\n\"1\"\n{{\n\"path\"\t\t\"{}\"\n}}\n}}", library.display());
        write(data.join("Steam/steamapps/libraryfolders.vdf"), &text);
        let expected = [
            at(other.join("set")),
            helper,
            at(home.join(".var/app").join(FLATPAK).join("data/prefix")),
            lutris,
            heroic,
            at(home.join("Games/rsi-launcher")),
            at(home.join("Games/umu/umu-starcitizen")),
            at(data.join("bottles/bottles/Star-Citizen")),
            at(data.join("Steam/steamapps/compatdata/1/pfx")),
            at(library.join("steamapps/compatdata/2/pfx")),
            at(home.join(".wine")),
        ];
        // Steam's second way to the same folder.
        std::fs::create_dir(home.join(".steam")).unwrap();
        std::os::unix::fs::symlink(data.join("Steam"), home.join(".steam/steam")).unwrap();
        assert_eq!(candidates_in(Some(other.join("set")), &home, &data, &config), expected);
    }

    #[test]
    fn the_launcher_starts_as_its_tool_starts_it() {
        let dir = tempfile::tempdir().unwrap();
        let installed = |name: &str| Some(Path::new("/bin").join(name));
        let launcher = Path::new("/launcher");
        let text = |prefix: &Path| Start::find_in(prefix, Some(launcher), installed).map(|start| start.text());
        let prefix = dir.path().join("plain");
        assert_eq!(text(&prefix), None);
        write(prefix.join("version"), "GE-Proton10");
        assert_eq!(text(&prefix).as_deref(), Some("umu-run /launcher/RSI Launcher.exe"));
        write(prefix.join("sc-launch.sh"), "");
        assert_eq!(text(&prefix), Some(prefix.join("sc-launch.sh").display().to_string()));

        let nix = dir.path().join("rsi-launcher");
        write(nix.join(".migration-state"), "# nix-citizen revision tag\n0");
        for prefix in [nix.clone(), nix.join("prefix")] {
            assert_eq!(text(&prefix).as_deref(), Some("rsi-launcher"));
        }
        assert_eq!(Start::find_in(&nix, None, |_| None), None);
        let flatpak = text(Path::new("/home/me/.var/app/io.github.mactan_sc.RSILauncher/data/prefix"));
        assert_eq!(flatpak.as_deref(), Some("flatpak run io.github.mactan_sc.RSILauncher"));
        let steam = text(Path::new("/s/steamapps/compatdata/3000000000/pfx"));
        assert_eq!(steam.as_deref(), Some("steam steam://rungameid/12884901888033554432"));

        // The player's own command, on the processors that are left to it: one
        // that the test may use itself, which in a container isn't always 0.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let allowed = status.lines().find_map(|line| line.strip_prefix("Cpus_allowed_list:")).unwrap();
        let processor: u32 = allowed.trim().split([',', '-']).next().unwrap().parse().unwrap();
        let mask = 1_u64 << processor;
        let done = dir.path().join("done");
        let command = format!(" taskset -p $$ > '{}' ", done.display());
        let start = Start::find(&Wine { launch: Some(command.clone()), ..Wine::default() }, None, None).unwrap();
        assert_eq!(start.text(), command.trim());
        start.run(Some(mask)).unwrap();
        let wrote = || std::fs::read_to_string(&done).unwrap_or_default();
        for _ in 0..100 {
            if wrote().ends_with('\n') {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(wrote().split_whitespace().last(), Some(format!("{mask:x}").as_str()), "{}", wrote());
    }

    /// Only looks: `cargo test -p sctoolbox-core --lib -- --ignored --nocapture this_computer`.
    #[test]
    #[ignore = "depends on the computer"]
    fn this_computer() {
        let place = Place::find(&Wine::default(), None, None);
        println!("{:#?}\n{place:#?}", candidates());
        println!("log {:?}\nshaders {:?}", place.log(), place.app_data("Local/Star Citizen"));
        println!("games {:?}", install::find_installed(None, &place, &install::CHANNELS));
        let launcher = crate::launcher::find(None, None, place.prefix.as_deref());
        println!(
            "launcher {launcher:?}\nstart {:?}",
            Start::find(&Wine::default(), place.prefix.as_deref(), launcher.as_deref())
        );
    }
}
