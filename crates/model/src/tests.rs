#![allow(clippy::unwrap_used)]

use super::*;
use serde_json::{Value as Json, json};
use std::io::Cursor;

const SMALL: Picture = Picture { width: 120, height: 80, smooth: true, background: [10, 20, 30] };

/// Boxes, each two metres wide, side by side: a name of their material and how
/// far to the right they are.
fn boxes(all: &[(&str, f32)]) -> Vec<u8> {
    let corner = |at: usize| [at & 1, at >> 1 & 1, at >> 2 & 1].map(|side| side as f32 * 2.0 - 1.0);
    let sides = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]];
    let indices: Vec<u16> = sides.iter().flat_map(|[a, b, c, d]| [*a, *b, *c, *a, *c, *d]).collect();
    let mut binary: Vec<u8> = (0..8).flat_map(corner).flat_map(f32::to_le_bytes).collect();
    binary.extend(indices.iter().flat_map(|index| index.to_le_bytes()));
    let nodes: Vec<Json> = all
        .iter()
        .enumerate()
        .map(|(mesh, (_, right))| json!({ "mesh": mesh, "translation": [right, 0, 0] }))
        .collect();
    let part = |(material, _)| json!({ "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1, "material": material }] });
    let json = json!({
        "scenes": [{ "nodes": (0..all.len()).collect::<Vec<_>>() }],
        "nodes": nodes,
        "meshes": all.iter().enumerate().map(part).collect::<Vec<_>>(),
        "materials": all.iter().map(|(name, _)| json!({ "name": name })).collect::<Vec<_>>(),
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 8, "type": "VEC3" },
            { "bufferView": 1, "componentType": 5123, "count": 36, "type": "SCALAR" },
        ],
        "bufferViews": [{ "byteLength": 96 }, { "byteOffset": 96, "byteLength": 72 }],
    });
    glb(&json, &binary)
}

fn glb(json: &Json, binary: &[u8]) -> Vec<u8> {
    let mut json = json.to_string().into_bytes();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut file = b"glTF\x02\0\0\0\0\0\0\0".to_vec();
    for (kind, chunk) in [(b"JSON", &*json), (b"BIN\0", binary)] {
        file.extend((chunk.len() as u32).to_le_bytes());
        file.extend(kind);
        file.extend(chunk);
    }
    file
}

fn model(glb: &[u8]) -> Result<Model, Stop> {
    Model::of_glb(glb, 1 << 20, &|_| true)
}

fn drawn(model: &Model, view: &View, picture: &Picture) -> Vec<u8> {
    let mut out = Vec::new();
    model.draw(view, picture, &mut out);
    assert_eq!(out.len(), (picture.width * picture.height * 4) as usize);
    out
}

fn pixel(out: &[u8], picture: &Picture, x: u32, y: u32) -> [u8; 4] {
    out[((y * picture.width + x) * 4) as usize..][..4].try_into().unwrap()
}

#[test]
fn a_box_is_in_the_middle_and_nothing_around_it() {
    let model = model(&boxes(&[("hull", 5.0)])).unwrap();
    assert_eq!((model.triangles(), model.positions.len()), (12, 8));
    // Its edges, but not what divides each side in two.
    assert_eq!(model.lines.len(), 12);
    assert!(model.center.abs_diff_eq(Vec3::new(5.0, 0.0, 0.0), 1e-5) && (model.radius - 3f32.sqrt()).abs() < 1e-5);
    for smooth in [true, false] {
        let picture = Picture { smooth, ..SMALL };
        let out = drawn(&model, &View::default(), &picture);
        assert_eq!(pixel(&out, &picture, 2, 2), [10, 20, 30, 255]);
        assert_ne!(pixel(&out, &picture, 60, 40)[..3], [10, 20, 30]);
        // The same each time, however the work is divided.
        assert!(out == drawn(&model, &View::default(), &picture));
    }
}

