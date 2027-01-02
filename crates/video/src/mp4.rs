//! The container: where each picture and each piece of sound is, and when it is due.

use crate::{Wrong, h264};
use std::io::{Read, Seek, SeekFrom};

/// Of the index, which is read as a whole.
const INDEX: u64 = 16 << 20;
/// An hour at 60 pictures a second.
const PICTURES: usize = 216_000;
/// An hour of sound.
const SOUNDS: usize = 200_000;
const PICTURE_BYTES: u32 = 8 << 20;
/// As much as an ADTS head can say.
const SOUND_BYTES: u32 = 8100;
const FASTEST: f64 = 61.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Facts {
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
    pub sound: bool,
}

/// What a file has, found to be playable.
// What Media Foundation reads itself.
#[cfg_attr(windows, allow(dead_code))]
pub struct Movie {
    pub facts: Facts,
    pub(crate) shape: h264::Shape,
    /// The parameter sets, each with a start code.
    pub(crate) head: Vec<u8>,
    /// Bytes that say how long a piece of a picture is.
    pub(crate) prefix: usize,
    pub(crate) pictures: Vec<Sample>,
    pub(crate) sound: Option<Sound>,
}

// What Media Foundation reads itself.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct Sound {
    /// Its number in AAC's list of sample rates.
    pub rate_code: u8,
    pub rate: u32,
    pub channels: u8,
    /// 1024 frames each.
    pub pieces: Vec<Sample>,
    /// When the first one is due.
    pub start: f64,
}

// What Media Foundation reads itself.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sample {
    pub offset: u64,
    pub size: u32,
    /// When it is shown, in seconds.
    pub at: f64,
    /// Can be decoded without those before it.
    pub key: bool,
}

fn no<T>(what: impl Into<String>) -> Result<T, Wrong> {
    Err(Wrong::File(what.into()))
}

impl Movie {
    /// Reads only the index, wherever in the file it is.
    pub fn read(from: &mut (impl Read + Seek + ?Sized)) -> Result<Self, Wrong> {
        let (index, length) = index(from).map_err(|error| match error.kind() {
            std::io::ErrorKind::InvalidInput => Wrong::File(error.to_string()),
            std::io::ErrorKind::UnexpectedEof => Wrong::File("the file ends too early".into()),
            _ => Wrong::Read(error.to_string()),
        })?;
        let index = Boxes(&index);
        if index.find(b"mvex").is_some() {
            return no("the file is a fragmented MP4");
        }
        let scale = index.find(b"mvhd").and_then(scale).ok_or_else(broken)?;
        let (mut video, mut sound) = (None, None);
        for track in index.all(b"trak") {
            let track = Track::read(track, scale).ok_or_else(broken)?;
            match &track.kind {
                b"vide" if video.is_some() => return no("the file has more than one video"),
                b"vide" => video = Some(track),
                b"soun" if sound.is_none() => sound = Some(track),
                _ => {}
            }
        }
        let Some(video) = video else { return no("the file has no video") };
        let (head, prefix, shape) = video.h264()?;
        let pictures = video.samples(PICTURES, PICTURE_BYTES, length)?;
        if !pictures.first().is_some_and(|first| first.key) {
            return no("the video doesn't start with a whole picture");
        }
        let sound = sound.map(|track| track.aac(length)).transpose()?;
        let end = |samples: &[Sample]| samples.iter().map(|sample| sample.at).fold(0.0, f64::max);
        let (last, count) = (end(&pictures), pictures.len() as f64);
        // The last one stays as long as the others do.
        let seconds = if count > 1.0 { last * count / (count - 1.0) } else { 1.0 };
        if count / seconds > FASTEST {
            return no(format!("the video has {:.0} pictures a second; 60 is the most", count / seconds));
        }
        let facts = Facts { width: shape.width, height: shape.height, seconds, sound: sound.is_some() };
        Ok(Self { facts, shape, head, prefix, pictures, sound })
    }

    /// A picture as decoders want it: with start codes, and the parameter sets
    /// before a whole one. Only what is a picture goes in, no other sets.
    #[cfg(target_os = "linux")]
    pub(crate) fn piece(&self, mut raw: &[u8], key: bool, into: &mut Vec<u8>) {
        into.clear();
        if key {
            into.extend(&self.head);
        }
        let head = into.len();
        while raw.len() > self.prefix {
            let (size, rest) = raw.split_at(self.prefix);
            let size = size.iter().fold(0, |size, byte| size << 8 | usize::from(*byte));
            let Some(unit) = rest.get(..size) else { break };
            if unit.first().is_some_and(|first| matches!(first & 0x1f, 1 | 5)) {
                into.extend([0, 0, 0, 1]);
                into.extend(unit);
            }
            raw = &rest[size..];
        }
        if into.len() == head {
            into.clear();
        }
    }
}

