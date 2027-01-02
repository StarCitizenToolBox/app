//! Showing a file without unpacking it: text, and pictures including the
//! textures the game splits over several files.

use super::{Archive, Item};
use crate::files;
use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageFormat, RgbaImage};
use image_dds::{ddsfile::Dds, image_from_dds};

/// What a file can be shown as, going by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Image,
    /// Opens in the DataCore viewer.
    DataCore,
    Model,
    Audio,
    Other,
}

pub enum Preview {
    Text(String),
    /// At most [`MAX_SIDE`] wide and high; `size` is that of the picture itself.
    Image {
        pixels: RgbaImage,
        size: (u32, u32),
    },
}

/// More than a window shows, and no graphics card refuses it.
pub const MAX_SIDE: u32 = 4096;

impl Kind {
    pub fn of(path: &str) -> Self {
        let path = path.to_ascii_lowercase();
        let name = path.rsplit('\\').next().unwrap_or_default();
        if let Some(base) = dds_base(name) {
            // Normals and gloss, not a picture.
            return if base.ends_with("_ddna.dds") { Self::Other } else { Self::Image };
        }
        match name.rsplit_once('.').map_or("", |(_, suffix)| suffix) {
            "txt" | "xml" | "json" | "lua" | "cfg" | "ini" | "mtl" => Self::Text,
            "png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "tga" | "tif" | "tiff" => Self::Image,
            "dcb" => Self::DataCore,
            "cga" | "cgf" => Self::Model,
            "wem" => Self::Audio,
            _ => Self::Other,
        }
    }
}

impl Archive {
    /// Reads and decodes a file. Off the UI thread.
    pub fn preview(&self, file: u32) -> Result<Preview> {
        let path = &self.entry(file).name;
        match Kind::of(path) {
            Kind::Text => Ok(Preview::Text(files::decode(&self.read(path)?))),
            Kind::Image => {
                let image = self.image(file)?;
                let size = image.dimensions();
                let pixels = if size.0.max(size.1) <= MAX_SIDE {
                    image
                } else {
                    DynamicImage::from(image).thumbnail(MAX_SIDE, MAX_SIDE).into_rgba8()
                };
                Ok(Preview::Image { pixels, size })
            }
            _ => bail!("no preview for {path}"),
        }
    }

    /// A picture's pixels. Any part of a split texture stands for all of it.
    pub fn image(&self, file: u32) -> Result<RgbaImage> {
        let path = &self.entry(file).name;
        let Some(base) = dds_base(path) else {
            let data = self.read_raw(file)?;
            let format = ImageFormat::from_path(path).ok();
            let decoded = match format {
                // TGA has no signature to go by, so the name decides first.
                Some(format) => {
                    image::load_from_memory_with_format(&data, format).or_else(|_| image::load_from_memory(&data))
                }
                None => image::load_from_memory(&data),
            };
            return Ok(decoded.with_context(|| format!("decoding {path}"))?.into_rgba8());
        };
        let head = match self.find(base) {
            Some(Item::File(head)) => self.read_raw(head)?,
            _ => Vec::new(),
        };
        // Largest level first, as in a whole DDS. Each may be missing.
        let parts: Vec<Vec<u8>> = (0..=MAX_PARTS)
            .rev()
            .filter_map(|n| match self.find(&format!("{base}.{n}"))? {
                Item::File(part) => self.read_raw(part).ok(),
                Item::Dir(_) => None,
            })
            .collect();
        decode_split(&head, &parts).with_context(|| format!("decoding {base} with {} parts", parts.len()))
    }
}

const MAX_PARTS: usize = 64;

/// `a.dds` of `a.dds` and `a.dds.3`.
pub(super) fn dds_base(path: &str) -> Option<&str> {
    let lower = path.to_ascii_lowercase();
    let end = lower.rfind(".dds")? + 4;
    let rest = &lower[end..];
    let is_part = rest.strip_prefix('.').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    (rest.is_empty() || is_part).then(|| &path[..end])
}

/// Header and the smallest levels in `head`, the larger ones in `parts`.
fn decode_split(head: &[u8], parts: &[Vec<u8>]) -> Result<RgbaImage> {
    // The joined texture goes first: `head` alone would decode as garbage.
    if !parts.is_empty()
        && let Some(whole) = join(head, parts)
        && let Ok(image) = decode_dds(&whole)
    {
        return Ok(image);
    }
    let alone = decode_dds(head);
    if alone.is_ok() {
        return alone;
    }
    // Some textures keep the header in a part.
    if let Some(head) = parts.iter().find(|part| is_dds(part)) {
        let rest = parts.iter().filter(|part| !is_dds(part)).flatten();
        let whole: Vec<u8> = head.iter().chain(rest).copied().collect();
        if let Ok(image) = decode_dds(&whole).or_else(|_| decode_dds(head)) {
            return Ok(image);
        }
    }
    alone
}