#[test]
fn what_is_nearer_hides_what_is_behind() {
    let mut glb = boxes(&[("near", 3.0), ("far", -3.0)]);
    // The names say nothing of the colour: give the far one its own.
    let text = String::from_utf8_lossy(&glb).into_owned();
    assert!(text.contains(r#"{"name":"far"}"#));
    let json: Json = {
        let length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        serde_json::from_slice(&glb[20..20 + length]).unwrap()
    };
    let binary = glb.split_off(glb.len() - 168);
    let mut json = json;
    json["materials"][1]["pbrMetallicRoughness"] = json!({ "baseColorFactor": [1, 0, 0, 1] });
    let model = model(&self::glb(&json, &binary)).unwrap();
    let red = |yaw: f32| {
        let [r, _, b, _] = pixel(&drawn(&model, &View { yaw, pitch: 0.0, ..View::default() }, &SMALL), &SMALL, 60, 38);
        r > b.saturating_add(40)
    };
    assert!(!red(0.0) && red(std::f32::consts::PI));
}

#[test]
fn the_inside_is_hidden_unless_it_is_all_there_is() {
    let count = |names: &[(&str, f32)]| model(&boxes(names)).unwrap().triangles();
    assert_eq!(count(&[("Hull_Ext", 0.0), ("ANVL_Internal_wall", 9.0)]), 12);
    // As in the rooms of the Liberator, whose every part is called so.
    assert_eq!(count(&[("anvl_int_master", 0.0)]), 12);
    assert_eq!(count(&[("anvl_int_master", 0.0), ("pipes_int", 9.0), ("sign", 18.0)]), 36);
}

#[test]
fn stops_when_asked_to_and_when_it_is_too_large() {
    let glb = boxes(&[("hull", 0.0), ("hull", 5.0)]);
    assert!(matches!(Model::of_glb(&glb, 1 << 20, &|share| share < 0.3), Err(Stop::Cancelled)));
    assert!(matches!(Model::of_glb(&glb, 100, &|_| true), Err(Stop::TooLarge(288))));
    let told = std::sync::Mutex::new(vec![]);
    Model::of_glb(&glb, 1 << 20, &|share| {
        told.lock().unwrap().push(share);
        true
    })
    .unwrap();
    let told = told.into_inner().unwrap();
    assert!(told.is_sorted() && told.first() == Some(&0.0) && told.last() == Some(&1.0), "{told:?}");
}

#[test]
fn a_broken_file_is_an_error_and_no_more() {
    let whole = boxes(&[("hull", 0.0)]);
    for length in 0..whole.len() {
        assert!(model(&whole[..length]).is_err(), "{length}");
    }
    // Any byte may be wrong: what comes of it is a model or an error.
    for at in 0..whole.len() {
        for value in [0, 9, b'9', 255] {
            let mut broken = whole.clone();
            broken[at] = value;
            if let Ok(model) = model(&broken) {
                let tiny = Picture { width: 9, height: 7, ..SMALL };
                drawn(&model, &View::default(), &tiny);
            }
        }
    }
    let circle = json!({
        "scenes": [{ "nodes": [0] }], "nodes": [{ "children": [1] }, { "children": [0] }],
    });
    assert!(model(&glb(&circle, &[])).is_err());
}

#[test]
fn every_place_to_look_from_is_fine() {
    let model = model(&boxes(&[("hull", 0.0), ("hull", 2.5)])).unwrap();
    let mut view = View::default();
    for step in 0..200 {
        view.turn(0.4, if step % 20 < 10 { 0.3 } else { -0.3 });
        view.zoom(if step < 100 { 0.9 } else { 1.1 });
        view.pan(Vec2::new(0.1, -0.05));
        for smooth in [true, false] {
            // Also one that has no even number of bands, or no width.
            for (width, height) in [(33, 17), (1, 1), (0, 40)] {
                drawn(&model, &view, &Picture { width, height, smooth, background: [0; 3] });
            }
        }
    }
    assert!(view.distance >= 0.05 && view.pitch.abs() <= 1.5 && view.shift.length() <= 1.501);
}

#[test]
fn inside_a_wall_the_rest_of_it_is_seen() {
    let model = model(&boxes(&[("hull", 0.0)])).unwrap();
    // The eye is in the box, whose sides are partly behind it.
    let inside = View { distance: 0.1, pitch: 0.0, ..View::default() };
    let out = drawn(&model, &inside, &SMALL);
    assert!(out.as_chunks::<4>().0.iter().all(|pixel| pixel[..3] != [10, 20, 30]));
}

#[test]
fn a_dragged_point_stays_below_the_pointer() {
    let model = model(&boxes(&[("hull", 0.0)])).unwrap();
    let picture = Picture { width: 200, height: 200, smooth: false, background: [0; 3] };
    let middle = |view: &View| {
        let out = drawn(&model, view, &picture);
        let on = (0..200 * 200).filter(|at| out[at * 4] != 0).map(|at| Vec2::new((at % 200) as f32, (at / 200) as f32));
        on.clone().sum::<Vec2>() / on.count() as f32
    };
    // From far away, where what is nearer moves no further.
    let mut view = View { pitch: 0.0, distance: 20.0, ..View::default() };
    let before = middle(&view);
    view.pan(Vec2::new(0.04, 0.06));
    let way = middle(&view) - before;
    assert!((way - Vec2::new(8.0, 12.0)).length() < 1.0, "{way}");
}

#[test]
fn at_the_start_all_of_it_is_seen_as_large_as_it_can_be() {
    for boxes_of in [&[("hull", 0.0)][..], &[("hull", 0.0), ("hull", 12.0), ("hull", 40.0)]] {
        let model = model(&boxes(boxes_of)).unwrap();
        for (width, height) in [(400, 300), (200, 400), (600, 150)] {
            let picture = Picture { width, height, smooth: false, background: [0; 3] };
            let out = drawn(&model, &model.whole(width, height), &picture);
            let on = |x: u32, y: u32| pixel(&out, &picture, x, y)[..3] != [0; 3];
            let share = |from: Option<u32>, to: Option<u32>, of: u32| {
                [from.unwrap() as f32, (of - 1 - to.unwrap()) as f32].map(|free| free / of as f32)
            };
            let column = |x: &u32| (0..height).any(|y| on(*x, y));
            let row = |y: &u32| (0..width).any(|x| on(x, *y));
            let across = share((0..width).find(column), (0..width).rev().find(column), width);
            let down = share((0..height).find(row), (0..height).rev().find(row), height);
            let free = across.into_iter().chain(down).collect::<Vec<_>>();
            // Nowhere less than the margin, and where it is largest no more.
            assert!(free.iter().all(|free| *free > 0.065), "{width}x{height} {free:?}");
            let tight = |[one, other]: [f32; 2]| (one - 0.08).abs() < 0.02 && (other - 0.08).abs() < 0.02;
            assert!(tight(across) || tight(down), "{width}x{height} {free:?}");
        }
    }
}

#[test]
fn nothing_to_see_is_no_error() {
    let empty = json!({ "scenes": [{ "nodes": [0] }], "nodes": [{}] });
    assert!(matches!(model(&glb(&empty, &[])), Err(Stop::Empty)));
}

/// A square that faces the eye at yaw 0, whose picture is `paint`.
fn sheet(paint: &image::RgbaImage, material: Json, more: Json) -> Vec<u8> {
    let corners: [[f32; 5]; 4] = [
        [0.0, 1.0, 1.0, 0.0, 0.0],
        [0.0, 1.0, -1.0, 1.0, 0.0],
        [0.0, -1.0, -1.0, 1.0, 1.0],
        [0.0, -1.0, 1.0, 0.0, 1.0],
    ];
    // Without indices: three corners after another.
    let all = [0, 1, 2, 0, 2, 3].map(|at| corners[at]);
    let mut binary: Vec<u8> = all.iter().flatten().flat_map(|number| number.to_le_bytes()).collect();
    let mut picture = Cursor::new(Vec::new());
    paint.write_to(&mut picture, image::ImageFormat::Png).unwrap();
    let picture = picture.into_inner();
    binary.extend(&picture);
    let mut json = json!({
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0, "TEXCOORD_0": 1 }, "material": 0 }] }],
        "materials": [material],
        "textures": [{ "source": 0 }],
        "images": [{ "bufferView": 1, "mimeType": "image/png" }],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 6, "type": "VEC3" },
            { "bufferView": 0, "byteOffset": 12, "componentType": 5126, "count": 6, "type": "VEC2" },
        ],
        "bufferViews": [{ "byteLength": 120, "byteStride": 20 }, { "byteOffset": 120, "byteLength": picture.len() }],
    });
    json.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    glb(&json, &binary)
}