fn broken() -> Wrong {
    Wrong::File("the file's index is broken".into())
}

/// The `moov` box, and how long the file is.
fn index(from: &mut (impl Read + Seek + ?Sized)) -> std::io::Result<(Vec<u8>, u64)> {
    let no = |what: &str| Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, what));
    let length = from.seek(SeekFrom::End(0))?;
    let (mut at, mut found) = (0_u64, None);
    // More boxes than that aren't a video's.
    for number in 0..1000 {
        if at == length {
            break;
        }
        from.seek(SeekFrom::Start(at))?;
        let mut head = [0; 8];
        from.read_exact(&mut head)?;
        let (short, kind) = (u32::from_be_bytes([head[0], head[1], head[2], head[3]]), &head[4..]);
        if number == 0 && kind != b"ftyp" {
            return no("the file is not an MP4");
        }
        let mut own = 8;
        let size = match short {
            0 => length - at,
            1 => {
                let mut long = [0; 8];
                from.read_exact(&mut long)?;
                own = 16;
                u64::from_be_bytes(long)
            }
            size => size.into(),
        };
        if size < own || size > length - at {
            return no("the file ends too early");
        }
        match kind {
            b"moov" if size > INDEX => return no("the file's index is too large"),
            b"moov" => {
                let mut index = vec![0; (size - own) as usize];
                from.read_exact(&mut index)?;
                found = Some(index);
            }
            b"moof" => return no("the file is a fragmented MP4"),
            _ => {}
        }
        at += size;
    }
    match found {
        Some(index) => Ok((index, length)),
        None => no("the file has no index"),
    }
}

/// The boxes in a box.
#[derive(Clone, Copy)]
struct Boxes<'a>(&'a [u8]);

impl<'a> Boxes<'a> {
    fn each(self) -> impl Iterator<Item = (&'a [u8], &'a [u8])> {
        let mut rest = self.0;
        std::iter::from_fn(move || {
            let size = number(rest, 0)? as usize;
            let (kind, inside) = (rest.get(4..8)?, rest.get(8..size)?);
            rest = &rest[size..];
            Some((kind, inside))
        })
    }

    fn all(self, kind: &[u8; 4]) -> impl Iterator<Item = &'a [u8]> {
        self.each().filter(move |(own, _)| own == kind).map(|(_, inside)| inside)
    }

    fn find(self, kind: &[u8; 4]) -> Option<&'a [u8]> {
        self.all(kind).next()
    }
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn long(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// Units in a second, of an `mvhd` or an `mdhd`.
fn scale(head: &[u8]) -> Option<f64> {
    let scale = number(head, if *head.first()? == 1 { 20 } else { 12 })?;
    (scale > 0).then_some(f64::from(scale))
}

/// The entries of a table, each of so many numbers.
fn table<const N: usize>(table: &[u8], head: usize) -> Option<impl Iterator<Item = [u32; N]>> {
    let count = number(table, head - 4)? as usize;
    let entries = table.get(head..head.checked_add(count.checked_mul(N * 4)?)?)?;
    Some(entries.chunks_exact(N * 4).map(|entry| std::array::from_fn(|at| number(entry, at * 4).unwrap_or_default())))
}

struct Track<'a> {
    kind: [u8; 4],
    scale: f64,
    /// Turned or stretched when it is shown.
    bent: bool,
    /// What is added to each time.
    shift: f64,
    tables: Boxes<'a>,
}

impl<'a> Track<'a> {
    fn read(track: &'a [u8], movie: f64) -> Option<Self> {
        let track = Boxes(track);
        let media = Boxes(track.find(b"mdia")?);
        let scale = scale(media.find(b"mdhd")?)?;
        let kind = media.find(b"hdlr")?.get(8..12)?.try_into().ok()?;
        let tables = Boxes(Boxes(media.find(b"minf")?).find(b"stbl")?);
        let head = track.find(b"tkhd")?;
        let matrix = head.get(if *head.first()? == 1 { 52 } else { 40 }..)?;
        let straight = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
        let bent = (0..9).any(|at| number(matrix, at * 4) != Some(straight[at]));
        let shift = track.find(b"edts").and_then(|edits| shift(Boxes(edits).find(b"elst")?, movie, scale));
        Some(Self { kind, scale, bent, shift: shift.unwrap_or_default(), tables })
    }

