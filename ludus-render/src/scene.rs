//! Two passes a frame. The sun's view of every placement fills a shadow map;
//! then every placement is drawn once from the eye, indexed and
//! depth-tested, lit by the environment and the sun, writing its colour and
//! which placement each pixel sees.

use std::collections::HashMap;
use std::sync::Arc;

use fresco_3d::{Geometry, PhysicalCameraParams, Snapshot, SunParams, Texture};

use crate::device::{
    Blend, BufferId, BufferUse, Device, Draw, Error, Pass, PipelineDesc, PipelineId, Readback, Result,
    TargetId, JOINT_BYTES, ROW_BYTES, TextureId,
};
use crate::quality::{QualityBias, QualityController, QualityDecision, TargetBudget};

/// The renderer's SPIR-V, from `shaders/build.sh`.
pub struct Shaders<'a> {
    pub scene_vertex: &'a [u32],
    pub scene_fragment: &'a [u32],
    pub shadow_vertex: &'a [u32],
    /// The same three stages for a batch, each instance placed by its row
    /// (`shaders/build.sh` builds them from the same sources).
    pub scene_rows_vertex: &'a [u32],
    pub scene_rows_fragment: &'a [u32],
    pub shadow_rows_vertex: &'a [u32],
    /// The two vertex stages for a skinned mesh, each vertex moved by its
    /// joints; its fragment stage is the scene's own.
    pub scene_skin_vertex: &'a [u32],
    pub shadow_skin_vertex: &'a [u32],
    /// A particle's two stages, and the two of the pass that shows a frame
    /// particles were blended into.
    pub particle_vertex: &'a [u32],
    pub particle_fragment: &'a [u32],
    pub show_vertex: &'a [u32],
    pub show_fragment: &'a [u32],
    /// The scene's fragment stage for a material with a finish, alone
    /// (also under a skin) and for a batch.
    pub scene_finish_fragment: &'a [u32],
    pub scene_finish_rows_fragment: &'a [u32],
    /// The finish stages for a finish that names no texture.
    pub scene_finish_bare_fragment: &'a [u32],
    pub scene_finish_bare_rows_fragment: &'a [u32],
    /// The stages of a finish whose alpha is read: the finish fragment
    /// stage of a cut-out, alone and for a batch; of a blended finish,
    /// alone and for a batch; of a blended finish that names no texture,
    /// alone and for a batch; then a cut-out's shadow: its vertex stage
    /// alone, for a batch and under a skin, and its fragment stage.
    pub alpha: [&'a [u32]; 10],
    /// Fragment stage for a cut-out finish during a depth-only pre-pass
    /// (`depth.cut.frag.spv`).
    pub depth_cut_fragment: &'a [u32],
}

/// The stages as `shaders/build.sh` leaves them in a directory.
pub struct ShaderFiles([Vec<u32>; 27]);

impl ShaderFiles {
    /// Read them from `dir`; a missing or misshapen file is an error that
    /// names it.
    pub fn read(dir: &std::path::Path) -> std::io::Result<Self> {
        Self::with_scene_of(dir, dir)
    }

    /// The same, but the scene's own fragment stages from `scene`.
    fn with_scene_of(dir: &std::path::Path, scene: &std::path::Path) -> std::io::Result<Self> {
        let names = [
            "scene.vert.spv",
            "scene.frag.spv",
            "shadow.vert.spv",
            "scene.rows.vert.spv",
            "scene.rows.frag.spv",
            "shadow.rows.vert.spv",
            "scene.skin.vert.spv",
            "shadow.skin.vert.spv",
            "particle.vert.spv",
            "particle.frag.spv",
            "show.vert.spv",
            "show.frag.spv",
            "scene.finish.frag.spv",
            "scene.finish.rows.frag.spv",
            "scene.finish.bare.frag.spv",
            "scene.finish.bare.rows.frag.spv",
            "scene.finish.cut.frag.spv",
            "scene.finish.cut.rows.frag.spv",
            "scene.finish.sheer.frag.spv",
            "scene.finish.sheer.rows.frag.spv",
            "scene.finish.bare.sheer.frag.spv",
            "scene.finish.bare.sheer.rows.frag.spv",
            "shadow.cut.vert.spv",
            "shadow.cut.rows.vert.spv",
            "shadow.cut.skin.vert.spv",
            "cut.frag.spv",
            "depth.cut.frag.spv",
        ];
        let mut words: [Vec<u32>; 27] = Default::default();
        for (name, out) in names.iter().zip(&mut words) {
            let of_scene = name.starts_with("scene.") && name.ends_with(".frag.spv");
            let path = if of_scene { scene } else { dir }.join(name);
            let bytes = std::fs::read(&path)
                .map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
            if bytes.is_empty() || bytes.len() % 4 != 0 || bytes.len() > 1 << 20 {
                return Err(std::io::Error::other(format!("{}: not SPIR-V", path.display())));
            }
            *out = bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        }
        Ok(Self(words))
    }

    pub fn shaders(&self) -> Shaders<'_> {
        let [scene_vertex, scene_fragment, shadow_vertex, scene_rows_vertex, scene_rows_fragment, shadow_rows_vertex, scene_skin_vertex, shadow_skin_vertex, particle_vertex, particle_fragment, show_vertex, show_fragment, scene_finish_fragment, scene_finish_rows_fragment, scene_finish_bare_fragment, scene_finish_bare_rows_fragment, a0, a1, a2, a3, a4, a5, a6, a7, a8, a9, depth_cut_fragment] =
            &self.0;
        Shaders {
            scene_vertex,
            scene_fragment,
            shadow_vertex,
            scene_rows_vertex,
            scene_rows_fragment,
            shadow_rows_vertex,
            scene_skin_vertex,
            shadow_skin_vertex,
            particle_vertex,
            particle_fragment,
            show_vertex,
            show_fragment,
            scene_finish_fragment,
            scene_finish_rows_fragment,
            scene_finish_bare_fragment,
            scene_finish_bare_rows_fragment,
            alpha: [a0, a1, a2, a3, a4, a5, a6, a7, a8, a9],
            depth_cut_fragment,
        }
    }
}

/// How a finish's alpha has its placement drawn.
#[derive(Clone, Copy, PartialEq)]
enum How {
    /// All there: its alpha is not read.
    Solid,
    /// Absent where its alpha times its texture's is under the cutoff:
    /// the two numbers.
    Cut([f32; 2]),
    /// Its colour joins what is behind it; it casts no shadow.
    Sheer,
    /// A cut-out with no texture whose alpha is under its cutoff: all of
    /// it is absent.
    Absent,
}

/// Clip-space depth of everything: with `w` the distance in image-plane
/// units, depth is `NEAR / w`, one at the near plane and zero at infinity.
const NEAR: f64 = 1e-3;
/// A vertex: three floats of position, two of texture coordinate, then
/// three of the mesh's normal (zeros for a mesh that gives none).
const VERTEX_STRIDE: u32 = 32;
/// Where in a vertex its normal is.
const NORMAL_OFFSET: u32 = 20;
/// A vertex of a mesh with a skin: the same, then four joint numbers and
/// four weights, a byte each.
const SKINNED_STRIDE: u32 = 40;
/// mat4, three rows, a reflectance and an id: see `shaders/scene.vert`.
const DRAW_CONSTANTS: u32 = 128;
/// The mat4 alone: see `shaders/shadow.vert`.
const SHADOW_CONSTANTS: u32 = 64;
/// Texels in a cell's row of the lights' texture: one byte of count, then
/// up to `MAX_CELL_LIGHTS` numbers of a byte each, four bytes a texel.
const CELL_TEXELS: u32 = 1 + fresco_3d::MAX_CELL_LIGHTS as u32 / 4;
// `scene.frag` reads at most 32 numbers of a cell from rows of nine
// texels, and a light's number is one byte.
const _: () = assert!(fresco_3d::MAX_CELL_LIGHTS <= 32 && CELL_TEXELS == 9 && fresco_3d::MAX_LIGHTS <= 256);
/// A cut-out's shadow draw: the same, then how much of the surface is
/// there, its cutoff and two zeros.
const CUT_SHADOW_CONSTANTS: u32 = SHADOW_CONSTANTS + 16;
/// A particle draw's constants: see `Draw` in `shaders/particle.vert`.
/// Surface stages a renderer keeps a pipeline for.
const MAX_STAGE_PIPELINES: usize = 64;
const PARTICLE_CONSTANTS: u32 = 80;

/// How a scene's texture is held on the device.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Reading {
    /// The image alone, read as colour: what a plain material samples.
    Colour,
    /// The image and its smaller levels, read as colour or, `plain`, as
    /// numbers: what a finish samples.
    Levels { plain: bool },
}

/// What drawing particles needs of the device, made when a scene first
/// has an emitter: a device that cannot blend still draws every scene
/// without one.
struct Sprays {
    add: PipelineId,
    over: PipelineId,
    /// `None` on a device that cannot sample its colour target: frames
    /// with particles can then be read back for a check and not shown.
    show: Option<PipelineId>,
    /// A square of side one facing +z, and one triangle over the screen.
    square: (BufferId, BufferId),
    screen: (BufferId, BufferId),
}
/// How many shadow texels to step along the normal before the lookup, and
/// how many texels nearer the sun a texel may be without casting a shadow.
const SHADOW_BIAS_TEXELS: f64 = 1.5;

pub struct Frame {
    /// Rows top to bottom. Where nothing is drawn, the environment. Empty
    /// when the renderer reads back only what is shown.
    pub colour: Vec<[f32; 4]>,
    /// For each pixel, the placement seen (small-mesh surfaces in snapshot
    /// order, then geometry placements) and the distance to it from the eye.
    /// Empty when the renderer reads back only what is shown.
    pub visibility: Vec<Option<(u32, f32)>>,
    /// The frame as it is shown (`Device::read_shown`). Empty unless the
    /// renderer reads back only that.
    pub shown: Vec<u8>,
    /// Vertex, index and texel bytes sent to the device for this frame. A
    /// frame that only moves things sends none for what it already holds.
    pub uploaded_bytes: u64,
    /// Lights this frame's picture lacks: for each cell of the view with
    /// more than `fresco_3d::MAX_CELL_LIGHTS`, those past its strongest.
    pub lights_left_out: u64,
    /// Blended objects this frame's picture lacks, as beyond
    /// `fresco_3d::MAX_BLENDED`.
    pub blended_left_out: u64,
}

/// The cells' lights on the device, and what they were sorted from.
struct Cells {
    texture: TextureId,
    texels: Vec<u8>,
    /// The camera and the lights these cells are of: a frame with both
    /// unchanged is drawn with them unsorted again.
    camera: [u32; 15],
    lights: Vec<fresco_3d::LightParams>,
}

/// A camera's numbers by their bits, to tell one view from the next.
fn camera_bits(camera: &fresco_3d::PhysicalCameraParams) -> [u32; 15] {
    let parts = [camera.origin, camera.lower_left, camera.horizontal, camera.vertical];
    let mut out = [0; 15];
    for (slot, x) in out.iter_mut().zip(parts.iter().flatten()) {
        *slot = x.to_bits();
    }
    out
}

/// A batch's rows, or a pose's joints, on the device.
struct HeldRows {
    buffer: BufferId,
    /// What the buffer holds.
    bytes: Vec<u8>,
    /// Changes whenever the buffer's contents do: rows and joints are what
    /// a device rewrites, so what was drawn from them is known by this.
    version: u64,
    frame: u64,
}

/// One draw of the scene: a placement, or a batch's rows together.
struct Unit {
    /// Its first placement, counted from zero.
    first: usize,
    /// The rows of a batch: buffer, how many, and their version.
    rows: Option<(BufferId, u32, u64)>,
    /// The joints of a skinned model: buffer and their version.
    joints: Option<(BufferId, u64)>,
}

/// Everything one draw of a shadow pass read: its buffers, index count,
/// constants, texture and pipeline, and for a batch or a skinned model
/// its rows or joints with their version.
type ShadowRead = (
    BufferId,
    BufferId,
    u32,
    Vec<u8>,
    Option<TextureId>,
    Option<PipelineId>,
    Option<(BufferId, u32, u64)>,
    Option<(BufferId, u64)>,
);

struct Held {
    /// Keeps the address that keys this entry from being reused.
    _geometry: Arc<Geometry>,
    vertices: BufferId,
    indices: BufferId,
    index_count: u32,
    /// The least and greatest corner of its positions, in mesh space.
    bounds: [[f32; 3]; 2],
    frame: u64,
}

pub struct Renderer<D: Device> {
    device: D,
    pipeline: PipelineId,
    shadow_pipeline: PipelineId,
    rows_pipeline: PipelineId,
    shadow_rows_pipeline: PipelineId,
    skin_pipeline: PipelineId,
    shadow_skin_pipeline: PipelineId,
    shadow: TargetId,
    shadow_side: u32,
    /// Whether the shadow target holds a completed pass.
    shadow_drawn: bool,
    /// Everything the pass that filled the shadow target read: each draw's
    /// buffers, index count, constants and texture, in order, and for a
    /// batch its rows buffer, their count and their version. A device
    /// never reuses an id and rewrites only rows (`Device::create_buffer`),
    /// whose every write changes the version here, and the renderer keeps
    /// its one device and shadow target for life, so equal draws leave the
    /// same map.
    shadow_holds: Vec<ShadowRead>,
    /// The maps of the spots that cast shadows, made when first needed
    /// and kept: each one's target and the draws it holds, as the sun's.
    spot_maps: Vec<(TargetId, Vec<ShadowRead>, bool)>,
    /// The sun's maps of what is further from the eye than the first
    /// holds, kept likewise. Each is made once something seen is far
    /// enough off to need it, or, in a frame that brings a mesh to the
    /// device, something placed.
    far_maps: Vec<(TargetId, Vec<ShadowRead>, bool)>,
    /// The radius each was last sized by (`settled_radius`).
    far_radii: [Option<f64>; 2],
    /// Shadow passes drawn, and frames that kept the map they had.
    shadow_passes: (u64, u64),
    probe: Option<Probe>,
    /// How far from the eye shadows reach when everything placed is wider
    /// than the eye can see that far; `None` keeps everything in the map.
    shadow_distance: Option<f64>,
    /// The radius the fitted map was last sized by (`settled_radius`).
    shadow_radius: Option<f64>,
    /// How many casters the last shadow map clipped at its reach.
    shadow_cut: usize,
    held: HashMap<usize, Held>,
    /// Rows on the device, by their batch's node.
    batches: HashMap<u32, HeldRows>,
    /// Joints on the device, by their pose's node.
    poses: HashMap<u32, HeldRows>,
    /// The four stages particles are drawn and shown by.
    spray_stages: [Vec<u32>; 4],
    /// The plain scene vertex stage, which every surface stage is drawn
    /// with, and the pipeline of each surface stage drawn so far, by the
    /// stage's content hash.
    scene_vertex: Vec<u32>,
    scene_fragment: Vec<u32>,
    scene_rows_fragment: Vec<u32>,
    staged: HashMap<[u8; 32], PipelineId>,
    staged_depth_equal: HashMap<[u8; 32], PipelineId>,
    /// The own numbers of each placement a stage draws, on the device, by
    /// the placement's number.
    owned: HashMap<u32, HeldRows>,
    sprays: Option<Sprays>,
    /// Particles on the device, a row each, by their emitter's node: as
    /// many rows as the emitter's ceiling, the live ones first.
    sprayed: HashMap<u32, HeldRows>,
    /// Textures on the device, by the address of the scene's copy, which the
    /// entry keeps alive so that the address cannot be reused.
    textures: HashMap<(usize, Reading), (Arc<Texture>, TextureId, u64)>,
    /// The stages a finish's pipelines are made of when a scene first has
    /// one: the scene's vertex stage for a batch and under a skin, then
    /// the two finish fragment stages, then the two of a finish that
    /// names no texture.
    finish_stages: [Vec<u32>; 6],
    /// [`Shaders::alpha`], kept as the finish stages are.
    alpha_stages: [Vec<u32>; 10],
    /// The pipelines of a finish: alone, for a batch, under a skin; for
    /// a finish with a texture, for one with none, for a cut-out, for a
    /// blended one with a texture and for a blended one with none.
    finish: [Option<[PipelineId; 3]>; 5],
    /// Lazy `depth_equal` colour-pass pipelines for plain/rows/skin and
    /// opaque/bare/cut-out finishes, plus depth-only pre-pass pipelines.
    depth_prepass: bool,
    /// Step 1.4 Visibility Buffer + tile-classified compute shading A/B toggle (default `false`).
    visbuf: bool,
    depth_cut_stage: Vec<u32>,
    depth_only_pipelines: Option<[PipelineId; 3]>,
    depth_cut_pipelines: Option<[PipelineId; 3]>,
    depth_equal_scene: Option<[PipelineId; 3]>,
    finish_depth_equal: [Option<[PipelineId; 3]>; 3],
    /// The shadow pipelines of a cut-out: alone, for a batch, under a skin.
    cut_shadows: Option<[PipelineId; 3]>,
    /// The texture of the cells' lights and the bytes it holds, kept
    /// while a frame's would be the same.
    cells: Option<Cells>,
    /// How many lights the last frame's crowded cells left out: said
    /// when it changes.
    lights_left_out: usize,
    /// How many blended objects the last frame left out as beyond
    /// `fresco_3d::MAX_BLENDED`: said when it changes.
    blended_left_out: usize,
    /// The groups of textures finishes are drawn with, by their members,
    /// and the frame each was last drawn in.
    groups: HashMap<[Option<TextureId>; 5], (TextureId, u64)>,
    /// Finish numbers on the device, by their bits, and the frame each
    /// was last drawn in.
    finishes: HashMap<[u32; 16], (BufferId, u64)>,
    frame: u64,
    readback: Readback,
    /// Frames shown without their particles: see [`Renderer::unshown`].
    unshown: u64,
    /// For a measurement: frames in a block, and how long each `render`
    /// took in microseconds, by what it read back (check, then shown).
    compare: Option<(u64, [Vec<u64>; 2])>,
    /// For a measurement: the frames asked for and the longest of them.
    longest: Option<(u64, Vec<Longest>)>,
    /// §5 two-speed quality controller driving zero-allocation DRS.
    /// Defaults to `QualityBias::Fixed` (`100%` scale) until a budget is set.
    quality: QualityController,
    /// Last render extent applied via `Device::set_render_scale`.
    last_applied_render_extent: (u32, u32),
    /// When enabled, `render()` periodically refreshes `Device::target_budget()`
    /// so live ABI v3 thermal-tier transitions update `QualityController`.
    live_quality_sync: bool,
    /// Timestamp of the last `Device::target_budget()` refresh.
    last_budget_sync: Option<std::time::Instant>,
}