/// The whole DDS, or `None` when a level is missing.
fn join(head: &[u8], parts: &[Vec<u8>]) -> Option<Vec<u8>> {
    let header = header_len(head)?;
    let mut whole = head.get(..header)?.to_vec();
    parts.iter().for_each(|part| whole.extend_from_slice(part));
    whole.extend_from_slice(&head[header..]);
    if let Some(len) = pixels_len(head) {
        if whole.len() < header + len {
            return None;
        }
        whole.truncate(header + len);
    }
    Some(whole)
}

fn is_dds(data: &[u8]) -> bool {
    data.len() >= 128 && data.starts_with(b"DDS ")
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(offset..offset + 4)?.try_into().ok()?))
}

fn header_len(data: &[u8]) -> Option<usize> {
    let len = if data.get(84..88)? == b"DX10" { 148 } else { 128 };
    (is_dds(data) && data.len() >= len).then_some(len)
}

/// The size of all levels of a block compressed texture, going by its header.
fn pixels_len(data: &[u8]) -> Option<usize> {
    let block = match data.get(84..88)? {
        b"DXT1" | b"BC4U" | b"BC4S" | b"ATI1" => 8,
        b"DXT3" | b"DXT5" | b"BC5U" | b"BC5S" | b"ATI2" | b"BC7 " | b"BC6H" => 16,
        b"DX10" => match u32_at(data, 128)? {
            70..=72 | 79..=81 => 8,
            73..=78 | 82..=84 | 94..=99 => 16,
            _ => return None,
        },
        _ => return None,
    };
    let (height, width, levels) = (u32_at(data, 12)?, u32_at(data, 16)?, u32_at(data, 28)?);
    (0..levels.clamp(1, 32)).try_fold(0usize, |sum, level| {
        let blocks = |side: u32| (side >> level).max(1).div_ceil(4) as usize;
        sum.checked_add(blocks(width).checked_mul(blocks(height))?.checked_mul(block)?)
    })
}

fn decode_dds(data: &[u8]) -> Result<RgbaImage> {
    if !is_dds(data) {
        bail!("not a DDS");
    }
    if let Ok(image) = image::load_from_memory_with_format(data, ImageFormat::Dds) {
        return Ok(DynamicImage::into_rgba8(image));
    }
    if let Ok(dds) = Dds::read(data)
        && let Ok(image) = image_from_dds(&dds, 0)
    {
        return Ok(image);
    }
    decode_uncompressed(data)
}

/// 24 and 32 bit pixels with any channel order, which the libraries refuse.
fn decode_uncompressed(data: &[u8]) -> Result<RgbaImage> {
    let field = |offset| u32_at(data, offset).context("a short DDS header");
    let (height, width, pitch) = (field(12)?, field(16)?, field(20)? as usize);
    let (format, bits) = (field(84)?, field(88)?);
    if format != 0 || !matches!(bits, 24 | 32) {
        bail!("unknown DDS format {format:#x} with {bits} bits");
    }
    let masks = [field(92)?, field(96)?, field(100)?, field(104)?];
    let bytes = bits as usize / 8;
    let row = (width as usize).checked_mul(bytes).context("a huge DDS")?;
    let stride = pitch.max(row);
    let len = stride.checked_mul(height as usize).context("a huge DDS")?;
    let pixels = data[128..].get(..len).context("the DDS is cut off")?;
    if len == 0 {
        bail!("an empty DDS");
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in pixels.chunks_exact(stride).flat_map(|line| line[..row].chunks_exact(bytes)) {
        let value = pixel.iter().rev().fold(0, |value, &byte| value << 8 | u32::from(byte));
        rgba.extend([0, 1, 2].map(|i| channel(value, masks[i]).unwrap_or(0)));
        rgba.push(channel(value, masks[3]).unwrap_or(255));
    }
    RgbaImage::from_raw(width, height, rgba).context("a broken DDS")
}

/// The bits under the mask, scaled to a byte.
fn channel(value: u32, mask: u32) -> Option<u8> {
    let shift = mask.trailing_zeros();
    let max = u64::from(mask.checked_shr(shift)?);
    Some(((u64::from((value & mask) >> shift) * 255 + max / 2) / max) as u8)
}
