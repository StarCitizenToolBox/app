//! Whether a download may write where it is asked to. Looked at before it
//! starts: the program runs without administrator rights, and the game is often
//! in `Program Files`.

use crate::Error;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Makes `folder` and tries to write in it, and in those of `files` (paths
/// inside it) that exist. Nothing is changed or left behind.
pub fn check<'a>(folder: &Path, files: impl IntoIterator<Item = &'a Path>) -> Result<(), Error> {
    std::fs::create_dir_all(folder)
        .and_then(|()| tempfile::tempfile_in(folder))
        .map_err(|error| refused(folder.to_path_buf(), error))?;
    for file in files {
        let path = folder.join(file);
        match std::fs::OpenOptions::new().write(true).open(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(refused(path, error)),
            _ => {}
        }
    }
    Ok(())
}

fn refused(path: PathBuf, error: io::Error) -> Error {
    match error.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => Error::AccessDenied(path),
        _ => Error::NotWritable(path, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_to_write_in_is_made_and_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("a/b");
        check(&folder, [Path::new("Data.p4k")]).unwrap();
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);

        std::fs::write(folder.join("Data.p4k"), "kept").unwrap();
        check(&folder, [Path::new("Data.p4k")]).unwrap();
        assert_eq!(std::fs::read(folder.join("Data.p4k")).unwrap(), b"kept");
    }

    #[test]
    fn a_file_in_the_folders_place_is_not_a_question_of_rights() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(matches!(check(&file, []), Err(Error::NotWritable(path, _)) if path == file));
    }

    #[cfg(unix)]
    #[test]
    fn access_denied_says_where() {
        use std::os::unix::fs::PermissionsExt;
        let set = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Data.p4k");
        std::fs::write(&file, "").unwrap();
        set(&file, 0o400);
        let found = check(dir.path(), [Path::new("Data.p4k")]);
        assert!(matches!(found, Err(Error::AccessDenied(path)) if path == file));
        set(dir.path(), 0o500);
        let found = check(dir.path(), []);
        set(dir.path(), 0o700);
        assert!(matches!(found, Err(Error::AccessDenied(path)) if path == dir.path()));
    }
}
