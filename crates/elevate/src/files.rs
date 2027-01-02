//! First without elevation, then with.

use crate::game::Target;
use crate::operation::check_changes;
use crate::{Error, FileChange, Operation, Run};
use sctoolbox_text::encode_all;
use std::io::{self, ErrorKind, Write};
use std::path::Path;

/// How the files were changed in the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Direct,
    Elevated,
}

/// Whether an administrator may succeed where the system failed with `kind`.
/// Not only after "access denied": other programs and old folders fail in many
/// ways. But more rights neither empty a full disk nor mend a broken file.
pub fn rights_may_help(kind: ErrorKind) -> bool {
    use ErrorKind::{InvalidData, QuotaExceeded, StorageFull, UnexpectedEof};
    !matches!(kind, InvalidData | QuotaExceeded | StorageFull | UnexpectedEof)
}

/// Changes files in the game's folder, which often belongs to the user. Where
/// that fails and [`rights_may_help`], `elevator` makes all the changes once
/// more (making one again does no harm). [`Error::Direct`] is what the first
/// try failed with, when there was no second.
pub fn write_game_files(elevator: &impl Run, game: &Path, changes: &[FileChange]) -> Result<Route, Error> {
    check_changes(changes).map_err(Error::Invalid)?;
    match changes.iter().try_for_each(|change| apply(game, change)) {
        Ok(()) => Ok(Route::Direct),
        Err(error) if rights_may_help(error.kind()) => {
            let operation = Operation::ChangeGameFiles { game: game.to_owned(), changes: changes.to_owned() };
            match elevator.run(&[operation]) {
                Ok(_) => Ok(Route::Elevated),
                Err(Error::Unavailable) => Err(Error::Direct(error)),
                Err(failed) => Err(failed),
            }
        }
        Err(error) => Err(Error::Direct(error)),
    }
}

fn apply(game: &Path, change: &FileChange) -> io::Result<()> {
    let target = Target::parse(change.path()).map_err(io::Error::other)?;
    let path = target.below(game);
    match change {
        FileChange::Write { text, .. } => replace(&path, &encode_all(text)),
        FileChange::Remove { .. } => match std::fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

/// A crash or a full disk leaves the old file.
fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
    let folder = path.parent().ok_or(ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(folder)?;
    let temporary = folder.join(temporary_name()?);
    let mut file = std::fs::File::create_new(&temporary)?;
    let written = file.write_all(content).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub(crate) fn temporary_name() -> io::Result<String> {
    Ok(format!(".sctoolbox-{}.tmp", random_hex()?))
}

/// 128 bits that nobody guesses.
pub(crate) fn random_hex() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Done;
    use std::cell::RefCell;

    /// Remembers what it was asked for.
    struct Helper(RefCell<Vec<Operation>>, fn() -> Result<Vec<Done>, Error>);

    impl Run for Helper {
        fn run(&self, operations: &[Operation]) -> Result<Vec<Done>, Error> {
            self.0.borrow_mut().extend_from_slice(operations);
            (self.1)()
        }
    }

    fn helper() -> Helper {
        Helper(RefCell::default(), || Ok(vec![Done::Finished]))
    }

    fn write(path: &str) -> FileChange {
        FileChange::Write { path: path.into(), text: "g_language=english".into() }
    }

    #[test]
    fn without_need_nobody_is_asked() {
        let game = tempfile::tempdir().unwrap();
        std::fs::write(game.path().join("user.cfg"), "old").unwrap();
        let changes = [write("user.cfg"), write("data/system.cfg"), FileChange::Remove { path: "data/gone".into() }];
        assert!(matches!(write_game_files(&helper(), game.path(), &changes), Err(Error::Invalid(_))));
        let changes = [
            write("user.cfg"),
            write("data/system.cfg"),
            FileChange::Remove { path: "data/Localization/english/global.ini".into() },
        ];
        let helper = helper();
        assert_eq!(write_game_files(&helper, game.path(), &changes).unwrap(), Route::Direct);
        assert!(helper.0.borrow().is_empty());
        for file in ["user.cfg", "data/system.cfg"] {
            assert_eq!(std::fs::read_to_string(game.path().join(file)).unwrap(), "g_language=english");
        }
        assert_eq!(std::fs::read_dir(game.path()).unwrap().count(), 2);
    }

    #[test]
    fn any_failed_write_asks_once() {
        let game = tempfile::tempdir().unwrap();
        // A file where a folder should be.
        std::fs::write(game.path().join("data"), "").unwrap();
        let changes = [write("data/system.cfg")];
        let yes = helper();
        assert_eq!(write_game_files(&yes, game.path(), &changes).unwrap(), Route::Elevated);
        assert_eq!(yes.0.borrow().len(), 1);
        // Without a helper the first error is the news.
        let none = Helper(RefCell::default(), || Err(Error::Unavailable));
        let result = write_game_files(&none, game.path(), &changes);
        assert!(matches!(result, Err(Error::Direct(_))), "{result:?}");
    }

    #[test]
    fn a_full_disk_is_no_reason_to_ask() {
        assert!(rights_may_help(ErrorKind::PermissionDenied) && rights_may_help(ErrorKind::Other));
        assert!(!rights_may_help(ErrorKind::StorageFull) && !rights_may_help(ErrorKind::UnexpectedEof));
    }

    /// Needs a user that permissions apply to.
    #[cfg(unix)]
    #[test]
    fn denied_access_asks_for_all_changes_once() {
        use std::os::unix::fs::PermissionsExt;
        let game = tempfile::tempdir().unwrap();
        let data = game.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let mode = |mode| std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
        mode(0o555);
        let changes = vec![write("user.cfg"), write("data/system.cfg"), write("user/a.xml")];
        let yes = helper();
        let accepted = write_game_files(&yes, game.path(), &changes);
        let no = Helper(RefCell::default(), || Err(Error::Cancelled));
        let declined = write_game_files(&no, game.path(), &changes);
        mode(0o755);
        assert_eq!(accepted.unwrap(), Route::Elevated);
        let expected = Operation::ChangeGameFiles { game: game.path().to_owned(), changes };
        assert_eq!(*yes.0.borrow(), [expected]);
        assert!(matches!(declined, Err(Error::Cancelled)));
    }
}
