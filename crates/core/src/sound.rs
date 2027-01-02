//! Sounds of the game: Wwise's Vorbis, decoded for playing and for other
//! programs. It can be heard while the rest of it is still being decoded.

use anyhow::{Context, Result, anyhow, ensure};
use lewton::inside_ogg::OggStreamReader;
use std::io::{self, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use ww2ogg::{CodebookLibrary, WwiseRiffVorbis};

/// 47 minutes of stereo: the game's longest has 13.
const MOST: u64 = 512 << 20;
/// Lower rates are played with every sample twice: no output takes them.
const SLOWEST: u32 = 8000;
/// Frames that are decoded before they can be heard: a third of a second.
const BLOCK: usize = 16_384;
/// The outline is kept this fine.
const PARTS: usize = 1000;

/// What a sound becomes for other programs.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SoundForm {
    /// Decoded: every program opens it, and it is about ten times as large.
    #[default]
    Wav,
    /// The game's own Vorbis in the usual container: nothing is lost.
    Ogg,
}

impl SoundForm {
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Ogg => "ogg",
        }
    }
}

/// The `.wem` as [`SoundForm::Ogg`].
pub fn ogg(wem: &[u8]) -> Result<Vec<u8>> {
    let mut sound = open(wem)?;
    let mut ogg = Vec::with_capacity(wem.len() + wem.len() / 8);
    let make = AssertUnwindSafe(|| sound.generate_ogg(&mut ogg));
    catch_unwind(make).map_err(|_| damaged())??;
    Ok(ogg)
}

/// What a `.wem` says of itself.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Head {
    channels: u16,
    rate: u32,
    frames: u32,
}

impl Head {
    fn of(wem: &[u8]) -> Option<Self> {
        let number = |at: usize| Some(u32::from_le_bytes(wem.get(at..at + 4)?.try_into().ok()?));
        let (mut format, mut vorbis, mut at) = (None, None, 12);
        while let (true, Some(size)) = (wem.starts_with(b"RIFF"), number(at + 4)) {
            match &wem[at..at + 4] {
                b"fmt " => format = Some((at + 8, size)),
                b"vorb" => vorbis = Some(at + 8),
                _ => {}
            }
            at = at.checked_add(8)?.checked_add(size as usize)?;
        }
        let (format, size) = format?;
        // Newer ones have it at the end of the format.
        let vorbis = vorbis.or((size == 0x42).then_some(format + 0x18))?;
        let head =
            Self { channels: (number(format)? >> 16) as u16, rate: number(format + 4)?, frames: number(vorbis)? };
        (head.channels > 0 && head.rate > 0 && head.frames > 0).then_some(head)
    }
}

/// How long a `.wem` plays; `None` when there is no sound in it, or none of the
/// kind that is played here.
pub fn seconds(wem: &[u8]) -> Option<f64> {
    let head = Head::of(wem)?;
    open(wem).ok()?;
    Some(f64::from(head.frames) / f64::from(head.rate))
}

fn open(wem: &[u8]) -> Result<WwiseRiffVorbis<Cursor<&[u8]>>> {
    // The other library of codebooks is for older games: none of this one's
    // files needs it.
    let open = || WwiseRiffVorbis::new(Cursor::new(wem), CodebookLibrary::aotuv_codebooks()?);
    Ok(catch_unwind(open).map_err(|_| damaged())??)
}

fn damaged() -> anyhow::Error {
    anyhow!("the sound is damaged")
}

/// A sound with one or two channels: of more it makes two.
#[derive(Debug)]
pub struct Pcm {
    pub rate: u32,
    pub channels: u16,
    /// As the file says; once all is decoded, as many as there were.
    frames: AtomicU64,
    /// So many of them are decoded.
    ready: AtomicU64,
    /// [`BLOCK`] frames each.
    blocks: Vec<OnceLock<Box<[i16]>>>,
    /// The loudest in each of [`PARTS`] equal parts.
    loud: Vec<AtomicU16>,
}

impl Pcm {
    /// With nothing in it yet: see [`Self::decode`].
    pub fn open(wem: &[u8]) -> Result<Self> {
        let head = Head::of(wem).context("this file holds no sound")?;
        let (channels, times) = (head.channels.min(2), if head.rate < SLOWEST { 2 } else { 1 });
        let frames = u64::from(head.frames) * u64::from(times);
        ensure!(frames * u64::from(channels) * size_of::<i16>() as u64 <= MOST, "the sound is too long");
        Ok(Self::empty(head.rate * times, channels, frames))
    }

