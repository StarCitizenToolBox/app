//! Reading and writing the game's and our own text files.

use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

/// UTF-8 text without its byte order mark; broken bytes are replaced.
pub fn decode(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)).into_owned()
}

/// The file's text, or `None` when there is no such file.
pub fn read_text(path: &Path) -> Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(decode(&bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Replaces the file in one step: a crash or a full disk leaves the old one.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    write(path, content, replace)
}

/// The same for one of many that can be made again. It doesn't wait for the
/// disk: only when the power goes may it be broken.
pub fn write_whole(path: &Path, content: &[u8]) -> Result<()> {
    write(path, content, put)
}

fn write(path: &Path, content: &[u8], put: impl Fn(&Path, tempfile::NamedTempFile) -> Result<()>) -> Result<()> {
    let dir = path.parent().context("a file without a folder")?;
    let write = || -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut file = temporary(dir)?;
        file.write_all(content)?;
        put(path, file)
    };
    write().with_context(|| format!("writing {}", path.display()))
}

/// Writes files that belong together, each in one step.
pub fn write_all(files: &[(PathBuf, Vec<u8>)]) -> Result<()> {
    files.iter().try_for_each(|(path, content)| write_atomic(path, content))
}

/// Puts a finished [`temporary`] file in the place of `path`, with the
/// permissions of the old one.
pub fn replace(path: &Path, file: tempfile::NamedTempFile) -> Result<()> {
    file.as_file().sync_all()?;
    put(path, file)
}

fn put(path: &Path, file: tempfile::NamedTempFile) -> Result<()> {
    #[cfg(unix)]
    if let Ok(old) = path.metadata() {
        file.as_file().set_permissions(old.permissions())?;
    }
    file.persist(path)?;
    Ok(())
}

/// What the system said, where it is the reason.
pub fn system_error(error: &anyhow::Error) -> Option<std::io::ErrorKind> {
    error.chain().find_map(|cause| cause.downcast_ref::<std::io::Error>()).map(std::io::Error::kind)
}

/// A file to rename later. Unlike temporary files it is not for this user
/// alone: the game may run as another.
pub fn temporary(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    #[cfg_attr(windows, expect(unused_mut))]
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666)); // Less the umask.
    builder.tempfile_in(dir)
}

/// 1536 → "1.50 KB".
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.2} {}", UNITS[unit]) }
}

/// A path below `base` by the names there are, whatever their case: Wine finds
/// `Data` for `data`, other file systems don't.
pub fn resolve(base: &Path, names: &[&str]) -> PathBuf {
    names.iter().fold(base.to_owned(), |dir, name| {
        let exact = dir.join(name);
        if cfg!(windows) || exact.exists() {
            return exact;
        }
        let entries = std::fs::read_dir(&dir).into_iter().flatten().filter_map(Result::ok);
        let same = entries.map(|e| e.file_name()).find(|n| n.eq_ignore_ascii_case(name));
        same.map_or(exact, |name| dir.join(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn written_files_keep_their_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let (plain, file) = (dir.path().join("plain"), dir.path().join("file"));
        std::fs::write(&plain, "").unwrap();
        write_atomic(&file, b"a").unwrap();
        assert_eq!(mode(&file), mode(&plain));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_atomic(&file, b"b").unwrap();
        assert_eq!((mode(&file), std::fs::read(&file).unwrap()), (0o640, b"b".to_vec()));
    }

    #[test]
    fn replaces_a_file_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b.txt");
        assert_eq!(read_text(&path).unwrap(), None);
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, "\u{feff}二".as_bytes()).unwrap();
        assert_eq!(read_text(&path).unwrap().as_deref(), Some("二"));
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn sizes() {
        assert_eq!(size(612), "612 B");
        assert_eq!(size(1834), "1.79 KB");
        assert_eq!(size(318_554_112), "303.80 MB");
    }
}
