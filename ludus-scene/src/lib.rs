//! Layer 1 of Ludus (docs/spec/ludus.md §4): a retained scene, described by
//! a game to the worker that draws it. The game names assets by content
//! hash, makes materials and models, moves them, and commits. It never sees
//! a GPU handle, a shader or a pixel.
//!
//! Edits are staged at the worker and take effect together at `commit`,
//! which returns as soon as the worker has checked them: it does not wait
//! for a frame. A refused commit drops everything staged since the last
//! one, at the worker, and the scene on show stays as it was.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod clip;
pub mod index;

use std::fmt;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use aqueduct::{envelope, flag, Header};
use fresco_3d::{
    BatchParams, GeometryAssetParams, Limits, MaterialParams, ModelParams, TextureAssetParams, ACCEPT, BATCH,
    BATCH_ROW_BYTES, CAMERA, DATA, ENVIRONMENT, FRAME, GEOMETRY_ASSET, HELLO, INPUT, LIMITS, MATERIAL, MAX_RECORD, MODEL,
    MORPH, MorphParams, PICK, QUIT, ROWS, ROWS_HEADER, STREAM_ROWS, SUN, TARGETS_ASSET, TEXTURE_ASSET, TargetsAssetParams,
};
pub use fresco_3d::{Hit, Input};
pub use fresco_3d::MAX_BATCH_ROWS;
pub use fresco_3d::{Joint, MAX_POSE_JOINTS};
pub use fresco_3d::{MAX_TARGETS, MAX_WEIGHT};
pub use fresco_3d::{EmitterParams, BLEND_ADD, BLEND_OVER, MAX_EMITTER_PARTICLES};
use fresco_3d::EMITTER;
use fresco_3d::{FinishParams, FINISH};
use fresco_3d::{StageAssetParams, StagedParams, STAGED, STAGE_ASSET};
pub use fresco_3d::STAGE_INTERFACE;
use fresco_3d::{PoseParams, SkinnedParams, POSE, POSE_JOINT_BYTES, SKINNED};
pub use fresco_3d::{
    LightParams as Light, PhysicalCameraParams as Camera, PhysicalEnvironmentParams as Environment, SunParams as Sun,
};
use fresco_protocol::{control, SceneNodeClearPayload, SceneNodeSetPayload, CLASS_DISPLAY};

/// Ask a long-lived worker for its counts.
const STATS: u16 = 8;
const TIMES: u16 = 9;
const SETTLE: u16 = 11;
/// How long the worker may take to answer, or to read what it is sent.
/// Longer than the minute a GPU driver may hold a game's drawing back
/// after a reset the game caused: the game stands still for that time and
/// then goes on, it does not end.
const STALL: std::time::Duration = std::time::Duration::from_secs(90);
/// How long [`Scene::settle`] waits: shorter than [`STALL`], so that a
/// first draw that never ends is told from a worker that is gone, and longer
/// than the 60 s a GPU driver holds back a client after a reset, which it
/// follows if that changes.
const SETTLED: std::time::Duration = std::time::Duration::from_secs(75);
/// The most events read while waiting for one reply, or in one look for
/// input.
const MAX_EVENTS_PER_REPLY: u32 = 4096;

#[derive(Debug)]
pub enum Error {
    /// The channel to the worker failed; the scene is gone.
    Io(io::Error),
    /// The worker refused, with its one-word reason.
    Refused(String),
    /// The worker answered with something this client does not understand.
    Protocol(&'static str),
    /// The worker did not show the scene in the time [`Scene::settle`]
    /// gives it. The scene is of no more use: the answer may still come.
    Unsettled,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "scene channel: {e}"),
            Self::Refused(why) => write!(f, "refused: {why}"),
            Self::Protocol(what) => write!(f, "worker protocol: {what}"),
            Self::Unsettled => write!(f, "the worker did not show the scene within {} s", SETTLED.as_secs()),
        }
    }
}
impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
pub type Result<T> = std::result::Result<T, Error>;

/// Rows that map a mesh position `[x, y, z, 1]` to world metres.
pub type Placement = [[f32; 4]; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Geometry(u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Texture(u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Material(u32);
/// The finish of a surface of the metallic-roughness model
/// ([`Scene::finish`]): metal from 0 to 1, roughness from 0 (a mirror) to
/// 1 (chalk), and its textures, each read at the mesh's one set of
/// coordinates. `measures` multiplies roughness by its green and metal by
/// its blue; `normal` leans the surface's normal, scaled by
/// `normal_scale`; `occlusion`'s red dims the environment's light by
/// `occlusion_strength`; `emissive` is light the surface sends of
/// itself, times `emissive_texture`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Finish {
    pub metallic: f32,
    pub roughness: f32,
    pub measures: Option<Texture>,
    pub normal: Option<Texture>,
    pub normal_scale: f32,
    pub occlusion: Option<Texture>,
    pub occlusion_strength: f32,
    pub emissive: [f32; 3],
    pub emissive_texture: Option<Texture>,
    /// How much of the surface is there, 0..=1, times the alpha of the
    /// material's texture; read as `alpha` says. A cut-out surface is
    /// absent where that is under its cutoff; a blended one's colour
    /// joins what is behind it, casts no shadow and is drawn after the
    /// opaque scene, the farthest object first.
    pub opacity: f32,
    pub alpha: Alpha,
}

pub use index::Alpha;

/// A game's own surface stage, from the title's assets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stage(u32);
/// A material a [`Stage`] draws. A model takes its [`Staged::material`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Staged {
    node: u32,
    base_colour: [f32; 3],
    texture: u32,
    stage: u32,
}

impl Staged {
    /// What a model names to be drawn by the stage. A batch and a skinned
    /// model cannot: the worker refuses the commit as `unsupported`.
    pub fn material(&self) -> Material {
        Material(self.node)
    }
}

/// A geometry with a material at a place. Moving it sends its place alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Model {
    node: u32,
    geometry: Geometry,
    material: Material,
}