    fn empty(rate: u32, channels: u16, frames: u64) -> Self {
        let blocks = (frames as usize).div_ceil(BLOCK);
        Self {
            rate,
            channels,
            frames: frames.into(),
            ready: 0.into(),
            blocks: std::iter::repeat_with(OnceLock::new).take(blocks).collect(),
            loud: std::iter::repeat_with(AtomicU16::default).take(PARTS).collect(),
        }
    }

    /// One that is there already.
    pub fn new(rate: u32, channels: u16, samples: &[i16]) -> Self {
        let sound = Self::empty(rate, channels, (samples.len() / usize::from(channels)) as u64);
        for (at, block) in samples.chunks(BLOCK * usize::from(channels)).enumerate() {
            sound.add(at, block);
        }
        sound
    }

    /// All of a `.wem`. `None` once `cancel` is set.
    pub fn of(wem: &[u8], cancel: &AtomicBool) -> Result<Option<Self>> {
        let sound = Self::open(wem)?;
        Ok(sound.decode(wem, cancel, || ())?.then_some(sound))
    }

    /// Decodes the `.wem` it was opened with; `step` is called whenever there is
    /// more to hear. Whether it came to the end and wasn't cancelled. After an
    /// error it is as long as what there was before it.
    pub fn decode(&self, wem: &[u8], cancel: &AtomicBool, step: impl Fn()) -> Result<bool> {
        let (pipe, over) = (Pipe::new(wem.len() + wem.len() / 8), AtomicBool::new(false));
        let result = std::thread::scope(|scope| {
            let to = Writer { pipe: &pipe, stops: [cancel, &over] };
            // Nothing is encoded again.
            let convert = scope.spawn(move || anyhow::Ok(open(wem)?.generate_ogg(BufWriter::new(to))?));
            let decode = || self.read(Reader { pipe: &pipe, at: 0 }, cancel, step);
            let decoded = catch_unwind(AssertUnwindSafe(decode)).unwrap_or_else(|_| Err(damaged()));
            over.store(true, Ordering::Relaxed);
            let converted = convert.join().unwrap_or_else(|_| Err(damaged()));
            if matches!(decoded, Ok(true)) { converted.map(|()| true) } else { decoded }
        });
        if !cancel.load(Ordering::Relaxed) {
            self.frames.store(self.ready(), Ordering::Release);
            ensure!(result.is_err() || self.ready() > 0, "the sound is empty");
        }
        result
    }

    fn read(&self, ogg: Reader, cancel: &AtomicBool, step: impl Fn()) -> Result<bool> {
        let mut reader = OggStreamReader::new(ogg)?;
        let from = usize::from(reader.ident_hdr.audio_channels);
        ensure!(from.min(2) == usize::from(self.channels), "the sound has other channels than it says");
        let (mix, times) = (Mix::of(from), if reader.ident_hdr.audio_sample_rate < SLOWEST { 2 } else { 1 });
        let size = BLOCK * usize::from(self.channels);
        let (mut samples, mut blocks) = (Vec::with_capacity(size * 2), 0);
        while let Some(packet) = reader.read_dec_packet_itl()? {
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            for frame in packet.chunks_exact(from) {
                let (frame, count) = mix.frame(frame);
                for _ in 0..times {
                    samples.extend_from_slice(&frame[..count]);
                }
            }
            while samples.len() >= size {
                self.add(blocks, &samples[..size]);
                samples.drain(..size);
                blocks += 1;
                step();
            }
        }
        self.add(blocks, &samples);
        Ok(true)
    }

    fn add(&self, at: usize, samples: &[i16]) {
        // More than the file said isn't wanted.
        let channels = usize::from(self.channels);
        let most = (self.frames() as usize).saturating_sub(at * BLOCK).min(samples.len() / channels);
        let Some(block) = self.blocks.get(at).filter(|_| most > 0) else { return };
        let samples = &samples[..most * channels];
        for (frame, own) in samples.chunks_exact(channels).enumerate() {
            let part = (at * BLOCK + frame) * PARTS / self.frames() as usize;
            let loudest = own.iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0);
            self.loud[part].fetch_max(loudest, Ordering::Relaxed);
        }
        let _ = block.set(samples.into());
        self.ready.store((at * BLOCK + most) as u64, Ordering::Release);
    }

    /// As a WAV file.
    pub fn wav(&self) -> Vec<u8> {
        let (channels, width) = (self.channels, size_of::<i16>() as u16);
        let size = self.frames() as u32 * u32::from(channels * width);
        let mut wav = Vec::with_capacity(44 + size as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + size).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        // Plain samples.
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&self.rate.to_le_bytes());
        wav.extend_from_slice(&(self.rate * u32::from(channels * width)).to_le_bytes());
        wav.extend_from_slice(&(channels * width).to_le_bytes());
        wav.extend_from_slice(&(width * 8).to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&size.to_le_bytes());
        let samples = self.blocks.iter().filter_map(OnceLock::get).flatten();
        wav.extend(samples.flat_map(|sample| sample.to_le_bytes()));
        wav
    }

    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Acquire)
    }

    /// So many frames from the start can be heard.
    pub fn ready(&self) -> u64 {
        self.ready.load(Ordering::Acquire)
    }

    pub fn seconds(&self) -> f64 {
        self.frames() as f64 / f64::from(self.rate)
    }

    /// The samples from a frame on, as far as they are in one piece. `None`
    /// where there are none yet, and after the end.
    pub fn samples(&self, frame: u64) -> Option<&[i16]> {
        let frame = usize::try_from(frame).ok()?;
        let block = self.blocks.get(frame / BLOCK)?.get()?;
        block.get(frame % BLOCK * usize::from(self.channels)..).filter(|samples| !samples.is_empty())
    }

    /// The loudest in each of many equal parts, of which the loudest yet is 1.
    pub fn outline(&self) -> Vec<f32> {
        let parts = || self.loud.iter().map(|part| part.load(Ordering::Relaxed));
        let most = f32::from(parts().max().unwrap_or(0).max(1));
        parts().map(|part| f32::from(part) / most).collect()
    }
}

