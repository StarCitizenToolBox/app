//! Reading a GLB, as far as the game's models and simple ones of others need it.

use crate::shape::{self, Part};
use crate::skin::{Paint, Skin, Through, for_screen};
use crate::{Material, Model, Step, Stop, Texture};
use anyhow::{Context, Result, anyhow, bail};
use glam::{Mat3, Mat4, Quat, Vec2, Vec3};
use rayon::prelude::*;
use serde_json::Value as Json;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

const JSON: u32 = 0x4E4F_534A;
const BINARY: u32 = 0x004E_4942;
/// A surface is never as dark as nothing.
const DARKEST: Vec3 = Vec3::splat(0.04);
/// Of a material that says nothing.
const GREY: Vec3 = Vec3::new(0.62, 0.68, 0.72);
/// Nodes in nodes: more is a circle.
const DEEPEST: usize = 200;
/// A node may be in many, and those in many others.
const MOST_NODES: usize = 1 << 20;
/// Of pictures of an own model: the longest side, and pixels of all together.
const SIDE: u32 = 4096;
const PIXELS: u64 = 32 << 20;
/// Of an own model: more isn't turned smoothly.
const TRIANGLES: usize = 2_000_000;
/// What a file may ask for, as it changes nothing for who doesn't know it.
const HARMLESS: [&str; 2] = ["KHR_materials_unlit", "KHR_materials_emissive_strength"];

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Game,
    Own,
}

pub fn read(glb: &[u8], kind: Kind, most: usize, step: Step) -> Result<Model, Stop> {
    let go = |share: f32| if step(share) { Ok(()) } else { Err(Stop::Cancelled) };
    go(0.0)?;
    let file = File::open(glb, kind)?;
    let mut parts = file.parts()?;
    if kind == Kind::Game {
        hide(&mut parts);
    }
    go(0.05)?;

    let mut model =
        Model { materials: parts.iter().map(|part| part.material.unwrap_or_default()).collect(), ..Model::default() };
    let all: usize = parts.iter().map(|part| part.indices.count / 3).sum();
    if kind == Kind::Own && all > TRIANGLES {
        return Err(anyhow!("the model has {all} triangles; {TRIANGLES} is the most").into());
    }
    // Told before the memory is taken: 14 bytes for a triangle, 24 for a vertex,
    // of which there are usually fewer than triangles.
    let least = all * size_of::<[u32; 3]>();
    if least > most {
        return Err(Stop::TooLarge(least));
    }
    for (number, part) in parts.iter().enumerate() {
        go(0.05 + 0.45 * number as f32 / parts.len() as f32)?;
        file.add(part, number, &mut model)?;
        if model.bytes() > most {
            return Err(Stop::TooLarge(model.bytes()));
        }
    }
    go(0.5)?;
    if kind == Kind::Own {
        file.skins(&parts, &mut model, most)?;
        go(0.9)?;
        shape::measured(&mut model)?;
        model.outline = model.outline();
        go(1.0)?;
        return Ok(model);
    }
    model.textures = file.textures(&mut model.materials);
    go(0.6)?;
    shape::finish(&mut model, |share| go(0.6 + 0.4 * share))?;
    model.outline = model.outline();
    if model.bytes() > most {
        return Err(Stop::TooLarge(model.bytes()));
    }
    Ok(model)
}

/// What is inside a ship isn't seen from outside, and is left out as in the
/// Flutter app. But of a model that is mostly such parts, they are the model.
fn hide(parts: &mut Vec<Part>) {
    parts.retain(|part| part.material.is_some());
    let count =
        |inner: bool| -> usize { parts.iter().filter(|part| part.inner == inner).map(|part| part.indices.count).sum() };
    if count(true) <= count(false) {
        parts.retain(|part| !part.inner);
    }
}

fn is_inner(name: &str) -> bool {
    name.ends_with("_int")
        || ["internal", "_int_", "pom_int", "pipes_int", "holo_console"].iter().any(|word| name.contains(word))
}

/// How much is seen of the texture of a material with this name.
fn strength(name: &str) -> f32 {
    let plain = ["decal", "sponsor", "nameplate", "rtt", "glass", "mirror", "glow", "damage"];
    if plain.iter().any(|word| name.contains(word)) {
        0.0
    } else if name.starts_with("int_") || name.contains("_alpha") {
        0.04
    } else {
        0.12
    }
}

impl Default for Material {
    fn default() -> Self {
        Self { color: GREY, alpha: 1.0, cutoff: 0.0, texture: None, strength: 0.0, baked: false }
    }
}