/// One geometry with one material, drawn once for each of its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Batch {
    node: u32,
    rows: u32,
}

impl Batch {
    pub fn rows(&self) -> u32 {
        self.rows
    }
    /// The row a pick found, if it found one of this batch's.
    pub fn hit_by(&self, hit: &Hit) -> Option<u32> {
        hit.row.filter(|_| hit.node == self.node)
    }
}

/// One of a batch's rows: where it is, and a tint, 0..=255 for zero to
/// one, that multiplies the material's colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Row {
    pub at: Placement,
    pub tint: [u8; 3],
}

impl Row {
    fn write(&self, out: &mut Vec<u8>) {
        out.extend(self.at.iter().flatten().flat_map(|v| v.to_le_bytes()));
        out.extend_from_slice(&[self.tint[0], self.tint[1], self.tint[2], 255]);
    }
}

/// The targets of a mesh in the scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Targets(u32);

/// A geometry with its targets, each at a weight. A model, a skinned model
/// or a batch draws it by its [`Morph::geometry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Morph {
    node: u32,
    base: Geometry,
    targets: Targets,
    weights: u32,
}

impl Morph {
    /// What a model names to be drawn as the weights have it.
    pub fn geometry(&self) -> Geometry {
        Geometry(self.node)
    }
    /// The mesh with every weight at zero.
    pub fn base(&self) -> Geometry {
        self.base
    }
    pub fn targets(&self) -> Targets {
        self.targets
    }
}

/// A pose: a table of joints that skinned models are drawn under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pose {
    node: u32,
    joints: u32,
}

/// A model drawn where a pose's joints put its mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Skinned {
    node: u32,
    geometry: Geometry,
    material: Material,
    pose: Pose,
}

impl Skinned {
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }
    pub fn material(&self) -> Material {
        self.material
    }
    /// Whether a pick found this model.
    pub fn hit_by(&self, hit: &Hit) -> bool {
        hit.node == self.node
    }
}

const JOINTS_PER_RECORD: usize = (MAX_RECORD - ROWS_HEADER) / POSE_JOINT_BYTES;

fn joint_bytes(joints: &[Joint], out: &mut Vec<u8>) {
    out.extend(joints.iter().flatten().flatten().flat_map(|x| x.to_le_bytes()));
}

const ROWS_PER_RECORD: usize = (MAX_RECORD - ROWS_HEADER) / BATCH_ROW_BYTES;

impl Model {
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }
    pub fn material(&self) -> Material {
        self.material
    }
    /// Whether a pick found this model.
    pub fn hit_by(&self, hit: &Hit) -> bool {
        hit.node == self.node
    }
}

/// A point light or a spot in the scene ([`Scene::light`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Lamp(u32);

/// A source of particles in the scene.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emitter {
    node: u32,
    texture: u32,
}

/// What a long-lived worker has done for this scene so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub frames: u64,
    /// The scene version the last frame showed.
    pub shown: u64,
    /// Vertex, index and texel bytes the worker has sent to its device.
    pub device_bytes: u64,
    /// Lights the last frame's picture lacks: a cell of the view lit by
    /// more than `fresco_3d::MAX_CELL_LIGHTS` keeps its strongest, and
    /// this counts the rest over all cells. Spread the lights out, or
    /// shorten their ranges, until it is 0.
    pub lights_left_out: u64,
    /// Blended objects the last frame's picture lacks, as more than
    /// `fresco_3d::MAX_BLENDED`.
    pub blended_left_out: u64,
}

/// How long the worker's recent frames took, in microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameTimes {
    pub frames: u64,
    pub median: u64,
    pub p95: u64,
    pub p99: u64,
    pub longest: u64,
}

/// A frame's time whole, and its two parts: the drawing, and the handing
/// over to whoever shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSplit {
    pub whole: FrameTimes,
    pub drawing: FrameTimes,
    pub showing: FrameTimes,
}

pub struct Scene {
    stream: UnixStream,
    /// The capability and generation every commit must carry.
    handle: [u8; 24],
    limits: Limits,
    version: u64,
    next_node: u32,
    /// The fixed nodes, made on first use.
    camera: Option<u32>,
    environment: Option<u32>,
    sun: Option<u32>,
    frames: u64,
    shown: u64,
    sent: u64,
    /// The picture's size in pixels, once the worker tells of input.
    listening: Option<(u32, u32)>,
    /// The worker may send one batch of input that has not come yet.
    let_come: bool,
    /// Input that came and was not taken: one batch at most.
    told: Vec<Input>,
}

