//! The reports of resumes that a mismatch stopped ("the file changed on the server"): what was
//! asked and answered around it, to find out why. They go to the folder the caller names
//! (`Options::report_dir`, MDM's own), never beside the user's download.

use std::path::{Path, PathBuf};

/// How many reports the folder keeps, the newest.
const KEPT: usize = 20;

const PREFIX: &str = "resume-";
const SUFFIX: &str = ".json";

/// The report of the unfinished download `state_file` in `dir`: one per download, the last
/// mismatch's. Its name doesn't tell the file's.
pub fn path(dir: &Path, state_file: &Path) -> PathBuf {
    let key = crate::state::state_key(state_file);
    dir.join(format!("{PREFIX}{}{SUFFIX}", &key[..16]))
}

/// Write a report and drop the oldest beyond [`KEPT`]. A report that can't be written is left
/// out: the resume's own error is what the user needs.
pub(crate) fn write(dir: &Path, state_file: &Path, report: &[u8]) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let _ = std::fs::write(path(dir, state_file), report);
    let Ok(list) = std::fs::read_dir(dir) else {
        return;
    };
    let mut reports: Vec<_> = list
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with(PREFIX) && name.ends_with(SUFFIX)
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    reports.sort();
    let extra = reports.len().saturating_sub(KEPT);
    for (_, old) in reports.drain(..extra) {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_keeps_the_newest_reports_and_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("notes.json");
        std::fs::write(&other, "mine").unwrap();
        let state = |i: usize| dir.path().join(format!("file{i}.bin.mdm.json"));
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(1000);
        for i in 0..KEPT + 3 {
            write(dir.path(), &state(i), b"{}");
            // Dates apart, whatever the file system's clock.
            if let Ok(f) = std::fs::File::options()
                .write(true)
                .open(path(dir.path(), &state(i)))
            {
                f.set_modified(old + std::time::Duration::from_secs(i as u64))
                    .unwrap();
            }
        }
        write(dir.path(), &state(KEPT + 3), b"{}");
        let left = |i: usize| path(dir.path(), &state(i)).exists();
        assert!((0..4).all(|i| !left(i)), "the oldest go");
        assert!((4..KEPT + 4).all(left), "the newest stay");
        assert!(other.exists());
    }

    #[test]
    fn a_reports_name_does_not_tell_the_files() {
        let dir = Path::new("reports");
        let name = path(dir, Path::new("/home/me/private film.mkv.mdm.json"));
        assert!(!name.to_string_lossy().contains("film"));
        assert_ne!(name, path(dir, Path::new("/home/me/other.mkv.mdm.json")));
    }
}
