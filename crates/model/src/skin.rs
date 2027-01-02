//! How a model of somebody's own looks: as its file says, not as the game's.

use crate::draw::light;
use glam::{Vec2, Vec3, Vec4};
use rayon::prelude::*;

/// What a surface is made of, with its colours as a screen takes them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Skin {
    pub color: Vec3,
    pub alpha: f32,
    pub through: Through,
    /// Pictures of the model, by their number.
    pub paint: Option<u16>,
    pub bumps: Option<u16>,
    pub bump: f32,
    pub glow: Vec3,
    pub glowing: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Through {
    Nowhere,
    /// What is no more solid than this isn't there.
    Holes(f32),
    /// As much as it is solid.
    Glass,
}

impl Default for Skin {
    fn default() -> Self {
        Self {
            color: Vec3::ONE,
            alpha: 1.0,
            through: Through::Nowhere,
            paint: None,
            bumps: None,
            bump: 1.0,
            glow: Vec3::ZERO,
            glowing: None,
        }
    }
}

/// A picture, and after it the same ever half as large.
#[derive(Debug)]
pub struct Paint(Vec<Sheet>);

#[derive(Debug)]
struct Sheet {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 4]>,
}

impl Paint {
    pub fn new(image: &image::RgbaImage) -> Self {
        let pixels = image.as_raw().as_chunks::<4>().0.to_vec();
        let mut sheets = vec![Sheet { width: image.width(), height: image.height(), pixels }];
        while let Some(last) = sheets.last().filter(|last| last.width > 1 || last.height > 1) {
            let next = last.half();
            sheets.push(next);
        }
        Self(sheets)
    }

    pub fn bytes(&self) -> usize {
        self.0.iter().map(|sheet| size_of_val(&*sheet.pixels)).sum()
    }

    /// `wide`: what of the picture is in one point of the screen.
    fn at(&self, uv: Vec2, wide: f32) -> Vec4 {
        let Some(first) = self.0.first() else { return Vec4::ONE };
        let texels = wide * first.width.max(first.height) as f32;
        let level = if texels > 1.0 { texels.log2().round() as usize } else { 0 };
        self.0[level.min(self.0.len() - 1)].at(uv)
    }
}

impl Sheet {
    fn half(&self) -> Self {
        let (width, height) = ((self.width / 2).max(1), (self.height / 2).max(1));
        let pixel = |x: u32, y: u32| {
            let at = y.min(self.height - 1) as usize * self.width as usize + x.min(self.width - 1) as usize;
            self.pixels[at].map(u32::from)
        };
        let of = |at: u32| {
            let (x, y) = (at % width * 2, at / width * 2);
            let four = [pixel(x, y), pixel(x + 1, y), pixel(x, y + 1), pixel(x + 1, y + 1)];
            std::array::from_fn(|part| ((four.iter().map(|pixel| pixel[part]).sum::<u32>() + 2) / 4) as u8)
        };
        Self { width, height, pixels: (0..width * height).into_par_iter().map(of).collect() }
    }

    /// Between the four pixels around it. It goes on beyond its sides.
    fn at(&self, uv: Vec2) -> Vec4 {
        let side = |at: f32, length: u32| {
            let at = (at - at.floor()) * length as f32 - 0.5;
            let first = at.floor();
            let share = at - first;
            let first = first as i64;
            let inside = |at: i64| at.rem_euclid(length.into()) as usize;
            (inside(first), inside(first + 1), if share.is_finite() { share } else { 0.0 })
        };
        let ((left, right, x), (top, bottom, y)) = (side(uv.x, self.width), side(uv.y, self.height));
        let pixel = |x: usize, y: usize| Vec4::from(self.pixels[y * self.width as usize + x].map(f32::from));
        let above = pixel(left, top).lerp(pixel(right, top), x);
        let below = pixel(left, bottom).lerp(pixel(right, bottom), x);
        above.lerp(below, y) / 255.0
    }
}

/// Where on a surface the eye looks, and how the surface lies there.
pub struct Spot {
    pub uv: Vec2,
    /// See [`Paint::at`].
    pub wide: f32,
    pub normal: Vec3,
    pub back: Vec3,
    /// Along the picture's width and its height.
    pub along: [Vec3; 2],
}

impl Skin {
    /// Whether something is to be seen at this sample of the screen. Glass is in
    /// as many of them as it is solid, in others for each material.
    pub fn is_there(&self, paints: &[Paint], uv: Vec2, number: u32, [x, y]: [usize; 2]) -> bool {
        const STEPS: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
        let solid = || self.alpha * self.painted(self.paint, paints, uv, 0.0).w;
        match self.through {
            Through::Nowhere => true,
            Through::Holes(cutoff) => solid() >= cutoff,
            Through::Glass => {
                let number = number as usize;
                let step = STEPS[(y + number / 2) % 4][(x + number) % 4];
                solid() > (f32::from(step) + 0.5) / 16.0
            }
        }
    }

    pub fn is_painted(&self) -> bool {
        self.paint.or(self.bumps).or(self.glowing).is_some()
    }

    fn painted(&self, which: Option<u16>, paints: &[Paint], uv: Vec2, wide: f32) -> Vec4 {
        which.and_then(|at| paints.get(usize::from(at))).map_or(Vec4::ONE, |paint| paint.at(uv, wide))
    }

    pub fn color(&self, paints: &[Paint], spot: &Spot) -> Vec3 {
        let Spot { uv, wide, normal, back, along: [right, down] } = *spot;
        let normal = match self.bumps {
            Some(_) => {
                let way = self.painted(self.bumps, paints, uv, wide).truncate() * 2.0 - Vec3::ONE;
                let right = (right - normal * normal.dot(right)).normalize_or_zero();
                let down = (down - normal * normal.dot(down)).normalize_or_zero();
                // In the file up is up, and the picture's rows go down.
                (right * way.x * self.bump - down * way.y * self.bump + normal * way.z.max(0.05)).normalize_or(normal)
            }
            None => normal,
        };
        let (shade, rim) = light(normal, back);
        let own = self.color * self.painted(self.paint, paints, uv, wide).truncate();
        let glow = self.glow * self.painted(self.glowing, paints, uv, wide).truncate();
        (own * (shade * 1.1) + Vec3::splat(0.1) * rim + glow).clamp(Vec3::ZERO, Vec3::ONE)
    }
}

/// From light as it adds up to light as a screen takes it.
pub fn for_screen(color: Vec3) -> Vec3 {
    let part = |part: f32| {
        let part = part.clamp(0.0, 1.0);
        if part <= 0.003_130_8 { part * 12.92 } else { 1.055 * part.powf(1.0 / 2.4) - 0.055 }
    };
    Vec3::from_array(color.to_array().map(part))
}
