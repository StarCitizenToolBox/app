//! A plugin's package: a tar with `manifest.json`, the scripts and the assets,
//! signed as [`crate::signing`] describes.
//!
//! The tar is plain, and what is in it is gzipped by itself: a file up to 1 MB
//! as one member under its name, a larger one in members of 1 MB each, called
//! `<name>`, `<name>/1`, `<name>/2` and so on. So any part of any file can be
//! read alone.
//!
//! A package is checked as a whole each time it is loaded, and then stays on
//! disk, never unpacked: in memory are its manifest, its texts, and where each
//! file is. What is read later is checked again, see [`crate::checked`].

use crate::checked::{Checked, target};
use crate::locale::{self, Messages};
use crate::manifest::{Channel, Manifest, ManifestError, Misfit};
use crate::modules::Modules;
use crate::session::Script;
use crate::signing::{Keys, Subject};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// All files together. What is packed better than that is made to fill memory.
const MAX_UNPACKED: u64 = 400 << 20;
const MAX_FILES: usize = 5_000;
/// What of a file is packed by itself.
const BLOCK: u64 = 1 << 20;
/// The manifest, and all texts together: they stay in memory.
const MAX_TEXTS: u64 = 8 << 20;
/// A drawing used as an icon stays there too.
const MAX_DRAWING: u64 = 256 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not a package at all, or cut short.
    Malformed,
    /// Signed with a key this app doesn't know, or not for this channel.
    UnknownKey,
    /// A signature is missing or doesn't hold, or the content was changed.
    BadSignature,
    TooLarge,
    /// A name or kind of file that has no place in a package.
    BadFile,
    /// The manifest doesn't fit this app or the package.
    BadManifest,
    /// The package is fine, and made for another version of the app.
    Misfit(Misfit),
    /// Another plugin, version or channel than asked for.
    NotAskedFor,
}

#[derive(Debug)]
pub struct PackageError {
    pub refusal: Refusal,
    pub detail: String,
}

impl PackageError {
    pub(crate) fn new(refusal: Refusal, detail: impl Into<String>) -> Self {
        Self { refusal, detail: detail.into() }
    }
}

impl std::fmt::Display for PackageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.refusal, self.detail)
    }
}

impl std::error::Error for PackageError {}

/// A plugin that may be loaded.
#[derive(Clone, Debug)]
pub struct Package {
    pub manifest: Manifest,
    locales: BTreeMap<String, Messages>,
    files: Arc<Files>,
    /// The drawings that were asked for: pages show them in each frame.
    drawings: Arc<Mutex<BTreeMap<String, Option<Arc<str>>>>>,
}

#[derive(Debug)]
enum Files {
    /// A folder in development, as it was when it was read.
    Here(BTreeMap<String, Vec<u8>>),
    Packed(Checked, BTreeMap<String, Packed>),
}

/// Where a file is in the package.
#[derive(Debug, Default)]
struct Packed {
    size: u64,
    /// The place and the length of each block, packed.
    blocks: Vec<(u64, u32)>,
}

impl Files {
    fn size_of(&self, name: &str) -> Option<u64> {
        match self {
            Self::Here(files) => files.get(name).map(|file| file.len() as u64),
            Self::Packed(_, files) => files.get(name).map(|file| file.size),
        }
    }

    fn names(&self) -> Vec<&String> {
        match self {
            Self::Here(files) => files.keys().collect(),
            Self::Packed(_, files) => files.keys().collect(),
        }
    }

    /// What there is of it from `offset` on, `length` at most.
    fn part(&self, name: &str, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
        let size = self.size_of(name).ok_or(ErrorKind::NotFound)?;
        let (offset, end) = (offset.min(size), offset.saturating_add(length).min(size));
        let (content, file) = match self {
            Self::Here(files) => return Ok(files[name][offset as usize..end as usize].to_vec()),
            Self::Packed(content, files) => (content, &files[name]),
        };
        let mut part = Vec::with_capacity((end - offset) as usize);
        for number in offset / BLOCK..end.div_ceil(BLOCK) {
            let start = number * BLOCK;
            let block = unpack(content, file.blocks[number as usize], (size - start).min(BLOCK))?;
            let within = offset.saturating_sub(start)..(end - start).min(BLOCK);
            part.extend_from_slice(&block[within.start as usize..within.end as usize]);
        }
        Ok(part)
    }
}

