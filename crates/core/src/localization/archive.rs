//! Translations as they are downloaded (`.sclang`) and as the player has
//! them.

use super::ini::MARKER;
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use std::io::{BufReader, Read};
use std::path::Path;

/// More than any text in an archive has.
const MAX_TEXT: u64 = 256 << 20;

/// global.ini out of a downloaded translation, without its blank lines.
pub fn read_archive(path: &Path) -> Result<String> {
    let mut text = String::new();
    for content in read_members(path, "global.ini")? {
        for line in content.trim_start_matches('\u{feff}').lines().filter(|line| !line.trim().is_empty()) {
            text.push_str(line);
            text.push('\n');
        }
    }
    ensure!(!text.is_empty(), "no global.ini in {}", path.display());
    Ok(text)
}

/// The files of this name in a downloaded archive (gzip and tar), in whichever
/// folders.
pub(crate) fn read_members(path: &Path, name: &str) -> Result<Vec<String>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut found = Vec::new();
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.path()?.file_name().is_none_or(|file| file != name) {
            continue;
        }
        ensure!(entry.size() <= MAX_TEXT, "{name} is too big");
        let mut bytes = Vec::new();
        entry.take(MAX_TEXT).read_to_end(&mut bytes)?;
        found.push(String::from_utf8(bytes).with_context(|| format!("{name} is no UTF-8 text"))?);
    }
    Ok(found)
}

/// A global.ini the player picked, without what an earlier install noted in
/// it. `None` when there is no such file.
pub fn custom_text(path: &Path) -> Result<Option<String>> {
    let bytes = match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        bytes => bytes.with_context(|| format!("reading {}", path.display()))?,
    };
    // A broken letter is no reason to refuse a translation; another encoding is.
    let broken = bytes.utf8_chunks().filter(|part| !part.invalid().is_empty()).count();
    ensure!(broken <= 20 && !bytes.contains(&0), "{} is no UTF-8 text", path.display());
    let text = String::from_utf8_lossy(&bytes);
    let lines = text.trim_start_matches('\u{feff}').lines().filter(|line| !line.starts_with(MARKER));
    Ok(Some(lines.flat_map(|line| [line, "\n"]).collect()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::files;
    use flate2::{Compression, write::GzEncoder};

    pub fn write_archive(path: &Path, contents: &[(&str, &[u8])]) {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, content) in contents {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, *content).unwrap();
        }
        files::write_atomic(path, &tar.into_inner().unwrap().finish().unwrap()).unwrap();
    }

    #[test]
    fn unpacks_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sclang");
        let text = "\u{feff}a=一\r\n\r\n  \nb=二".as_bytes();
        write_archive(&path, &[("data/README.md", b"c=3"), ("data/global.ini", text)]);
        assert_eq!(read_archive(&path).unwrap(), "a=一\nb=二\n");
    }

    #[test]
    fn what_is_no_translation_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sclang");
        write_archive(&path, &[("data/README.md", b"c=3")]);
        assert!(read_archive(&path).is_err());
        write_archive(&path, &[("global.ini", b"a=\xff\xfe")]);
        assert!(read_archive(&path).is_err());
        write_archive(&path, &[("global.ini", b"a=1")]);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        assert!(read_archive(&path).is_err());
        std::fs::write(&path, "<html>").unwrap();
        assert!(read_archive(&path).is_err());
    }

    #[test]
    fn a_picked_file_loses_its_notes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("global.ini");
        assert_eq!(custom_text(&path).unwrap(), None);
        std::fs::write(&path, "\u{feff}a=1\r\n_starcitizen_doctor_localization_version=x\nb=2").unwrap();
        assert_eq!(custom_text(&path).unwrap().as_deref(), Some("a=1\nb=2\n"));
        std::fs::write(&path, b"a=1\xff\nb=2").unwrap();
        assert_eq!(custom_text(&path).unwrap().as_deref(), Some("a=1\u{fffd}\nb=2\n"));
        // Another encoding: UTF-16, or GBK.
        for other in [b"\xff\xfea\0=\0b\0".to_vec(), b"a=\xbb\xad\xd6\xca\n".repeat(30)] {
            std::fs::write(&path, other).unwrap();
            assert!(custom_text(&path).is_err());
        }
    }
}
