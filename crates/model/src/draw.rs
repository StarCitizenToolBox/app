//! Drawing a model on the processor.
//!
//! The picture is cut into bands, and each is drawn by one thread: first which
//! triangle every sample shows, then the colour of each pixel, once for each
//! triangle in it, then the lines on top.

use crate::skin::{Skin, Spot, Through};
use crate::{Material, Model, Texture, pool};
use glam::{DMat3, Vec2, Vec3, vec2, vec3};
use rayon::prelude::*;
use std::cell::RefCell;

/// From where a model is seen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    /// Around it, in radians, and above it.
    pub yaw: f32,
    pub pitch: f32,
    /// From the point looked at, in radii of the model.
    pub distance: f32,
    /// That point: in radii from the middle of the model.
    pub shift: Vec3,
}

/// What a picture is made like.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// With four samples in a pixel, for smooth edges, and not one.
    pub smooth: bool,
    pub background: [u8; 3],
}

/// Rows of a band.
const BAND: usize = 16;
/// Triangles that are placed together.
const TOGETHER: usize = 8192;
const NOTHING: u32 = u32::MAX;
/// Half of what is seen from top to bottom: 17.5 degrees.
const HALF: f32 = 0.305_432_6;
/// In radii.
const NEAREST: f32 = 0.05;
const FARTHEST: f32 = 8.0;
const LINE: Vec3 = vec3(0.055, 0.065, 0.070);
const LINE_ALPHA: f32 = 0.30;

impl Default for View {
    fn default() -> Self {
        Self { yaw: 0.7, pitch: 0.35, distance: 2.6, shift: Vec3::ZERO }
    }
}

impl View {
    /// To the eye.
    fn back(&self) -> Vec3 {
        vec3(self.yaw.cos() * self.pitch.cos(), self.pitch.sin(), self.yaw.sin() * self.pitch.cos())
    }

    /// Right and up in the picture.
    fn sides(&self) -> [Vec3; 2] {
        let right = vec3(self.yaw.sin(), 0.0, -self.yaw.cos());
        [right, self.back().cross(right)]
    }

    /// Takes the point looked at along with the pointer, which went this far in
    /// heights of the picture.
    pub fn pan(&mut self, way: Vec2) {
        let [right, up] = self.sides();
        self.shift += (up * way.y - right * way.x) * self.distance * 2.0 * HALF.tan();
        self.shift = self.shift.clamp_length_max(1.5);
    }

    pub fn turn(&mut self, yaw: f32, pitch: f32) {
        self.yaw = (self.yaw + yaw).rem_euclid(std::f32::consts::TAU);
        self.pitch = (self.pitch + pitch).clamp(-1.5, 1.5);
    }

    /// `by`: 1.1 is a tenth farther away.
    pub fn zoom(&mut self, by: f32) {
        self.distance = (self.distance * by).clamp(NEAREST, FARTHEST);
    }
}

/// Free at each side of a model that is seen whole.
const MARGIN: f32 = 0.08;
/// What `across` may be at most of how far something is from the eye, for
/// pictures from half as wide as high to five times as wide.
const SLOPES: [f32; 10] = [0.13, 0.17, 0.22, 0.28, 0.37, 0.48, 0.62, 0.81, 1.05, 1.37];

impl Model {
    /// Where its outline is from the default angle: right, up and towards the eye,
    /// in radii. Of all its points those that can be the first to leave a picture.
    pub(crate) fn outline(&self) -> Vec<Vec3> {
        let view = View::default();
        let ([right, up], back) = (view.sides(), view.back());
        let tall = [1.0, -1.0].map(|up| vec3(0.0, up, upright()));
        let wide = SLOPES.iter().flat_map(|slope| [1.0, -1.0].map(|right| vec3(right, 0.0, *slope)));
        let ways: Vec<Vec3> = tall.into_iter().chain(wide).collect();
        let none = || vec![(f32::MIN, Vec3::ZERO); ways.len()];
        let farther = |best: &mut (f32, Vec3), new: (f32, Vec3)| {
            if new.0 > best.0 {
                *best = new;
            }
        };
        let found = self.triangles.par_iter().flatten_iter().fold(none, |mut found, at| {
            let at = (self.positions[*at as usize] - self.center) / self.radius;
            let at = vec3(at.dot(right), at.dot(up), at.dot(back));
            ways.iter().zip(&mut found).for_each(|(way, best)| farther(best, (at.dot(*way), at)));
            found
        });
        let found = found.reduce(none, |mut one, other| {
            one.iter_mut().zip(other).for_each(|(best, new)| farther(best, new));
            one
        });
        found.into_iter().map(|(_, at)| at).collect()
    }