/// `size`: what it has to be unpacked.
fn unpack(content: &Checked, (at, length): (u64, u32), size: u64) -> std::io::Result<Vec<u8>> {
    let packed = content.part(at, length as usize)?;
    let mut block = Vec::with_capacity(size as usize + 1);
    flate2::read::GzDecoder::new(packed.as_slice()).take(size + 1).read_to_end(&mut block)?;
    if block.len() as u64 != size {
        return Err(Error::new(ErrorKind::InvalidData, "a file is not as large as it says"));
    }
    Ok(block)
}

impl Package {
    /// Checks the signature, then everything else.
    pub fn open(path: &Path, keys: &Keys, modules: &Modules) -> Result<Self, PackageError> {
        let file = File::open(path).map_err(|error| PackageError::new(Refusal::Malformed, error.to_string()))?;
        let (subject, content) = keys.open_file(file)?;
        let Subject::Plugin { id, version, channel } = subject else {
            return Err(PackageError::new(Refusal::Malformed, "this is an index"));
        };
        let files = index(&content)?;
        let package = Self::from_files(Files::Packed(content, files), modules)?;
        let manifest = &package.manifest;
        let bad = |detail: &str| PackageError::new(Refusal::BadManifest, detail);
        if manifest.id != id || manifest.version != version || manifest.channel != Some(channel) {
            return Err(bad("the manifest is not the one of what was signed"));
        }
        let pre = manifest.version.pre.as_str();
        match manifest.channel {
            Some(Channel::Stable) if pre.is_empty() => Ok(package),
            Some(Channel::Beta) if pre.starts_with("beta.") => Ok(package),
            Some(Channel::Dev) | None => Err(bad("no channel")),
            _ => Err(bad("the version doesn't belong to the channel")),
        }
    }

    /// A folder on the developer's disk, unsigned.
    pub fn from_folder(folder: &Path, modules: &Modules) -> Result<Self, PackageError> {
        let mut files = BTreeMap::new();
        let mut total = 0;
        let bad = |error: &dyn std::fmt::Display| PackageError::new(Refusal::BadFile, error.to_string());
        let mut folders = vec![(folder.to_path_buf(), String::new())];
        while let Some((path, prefix)) = folders.pop() {
            for entry in std::fs::read_dir(&path).map_err(|error| bad(&error))? {
                let entry = entry.map_err(|error| bad(&error))?;
                let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
                let kind = entry.file_type().map_err(|error| bad(&error))?;
                if kind.is_dir() {
                    folders.push((entry.path(), format!("{name}/")));
                } else if kind.is_file() {
                    let data = std::fs::read(entry.path()).map_err(|error| bad(&error))?;
                    total += data.len() as u64;
                    check_limits(files.len(), total)?;
                    files.insert(name, data);
                }
            }
        }
        let mut package = Self::from_files(Files::Here(files), modules)?;
        package.manifest.channel = Some(Channel::Dev);
        Ok(package)
    }

