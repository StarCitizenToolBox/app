//! What a video says about its pictures: the sequence parameter set (H.264, 7.3.2.1.1).

use crate::Wrong;

/// Both of a picture's sides at most, whichever way it lies.
const LONGEST: u32 = 1920;
const SHORTEST: u32 = 1088;
/// Media Foundation takes none that is smaller.
const LEAST: u32 = 48;
/// 1920 x 1080 at 60 pictures a second.
const LEVEL: u8 = 42;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    pub width: u32,
    pub height: u32,
    /// The colours are BT.601's, as in videos smaller than HD.
    pub old_colors: bool,
    pub full_range: bool,
}

pub fn shape(sps: &[u8]) -> Result<Shape, Wrong> {
    let bytes = plain(sps);
    let broken = || Wrong::File("the video's head is broken".into());
    let mut bits = Bits { bytes: &bytes, at: 0 };
    if bits.take(8).ok_or_else(broken)? & 0x1f != 7 {
        return Err(broken());
    }
    read(&mut bits).ok_or_else(broken)?
}

/// `None` where it ends too early.
fn read(bits: &mut Bits) -> Option<Result<Shape, Wrong>> {
    let no = |what: String| Some(Err(Wrong::File(what)));
    let (profile, limits, level) = (bits.take(8)?, bits.take(8)?, bits.take(8)? as u8);
    // Of Baseline only what Main has too: nobody plays the rest.
    if !matches!(profile, 77 | 100) && !(profile == 66 && limits & 0x40 != 0) {
        return no(format!("the video is H.264 of a kind not every system plays (profile {profile})"));
    }
    if level > LEVEL {
        return no(format!("the video asks for H.264 level {}.{}; 4.2 is the most", level / 10, level % 10));
    }
    bits.number()?;
    if profile == 100 {
        let (chroma, luma_bits, chroma_bits) = (bits.number()?, bits.number()?, bits.number()?);
        if chroma != 1 || luma_bits != 0 || chroma_bits != 0 {
            return no("the video's colours are not 8-bit 4:2:0".into());
        }
        bits.take(1)?;
        if bits.take(1)? == 1 {
            for list in 0..8 {
                if bits.take(1)? == 1 {
                    scaling(bits, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.number()?;
    match bits.number()? {
        0 => _ = bits.number()?,
        1 => {
            bits.take(1)?;
            bits.number()?;
            bits.number()?;
            let count = bits.number()?;
            if count > 255 {
                return None;
            }
            for _ in 0..count {
                bits.number()?;
            }
        }
        _ => {}
    }
    bits.number()?;
    bits.take(1)?;
    let (wide, high) = (bits.number()?.checked_add(1)?, bits.number()?.checked_add(1)?);
    if bits.take(1)? == 0 {
        return no("the video is interlaced".into());
    }
    bits.take(1)?;
    let mut cut = [0; 4];
    if bits.take(1)? == 1 {
        for side in &mut cut {
            *side = bits.number()?;
        }
    }
    let inside =
        |blocks: u32, [from, to]: [u32; 2]| blocks.checked_mul(16)?.checked_sub(from.checked_add(to)?.checked_mul(2)?);
    let (width, height) = (inside(wide, [cut[0], cut[1]])?, inside(high, [cut[2], cut[3]])?);
    if width.max(height) > LONGEST || width.min(height) > SHORTEST || width.min(height) < LEAST {
        return no(format!("the video is {width} x {height}; from 48 x 48 to 1920 x 1080 is possible"));
    }
    let mut shape = Shape { width, height, old_colors: width.max(height) < 1280, full_range: false };
    // What is missing at the end stays as it is.
    _ = colors(bits, &mut shape);
    Some(Ok(shape))
}

fn colors(bits: &mut Bits, shape: &mut Shape) -> Option<()> {
    if bits.take(1)? == 0 {
        return Some(());
    }
    if bits.take(1)? == 1 && bits.take(8)? == 255 {
        bits.take(32)?;
    }
    if bits.take(1)? == 1 {
        bits.take(1)?;
    }
    if bits.take(1)? == 1 {
        bits.take(3)?;
        shape.full_range = bits.take(1)? == 1;
        if bits.take(1)? == 1 {
            bits.take(16)?;
            match bits.take(8)? {
                1 => shape.old_colors = false,
                5 | 6 => shape.old_colors = true,
                _ => {}
            }
        }
    }
    Some(())
}

fn scaling(bits: &mut Bits, count: usize) -> Option<()> {
    let (mut last, mut next) = (8_i64, 8_i64);
    for _ in 0..count {
        if next != 0 {
            let number = i64::from(bits.number()?);
            let signed = if number % 2 == 1 { number / 2 + 1 } else { -(number / 2) };
            next = (last + signed).rem_euclid(256);
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

/// Without the bytes that keep it from looking like a start code.
fn plain(sps: &[u8]) -> Vec<u8> {
    let mut plain = Vec::with_capacity(sps.len());
    for byte in sps {
        if *byte != 3 || !plain.ends_with(&[0, 0]) {
            plain.push(*byte);
        }
    }
    plain
}

struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.bytes.get(self.at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }

    /// An Exp-Golomb code.
    fn number(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.take(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1_u32 << zeros) - 1 + self.take(zeros)?)
    }
}
