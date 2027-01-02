//! The fonts plugins bring along, as `assets/<name>.ttf` or `.otf`.
//!
//! Whoever draws knows fonts by the names written in them, for the whole
//! program, and a later one takes the place of an earlier. So each gets a name
//! of its own here: a plugin can't change how the app or another one looks.

use crate::package::Package;
use sha2::{Digest as _, Sha256};
use std::sync::{Mutex, OnceLock, PoisonError};
use ttf_parser::{Face, Tag};

/// How a style names one: `asset:Title.ttf`.
pub const PREFIX: &str = "asset:";
/// They stay as long as the program runs.
const MOST: usize = 64;
const MOST_BYTES: usize = 64 << 20;

pub struct Font {
    /// The name it is drawn by.
    pub family: &'static str,
    pub face: Face<'static>,
    bytes: usize,
}

static FONTS: Mutex<Vec<&'static Font>> = Mutex::new(Vec::new());
static DRAWER: OnceLock<fn(&'static [u8])> = OnceLock::new();

/// Who has to know each font before it is used.
pub fn drawn_by(add: fn(&'static [u8])) {
    _ = DRAWER.set(add);
}

/// The font's place among all of them.
pub fn load(package: &Package, name: &str) -> Result<usize, String> {
    let file = name.strip_prefix(PREFIX).unwrap_or(name);
    let bytes = package.asset(file).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("no font {file:?} in the package's assets"),
        _ => format!("the font {file:?} can't be read: {error}"),
    })?;
    let digest = Sha256::digest(&bytes);
    let family = digest[..12].iter().fold(String::from("plugin-"), |name, byte| format!("{name}{byte:02x}"));
    let mut fonts = FONTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = fonts.iter().position(|font| font.family == family) {
        return Ok(known);
    }
    if fonts.len() >= MOST || fonts.iter().map(|font| font.bytes).sum::<usize>() + bytes.len() > MOST_BYTES {
        return Err(format!("{file}: too many fonts; they go when the app restarts"));
    }
    let unreadable = || format!("{file} can't be read as a TTF or OTF font");
    let own = named(&bytes, &family).ok_or_else(unreadable)?;
    Face::parse(&own, 0).map_err(|_| unreadable())?;
    let own: &'static [u8] = Box::leak(own.into_boxed_slice());
    let face = Face::parse(own, 0).map_err(|_| unreadable())?;
    if let Some(add) = DRAWER.get() {
        add(own);
    }
    fonts.push(Box::leak(Box::new(Font { family: Box::leak(family.into_boxed_str()), face, bytes: own.len() })));
    Ok(fonts.len() - 1)
}

pub fn get(at: usize) -> Option<&'static Font> {
    FONTS.lock().unwrap_or_else(PoisonError::into_inner).get(at).copied()
}

/// The same font with no name but this one.
fn named(font: &[u8], family: &str) -> Option<Vec<u8>> {
    const HEAD: usize = 12;
    const ENTRY: usize = 16;
    // A collection has several fonts, each with names.
    if !matches!(font.get(..4)?, [0, 1, 0, 0] | b"OTTO" | b"true") {
        return None;
    }
    let count = usize::from(u16::from_be_bytes(font.get(4..6)?.try_into().ok()?));
    let names = Tag::from_bytes(b"name").0.to_be_bytes();
    let mut tables: Vec<([u8; 4], [u8; 4], Vec<u8>)> = Vec::new();
    for entry in font.get(HEAD..HEAD + count * ENTRY)?.as_chunks::<ENTRY>().0 {
        let number =
            |at: usize| entry[at..at + 4].try_into().ok().map(u32::from_be_bytes).map(|number| number as usize);
        let (tag, sum) = (entry[..4].try_into().ok()?, entry[4..8].try_into().ok()?);
        let start = number(8)?;
        // A signature is for the font as it was.
        if tag != names && &tag != b"DSIG" {
            tables.push((tag, sum, font.get(start..start.checked_add(number(12)?)?)?.to_vec()));
        }
    }
    let table = name_table(family);
    let sum = table.chunks(4).fold(0_u32, |sum, word| {
        let mut full = [0; 4];
        full[..word.len()].copy_from_slice(word);
        sum.wrapping_add(u32::from_be_bytes(full))
    });
    tables.push((names, sum.to_be_bytes(), table));
    tables.sort_by_key(|(tag, ..)| *tag);

    let count = u16::try_from(tables.len()).ok()?;
    let log = count.ilog2() as u16;
    let range = 16 << log;
    let mut own = font[..4].to_vec();
    for number in [count, range, log, count * 16 - range] {
        own.extend(number.to_be_bytes());
    }
    let mut start = HEAD + tables.len() * ENTRY;
    for (tag, sum, data) in &tables {
        own.extend(tag);
        own.extend(sum);
        own.extend(u32::try_from(start).ok()?.to_be_bytes());
        own.extend(u32::try_from(data.len()).ok()?.to_be_bytes());
        start += data.len().next_multiple_of(4);
    }
    for (.., data) in tables {
        own.extend(data);
        own.resize(own.len().next_multiple_of(4), 0);
    }
    Some(own)
}

/// Family, style, whole name and PostScript name, for Windows in English.
fn name_table(family: &str) -> Vec<u8> {
    let texts = [(1_u16, family), (2, "Regular"), (4, family), (6, family)];
    let texts = texts.map(|(id, text)| (id, text.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>()));
    let mut table: Vec<u8> = [0_u16, 4, 6 + 4 * 12].iter().flat_map(|number| number.to_be_bytes()).collect();
    let mut start = 0_u16;
    for (id, text) in &texts {
        let length = text.len() as u16;
        table.extend([3, 1, 0x409, *id, length, start].iter().flat_map(|number| number.to_be_bytes()));
        start += length;
    }
    texts.into_iter().for_each(|(_, text)| table.extend(text));
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_font_has_only_the_name_it_was_given() {
        let font = include_bytes!("../../../assets/SourceHanSansCN-Regular.otf");
        let own = named(font, "plugin-1").unwrap();
        let (before, after) = (Face::parse(font, 0).unwrap(), Face::parse(&own, 0).unwrap());
        let names: Vec<_> = after.names().into_iter().filter_map(|name| name.to_string()).collect();
        assert_eq!(names, ["plugin-1", "Regular", "plugin-1", "plugin-1"]);
        let width = |face: &Face| face.glyph_index('W').and_then(|glyph| face.glyph_hor_advance(glyph));
        assert!(width(&before).is_some());
        assert_eq!((width(&before), before.number_of_glyphs()), (width(&after), after.number_of_glyphs()));
        assert_eq!((named(b"wOF2 and so on", "x"), named(&font[..200], "x")), (None, None));
    }
}
