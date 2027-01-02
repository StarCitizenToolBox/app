//! The game's 3D models, as GLB.

use super::{Archive, Item, Source};
use anyhow::{Context, Result, anyhow, bail};
use starbreaker_3d::{ExportFormat, ExportKind, ExportOptions, MaterialMode};

/// The textures at a sixteenth: of them only light and dark is seen, faintly.
const TEXTURES: u32 = 4;

impl Archive {
    /// What a model takes in the archive when unpacked. Its shape is in a second
    /// file, whose name has an `m` more; `None` without that, as for helpers that
    /// only mark places.
    pub fn model_size(&self, file: u32) -> Option<u64> {
        let entry = self.entry(file);
        let Some(Item::File(shape)) = self.find(&format!("{}m", entry.name)) else { return None };
        Some(entry.uncompressed_size + self.entry(shape).uncompressed_size)
    }

    /// A `.cga` or `.cgf` with its textures. Takes seconds, on every thread of
    /// the pool it is called in, and several times [`Self::model_size`] in memory.
    pub fn model(&self, file: u32) -> Result<Vec<u8>> {
        let path = &self.entry(file).name;
        let Source::File(reader) = &self.source else { bail!("{path} has no content") };
        // As the Flutter app has it: the hull, with its landing gear out.
        let options = ExportOptions {
            kind: ExportKind::Bundled,
            format: ExportFormat::Glb,
            material_mode: MaterialMode::Textures,
            texture_mip: TEXTURES,
            include_attachments: false,
            include_interior: false,
            include_lights: false,
            include_nodraw: false,
            include_shields: false,
            include_animations: false,
            apply_default_animation_pose: true,
            default_animation_tags: vec!["landing_gear_extend".into()],
            lod_level: 0,
            ..ExportOptions::default()
        };
        starbreaker_3d::api::export_geometry_glb(reader, path, None, &options)
            .map_err(|error| anyhow!("{error}"))
            .with_context(|| format!("reading {path}"))
    }
}