/// What one thread writes and another reads meanwhile.
struct Pipe {
    /// And whether that is all.
    written: Mutex<(Vec<u8>, bool)>,
    more: Condvar,
}

impl Pipe {
    fn new(size: usize) -> Self {
        Self { written: Mutex::new((Vec::with_capacity(size), false)), more: Condvar::new() }
    }
}

struct Writer<'a> {
    pipe: &'a Pipe,
    stops: [&'a AtomicBool; 2],
}

impl Write for Writer<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.stops.iter().any(|stop| stop.load(Ordering::Relaxed)) {
            return Err(io::Error::other("nobody reads it any more"));
        }
        self.pipe.written.lock().unwrap_or_else(PoisonError::into_inner).0.extend_from_slice(bytes);
        self.pipe.more.notify_one();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        self.pipe.written.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        self.pipe.more.notify_one();
    }
}

struct Reader<'a> {
    pipe: &'a Pipe,
    at: usize,
}

impl Read for Reader<'_> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let written = self.pipe.written.lock().unwrap_or_else(PoisonError::into_inner);
        let waits = |(bytes, all): &mut (Vec<u8>, bool)| bytes.len() <= self.at && !*all;
        let written = self.pipe.more.wait_while(written, waits).unwrap_or_else(PoisonError::into_inner);
        let count = written.0.get(self.at..).unwrap_or_default().read(into)?;
        self.at += count;
        Ok(count)
    }
}

/// The decoder goes back by a few bytes now and then.
impl Seek for Reader<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => usize::try_from(at).ok(),
            SeekFrom::Current(by) => isize::try_from(by).ok().and_then(|by| self.at.checked_add_signed(by)),
            SeekFrom::End(_) => None,
        };
        self.at = at.ok_or(io::ErrorKind::Unsupported)?;
        Ok(self.at as u64)
    }
}

/// How much of each channel goes to the left and to the right.
struct Mix(Vec<[f32; 2]>);

impl Mix {
    fn of(channels: usize) -> Self {
        const LEFT: [f32; 2] = [1.0, 0.0];
        const RIGHT: [f32; 2] = [0.0, 1.0];
        const BOTH: [f32; 2] = [0.7, 0.7];
        const NONE: [f32; 2] = [0.0; 2];
        if channels < 3 {
            return Self(Vec::new());
        }
        // Left, right, middle, deep, and then pairs, as Wwise has them. The deep
        // one is left out, as is usual; three are without a middle, four with neither.
        let named = match channels {
            3 => vec![LEFT, RIGHT, NONE],
            6.. => vec![LEFT, RIGHT, BOTH, NONE],
            _ => vec![],
        };
        let pairs = [LEFT, RIGHT].into_iter().cycle();
        let mut parts: Vec<_> = named.into_iter().chain(pairs).take(channels).collect();
        // Sounds that have nothing to do with each other add up to this.
        let power = parts.iter().map(|part| part[0] * part[0]).sum::<f32>().sqrt();
        parts.iter_mut().flatten().for_each(|part| *part /= power);
        Self(parts)
    }