    fn from_files(files: Files, modules: &Modules) -> Result<Self, PackageError> {
        let bad = |detail: String| PackageError::new(Refusal::BadManifest, detail);
        let mut left = MAX_TEXTS;
        let mut read = |name: &str| {
            let size = files.size_of(name).ok_or_else(|| bad(format!("no {name}")))?;
            left = left.checked_sub(size).ok_or_else(|| {
                PackageError::new(Refusal::TooLarge, format!("more than {} MB of texts", MAX_TEXTS >> 20))
            })?;
            let content = files.part(name, 0, size);
            content.map_err(|error| PackageError::new(Refusal::Malformed, format!("{name}: {error}")))
        };
        let manifest = Manifest::parse(&read("manifest.json")?, modules).map_err(|error| match error {
            ManifestError::Misfit(misfit) => PackageError::new(Refusal::Misfit(misfit), error.to_string()),
            ManifestError::Bad(text) => bad(text),
        })?;
        let own = manifest.icon.strip_prefix("asset:");
        if own.is_some_and(|file| !file.ends_with(".svg") || files.size_of(&format!("assets/{file}")).is_none()) {
            return Err(bad(format!("the icon {} is missing", manifest.icon)));
        }
        for file in manifest.files() {
            if files.size_of(&file).is_none() {
                return Err(bad(format!("{file} is missing")));
            }
        }
        let mut locales = BTreeMap::new();
        for path in files.names() {
            let Some(locale) = path.strip_prefix("locales/").and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            let messages: Messages =
                serde_json::from_slice(&read(path)?).map_err(|error| bad(format!("{path}: {error}")))?;
            locales.insert(locale.to_string(), messages);
        }
        Ok(Self { manifest, locales, files: files.into(), drawings: Arc::default() })
    }

    /// Without files, for tests.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn bare(manifest: Manifest) -> Self {
        let files = Files::Here(BTreeMap::new()).into();
        Self { manifest, locales: BTreeMap::new(), files, drawings: Arc::default() }
    }

    pub fn script(&self, name: &str) -> Result<Script, String> {
        let bytes = self.file(name).ok_or_else(|| format!("{name} can't be read"))?;
        if name.ends_with(".wasm") {
            return Ok(Script::Wasm(bytes.into()));
        }
        String::from_utf8(bytes).map(|text| Script::Js(text.into())).map_err(|_| "the script is not text".into())
    }

    /// Where to look for a message in a language, the best first.
    pub fn messages(&self, locale: &str) -> Vec<(&str, &Messages)> {
        let chain = locale::chain(locale);
        let found = chain.iter().filter_map(|locale| self.locales.get_key_value(locale));
        found.map(|(locale, messages)| (locale.as_str(), messages)).collect()
    }

    /// The whole file by its whole name, from disk. `None` also when it isn't
    /// what it was any more, which the log tells.
    pub(crate) fn file(&self, name: &str) -> Option<Vec<u8>> {
        let size = self.size_of(name)?;
        self.part(name, 0, size).inspect_err(|error| tracing::warn!(name, %error, "a plugin's file")).ok()
    }

    pub(crate) fn size_of(&self, name: &str) -> Option<u64> {
        self.files.size_of(name)
    }

    /// Less than `length` only at the end of the file.
    pub(crate) fn part(&self, name: &str, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
        self.files.part(name, offset, length)
    }

    /// A file below `assets/`, all of it. Reads from disk and unpacks: not for
    /// the window's thread, and not for what may be large. See [`Self::asset_reader`].
    /// `NotFound` if there is none, `InvalidData` if it was changed on disk.
    pub fn asset(&self, name: &str) -> std::io::Result<Vec<u8>> {
        self.part(&format!("assets/{name}"), 0, u64::MAX)
    }

    pub fn asset_size(&self, name: &str) -> Option<u64> {
        self.size_of(&format!("assets/{name}"))
    }

    /// For large ones: any part of it, with 1 MB in memory.
    pub fn asset_reader(self: &Arc<Self>, name: &str) -> Option<AssetReader> {
        let name = format!("assets/{name}");
        let size = self.size_of(&name)?;
        Some(AssetReader { package: self.clone(), name, size, at: 0, block: None })
    }

    /// An SVG below `assets/` that is drawn as an icon. Kept once it was asked
    /// for, so that each frame may ask again.
    pub fn drawing(&self, name: &str) -> Option<Arc<str>> {
        let mut drawings = self.drawings.lock().unwrap_or_else(PoisonError::into_inner);
        let read = || {
            self.asset_size(name).filter(|size| *size <= MAX_DRAWING)?;
            Some(String::from_utf8(self.asset(name).ok()?).ok()?.into())
        };
        drawings.entry(name.into()).or_insert_with(read).clone()
    }

    /// The picture of it in colour that the list shows, `store/icon.svg` or
    /// `.png`. The check of the plugins repository asks for it.
    pub fn icon(&self) -> Option<Vec<u8>> {
        self.either(&["store/icon.svg", "store/icon.png"])
    }

    /// How its page looks, `store/screenshot.jpg`, `.png` or `.webp`.
    pub fn screenshot(&self) -> Option<Vec<u8>> {
        self.either(&["store/screenshot.jpg", "store/screenshot.png", "store/screenshot.webp"])
    }

    fn either(&self, names: &[&str]) -> Option<Vec<u8>> {
        names.iter().find(|name| self.size_of(name).is_some()).and_then(|name| self.file(name))
    }
}