/// One of the longest frames of a measurement: see [`Renderer::longest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Longest {
    pub micros: u64,
    /// Which frame it was, the first being 1.
    pub frame: u64,
    /// Pipelines made in it.
    pub made: u64,
}

/// How many of the longest frames a measurement keeps.
const LONGEST: usize = 3;

fn bounds_of<'a>(positions: impl Iterator<Item = &'a [f32; 3]>) -> [[f32; 3]; 2] {
    let mut bounds = [[f32::INFINITY; 3], [f32::NEG_INFINITY; 3]];
    for p in positions {
        for axis in 0..3 {
            bounds[0][axis] = bounds[0][axis].min(p[axis]);
            bounds[1][axis] = bounds[1][axis].max(p[axis]);
        }
    }
    bounds
}

/// The sun's view: rows that take a world position to the shadow map's clip
/// space (x and y across the map, depth zero nearest the sun), fitted to the
/// boxes of everything placed. Also the size of one texel in metres and the
/// depth range in metres.
struct SunView {
    rows: [[f64; 4]; 4],
    texel: f64,
    depth: f64,
    /// Where shadows fade out, for a map fitted to what is near the eye:
    /// one over the fade's length, and the distance from the eye at which
    /// it begins. Zeros for a map that holds everything placed.
    fade: [f64; 2],
    /// For each box, whether it can cast into the map.
    casts: Vec<bool>,
    /// How many of those reach further towards the sun than the map's
    /// depth goes: the part of each beyond it is clipped and casts nothing.
    cut: usize,
}

/// How far shadows reach unless the renderer is told otherwise, in metres.
pub const SHADOW_DISTANCE: f64 = 20.0;
/// Shadows fade out over this last part of the shadow distance.
const SHADOW_FADE: f64 = 0.1;
/// How far towards the sun a map fitted near the eye reaches for its
/// casters, in radii of what it holds. Depth is a 32-bit float across the
/// span, so with a radius of 20 m its steps stay under a tenth of a
/// millimetre.
const SHADOW_REACH: f64 = 64.0;
/// Texels kept free at each edge of a map fitted near the eye, for the
/// lookup's step along the normal and its four-texel blend.
const SHADOW_BORDER: f64 = 8.0;

/// The smallest sphere that holds everything the eye can see within
/// `distance` of it: its centre and radius. It depends on the lens and the
/// distance alone, so the map fitted to it keeps its size as the eye turns.
fn seen_sphere(camera: &PhysicalCameraParams, distance: f64) -> Option<([f64; 3], f64)> {
    let v = |a: [f32; 3]| a.map(f64::from);
    let (o, ll, h, up) = (v(camera.origin), v(camera.lower_left), v(camera.horizontal), v(camera.vertical));
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let unit = |p: [f64; 3]| {
        let n = dot(p, p).sqrt();
        (n.is_finite() && n > 1e-12).then(|| p.map(|x| x / n))
    };
    let towards = |a: f64, b: f64| unit(std::array::from_fn(|i| ll[i] + a * h[i] + b * up[i] - o[i]));
    let axis = towards(0.5, 0.5)?;
    let mut cosine = 1.0f64;
    for (a, b) in [(0., 0.), (1., 0.), (0., 1.), (1., 1.)] {
        cosine = cosine.min(dot(axis, towards(a, b)?));
    }
    if !(distance.is_finite() && distance > 0.0 && cosine > 1e-3) {
        return None;
    }
    // The eye and the rim at `distance` lie on the sphere of a narrow lens;
    // for a wide one the rim's own circle is the larger.
    let (along, radius) = if cosine * cosine >= 0.5 {
        (distance / (2.0 * cosine), distance / (2.0 * cosine))
    } else {
        (distance * cosine, distance * (1.0 - cosine * cosine).sqrt())
    };
    Some((std::array::from_fn(|i| o[i] + axis[i] * along), radius))
}

/// How far from the eye the furthest corner is of any of `boxes`, and of
/// any the eye can see a part of. A box is taken for unseen only where all
/// of it lies outside one side of the view, by more than the rounding of a
/// camera given in 32-bit floats, so the second is never too small.
fn reaches(camera: &PhysicalCameraParams, boxes: &[([[f32; 3]; 2], Rows)]) -> [f64; 2] {
    let v = |a: [f32; 3]| a.map(f64::from);
    let (o, ll, h, up) = (v(camera.origin), v(camera.lower_left), v(camera.horizontal), v(camera.vertical));
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let cross = |p: [f64; 3], q: [f64; 3]| {
        [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]]
    };
    let towards = |a: f64, b: f64| -> [f64; 3] { std::array::from_fn(|i| ll[i] + a * h[i] + b * up[i] - o[i]) };
    let rim = [towards(0., 0.), towards(1., 0.), towards(1., 1.), towards(0., 1.)];
    let middle = towards(0.5, 0.5);
    // The view's four sides, each by its unit normal towards the inside.
    let sides: [[f64; 3]; 4] = std::array::from_fn(|i| {
        let n = cross(rim[i], rim[(i + 1) % 4]);
        let length = dot(n, n).sqrt().copysign(dot(n, middle));
        n.map(|x| x / length)
    });
    let mut furthest = [0.0f64; 2];
    for (bounds, world_from_mesh) in boxes {
        let mut far = 0.0f64;
        let mut outside = [true; 4];
        for corner in 0..8 {
            let p: [f64; 3] = std::array::from_fn(|a| f64::from(bounds[(corner >> a) & 1][a]));
            let from_eye: [f64; 3] = std::array::from_fn(|i| {
                let r = &world_from_mesh[i];
                r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3] - o[i]
            });
            let away = dot(from_eye, from_eye).sqrt();
            far = far.max(away);
            for (out, side) in outside.iter_mut().zip(&sides) {
                *out &= dot(*side, from_eye) < -1e-3 * (1.0 + away);
            }
        }
        furthest[0] = furthest[0].max(far);
        if !outside.contains(&true) {
            furthest[1] = furthest[1].max(far);
        }
    }
    furthest
}

/// The radius the map is sized by, for a sphere of radius `raw`: the next
/// step up on a ladder of sixteen steps to each doubling, or the radius
/// `held` before while that still holds the sphere and is less than a step
/// and a half above it. A lens is given in 32-bit floats relative to an eye
/// that may be far from the origin, so `raw` wavers as the eye moves; held
/// like this, the map's size changes only when the lens does.
fn settled_radius(raw: f64, held: Option<f64>) -> f64 {
    let step = |r: f64| 2f64.powi(r.log2().floor() as i32) / 16.0;
    match held {
        Some(held) if raw <= held && raw > held - 1.5 * step(held) => held,
        _ => (raw / step(raw)).ceil() * step(raw),
    }
}

/// `near` is the sphere of what the eye can see within the shadow distance,
/// and that distance. When everything placed is no wider than the sphere
/// the map holds everything; otherwise it holds the sphere, in a window of
/// a fixed size that moves by whole texels (and whole steps in depth), so
/// that edges do not crawl as the eye moves or turns. A turning sun moves
/// the map's axes, and nothing keeps its edges still then.
fn sun_view(
    sun: &SunParams,
    boxes: &[([[f32; 3]; 2], Rows)],
    side: u32,
    near: Option<(([f64; 3], f64), f64)>,
) -> Option<SunView> {
    let l = sun.direction.map(f64::from);
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let cross = |p: [f64; 3], q: [f64; 3]| {
        [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]]
    };
    let axis = if l[0].abs() < 0.9 { [1., 0., 0.] } else { [0., 1., 0.] };
    let s = cross(axis, l);
    let length = dot(s, s).sqrt();
    let s = s.map(|x| x / length);
    let t = cross(l, s);
    let mut low = [f64::INFINITY; 3];
    let mut high = [f64::NEG_INFINITY; 3];
    let mut ranges = Vec::with_capacity(boxes.len());
    for (bounds, world_from_mesh) in boxes {
        let mut range = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for corner in 0..8 {
            let p: [f64; 3] =
                std::array::from_fn(|a| f64::from(bounds[(corner >> a) & 1][a]));
            let world = world_from_mesh.map(|r| r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3]);
            for (i, basis) in [s, t, l].into_iter().enumerate() {
                let along = dot(basis, world);
                range.0[i] = range.0[i].min(along);
                range.1[i] = range.1[i].max(along);
            }
        }
        for i in 0..3 {
            low[i] = low[i].min(range.0[i]);
            high[i] = high[i].max(range.1[i]);
        }
        ranges.push(range);
    }
    if !low.iter().chain(&high).all(|x| x.is_finite()) {
        return None;
    }
    let side = f64::from(side);
    if let Some(((centre, radius), distance)) = near.filter(|((_, r), _)| (high[0] - low[0]).max(high[1] - low[1]) > 2.0 * r) {
        let texel = 2.0 * radius / (side - 2.0 * SHADOW_BORDER).max(1.0);
        let width = texel * side;
        for (i, basis) in [s, t].into_iter().enumerate() {
            low[i] = ((dot(basis, centre) - width / 2.0) / texel).floor() * texel;
            high[i] = low[i] + width;
        }
        // In depth the window moves by eighths of the radius, with one
        // such step free at each end, and its near end goes out, in the
        // same steps, to the nearest the sun of what casts into it: a
        // triangle that runs from far towards the sun into the window
        // keeps its true depth all along, as far as SHADOW_REACH. What
        // lies beyond that is clipped, and the caster is counted.
        let step = radius / 8.0;
        low[2] = ((dot(l, centre) - radius) / step).floor() * step - step;
        high[2] = low[2] + 2.0 * radius + 3.0 * step;
        let casts: Vec<bool> = ranges
            .iter()
            .map(|(least, most)| {
                most[0] >= low[0] && least[0] <= high[0] && most[1] >= low[1] && least[1] <= high[1] && most[2] >= low[2]
            })
            .collect();
        let window = high[2];
        let reach = window + SHADOW_REACH * radius;
        let mut cut = 0;
        for ((_, most), _) in ranges.iter().zip(&casts).filter(|(_, casts)| **casts) {
            if most[2] > reach {
                cut += 1;
            }
            let to = most[2].min(reach);
            if to > high[2] {
                high[2] += ((to - high[2]) / step).ceil() * step;
            }
        }
        let span = [width, width, high[2] - low[2]];
        return Some(SunView {
            rows: sun_rows(s, t, l, low, high, span),
            texel,
            depth: span[2],
            fade: [1.0 / (SHADOW_FADE * distance), (1.0 - SHADOW_FADE) * distance],
            casts,
            cut,
        });
    }
    // A margin of a few texels, so that a lookup stepped along a normal at
    // the edge of the scene still lands inside the map.
    let mut span = [0.; 3];
    for i in 0..3 {
        let margin = (high[i] - low[i]).max(1e-6) * (8.0 / side).max(0.01);
        low[i] -= margin;
        high[i] += margin;
        span[i] = high[i] - low[i];
    }
    Some(SunView {
        rows: sun_rows(s, t, l, low, high, span),
        texel: span[0].max(span[1]) / side,
        depth: span[2],
        fade: [0.0; 2],
        casts: vec![true; boxes.len()],
        cut: 0,
    })
}

/// Rows from a world position to the map's clip space, for a window from
/// `low` to `high` along the sun's axes `s`, `t` and `l` (towards the sun).
fn sun_rows(s: [f64; 3], t: [f64; 3], l: [f64; 3], low: [f64; 3], high: [f64; 3], span: [f64; 3]) -> [[f64; 4]; 4] {
    let across = |basis: [f64; 3], i: usize| {
        [
            2. * basis[0] / span[i],
            2. * basis[1] / span[i],
            2. * basis[2] / span[i],
            -(high[i] + low[i]) / span[i],
        ]
    };
    let depth = [-l[0] / span[2], -l[1] / span[2], -l[2] / span[2], high[2] / span[2]];
    [across(s, 0), across(t, 1), depth, [0., 0., 0., 1.]]
}

/// `rows` times `world_from_mesh`, as a column-major mat4.
fn matrix(rows: &[[f64; 4]; 4], world_from_mesh: &Rows, out: &mut Vec<u8>) {
    let w = world_from_mesh;
    for column in 0..4 {
        for row in rows {
            let mut x = row[0] * w[0][column] + row[1] * w[1][column] + row[2] * w[2][column];
            if column == 3 {
                x += row[3];
            }
            out.extend_from_slice(&(x as f32).to_le_bytes());
        }
    }
}

type Rows = [[f64; 4]; 3];
const IDENTITY: Rows = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];

/// The four rows that take a world position `[x, y, z, 1]` to clip space for
/// this image-plane camera: x right, y down, depth `NEAR / w`.
fn clip_from_world(c: &PhysicalCameraParams) -> Result<[[f64; 4]; 4]> {
    let v = |a: [f32; 3]| a.map(f64::from);
    let (o, ll, h, up) = (v(c.origin), v(c.lower_left), v(c.horizontal), v(c.vertical));
    // A point is `o + a (ll - o) + b h + c up`; pixel u is b / a, v is c / a.
    let m = [ll[0] - o[0], ll[1] - o[1], ll[2] - o[2]];
    let cross = |p: [f64; 3], q: [f64; 3]| {
        [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]]
    };
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let det = dot(m, cross(h, up));
    if !det.is_finite() || det.abs() < 1e-30 {
        return Err(Error::Invalid("camera"));
    }
    // Rows of the inverse of the matrix whose columns are m, h, up.
    let scale = |p: [f64; 3]| p.map(|x| x / det);
    let (ra, rb, rc) = (scale(cross(h, up)), scale(cross(up, m)), scale(cross(m, h)));
    let row = |r: [f64; 3]| [r[0], r[1], r[2], -dot(r, o)];
    let (a, b, c) = (row(ra), row(rb), row(rc));
    let mix = |p: [f64; 4], s: f64, q: [f64; 4], t: f64| {
        [p[0] * s + q[0] * t, p[1] * s + q[1] * t, p[2] * s + q[2] * t, p[3] * s + q[3] * t]
    };
    Ok([mix(b, 2., a, -1.), mix(a, 1., c, -2.), [0., 0., 0., NEAR], a])
}

fn constants(
    clip_from_world: &[[f64; 4]; 4],
    world_from_mesh: &Rows,
    eye: [f32; 3],
    reflectance: [f32; 3],
    id: u32,
) -> Vec<u8> {
    let w = world_from_mesh;
    let mut out = Vec::with_capacity(DRAW_CONSTANTS as usize);
    matrix(clip_from_world, w, &mut out);
    for (row, eye) in w.iter().zip(eye) {
        for (column, x) in row.iter().enumerate() {
            let x = if column == 3 { x - f64::from(eye) } else { *x };
            out.extend_from_slice(&(x as f32).to_le_bytes());
        }
    }
    for x in reflectance {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&id.to_le_bytes());
    out
}

/// Keep `bytes`, whole elements of `size` bytes, in the device buffer that
/// `held` has under `key`: made if there is none of that length, and
/// otherwise rewritten from the first element that differs to the last.
/// Returns the buffer and the version of its contents.
#[allow(clippy::too_many_arguments)]
fn hold<D: Device>(
    device: &mut D,
    held: &mut HashMap<u32, HeldRows>,
    usage: BufferUse,
    size: usize,
    key: u32,
    bytes: Vec<u8>,
    frame: u64,
    uploaded: &mut u64,
) -> Result<(BufferId, u64)> {
    match held.get_mut(&key).filter(|has| has.bytes.len() == bytes.len()) {
        Some(has) => {
            has.frame = frame;
            if has.bytes == bytes {
                return Ok((has.buffer, has.version));
            }
            let differs = |i: &usize| has.bytes[i * size..(i + 1) * size] != bytes[i * size..(i + 1) * size];
            let count = bytes.len() / size;
            if let Some(first) = (0..count).find(differs) {
                let last = (0..count).rev().find(differs).unwrap_or(first);
                let range = first * size..(last + 1) * size;
                device.write_buffer(has.buffer, range.start as u64, &bytes[range.clone()])?;
                *uploaded += range.len() as u64;
                has.bytes = bytes;
                has.version = frame;
            }
            Ok((has.buffer, has.version))
        }
        None => {
            if let Some(old) = held.remove(&key) {
                device.destroy_buffer(old.buffer);
            }
            let buffer = device.create_buffer(usage, &bytes)?;
            *uploaded += bytes.len() as u64;
            held.insert(key, HeldRows { buffer, bytes, version: frame, frame });
            Ok((buffer, frame))
        }
    }
}

/// The box, in mesh space, of a skinned mesh under a pose: each vertex is
/// a weighted mean of where its joints put it, so it lies in the box of
/// where every joint the skin names puts the mesh's own box.
fn posed_bounds(bounds: [[f32; 3]; 2], joints: &[fresco_3d::Joint]) -> [[f32; 3]; 2] {
    let (mut low, mut high) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for joint in joints {
        for corner in 0..8 {
            let p: [f32; 3] = std::array::from_fn(|a| bounds[(corner >> a) & 1][a]);
            for (i, r) in joint.iter().enumerate() {
                let at = r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3];
                low[i] = low[i].min(at);
                high[i] = high[i].max(at);
            }
        }
    }
    [low, high]
}