fn own(glb: &[u8]) -> Result<Model, Stop> {
    Model::of_own(glb, 8 << 20, &|_| true)
}

fn seen(model: &Model) -> Vec<u8> {
    drawn(model, &View { yaw: 0.0, pitch: 0.0, ..View::default() }, &SMALL)
}

/// Left half red, right half green and as solid as `alpha`.
fn halves(alpha: u8) -> image::RgbaImage {
    image::RgbaImage::from_fn(64, 64, |x, _| image::Rgba(if x < 32 { [220, 0, 0, 255] } else { [0, 220, 0, alpha] }))
}

#[test]
fn an_own_model_looks_as_its_file_says() {
    let painted = json!({ "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } } });
    let model = own(&sheet(&halves(0), painted.clone(), json!({}))).unwrap();
    assert_eq!((model.triangles(), model.lines.len()), (2, 0));
    let out = seen(&model);
    let [left, right] = [50, 70].map(|x| pixel(&out, &SMALL, x, 40));
    assert!(left[0] > 100 && left[1] < 60 && right[1] > 100 && right[0] < 60, "{left:?} {right:?}");

    let with = |mode: &str, alpha: u8| {
        let mut material = painted.clone();
        material["alphaMode"] = mode.into();
        let out = seen(&own(&sheet(&halves(alpha), material, json!({}))).unwrap());
        let near = (64..72).flat_map(|x| (36..44).map(move |y| (x, y)));
        near.map(|(x, y)| f32::from(pixel(&out, &SMALL, x, y)[1])).sum::<f32>() / 64.0
    };
    let whole = with("OPAQUE", 255);
    assert_eq!(with("MASK", 100), 20.0);
    assert_eq!(with("MASK", 200), whole);
    let half = with("BLEND", 128);
    assert!((half - f32::midpoint(20.0, whole)).abs() < 12.0, "{half} of {whole}");

    let light = json!({ "pbrMetallicRoughness": { "baseColorFactor": [0, 0, 0, 1] }, "emissiveFactor": [0, 0, 1] });
    let out = seen(&own(&sheet(&halves(0), light, json!({}))).unwrap());
    assert!(pixel(&out, &SMALL, 60, 40)[2] == 255);
}

#[test]
fn bumps_turn_the_light() {
    let tilted = |up: u8| {
        let paint = image::RgbaImage::from_pixel(4, 4, image::Rgba([128, up, 180, 255]));
        let material = json!({ "normalTexture": { "index": 0 } });
        u32::from(pixel(&seen(&own(&sheet(&paint, material, json!({}))).unwrap()), &SMALL, 60, 40)[1])
    };
    // The light comes from above.
    assert!(tilted(220) > tilted(128) && tilted(128) != tilted(30), "{} {} {}", tilted(220), tilted(128), tilted(30));
}

#[test]
fn what_an_own_model_may_not_have_is_told() {
    let why = |glb: &[u8]| match own(glb) {
        Err(Stop::Failed(error)) => error.to_string(),
        other => format!("{other:?}"),
    };
    let painted = json!({ "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } } });
    let small = halves(0);
    let draco = json!({ "extensionsRequired": ["KHR_draco_mesh_compression"] });
    assert!(why(&sheet(&small, painted.clone(), draco)).contains("needs KHR_draco"));
    let wide = image::RgbaImage::new(5000, 1);
    assert!(why(&sheet(&wide, painted.clone(), json!({}))).contains("5000 x 1"));
    let large = sheet(&image::RgbaImage::new(2000, 2000), painted.clone(), json!({}));
    assert!(matches!(own(&large), Err(Stop::TooLarge(_))));
    let lost = json!({ "images": [{ "uri": "https://example.org/a.png" }] });
    assert!(why(&sheet(&small, painted, lost)).contains("not in the file"));
    // One point, used for more triangles than are turned smoothly.
    let crowd = json!({
        "scenes": [{ "nodes": [0] }], "nodes": [{ "mesh": 0 }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 }, "indices": 1 }] }],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 1, "type": "VEC3" },
            { "bufferView": 1, "componentType": 5121, "count": 6_000_003, "type": "SCALAR" },
        ],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": 12 },
            { "buffer": 0, "byteOffset": 12, "byteLength": 6_000_003 },
        ],
        "buffers": [{ "byteLength": 6_000_015 }],
    });
    assert!(why(&glb(&crowd, &vec![0; 6_000_015])).contains("2000001 triangles"));
    // Each twice in the one before it: more than there is time for.
    let nodes: Vec<Json> = (1..=100).map(|next| json!({ "children": [next, next] })).collect();
    let many = json!({ "scenes": [{ "nodes": [0] }], "nodes": nodes });
    assert!(why(&glb(&many, &[])).contains("too many parts"));
}