    fn frame(&self, frame: &[i16]) -> ([i16; 2], usize) {
        if let [one] = frame {
            return ([*one, 0], 1);
        }
        if self.0.is_empty() {
            return ([frame[0], frame[1]], 2);
        }
        let side = |side: usize| {
            let sum: f32 = frame.iter().zip(&self.0).map(|(sample, part)| f32::from(*sample) * part[side]).sum();
            sum as i16
        };
        ([side(0), side(1)], 2)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn more_channels_become_two() {
        assert_eq!(Mix::of(1).frame(&[7]), ([7, 0], 1));
        assert_eq!(Mix::of(2).frame(&[7, -7]), ([7, -7], 2));
        let ([left, right], 2) = Mix::of(4).frame(&[1000, 0, 1000, 0]) else { panic!() };
        assert!((1413..=1415).contains(&left) && right == 0, "{left} {right}");
        // The middle is on both sides, the deep channel on none.
        let ([left, right], _) = Mix::of(6).frame(&[0, 0, 1000, 30000, 0, 0]);
        assert!(left == right && left > 400, "{left} {right}");
        assert_eq!(Mix::of(3).frame(&[1000, 500, 30000]).0, [1000, 500]);
        // Too loud is as loud as it gets.
        assert_eq!(Mix::of(4).frame(&[i16::MAX, i16::MIN, i16::MAX, i16::MIN]).0, [i16::MAX, i16::MIN]);
        let [left, right] = Mix::of(12).frame(&[100; 12]).0;
        assert!(left == right && left > 100);
    }

    #[test]
    fn the_outline_reaches_the_top() {
        let outline = |sound: &Pcm| {
            let all = sound.outline();
            (all.len(), all.into_iter().filter(|part| *part > 0.0).collect::<Vec<_>>())
        };
        let sound = Pcm::new(8000, 2, &[0, 0, 100, -400, 0, 0, 200, 0]);
        assert_eq!(outline(&sound), (PARTS, vec![1.0, 0.5]));
        assert!(outline(&Pcm::new(8000, 1, &[0; 4])).1.is_empty());
        assert_eq!(sound.seconds(), 0.0005);
    }

    #[test]
    fn a_wav_says_what_is_in_it() {
        let wav = Pcm::new(48_000, 2, &[1, -2, 3, 4]).wav();
        let number = |at: usize| u32::from_le_bytes([wav[at], wav[at + 1], wav[at + 2], wav[at + 3]]);
        assert_eq!((wav.len(), number(4), number(40)), (52, 44, 8));
        assert_eq!((number(24), number(28), number(32)), (48_000, 192_000, 16 << 16 | 4));
        assert_eq!(wav[44..48], [1, 0, 0xFE, 0xFF]);
    }

    #[test]
    fn what_is_decoded_can_be_heard_before_the_rest() {
        let sound = Pcm::empty(8000, 2, BLOCK as u64 + 10);
        assert!(sound.samples(0).is_none() && sound.ready() == 0);
        sound.add(0, &vec![7; BLOCK * 2]);
        assert_eq!(sound.samples(BLOCK as u64 - 1), Some(&[7, 7][..]));
        assert!(sound.samples(BLOCK as u64).is_none());
        // What the file didn't speak of is left out.
        sound.add(1, &[8; 100]);
        sound.add(2, &[9; 100]);
        assert_eq!(sound.samples(BLOCK as u64).map(<[i16]>::len), Some(20));
        assert_eq!((sound.ready(), sound.samples(u64::MAX)), (BLOCK as u64 + 10, None));
        assert_eq!(sound.wav().len(), 44 + (BLOCK + 10) * 4);
    }

    #[test]
    fn a_reader_waits_for_the_writer() {
        let (pipe, stop) = (Pipe::new(0), AtomicBool::new(false));
        std::thread::scope(|scope| {
            let mut to = Writer { pipe: &pipe, stops: [&stop, &stop] };
            scope.spawn(move || {
                for byte in 0..200_u8 {
                    to.write_all(&[byte]).unwrap();
                    if byte % 50 == 0 {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            });
            let mut from = Reader { pipe: &pipe, at: 0 };
            let mut first = [9; 60];
            from.read_exact(&mut first).unwrap();
            assert_eq!(from.seek(SeekFrom::Current(-20)).unwrap(), 40);
            let mut all = Vec::new();
            from.read_to_end(&mut all).unwrap();
            assert_eq!(all, (40..200).collect::<Vec<u8>>());
        });
        stop.store(true, Ordering::Relaxed);
        assert!(Writer { pipe: &pipe, stops: [&stop, &stop] }.write(&[1]).is_err());
    }

    #[test]
    fn what_is_no_sound_is_an_error() {
        let cut = |size: u32| [b"RIFF\x10\0\0\0WAVEfmt ".as_slice(), &size.to_le_bytes(), &[1; 80]].concat();
        for wrong in [b"".to_vec(), b"PLUGh\xc0\0\0hash".to_vec(), b"RIFF".to_vec(), cut(0x42), cut(u32::MAX)] {
            assert!(Pcm::of(&wrong, &AtomicBool::new(false)).is_err());
            assert!(seconds(&wrong).is_none());
        }
    }
}