/// One row as the device reads it: where the placement is, then its tint.
fn row_bytes(placement: &fresco_3d::GeometrySurface, row: &fresco_3d::InBatch, out: &mut Vec<u8>) {
    let rows = placement.world_from_mesh.unwrap_or([[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]]);
    let mut buf = [0u8; 52];
    for (r_idx, r) in rows.iter().enumerate() {
        for (c_idx, &v) in r.iter().enumerate() {
            let off = (r_idx * 4 + c_idx) * 4;
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    buf[48..52].copy_from_slice(&row.tint);
    out.extend_from_slice(&buf);
}

/// The box, in world space, of placements given by their boxes in mesh
/// space and where each is.
fn bounds_in_world(placed: &[(BufferId, BufferId, u32, Rows, [[f32; 3]; 2], [f32; 3])]) -> [[f32; 3]; 2] {
    let (mut low, mut high) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for (_, _, _, rows, bounds, _) in placed {
        for corner in 0..8 {
            let p: [f64; 3] = std::array::from_fn(|a| f64::from(bounds[(corner >> a) & 1][a]));
            for (i, r) in rows.iter().enumerate() {
                let world = (r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3]) as f32;
                low[i] = low[i].min(world);
                high[i] = high[i].max(world);
            }
        }
    }
    [low, high]
}

fn bytes_of(values: impl Iterator<Item = [u8; 4]>) -> Vec<u8> {
    values.flatten().collect()
}

/// Positions with their texture coordinates, or zeros where there are none.
/// Vertices as the pipelines read them: a position, a texture coordinate
/// and a normal, and for a mesh with a skin its eight bytes after them.
fn vertices(positions: &[[f32; 3]], uvs: &[[f32; 2]], normals: &[[f32; 3]], skin: &[[u8; 8]]) -> Vec<u8> {
    let stride = if skin.is_empty() { VERTEX_STRIDE } else { SKINNED_STRIDE };
    let mut out = Vec::with_capacity(positions.len() * stride as usize);
    for (i, p) in positions.iter().enumerate() {
        let uv = uvs.get(i).copied().unwrap_or([0.; 2]);
        let normal = normals.get(i).copied().unwrap_or([0.; 3]);
        for x in p.iter().chain(&uv).chain(&normal) {
            out.extend_from_slice(&x.to_le_bytes());
        }
        if let Some(skin) = skin.get(i) {
            out.extend_from_slice(skin);
        }
    }
    out
}

/// What each arm of [`Renderer::probe`] leaves out of the scene pass's
/// fragment stages, by its number (`LEFT_OUT` in `scene.frag`): nothing,
/// which is the stages a game is drawn with; the sun's shadow maps; the
/// lights; the spots' shadow maps alone; a finish's formula, for plain
/// diffuse in its place; a finish's textures; the encoding of the shown
/// colour; and everything, one colour written a pixel.
pub const PROBES: [&str; 8] =
    ["whole", "no-sun-maps", "no-lights", "no-spot-maps", "no-formula", "no-textures", "no-encoding", "nothing"];
/// Which of them a run is of. Every other round goes backwards, so that a
/// machine growing slower or faster through a play adds the same to every
/// arm over two rounds.
pub fn probe_arm(run: usize) -> usize {
    let (round, at) = (run / PROBES.len(), run % PROBES.len());
    if round % 2 == 0 { at } else { PROBES.len() - 1 - at }
}
/// The most runs kept: a measurement, not a history.
const PROBE_RUNS: usize = 1024;

/// The scene pass's fragment stages, and what is made of them: what one
/// arm of a probe has of its own.
struct Stages {
    pipeline: PipelineId,
    rows_pipeline: PipelineId,
    skin_pipeline: PipelineId,
    scene_fragment: Vec<u32>,
    scene_rows_fragment: Vec<u32>,
    finish_stages: [Vec<u32>; 6],
    alpha_stages: [Vec<u32>; 10],
    finish: [Option<[PipelineId; 3]>; 5],
    depth_equal_scene: Option<[PipelineId; 3]>,
    finish_depth_equal: [Option<[PipelineId; 3]>; 3],
}

/// A measurement under way.
struct Probe {
    /// How many frames in a row an arm is drawn.
    length: usize,
    /// The frames still to be drawn as usual before it begins.
    before: usize,
    /// The scene it is of: the first drawn after those, kept so that
    /// every arm draws the same view.
    view: Option<Snapshot>,
    /// The files of each arm but the first, and its stages once drawn.
    arms: Vec<(ShaderFiles, Option<Stages>)>,
    /// Which arm each run was of, and its scene passes' times in
    /// microseconds, in the order drawn.
    runs: Vec<(usize, Vec<u64>)>,
}

/// The pipelines of the scene's own fragment stage, and the stages those
/// of a finish are made of when a scene first has one.
fn scene_stages<D: Device>(device: &mut D, shaders: &Shaders<'_>) -> Result<Stages> {
    let pipeline = device.create_pipeline(&PipelineDesc {
        vertex: shaders.scene_vertex,
        fragment: Some(shaders.scene_fragment),
        vertex_stride: VERTEX_STRIDE,
        normal_offset: Some(NORMAL_OFFSET),
        uv_offset: Some(12),
        draw_constants: DRAW_CONSTANTS,
        rows: false,
        skin: None,
        blend: None,
        own: false,
        finish: false,
        cut: false,
        show: false,
        depth_only: false,
        depth_equal: false,
    })?;
    let rows_pipeline = device.create_pipeline(&PipelineDesc {
        vertex: shaders.scene_rows_vertex,
        fragment: Some(shaders.scene_rows_fragment),
        vertex_stride: VERTEX_STRIDE,
        normal_offset: Some(NORMAL_OFFSET),
        uv_offset: Some(12),
        draw_constants: DRAW_CONSTANTS,
        rows: true,
        skin: None,
        blend: None,
        own: false,
        finish: false,
        cut: false,
        show: false,
        depth_only: false,
        depth_equal: false,
    })?;
    let skin_pipeline = device.create_pipeline(&PipelineDesc {
        vertex: shaders.scene_skin_vertex,
        fragment: Some(shaders.scene_fragment),
        vertex_stride: SKINNED_STRIDE,
        normal_offset: Some(NORMAL_OFFSET),
        uv_offset: Some(12),
        draw_constants: DRAW_CONSTANTS,
        rows: false,
        skin: Some(VERTEX_STRIDE),
        blend: None,
        own: false,
        finish: false,
        cut: false,
        show: false,
        depth_only: false,
        depth_equal: false,
    })?;
    Ok(Stages {
        pipeline,
        rows_pipeline,
        skin_pipeline,
        scene_fragment: shaders.scene_fragment.to_vec(),
        scene_rows_fragment: shaders.scene_rows_fragment.to_vec(),
        finish_stages: [
            shaders.scene_rows_vertex.to_vec(),
            shaders.scene_skin_vertex.to_vec(),
            shaders.scene_finish_fragment.to_vec(),
            shaders.scene_finish_rows_fragment.to_vec(),
            shaders.scene_finish_bare_fragment.to_vec(),
            shaders.scene_finish_bare_rows_fragment.to_vec(),
        ],
        alpha_stages: shaders.alpha.map(<[u32]>::to_vec),
        finish: [None; 5],
        depth_equal_scene: None,
        finish_depth_equal: [None; 3],
    })
}

/// The scene pass's uniform block: see `Frame` in `shaders/scene.frag`.
/// `shown_after`: a show pass follows, and encodes the finished colour.
fn frame_constants(
    snapshot: &Snapshot,
    view: Option<&SunView>,
    further: &[SunView],
    extent: (u32, u32),
    shown_after: bool,
) -> Vec<u8> {
    let eye = snapshot.camera.origin.map(f64::from);
    let mut out = Vec::with_capacity(320);
    let vec4 = |out: &mut Vec<u8>, v: [f32; 4]| {
        for x in v {
            out.extend_from_slice(&x.to_le_bytes());
        }
    };
    match (view, &snapshot.sun) {
        (Some(view), Some(sun)) => {
            // The same rows, taking positions relative to the eye.
            let from_eye: Rows = [[1., 0., 0., eye[0]], [0., 1., 0., eye[1]], [0., 0., 1., eye[2]]];
            matrix(&view.rows, &from_eye, &mut out);
            let [r, g, b] = snapshot.environment.radiance;
            vec4(&mut out, [r, g, b, 0.]);
            let [x, y, z] = sun.direction;
            vec4(&mut out, [x, y, z, 1.]);
            let [r, g, b] = sun.irradiance.map(|e| e / std::f32::consts::PI);
            vec4(&mut out, [r, g, b, 0.]);
            vec4(&mut out, bias(view));
        }
        _ => {
            out.resize(64, 0);
            let [r, g, b] = snapshot.environment.radiance;
            vec4(&mut out, [r, g, b, 0.]);
            out.resize(128, 0);
        }
    }
    // The way the camera looks, and the cells of the view a pixel: what
    // a stage finds its cell's lights by.
    let (_, _, [x, y, z]) = fresco_3d::facing(&snapshot.camera);
    vec4(&mut out, [x, y, z, if shown_after { 1. } else { 0. }]);
    let [across, down, _] = fresco_3d::CELLS;
    let lights = snapshot.lights.len().min(fresco_3d::MAX_LIGHTS);
    let further = if view.is_some() && snapshot.sun.is_some() { &further[..further.len().min(FAR_MAPS.len())] } else { &[] };
    vec4(&mut out, [across as f32 / extent.0 as f32, down as f32 / extent.1 as f32, lights as f32, further.len() as f32]);
    if !further.is_empty() {
        let from_eye: Rows = [[1., 0., 0., eye[0]], [0., 1., 0., eye[1]], [0., 0., 1., eye[2]]];
        for slot in 0..FAR_MAPS.len() {
            match further.get(slot) {
                Some(view) => matrix(&view.rows, &from_eye, &mut out),
                None => out.extend([0u8; 64]),
            }
        }
        for slot in 0..FAR_MAPS.len() {
            vec4(&mut out, further.get(slot).map_or([0.; 4], bias));
        }
    }
    out
}

/// A sun map's numbers for a stage: how far to step off a surface before
/// the lookup, how much nearer the sun a texel may be without casting a
/// shadow, and its fade (one over its length, and where it begins).
fn bias(view: &SunView) -> [f32; 4] {
    let step = SHADOW_BIAS_TEXELS * view.texel;
    [step as f32, (step / view.depth) as f32, view.fade[0] as f32, view.fade[1] as f32]
}

/// How many times the shadow distance each further map of the sun
/// reaches: with the first's 20 m, to 60 m and to 200 m (D14).
pub const FAR_MAPS: [f64; 2] = [3.0, 10.0];

/// The scene's lights as its stages read them: three rows of four
/// floats each (`Lamps` in `shaders/scene.frag`), positions from the eye.
fn light_table(snapshot: &Snapshot) -> Vec<u8> {
    let eye = snapshot.camera.origin.map(f64::from);
    let mut out = Vec::with_capacity(crate::device::MAX_LIGHT_TABLE);
    for light in snapshot.lights.iter().take(fresco_3d::MAX_LIGHTS) {
        let from_eye: [f32; 3] = std::array::from_fn(|k| (f64::from(light.position[k]) - eye[k]) as f32);
        let share = 1.0 / (4.0 * std::f32::consts::PI);
        // A point light's cone is everywhere: cosines under any real one.
        let (inner, outer) = if light.spot == 0 { (-2.0, -3.0) } else { (light.cone[0].cos(), light.cone[1].cos()) };
        let rows = [
            [from_eye[0], from_eye[1], from_eye[2], light.range],
            [light.power[0] * share, light.power[1] * share, light.power[2] * share, inner],
            [light.direction[0], light.direction[1], light.direction[2], outer],
        ];
        let mut buf = [0u8; 48];
        for (ri, r) in rows.iter().enumerate() {
            for (ci, &v) in r.iter().enumerate() {
                let off = (ri * 4 + ci) * 4;
                buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        out.extend_from_slice(&buf);
    }
    // The spots that cast shadows, in the scene's order: each one's map
    // from eye-relative space, its light's number, and its texel's width
    // a metre along its axis.
    let shadowed: Vec<(usize, &fresco_3d::LightParams)> = snapshot
        .lights
        .iter()
        .take(fresco_3d::MAX_LIGHTS)
        .enumerate()
        .filter(|(_, light)| light.shadow == 1)
        .take(crate::device::MAX_SPOT_SHADOWS)
        .collect();
    if !shadowed.is_empty() {
        out.resize(48 * fresco_3d::MAX_LIGHTS, 0);
        for slot in 0..crate::device::MAX_SPOT_SHADOWS {
            match shadowed.get(slot) {
                Some((_, light)) => matrix(&spot_clip(light, eye), &IDENTITY, &mut out),
                None => out.extend([0u8; 64]),
            }
        }
        let numbers: [f32; 4] = std::array::from_fn(|slot| shadowed.get(slot).map_or(-1.0, |(number, _)| *number as f32));
        let texels: [f32; 4] =
            std::array::from_fn(|slot| shadowed.get(slot).map_or(0.0, |(_, light)| (2.0 * spot_slope(light) / f64::from(SPOT_SHADOW_SIDE)) as f32));
        out.extend(numbers.iter().chain(&texels).flat_map(|x| x.to_le_bytes()));
    }
    out
}

/// The side in texels of the map of a spot that casts shadows.
pub const SPOT_SHADOW_SIDE: u32 = 1024;
/// Where a spot's map begins along its axis, in metres: `NEAR_A_SPOT` in
/// `shaders/scene.frag`.
const NEAR_A_SPOT: f64 = 0.05;

/// How far a spot's map reaches to each side a metre along its axis: its
/// cone and a little more, so that a lookup stepped off a surface at the
/// cone's edge is still inside.
fn spot_slope(light: &fresco_3d::LightParams) -> f64 {
    (f64::from(light.cone[1]) * 1.05 + 0.02).min(1.4).tan()
}

/// The four rows from a position, given from `eye`, to the clip space of
/// a spot's map: w the distance along its axis, depth zero at
/// `NEAR_A_SPOT` and one at the spot's range.
fn spot_clip(light: &fresco_3d::LightParams, eye: [f64; 3]) -> [[f64; 4]; 4] {
    let dot = |p: [f64; 3], q: [f64; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let cross = |p: [f64; 3], q: [f64; 3]| [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]];
    let along = light.direction.map(f64::from);
    let long = dot(along, along).sqrt();
    let along = along.map(|x| x / long);
    let axis = if along[0].abs() < 0.9 { [1., 0., 0.] } else { [0., 1., 0.] };
    let side = cross(axis, along);
    let long = dot(side, side).sqrt();
    let side = side.map(|x| x / long);
    let over = cross(along, side);
    let at: [f64; 3] = std::array::from_fn(|k| f64::from(light.position[k]) - eye[k]);
    let (slope, far) = (spot_slope(light), f64::from(light.range).max(2.0 * NEAR_A_SPOT));
    let deep = far / (far - NEAR_A_SPOT);
    let row = |basis: [f64; 3], by: f64, add: f64| [basis[0] * by, basis[1] * by, basis[2] * by, -dot(basis, at) * by + add];
    [row(side, 1.0 / slope, 0.0), row(over, 1.0 / slope, 0.0), row(along, deep, -deep * NEAR_A_SPOT), row(along, 1.0, 0.0)]
}

impl<D: Device> Renderer<D> {
    /// `shadow_side` is the shadow map's width and height in texels.
    pub fn new(mut device: D, shaders: &Shaders<'_>, shadow_side: u32) -> Result<Self> {
        let Stages {
            pipeline,
            rows_pipeline,
            skin_pipeline,
            scene_fragment,
            scene_rows_fragment,
            finish_stages,
            alpha_stages,
            finish,
            depth_equal_scene,
            finish_depth_equal,
        } = scene_stages(&mut device, shaders)?;
        let shadow_pipeline = device.create_pipeline(&PipelineDesc {
            vertex: shaders.shadow_vertex,
            fragment: None,
            vertex_stride: VERTEX_STRIDE,
            normal_offset: None,
            uv_offset: None,
            draw_constants: SHADOW_CONSTANTS,
            rows: false,
            skin: None,
            blend: None,
            own: false,
            finish: false,
            cut: false,
            show: false,
            depth_only: false,
            depth_equal: false,
        })?;
        let shadow_rows_pipeline = device.create_pipeline(&PipelineDesc {
            vertex: shaders.shadow_rows_vertex,
            fragment: None,
            vertex_stride: VERTEX_STRIDE,
            normal_offset: None,
            uv_offset: None,
            draw_constants: SHADOW_CONSTANTS,
            rows: true,
            skin: None,
            blend: None,
            own: false,
            finish: false,
            cut: false,
            show: false,
            depth_only: false,
            depth_equal: false,
        })?;
        let shadow_skin_pipeline = device.create_pipeline(&PipelineDesc {
            vertex: shaders.shadow_skin_vertex,
            fragment: None,
            vertex_stride: SKINNED_STRIDE,
            normal_offset: None,
            uv_offset: None,
            draw_constants: SHADOW_CONSTANTS,
            rows: false,
            skin: Some(VERTEX_STRIDE),
            blend: None,
            own: false,
            finish: false,
            cut: false,
            show: false,
            depth_only: false,
            depth_equal: false,
        })?;
        let shadow = device.create_shadow_target(shadow_side)?;
        let surface_extent = device.extent();
        Ok(Self {
            device,
            pipeline,
            shadow_pipeline,
            rows_pipeline,
            shadow_rows_pipeline,
            skin_pipeline,
            shadow_skin_pipeline,
            batches: HashMap::new(),
            poses: HashMap::new(),
            scene_vertex: shaders.scene_vertex.to_vec(),
            scene_fragment,
            scene_rows_fragment,
            staged: HashMap::new(),
            staged_depth_equal: HashMap::new(),
            owned: HashMap::new(),
            spray_stages: [
                shaders.particle_vertex.to_vec(),
                shaders.particle_fragment.to_vec(),
                shaders.show_vertex.to_vec(),
                shaders.show_fragment.to_vec(),
            ],
            sprays: None,
            sprayed: HashMap::new(),
            shadow,
            shadow_side,
            shadow_drawn: false,
            shadow_holds: Vec::new(),
            spot_maps: Vec::new(),
            far_maps: Vec::new(),
            far_radii: [None; 2],
            shadow_passes: (0, 0),
            probe: None,
            longest: None,
            shadow_distance: Some(SHADOW_DISTANCE),
            shadow_radius: None,
            shadow_cut: 0,
            held: HashMap::new(),
            textures: HashMap::new(),
            finish_stages,
            alpha_stages,
            finish,
            depth_prepass: true,
            visbuf: false,
            depth_cut_stage: shaders.depth_cut_fragment.to_vec(),
            depth_only_pipelines: None,
            depth_cut_pipelines: None,
            depth_equal_scene,
            finish_depth_equal,
            cut_shadows: None,
            cells: None,
            lights_left_out: 0,
            blended_left_out: 0,
            groups: HashMap::new(),
            finishes: HashMap::new(),
            frame: 0,
            readback: Readback::Check,
            unshown: 0,
            compare: None,
            quality: QualityController::new(surface_extent),
            last_applied_render_extent: surface_extent,
            live_quality_sync: false,
            last_budget_sync: None,
        })
    }

    /// Apply a §5 [`TargetBudget`] to this renderer's [`QualityController`].
    pub fn set_target_budget(&mut self, budget: TargetBudget) {
        self.quality.set_target_budget(budget);
    }

    /// Update the display refresh rate in Hz used when `TargetBudget::target_frame_us == 0`
    /// (`MatchDisplay`). Clamped to `24..=480` Hz.
    pub fn set_display_refresh_hz(&mut self, hz: u32) {
        self.quality.set_display_refresh_hz(hz);
    }

    /// Poll [`Device::target_budget`] and apply it to this renderer's
    /// [`QualityController`] when supported by the backend.
    pub fn sync_device_target_budget(&mut self) -> Option<TargetBudget> {
        let budget = self.device.target_budget()?;
        self.quality.set_target_budget(budget);
        Some(budget)
    }

    /// Enable or disable live §5 quality synchronization with [`Device::target_budget`].
    /// When enabled, immediately syncs once and re-polls every second during `render()`
    /// so live ABI v3 thermal-tier transitions update [`QualityController`].
    /// When disabled, locks the controller back to `QualityBias::Fixed` (`100%` scale).
    pub fn set_live_quality_sync(&mut self, enabled: bool) -> Option<TargetBudget> {
        self.live_quality_sync = enabled;
        if enabled {
            let synced = self.sync_device_target_budget();
            self.last_budget_sync = Some(std::time::Instant::now());
            synced
        } else {
            self.last_budget_sync = None;
            self.quality.set_target_budget(TargetBudget::default());
            None
        }
    }

    /// Whether periodic [`Device::target_budget`] synchronization is active.
    pub fn live_quality_sync(&self) -> bool {
        self.live_quality_sync
    }

    /// Inspect the active [`QualityController`].
    pub fn quality_controller(&self) -> &QualityController {
        &self.quality
    }

    /// Mutably access the active [`QualityController`].
    pub fn quality_controller_mut(&mut self) -> &mut QualityController {
        &mut self.quality
    }

    /// Current [`QualityDecision`] (active dynamic render extent, DRS scale,
    /// shadow scale, and LOD bias).
    pub fn quality_decision(&self) -> QualityDecision {
        self.quality.current_decision()
    }

    /// For a measurement of the two readbacks under the same load: read
    /// back `block` frames one way, then `block` the other, and so on,
    /// timing each `render`. A frame says which it was by what it holds.
    pub fn compare_readbacks(&mut self, block: u64) {
        self.compare = Some((block.max(1), [Vec::new(), Vec::new()]));
    }

    /// The count of the compared frames and the 10th percentile, median
    /// and 90th percentile of their `render` times in microseconds, read
    /// back for a check and as shown. The first three frames of each
    /// block are left out: a change of mode changes what is mapped.
    pub fn compared(&self) -> Option<[(usize, [u64; 3]); 2]> {
        let (_, times) = self.compare.as_ref()?;
        Some([0, 1].map(|i| {
            let mut t = times[i].clone();
            t.sort_unstable();
            let at = |tenths: usize| t.get(t.len() * tenths / 10).copied().unwrap_or(0);
            (t.len(), [at(1), at(5), at(9)])
        }))
    }

    /// What `render` reads back from now on. A renderer starts with
    /// `Readback::Check`: colour as drawn and visibility.
    pub fn set_readback(&mut self, readback: Readback) {
        self.readback = readback;
        self.device.set_readback(readback);
    }

    /// See [`Device::time_parts`].
    pub fn time_parts(&mut self) {
        self.device.time_parts();
        self.longest = Some((0, Vec::new()));
    }

    /// The frames drawn since `time_parts` and the three that took
    /// longest to draw and read back, longest first.
    pub fn longest(&self) -> Option<(u64, &[Longest])> {
        self.longest.as_ref().map(|(frames, longest)| (*frames, longest.as_slice()))
    }

    /// How far from the eye shadows reach in a scene too wide for one map
    /// to hold it finely (they fade out over the last tenth); `None` puts
    /// everything placed in the map whatever its size.
    pub fn set_shadow_distance(&mut self, metres: Option<f32>) {
        self.shadow_distance = metres.map(f64::from).filter(|d| d.is_finite() && *d > 0.0);
        self.shadow_radius = None;
        self.far_radii = [None; 2];
    }

    /// For a measurement, never for a picture to be looked at: once
    /// `before` more frames are drawn, whatever scene is asked for the one
    /// drawn is the next, over and over, in runs of `length` frames, each
    /// run with the stages of one of [`PROBES`] ([`probe_arm`]), and every
    /// scene pass is timed. `dir` holds the stages with a part left out, as
    /// `PROBE=1 shaders/build.sh` leaves them: a directory for each arm
    /// but the first, by its number. `plain` is where the usual ones are.
    pub fn probe(
        &mut self,
        plain: &std::path::Path,
        dir: &std::path::Path,
        before: usize,
        length: usize,
    ) -> std::io::Result<()> {
        let mut arms = Vec::with_capacity(PROBES.len() - 1);
        for arm in 1..PROBES.len() {
            arms.push((ShaderFiles::with_scene_of(plain, &dir.join(arm.to_string()))?, None));
        }
        self.time_parts();
        self.probe = Some(Probe { length, before, view: None, arms, runs: Vec::new() });
        Ok(())
    }

    /// What [`Renderer::probe`] has found so far: each run's arm and the
    /// time of each of its scene passes in microseconds, all of them, in
    /// the order drawn. What to leave out of a run's first frames is for
    /// whoever reads them.
    pub fn probed(&self) -> Option<&[(usize, Vec<u64>)]> {
        self.probe.as_ref().map(|probe| &probe.runs[..])
    }

    /// Puts an arm's stages in place of the renderer's, or back.
    fn swap_stages(&mut self, other: &mut Stages) {
        use std::mem::swap;
        swap(&mut self.pipeline, &mut other.pipeline);
        swap(&mut self.rows_pipeline, &mut other.rows_pipeline);
        swap(&mut self.skin_pipeline, &mut other.skin_pipeline);
        swap(&mut self.scene_fragment, &mut other.scene_fragment);
        swap(&mut self.scene_rows_fragment, &mut other.scene_rows_fragment);
        swap(&mut self.finish_stages, &mut other.finish_stages);
        swap(&mut self.alpha_stages, &mut other.alpha_stages);
        swap(&mut self.finish, &mut other.finish);
        swap(&mut self.depth_equal_scene, &mut other.depth_equal_scene);
        swap(&mut self.finish_depth_equal, &mut other.finish_depth_equal);
    }

    /// A frame of a probing renderer.
    fn draw_probing(&mut self, probe: &mut Probe, snapshot: &Snapshot) -> Result<Frame> {
        if probe.before > 0 {
            probe.before -= 1;
            return self.draw(snapshot);
        }
        let view = probe.view.get_or_insert_with(|| snapshot.clone());
        if probe.runs.last().is_none_or(|(_, times)| times.len() >= probe.length) {
            if probe.runs.len() >= PROBE_RUNS {
                return self.draw(view);
            }
            probe.runs.push((probe_arm(probe.runs.len()), Vec::new()));
        }
        let Some((arm, times)) = probe.runs.last_mut() else { return self.draw(view) };
        let drawn = match arm.checked_sub(1).and_then(|other| probe.arms.get_mut(other)) {
            None => self.draw(view),
            Some((files, stages)) => {
                let mut stages = match stages.take() {
                    Some(stages) => stages,
                    None => scene_stages(&mut self.device, &files.shaders())?,
                };
                self.swap_stages(&mut stages);
                let drawn = self.draw(view);
                self.swap_stages(&mut stages);
                probe.arms[*arm - 1].1 = Some(stages);
                drawn
            }
        };
        if let (Ok(_), Some(took)) = (&drawn, self.device.last_scene()) {
            times.push(took);
        }
        drawn
    }

    /// How many shadow passes were drawn, and how many frames with a sun
    /// kept the map they had because the pass would have read the same.
    pub fn shadow_passes(&self) -> (u64, u64) {
        self.shadow_passes
    }

    /// See [`Device::parts`].
    pub fn parts(&self) -> Option<[(usize, [u64; 3]); 4]> {
        self.device.parts()
    }

    /// See [`Device::gpu_parts`].
    pub fn gpu_parts(&self) -> Option<crate::device::GpuParts> {
        self.device.gpu_parts()
    }

    /// See [`Device::gpu_timestamp_info`].
    pub fn gpu_timestamp_info(&self) -> Option<crate::device::GpuTimestampInfo> {
        self.device.gpu_timestamp_info()
    }

    /// See [`Device::calibrate_gpu_timestamps`].
    pub fn calibrate_gpu_timestamps(&mut self) -> Result<Option<crate::device::GpuTimestampInfo>> {
        self.device.calibrate_gpu_timestamps()
    }

    /// Enable or disable the reverse-Z depth pre-pass A/B mode. Defaults to `false`.
    pub fn set_depth_prepass(&mut self, on: bool) {
        self.depth_prepass = on;
    }

    /// Whether reverse-Z depth pre-pass mode is active.
    pub fn depth_prepass(&self) -> bool {
        self.depth_prepass
    }

    /// Enable or disable Step 1.4 Visibility Buffer + tile-classified compute
    /// shading on the underlying device. Defaults to `false` (Decision D8).
    pub fn set_visbuf(&mut self, on: bool) -> Result<bool> {
        let active = self.device.set_visbuf(on)?;
        self.visbuf = active;
        Ok(active)
    }

    /// Whether Step 1.4 Visibility Buffer shading is active.
    pub fn visbuf_enabled(&self) -> bool {
        self.visbuf
    }

    /// How many frames had particles and were shown without them: a device
    /// that cannot sample its colour target cannot show what was blended
    /// into it, so a frame read back as shown is the scene's without its
    /// particles there. A frame read back for a check has them. A scene
    /// with a blended surface is refused by such a device and not shown
    /// without it.
    pub fn unshown(&self) -> u64 {
        self.unshown
    }

    /// The opaque depth-only pre-pass pipelines (alone, rows, skin), created lazily.
    fn depth_only_pipelines(&mut self) -> Result<[PipelineId; 3]> {
        if let Some(made) = self.depth_only_pipelines {
            return Ok(made);
        }
        let stages = [
            (&self.scene_vertex, false, None, VERTEX_STRIDE),
            (&self.finish_stages[0], true, None, VERTEX_STRIDE),
            (&self.finish_stages[1], false, Some(VERTEX_STRIDE), SKINNED_STRIDE),
        ];
        let mut made = [PipelineId(0); 3];
        for (slot, (vertex, rows, skin, vertex_stride)) in made.iter_mut().zip(stages) {
            *slot = self.device.create_pipeline(&PipelineDesc {
                vertex,
                fragment: None,
                vertex_stride,
                normal_offset: Some(NORMAL_OFFSET),
                uv_offset: Some(12),
                draw_constants: DRAW_CONSTANTS,
                rows,
                skin,
                blend: None,
                own: false,
                finish: false,
                cut: false,
                show: false,
                depth_only: true,
                depth_equal: false,
            })?;
        }
        self.depth_only_pipelines = Some(made);
        Ok(made)
    }

    /// The cut-out depth-only pre-pass pipelines (alone, rows, skin), created lazily.
    fn depth_cut_pipelines(&mut self) -> Result<[PipelineId; 3]> {
        if let Some(made) = self.depth_cut_pipelines {
            return Ok(made);
        }
        let stages = [
            (&self.scene_vertex, false, None, VERTEX_STRIDE),
            (&self.finish_stages[0], true, None, VERTEX_STRIDE),
            (&self.finish_stages[1], false, Some(VERTEX_STRIDE), SKINNED_STRIDE),
        ];
        let mut made = [PipelineId(0); 3];
        for (slot, (vertex, rows, skin, vertex_stride)) in made.iter_mut().zip(stages) {
            *slot = self.device.create_pipeline(&PipelineDesc {
                vertex,
                fragment: Some(&self.depth_cut_stage),
                vertex_stride,
                normal_offset: Some(NORMAL_OFFSET),
                uv_offset: Some(12),
                draw_constants: DRAW_CONSTANTS,
                rows,
                skin,
                blend: None,
                own: false,
                finish: true,
                cut: true,
                show: false,
                depth_only: true,
                depth_equal: false,
            })?;
        }
        self.depth_cut_pipelines = Some(made);
        Ok(made)
    }

    /// The `depth_equal` scene colour-pass pipelines (alone, rows, skin), created lazily.
    fn depth_equal_scene(&mut self) -> Result<[PipelineId; 3]> {
        if let Some(made) = self.depth_equal_scene {
            return Ok(made);
        }
        let stages = [
            (&self.scene_vertex, &self.scene_fragment, false, None, VERTEX_STRIDE),
            (&self.finish_stages[0], &self.scene_rows_fragment, true, None, VERTEX_STRIDE),
            (&self.finish_stages[1], &self.scene_fragment, false, Some(VERTEX_STRIDE), SKINNED_STRIDE),
        ];
        let mut made = [PipelineId(0); 3];
        for (slot, (vertex, fragment, rows, skin, vertex_stride)) in made.iter_mut().zip(stages) {
            *slot = self.device.create_pipeline(&PipelineDesc {
                vertex,
                fragment: Some(fragment),
                vertex_stride,
                normal_offset: Some(NORMAL_OFFSET),
                uv_offset: Some(12),
                draw_constants: DRAW_CONSTANTS,
                rows,
                skin,
                blend: None,
                own: false,
                finish: false,
                cut: false,
                show: false,
                depth_only: false,
                depth_equal: true,
            })?;
        }
        self.depth_equal_scene = Some(made);
        Ok(made)
    }

    /// The pipeline that draws with a game's surface stage, made when the
    /// stage is first drawn. A device that will not take the stage's words
    /// refuses here, and the frame with it; one that will not make the
    /// pipeline ends the renderer when the frame draws with it.
    fn stage(&mut self, stage: &fresco_3d::Stage, depth_equal: bool) -> Result<PipelineId> {
        let map = if depth_equal { &self.staged_depth_equal } else { &self.staged };
        if let Some(pipeline) = map.get(&stage.asset) {
            return Ok(*pipeline);
        }
        let distinct = self.staged.len()
            + self.staged_depth_equal.keys().filter(|k| !self.staged.contains_key(*k)).count();
        if !self.staged.contains_key(&stage.asset)
            && !self.staged_depth_equal.contains_key(&stage.asset)
            && distinct >= MAX_STAGE_PIPELINES
        {
            return Err(Error::Invalid("more surface stages than a renderer keeps"));
        }
        let pipeline = self.device.create_pipeline(&PipelineDesc {
            vertex: &self.scene_vertex,
            fragment: Some(&stage.words),
            vertex_stride: VERTEX_STRIDE,
            normal_offset: Some(NORMAL_OFFSET),
            uv_offset: Some(12),
            draw_constants: DRAW_CONSTANTS,
            rows: false,
            skin: None,
            blend: None,
            own: true,
            finish: false,
            cut: false,
            show: false,
            depth_only: false,
            depth_equal,
        })?;
        if depth_equal {
            self.staged_depth_equal.insert(stage.asset, pipeline);
        } else {
            self.staged.insert(stage.asset, pipeline);
        }
        Ok(pipeline)
    }

    /// The pipelines and meshes particles are drawn with, made once.
    fn sprays(&mut self) -> Result<&Sprays> {
        if self.sprays.is_none() {
            let [vertex, fragment, show_vertex, show_fragment] = &self.spray_stages;
            let device = &mut self.device;
            let mut blending = |blend| {
                device.create_pipeline(&PipelineDesc {
                    vertex,
                    fragment: Some(fragment),
                    vertex_stride: VERTEX_STRIDE,
                    normal_offset: None,
                    uv_offset: Some(12),
                    draw_constants: PARTICLE_CONSTANTS,
                    rows: true,
                    skin: None,
                    blend: Some(blend),
                    own: false,
                    finish: false,
                    cut: false,
                    show: false,
                    depth_only: false,
                    depth_equal: false,
                })
            };
            let (add, over) = (blending(Blend::Add)?, blending(Blend::Over)?);
            let show = match device.create_pipeline(&PipelineDesc {
                vertex: show_vertex,
                fragment: Some(show_fragment),
                vertex_stride: VERTEX_STRIDE,
                normal_offset: None,
                uv_offset: Some(12),
                draw_constants: 0,
                rows: false,
                skin: None,
                blend: None,
                own: false,
                finish: false,
                cut: false,
                show: true,
                depth_only: false,
                depth_equal: false,
            }) {
                Ok(show) => Some(show),
                Err(Error::Unsupported(_)) => None,
                Err(e) => return Err(e),
            };
            let mut mesh = |positions: &[[f32; 3]], uvs: &[[f32; 2]], indices: &[u32]| -> Result<(BufferId, BufferId)> {
                Ok((
                    device.create_buffer(BufferUse::Vertex, &vertices(positions, uvs, &[], &[]))?,
                    device.create_buffer(BufferUse::Index, &bytes_of(indices.iter().map(|i| i.to_le_bytes())))?,
                ))
            };
            // The square's texture runs from its top left as the eye sees it.
            let square = mesh(
                &[[-0.5, -0.5, 0.], [0.5, -0.5, 0.], [0.5, 0.5, 0.], [-0.5, 0.5, 0.]],
                &[[0., 1.], [1., 1.], [1., 0.], [0., 0.]],
                &[0, 1, 2, 0, 2, 3],
            )?;
            let screen =
                mesh(&[[-1., -1., 0.], [3., -1., 0.], [-1., 3., 0.]], &[[0., 0.], [2., 0.], [0., 2.]], &[0, 1, 2])?;
            self.sprays = Some(Sprays { add, over, show, square, screen });
        }
        self.sprays.as_ref().ok_or(Error::Invalid("particles"))
    }

    /// The draws of the scene's particles, each emitter's as one, in the
    /// scene's order; their rows are put on the device, relative to the eye.
    fn spray(&mut self, snapshot: &Snapshot, clip: &[[f64; 4]; 4], uploaded: &mut u64) -> Result<Vec<Draw>> {
        let mut draws = Vec::new();
        if snapshot.emitters.is_empty() {
            return Ok(draws);
        }
        if self.readback.is_shown_target() && self.sprays()?.show.is_none() {
            self.unshown = self.unshown.saturating_add(1);
            return Ok(draws);
        }
        let (add, over, square) = {
            let sprays = self.sprays()?;
            (sprays.add, sprays.over, sprays.square)
        };
        let eye = snapshot.camera.origin;
        let (right, up, _) = fresco_3d::facing(&snapshot.camera);
        let from_eye: Rows = std::array::from_fn(|k| std::array::from_fn(|c| match c {
            3 => f64::from(eye[k]),
            c if c == k => 1.,
            _ => 0.,
        }));
        let drawn = fresco_3d::sprayed(snapshot.emitters.iter().map(|e| &e.params), &snapshot.camera);
        for (emitter, particles) in snapshot.emitters.iter().zip(drawn) {
            let ceiling = emitter.params.ceiling as usize;
            let count = u32::try_from(particles.len().min(ceiling)).map_err(|_| Error::Invalid("particles"))?;
            if count == 0 {
                continue;
            }
            // Always the ceiling's rows, so that the buffer is made once.
            let mut bytes = Vec::with_capacity(ceiling * ROW_BYTES as usize);
            for p in particles.iter().take(ceiling) {
                for k in 0..3 {
                    let centre = (f64::from(p.centre[k]) - f64::from(eye[k])) as f32;
                    for x in [right[k] * p.size, up[k] * p.size, 0., centre] {
                        bytes.extend_from_slice(&x.to_le_bytes());
                    }
                }
                bytes.extend_from_slice(&p.tint);
            }
            bytes.resize(ceiling * ROW_BYTES as usize, 0);
            let (buffer, _) = hold(
                &mut self.device,
                &mut self.sprayed,
                BufferUse::Rows,
                ROW_BYTES as usize,
                emitter.node,
                bytes,
                self.frame,
                uploaded,
            )?;
            let texture = match &emitter.texture {
                None => None,
                Some(texture) => Some(self.texture(texture, uploaded)?),
            };
            let mut constants = Vec::with_capacity(PARTICLE_CONSTANTS as usize);
            matrix(clip, &from_eye, &mut constants);
            for x in [if emitter.params.soft { 1f32 } else { 0. }, 0., 0., 0.] {
                constants.extend_from_slice(&x.to_le_bytes());
            }
            draws.push(Draw {
                vertices: square.0,
                indices: square.1,
                index_count: 6,
                constants,
                texture,
                pipeline: Some(if emitter.params.blend == fresco_3d::BLEND_OVER { over } else { add }),
                rows: Some(crate::device::Rows { buffer, first: 0, count }),
                joints: None,
                own: None,
            });
        }
        Ok(draws)
    }

    /// The device's copy of a scene's texture, made when first seen.
    fn texture(&mut self, texture: &Arc<Texture>, uploaded: &mut u64) -> Result<TextureId> {
        self.texture_as(texture, Reading::Colour, uploaded)
    }

    /// A scene's texture on the device, held one way. One image may be
    /// held in each way at once.
    fn texture_as(&mut self, texture: &Arc<Texture>, held: Reading, uploaded: &mut u64) -> Result<TextureId> {
        let key = (Arc::as_ptr(texture) as usize, held);
        if !self.textures.contains_key(&key) {
            let id = match held {
                Reading::Colour => {
                    *uploaded += texture.rgba.len() as u64;
                    self.device.create_texture(texture.width, texture.height, &texture.rgba)?
                }
                Reading::Levels { plain } => {
                    let levels = texture.levels(plain);
                    let levels: Vec<_> = levels.levels.iter().map(|(w, h, texels)| (*w, *h, texels.as_slice())).collect();
                    *uploaded += levels.iter().map(|(_, _, texels)| texels.len() as u64).sum::<u64>();
                    self.device.create_texture_levels(plain, &levels)?
                }
            };
            self.textures.insert(key, (texture.clone(), id, 0));
        }
        let entry = self.textures.get_mut(&key).ok_or(Error::Invalid("texture"))?;
        entry.2 = self.frame;
        Ok(entry.1)
    }

    /// What a draw of a placement with a finish names beside its mesh:
    /// the pipelines of a finish, the group of its five textures and its
    /// numbers, each made once and kept while frames draw it.
    fn finished(
        &mut self,
        base: Option<&Arc<Texture>>,
        finish: &fresco_3d::Finish,
        how: How,
        uploaded: &mut u64,
    ) -> Result<([PipelineId; 3], Option<TextureId>, BufferId)> {
        // A finish that names no texture is drawn by stages that read
        // none: the same picture, since each would have read white.
        let bare = base.is_none()
            && finish.metallic_roughness.is_none()
            && finish.normal.is_none()
            && finish.occlusion.is_none()
            && finish.emissive_texture.is_none();
        // A cut-out reads its texture's alpha, so it has one.
        let slot = match (how, bare) {
            (How::Sheer, false) => 3,
            (How::Sheer, true) => 4,
            (How::Cut(_), false) => 2,
            (_, bare) => usize::from(bare),
        };
        let use_depth_equal = self.depth_prepass && !self.visbuf && slot < 3;
        let cached = if use_depth_equal {
            self.finish_depth_equal[slot]
        } else {
            self.finish[slot]
        };
        let pipelines = match cached {
            Some(pipelines) => pipelines,
            None => {
                let [rows_vertex, skin_vertex, textured, textured_rows, bare_fragment, bare_rows] = &self.finish_stages;
                let [cut, cut_rows, sheer, sheer_rows, bare_sheer, bare_sheer_rows, ..] = &self.alpha_stages;
                let (fragment, rows_fragment) = match slot {
                    0 => (textured, textured_rows),
                    1 => (bare_fragment, bare_rows),
                    2 => (cut, cut_rows),
                    3 => (sheer, sheer_rows),
                    _ => (bare_sheer, bare_sheer_rows),
                };
                let stages = [
                    (&self.scene_vertex, fragment, false, None, VERTEX_STRIDE),
                    (rows_vertex, rows_fragment, true, None, VERTEX_STRIDE),
                    (skin_vertex, fragment, false, Some(VERTEX_STRIDE), SKINNED_STRIDE),
                ];
                let mut made = [PipelineId(0); 3];
                for (made, (vertex, fragment, rows, skin, vertex_stride)) in made.iter_mut().zip(stages) {
                    *made = self.device.create_pipeline(&PipelineDesc {
                        vertex,
                        fragment: Some(fragment),
                        vertex_stride,
                        normal_offset: Some(NORMAL_OFFSET),
                        uv_offset: Some(12),
                        draw_constants: DRAW_CONSTANTS,
                        rows,
                        skin,
                        // A blended finish hands on its colour times how
                        // much of it is there.
                        blend: (slot >= 3).then_some(Blend::Over),
                        own: false,
                        finish: true,
                        cut: false,
                        show: false,
                        depth_only: false,
                        depth_equal: use_depth_equal,
                    })?;
                }
                if use_depth_equal {
                    self.finish_depth_equal[slot] = Some(made);
                } else {
                    self.finish[slot] = Some(made);
                }
                made
            }
        };
        let mut members = [None; 5];
        let named = [
            (base, false),
            (finish.metallic_roughness.as_ref(), true),
            (finish.normal.as_ref(), true),
            (finish.occlusion.as_ref(), true),
            (finish.emissive_texture.as_ref(), false),
        ];
        for (slot, (texture, plain)) in members.iter_mut().zip(named) {
            if let Some(texture) = texture {
                *slot = Some(self.texture_as(texture, Reading::Levels { plain }, uploaded)?);
            }
        }
        let group = match self.groups.get_mut(&members) {
            _ if bare => None,
            Some((group, seen)) => {
                *seen = self.frame;
                Some(*group)
            }
            None => {
                let group = self.device.create_texture_group(members)?;
                self.groups.insert(members, (group, self.frame));
                Some(group)
            }
        };
        let numbers = [
            finish.metallic,
            finish.roughness,
            finish.normal_scale,
            finish.occlusion_strength,
            finish.emissive[0],
            finish.emissive[1],
            finish.emissive[2],
            if finish.normal.is_some() { 1.0 } else { 0.0 },
            finish.opacity,
            match how {
                How::Cut([_, cutoff]) => cutoff,
                _ => 0.0,
            },
            0.0,
            0.0,
            // Which of its textures it names beside the normal's: the
            // stage reads no other, since each would read white.
            if finish.metallic_roughness.is_some() { 1.0 } else { 0.0 },
            if finish.occlusion.is_some() { 1.0 } else { 0.0 },
            if finish.emissive_texture.is_some() { 1.0 } else { 0.0 },
            if base.is_some() { 1.0 } else { 0.0 },
        ];
        let key = numbers.map(f32::to_bits);
        let own = match self.finishes.get_mut(&key) {
            Some((own, seen)) => {
                *seen = self.frame;
                *own
            }
            None => {
                let bytes: Vec<u8> = numbers.iter().flat_map(|x| x.to_le_bytes()).collect();
                *uploaded += bytes.len() as u64;
                let own = self.device.create_buffer(BufferUse::Own, &bytes)?;
                self.finishes.insert(key, (own, self.frame));
                own
            }
        };
        Ok((pipelines, group, own))
    }

    /// The shadow pipelines of a cut-out, made when a scene first has one.
    fn cut_shadows(&mut self) -> Result<[PipelineId; 3]> {
        if let Some(made) = self.cut_shadows {
            return Ok(made);
        }
        let [.., vertex, rows_vertex, skin_vertex, fragment] = &self.alpha_stages;
        let stages =
            [(vertex, false, None, VERTEX_STRIDE), (rows_vertex, true, None, VERTEX_STRIDE), (skin_vertex, false, Some(VERTEX_STRIDE), SKINNED_STRIDE)];
        let mut made = [PipelineId(0); 3];
        for (slot, (vertex, rows, skin, vertex_stride)) in made.iter_mut().zip(stages) {
            *slot = self.device.create_pipeline(&PipelineDesc {
                vertex,
                fragment: Some(fragment),
                vertex_stride,
                normal_offset: None,
                uv_offset: Some(12),
                draw_constants: CUT_SHADOW_CONSTANTS,
                rows,
                skin,
                blend: None,
                own: false,
                finish: false,
                cut: true,
                show: false,
                depth_only: false,
                depth_equal: false,
            })?;
        }
        self.cut_shadows = Some(made);
        Ok(made)
    }

    /// Put a batch's rows on the device, sending only what changed, and
    /// give its unit, the last one, their buffer.
    fn hold_rows(&mut self, node: u32, bytes: Vec<u8>, units: &mut [Unit], uploaded: &mut u64) -> Result<()> {
        let count = u32::try_from(bytes.len() / ROW_BYTES as usize).map_err(|_| Error::Invalid("rows"))?;
        let held =
            hold(&mut self.device, &mut self.batches, BufferUse::Rows, ROW_BYTES as usize, node, bytes, self.frame, uploaded)?;
        if let Some(unit) = units.last_mut() {
            unit.rows = Some((held.0, count, held.1));
        }
        Ok(())
    }

    /// Put a pose's joints on the device, sending only what changed, and
    /// give the unit of the model it moves, the last one, their buffer.
    fn hold_pose(&mut self, node: u32, pose: &fresco_3d::Pose, units: &mut [Unit], uploaded: &mut u64) -> Result<()> {
        // Two models may share a pose: its joints were seen to this frame.
        let held = match self.poses.get(&node).filter(|held| held.frame == self.frame) {
            Some(held) => (held.buffer, held.version),
            None => {
                let bytes = pose.joints.iter().flatten().flatten().flat_map(|v| v.to_le_bytes()).collect();
                hold(&mut self.device, &mut self.poses, BufferUse::Joints, JOINT_BYTES as usize, node, bytes, self.frame, uploaded)?
            }
        };
        if let Some(unit) = units.last_mut() {
            unit.joints = Some(held);
        }
        Ok(())
    }

    pub fn device(&self) -> &D {
        &self.device
    }
    /// For the probe test of `tests/reference.rs` only.
    #[doc(hidden)]
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    pub fn render(&mut self, snapshot: &Snapshot) -> Result<Frame> {
        let made = self.device.pipelines_made();
        let began = std::time::Instant::now();
        let drawn = self.render_as_asked(snapshot)?;
        if let Some((frames, longest)) = &mut self.longest {
            *frames += 1;
            let micros = u64::try_from(began.elapsed().as_micros()).unwrap_or(u64::MAX);
            longest.push(Longest { micros, frame: *frames, made: self.device.pipelines_made() - made });
            longest.sort_by_key(|frame| std::cmp::Reverse(frame.micros));
            longest.truncate(LONGEST);
        }
        Ok(drawn)
    }

    fn render_as_asked(&mut self, snapshot: &Snapshot) -> Result<Frame> {
        if let Some(mut probe) = self.probe.take() {
            let drawn = self.draw_probing(&mut probe, snapshot);
            self.probe = Some(probe);
            return drawn;
        }
        let Some(block) = self.compare.as_ref().map(|(block, _)| *block) else {
            return self.draw(snapshot);
        };
        let shown = (self.frame / block) % 2 == 1;
        let first = self.frame % block < 3;
        self.set_readback(if shown { Readback::Shown } else { Readback::Check });
        let began = std::time::Instant::now();
        let frame = self.draw(snapshot)?;
        let took = u64::try_from(began.elapsed().as_micros()).unwrap_or(u64::MAX);
        if let (false, Some((_, times))) = (first, self.compare.as_mut()) {
            // A measurement of a few thousand frames, not a history.
            if times[usize::from(shown)].len() < 1 << 16 {
                times[usize::from(shown)].push(took);
            }
        }
        Ok(frame)
    }

    fn draw(&mut self, snapshot: &Snapshot) -> Result<Frame> {
        let frame_t0 = std::time::Instant::now();
        self.frame += 1;
        let clip = clip_from_world(&snapshot.camera)?;
        let eye = snapshot.camera.origin;
        let env = snapshot.environment.radiance;
        let mut uploaded = 0u64;
        let total_placements = snapshot.surfaces.len() + snapshot.geometry.len();
        // One entry per placement, in id order: its buffers, where it is,
        // its box in mesh space and its reflectance.
        let mut placed: Vec<(BufferId, BufferId, u32, Rows, [[f32; 3]; 2], [f32; 3])> =
            Vec::with_capacity(total_placements);
        // The draws those make, in the same order: a batch's rows are one.
        let mut units: Vec<Unit> = Vec::new();
        // The texture of each placement, in the same order.
        let mut textured: Vec<Option<TextureId>> = Vec::with_capacity(total_placements);
        // Small meshes are a few hundred bytes and are not retained between
        // frames; they are sent again each time and released after the pass.
        let mut transient = Vec::new();
        let result = (|| {
            for (mesh, surface) in &snapshot.surfaces {
                let vertices = vertices(&mesh.positions, &[], &[], &[]);
                let indices = bytes_of(
                    mesh.triangles.iter().flatten().map(|i| u32::from(*i).to_le_bytes()),
                );
                let index_count =
                    u32::try_from(indices.len() / 4).map_err(|_| Error::Invalid("index count"))?;
                uploaded += (vertices.len() + indices.len()) as u64;
                let vertices = self.device.create_buffer(BufferUse::Vertex, &vertices)?;
                transient.push(vertices);
                let indices = self.device.create_buffer(BufferUse::Index, &indices)?;
                transient.push(indices);
                let bounds = bounds_of(mesh.positions.iter());
                units.push(Unit { first: placed.len(), rows: None, joints: None });
                placed.push((vertices, indices, index_count, IDENTITY, bounds, surface.reflectance));
                textured.push(None);
            }
            // Whether this frame brings a mesh to the device.
            let mut brings = false;
            // The rows of the batch being read, and which batch.
            let mut open: Option<(u32, Vec<u8>)> = None;
            for placement in &snapshot.geometry {
                let key = Arc::as_ptr(&placement.geometry) as usize;
                let (held_vertices, held_indices, held_index_count, held_bounds) =
                    if let Some(held) = self.held.get_mut(&key) {
                        held.frame = self.frame;
                        (held.vertices, held.indices, held.index_count, held.bounds)
                    } else {
                        brings = true;
                        let g = &placement.geometry;
                        let vertices = vertices(&g.positions, &g.uvs, &g.normals, &g.skin);
                        let indices = bytes_of(g.triangles.iter().flatten().map(|i| i.to_le_bytes()));
                        let index_count = u32::try_from(indices.len() / 4)
                            .map_err(|_| Error::Invalid("index count"))?;
                        uploaded += (vertices.len() + indices.len()) as u64;
                        let vertices = self.device.create_buffer(BufferUse::Vertex, &vertices)?;
                        let indices = match self.device.create_buffer(BufferUse::Index, &indices) {
                            Ok(indices) => indices,
                            Err(e) => {
                                self.device.destroy_buffer(vertices);
                                return Err(e);
                            }
                        };
                        let bounds = bounds_of(g.positions.iter());
                        self.held.insert(
                            key,
                            Held {
                                _geometry: placement.geometry.clone(),
                                vertices,
                                indices,
                                index_count,
                                bounds,
                                frame: self.frame,
                            },
                        );
                        (vertices, indices, index_count, bounds)
                    };
                let rows =
                    placement.world_from_mesh.map_or(IDENTITY, |r| r.map(|row| row.map(f64::from)));
                // A batch's rows follow one another: the first opens a
                // unit, and each adds its row to what the device will hold.
                match (&placement.batch, &mut open) {
                    (Some(row), Some((node, bytes))) if *node == row.node && row.row != 0 => {
                        row_bytes(placement, row, bytes);
                    }
                    (Some(row), _) => {
                        if let Some((node, bytes)) = open.take() {
                            self.hold_rows(node, bytes, &mut units, &mut uploaded)?;
                        }
                        units.push(Unit { first: placed.len(), rows: None, joints: None });
                        let mut bytes = Vec::with_capacity((ROW_BYTES as usize) * 8);
                        row_bytes(placement, row, &mut bytes);
                        open = Some((row.node, bytes));
                    }
                    (None, _) => {
                        if let Some((node, bytes)) = open.take() {
                            self.hold_rows(node, bytes, &mut units, &mut uploaded)?;
                        }
                        units.push(Unit { first: placed.len(), rows: None, joints: None });
                    }
                }
                if let Some((node, pose)) = &placement.pose {
                    self.hold_pose(*node, pose, &mut units, &mut uploaded)?;
                }
                let named = usize::try_from(placement.geometry.joints).unwrap_or(usize::MAX);
                let bounds = match &placement.pose {
                    Some((_, pose)) => posed_bounds(held_bounds, pose.joints.get(..named).unwrap_or(&pose.joints)),
                    None => held_bounds,
                };
                // A batch's draw carries its material's colour; each row's
                // tint is in its row.
                let reflectance = placement.batch.map_or(placement.surface.reflectance, |row| row.base);
                placed.push((
                    held_vertices,
                    held_indices,
                    held_index_count,
                    rows,
                    bounds,
                    reflectance,
                ));
                // A finish holds its base colour with its other textures,
                // levels and all, and reads nothing through this one.
                textured.push(match &placement.texture {
                    Some(texture) if placement.finish.is_none() => Some(self.texture(texture, &mut uploaded)?),
                    _ => None,
                });
            }

            if let Some((node, bytes)) = open.take() {
                self.hold_rows(node, bytes, &mut units, &mut uploaded)?;
            }
            // How each unit's finish has it drawn, and what its draws name
            // for it: its pipelines, the group of its textures in place of
            // its one, and its numbers.
            let mut dressed = Vec::with_capacity(units.len());
            for unit in &units {
                let placement = unit.first.checked_sub(snapshot.surfaces.len()).and_then(|i| snapshot.geometry.get(i));
                dressed.push(match placement.and_then(|placed| placed.finish.as_ref().map(|finish| (placed, finish))) {
                    Some((placed, finish)) => {
                        let how = match (finish.alpha, &placed.texture) {
                            (fresco_3d::Alpha::Opaque, _) => How::Solid,
                            (fresco_3d::Alpha::Blended, _) => How::Sheer,
                            (fresco_3d::Alpha::Cut(cutoff), Some(_)) => How::Cut([finish.opacity, cutoff]),
                            // Without a texture its alpha is one number.
                            (fresco_3d::Alpha::Cut(cutoff), None) if finish.opacity < cutoff => How::Absent,
                            (fresco_3d::Alpha::Cut(_), None) => How::Solid,
                        };
                        match how {
                            How::Absent => (how, None),
                            _ => (how, Some(self.finished(placed.texture.as_ref(), finish, how, &mut uploaded)?)),
                        }
                    }
                    None => (How::Solid, None),
                });
            }
            let cut_shadows = match dressed.iter().any(|(how, _)| matches!(how, How::Cut(_))) {
                true => Some(self.cut_shadows()?),
                false => None,
            };
            // What each unit can shadow from: a placement's box where it is,
            // or the box of all a batch's rows, already in world space.
            let boxes: Vec<_> = (0..units.len())
                .map(|u| {
                    let end = units.get(u + 1).map_or(placed.len(), |next| next.first);
                    let of = &placed[units[u].first..end];
                    match (units[u].rows, of) {
                        (None, [one]) => (one.4, one.3),
                        _ => (bounds_in_world(of), IDENTITY),
                    }
                })
                .collect();
            let view = snapshot
                .sun
                .as_ref()
                .and_then(|sun| {
                    let near = self.shadow_distance.and_then(|d| {
                        let (centre, raw) = seen_sphere(&snapshot.camera, d)?;
                        let radius = settled_radius(raw, self.shadow_radius);
                        self.shadow_radius = Some(radius);
                        Some(((centre, radius), d))
                    });
                    sun_view(sun, &boxes, self.shadow_side, near)
                });
            let cut = view.as_ref().map_or(0, |view| view.cut);
            if cut != self.shadow_cut {
                self.shadow_cut = cut;
                if cut > 0 {
                    eprintln!(
                        "ludus-render: {cut} shadow casters reach more than {SHADOW_REACH} radii towards the sun; the part beyond casts no shadow"
                    );
                }
            }
            // Without a sun the map is never read, but a scene pass may only
            // name a target that has been drawn once.
            // What casts into a map whose clip space `clip` gives: every
            // unit that is there and not blended, or those `casts` names.
            let shadow_pipeline = self.shadow_pipeline;
            let shadow_pipelines = [shadow_pipeline, self.shadow_rows_pipeline, self.shadow_skin_pipeline];
            // What a unit's shadow is drawn with.
            let caster = |unit: &Unit, how: &How| {
                let which = match (unit.rows, unit.joints) {
                    (Some(_), _) => 1,
                    (None, Some(_)) => 2,
                    (None, None) => 0,
                };
                match (how, cut_shadows) {
                    (How::Cut(_), Some(cut)) => cut[which],
                    _ => shadow_pipelines[which],
                }
            };
            let casters: Vec<PipelineId> = match snapshot.sun.is_some() || snapshot.lights.iter().any(|light| light.shadow == 1) {
                true => units
                    .iter()
                    .zip(&dressed)
                    .filter(|(_, (how, _))| !matches!(how, How::Sheer | How::Absent))
                    .map(|(unit, (how, _))| caster(unit, how))
                    .collect(),
                false => Vec::new(),
            };
            let casting = |clip: &[[f64; 4]; 4], casts: Option<&[bool]>| -> Vec<Draw> {
                units
                        .iter()
                        .enumerate()
                        .zip(&dressed)
                        // A blended surface casts no shadow, and one that
                        // is absent none.
                        .filter(|((number, _), (how, _))| casts.is_none_or(|casts| casts[*number]) && !matches!(how, How::Sheer | How::Absent))
                        .map(|((_, unit), (how, finished))| {
                            let (vertices, indices, index_count, rows, _, _) = &placed[unit.first];
                            let mut constants = Vec::with_capacity(CUT_SHADOW_CONSTANTS as usize);
                            // A batch's rows place its mesh; the draw adds nothing.
                            matrix(clip, if unit.rows.is_some() { &IDENTITY } else { rows }, &mut constants);
                            // A cut-out's shadow is cut as its colour is:
                            // by its base texture, the first of its group.
                            let group = match (how, finished) {
                                (How::Cut(numbers), Some((_, group, _))) => {
                                    constants.extend([numbers[0], numbers[1], 0.0, 0.0].iter().flat_map(|x| x.to_le_bytes()));
                                    *group
                                }
                                _ => None,
                            };
                            Draw {
                                vertices: *vertices,
                                indices: *indices,
                                index_count: *index_count,
                                constants,
                                texture: group,
                                // The pass's own needs no name.
                                pipeline: Some(caster(unit, how)).filter(|own| *own != shadow_pipeline),
                                rows: unit.rows.map(|(buffer, count, _)| crate::device::Rows { buffer, first: 0, count }),
                                joints: unit.joints.map(|(buffer, _)| buffer),
                                own: None,
                            }
                        })
                        .collect()
            };
            // A draw's rows, with the version of what their buffer held.
            let versions: HashMap<BufferId, (BufferId, u32, u64)> =
                units.iter().filter_map(|u| u.rows).map(|r| (r.0, r)).collect();
            let poses: HashMap<BufferId, (BufferId, u64)> =
                units.iter().filter_map(|u| u.joints).map(|j| (j.0, j)).collect();
            let read = |draws: &[Draw]| -> Vec<ShadowRead> {
                draws
                    .iter()
                    .map(|d| {
                        let rows = d.rows.and_then(|r| versions.get(&r.buffer).copied());
                        let joints = d.joints.and_then(|j| poses.get(&j).copied());
                        (d.vertices, d.indices, d.index_count, d.constants.clone(), d.texture, d.pipeline, rows, joints)
                    })
                    .collect()
            };
            // The spots that cast shadows, each into a map of its own:
            // drawn when what it would hold is not what it holds.
            let mut spot_shadows = [None; crate::device::MAX_SPOT_SHADOWS];
            let shadowed = snapshot.lights.iter().filter(|light| light.shadow == 1).take(spot_shadows.len());
            for (slot, light) in shadowed.enumerate() {
                let draws = casting(&spot_clip(light, [0.0; 3]), None);
                let reads = read(&draws);
                if self.spot_maps.len() <= slot {
                    self.spot_maps.push((self.device.create_shadow_target(SPOT_SHADOW_SIDE)?, Vec::new(), false));
                }
                let target = self.spot_maps[slot].0;
                if self.spot_maps[slot].2 && self.spot_maps[slot].1 == reads {
                    self.shadow_passes.1 += 1;
                } else {
                    self.spot_maps[slot].2 = false;
                    self.device.render(&Pass {
                        pipeline: self.shadow_pipeline,
                        shadow: target,
                        clear: [0.; 4],
                        frame_constants: &[],
                        draws: &draws,
                        show: None,
                        lights: None,
                        far_shadows: [None; 2],
                        depth_prepass: &[],
                    })?;
                    self.spot_maps[slot].1 = reads;
                    self.spot_maps[slot].2 = true;
                    self.shadow_passes.0 += 1;
                }
                spot_shadows[slot] = Some(target);
            }
            // The sun's further maps: while the map before fades out
            // short of something the eye sees, one more, fitted to what
            // the eye sees that much further.
            //
            // Making one takes many times as long as drawing it, so it is
            // made before it is drawn with: as soon as what is seen, or
            // what a new mesh comes with, lies that far off, though the map
            // before may hold all of it until something moves away.
            let mut further: Vec<SunView> = Vec::new();
            let mut far_shadows = [None; 2];
            let [placed_to, seen_to] = reaches(&snapshot.camera, &boxes);
            let mut held_to = 1.0;
            for (slot, times) in FAR_MAPS.iter().enumerate() {
                let (Some(sun), Some(distance)) = (&snapshot.sun, self.shadow_distance) else { break };
                let fades = (1.0 - SHADOW_FADE) * distance * held_to;
                held_to = *times;
                if seen_to <= fades && !(brings && placed_to > fades) {
                    break;
                }
                let fresh = self.far_maps.len() <= slot;
                if fresh {
                    self.far_maps.push((self.device.create_shadow_target(self.shadow_side)?, Vec::new(), false));
                    // At most once a map: which slow frame this was.
                    if !brings {
                        eprintln!("ludus-render: the sun's further map {} made in frame {}, which brought no mesh", slot + 1, self.frame);
                    }
                }
                let before = if slot == 0 { view.as_ref() } else { further.get(slot - 1) };
                if seen_to <= fades || before.is_none_or(|before| before.fade == [0.0; 2]) {
                    // Drawn empty once, so that a device has done all that a
                    // new target takes.
                    if fresh {
                        self.device.render(&Pass {
                            pipeline: self.shadow_pipeline,
                            shadow: self.far_maps[slot].0,
                            clear: [0.; 4],
                            frame_constants: &[],
                            draws: &[],
                            show: None,
                            lights: None,
                            far_shadows: [None; 2],
                            depth_prepass: &[],
                        })?;
                        self.far_maps[slot].2 = true;
                        self.shadow_passes.0 += 1;
                    }
                    continue;
                }
                let distance = distance * times;
                let Some((centre, raw)) = seen_sphere(&snapshot.camera, distance) else { break };
                let radius = settled_radius(raw, self.far_radii[slot]);
                self.far_radii[slot] = Some(radius);
                let Some(next) = sun_view(sun, &boxes, self.shadow_side, Some(((centre, radius), distance))) else { break };
                let draws = casting(&next.rows, Some(&next.casts));
                let reads = read(&draws);
                let target = self.far_maps[slot].0;
                if self.far_maps[slot].2 && self.far_maps[slot].1 == reads {
                    self.shadow_passes.1 += 1;
                } else {
                    self.far_maps[slot].2 = false;
                    self.device.render(&Pass {
                        pipeline: self.shadow_pipeline,
                        shadow: target,
                        clear: [0.; 4],
                        frame_constants: &[],
                        draws: &draws,
                        show: None,
                        lights: None,
                        far_shadows: [None; 2],
                        depth_prepass: &[],
                    })?;
                    self.far_maps[slot].1 = reads;
                    self.far_maps[slot].2 = true;
                    self.shadow_passes.0 += 1;
                }
                far_shadows[slot] = Some(target);
                further.push(next);
            }
            if view.is_some() || !self.shadow_drawn {
                let draws: Vec<Draw> = match &view {
                    Some(view) => casting(&view.rows, Some(&view.casts)),
                    None => Vec::new(),
                };
                let reads = read(&draws);
                if self.shadow_drawn && reads == self.shadow_holds {
                    self.shadow_passes.1 += 1;
                } else {
                    self.shadow_drawn = false;
                    self.device.render(&Pass {
                        pipeline: self.shadow_pipeline,
                        shadow: self.shadow,
                        clear: [0.; 4],
                        frame_constants: &[],
                        draws: &draws,
                        show: None,
                        lights: None,
                        far_shadows: [None; 2],
                        depth_prepass: &[],
                    })?;
                    self.shadow_holds = reads;
                    self.shadow_drawn = true;
                    self.shadow_passes.0 += 1;
                }
            }

            let has_prepass_casters = self.depth_prepass
                && !self.visbuf
                && dressed.iter().any(|(how, _)| !matches!(how, How::Sheer | How::Absent));
            let prepass_pipes = if has_prepass_casters {
                Some((self.depth_only_pipelines()?, self.depth_equal_scene()?))
            } else {
                None
            };
            let depth_cut_pipes = if has_prepass_casters
                && dressed.iter().any(|(how, _)| matches!(how, How::Cut(_)))
            {
                Some(self.depth_cut_pipelines()?)
            } else {
                None
            };
            let mut draws = Vec::with_capacity(units.len());
            let mut depth_draws = Vec::new();
            let mut depth_cuts = Vec::new();
            // After everything opaque the cut-outs, then the blended
            // objects by where their first placement is in the scene.
            let mut cuts = Vec::new();
            // The game's stages this frame draws with, by the asset's hash.
            let mut stages: Vec<([u8; 32], PipelineId)> = Vec::new();
            let mut sheer: HashMap<usize, Draw> = HashMap::new();
            for (unit, (how, finished)) in units.iter().zip(dressed) {
                if how == How::Absent {
                    continue;
                }
                let (vertices, indices, index_count, rows, _, reflectance) = &placed[unit.first];
                // Placements are numbered from one; a batch's draw carries
                // its first row's number and the device adds the row's.
                let id = u32::try_from(unit.first + 1).map_err(|_| Error::Invalid("placements"))?;
                let rows = if unit.rows.is_some() { &IDENTITY } else { rows };
                let which = match (unit.rows, unit.joints) {
                    (Some(_), _) => 1,
                    (None, Some(_)) => 2,
                    (None, None) => 0,
                };
                // A placement a game's stage draws: the stage's pipeline,
                // and the numbers it reads as its own.
                let staged = unit
                    .first
                    .checked_sub(snapshot.surfaces.len())
                    .and_then(|i| snapshot.geometry.get(i))
                    .and_then(|placed| placed.stage.as_ref());
                let staged = match staged {
                    Some(staged) => {
                        let pipeline = self.stage(&staged.stage, prepass_pipes.is_some())?;
                        if !stages.iter().any(|(_, drawn)| *drawn == pipeline) {
                            stages.push((staged.stage.asset, pipeline));
                        }
                        let bytes: Vec<u8> = staged.own.iter().flat_map(|x| x.to_le_bytes()).collect();
                        let size = bytes.len();
                        let (own, _) =
                            hold(&mut self.device, &mut self.owned, BufferUse::Own, size, id, bytes, self.frame, &mut uploaded)?;
                        Some((pipeline, own))
                    }
                    None => None,
                };
                if let Some(([alone, rows, skin], group, own)) = finished {
                    let draw_constants = constants(
                        &clip,
                        if unit.rows.is_some() { &IDENTITY } else { &placed[unit.first].3 },
                        eye,
                        *reflectance,
                        id,
                    );
                    let row_range = unit.rows.map(|(buffer, count, _)| crate::device::Rows { buffer, first: 0, count });
                    let joints = unit.joints.map(|(buffer, _)| buffer);
                    match how {
                        How::Sheer => {}
                        How::Cut(_) => {
                            if let Some(depth_cut) = depth_cut_pipes {
                                depth_cuts.push(Draw {
                                    vertices: *vertices,
                                    indices: *indices,
                                    index_count: *index_count,
                                    constants: draw_constants.clone(),
                                    texture: group,
                                    pipeline: Some(depth_cut[which]),
                                    rows: row_range,
                                    joints,
                                    own: Some(own),
                                });
                            }
                        }
                        _ => {
                            if let Some((depth_only, _)) = prepass_pipes {
                                depth_draws.push(Draw {
                                    vertices: *vertices,
                                    indices: *indices,
                                    index_count: *index_count,
                                    constants: draw_constants.clone(),
                                    texture: None,
                                    pipeline: Some(depth_only[which]),
                                    rows: row_range,
                                    joints,
                                    own: None,
                                });
                            }
                        }
                    }
                    let draw = Draw {
                        vertices: *vertices,
                        indices: *indices,
                        index_count: *index_count,
                        constants: draw_constants,
                        texture: group,
                        pipeline: Some(match (unit.rows, unit.joints) {
                            (Some(_), _) => rows,
                            (None, Some(_)) => skin,
                            (None, None) => alone,
                        }),
                        rows: row_range,
                        joints,
                        own: Some(own),
                    };
                    match how {
                        How::Sheer => {
                            sheer.insert(unit.first.saturating_sub(snapshot.surfaces.len()), draw);
                        }
                        How::Cut(_) => cuts.push(draw),
                        _ => draws.push(draw),
                    }
                    continue;
                }
                let draw_constants = constants(&clip, rows, eye, *reflectance, id);
                let row_range = unit.rows.map(|(buffer, count, _)| crate::device::Rows { buffer, first: 0, count });
                let joints = unit.joints.map(|(buffer, _)| buffer);
                if let Some((depth_only, _)) = prepass_pipes {
                    depth_draws.push(Draw {
                        vertices: *vertices,
                        indices: *indices,
                        index_count: *index_count,
                        constants: draw_constants.clone(),
                        texture: None,
                        pipeline: Some(depth_only[which]),
                        rows: row_range,
                        joints,
                        own: None,
                    });
                }
                let (rows_pipe, skin_pipe) = match prepass_pipes {
                    Some((_, de_scene)) => (de_scene[1], de_scene[2]),
                    None => (self.rows_pipeline, self.skin_pipeline),
                };
                draws.push(Draw {
                    vertices: *vertices,
                    indices: *indices,
                    index_count: *index_count,
                    constants: draw_constants,
                    texture: textured[unit.first],
                    pipeline: match (unit.rows, unit.joints) {
                        (Some(_), _) => Some(rows_pipe),
                        (None, Some(_)) => Some(skin_pipe),
                        (None, None) => staged.map(|(pipeline, _)| pipeline),
                    },
                    rows: row_range,
                    joints,
                    own: staged.map(|(_, own)| own),
                });
            }
            draws.append(&mut cuts);
            depth_draws.append(&mut depth_cuts);
            // The blended objects, the farthest first, those beyond the
            // most a frame draws left out. A device that cannot show a
            // frame they were blended into draws no such scene: a
            // surface is not left out of what a person sees.
            let mut blended = 0usize;
            if sheer.is_empty() {
                self.blended_left_out = 0;
            } else {
                if self.readback.is_shown_target() && self.sprays()?.show.is_none() {
                    return Err(Error::Unsupported("showing a frame with blended surfaces: sampling the colour target"));
                }
                {
                    let objects = fresco_3d::blended_objects(snapshot);
                    if objects.left_out != self.blended_left_out {
                        self.blended_left_out = objects.left_out;
                        if objects.left_out > 0 {
                            eprintln!(
                                "ludus-render: {} blended objects beyond the {} a frame draws; the farthest are not drawn",
                                objects.left_out,
                                fresco_3d::MAX_BLENDED
                            );
                        }
                    }
                    for (first, _) in objects.order {
                        if let Some(draw) = sheer.remove(&first) {
                            draws.push(draw);
                            blended += 1;
                        }
                    }
                }
            }
            // Particles after those. A frame anything was blended into is
            // shown by the show pass.
            let sprayed = self.spray(snapshot, &clip, &mut uploaded)?;
            // A scene with an emitter is shown so in every frame, whether or
            // not a particle lives in this one: what the frames are drawn
            // with does not change when the first is born.
            let blends = !snapshot.emitters.is_empty() || blended != 0;
            let show = match (&self.sprays, blends, self.readback.is_shown_target()) {
                (Some(sprays), true, true) if sprays.show.is_some() || !sprayed.is_empty() || blended != 0 => {
                    let pipeline =
                        sprays.show.ok_or(Error::Unsupported("showing a frame with particles: sampling the colour target"))?;
                    Some(Draw {
                        vertices: sprays.screen.0,
                        indices: sprays.screen.1,
                        index_count: 3,
                        constants: Vec::new(),
                        texture: None,
                        pipeline: Some(pipeline),
                        rows: None,
                        joints: None,
                        own: None,
                    })
                }
                _ => None,
            };
            draws.extend(sprayed);
            // Those the scene's emitters and casters will draw with, though
            // this frame has no particle of one or shadow of the other.
            let mut ready: Vec<PipelineId> = Vec::new();
            if let (Some(sprays), true) = (&self.sprays, show.is_some() || self.readback == Readback::Check) {
                let of = |over| if over { sprays.over } else { sprays.add };
                ready.extend(snapshot.emitters.iter().map(|e| of(e.params.blend == fresco_3d::BLEND_OVER)));
            }
            ready.extend(casters);
            ready.sort_unstable();
            ready.dedup();
            self.device.make_ready(&ready, show.is_some())?;
            // Each game's stage by itself, so that a device that will not
            // make one says which.
            for (asset, pipeline) in stages {
                self.device.make_ready(&[pipeline], show.is_some()).map_err(|e| match e {
                    Error::Device(why) => {
                        let name: String = asset.iter().map(|b| format!("{b:02x}")).collect();
                        Error::Device(format!("{why} ({name})"))
                    }
                    other => other,
                })?;
            }
            // The scene's lights, sorted into the cells of this view.
            let table = light_table(snapshot);
            let camera = camera_bits(&snapshot.camera);
            let cells = if snapshot.lights.is_empty() {
                self.lights_left_out = 0;
                None
            } else if let Some(held) = self.cells.as_ref().filter(|held| held.camera == camera && held.lights == snapshot.lights) {
                Some(held.texture)
            } else {
                const TOTAL_CELLS: usize =
                    fresco_3d::CELLS[0] * fresco_3d::CELLS[1] * fresco_3d::CELLS[2];
                let mut texels =
                    Vec::with_capacity(TOTAL_CELLS * fresco_3d::CLUSTER_TEXEL_ROW_BYTES);
                let left_out = fresco_3d::clusters_into_texels(snapshot, &mut texels);
                if left_out != self.lights_left_out {
                    self.lights_left_out = left_out;
                    if left_out > 0 {
                        eprintln!(
                            "ludus-render: {} lights left out of cells of the view that had more than {}",
                            left_out,
                            fresco_3d::MAX_CELL_LIGHTS
                        );
                    }
                }
                let lights = snapshot.lights.clone();
                match self.cells.take() {
                    Some(held) if held.texels == texels => {
                        let texture = held.texture;
                        self.cells = Some(Cells { camera, lights, ..held });
                        Some(texture)
                    }
                    old => {
                        if let Some(old) = old {
                            self.device.destroy_texture(old.texture);
                        }
                        let rows = u32::try_from(TOTAL_CELLS).map_err(|_| Error::Invalid("cells"))?;
                        uploaded += texels.len() as u64;
                        let texture = self.device.create_texture_plain(CELL_TEXELS, rows, &texels)?;
                        self.cells = Some(Cells { texture, texels, camera, lights });
                        Some(texture)
                    }
                }
            };
            let scene_pipeline = match (prepass_pipes, depth_draws.is_empty()) {
                (Some((_, de_scene)), false) => de_scene[0],
                _ => self.pipeline,
            };
            if self.live_quality_sync
                && self
                    .last_budget_sync
                    .is_none_or(|ts| ts.elapsed() >= std::time::Duration::from_secs(1))
            {
                let _ = self.sync_device_target_budget();
                self.last_budget_sync = Some(std::time::Instant::now());
            }
            let decision = self.quality.current_decision();
            let render_extent = (decision.render_width, decision.render_height);
            if render_extent != self.last_applied_render_extent {
                self.device
                    .set_render_scale(render_extent.0, render_extent.1)?;
                self.last_applied_render_extent = render_extent;
            }
            let res = self.device.render(&Pass {
                pipeline: scene_pipeline,
                shadow: self.shadow,
                clear: [env[0], env[1], env[2], 1.0],
                frame_constants: &frame_constants(
                    snapshot,
                    view.as_ref(),
                    &further,
                    render_extent,
                    show.is_some(),
                ),
                draws: &draws,
                show: show.as_ref(),
                lights: cells.map(|cells| crate::device::Lights { table: &table, cells, shadows: spot_shadows }),
                far_shadows,
                depth_prepass: &depth_draws,
            });
            if res.is_ok() && self.quality.target_budget().quality_bias != QualityBias::Fixed {
                // Compare full-frame work (CPU prep + uploads + shadows + scene + show + IPC)
                // against the full-frame budget, floored by `device.last_scene()` so
                // shadow-heavy or CPU-heavy frames are never under-reported to DRS.
                let frame_us = u64::try_from(frame_t0.elapsed().as_micros()).unwrap_or(u64::MAX);
                let sample_us = self
                    .device
                    .last_scene()
                    .map_or(frame_us, |scene_us| frame_us.max(scene_us));
                let _ = self.quality.observe_frame(sample_us);
            }
            res
        })();
        for buffer in transient {
            self.device.destroy_buffer(buffer);
        }
        // Geometry the scene no longer places gives its buffers back.
        let frame = self.frame;
        let device = &mut self.device;
        self.held.retain(|_, held| {
            let keep = held.frame == frame;
            if !keep {
                device.destroy_buffer(held.vertices);
                device.destroy_buffer(held.indices);
            }
            keep
        });
        self.poses.retain(|_, joints| {
            let keep = joints.frame == frame;
            if !keep {
                device.destroy_buffer(joints.buffer);
            }
            keep
        });
        self.batches.retain(|_, rows| {
            let keep = rows.frame == frame;
            if !keep {
                device.destroy_buffer(rows.buffer);
            }
            keep
        });
        self.owned.retain(|_, own| {
            let keep = own.frame == frame;
            if !keep {
                device.destroy_buffer(own.buffer);
            }
            keep
        });
        self.sprayed.retain(|_, rows| {
            let keep = rows.frame == frame;
            if !keep {
                device.destroy_buffer(rows.buffer);
            }
            keep
        });
        // A group before its members: a texture's end ends its groups.
        self.groups.retain(|_, (id, seen)| {
            let keep = *seen == frame;
            if !keep {
                device.destroy_texture(*id);
            }
            keep
        });
        self.finishes.retain(|_, (own, seen)| {
            let keep = *seen == frame;
            if !keep {
                device.destroy_buffer(*own);
            }
            keep
        });
        self.textures.retain(|_, (_, id, seen)| {
            let keep = *seen == frame;
            if !keep {
                device.destroy_texture(*id);
            }
            keep
        });
        result?;
        if self.readback == Readback::None {
            return Ok(Frame {
                colour: Vec::new(),
                visibility: Vec::new(),
                shown: Vec::new(),
                uploaded_bytes: uploaded,
                lights_left_out: self.lights_left_out as u64,
                blended_left_out: self.blended_left_out as u64,
            });
        }
        if self.readback == Readback::Shown {
            let mut shown = Vec::new();
            self.device.read_shown(&mut shown)?;
            return Ok(Frame { colour: Vec::new(), visibility: Vec::new(), shown, uploaded_bytes: uploaded, lights_left_out: self.lights_left_out as u64, blended_left_out: self.blended_left_out as u64 });
        }
        let colour = self.device.read_colour()?;
        let visibility = self
            .device
            .read_visibility()?
            .into_iter()
            .map(|[id, distance]| id.checked_sub(1).map(|i| (i, f32::from_bits(distance))))
            .collect();
        Ok(Frame { colour, visibility, shown: Vec::new(), uploaded_bytes: uploaded, lights_left_out: self.lights_left_out as u64, blended_left_out: self.blended_left_out as u64 })
    }

    /// Read back the last rendered frame's 8-bit shown RGBA pixels on demand.
    ///
    /// Useful after rendering timed frames with [`Readback::None`] on devices
    /// that retain the last shown surface (`NativeDevice`), avoiding per-frame
    /// GPU→CPU copies while still supporting final-frame dumps.
    pub fn read_shown_last(&mut self) -> Result<Vec<u8>> {
        if self.frame == 0 {
            return Err(Error::Invalid("no frame has been rendered yet"));
        }
        let mut shown = Vec::new();
        self.device.read_shown(&mut shown)?;
        Ok(shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(rows: &[[f64; 4]; 4], p: [f64; 3]) -> [f64; 3] {
        let at = |r: &[f64; 4]| r[0] * p[0] + r[1] * p[1] + r[2] * p[2] + r[3];
        let w = at(&rows[3]);
        [at(&rows[0]) / w, at(&rows[1]) / w, at(&rows[2]) / w]
    }

    #[test]
    fn the_image_plane_maps_to_the_edges_of_clip_space_with_rows_running_down() {
        // An off-centre, non-square plane, to catch a swapped or flipped axis.
        let camera = PhysicalCameraParams {
            origin: [1., 2., 5.],
            lower_left: [0., 1., 3.],
            horizontal: [4., 0., 0.],
            vertical: [0., 1.5, 0.],
        };
        let rows = clip_from_world(&camera).unwrap();
        let close = |got: [f64; 3], want: [f64; 2]| {
            assert!((got[0] - want[0]).abs() < 1e-9 && (got[1] - want[1]).abs() < 1e-9, "{got:?}");
        };
        close(project(&rows, [0., 1., 3.]), [-1., 1.]); // lower left: left, bottom row
        close(project(&rows, [4., 2.5, 3.]), [1., -1.]); // upper right: right, top row
        // Twice as far along the same ray lands on the same pixel, deeper.
        let near = project(&rows, [2., 1.75, 3.]);
        let far = project(&rows, [3., 1.5, 1.]);
        close(far, [near[0], near[1]]);
        assert!(near[2] > far[2] && far[2] > 0.0);
        assert!((near[2] - NEAR).abs() < 1e-12);

        let flat = PhysicalCameraParams { vertical: [8., 0., 0.], ..camera };
        assert!(clip_from_world(&flat).is_err());
    }

    /// A device that lacks one named thing and can do nothing else.
    struct Lacking(&'static str);
    impl Device for Lacking {
        fn name(&self) -> String {
            "lacking".into()
        }
        fn extent(&self) -> (u32, u32) {
            (1, 1)
        }
        fn create_buffer(&mut self, _: BufferUse, _: &[u8]) -> Result<BufferId> {
            Err(Error::Unsupported(self.0))
        }
        fn destroy_buffer(&mut self, _: BufferId) {}
        fn create_pipeline(&mut self, _: &PipelineDesc<'_>) -> Result<PipelineId> {
            Ok(PipelineId(1))
        }
        fn create_texture(&mut self, _: u32, _: u32, _: &[u8]) -> Result<TextureId> {
            Err(Error::Unsupported(self.0))
        }
        fn destroy_texture(&mut self, _: TextureId) {}
        fn create_shadow_target(&mut self, _: u32) -> Result<TargetId> {
            Err(Error::Unsupported(self.0))
        }
        fn render(&mut self, _: &Pass<'_>) -> Result<()> {
            Err(Error::Unsupported(self.0))
        }
        fn read_colour(&mut self) -> Result<Vec<[f32; 4]>> {
            Err(Error::Unsupported(self.0))
        }
        fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>> {
            Err(Error::Unsupported(self.0))
        }
    }

    /// A device that draws nothing and cannot sample its colour target:
    /// it notes how many draws each pass had and whether it showed. A
    /// frame's scene pass is its last.
    #[derive(Default)]
    struct Unsampled {
        passes: Vec<(usize, bool)>,
        made: u32,
        /// It makes no pipeline when told to get one ready.
        makes_none: bool,
        shadow_targets: u32,
    }
    impl Device for Unsampled {
        fn name(&self) -> String {
            "unsampled".into()
        }
        fn extent(&self) -> (u32, u32) {
            (2, 2)
        }
        fn create_buffer(&mut self, _: BufferUse, _: &[u8]) -> Result<BufferId> {
            self.made += 1;
            Ok(BufferId(self.made))
        }
        fn destroy_buffer(&mut self, _: BufferId) {}
        fn create_pipeline(&mut self, desc: &PipelineDesc<'_>) -> Result<PipelineId> {
            if desc.show {
                return Err(Error::Unsupported("sampling the colour target"));
            }
            self.made += 1;
            Ok(PipelineId(self.made))
        }
        fn create_texture(&mut self, _: u32, _: u32, _: &[u8]) -> Result<TextureId> {
            self.made += 1;
            Ok(TextureId(self.made))
        }
        fn destroy_texture(&mut self, _: TextureId) {}
        fn create_shadow_target(&mut self, _: u32) -> Result<TargetId> {
            self.shadow_targets += 1;
            Ok(TargetId(self.shadow_targets))
        }
        fn render(&mut self, pass: &Pass<'_>) -> Result<()> {
            self.passes.push((pass.draws.len(), pass.show.is_some()));
            Ok(())
        }
        fn make_ready(&mut self, pipelines: &[PipelineId], _: bool) -> Result<()> {
            match self.makes_none && !pipelines.is_empty() {
                true => Err(Error::Device("create pipeline: refused".into())),
                false => Ok(()),
            }
        }
        fn read_colour(&mut self) -> Result<Vec<[f32; 4]>> {
            Ok(vec![[0.; 4]; 4])
        }
        fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>> {
            Ok(vec![[0; 2]; 4])
        }
    }

    fn no_shaders() -> Shaders<'static> {
        Shaders {
            scene_vertex: &[],
            scene_fragment: &[],
            shadow_vertex: &[],
            scene_rows_vertex: &[],
            scene_rows_fragment: &[],
            shadow_rows_vertex: &[],
            scene_skin_vertex: &[],
            shadow_skin_vertex: &[],
            particle_vertex: &[],
            particle_fragment: &[],
            show_vertex: &[],
            show_fragment: &[],
            scene_finish_fragment: &[],
            scene_finish_rows_fragment: &[],
            scene_finish_bare_fragment: &[],
            scene_finish_bare_rows_fragment: &[],
            alpha: [&[]; 10],
            depth_cut_fragment: &[],
        }
    }

    #[test]
    fn a_games_stage_no_device_pipeline_is_made_of_is_named_by_its_hash() {
        let stage = fresco_3d::Stage { words: Vec::new(), asset: [0xa5; 32] };
        let ball = fresco_3d::GeometrySurface {
            geometry: std::sync::Arc::new(fresco_3d::Geometry {
                declared: fresco_3d::GeometryParams { vertices: 3, triangles: 1, streams: 0 },
                asset: None,
                positions: vec![[-1., -1., 0.], [1., -1., 0.], [0., 1., 0.]],
                triangles: vec![[0, 1, 2]],
                normals: Vec::new(),
                uvs: Vec::new(),
                skin: Vec::new(),
                joints: 0,
            }),
            surface: fresco_3d::PhysicalSurfaceParams { mesh: 0, reflectance: [0.5; 3] },
            world_from_mesh: None,
            texture: None,
            batch: None,
            pose: None,
            stage: Some(fresco_3d::Staged { stage: std::sync::Arc::new(stage), own: [0.; 16] }),
            finish: None,
        };
        let snapshot = Snapshot {
            surfaces: Vec::new(),
            geometry: vec![ball],
            camera: PhysicalCameraParams {
                origin: [0., 0., 3.],
                lower_left: [-1., -1., 2.],
                horizontal: [2., 0., 0.],
                vertical: [0., 2., 0.],
            },
            environment: fresco_3d::PhysicalEnvironmentParams { radiance: [0.; 3] },
            sun: None,
            lights: Vec::new(),
            emitters: Vec::new(),
        };
        let mut renderer = Renderer::new(Unsampled { makes_none: true, ..Unsampled::default() }, &no_shaders(), 1024).unwrap();
        match renderer.render(&snapshot) {
            Err(Error::Device(why)) => assert_eq!(why, format!("create pipeline: refused ({})", "a5".repeat(32))),
            other => panic!("{:?}", other.map(|_| ())),
        }
        renderer.device.makes_none = false;
        renderer.render(&snapshot).unwrap();
    }

    #[test]
    fn a_further_map_of_the_sun_is_made_with_the_level_and_not_when_something_falls_away() {
        let slab = std::sync::Arc::new(fresco_3d::Geometry {
            declared: fresco_3d::GeometryParams { vertices: 4, triangles: 2, streams: 0 },
            asset: None,
            positions: vec![[-1., 0., -1.], [1., 0., -1.], [1., 0., 1.], [-1., 0., 1.]],
            triangles: vec![[0, 1, 2], [0, 2, 3]],
            normals: Vec::new(),
            uvs: Vec::new(),
            skin: Vec::new(),
            joints: 0,
        });
        let at = |half: f32, y: f32, z: f32| fresco_3d::GeometrySurface {
            geometry: slab.clone(),
            surface: fresco_3d::PhysicalSurfaceParams { mesh: 0, reflectance: [0.5; 3] },
            world_from_mesh: Some([[half, 0., 0., 0.], [0., 1., 0., y], [0., 0., half, z]]),
            texture: None,
            batch: None,
            pose: None,
            stage: None,
            finish: None,
        };
        // The eye four metres up looks level down -z. A ground 20 m square
        // before it, and a thing over it.
        let mut snapshot = Snapshot {
            surfaces: Vec::new(),
            geometry: vec![at(10., 0., -11.), at(0.5, 3., -8.)],
            camera: PhysicalCameraParams {
                origin: [0., 4., 0.],
                lower_left: [-0.6, 3.6, -1.],
                horizontal: [1.2, 0., 0.],
                vertical: [0., 0.8, 0.],
            },
            environment: fresco_3d::PhysicalEnvironmentParams { radiance: [0.; 3] },
            sun: Some(SunParams { direction: [0.48, 0.8, 0.36], irradiance: [1.; 3] }),
            lights: Vec::new(),
            emitters: Vec::new(),
        };
        let fresh = || Renderer::new(Unsampled::default(), &no_shaders(), 1024).unwrap();
        let mut renderer = fresh();
        renderer.render(&snapshot).unwrap();
        // One map still holds all of it; the second is there already, for
        // the ground's far edge.
        assert_eq!((renderer.device.shadow_targets, renderer.shadow_passes()), (2, (2, 0)));
        // The thing falls off and far down, out of sight: the first map
        // now holds what is near alone, and the second is drawn. Nothing
        // seen is far enough off for a third.
        for y in [-40., -96., -300.] {
            snapshot.geometry[1] = at(0.5, y, -8.);
            let (passes, _) = renderer.shadow_passes();
            renderer.render(&snapshot).unwrap();
            assert!(renderer.shadow_passes().0 > passes);
            assert_eq!(renderer.device.shadow_targets, 2, "a map was made in the play, at {y} m");
        }
        let (drawn, kept) = renderer.shadow_passes();
        renderer.render(&snapshot).unwrap();
        assert_eq!(renderer.shadow_passes(), (drawn, kept + 2));

        // A level that brings something far behind the eye has its maps
        // made, and draws them once the eye has turned to it.
        snapshot.geometry = vec![at(5., 0., -6.), at(0.5, 3., -8.), at(5., 0., 100.)];
        let mut renderer = fresh();
        renderer.render(&snapshot).unwrap();
        assert_eq!((renderer.device.shadow_targets, renderer.shadow_passes()), (3, (3, 0)));
        snapshot.camera.lower_left[2] = 1.;
        renderer.render(&snapshot).unwrap();
        assert_eq!((renderer.device.shadow_targets, renderer.shadow_passes().0), (3, 6));

        // A small level has the one.
        snapshot.geometry = vec![at(3., 0., 6.)];
        let mut renderer = fresh();
        renderer.render(&snapshot).unwrap();
        assert_eq!((renderer.device.shadow_targets, renderer.shadow_passes()), (1, (1, 0)));
    }

    #[test]
    fn a_device_that_cannot_show_particles_shows_the_scene_without_them_and_counts_it() {
        let shaders = no_shaders();
        let snapshot = Snapshot {
            surfaces: Vec::new(),
            geometry: Vec::new(),
            camera: PhysicalCameraParams {
                origin: [0., 0., 3.],
                lower_left: [-1., -1., 2.],
                horizontal: [2., 0., 0.],
                vertical: [0., 2., 0.],
            },
            environment: fresco_3d::PhysicalEnvironmentParams { radiance: [0.5; 3] },
            sun: None,
            lights: Vec::new(),
            emitters: vec![fresco_3d::Emitter {
                node: 7,
                params: fresco_3d::EmitterParams {
                    origin: [0.; 3],
                    age: 0.5,
                    rate: 4.0,
                    lifetime: 1.0,
                    direction: [0., 1., 0.],
                    spread: 0.0,
                    speed: [0.1; 2],
                    gravity: [0.; 3],
                    size: [0.2; 2],
                    colour: [[1.; 4]; 2],
                    texture: 0,
                    blend: fresco_3d::BLEND_ADD,
                    soft: false,
                    seed: 1,
                    ceiling: 4,
                },
                texture: None,
            }],
        };
        let mut renderer = Renderer::new(Unsampled::default(), &shaders, 1024).unwrap();
        // Read back for a check, the particles are drawn: one emitter, one draw.
        renderer.render(&snapshot).unwrap();
        assert_eq!((renderer.device.passes.last(), renderer.unshown()), (Some(&(1, false)), 0));
        // Read back as shown, the frame is the scene's without them, and counted.
        renderer.set_readback(Readback::Shown);
        let frame = renderer.render(&snapshot).unwrap();
        assert_eq!((renderer.device.passes.last(), renderer.unshown()), (Some(&(0, false)), 1));
        assert_eq!(frame.shown.len(), 16);
        let bare = Snapshot { emitters: Vec::new(), ..snapshot };
        renderer.render(&bare).unwrap();
        assert_eq!(renderer.unshown(), 1, "a frame without particles is not counted");
        // A blended surface is drawn for a check, and a frame this device
        // could not show it in is refused by name, not shown without it.
        let pane = fresco_3d::GeometrySurface {
            geometry: std::sync::Arc::new(fresco_3d::Geometry {
                declared: fresco_3d::GeometryParams { vertices: 3, triangles: 1, streams: 0 },
                asset: None,
                positions: vec![[-1., -1., 0.], [1., -1., 0.], [0., 1., 0.]],
                triangles: vec![[0, 1, 2]],
                normals: Vec::new(),
                uvs: Vec::new(),
                skin: Vec::new(),
                joints: 0,
            }),
            surface: fresco_3d::PhysicalSurfaceParams { mesh: 0, reflectance: [0.5; 3] },
            world_from_mesh: None,
            texture: None,
            batch: None,
            pose: None,
            stage: None,
            finish: Some(fresco_3d::Finish { opacity: 0.5, alpha: fresco_3d::Alpha::Blended, ..fresco_3d::Finish::of(0.0, 0.5) }),
        };
        let glazed = Snapshot { geometry: vec![pane], ..bare };
        let scenes = renderer.device.passes.len();
        match renderer.render(&glazed) {
            Err(Error::Unsupported(what)) => assert_eq!(what, "showing a frame with blended surfaces: sampling the colour target"),
            other => panic!("{:?}", other.map(|_| ())),
        }
        assert_eq!((renderer.device.passes.len(), renderer.unshown()), (scenes, 1), "no scene pass was drawn");
        renderer.set_readback(Readback::Check);
        renderer.render(&glazed).unwrap();
        assert_eq!((renderer.device.passes.last(), renderer.unshown()), (Some(&(1, false)), 1));
    }

    #[test]
    fn a_device_without_a_needed_feature_is_refused_by_that_features_name() {
        let shaders = Shaders {
            scene_vertex: &[],
            scene_fragment: &[],
            shadow_vertex: &[],
            scene_rows_vertex: &[],
            scene_rows_fragment: &[],
            shadow_rows_vertex: &[],
            scene_skin_vertex: &[],
            shadow_skin_vertex: &[],
            particle_vertex: &[],
            particle_fragment: &[],
            show_vertex: &[],
            show_fragment: &[],
            scene_finish_fragment: &[],
            scene_finish_rows_fragment: &[],
            scene_finish_bare_fragment: &[],
            scene_finish_bare_rows_fragment: &[],
            alpha: [&[]; 10],
            depth_cut_fragment: &[],
        };
        let refused = Renderer::new(Lacking("sampled 32-bit float depth"), &shaders, 1024);
        match refused {
            Err(Error::Unsupported(what)) => assert_eq!(what, "sampled 32-bit float depth"),
            Err(other) => panic!("refused for another reason: {other}"),
            Ok(_) => panic!("a device without shadow targets was accepted"),
        }
    }

    #[test]
    fn draw_constants_fill_the_block_the_shaders_declare() {
        let camera = PhysicalCameraParams {
            origin: [0., 0., 1.],
            lower_left: [-1., -1., 0.],
            horizontal: [2., 0., 0.],
            vertical: [0., 2., 0.],
        };
        let clip = clip_from_world(&camera).unwrap();
        let block = constants(&clip, &IDENTITY, camera.origin, [0.25, 0.5, 0.75], 7);
        assert_eq!(block.len(), DRAW_CONSTANTS as usize);
        let f = |at: usize| f32::from_le_bytes(block[at..at + 4].try_into().unwrap());
        // The third relative row carries the eye's offset; the id is last.
        assert_eq!([f(96), f(100), f(104), f(108)], [0., 0., 1., -1.]);
        assert_eq!([f(112), f(116), f(120)], [0.25, 0.5, 0.75]);
        assert_eq!(block[124..], 7u32.to_le_bytes());
    }

    fn lens(towards: [f32; 3]) -> PhysicalCameraParams {
        // Sixteen by nine, two units ahead of the eye, turned about z.
        let (x, y) = (towards[0], towards[1]);
        let right = [y, -x, 0.0];
        let origin = [0.3, 0.2, 1.5];
        let centre: [f32; 3] = std::array::from_fn(|i| origin[i] + 2.0 * towards[i]);
        PhysicalCameraParams {
            origin,
            lower_left: std::array::from_fn(|i| centre[i] - 1.6 * right[i] - if i == 2 { 0.9 } else { 0.0 }),
            horizontal: right.map(|r| 3.2 * r),
            vertical: [0.0, 0.0, 1.8],
        }
    }

    fn ground(half: f32) -> ([[f32; 3]; 2], Rows) {
        ([[-half, -half, -0.1], [half, half, 0.0]], [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]])
    }

    /// The sphere of a lens, sized as a renderer that has seen only this lens sizes it.
    fn settled(camera: &PhysicalCameraParams) -> ([f64; 3], f64) {
        let (centre, raw) = seen_sphere(camera, 20.0).unwrap();
        let held = settled_radius(seen_sphere(&lens([1.0, 0.0, 0.0]), 20.0).unwrap().1, None);
        (centre, settled_radius(raw, Some(held)))
    }

    #[test]
    fn the_maps_radius_holds_through_noise_and_follows_a_real_change() {
        // Sixteen steps to a doubling: between 8 and 16 a step is a half.
        assert_eq!(settled_radius(12.26, None), 12.5);
        // On a step exactly, and wavering about it by far more than a lens does.
        let held = settled_radius(12.5, None);
        assert_eq!(held, 12.5);
        for noise in [-3e-5, 3e-5, -1e-3, 0.0] {
            let raw = 12.5 * (1.0 + noise);
            let next = settled_radius(raw, Some(held));
            assert!(next >= raw);
            // Above the step it must grow, once; then it holds there.
            assert_eq!(next, if raw > held { 13.0 } else { 12.5 });
            assert_eq!(settled_radius(12.5 * (1.0 - 3e-5), Some(next)), next);
        }
        // A lens that really changed is followed, wider or narrower.
        assert_eq!(settled_radius(14.2, Some(12.5)), 14.5);
        assert_eq!(settled_radius(9.1, Some(12.5)), 9.5);
    }

    #[test]
    fn a_caster_that_runs_out_of_the_window_towards_the_sun_keeps_its_depth() {
        let camera = lens([1.0, 0.0, 0.0]);
        let near = (settled(&camera), 20.0);
        let ((centre, radius), _) = near;
        let l = SUN.direction.map(f64::from);
        let unit: Rows = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        // A box from the middle of the window to ten radii towards the sun.
        let far: [f64; 3] = std::array::from_fn(|i| centre[i] + 10.0 * radius * l[i]);
        let pillar = (
            [std::array::from_fn(|i| centre[i].min(far[i]) as f32), std::array::from_fn(|i| centre[i].max(far[i]) as f32)],
            unit,
        );
        let view = sun_view(&SUN, &[ground(50.0), pillar], 4096, Some(near)).unwrap();
        assert_eq!(view.casts, [true, true]);
        for p in [centre, far] {
            let z = project(&view.rows, p)[2];
            assert!((0.0..=1.0).contains(&z), "a corner of the pillar is at depth {z}, outside the map");
        }
        // The far end is nearer the sun in the map by its true distance.
        let depth = |p| project(&view.rows, p)[2] * view.depth;
        assert!((depth(centre) - depth(far) - 10.0 * radius).abs() < 1e-6 * radius);
    }

    #[test]
    fn a_caster_from_beyond_the_maps_reach_is_cut_there_and_counted() {
        let camera = lens([1.0, 0.0, 0.0]);
        let near = (settled(&camera), 20.0);
        let ((centre, radius), _) = near;
        let l = SUN.direction.map(f64::from);
        let unit: Rows = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let pillar = |radii: f64| {
            let far: [f64; 3] = std::array::from_fn(|i| centre[i] + radii * radius * l[i]);
            (
                [std::array::from_fn(|i| centre[i].min(far[i]) as f32), std::array::from_fn(|i| centre[i].max(far[i]) as f32)],
                unit,
            )
        };
        let inside = sun_view(&SUN, &[ground(50.0), pillar(60.0)], 4096, Some(near)).unwrap();
        assert_eq!((inside.casts.as_slice(), inside.cut), (&[true, true][..], 0));
        let beyond = sun_view(&SUN, &[ground(50.0), pillar(5000.0)], 4096, Some(near)).unwrap();
        assert_eq!((beyond.casts.as_slice(), beyond.cut), (&[true, true][..], 1));
        // The span stops at the reach, give or take the window and a step.
        assert!(beyond.depth > SHADOW_REACH * radius && beyond.depth < (SHADOW_REACH + 3.0) * radius, "span {}", beyond.depth);
        // What is in the window keeps its place in depth, to the metre scale.
        let depth = |view: &SunView| project(&view.rows, centre)[2] * view.depth;
        assert!(depth(&beyond) > 0.0 && depth(&beyond) <= beyond.depth);
        assert!(depth(&inside) < depth(&beyond));
    }

    const SUN: SunParams = SunParams { direction: [0.5, 0.5, 0.707_106_77], irradiance: [1.0; 3] };

    /// The window's least corner in texels, from its rows.
    fn window(view: &SunView, side: f64) -> [f64; 2] {
        // Row i is 2 b / span, -(high + low) / span; span is texel * side.
        let span = view.texel * side;
        [0, 1].map(|i| (-view.rows[i][3] * span - span) / 2.0 / view.texel)
    }

    #[test]
    fn a_slow_full_turn_never_changes_the_maps_size_and_moves_it_by_whole_texels() {
        let boxes = [ground(50.0)];
        let mut texels = Vec::new();
        let mut moved = 0;
        let mut last = None;
        for step in 0..720 {
            let a = (step as f32) * std::f32::consts::TAU / 720.0;
            let camera = lens([a.cos(), a.sin(), 0.0]);
            let near = (settled(&camera), 20.0);
            let view = sun_view(&SUN, &boxes, 4096, Some(near)).unwrap();
            assert_ne!(view.fade, [0.0; 2]);
            let at = window(&view, 4096.0);
            for x in at {
                assert!((x - x.round()).abs() < 1e-6, "the window sits {x} texels along, not a whole number");
            }
            moved += usize::from(last.is_some_and(|l: [f64; 2]| l != at.map(f64::round)));
            last = Some(at.map(f64::round));
            texels.push(view.texel.to_bits());
        }
        texels.dedup();
        assert_eq!(texels.len(), 1, "the map changed size {} times in one turn", texels.len() - 1);
        // It does follow the eye round.
        assert!(moved > 100);
    }

    #[test]
    fn the_map_stays_where_it_is_while_the_eye_moves_less_than_a_texel() {
        let boxes = [ground(50.0)];
        let mut camera = lens([1.0, 0.0, 0.0]);
        let view = |camera: &PhysicalCameraParams| {
            let near = (settled(camera), 20.0);
            sun_view(&SUN, &boxes, 4096, Some(near)).unwrap()
        };
        let texel = view(&camera).texel as f32;
        // Twenty steps of a fortieth of a texel: half a texel in all, which
        // crosses a texel's edge at most once on each axis.
        let mut rows = Vec::new();
        for _ in 0..20 {
            for p in [&mut camera.origin, &mut camera.lower_left] {
                p[0] += texel / 40.0;
            }
            rows.push(view(&camera).rows.map(|r| r.map(f64::to_bits)));
        }
        rows.dedup();
        assert!(rows.len() <= 3, "the map moved {} times", rows.len() - 1);
        // And a move of some metres does move it.
        for p in [&mut camera.origin, &mut camera.lower_left] {
            p[0] += 3.0;
        }
        assert_ne!(view(&camera).rows.map(|r| r.map(f64::to_bits)), rows[rows.len() - 1]);
    }

    #[test]
    fn what_can_cast_into_the_map_is_drawn_and_nothing_else() {
        let camera = lens([1.0, 0.0, 0.0]);
        let near = (settled(&camera), 20.0);
        let ((centre, radius), _) = near;
        let unit: Rows = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let cube = |at: [f64; 3]| {
            let at = at.map(|x| x as f32);
            ([[at[0] - 0.5, at[1] - 0.5, at[2] - 0.5], [at[0] + 0.5, at[1] + 0.5, at[2] + 0.5]], unit)
        };
        let l = SUN.direction.map(f64::from);
        let along = |k: f64| std::array::from_fn(|i| centre[i] + k * l[i]);
        let boxes = [
            ground(50.0),
            // In the middle of what the eye sees.
            cube(centre),
            // Far towards the sun, out of the window's depth: it still casts.
            cube(along(4.0 * radius)),
            // Far away from the sun: under everything the map holds.
            cube(along(-4.0 * radius)),
            // Off to the side of the window.
            cube([centre[0] - l[1] * 4.0 * radius, centre[1] + l[0] * 4.0 * radius, centre[2]]),
        ];
        let view = sun_view(&SUN, &boxes, 4096, Some(near)).unwrap();
        assert_eq!(view.casts, [true, true, true, false, false]);
        // Everything the eye can see within the distance is inside the map,
        // clear of its border.
        for p in [centre, along(radius), along(-radius), [centre[0] + radius, centre[1], centre[2]]] {
            let [x, y, z] = project(&view.rows, p);
            let inside = 1.0 - 2.0 * (SHADOW_BORDER - 1.0) / 4096.0;
            assert!(x.abs() <= inside && y.abs() <= inside && (0.0..=1.0).contains(&z), "{p:?} is at {x} {y} {z}");
        }
        // A level no wider than that sphere goes into the map whole, as before.
        let small = sun_view(&SUN, &[ground(2.0), cube(along(4.0 * radius))], 4096, Some(near)).unwrap();
        assert_eq!((small.fade, small.casts), ([0.0; 2], vec![true, true]));
    }

    #[test]
    fn read_shown_last_fails_closed_before_first_render() {
        let mut renderer = Renderer::new(Unsampled::default(), &no_shaders(), 64)
            .expect("unsampled renderer");
        renderer.set_readback(Readback::None);
        let err = renderer
            .read_shown_last()
            .expect_err("read_shown_last must fail closed before any frame renders");
        assert!(matches!(err, Error::Invalid(_)), "unexpected error: {err}");
    }
}