struct File<'a> {
    json: Json,
    binary: &'a [u8],
    kind: Kind,
    /// Nodes looked at so far.
    nodes: AtomicUsize,
}

/// Where numbers are in the file.
#[derive(Clone, Copy, Debug)]
pub struct Numbers {
    offset: usize,
    stride: usize,
    pub count: usize,
    kind: u64,
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data.get(at..at.saturating_add(4)).and_then(|bytes| bytes.try_into().ok());
    bytes.map(u32::from_le_bytes).context("the model ends too early")
}

fn number(json: &Json, key: &str) -> Option<usize> {
    json[key].as_u64().and_then(|number| number.try_into().ok())
}

fn floats<const N: usize>(json: &Json) -> Option<[f32; N]> {
    let values = json.as_array().filter(|values| values.len() >= N)?;
    Some(std::array::from_fn(|at| values[at].as_f64().unwrap_or_default() as f32))
}

fn list<'a>(json: &'a Json, key: &str) -> &'a [Json] {
    json[key].as_array().map_or(&[], Vec::as_slice)
}

impl<'a> File<'a> {
    fn open(glb: &'a [u8], kind: Kind) -> Result<Self> {
        if glb.get(..4) != Some(b"glTF") {
            bail!("no GLB");
        }
        let (mut json, mut binary, mut at) = (Json::Null, &[][..], 12);
        while at + 8 <= glb.len() {
            let (length, chunk_kind) = (u32_at(glb, at)? as usize, u32_at(glb, at + 4)?);
            let chunk = glb.get(at + 8..(at + 8).saturating_add(length)).context("the model ends too early")?;
            match chunk_kind {
                JSON => json = serde_json::from_slice(chunk.trim_ascii_end())?,
                BINARY => binary = chunk,
                _ => {}
            }
            at += 8 + length;
        }
        let asked = list(&json, "extensionsRequired").iter().filter_map(Json::as_str);
        if let Some(asked) = asked.filter(|_| kind == Kind::Own).find(|name| !HARMLESS.contains(name)) {
            bail!("the model needs {asked}, which isn't supported");
        }
        Ok(Self { json, binary, kind, nodes: AtomicUsize::new(0) })
    }

    /// `width`: bytes of one, where the file doesn't say how far apart they are.
    fn numbers(&self, accessor: &Json, kind: &str, width: usize) -> Result<Numbers> {
        let accessor =
            accessor.as_u64().and_then(|at| list(&self.json, "accessors").get(at as usize)).context("no numbers")?;
        if accessor["type"] != kind {
            bail!("expected {kind}");
        }
        if !accessor["sparse"].is_null() {
            bail!("sparse numbers aren't supported");
        }
        let whole = kind == "SCALAR";
        let view =
            number(accessor, "bufferView").and_then(|at| list(&self.json, "bufferViews").get(at)).context("no data")?;
        let start = number(view, "byteOffset").unwrap_or(0) + number(accessor, "byteOffset").unwrap_or(0);
        let kind = accessor["componentType"].as_u64().unwrap_or_default();
        let width = match kind {
            5121 if whole => 1,
            5123 if whole => 2,
            5125 if whole => 4,
            5126 if !whole => width,
            _ => bail!("unknown numbers"),
        };
        let stride = number(view, "byteStride").unwrap_or(width).max(1);
        let count = number(accessor, "count").unwrap_or(0);
        // All of them are there: from here on none is looked for in vain.
        let end = count.saturating_sub(1).checked_mul(stride).and_then(|way| way.checked_add(start + width));
        if count > 0 && end.is_none_or(|end| end > self.binary.len()) {
            bail!("the model ends too early");
        }
        Ok(Numbers { offset: start, stride, count, kind })
    }

    fn vector<const N: usize>(&self, numbers: Numbers, at: usize) -> [f32; N] {
        let start = numbers.offset + at * numbers.stride;
        std::array::from_fn(|axis| {
            let bytes = self.binary.get(start + axis * 4..start + axis * 4 + 4).and_then(|bytes| bytes.try_into().ok());
            bytes.map_or(0.0, f32::from_le_bytes)
        })
    }

    fn index(&self, numbers: Numbers, at: usize) -> u32 {
        // The vertices in their order.
        if numbers.kind == 0 {
            return at as u32;
        }
        let data = &self.binary[numbers.offset + at * numbers.stride..];
        match numbers.kind {
            5121 => data[0].into(),
            5123 => u16::from_le_bytes([data[0], data[1]]).into(),
            _ => u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
        }
    }

