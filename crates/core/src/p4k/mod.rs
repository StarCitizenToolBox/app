//! Star Citizen's Data.p4k: browsing, searching, unpacking and previewing it.

mod extract;
mod model;
mod preview;
mod search;
mod sound;
mod tree;

pub use extract::{Converted, Extracted, Progress, png};
pub use preview::{Kind, Preview};
pub use search::{Filter, Sort};
pub use sound::SoundNames;
/// A file in the archive. `name` is its path without a leading backslash.
pub use starbreaker_p4k::P4kEntry as Entry;
pub use tree::{Dir, Item, ROOT};

use anyhow::{Context, Result, anyhow};
use starbreaker_p4k::MappedP4k;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use tree::Tree;

/// An open archive. It is read from any number of threads at once.
///
/// Paths are compared without regard to ASCII case; of files whose paths differ
/// only in case, the first in the archive counts and the others are not shown.
pub struct Archive {
    source: Source,
    tree: OnceLock<Tree>,
    lowercase: OnceLock<String>,
}

enum Source {
    File(MappedP4k),
    Memory { entries: Vec<Entry>, contents: HashMap<u32, Vec<u8>> },
}

/// The names of a million files are as many pieces of memory, which glibc keeps
/// for later, hundreds of megabytes of them. The game needs them more.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl Drop for Archive {
    fn drop(&mut self) {
        self.source = Source::Memory { entries: Vec::new(), contents: HashMap::new() };
        (self.tree, self.lowercase) = (OnceLock::new(), OnceLock::new());
        // SAFETY: may be called at any time, from any thread.
        unsafe { libc::malloc_trim(0) };
    }
}

impl Archive {
    pub fn open(path: &Path) -> Result<Self> {
        // Keeps the cause, such as a denied access: the reader's error has none.
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let reader =
            MappedP4k::open(path).map_err(|e| anyhow!("{e}")).with_context(|| format!("opening {}", path.display()))?;
        Ok(Self::new(Source::File(reader)))
    }

    /// An archive that is not on disk, for demo data and measurements.
    /// `contents` holds the bytes of some entries, by position.
    pub fn in_memory(entries: Vec<Entry>, contents: HashMap<u32, Vec<u8>>) -> Self {
        Self::new(Source::Memory { entries, contents })
    }

    fn new(source: Source) -> Self {
        Self { source, tree: OnceLock::new(), lowercase: OnceLock::new() }
    }

    /// Everything in the archive, in its own order; [`Item::File`] counts in it.
    pub fn entries(&self) -> &[Entry] {
        match &self.source {
            Source::File(reader) => reader.entries(),
            Source::Memory { entries, .. } => entries,
        }
    }

    pub fn entry(&self, file: u32) -> &Entry {
        &self.entries()[file as usize]
    }

    /// Lower-case paths without a leading backslash (`data\libs\...`), in the
    /// archive's order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        // Only the keybindings need them: the viewer compares names in place.
        let names = self.lowercase.get_or_init(|| {
            let mut names = String::with_capacity(self.entries().iter().map(|entry| entry.name.len() + 1).sum());
            for entry in self.entries() {
                names.push_str(&entry.name);
                names.push('\n');
            }
            names.make_ascii_lowercase();
            names
        });
        names.lines()
    }

    /// A file's content by path, whatever its case; CryXML comes as text.
    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        let path = path.replace('/', "\\");
        let path = path.trim_matches('\\');
        let data = match &self.source {
            // The reader has its own index: no need to build the tree.
            Source::File(reader) => {
                let entry = reader.entry_case_insensitive(path).with_context(|| format!("no {path} in the archive"))?;
                reader.read(entry).map_err(|e| anyhow!("{path}: {e}"))?
            }
            Source::Memory { .. } => match self.find(path) {
                Some(Item::File(file)) => self.read_raw(file)?,
                _ => anyhow::bail!("no {path} in the archive"),
            },
        };
        if starbreaker_cryxml::is_cryxmlb(&data) {
            return Ok(starbreaker_cryxml::from_bytes(&data)?.to_string().into_bytes());
        }
        Ok(data)
    }

    /// A file's content as the game sees it.
    pub fn read_raw(&self, file: u32) -> Result<Vec<u8>> {
        let entry = self.entry(file);
        match &self.source {
            Source::File(reader) => reader.read(entry).map_err(|e| anyhow!("{}: {e}", entry.name)),
            Source::Memory { contents, .. } => {
                contents.get(&file).cloned().with_context(|| format!("{} has no content", entry.name))
            }
        }
    }
}

/// The DOS date of a day, as in the upper half of [`Entry::last_modified`]:
/// later days are greater. `None` for what it cannot hold.
pub fn day(year: u32, month: u32, day: u32) -> Option<u16> {
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1980..=2107).contains(&year) || !(1..=days).contains(&day) {
        return None;
    }
    Some(((year - 1980) << 9 | month << 5 | day) as u16)
}

/// `2025-12-18 03:33:20`. The archive does not say in which time zone, so the
/// time is shown as it is written. Empty when there is none.
pub fn modified(entry: &Entry) -> String {
    let (date, time) = (entry.last_modified >> 16, entry.last_modified & 0xFFFF);
    if date == 0 {
        return String::new();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        1980 + (date >> 9),
        date >> 5 & 15,
        date & 31,
        time >> 11,
        time >> 5 & 63,
        (time & 31) * 2
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