    /// The first entry of a kind, after the eight bytes of the table's head.
    fn entry(&self) -> Option<(&'a [u8], &'a [u8])> {
        Boxes(self.tables.find(b"stsd")?.get(8..)?).each().next()
    }

    fn h264(&self) -> Result<(Vec<u8>, usize, h264::Shape), Wrong> {
        let (kind, entry) = self.entry().ok_or_else(broken)?;
        if kind != b"avc1" {
            return no(format!("the video is {}, not H.264", name(kind)));
        }
        if self.bent {
            return no("the video is stored turned; write it the way it is shown");
        }
        let config = entry.get(78..).and_then(|boxes| Boxes(boxes).find(b"avcC")).ok_or_else(broken)?;
        let (head, prefix, sps) = sets(config).ok_or_else(broken)?;
        Ok((head, prefix, h264::shape(sps)?))
    }

    fn aac(&self, length: u64) -> Result<Sound, Wrong> {
        let (kind, entry) = self.entry().ok_or_else(broken)?;
        if kind != b"mp4a" {
            return no(format!("the sound is {}, not AAC", name(kind)));
        }
        // A sound of QuickTime's has a longer head.
        if entry.get(8..10) != Some(&[0, 0]) {
            return no("the sound is of an old QuickTime kind");
        }
        let config = entry.get(28..).and_then(|boxes| Boxes(boxes).find(b"esds")).and_then(aac_config);
        let [first, second, ..] = config.ok_or_else(|| Wrong::File("the sound is not AAC".into()))? else {
            return no("the sound's head is broken");
        };
        const RATES: [u32; 12] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000];
        let (kind, rate_code, channels) = (first >> 3, (first & 7) << 1 | second >> 7, second >> 3 & 15);
        if kind != 2 {
            return no("the sound is not AAC-LC");
        }
        let rate = RATES.get(usize::from(rate_code)).copied().filter(|rate| *rate <= 48000);
        let Some(rate) = rate.filter(|_| (1..=2).contains(&channels)) else {
            return no("the sound has more than 2 channels or more than 48000 Hz");
        };
        let pieces = self.samples(SOUNDS, SOUND_BYTES, length)?;
        let start = pieces.first().map_or(0.0, |first| first.at);
        Ok(Sound { rate_code, rate, channels, pieces, start })
    }

    fn samples(&self, most: usize, largest: u32, length: u64) -> Result<Vec<Sample>, Wrong> {
        let samples = self.places(most).ok_or_else(broken)?;
        let Some(samples) = samples else { return no("the file is longer than an hour") };
        for sample in &samples {
            if sample.size > largest || sample.offset.checked_add(sample.size.into()).is_none_or(|end| end > length) {
                return Err(broken());
            }
        }
        if samples.is_empty() { Err(broken()) } else { Ok(samples) }
    }

    /// `None` in `Some` if there are too many.
    fn places(&self, most: usize) -> Option<Option<Vec<Sample>>> {
        let tables = self.tables;
        let sizes = tables.find(b"stsz")?;
        let (same, count) = (number(sizes, 4)?, number(sizes, 8)? as usize);
        if count > most {
            return Some(None);
        }
        let mut samples: Vec<Sample> = Vec::with_capacity(count);
        if same == 0 {
            samples.extend(table::<1>(sizes, 12)?.map(|[size]| Sample { offset: 0, size, at: 0.0, key: false }));
        } else {
            samples.resize(count, Sample { offset: 0, size: same, at: 0.0, key: false });
        }

        // Pieces lie together in chunks, and so many chunks have as many pieces.
        let chunks: Vec<u64> = match tables.find(b"stco") {
            Some(chunks) => table::<1>(chunks, 8)?.map(|[at]| at.into()).collect(),
            None => {
                let pair = |[high, low]: [u32; 2]| u64::from(high) << 32 | u64::from(low);
                table::<2>(tables.find(b"co64")?, 8)?.map(pair).collect()
            }
        };
        let runs: Vec<[u32; 3]> = table(tables.find(b"stsc")?, 8)?.collect();
        let mut next = 0;
        for (number, [first, each, _]) in runs.iter().enumerate() {
            let to = runs.get(number + 1).map_or(chunks.len(), |[first, ..]| (*first as usize).saturating_sub(1));
            for chunk in chunks.get((*first as usize).checked_sub(1)?..to)? {
                let mut at = *chunk;
                for _ in 0..*each {
                    let Some(sample) = samples.get_mut(next) else { break };
                    sample.offset = at;
                    at = at.checked_add(sample.size.into())?;
                    next += 1;
                }
            }
        }
        if next != count {
            return None;
        }

        let (mut next, mut due) = (0, 0_u64);
        for [count, each] in table::<2>(tables.find(b"stts")?, 8)? {
            for sample in samples.iter_mut().skip(next).take(count as usize) {
                sample.at = due as f64;
                due += u64::from(each);
            }
            next = next.saturating_add(count as usize);
        }
        if next < count {
            return None;
        }
        if let Some(later) = tables.find(b"ctts") {
            let mut next = 0_usize;
            for [count, later] in table::<2>(later, 8)? {
                for sample in samples.iter_mut().skip(next).take(count as usize) {
                    sample.at += f64::from(later as i32);
                }
                next = next.saturating_add(count as usize);
            }
        }
        match tables.find(b"stss") {
            Some(keys) => {
                for [key] in table::<1>(keys, 8)? {
                    samples.get_mut((key as usize).checked_sub(1)?)?.key = true;
                }
            }
            None => samples.iter_mut().for_each(|sample| sample.key = true),
        }
        for sample in &mut samples {
            sample.at = sample.at / self.scale + self.shift;
        }
        Some(Some(samples))
    }
}