    /// All of it from the default angle, as large as a picture of this size lets it.
    pub fn whole(&self, width: u32, height: u32) -> View {
        let tall = upright();
        let wide = tall * width.max(1) as f32 / height.max(1) as f32;
        // Of a point, `across` may be at most `wide` times how far it is from the
        // eye: for both sides, that gives the distance and the middle.
        let fit = |across: fn(&Vec3) -> f32, most: f32| {
            let side = |sign: f32| {
                let needs = self.outline.iter().map(|at| sign * across(at) + at.z * most);
                needs.fold(f32::MIN, f32::max)
            };
            let (one, other) = (side(1.0), side(-1.0));
            ((one + other) / (2.0 * most), (one - other) / 2.0)
        };
        let ((far, x), (high, y)) = (fit(|at| at.x, wide), fit(|at| at.y, tall));
        let mut view = View::default();
        let [right, up] = view.sides();
        view.distance = far.max(high).clamp(NEAREST, FARTHEST);
        view.shift = right * x + up * y;
        view
    }
}

/// As [`SLOPES`], from the middle up.
fn upright() -> f32 {
    HALF.tan() * (1.0 - 2.0 * MARGIN)
}

/// The eye, and how the picture is made from there.
struct Camera {
    eye: Vec3,
    right: Vec3,
    up: Vec3,
    ahead: Vec3,
    /// What is nearer isn't seen.
    near: f32,
    /// Samples for what is one metre wide and one away.
    scale: f32,
    middle: Vec2,
    /// Samples across, and down.
    width: usize,
    height: usize,
}

impl Camera {
    fn place(&self, at: Vec3) -> Vec3 {
        let way = at - self.eye;
        vec3(way.dot(self.right), way.dot(self.up), way.dot(self.ahead))
    }

    /// In samples; and one over how far ahead, which is even across a face.
    fn project(&self, at: Vec3) -> Vec3 {
        let near = 1.0 / at.z;
        vec3(self.middle.x + at.x * near * self.scale, self.middle.y - at.y * near * self.scale, near)
    }

    /// Through the middle of a sample, or anywhere between.
    fn ray(&self, x: f32, y: f32) -> Vec3 {
        vec3((x - self.middle.x) / self.scale, (self.middle.y - y) / self.scale, 1.0)
    }
}

#[derive(Clone, Copy)]
struct Placed {
    triangle: u32,
    corners: [Vec3; 3],
}

/// What a few thousand triangles or lines put into each band.
struct Bins {
    triangles: Vec<Vec<Placed>>,
    lines: Vec<Vec<[Vec3; 2]>>,
}

/// A band's own memory, kept for the next picture.
#[derive(Default)]
struct Slate {
    near: Vec<f32>,
    shown: Vec<u32>,
    faces: Vec<(u32, Face)>,
}

thread_local! {
    static SLATE: RefCell<Slate> = RefCell::default();
}

/// A triangle as needed for the colour of any point on it.
#[derive(Clone, Copy, Default)]
struct Face {
    /// What each corner has of a point, for the point's x, its y, and from the start.
    x: Vec3,
    y: Vec3,
    start: Vec3,
    at: [Vec3; 3],
    normals: [Vec3; 3],
    uvs: [Vec2; 3],
}

impl Face {
    fn of(model: &Model, camera: &Camera, triangle: u32) -> Self {
        let corners = model.triangles[triangle as usize].map(|at| at as usize);
        let at = corners.map(|at| model.positions[at]);
        let [a, b, c] = at.map(|at| camera.place(at).as_dvec3());
        let shares = DMat3::from_cols(a, b, c).inverse();
        let normals = corners.map(|at| {
            let [x, y, z, _] = model.normals[at].map(f32::from);
            vec3(x, y, z)
        });
        // The game forgot some.
        let flat = (at[1] - at[0]).cross(at[2] - at[0]);
        let normals = normals.map(|normal| if normal == Vec3::ZERO { flat } else { normal });
        let [x, y, start] = [shares.x_axis, shares.y_axis, shares.z_axis].map(|part| part.as_vec3());
        Self { x, y, start, at, normals, uvs: corners.map(|at| model.uvs[at]) }
    }