    fn parts(&self) -> Result<Vec<Part>> {
        let scene = number(&self.json, "scene").unwrap_or(0);
        let scene = list(&self.json, "scenes").get(scene).context("the model has no scene")?;
        let materials: Vec<(Option<Material>, bool)> =
            list(&self.json, "materials").iter().map(|material| self.material(material)).collect();
        let mut parts = Vec::new();
        for node in list(scene, "nodes") {
            self.node(node, Mat4::IDENTITY, &materials, DEEPEST, &mut parts)?;
        }
        Ok(parts)
    }

    fn node(
        &self,
        node: &Json,
        above: Mat4,
        materials: &[(Option<Material>, bool)],
        deeper: usize,
        parts: &mut Vec<Part>,
    ) -> Result<()> {
        let node = node.as_u64().and_then(|at| list(&self.json, "nodes").get(at as usize));
        let (Some(node), Some(deeper)) = (node, deeper.checked_sub(1)) else { return Ok(()) };
        if self.nodes.fetch_add(1, Relaxed) > MOST_NODES || parts.len() > u16::MAX.into() {
            bail!("the model has too many parts");
        }
        let own = match floats::<16>(&node["matrix"]) {
            Some(matrix) => Mat4::from_cols_array(&matrix),
            None => Mat4::from_scale_rotation_translation(
                floats(&node["scale"]).map_or(Vec3::ONE, Vec3::from_array),
                floats(&node["rotation"]).map_or(Quat::IDENTITY, Quat::from_array),
                floats(&node["translation"]).map_or(Vec3::ZERO, Vec3::from_array),
            ),
        };
        let place = above * own;
        let mesh = number(node, "mesh").and_then(|at| list(&self.json, "meshes").get(at));
        for part in mesh.map_or(&[][..], |mesh| list(mesh, "primitives")) {
            let with = &part["attributes"];
            let plain = part["indices"].is_null();
            if with["POSITION"].is_null()
                || plain && self.kind == Kind::Game
                || number(part, "mode").is_some_and(|mode| mode != 4)
            {
                continue;
            }
            let (material, inner) = match number(part, "material") {
                Some(at) => materials.get(at).copied().unwrap_or((Some(Material::default()), false)),
                None => (Some(Material::default()), false),
            };
            let positions = self.numbers(&with["POSITION"], "VEC3", 12)?;
            let indices = if plain {
                Numbers { offset: 0, stride: 0, count: positions.count, kind: 0 }
            } else {
                self.numbers(&part["indices"], "SCALAR", 4)?
            };
            parts.push(Part {
                place,
                positions,
                normals: self.numbers(&with["NORMAL"], "VEC3", 12).ok(),
                uvs: self.numbers(&with["TEXCOORD_0"], "VEC2", 8).ok(),
                indices,
                material,
                skin: number(part, "material"),
                inner,
            });
        }
        for child in list(node, "children") {
            self.node(child, place, materials, deeper, parts)?;
        }
        Ok(())
    }

    /// The pictures of an own model, each once, and for each part what it is like.
    fn skins(&self, parts: &[Part], model: &mut Model, most: usize) -> Result<(), Stop> {
        let materials = list(&self.json, "materials");
        let mut skins: Vec<Skin> = materials.iter().map(|material| self.skin(material)).collect();
        let pictures = |skin: &mut Skin| [&mut skin.paint, &mut skin.bumps, &mut skin.glowing].map(std::mem::take);
        let mut asked: Vec<u16> = skins.clone().iter_mut().flat_map(pictures).flatten().collect();
        asked.sort_unstable();
        asked.dedup();
        let mut all = 0;
        let mut files = Vec::with_capacity(asked.len());
        for image in &asked {
            let data = self.image(*image).context("a picture of the model is not in the file")?;
            let reader = || image::ImageReader::new(Cursor::new(data)).with_guessed_format();
            let size = reader().ok().and_then(|reader| reader.into_dimensions().ok());
            let (width, height) = size.context("a picture of the model is neither PNG nor JPEG")?;
            if width.max(height) > SIDE {
                return Err(anyhow!("a picture of the model is {width} x {height}; {SIDE} is the most").into());
            }
            all += u64::from(width) * u64::from(height);
            files.push(data);
        }
        // Four bytes a pixel, and a third more for the smaller ones.
        let bytes = model.bytes() + all as usize * 16 / 3;
        if all > PIXELS || bytes > most {
            return Err(Stop::TooLarge(bytes));
        }
        let paint = |data: &&[u8]| -> Result<Paint> {
            let image = image::load_from_memory(data).context("a picture of the model is broken")?;
            Ok(Paint::new(&image.into_rgba8()))
        };
        model.paints = files.par_iter().map(paint).collect::<Result<_>>()?;
        for which in skins.iter_mut().flat_map(|skin| [&mut skin.paint, &mut skin.bumps, &mut skin.glowing]) {
            *which = which.and_then(|image| asked.binary_search(&image).ok()).map(|at| at as u16);
        }
        let skin = |part: &Part| part.skin.and_then(|at| skins.get(at)).copied().unwrap_or_default();
        model.skins = parts.iter().map(skin).collect();
        Ok(())
    }

