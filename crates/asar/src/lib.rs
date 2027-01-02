//! Exchanges one file in the RSI Launcher's `app.asar`: the script of its
//! page. Used by the app and by its helper with administrator rights, which
//! trusts neither the archive nor who asks.
//!
//! An archive is a header, the tree of its files as JSON, and then their
//! contents, which the tree gives by offset. The new script goes to the end
//! and only its entry in the header changes. So everything else stays as it
//! was, byte by byte: also what the tree marks as `unpacked`, which Electron
//! reads from `app.asar.unpacked` (libraries can't be loaded from an archive).
//!
//! The original script stays in its place, under a second name. Taking the
//! change back gives the very file there was, without a copy that could be of
//! another version by then.

use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::ops::Range;

/// Where the script is, the newest launcher's place first. Between these and
/// `.js` its name has a hash, which is what we call the launcher's version.
const SCRIPTS: [(&[&str], &str); 3] = [
    (&["app", "launcher", "static", "js"], "index."),
    (&["app", "launcher", "static", "js"], "main."),
    (&["app", "static", "js"], "main."),
];
/// The end of the original script's second name.
const ORIGINAL: &str = ".sctoolbox-original";
/// In every script of ours, v3's too.
pub const MARK: &str = "SC_TOOLBOX";
/// The real one has 14 MB.
pub const MAX_SCRIPT: usize = 48 << 20;
/// The real one has 8 MB.
const MAX_HEADER: u32 = 64 << 20;
/// As Electron's tools divide files for their hashes.
const BLOCK: usize = 4 << 20;

/// An archive with such a script.
pub struct Archive<R> {
    source: R,
    header: String,
    /// Where the contents start, and how much there is of them.
    start: u64,
    length: u64,
    name: String,
    version: String,
    /// Its entry's place in the header.
    place: Range<usize>,
    entry: Entry,
    original: Option<Original>,
}

#[derive(Deserialize)]
struct Entry {
    size: u64,
    /// A text: JavaScript's numbers end at 2^53. Unpacked files have none.
    #[serde(default)]
    offset: String,
    /// Written by us, not only changed by v3.
    #[serde(default)]
    sctoolbox: bool,
}

/// Places in the header.
struct Original {
    /// With its name and a comma.
    member: Range<usize>,
    entry: Range<usize>,
}

#[derive(Deserialize)]
struct Folder<'a> {
    #[serde(borrow, default)]
    files: BTreeMap<String, &'a RawValue>,
}

impl<R: Read + Seek> Archive<R> {
    pub fn open(mut source: R) -> io::Result<Self> {
        let size = source.seek(SeekFrom::End(0))?;
        source.seek(SeekFrom::Start(0))?;
        let mut sizes = [0; 16];
        source.read_exact(&mut sizes)?;
        let [four, outer, inner, text] = [0, 4, 8, 12].map(|at| {
            let number = [sizes[at], sizes[at + 1], sizes[at + 2], sizes[at + 3]];
            u32::from_le_bytes(number)
        });
        let start = 8 + u64::from(outer);
        // Each is the size of what comes after it, and the text may be padded.
        if four != 4 || outer > MAX_HEADER || inner > outer.saturating_sub(4) || text > inner.saturating_sub(4) {
            return broken("this is no asar archive");
        }
        if start > size {
            return broken("the archive ends within its header");
        }
        let mut header = vec![0; text as usize];
        source.read_exact(&mut header)?;
        let header = String::from_utf8(header).or_else(|_| broken("the archive's header is no text"))?;

        let Some((name, version, place)) = find_script(&header)? else {
            return broken("the launcher's page is not in the archive");
        };
        let entry: Entry = serde_json::from_str(&header[place.clone()])?;
        let length = size - start;
        let end = entry.offset.parse().ok().and_then(|offset: u64| offset.checked_add(entry.size));
        if entry.size > MAX_SCRIPT as u64 || end.is_none_or(|end| end > length) {
            return broken("the launcher's page is not where the archive says");
        }
        let original = find_original(&header, &name)?;
        Ok(Self { source, header, start, length, name, version, place, entry, original })
    }

    /// The hash in the script's name. Each build of the launcher has its own.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Whether [`Self::restore`] can work.
    pub fn has_original(&self) -> bool {
        self.original.is_some()
    }