    /// What of the point seen there each corner has: together 1.
    fn shares(&self, ray: Vec3) -> Vec3 {
        let shares = self.x * ray.x + self.y * ray.y + self.start;
        shares / shares.element_sum()
    }

    /// Where a texture's width and its height go.
    fn along(&self) -> [Vec3; 2] {
        let [a, b, c] = self.at;
        let [one, other] = [self.uvs[1] - self.uvs[0], self.uvs[2] - self.uvs[0]];
        let turned = one.perp_dot(other).signum();
        [((b - a) * other.y - (c - a) * one.y) * turned, ((c - a) * one.x - (b - a) * other.x) * turned]
    }

    fn uv(&self, shares: Vec3) -> Vec2 {
        self.uvs[0] * shares.x + self.uvs[1] * shares.y + self.uvs[2] * shares.z
    }
}

impl Texture {
    /// How light, and how solid.
    fn at(&self, uv: Vec2) -> [f32; 2] {
        let side = |at: f32, length: u32| ((at - at.floor()) * length as f32) as usize % length.max(1) as usize;
        let place = side(uv.y, self.height) * self.width as usize + side(uv.x, self.width);
        self.pixels.get(place).map_or([1.0; 2], |pixel| pixel.map(|part| f32::from(part) / 255.0))
    }
}

/// Lit from above, and a little from the sides.
pub fn light(normal: Vec3, back: Vec3) -> (f32, f32) {
    const KEY: Vec3 = vec3(-0.477_67, -0.796_12, -0.371_52);
    const FILL: Vec3 = vec3(0.621_86, -0.180_54, 0.762_28);
    const TOP: Vec3 = vec3(-0.256_29, 0.943_14, 0.205_03);
    let from = |way: Vec3, much: f32| normal.dot(way).max(0.0) * much;
    let even = 0.42 + (normal.y * 0.5 + 0.5) * 0.10;
    let rim = (1.0 - normal.dot(back).clamp(0.0, 1.0)).powi(2) * 0.20;
    (even + from(KEY, 0.42) + from(FILL, 0.18) + from(TOP, 0.16), rim)
}

/// Twice the area to the right of `a` to `b`.
fn area(a: Vec3, b: Vec3, at: Vec3) -> f32 {
    (b.x - a.x) * (at.y - a.y) - (b.y - a.y) * (at.x - a.x)
}

/// The first and the last of `count` samples whose middle is between.
fn middles(low: f32, high: f32, count: usize) -> Option<(usize, usize)> {
    let (first, last) = ((low - 0.5).ceil().max(0.0), (high - 0.5).floor().min(count as f32 - 1.0));
    (first <= last).then_some((first as usize, last as usize))
}

/// What is left of a line ahead of the eye.
fn ahead([a, b]: [Vec3; 2], near: f32) -> Option<[Vec3; 2]> {
    let cut = |from: Vec3, to: Vec3| from + (to - from) * ((near - from.z) / (to.z - from.z));
    match (a.z < near, b.z < near) {
        (true, true) => None,
        (true, false) => Some([cut(a, b), b]),
        (false, true) => Some([a, cut(b, a)]),
        (false, false) => Some([a, b]),
    }
}

impl Model {
    /// Draws it into `out`, in rows from the top, four bytes for a pixel.
    pub fn draw(&self, view: &View, picture: &Picture, out: &mut Vec<u8>) {
        let (width, height) = (picture.width as usize, picture.height as usize);
        out.resize(width * height * 4, 255);
        if out.is_empty() {
            return;
        }
        let fine = if picture.smooth { 2 } else { 1 };
        let [right, up] = view.sides();
        let camera = Camera {
            eye: self.center + (view.shift + view.back() * view.distance) * self.radius,
            right,
            up,
            ahead: -view.back(),
            near: self.radius * view.distance * 0.002,
            scale: (height * fine) as f32 / 2.0 / HALF.tan(),
            middle: vec2((width * fine) as f32, (height * fine) as f32) / 2.0,
            width: width * fine,
            height: height * fine,
        };
        pool().install(|| {
            let (triangles, lines) = rayon::join(|| self.placed(&camera, fine), || self.edges(&camera, fine));
            out.par_chunks_mut(width * 4 * BAND).enumerate().for_each(|(number, rows)| {
                SLATE.with_borrow_mut(|slate| {
                    let band =
                        Band { model: self, camera: &camera, fine, top: number * BAND, background: picture.background };
                    band.find(triangles.iter().flat_map(|bins| &bins.triangles[number]), rows.len() / width / 4, slate);
                    band.paint(rows, slate);
                    lines
                        .iter()
                        .flat_map(|bins| &bins.lines[number])
                        .for_each(|line| band.line(*line, rows, &slate.near));
                });
            });
        });
    }

