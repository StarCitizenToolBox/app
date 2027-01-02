//! The closed list, and every check that needs no file system.

use crate::game::{self, Target};
use crate::hosts::HostEntry;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

/// The biggest text for one file, and for all files of a request.
pub const MAX_TEXT: usize = 48 << 20;
const MAX_OPERATIONS: usize = 16;
const MAX_CHANGES: usize = 256;

/// No general "run", "write a file" or "set a value": what isn't here, the
/// helper can't do. `game` is a channel's folder, such as `…\StarCitizen\LIVE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Operation {
    /// Replaces our own lines in the hosts file; without entries, only
    /// removes them.
    SetHosts { entries: Vec<HostEntry> },
    /// `ForcedPhysicalSectorSizeInBytes` = `* 4095`, or no such value. Works
    /// after a restart of Windows.
    SetNvmeSectorSize { enabled: bool },
    /// The game's configuration and text files.
    ChangeGameFiles { game: PathBuf, changes: Vec<FileChange> },
    /// Lets ordinary users change what is in the folder, as the RSI launcher
    /// does for its library. After it nothing else there needs elevation.
    GrantGameAccess { game: PathBuf },
    /// Runs the game's own EasyAntiCheat setup with the product of its
    /// `Settings.json`.
    InstallAntiCheat { game: PathBuf },
    /// Starts `RSI Launcher.exe` as administrator, and returns. With
    /// `affinity` (a mask of processors) also with high priority.
    LaunchRsiLauncher {
        launcher: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        affinity: Option<u64>,
    },
    /// Exchanges the script of the launcher's page in its `app.asar`, which
    /// the helper reads itself; nothing else in there can be changed.
    /// `launcher` is its `RSI Launcher.exe`, `version` the page's hash.
    PatchRsiLauncher { launcher: PathBuf, version: String, script: String },
    /// Puts the page's own script back.
    RestoreRsiLauncher { launcher: PathBuf },
}

/// `path` is relative to the game's folder, with `/` or `\`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "kebab-case", deny_unknown_fields)]
pub enum FileChange {
    /// Replaces the file in one step, and makes its folders. The text may be one
    /// of [`decode_all`](sctoolbox_text::decode_all).
    Write { path: String, text: String },
    /// Fine when there is no such file.
    Remove { path: String },
}

impl FileChange {
    pub fn path(&self) -> &str {
        match self {
            Self::Write { path, .. } | Self::Remove { path } => path,
        }
    }
}

/// What an operation did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Done {
    Finished,
    /// `skipped` are links, and files that have a second name elsewhere.
    AccessGranted {
        changed: u32,
        skipped: u32,
    },
}

/// Why a request isn't even tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid(pub(crate) String);

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Invalid {}

pub(crate) fn invalid<T>(why: impl Into<String>) -> Result<T, Invalid> {
    Err(Invalid(why.into()))
}

impl Operation {
    /// From paths below `game`; `None` removes the file.
    pub fn change_game_files(
        game: &Path,
        changes: impl IntoIterator<Item = (PathBuf, Option<String>)>,
    ) -> Result<Self, Invalid> {
        let relative = |path: PathBuf| match path.strip_prefix(game).ok().and_then(Path::to_str) {
            Some(path) => Ok(path.to_owned()),
            None => invalid(format!("{} is not in the game's folder", path.display())),
        };
        let changes = changes.into_iter().map(|(path, text)| {
            let path = relative(path)?;
            Ok(match text {
                Some(text) => FileChange::Write { path, text },
                None => FileChange::Remove { path },
            })
        });
        Ok(Self::ChangeGameFiles { game: game.to_owned(), changes: changes.collect::<Result<_, _>>()? })
    }

    /// Everything that can be said without looking at the disk. Done by the
    /// app, for a good message, and again by the helper.
    pub fn validate(&self) -> Result<(), Invalid> {
        match self {
            Self::SetHosts { entries } => crate::hosts::check(entries),
            Self::SetNvmeSectorSize { .. } => Ok(()),
            Self::ChangeGameFiles { game, changes } => {
                game::check_folder(game)?;
                check_changes(changes)
            }
            Self::GrantGameAccess { game } | Self::InstallAntiCheat { game } => game::check_folder(game),
            Self::LaunchRsiLauncher { launcher, affinity } => {
                if *affinity == Some(0) {
                    return invalid("no processor is left for the launcher");
                }
                game::check_launcher(launcher)
            }
            Self::PatchRsiLauncher { launcher, script, .. } => {
                if script.len() > sctoolbox_asar::MAX_SCRIPT || !script.contains(sctoolbox_asar::MARK) {
                    return invalid("this is no script for the launcher");
                }
                game::check_launcher(launcher)
            }
            Self::RestoreRsiLauncher { launcher } => game::check_launcher(launcher),
        }
    }

    /// Of the texts in it, in bytes.
    fn size(&self) -> usize {
        let size = |change: &FileChange| if let FileChange::Write { text, .. } = change { text.len() } else { 0 };
        match self {
            Self::ChangeGameFiles { changes, .. } => changes.iter().map(size).sum(),
            Self::PatchRsiLauncher { script, .. } => script.len(),
            _ => 0,
        }
    }
}

