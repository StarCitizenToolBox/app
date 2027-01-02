//! What can be known about a model before it is drawn: its size, its crumbs and
//! its sharp edges.

use crate::glb::Numbers;
use crate::{Material, Model, Stop};
use glam::{Mat4, Vec3};
use rayon::prelude::*;

/// A mesh with one material at one place.
pub struct Part {
    pub place: Mat4,
    pub positions: Numbers,
    pub normals: Option<Numbers>,
    pub uvs: Option<Numbers>,
    pub indices: Numbers,
    pub material: Option<Material>,
    /// Its number in the file.
    pub skin: Option<usize>,
    pub inner: bool,
}

/// More lines than this are only noise.
const MOST_LINES: usize = 160_000;
/// Two faces that meet flatter than this have no line between them: the cosine.
const FLAT: f32 = 0.72;
/// Loose pieces with fewer triangles are crumbs, and with more never.
const FEW: u32 = 24;
const MANY: u32 = 512;
/// Of the model's radius; smaller pieces are crumbs.
const SMALL: f32 = 0.018;

pub fn packed(normal: Vec3) -> [i8; 4] {
    let [x, y, z] = normal.to_array().map(|part| (part * 127.0).round() as i8);
    [x, y, z, 0]
}

pub fn finish(model: &mut Model, go: impl Fn(f32) -> Result<(), Stop>) -> Result<(), Stop> {
    measure(model);
    let same = welded(&model.positions);
    go(0.4)?;
    sweep(model, &same);
    if model.triangles.is_empty() {
        return Err(Stop::Empty);
    }
    go(0.7)?;
    model.lines = lines(model, &same);
    measure(model);
    go(1.0)
}

/// The same for a model that stays as it is.
pub fn measured(model: &mut Model) -> Result<(), Stop> {
    if model.triangles.is_empty() {
        return Err(Stop::Empty);
    }
    measure(model);
    if model.radius.is_finite() && model.center.is_finite() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("a point of the model is nowhere").into())
    }
}

fn measure(model: &mut Model) {
    let corners =
        model.triangles.par_iter().flat_map_iter(|corners| corners.iter().map(|at| model.positions[*at as usize]));
    let none = || (Vec3::INFINITY, Vec3::NEG_INFINITY);
    let (low, high) = corners
        .fold(none, |(low, high), at| (low.min(at), high.max(at)))
        .reduce(none, |a, b| (a.0.min(b.0), a.1.max(b.1)));
    model.center = (low + high) / 2.0;
    model.radius = ((high - low).length() / 2.0).max(1e-3);
}

/// For each vertex the first at the same place: parts and seams have their own.
fn welded(positions: &[Vec3]) -> Vec<u32> {
    // Zero has two signs.
    let bits = |at: u32| (positions[at as usize] + Vec3::ZERO).to_array().map(f32::to_bits);
    let mut order: Vec<u32> = (0..positions.len() as u32).collect();
    order.par_sort_unstable_by_key(|at| (bits(*at), *at));
    let mut same = vec![0; positions.len()];
    let mut first = 0;
    for (place, at) in order.iter().enumerate() {
        if place == 0 || bits(order[place - 1]) != bits(*at) {
            first = *at;
        }
        same[*at as usize] = first;
    }
    same
}

/// Takes away the small loose pieces.
fn sweep(model: &mut Model, same: &[u32]) {
    if model.triangles.len() < 128 {
        return;
    }
    let mut above: Vec<u32> = (0..same.len() as u32).collect();
    fn top(above: &mut [u32], mut at: u32) -> u32 {
        while above[at as usize] != at {
            above[at as usize] = above[above[at as usize] as usize];
            at = above[at as usize];
        }
        at
    }
    for corners in &model.triangles {
        let [a, b, c] = corners.map(|at| top(&mut above, same[at as usize]));
        let least = a.min(b).min(c);
        // The corners may be one piece already.
        for at in [a, b, c] {
            above[at as usize] = least;
        }
    }
    let mut pieces = vec![(0u32, Vec3::INFINITY, Vec3::NEG_INFINITY); same.len()];
    for corners in &model.triangles {
        let piece = &mut pieces[top(&mut above, same[corners[0] as usize]) as usize];
        piece.0 += 1;
        for at in corners {
            let at = model.positions[*at as usize];
            (piece.1, piece.2) = (piece.1.min(at), piece.2.max(at));
        }
    }
    let least = (model.radius * SMALL).max(0.01);
    let mut stays = model.triangles.iter().map(|corners| {
        let (count, low, high) = pieces[top(&mut above, same[corners[0] as usize]) as usize];
        count >= MANY || count >= FEW && (high - low).length() >= least
    });
    let stays: Vec<bool> = stays.by_ref().collect();
    // All crumbs: then they are the model.
    if !stays.contains(&true) {
        return;
    }
    let (mut of_triangles, mut of_materials) = (stays.iter(), stays.iter());
    model.triangles.retain(|_| of_triangles.next().is_some_and(|stays| *stays));
    model.material.retain(|_| of_materials.next().is_some_and(|stays| *stays));
    model.triangles.shrink_to_fit();
    model.material.shrink_to_fit();
}

/// Where faces meet at an angle, or end.
fn lines(model: &Model, same: &[u32]) -> Vec<[u32; 2]> {
    let face = |triangle: u32| {
        let [a, b, c] = model.triangles[triangle as usize].map(|at| model.positions[at as usize]);
        (b - a).cross(c - a).normalize_or_zero()
    };
    let mut edges: Vec<([u32; 2], u32)> = (model.triangles.par_iter().enumerate())
        .flat_map_iter(|(number, corners)| {
            let [a, b, c] = corners.map(|at| same[at as usize]);
            [[a, b], [b, c], [c, a]].map(|[a, b]| ([a.min(b), a.max(b)], number as u32))
        })
        .collect();
    edges.par_sort_unstable();
    let long = |[a, b]: [u32; 2]| model.positions[a as usize].distance_squared(model.positions[b as usize]);
    let mut lines: Vec<(f32, [u32; 2])> = (edges.par_chunk_by(|a, b| a.0 == b.0))
        .filter_map(|faces| {
            let (ends, first) = faces[0];
            let first = face(first);
            let sharp = faces.len() == 1 || faces[1..].iter().any(|(_, other)| first.dot(face(*other)) < FLAT);
            (sharp && ends[0] != ends[1]).then(|| (long(ends), ends))
        })
        .collect();
    lines.par_sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    lines.truncate(MOST_LINES);
    lines.into_iter().map(|(_, ends)| ends).collect()
}