    fn placed(&self, camera: &Camera, fine: usize) -> Vec<Bins> {
        let high = BAND * fine;
        let bands = camera.height.div_ceil(high);
        let place = |(number, some): (usize, &[[u32; 3]])| {
            let mut bins = Bins { triangles: vec![Vec::new(); bands], lines: Vec::new() };
            let mut put = |triangle: u32, corners: [Vec3; 3]| {
                let corners = corners.map(|at| camera.project(at));
                let [a, b, c] = corners;
                let (low, most) = (a.min(b).min(c), a.max(b).max(c));
                // Most of a large model are smaller than a sample, and between two.
                let (Some(_), Some((first, last))) =
                    (middles(low.x, most.x, camera.width), middles(low.y, most.y, camera.height))
                else {
                    return;
                };
                for band in &mut bins.triangles[first / high..=last / high] {
                    band.push(Placed { triangle, corners });
                }
            };
            for (at, corners) in some.iter().enumerate() {
                let triangle = (number * TOGETHER + at) as u32;
                let corners = corners.map(|at| camera.place(self.positions[at as usize]));
                let behind = corners.iter().filter(|at| at.z < camera.near).count();
                if behind == 0 {
                    put(triangle, corners);
                } else if behind < 3 {
                    // What is ahead has three corners, or four.
                    let [a, b, c] = corners;
                    let sides = [[a, b], [b, c], [c, a]].into_iter().filter_map(|side| ahead(side, camera.near));
                    let around: Vec<Vec3> = sides.flatten().collect();
                    (1..around.len().saturating_sub(1))
                        .for_each(|at| put(triangle, [around[0], around[at], around[at + 1]]));
                }
            }
            bins
        };
        self.triangles.par_chunks(TOGETHER).enumerate().map(place).collect()
    }

    /// The lines, in pixels.
    fn edges(&self, camera: &Camera, fine: usize) -> Vec<Bins> {
        let bands = camera.height.div_ceil(BAND * fine);
        let (width, height) = ((camera.width / fine) as f32, (camera.height / fine) as f32);
        let place = |some: &[[u32; 2]]| {
            let mut bins = Bins { triangles: Vec::new(), lines: vec![Vec::new(); bands] };
            for ends in some {
                let Some(ends) = ahead(ends.map(|at| camera.place(self.positions[at as usize])), camera.near) else {
                    continue;
                };
                let [a, b] = ends.map(|at| camera.project(at) / vec3(fine as f32, fine as f32, 1.0));
                let (low, most) = (a.min(b), a.max(b));
                if most.x < 0.0
                    || most.y < 0.0
                    || low.x > width
                    || low.y > height
                    || (most - low).truncate().max_element() < 0.5
                {
                    continue;
                }
                let band = |y: f32| (y.max(0.0) as usize / BAND).min(bands - 1);
                for band in &mut bins.lines[band(low.y - 1.0)..=band(most.y + 1.0)] {
                    band.push([a, b]);
                }
            }
            bins
        };
        self.lines.par_chunks(TOGETHER).map(place).collect()
    }
}

struct Band<'a> {
    model: &'a Model,
    camera: &'a Camera,
    /// Samples in a pixel, across and down.
    fine: usize,
    /// Its first row, in pixels.
    top: usize,
    background: [u8; 3],
}