    fn skin(&self, material: &Json) -> Skin {
        let metal = &material["pbrMetallicRoughness"];
        let [r, g, b, alpha] = floats(&metal["baseColorFactor"]).unwrap_or([1.0; 4]);
        let strength = material["extensions"]["KHR_materials_emissive_strength"]["emissiveStrength"].as_f64();
        let glow = floats(&material["emissiveFactor"]).map_or(Vec3::ZERO, Vec3::from_array);
        let through = match material["alphaMode"].as_str() {
            Some("MASK") => Through::Holes(material["alphaCutoff"].as_f64().unwrap_or(0.5) as f32),
            Some("BLEND") => Through::Glass,
            _ => Through::Nowhere,
        };
        Skin {
            color: for_screen(Vec3::new(r, g, b)),
            alpha: alpha.clamp(0.0, 1.0),
            through,
            paint: self.picture(&metal["baseColorTexture"]),
            bumps: self.picture(&material["normalTexture"]),
            bump: material["normalTexture"]["scale"].as_f64().unwrap_or(1.0) as f32,
            glow: for_screen(glow * strength.unwrap_or(1.0) as f32),
            glowing: self.picture(&material["emissiveTexture"]),
        }
    }

    /// Which image a texture shows.
    fn picture(&self, texture: &Json) -> Option<u16> {
        let texture = list(&self.json, "textures").get(number(texture, "index")?)?;
        number(texture, "source")?.try_into().ok()
    }

