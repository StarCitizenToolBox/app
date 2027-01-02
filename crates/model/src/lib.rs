//! 3D models: read from GLB, and drawn on the processor, so that every computer
//! can show them, whatever its graphics card. What is hidden of the game's and
//! how it is lit is as in the Flutter app's viewer; others look as they say.

mod draw;
mod glb;
mod shape;
mod skin;
#[cfg(test)]
mod tests;

pub use draw::{Picture, View};

use glam::{Vec2, Vec3};
use rayon::{ThreadPool, ThreadPoolBuilder};
use std::sync::OnceLock;

/// Ready to be drawn.
#[derive(Default)]
pub struct Model {
    positions: Vec<Vec3>,
    normals: Vec<[i8; 4]>,
    uvs: Vec<Vec2>,
    triangles: Vec<[u32; 3]>,
    /// Which each triangle has.
    material: Vec<u16>,
    materials: Vec<Material>,
    textures: Vec<Texture>,
    /// For each material, of a model that isn't the game's; with its pictures.
    skins: Vec<skin::Skin>,
    paints: Vec<skin::Paint>,
    /// Sharp edges, longest first.
    lines: Vec<[u32; 2]>,
    center: Vec3,
    radius: f32,
    /// See [`Model::whole`].
    outline: Vec<Vec3>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Model({} triangles)", self.triangles())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Material {
    color: Vec3,
    alpha: f32,
    /// What is as transparent as this isn't there.
    cutoff: f32,
    texture: Option<u16>,
    /// How much of the texture's light and dark is seen.
    strength: f32,
    /// Its color is that of its texture.
    baked: bool,
}

/// Only how light it is, and its alpha.
#[derive(Debug)]
struct Texture {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 2]>,
    clear: bool,
    /// On the whole.
    color: Vec3,
}

/// What an unfinished model stops for.
#[derive(Debug)]
pub enum Stop {
    Cancelled,
    /// The model would take this many bytes.
    TooLarge(usize),
    /// There is nothing to see.
    Empty,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Stop {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

/// How far a model is: false stops it.
pub type Step<'a> = &'a (dyn Fn(f32) -> bool + Sync);

impl Model {
    /// From a GLB of the game's. Tells `step` how far it is, from 0 to 1, and stops when that
    /// returns false, or when the model would take more than `most` bytes.
    pub fn of_glb(glb: &[u8], most: usize, step: Step) -> Result<Self, Stop> {
        pool().install(|| glb::read(glb, glb::Kind::Game, most, step))
    }

    /// As [`Model::of_glb`], for one somebody made: nothing of it is left out,
    /// and it looks as its materials say.
    pub fn of_own(glb: &[u8], most: usize, step: Step) -> Result<Self, Stop> {
        pool().install(|| glb::read(glb, glb::Kind::Own, most, step))
    }

    /// In memory.
    pub fn bytes(&self) -> usize {
        size_of_val(&*self.positions)
            + size_of_val(&*self.normals)
            + size_of_val(&*self.uvs)
            + size_of_val(&*self.triangles)
            + size_of_val(&*self.material)
            + size_of_val(&*self.lines)
            + self.textures.iter().map(|texture| size_of_val(&*texture.pixels)).sum::<usize>()
            + self.paints.iter().map(skin::Paint::bytes).sum::<usize>()
    }

    pub fn triangles(&self) -> usize {
        self.triangles.len()
    }
}

/// Does something long for a model with the threads that are for models, and no
/// others.
pub fn gently<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    pool().install(work)
}

/// At most half of the processor: the game may be running.
fn pool() -> &'static ThreadPool {
    static POOL: OnceLock<ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let half = std::thread::available_parallelism().map_or(1, |all| (all.get() / 2).max(1));
        let build = ThreadPoolBuilder::new().num_threads(half).thread_name(|number| format!("model-{number}")).build();
        // Without threads of its own it is done where it is asked for.
        #[allow(clippy::expect_used)]
        build.or_else(|_| ThreadPoolBuilder::new().num_threads(1).use_current_thread().build()).expect("a pool of one")
    })
}