impl Scene {
    /// Greet the worker at the other end of `stream` and learn its limits.
    pub fn connect(stream: UnixStream) -> Result<Self> {
        // A worker that stops answering fails the call that waits on it.
        stream.set_read_timeout(Some(STALL))?;
        stream.set_write_timeout(Some(STALL))?;
        let mut scene = Self {
            stream,
            handle: [0; 24],
            limits: Limits { record_bytes: 0, scene_bytes: 0, nodes: 0, geometry_triangles: 0, view_extent: 0 },
            version: 0,
            next_node: 1,
            camera: None,
            environment: None,
            sun: None,
            frames: 0,
            shown: 0,
            sent: 0,
            listening: None,
            let_come: false,
            told: Vec::new(),
        };
        let hello = scene.ask(HELLO, &[])?;
        scene.handle = hello.as_slice().try_into().map_err(|_| Error::Protocol("greeting"))?;
        let limits = scene.ask(LIMITS, &[])?;
        scene.limits = Limits::from_wire(&limits).ok_or(Error::Protocol("limits"))?;
        Ok(scene)
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }
    /// The version the last accepted commit made.
    pub fn version(&self) -> u64 {
        self.version
    }
    /// Every byte this scene has sent the worker, headers included.
    pub fn sent_bytes(&self) -> u64 {
        self.sent
    }
    /// Frames the worker has announced, and the version the last one showed.
    pub fn frames(&self) -> (u64, u64) {
        (self.frames, self.shown)
    }

    fn node(&mut self) -> Result<u32> {
        let id = self.next_node;
        self.next_node = id.checked_add(1).ok_or(Error::Protocol("node ids exhausted"))?;
        Ok(id)
    }

    fn set<T: serde::Serialize>(&mut self, node_id: u32, op_id: u32, value: &T) -> Result<()> {
        let params = fresco_protocol::encode(value).map_err(|_| Error::Protocol("encode"))?;
        let payload = fresco_protocol::encode(&SceneNodeSetPayload { node_id, op_id, params })
            .map_err(|_| Error::Protocol("encode"))?;
        self.send(control::OP_SCENE_NODE_SET, 0, &payload)
    }

    fn send(&mut self, op: u16, flags: u16, payload: &[u8]) -> Result<()> {
        let len = u32::try_from(payload.len()).map_err(|_| Error::Protocol("record size"))?;
        envelope::write_message(&mut self.stream, Header::new(CLASS_DISPLAY, op, flags, len), payload)?;
        self.sent = self.sent.saturating_add(envelope::HEADER_LEN as u64 + u64::from(len));
        Ok(())
    }

    /// Note what the worker says of itself: a frame it presented, or input
    /// it was let send. False for anything else.
    fn event(&mut self, h: &Header, p: &[u8]) -> Result<bool> {
        if h.opcode_class != CLASS_DISPLAY {
            return Err(Error::Protocol("class"));
        }
        if h.op == FRAME && h.flags == 0 {
            let shown = p.get(..8).and_then(|b| <[u8; 8]>::try_from(b).ok());
            let count = p.get(8..16).and_then(|b| <[u8; 8]>::try_from(b).ok());
            let (Some(shown), Some(count)) = (shown, count) else {
                return Err(Error::Protocol("frame event"));
            };
            self.shown = u64::from_le_bytes(shown);
            self.frames = u64::from_le_bytes(count);
            return Ok(true);
        }
        if h.op == INPUT && h.flags == 0 {
            if !std::mem::take(&mut self.let_come) {
                return Err(Error::Protocol("input nobody let come"));
            }
            self.told.extend(fresco_3d::input_batch(p).ok_or(Error::Protocol("input"))?);
            return Ok(true);
        }
        Ok(false)
    }