    pub fn script(&mut self) -> io::Result<String> {
        self.source.seek(SeekFrom::Start(self.start + self.offset()))?;
        let mut script = vec![0; self.entry.size as usize];
        self.source.read_exact(&mut script)?;
        Ok(String::from_utf8(script).unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
    }

    /// Writes the archive with `script` to `new`, an empty file, and reads it
    /// back.
    pub fn patch(&mut self, script: &str, new: &mut (impl Read + Write + Seek)) -> io::Result<()> {
        if script.len() > MAX_SCRIPT || !script.contains(MARK) {
            return broken("this is no script for the launcher");
        }
        // What v3 left is no original.
        let untouched = self.original.is_none() && !self.script()?.contains(MARK);
        let kept = self.kept();
        let mut entry = entry(script.as_bytes(), kept);
        if untouched {
            entry += &format!(",{}{}", member_name(&self.name), &self.header[self.place.clone()]);
        }
        let mut header = self.header.clone();
        header.replace_range(self.place.clone(), &entry);
        self.write(&header, kept, script.as_bytes(), new)
    }

    /// Writes the archive as it was before [`Self::patch`] to `new`, an empty
    /// file, and reads it back.
    pub fn restore(&mut self, new: &mut (impl Read + Write + Seek)) -> io::Result<()> {
        let Some(original) = &self.original else { return broken("the original page is not in the archive") };
        let mut edits = [(original.member.clone(), ""), (self.place.clone(), &self.header[original.entry.clone()])];
        // From the back, so that the other place stays right.
        edits.sort_by_key(|(place, _)| std::cmp::Reverse(place.start));
        let mut header = self.header.clone();
        for (place, text) in edits {
            header.replace_range(place, text);
        }
        self.write(&header, self.kept(), &[], new)
    }

    fn offset(&self) -> u64 {
        self.entry.offset.parse().unwrap_or_default() // `open` has read it.
    }

    /// How much of the contents stays: all but an earlier script of ours.
    fn kept(&self) -> u64 {
        let last = self.offset() + self.entry.size == self.length;
        if self.entry.sctoolbox && last { self.offset() } else { self.length }
    }

    fn write(
        &mut self,
        header: &str,
        kept: u64,
        script: &[u8],
        new: &mut (impl Read + Write + Seek),
    ) -> io::Result<()> {
        let padded = header.len().next_multiple_of(4);
        for size in [4, padded + 8, padded + 4, header.len()] {
            new.write_all(&u32::try_from(size).map_err(io::Error::other)?.to_le_bytes())?;
        }
        new.write_all(header.as_bytes())?;
        new.write_all(&[0; 4][..padded - header.len()])?;
        self.source.seek(SeekFrom::Start(self.start))?;
        if io::copy(&mut (&mut self.source).take(kept), new)? != kept {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        new.write_all(script)?;
        new.flush()?;

        let mut back = Archive::open(new)?;
        self.source.seek(SeekFrom::Start(self.start))?;
        back.source.seek(SeekFrom::Start(back.start))?;
        let good = back.header == header
            && back.length == kept + script.len() as u64
            && same(&mut (&mut self.source).take(kept), &mut (&mut back.source).take(kept))?
            && same(&mut &script[..], &mut back.source)?;
        if good { Ok(()) } else { broken("what was written doesn't come back the same") }
    }
}

fn broken<T>(why: &str) -> io::Result<T> {
    Err(io::Error::new(ErrorKind::InvalidData, why))
}

/// Name, version, and the place of its entry.
fn find_script(header: &str) -> io::Result<Option<(String, String, Range<usize>)>> {
    for (folders, prefix) in SCRIPTS {
        let Some(folder) = open_folder(header, folders)? else { continue };
        let version = |name: &str| {
            let hash = name.strip_prefix(prefix)?.strip_suffix(".js")?;
            let digits = hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            (digits && (1..=64).contains(&hash.len())).then(|| hash.to_owned())
        };
        let found = folder.files.iter().find_map(|(name, entry)| Some((name, version(name)?, entry)));
        if let Some((name, version, entry)) = found {
            return Ok(Some((name.clone(), version, place(header, entry))));
        }
    }
    Ok(None)
}

fn find_original(header: &str, script: &str) -> io::Result<Option<Original>> {
    for (folders, _) in SCRIPTS {
        let Some(folder) = open_folder(header, folders)? else { continue };
        let Some(entry) = folder.files.get(&format!("{script}{ORIGINAL}")) else { continue };
        let entry = place(header, entry);
        let name = member_name(script);
        let Some(before) = header[..entry.start].strip_suffix(name.as_str()) else { continue };
        let member = match before.strip_suffix(',') {
            Some(before) => before.len()..entry.end,
            None => before.len()..entry.end + usize::from(header[entry.end..].starts_with(',')),
        };
        return Ok(Some(Original { member, entry }));
    }
    Ok(None)
}

/// The original's name in the header. A script's name has nothing to escape.
fn member_name(script: &str) -> String {
    format!("\"{script}{ORIGINAL}\":")
}

fn open_folder<'a>(header: &'a str, path: &[&str]) -> io::Result<Option<Folder<'a>>> {
    let mut folder: Folder = serde_json::from_str(header)?;
    for name in path {
        let Some(inner) = folder.files.get(*name) else { return Ok(None) };
        folder = serde_json::from_str(inner.get())?;
    }
    Ok(Some(folder))
}

/// Where a part of `text` is in it.
fn place(text: &str, part: &RawValue) -> Range<usize> {
    let start = part.get().as_ptr().addr() - text.as_ptr().addr();
    start..start + part.get().len()
}

fn entry(script: &[u8], offset: u64) -> String {
    let hash = |bytes: &[u8]| Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let blocks: Vec<String> = script.chunks(BLOCK).map(|block| format!("\"{}\"", hash(block))).collect();
    format!(
        r#"{{"size":{},"offset":"{offset}","integrity":{{"algorithm":"SHA256","hash":"{}","blockSize":{BLOCK},"blocks":[{}]}},"sctoolbox":true}}"#,
        script.len(),
        hash(script),
        blocks.join(",")
    )
}

fn same(a: &mut impl Read, b: &mut impl Read) -> io::Result<bool> {
    let (mut left, mut right) = (Vec::new(), Vec::new());
    loop {
        left.clear();
        right.clear();
        a.take(1 << 20).read_to_end(&mut left)?;
        b.take(1 << 20).read_to_end(&mut right)?;
        if left != right || left.is_empty() {
            return Ok(left == right);
        }
    }
}

#[cfg(test)]
mod tests;