/// An asset to read and to seek in, on any thread.
pub struct AssetReader {
    package: Arc<Package>,
    name: String,
    size: u64,
    at: u64,
    block: Option<(u64, Vec<u8>)>,
}

impl AssetReader {
    pub fn size(&self) -> u64 {
        self.size
    }
}

impl Read for AssetReader {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        if self.at >= self.size || into.is_empty() {
            return Ok(0);
        }
        let (number, within) = (self.at / BLOCK, (self.at % BLOCK) as usize);
        let block = match self.block.take() {
            Some((known, block)) if known == number => block,
            _ => self.package.part(&self.name, number * BLOCK, BLOCK)?,
        };
        let read = into.len().min(block.len() - within);
        into[..read].copy_from_slice(&block[within..within + read]);
        self.block = Some((number, block));
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for AssetReader {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.at = target(to, self.at, self.size)?;
        Ok(self.at)
    }
}

fn check_limits(files: usize, bytes: u64) -> Result<(), PackageError> {
    if files >= MAX_FILES {
        return Err(PackageError::new(Refusal::TooLarge, format!("more than {MAX_FILES} files")));
    }
    if bytes > MAX_UNPACKED {
        return Err(PackageError::new(Refusal::TooLarge, format!("more than {} MB unpacked", MAX_UNPACKED >> 20)));
    }
    Ok(())
}

/// Where each file is. Nothing is unpacked: how large it is stands at the end
/// of what gzip made of it, and is held to when it is read.
fn index(content: &Checked) -> Result<BTreeMap<String, Packed>, PackageError> {
    let malformed = |error: Error| PackageError::new(Refusal::Malformed, error.to_string());
    let bad = |path: &str| PackageError::new(Refusal::BadFile, path);
    let mut archive = tar::Archive::new(content.reader(0));
    let mut files = BTreeMap::<String, Packed>::new();
    // The file whose blocks are being read.
    let mut last = String::new();
    let mut total = 0;
    for entry in archive.entries_with_seek().map_err(malformed)?.raw(true) {
        let entry = entry.map_err(malformed)?;
        let path = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| PackageError::new(Refusal::BadFile, "a name that is not UTF-8"))?;
        let length = u32::try_from(entry.size()).ok().filter(|length| *length >= 18);
        let Some(length) = length.filter(|_| entry.header().entry_type().is_file() && is_plain_path(&path)) else {
            return Err(bad(&path));
        };
        let at = entry.raw_file_position();
        let end = content.part(at + u64::from(length) - 4, 4).map_err(malformed)?;
        let size = u64::from(u32::from_le_bytes([end[0], end[1], end[2], end[3]]));
        // Only the last block of a file is less than full.
        let more = files.get_mut(&last).filter(|file| {
            file.size == file.blocks.len() as u64 * BLOCK && path == format!("{last}/{}", file.blocks.len())
        });
        if size > BLOCK || more.is_some() && size == 0 {
            return Err(bad(&path));
        }
        total += size;
        if let Some(file) = more {
            file.size += size;
            file.blocks.push((at, length));
            check_limits(0, total)?;
            continue;
        }
        check_limits(files.len(), total)?;
        if files.insert(path.clone(), Packed { size, blocks: vec![(at, length)] }).is_some() {
            return Err(PackageError::new(Refusal::BadFile, format!("{path} is in it twice")));
        }
        last = path;
    }
    Ok(files)
}

/// `a/b.js`: no root, no way up, nothing a system reads in its own way.
pub(crate) fn is_plain_path(path: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
    path.len() <= 200
        && path.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && part.chars().all(plain))
}