    fn image(&self, image: u16) -> Option<&'a [u8]> {
        let view = number(list(&self.json, "images").get(usize::from(image))?, "bufferView")?;
        let view = list(&self.json, "bufferViews").get(view)?;
        let start = number(view, "byteOffset").unwrap_or(0);
        self.binary.get(start..start.checked_add(number(view, "byteLength")?)?)
    }

    /// `None` for one that isn't seen; and whether it is of something inside.
    fn material(&self, material: &Json) -> (Option<Material>, bool) {
        if self.kind == Kind::Own {
            return (Some(Material::default()), false);
        }
        let name = material["name"].as_str().unwrap_or_default().to_lowercase();
        let mode = material["alphaMode"].as_str().unwrap_or_default();
        let own = material["alphaCutoff"].as_f64().unwrap_or(0.5) as f32;
        let cutoff = match mode {
            "MASK" => own,
            "BLEND" => 0.05,
            _ => 0.0,
        };
        let metal = &material["pbrMetallicRoughness"];
        let gloss = &material["extensions"]["KHR_materials_pbrSpecularGlossiness"];
        let factor = list(metal, "baseColorFactor");
        let factor = if factor.is_empty() { list(gloss, "diffuseFactor") } else { factor };
        let alpha = factor.get(3).and_then(Json::as_f64).unwrap_or(1.0).clamp(0.0, 1.0) as f32;
        let light = floats::<3>(&material["emissiveFactor"]).filter(|light| light.iter().any(|part| *part > 0.0));
        let color = match (factor.len(), light) {
            (3.., _) => Vec3::from_array(std::array::from_fn(|at| factor[at].as_f64().unwrap_or_default() as f32)),
            (_, Some(light)) => Vec3::from_array(light),
            _ => GREY,
        };
        let seen = alpha > 0.0 && !(mode == "MASK" && alpha <= own) && !(mode == "BLEND" && alpha < 0.75);
        let texture = self.picture(&metal["baseColorTexture"]).or_else(|| self.picture(&gloss["diffuseTexture"]));
        // Painted surfaces have all their layers and tints in the texture, and
        // then a second one for how rough they are.
        let plain = mode != "BLEND" && factor.iter().all(|part| part.as_f64() == Some(1.0));
        let baked = plain && metal["metallicRoughnessTexture"].is_object();
        let color = color.clamp(DARKEST, Vec3::ONE);
        (seen.then(|| Material { color, alpha, cutoff, texture, strength: strength(&name), baked }), is_inner(&name))
    }

    /// Takes the vertices a part has, each once: the parts of a mesh share one
    /// list of millions.
    fn add(&self, part: &Part, number: usize, model: &mut Model) -> Result<()> {
        let material = u16::try_from(number).context("too many parts")?;
        let indices: Vec<u32> =
            (0..part.indices.count).into_par_iter().map(|at| self.index(part.indices, at)).collect();
        let mut used = indices.clone();
        used.par_sort_unstable();
        used.dedup();
        used.truncate(used.partition_point(|vertex| (*vertex as usize) < part.positions.count));
        let first = u32::try_from(model.positions.len() + used.len()).context("too many vertices")? - used.len() as u32;
        let (Some(low), Some(high)) = (used.first().copied(), used.last().copied()) else { return Ok(()) };
        // Where each is now; a table, as they lie close together.
        let mut now = vec![u32::MAX; (high - low) as usize + 1];
        for (at, vertex) in used.iter().enumerate() {
            now[(vertex - low) as usize] = first + at as u32;
        }
        let triangles = indices.as_chunks::<3>().0.iter().filter_map(|corners| {
            let new = corners
                .map(|vertex| vertex.checked_sub(low).and_then(|at| now.get(at as usize)).copied().unwrap_or(u32::MAX));
            // A flat one covers nothing.
            (!new.contains(&u32::MAX) && new[0] != new[1] && new[1] != new[2] && new[2] != new[0]).then_some(new)
        });
        model.triangles.extend(triangles);
        model.material.resize(model.triangles.len(), material);
        let turn = Mat3::from_mat4(part.place);
        let place =
            |vertex: &u32| part.place.transform_point3(Vec3::from_array(self.vector(part.positions, *vertex as usize)));
        model.positions.par_extend(used.par_iter().map(place));
        let normal = |vertex: &u32| {
            let normal = part.normals.filter(|normals| (*vertex as usize) < normals.count);
            let normal = normal.map(|normals| turn * Vec3::from_array(self.vector(normals, *vertex as usize)));
            shape::packed(normal.unwrap_or_default().normalize_or_zero())
        };
        model.normals.par_extend(used.par_iter().map(normal));
        let uv = |vertex: &u32| {
            let uvs = part.uvs.filter(|uvs| (*vertex as usize) < uvs.count);
            uvs.map_or(Vec2::ZERO, |uvs| Vec2::from_array(self.vector(uvs, *vertex as usize)))
        };
        model.uvs.par_extend(used.par_iter().map(uv));
        Ok(())
    }

    /// Those that are used; one that is broken is none.
    fn textures(&self, materials: &mut [Material]) -> Vec<Texture> {
        let mut asked: Vec<u16> = materials.iter().filter_map(|material| material.texture).collect();
        asked.sort_unstable();
        asked.dedup();
        let made: Vec<(u16, Texture)> = asked
            .into_par_iter()
            .filter_map(|image| {
                let data = self.image(image)?;
                Some((image, texture(&image::load_from_memory(data).ok()?.into_rgba8())))
            })
            .collect();
        let places: HashMap<u16, u16> = made.iter().enumerate().map(|(at, (image, _))| (*image, at as u16)).collect();
        for material in materials {
            material.texture = material.texture.and_then(|image| places.get(&image).copied());
            if let Some(at) = material.texture.filter(|_| material.baked) {
                material.color = made[usize::from(at)].1.color.clamp(DARKEST, Vec3::ONE);
            }
        }
        made.into_iter().map(|(_, texture)| texture).collect()
    }
}

fn texture(image: &image::RgbaImage) -> Texture {
    let linear: [f32; 256] = std::array::from_fn(|value| {
        let value = value as f32 / 255.0;
        if value <= 0.04045 { value / 12.92 } else { ((value + 0.055) / 1.055).powf(2.4) }
    });
    let sum = image.pixels().fold(Vec3::ZERO, |sum, image::Rgba([r, g, b, _])| {
        sum + Vec3::from_array([r, g, b].map(|value| linear[usize::from(*value)]))
    });
    let color = sum / (image.width() * image.height()).max(1) as f32;
    let pixels: Vec<[u8; 2]> = (image.pixels())
        .map(|image::Rgba([r, g, b, a])| {
            let light = [(0.2126, r), (0.7152, g), (0.0722, b)]
                .iter()
                .map(|(part, value)| part * linear[**value as usize])
                .sum::<f32>();
            [(light * 255.0).round() as u8, *a]
        })
        .collect();
    let clear = pixels.iter().any(|[_, alpha]| *alpha < 255);
    Texture { width: image.width(), height: image.height(), pixels, clear, color }
}