fn name(kind: &[u8]) -> String {
    match kind {
        b"hvc1" | b"hev1" => "H.265".into(),
        b"av01" => "AV1".into(),
        b"vp09" => "VP9".into(),
        b"avc3" => "H.264 with its head in the pictures (avc3)".into(),
        b"Opus" => "Opus".into(),
        b"ac-3" | b"ec-3" => "Dolby Digital".into(),
        _ => kind.escape_ascii().to_string(),
    }
}

/// An edit list tells when a track starts, and what of its start is not shown.
fn shift(list: &[u8], movie: f64, own: f64) -> Option<f64> {
    let wide = *list.first()? == 1;
    let (mut shift, mut at) = (0.0, 8);
    for _ in 0..number(list, 4)?.min(2) {
        let (long_ago, from) = if wide {
            (long(list, at)? as f64, long(list, at + 8)? as i64)
        } else {
            (f64::from(number(list, at)?), i64::from(number(list, at + 4)? as i32))
        };
        if from != -1 {
            return Some(shift - from as f64 / own);
        }
        shift += long_ago / movie;
        at += if wide { 20 } else { 12 };
    }
    Some(shift)
}

/// The parameter sets with start codes, the prefix' length and the first set.
fn sets(config: &[u8]) -> Option<(Vec<u8>, usize, &[u8])> {
    let prefix = usize::from(*config.get(4)? & 3) + 1;
    let (mut head, mut first, mut at) = (Vec::new(), None, 5);
    for mask in [0x1f, 0xff] {
        let count = *config.get(at)? & mask;
        at += 1;
        // One picture's shape for the whole video.
        if mask == 0x1f && count != 1 {
            return None;
        }
        for _ in 0..count {
            let size = usize::from(u16::from_be_bytes(config.get(at..at + 2)?.try_into().ok()?));
            let set = config.get(at + 2..at + 2 + size)?;
            first.get_or_insert(set);
            head.extend([0, 0, 0, 1]);
            head.extend(set);
            at += 2 + size;
        }
    }
    Some((head, prefix, first?))
}

/// What says how the AAC is made, in descriptors of descriptors.
fn aac_config(esds: &[u8]) -> Option<&[u8]> {
    fn inside(mut bytes: &[u8], wanted: u8) -> Option<&[u8]> {
        loop {
            let (kind, mut rest) = bytes.split_first()?;
            let mut size = 0;
            for _ in 0..4 {
                let (byte, after) = rest.split_first()?;
                (size, rest) = (size << 7 | usize::from(byte & 0x7f), after);
                if byte & 0x80 == 0 {
                    break;
                }
            }
            if *kind == wanted {
                return rest.get(..size);
            }
            bytes = rest.get(size..)?;
        }
    }
    let stream = inside(esds.get(4..)?, 3)?;
    // None of the three things its flags may announce.
    let codec = inside(stream.get(3..).filter(|_| stream[2] & 0xe0 == 0)?, 4)?;
    if codec.first() != Some(&0x40) {
        return None;
    }
    inside(codec.get(13..)?, 5)
}