pub(crate) fn check_changes(changes: &[FileChange]) -> Result<(), Invalid> {
    if changes.is_empty() || changes.len() > MAX_CHANGES {
        return invalid(format!("{} files at once", changes.len()));
    }
    for change in changes {
        Target::parse(change.path())?;
        if let FileChange::Write { path, text } = change
            && text.len() > MAX_TEXT
        {
            return invalid(format!("{path} is too big"));
        }
    }
    Ok(())
}

pub(crate) fn validate_all(operations: &[Operation]) -> Result<(), Invalid> {
    if operations.len() > MAX_OPERATIONS {
        return invalid(format!("{} operations at once", operations.len()));
    }
    let mut total = 0;
    for operation in operations {
        operation.validate()?;
        total += operation.size();
    }
    if total > MAX_TEXT {
        return invalid("the files are too big together");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = r"C:\Program Files\Roberts Space Industries\StarCitizen\LIVE";

    fn files(changes: Vec<FileChange>) -> Operation {
        Operation::ChangeGameFiles { game: LIVE.into(), changes }
    }

    fn write(path: &str, text: String) -> FileChange {
        FileChange::Write { path: path.into(), text }
    }

    #[test]
    fn an_unknown_operation_or_field_is_an_error() {
        for json in [
            r#"{"operation":"run","program":"cmd.exe"}"#,
            r#"{"operation":"set-nvme-sector-size","enabled":true,"value":"* 512"}"#,
            r#"{"operation":"install-anti-cheat","game":"C:\\LIVE","args":["/x"]}"#,
            r#"{"operation":"set-hosts","entries":[{"ip":"1.2.3.4","host":"windowsupdate.com"}]}"#,
        ] {
            assert!(serde_json::from_str::<Operation>(json).is_err(), "{json}");
        }
        let json = r#"{"operation":"set-nvme-sector-size","enabled":true}"#;
        let operation: Operation = serde_json::from_str(json).unwrap();
        assert_eq!(operation, Operation::SetNvmeSectorSize { enabled: true });
        assert_eq!(serde_json::to_string(&operation).unwrap(), json);
    }

    #[test]
    fn limits_hold() {
        assert!(files(vec![write("user.cfg", "a".into())]).validate().is_ok());
        assert!(files(vec![]).validate().is_err());
        assert!(files(vec![write("user.cfg", String::new()); MAX_CHANGES + 1]).validate().is_err());
        assert!(files(vec![write("user.cfg", " ".repeat(MAX_TEXT + 1))]).validate().is_err());
        let half = files(vec![write("user.cfg", " ".repeat(MAX_TEXT / 2 + 1))]);
        assert!(half.validate().is_ok());
        assert!(validate_all(&[half.clone(), half]).is_err());
        let small = Operation::SetNvmeSectorSize { enabled: false };
        assert!(validate_all(&vec![small; MAX_OPERATIONS + 1]).is_err());
    }

    #[test]
    fn a_launcher_needs_a_processor() {
        let launch = |affinity| {
            let launcher = r"C:\Program Files\Roberts Space Industries\RSI Launcher\RSI Launcher.exe".into();
            Operation::LaunchRsiLauncher { launcher, affinity }.validate()
        };
        assert!(launch(None).is_ok() && launch(Some(0xF0)).is_ok());
        assert!(launch(Some(0)).is_err());
    }

    #[test]
    fn a_launcher_gets_only_a_page() {
        let launcher = r"C:\Program Files\Roberts Space Industries\RSI Launcher\RSI Launcher.exe";
        let patch = |launcher: &str, script: String| Operation::PatchRsiLauncher {
            launcher: launcher.into(),
            version: "b2243dcc".into(),
            script,
        };
        assert!(patch(launcher, "const SC_TOOLBOX_A = 1;".into()).validate().is_ok());
        assert!(patch(launcher, "const A = 1;".into()).validate().is_err());
        assert!(patch(r"C:\Other\Electron.exe", "SC_TOOLBOX".into()).validate().is_err());
        let half = patch(launcher, format!("SC_TOOLBOX{}", " ".repeat(MAX_TEXT / 2)));
        assert!(half.validate().is_ok());
        assert!(validate_all(&[half.clone(), half]).is_err());
        assert!(patch(launcher, format!("SC_TOOLBOX{}", " ".repeat(MAX_TEXT))).validate().is_err());
        let restore = |launcher: &str| Operation::RestoreRsiLauncher { launcher: launcher.into() }.validate();
        assert!(restore(launcher).is_ok() && restore(r"RSI Launcher.exe").is_err());
    }

    #[test]
    fn full_paths_become_relative_ones() {
        let game = Path::new("/games/LIVE");
        let changes = [(game.join("user.cfg"), Some("a".to_owned())), (game.join("data/system.cfg"), None)];
        let Operation::ChangeGameFiles { changes, .. } = Operation::change_game_files(game, changes).unwrap() else {
            panic!()
        };
        assert_eq!(changes, [write("user.cfg", "a".into()), FileChange::Remove { path: "data/system.cfg".into() }]);
        assert!(Operation::change_game_files(game, [("/games/PTU/user.cfg".into(), None)]).is_err());
    }
}