#[test]
fn a_broken_own_file_is_an_error_and_no_more() {
    let material = json!({
        "pbrMetallicRoughness": { "baseColorTexture": { "index": 0 } }, "alphaMode": "BLEND",
        "normalTexture": { "index": 0 }, "emissiveTexture": { "index": 0 }, "emissiveFactor": [1, 1, 1],
    });
    let whole = sheet(&halves(90), material, json!({}));
    for at in 0..whole.len() {
        assert!(own(&whole[..at]).is_err(), "{at}");
        for value in [0, b'9', 255] {
            let mut broken = whole.clone();
            broken[at] = value;
            if let Ok(model) = own(&broken) {
                drawn(&model, &View::default(), &Picture { width: 9, height: 7, ..SMALL });
            }
        }
    }
}

#[test]
fn a_painted_surface_has_the_color_of_its_texture() {
    let mut picture = Vec::new();
    let dark = image::RgbaImage::from_pixel(2, 2, image::Rgba([188, 0, 0, 255]));
    dark.write_to(&mut std::io::Cursor::new(&mut picture), image::ImageFormat::Png).unwrap();
    let glb = boxes(&[("hull", 0.0)]);
    let length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let mut json: Json = serde_json::from_slice(&glb[20..20 + length]).unwrap();
    let mut binary = glb[glb.len() - 168..].to_vec();
    binary.extend(&picture);
    json["bufferViews"].as_array_mut().unwrap().push(json!({ "byteOffset": 168, "byteLength": picture.len() }));
    json["images"] = json!([{ "bufferView": 2 }]);
    json["textures"] = json!([{ "source": 0 }]);
    let mut color = |metal: Json| {
        json["materials"][0]["pbrMetallicRoughness"] = metal;
        model(&self::glb(&json, &binary)).unwrap().materials[0].color
    };
    let texture = json!({ "index": 0 });
    let painted = color(json!({ "baseColorTexture": texture, "metallicRoughnessTexture": texture }));
    assert!(painted.abs_diff_eq(Vec3::new(0.503, 0.04, 0.04), 0.01), "{painted}");
    // Its own color counts where it has one, or where nothing was painted.
    let own = json!({ "baseColorFactor": [0.2, 0.3, 0.4, 1], "baseColorTexture": texture, "metallicRoughnessTexture": texture });
    assert!(color(own).abs_diff_eq(Vec3::new(0.2, 0.3, 0.4), 1e-5));
    let white = json!({ "baseColorFactor": [1, 1, 1, 1], "baseColorTexture": texture });
    assert_eq!(color(white), Vec3::ONE);
}