    /// Whether the worker has sent something not read yet.
    fn speaks(&self) -> Result<bool> {
        let mut poll = libc::pollfd { fd: self.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: `poll` is one valid pollfd and the count is one.
        match unsafe { libc::poll(&mut poll, 1, 0) } {
            n if n >= 0 => Ok(n > 0),
            _ => match io::Error::last_os_error() {
                e if e.kind() == io::ErrorKind::Interrupted => Ok(false),
                e => Err(e.into()),
            },
        }
    }

    /// Ask to be told what the player does over the picture. The answer is
    /// the picture's size in pixels, which every place is in; `None` where
    /// the worker shows no window.
    pub fn listen(&mut self) -> Result<Option<(u32, u32)>> {
        if self.listening.is_none() {
            let size = match self.ask(INPUT, &[]) {
                Err(Error::Refused(why)) if why == "unsupported" => return Ok(None),
                size => size?,
            };
            let ([width, height], []) = size.as_chunks::<4>() else {
                return Err(Error::Protocol("picture size"));
            };
            let (width, height) = (u32::from_le_bytes(*width), u32::from_le_bytes(*height));
            if width == 0 || height == 0 {
                return Err(Error::Protocol("picture size"));
            }
            self.listening = Some((width, height));
            self.let_come = true;
        }
        Ok(self.listening)
    }

    /// What the player did over the picture since the last look, oldest
    /// first, without waiting: nothing before [`Scene::listen`]. The worker
    /// keeps what does not fit one look for the next, and says
    /// [`Input::Lost`] where it had to drop some.
    pub fn input(&mut self) -> Result<Vec<Input>> {
        if self.listening.is_none() {
            return Ok(Vec::new());
        }
        let mut buf = [0u8; MAX_RECORD];
        for _ in 0..MAX_EVENTS_PER_REPLY {
            if !self.speaks()? {
                break;
            }
            let (h, p) = envelope::read_message(&mut self.stream, &mut buf)?;
            if !self.event(&h, p)? {
                return Err(Error::Protocol("an answer nobody asked for"));
            }
        }
        if !self.let_come {
            self.send(INPUT, 0, &[])?;
            self.let_come = true;
        }
        Ok(std::mem::take(&mut self.told))
    }

    /// What the scene as last committed has at a point of the picture, in
    /// pixels from its top left corner: the nearest surface, passing through
    /// what is cut away or wholly clear, and through particles.
    pub fn pick(&mut self, x: f32, y: f32) -> Result<Option<Hit>> {
        let reply = self.ask(PICK, &[x.to_le_bytes(), y.to_le_bytes()].concat())?;
        match Hit::from_wire(&reply) {
            Some((version, hit)) if version == self.version => Ok(hit),
            _ => Err(Error::Protocol("pick")),
        }
    }

    /// Send a request and read up to its reply, noting events.
    fn ask(&mut self, op: u16, payload: &[u8]) -> Result<Vec<u8>> {
        self.send(op, flag::RESPONSE_EXPECTED, payload)?;
        self.stream.flush()?;
        let mut buf = [0u8; MAX_RECORD];
        for _ in 0..=MAX_EVENTS_PER_REPLY {
            let (h, p) = envelope::read_message(&mut self.stream, &mut buf)?;
            if self.event(&h, p)? {
                continue;
            }
            if h.op != op {
                return Err(Error::Protocol("reply to another request"));
            }
            return if h.flags == flag::IS_RESPONSE {
                Ok(p.to_vec())
            } else if h.flags == flag::IS_RESPONSE | flag::IS_ERROR {
                Err(Error::Refused(String::from_utf8_lossy(p).into_owned()))
            } else {
                Err(Error::Protocol("reply flags"))
            };
        }
        Err(Error::Protocol("events without end"))
    }

    /// A cooked geometry from the title's assets, by its SHA-256.
    pub fn geometry_asset(&mut self, hash: [u8; 32]) -> Result<Geometry> {
        let node = self.node()?;
        self.set(node, GEOMETRY_ASSET, &GeometryAssetParams { hash })?;
        Ok(Geometry(node))
    }

    /// A mesh's cooked targets from the title's assets, by their SHA-256.
    pub fn targets_asset(&mut self, hash: [u8; 32]) -> Result<Targets> {
        let node = self.node()?;
        self.set(node, TARGETS_ASSET, &TargetsAssetParams { hash })?;
        Ok(Targets(node))
    }

    /// `base` changed by `targets`, a weight for each: from one to
    /// [`MAX_TARGETS`] of them, none further from zero than
    /// [`MAX_WEIGHT`].
    pub fn morph(&mut self, base: Geometry, targets: Targets, weights: &[f32]) -> Result<Morph> {
        let count = u32::try_from(weights.len()).ok().filter(|n| (1..=MAX_TARGETS).contains(n));
        let count = count.ok_or(Error::Protocol("weights in a morph"))?;
        let node = self.node()?;
        self.set(node, MORPH, &MorphParams { geometry: base.0, targets: targets.0, weights: count })?;
        let mut payload = node.to_le_bytes().to_vec();
        payload.push(STREAM_ROWS);
        payload.extend(weights.iter().flat_map(|weight| weight.to_le_bytes()));
        self.send(DATA, 0, &payload)?;
        Ok(Morph { node, base, targets, weights: count })
    }

    /// Replace the weights from `first` on with `weights`, all of which the
    /// morph must already have. Only these are sent, and no vertex.
    pub fn set_weights(&mut self, morph: Morph, first: u32, weights: &[f32]) -> Result<()> {
        let end = u32::try_from(weights.len()).ok().and_then(|n| first.checked_add(n));
        if end.is_none_or(|end| end > morph.weights) {
            return Err(Error::Protocol("weights outside their morph"));
        }
        let mut payload = [morph.node.to_le_bytes(), first.to_le_bytes()].concat();
        payload.extend(weights.iter().flat_map(|weight| weight.to_le_bytes()));
        self.send(ROWS, 0, &payload)
    }

    /// Remove a morph. Every model that draws it must go in the same commit.
    pub fn remove_morph(&mut self, morph: Morph) -> Result<()> {
        self.clear(morph.node)
    }

    /// A cooked texture from the title's assets, by its SHA-256.
    pub fn texture_asset(&mut self, hash: [u8; 32]) -> Result<Texture> {
        let node = self.node()?;
        self.set(node, TEXTURE_ASSET, &TextureAssetParams { hash })?;
        Ok(Texture(node))
    }

    /// A surface: a base colour, each channel from zero to one, multiplied
    /// by a texture if one is given.
    pub fn material(&mut self, base_colour: [f32; 3], texture: Option<Texture>) -> Result<Material> {
        let node = self.node()?;
        let params = MaterialParams { base_colour, base_colour_texture: texture.map_or(0, |t| t.0) };
        self.set(node, MATERIAL, &params)?;
        Ok(Material(node))
    }

    /// A surface of the metallic-roughness model: what [`Scene::material`]
    /// takes, and its finish. A model, a batch and a skinned model are
    /// drawn with it as with any material.
    pub fn finish(&mut self, base_colour: [f32; 3], texture: Option<Texture>, finish: &Finish) -> Result<Material> {
        let made = Material(self.node()?);
        self.set_finish(made, base_colour, texture, finish)?;
        Ok(made)
    }

    /// Change a surface that [`Scene::finish`] made, on everything drawn
    /// with it: its record alone is sent.
    pub fn set_finish(
        &mut self,
        material: Material,
        base_colour: [f32; 3],
        texture: Option<Texture>,
        finish: &Finish,
    ) -> Result<()> {
        let named = |texture: Option<Texture>| texture.map_or(0, |t| t.0);
        let params = FinishParams {
            base_colour,
            base_colour_texture: named(texture),
            metallic: finish.metallic,
            roughness: finish.roughness,
            metallic_roughness_texture: named(finish.measures),
            normal_texture: named(finish.normal),
            normal_scale: finish.normal_scale,
            occlusion_texture: named(finish.occlusion),
            occlusion_strength: finish.occlusion_strength,
            emissive: finish.emissive,
            emissive_texture: named(finish.emissive_texture),
            alpha: finish.opacity,
            alpha_mode: match finish.alpha {
                Alpha::Opaque => fresco_3d::ALPHA_OPAQUE,
                Alpha::Cut(_) => fresco_3d::ALPHA_CUT,
                Alpha::Blended => fresco_3d::ALPHA_BLENDED,
            },
            alpha_cutoff: match finish.alpha {
                Alpha::Cut(cutoff) => cutoff,
                _ => 0.0,
            },
        };
        self.set(material.0, FINISH, &params)
    }

    /// A cooked surface stage from the title's assets, by its SHA-256. The
    /// worker takes it only if it passes admission, and refuses by the name
    /// of the check it failed (`stage: a loop`, and so on).
    pub fn stage_asset(&mut self, hash: [u8; 32]) -> Result<Stage> {
        let node = self.node()?;
        self.set(node, STAGE_ASSET, &StageAssetParams { hash, interface: STAGE_INTERFACE })?;
        Ok(Stage(node))
    }

    /// A material drawn by `stage`: what [`Scene::material`] takes, which
    /// the stage is given as its base colour, and sixteen numbers the stage
    /// reads as its own.
    pub fn staged(
        &mut self,
        base_colour: [f32; 3],
        texture: Option<Texture>,
        stage: Stage,
        own: [f32; 16],
    ) -> Result<Staged> {
        let staged = Staged { node: self.node()?, base_colour, texture: texture.map_or(0, |t| t.0), stage: stage.0 };
        self.set_own(staged, own)?;
        Ok(staged)
    }

    /// Other numbers for the stage of `staged`: 76 bytes of record, and no
    /// stage, geometry or texture sent again.
    pub fn set_own(&mut self, staged: Staged, own: [f32; 16]) -> Result<()> {
        let params = StagedParams {
            base_colour: staged.base_colour,
            base_colour_texture: staged.texture,
            stage: staged.stage,
            own,
        };
        self.set(staged.node, STAGED, &params)
    }

    pub fn model(&mut self, geometry: Geometry, material: Material, at: Placement) -> Result<Model> {
        let model = Model { node: self.node()?, geometry, material };
        self.place(model, at)?;
        Ok(model)
    }

    /// Move a model. Its geometry and material are named again; none of
    /// their bytes are sent.
    pub fn place(&mut self, model: Model, at: Placement) -> Result<()> {
        let params = ModelParams {
            geometry: model.geometry.0,
            material: model.material.0,
            world_from_mesh: at,
        };
        self.set(model.node, MODEL, &params)
    }

    /// The same model drawn with another material, at `at`: its record
    /// alone is sent.
    pub fn dress(&mut self, model: Model, material: Material, at: Placement) -> Result<Model> {
        let model = Model { material, ..model };
        self.place(model, at)?;
        Ok(model)
    }

    /// A batch of `rows.len()` rows, at least one and no more than
    /// [`MAX_BATCH_ROWS`]. The number is fixed for the batch's life.
    pub fn batch(&mut self, geometry: Geometry, material: Material, rows: &[Row]) -> Result<Batch> {
        let count = u32::try_from(rows.len()).ok().filter(|n| (1..=MAX_BATCH_ROWS).contains(n));
        let count = count.ok_or(Error::Protocol("rows in a batch"))?;
        let node = self.node()?;
        self.set(node, BATCH, &BatchParams { geometry: geometry.0, material: material.0, rows: count })?;
        let mut payload = Vec::with_capacity(MAX_RECORD);
        for chunk in rows.chunks(ROWS_PER_RECORD) {
            payload.clear();
            payload.extend(node.to_le_bytes());
            payload.push(STREAM_ROWS);
            chunk.iter().for_each(|row| row.write(&mut payload));
            self.send(DATA, 0, &payload)?;
        }
        Ok(Batch { node, rows: count })
    }

    /// Replace the rows from `first` on with `rows`, all of which the batch
    /// must already have. Only these rows are sent.
    pub fn set_rows(&mut self, batch: Batch, first: u32, rows: &[Row]) -> Result<()> {
        let end = u32::try_from(rows.len()).ok().and_then(|n| first.checked_add(n));
        if end.is_none_or(|end| end > batch.rows) {
            return Err(Error::Protocol("rows outside their batch"));
        }
        let mut payload = Vec::with_capacity(MAX_RECORD);
        for (i, chunk) in rows.chunks(ROWS_PER_RECORD).enumerate() {
            payload.clear();
            payload.extend(batch.node.to_le_bytes());
            payload.extend((first + (i * ROWS_PER_RECORD) as u32).to_le_bytes());
            chunk.iter().for_each(|row| row.write(&mut payload));
            self.send(ROWS, 0, &payload)?;
        }
        Ok(())
    }

    /// A pose of `joints.len()` joints, at least one and no more than
    /// [`MAX_POSE_JOINTS`]. The number is fixed for the pose's life. Each
    /// joint is three rows that take a position of the mesh to where the
    /// joint puts it: the joint's place times its inverse bind.
    pub fn pose(&mut self, joints: &[Joint]) -> Result<Pose> {
        let count = u32::try_from(joints.len()).ok().filter(|n| (1..=MAX_POSE_JOINTS).contains(n));
        let count = count.ok_or(Error::Protocol("joints in a pose"))?;
        let node = self.node()?;
        self.set(node, POSE, &PoseParams { joints: count })?;
        let mut payload = Vec::with_capacity(MAX_RECORD);
        for chunk in joints.chunks(JOINTS_PER_RECORD) {
            payload.clear();
            payload.extend(node.to_le_bytes());
            payload.push(STREAM_ROWS);
            joint_bytes(chunk, &mut payload);
            self.send(DATA, 0, &payload)?;
        }
        Ok(Pose { node, joints: count })
    }

    /// Replace the joints from `first` on with `joints`, all of which the
    /// pose must already have. Only these joints are sent.
    pub fn set_joints(&mut self, pose: Pose, first: u32, joints: &[Joint]) -> Result<()> {
        let end = u32::try_from(joints.len()).ok().and_then(|n| first.checked_add(n));
        if end.is_none_or(|end| end > pose.joints) {
            return Err(Error::Protocol("joints outside their pose"));
        }
        let mut payload = Vec::with_capacity(MAX_RECORD);
        for (i, chunk) in joints.chunks(JOINTS_PER_RECORD).enumerate() {
            payload.clear();
            payload.extend(pose.node.to_le_bytes());
            payload.extend((first + (i * JOINTS_PER_RECORD) as u32).to_le_bytes());
            joint_bytes(chunk, &mut payload);
            self.send(ROWS, 0, &payload)?;
        }
        Ok(())
    }

    /// A model of a geometry that has a skin, drawn where `pose` puts it
    /// and then placed by `at`. The pose must have every joint the skin
    /// names.
    pub fn skinned(&mut self, geometry: Geometry, material: Material, pose: Pose, at: Placement) -> Result<Skinned> {
        let model = Skinned { node: self.node()?, geometry, material, pose };
        self.place_skinned(model, at)?;
        Ok(model)
    }

    /// Move a skinned model as a whole; its pose moves its parts.
    pub fn place_skinned(&mut self, model: Skinned, at: Placement) -> Result<()> {
        let params = SkinnedParams {
            geometry: model.geometry.0,
            material: model.material.0,
            pose: model.pose.node,
            world_from_mesh: at,
        };
        self.set(model.node, SKINNED, &params)
    }

    /// The same skinned model drawn with another material, at `at`.
    pub fn dress_skinned(&mut self, model: Skinned, material: Material, at: Placement) -> Result<Skinned> {
        let model = Skinned { material, ..model };
        self.place_skinned(model, at)?;
        Ok(model)
    }

    fn clear(&mut self, node_id: u32) -> Result<()> {
        let payload =
            fresco_protocol::encode(&SceneNodeClearPayload { node_id }).map_err(|_| Error::Protocol("encode"))?;
        self.send(control::OP_SCENE_NODE_CLEAR, 0, &payload)
    }

    pub fn remove_skinned(&mut self, model: Skinned) -> Result<()> {
        self.clear(model.node)
    }

    /// Remove a pose. Every model drawn under it must go in the same commit.
    /// A source of particles (see [`EmitterParams`]); `texture`, if any,
    /// multiplies their colour. The worker refuses the commit if a number
    /// is out of range or the ceiling is too small for the rate and the
    /// lifetime.
    pub fn emitter(&mut self, params: &EmitterParams, texture: Option<Texture>) -> Result<Emitter> {
        let node = self.node()?;
        let emitter = Emitter { node, texture: texture.map_or(0, |t| t.0) };
        self.set_emitter(emitter, params)?;
        Ok(emitter)
    }

    /// The emitter as `params` now describe it: a later age moves its
    /// particles. The handle's texture is kept; `params.texture` is not
    /// read.
    pub fn set_emitter(&mut self, emitter: Emitter, params: &EmitterParams) -> Result<()> {
        self.set(emitter.node, EMITTER, &EmitterParams { texture: emitter.texture, ..params.clone() })
    }

    pub fn remove_emitter(&mut self, emitter: Emitter) -> Result<()> {
        self.clear(emitter.node)
    }

    pub fn remove_pose(&mut self, pose: Pose) -> Result<()> {
        self.clear(pose.node)
    }

    pub fn remove_batch(&mut self, batch: Batch) -> Result<()> {
        let payload = fresco_protocol::encode(&SceneNodeClearPayload { node_id: batch.node })
            .map_err(|_| Error::Protocol("encode"))?;
        self.send(control::OP_SCENE_NODE_CLEAR, 0, &payload)
    }

    pub fn remove(&mut self, model: Model) -> Result<()> {
        let payload = fresco_protocol::encode(&SceneNodeClearPayload { node_id: model.node })
            .map_err(|_| Error::Protocol("encode"))?;
        self.send(control::OP_SCENE_NODE_CLEAR, 0, &payload)
    }

    pub fn set_camera(&mut self, camera: &Camera) -> Result<()> {
        let node = match self.camera {
            Some(node) => node,
            None => self.node()?,
        };
        self.camera = Some(node);
        self.set(node, CAMERA, camera)
    }

    pub fn set_environment(&mut self, environment: &Environment) -> Result<()> {
        let node = match self.environment {
            Some(node) => node,
            None => self.node()?,
        };
        self.environment = Some(node);
        self.set(node, ENVIRONMENT, environment)
    }

    /// Put a point light or a spot in the scene: at most
    /// `fresco_3d::MAX_LIGHTS`, each within the record's limits, or the
    /// frame that would show it is refused. It casts no shadow.
    pub fn light(&mut self, light: &Light) -> Result<Lamp> {
        let lamp = Lamp(self.node()?);
        self.set_light(lamp, light)?;
        Ok(lamp)
    }

    /// Move a light or change it.
    pub fn set_light(&mut self, lamp: Lamp, light: &Light) -> Result<()> {
        self.set(lamp.0, fresco_3d::LIGHT, light)
    }

    pub fn set_sun(&mut self, sun: &Sun) -> Result<()> {
        let node = match self.sun {
            Some(node) => node,
            None => self.node()?,
        };
        self.sun = Some(node);
        self.set(node, SUN, sun)
    }

    /// Make everything staged since the last commit the scene, together. It
    /// returns the new version once the worker has checked the edits, before
    /// any frame of it exists.
    pub fn commit(&mut self) -> Result<u64> {
        let mut payload = self.handle.to_vec();
        payload.extend_from_slice(&self.version.to_le_bytes());
        let reply = self.ask(ACCEPT, &payload)?;
        let version = reply.get(..8).and_then(|b| <[u8; 8]>::try_from(b).ok());
        self.version = u64::from_le_bytes(version.ok_or(Error::Protocol("commit reply"))?);
        Ok(self.version)
    }

    /// Wait until the last commit is on show, with all the worker makes
    /// for a scene when it first draws it. Returns the version shown, which
    /// is an earlier one if the renderer refused the last.
    pub fn settle(&mut self) -> Result<u64> {
        self.settle_within(SETTLED)
    }

    fn settle_within(&mut self, bound: std::time::Duration) -> Result<u64> {
        self.stream.set_read_timeout(Some(bound))?;
        let reply = self.ask(SETTLE, &[]);
        self.stream.set_read_timeout(Some(STALL))?;
        let reply = reply.map_err(|e| match e {
            Error::Io(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                self.shutdown();
                Error::Unsettled
            }
            other => other,
        })?;
        reply.as_slice().try_into().map(u64::from_le_bytes).map_err(|_| Error::Protocol("settle reply"))
    }

    /// Close the channel. Every later call fails; the worker sees its
    /// owner leave.
    pub fn shutdown(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// A long-lived worker's counts. The diagnostic worker refuses this.
    pub fn stats(&mut self) -> Result<Stats> {
        let reply = self.ask(STATS, &[])?;
        let word = |at: usize| -> Option<u64> {
            Some(u64::from_le_bytes(reply.get(at..at + 8)?.try_into().ok()?))
        };
        match (word(0), word(8), word(16), word(24), word(32)) {
            (Some(frames), Some(shown), Some(device_bytes), Some(lights_left_out), Some(blended_left_out)) => {
                Ok(Stats { frames, shown, device_bytes, lights_left_out, blended_left_out })
            }
            _ => Err(Error::Protocol("stats reply")),
        }
    }

    pub fn frame_times(&mut self) -> Result<FrameTimes> {
        Ok(self.frame_split()?.whole)
    }

    pub fn frame_split(&mut self) -> Result<FrameSplit> {
        let reply = self.ask(TIMES, &[])?;
        let word = |at: usize| -> Option<u64> {
            Some(u64::from_le_bytes(reply.get(at..at.checked_add(8)?)?.try_into().ok()?))
        };
        let group = |at: usize| -> Option<FrameTimes> {
            Some(FrameTimes {
                frames: word(at)?,
                median: word(at + 8)?,
                p95: word(at + 16)?,
                p99: word(at + 24)?,
                longest: word(at + 32)?,
            })
        };
        match (reply.len(), group(0), group(40), group(80)) {
            (120, Some(whole), Some(drawing), Some(showing)) => Ok(FrameSplit { whole, drawing, showing }),
            _ => Err(Error::Protocol("frame times reply")),
        }
    }

    /// Leave. The worker draws the last committed version first; the frames
    /// announced and the version last shown are returned.
    pub fn quit(mut self) -> Result<(u64, u64)> {
        self.ask(QUIT, &[])?;
        Ok((self.frames, self.shown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(stream: UnixStream) -> Scene {
        Scene {
            stream,
            handle: [0; 24],
            limits: Limits { record_bytes: 0, scene_bytes: 0, nodes: 0, geometry_triangles: 0, view_extent: 0 },
            version: 0,
            next_node: 1,
            camera: None,
            environment: None,
            sun: None,
            frames: 0,
            shown: 0,
            sent: 0,
            listening: None,
            let_come: false,
            told: Vec::new(),
        }
    }

    /// A worker that is there and does not answer is told from one that is
    /// gone, and is not listened to again.
    #[test]
    fn a_scene_never_shown_is_not_a_lost_worker() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut stuck = scene(ours);
        let bound = std::time::Duration::from_millis(50);
        assert!(matches!(stuck.settle_within(bound), Err(Error::Unsettled)));
        assert!(matches!(stuck.settle_within(bound), Err(Error::Io(_))));
        drop(theirs);
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        assert!(matches!(scene(ours).settle_within(bound), Err(Error::Io(_))));
    }

    #[test]
    fn a_worker_is_let_send_one_batch_at_a_time_and_none_it_was_not_let() {
        let key = |usage| Input::Key { usage, pressed: true, repeat: false, modifiers: 0 };
        let tell = |to: &mut UnixStream, events: &[Input]| {
            let bytes: Vec<u8> = events.iter().flat_map(Input::to_wire).collect();
            let h = Header::new(CLASS_DISPLAY, INPUT, 0, bytes.len() as u32);
            envelope::write_message(to, h, &bytes).unwrap();
        };
        // What the worker has been let send since it last looked.
        let let_come = |from: &mut UnixStream| {
            from.set_nonblocking(true).unwrap();
            let mut buf = [0u8; 1024];
            let mut times = 0;
            while let Ok((h, p)) = envelope::read_message(from, &mut buf) {
                assert_eq!((h.op, h.flags, p.len()), (INPUT, 0, 0));
                times += 1;
            }
            from.set_nonblocking(false).unwrap();
            times
        };
        let listening = || {
            let (ours, theirs) = UnixStream::pair().unwrap();
            (Scene { listening: Some((64, 36)), let_come: true, ..scene(ours) }, theirs)
        };

        // Looking does not wait, and asks for no second batch before the
        // first has come.
        let (mut held, mut worker) = listening();
        for _ in 0..3 {
            assert_eq!(held.input().unwrap(), []);
        }
        assert_eq!(let_come(&mut worker), 0);
        tell(&mut worker, &[key(1), key(2)]);
        assert_eq!(held.input().unwrap(), [key(1), key(2)]);
        assert_eq!(held.input().unwrap(), []);
        assert_eq!(let_come(&mut worker), 1);
        // One that came before a reply is kept for the next look.
        tell(&mut worker, &[key(3)]);
        let stats = [0u8; 40];
        let h = Header::new(CLASS_DISPLAY, STATS, flag::IS_RESPONSE, 40);
        envelope::write_message(&mut worker, h, &stats).unwrap();
        held.stats().unwrap();
        assert_eq!(held.input().unwrap(), [key(3)]);

        // Two batches for one: the second was not let come.
        let (mut held, mut worker) = listening();
        tell(&mut worker, &[key(1)]);
        tell(&mut worker, &[key(2)]);
        assert!(matches!(held.input(), Err(Error::Protocol(_))));
        // A batch that is none, and one to a game that never asked.
        let (mut held, mut worker) = listening();
        tell(&mut worker, &[]);
        assert!(matches!(held.input(), Err(Error::Protocol("input"))));
        let (ours, mut worker) = UnixStream::pair().unwrap();
        let mut deaf = scene(ours);
        tell(&mut worker, &[key(1)]);
        assert_eq!(deaf.input().unwrap(), []);
        assert!(matches!(deaf.stats(), Err(Error::Protocol(_))));
    }
}
