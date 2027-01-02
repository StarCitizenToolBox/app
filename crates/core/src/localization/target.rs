//! Changes inside the game's folder. Every one goes through [`apply`]: the
//! folder may belong to the administrator, and then the same changes can be
//! handed to a helper with more rights.

use crate::files;
use anyhow::{Context, Result};
use sctoolbox_text::encode_all;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// Replaces the file in one step, and makes its folders. The text may be one
    /// of [`decode_all`](sctoolbox_text::decode_all).
    Write { path: PathBuf, text: String },
    /// Fine when there is no such file.
    Remove { path: PathBuf },
}

impl Change {
    pub fn path(&self) -> &Path {
        match self {
            Self::Write { path, .. } | Self::Remove { path } => path,
        }
    }

    fn make(&self) -> Result<()> {
        match self {
            Self::Write { path, text } => files::write_atomic(path, &encode_all(text)),
            Self::Remove { path } => match std::fs::remove_file(path) {
                Err(error) if error.kind() != ErrorKind::NotFound => {
                    Err(error).with_context(|| format!("removing {}", path.display()))
                }
                _ => Ok(()),
            },
        }
    }
}

/// The system didn't make the change at `path`. `changes` is everything that
/// was asked for: making those again that went through does no harm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotWritten {
    pub path: PathBuf,
    pub kind: ErrorKind,
    /// In the system's words.
    pub reason: String,
    pub changes: Vec<Change>,
}

impl std::fmt::Display for NotWritten {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.reason)
    }
}

impl std::error::Error for NotWritten {}

/// Makes the changes in order and stops at the first that fails. Look for
/// [`NotWritten`] with `error.downcast_ref()`.
pub fn apply(changes: Vec<Change>) -> Result<()> {
    for change in &changes {
        let Err(error) = change.make() else { continue };
        let Some(kind) = files::system_error(&error) else { return Err(error) };
        let (path, reason) = (change.path().to_owned(), error.root_cause().to_string());
        return Err(NotWritten { path, kind, reason, changes }.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: PathBuf) -> Change {
        Change::Write { path, text: "a".into() }
    }

    #[test]
    fn makes_changes_twice_without_harm() {
        let dir = tempfile::tempdir().unwrap();
        let (kept, gone) = (dir.path().join("a/kept"), dir.path().join("gone"));
        std::fs::write(&gone, "").unwrap();
        let changes = vec![write(kept.clone()), Change::Remove { path: gone.clone() }];
        let sent: Vec<Change> = serde_json::from_str(&serde_json::to_string(&changes).unwrap()).unwrap();
        assert_eq!(sent, changes);
        for changes in [changes, sent] {
            apply(changes).unwrap();
            assert!(kept.exists() && !gone.exists());
        }
    }

    /// Needs a user that permissions apply to.
    #[cfg(unix)]
    #[test]
    fn what_failed_can_be_made_again_by_another() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("old"), "").unwrap();
        let mode = |mode| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
        mode(0o555);
        let open = dir.path().join("open");
        for denied in [write(locked.join("new")), Change::Remove { path: locked.join("old") }] {
            let changes = vec![write(open.clone()), denied.clone()];
            let error = apply(changes.clone()).unwrap_err();
            let found: &NotWritten = error.downcast_ref().unwrap();
            assert_eq!((&*found.path, found.kind), (denied.path(), ErrorKind::PermissionDenied));
            assert_eq!(found.changes, changes);
        }
        mode(0o755);
        // A file where a folder should be.
        let error = apply(vec![write(open.join("below"))]).unwrap_err();
        assert_ne!(error.downcast_ref::<NotWritten>().unwrap().kind, ErrorKind::PermissionDenied);
    }
}