impl Band<'_> {
    fn material(&self, triangle: u32) -> &Material {
        &self.model.materials[usize::from(self.model.material[triangle as usize])]
    }

    fn skin(&self, triangle: u32) -> Option<&Skin> {
        self.model.skins.get(usize::from(self.model.material[triangle as usize]))
    }

    fn texture(&self, material: &Material) -> Option<&Texture> {
        self.model.textures.get(usize::from(material.texture?))
    }

    /// Which triangle is in front, for each sample.
    fn find<'t>(&self, triangles: impl Iterator<Item = &'t Placed>, rows: usize, slate: &mut Slate) {
        let (width, rows) = (self.camera.width, rows * self.fine);
        slate.near.clear();
        slate.near.resize(width * rows, 0.0);
        slate.shown.clear();
        slate.shown.resize(width * rows, NOTHING);
        slate.faces.clear();
        slate.faces.resize(64, (NOTHING, Face::default()));
        let first = self.top * self.fine;
        for Placed { triangle, corners: [a, b, c] } in triangles.copied() {
            let whole = area(a, b, c);
            if whole == 0.0 || !whole.is_finite() {
                continue;
            }
            let (low, most) = (a.min(b).min(c), a.max(b).max(c));
            let (Some((left, right)), Some((top, bottom))) =
                (middles(low.x, most.x, width), middles(low.y, most.y, first + rows))
            else {
                continue;
            };
            let material = self.material(triangle);
            let holes = self.texture(material).filter(|texture| material.cutoff > 0.0 && texture.clear);
            let skin = self.skin(triangle).filter(|skin| skin.through != Through::Nowhere);
            let face = (holes.is_some() || skin.is_some()).then(|| Face::of(self.model, self.camera, triangle));
            let step = vec3(b.y - c.y, c.y - a.y, a.y - b.y) / whole;
            let deep = step.dot(vec3(a.z, b.z, c.z));
            // Most are only a few samples wide: each is looked at.
            let small = right - left < 6;
            for y in top.max(first)..=bottom {
                let at = vec3(left as f32 + 0.5, y as f32 + 0.5, 0.0);
                let shares = vec3(area(b, c, at), area(c, a, at), area(a, b, at)) / whole;
                // From where to where the row is inside.
                let (from, to) = if small {
                    let inside = |at: &usize| (shares + step * *at as f32).min_element() >= 0.0;
                    let Some(from) = (0..=right - left).find(inside) else { continue };
                    let out = (from + 1..=right - left).find(|at| !inside(at));
                    (from, out.unwrap_or(right - left + 1) - 1)
                } else {
                    let (mut from, mut to) = (0.0f32, (right - left) as f32);
                    for (share, step) in shares.to_array().into_iter().zip(step.to_array()) {
                        if step > 0.0 {
                            from = from.max(-share / step);
                        } else if step < 0.0 {
                            to = to.min(share / -step);
                        } else if share < 0.0 {
                            to = -1.0;
                        }
                    }
                    let (from, to) = (from.ceil(), to.floor());
                    if from > to {
                        continue;
                    }
                    (from as usize, to as usize)
                };
                let row = (y - first) * width + left;
                let near = shares.dot(vec3(a.z, b.z, c.z));
                let samples = slate.near[row + from..=row + to].iter_mut().zip(&mut slate.shown[row + from..=row + to]);
                for (at, (front, shown)) in (from..).zip(samples) {
                    let near = near + deep * at as f32;
                    if near <= *front {
                        continue;
                    }
                    if let (Some(texture), Some(face)) = (holes, &face) {
                        let ray = self.camera.ray((left + at) as f32 + 0.5, y as f32 + 0.5);
                        if texture.at(face.uv(face.shares(ray)))[1] * material.alpha <= material.cutoff {
                            continue;
                        }
                    }
                    if let (Some(skin), Some(face)) = (skin, &face) {
                        let uv = face.uv(face.shares(self.camera.ray((left + at) as f32 + 0.5, y as f32 + 0.5)));
                        let number = self.model.material[triangle as usize].into();
                        if !skin.is_there(&self.model.paints, uv, number, [left + at, y]) {
                            continue;
                        }
                    }
                    (*front, *shown) = (near, triangle);
                }
            }
        }
    }

    fn color(&self, triangle: u32, x: f32, y: f32, faces: &mut [(u32, Face)]) -> Vec3 {
        if triangle == NOTHING {
            return Vec3::from_array(self.background.map(f32::from)) / 255.0;
        }
        let kept = &mut faces[triangle as usize % 64];
        if kept.0 != triangle {
            *kept = (triangle, Face::of(self.model, self.camera, triangle));
        }
        let face = &kept.1;
        let shares = face.shares(self.camera.ray(x, y));
        let mix = |of: &[Vec3; 3]| of[0] * shares.x + of[1] * shares.y + of[2] * shares.z;
        let back = (self.camera.eye - mix(&face.at)).normalize_or_zero();
        let normal = mix(&face.normals).normalize_or_zero();
        let normal = if normal.dot(back) < 0.0 { -normal } else { normal };
        if let Some(skin) = self.skin(triangle) {
            let uv = face.uv(shares);
            let next = |right: f32, down: f32| face.uv(face.shares(self.camera.ray(x + right, y + down))) - uv;
            let wide = if skin.is_painted() {
                let pixel = self.fine as f32;
                next(pixel, 0.0).length().max(next(0.0, pixel).length())
            } else {
                0.0
            };
            return skin.color(&self.model.paints, &Spot { uv, wide, normal, back, along: face.along() });
        }
        let material = self.material(triangle);
        let texture = self.texture(material).filter(|_| material.strength > 0.0);
        let detail = texture.map_or(1.0, |texture| 1.0 + (texture.at(face.uv(shares))[0] - 1.0) * material.strength);
        let (shade, rim) = light(normal, back);
        let base = vec3(0.42, 0.46, 0.48).lerp(material.color * detail, 0.62);
        (base * shade + vec3(0.16, 0.18, 0.19) * rim).clamp(Vec3::ZERO, Vec3::ONE)
    }

    fn paint(&self, rows: &mut [u8], slate: &mut Slate) {
        let Slate { shown, faces, .. } = slate;
        let (across, fine) = (self.camera.width, self.fine);
        for (row, pixels) in rows.chunks_exact_mut(across / fine * 4).enumerate() {
            let y = ((self.top + row) * fine) as f32;
            for (column, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let at = row * fine * across + column * fine;
                let x = (column * fine) as f32;
                let color = if fine == 1 {
                    self.color(shown[at], x + 0.5, y + 0.5, faces)
                } else {
                    let samples = [shown[at], shown[at + 1], shown[at + across], shown[at + across + 1]];
                    if samples == [samples[0]; 4] {
                        self.color(samples[0], x + 1.0, y + 1.0, faces)
                    } else {
                        let places = [(0.5, 0.5), (1.5, 0.5), (0.5, 1.5), (1.5, 1.5)];
                        let all = samples
                            .iter()
                            .zip(places)
                            .map(|(triangle, (right, down))| self.color(*triangle, x + right, y + down, faces));
                        all.sum::<Vec3>() / 4.0
                    }
                };
                let [r, g, b] = (color * 255.0 + 0.5).to_array();
                *pixel = [r as u8, g as u8, b as u8, 255];
            }
        }
    }

    /// One pixel wide, smoothed, where nothing is in front of it.
    fn line(&self, [a, b]: [Vec3; 2], rows: &mut [u8], near: &[f32]) {
        let (fine, across) = (self.fine, self.camera.width);
        let (width, height) = (across / fine, near.len() / across / fine);
        let steep = (b.y - a.y).abs() > (b.x - a.x).abs();
        // Along its longer side.
        let turned = |at: Vec3| if steep { vec3(at.y, at.x, at.z) } else { at };
        let (a, b) = (turned(a - vec3(0.0, self.top as f32, 0.0)), turned(b - vec3(0.0, self.top as f32, 0.0)));
        let (a, b) = if a.x > b.x { (b, a) } else { (a, b) };
        let (long, wide) = if steep { (height, width) } else { (width, height) };
        // It lies on a face, whose samples may be this much nearer.
        let slack = 1.0 + 0.7 * fine as f32 / self.camera.scale;
        let Some((first, last)) = middles(a.x, b.x, long) else { return };
        for along in first..=last {
            let at = a + (b - a) * ((along as f32 + 0.5 - a.x) / (b.x - a.x));
            let beside = (at.y - 0.5).floor();
            let share = at.y - 0.5 - beside;
            for (side, share) in [(beside, 1.0 - share), (beside + 1.0, share)] {
                if side < 0.0 || side >= wide as f32 {
                    continue;
                }
                let (x, y) = if steep { (side as usize, along) } else { (along, side as usize) };
                let sample = y * fine * across + x * fine;
                let free = (0..fine).flat_map(|down| (0..fine).map(move |right| sample + down * across + right));
                let free = free.filter(|sample| at.z * slack >= near[*sample]).count() as f32 / (fine * fine) as f32;
                let alpha = LINE_ALPHA * share * free;
                for (part, line) in rows[(y * width + x) * 4..][..3].iter_mut().zip(LINE.to_array()) {
                    *part = (f32::from(*part) * (1.0 - alpha) + line * 255.0 * alpha + 0.5) as u8;
                }
            }
        }
    }
}
