//! Layer 3: the only thing the renderer calls. A backend owns every GPU
//! handle; the renderer holds small ids and plain bytes.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// The device or backend lacks something the renderer needs, by name.
    Unsupported(&'static str),
    /// The renderer asked for something malformed.
    Invalid(&'static str),
    /// The device failed a call that should have worked.
    Device(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Invalid(what) => write!(f, "invalid: {what}"),
            Self::Device(what) => write!(f, "device: {what}"),
        }
    }
}
impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufferId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PipelineId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TargetId(pub u32);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferUse {
    Vertex,
    /// 32-bit indices.
    Index,
    /// Rows read once an instance by a pipeline that takes rows
    /// ([`ROW_BYTES`] each). Rewritten in place, as joints are.
    Rows,
    /// The joints of one pose, read by a pipeline that skins: 1 to
    /// [`MAX_JOINTS`] of [`JOINT_BYTES`] each, three rows of four floats
    /// that take a mesh position (p, 1) to where that joint puts it.
    /// Rewritten in place, as rows are.
    Joints,
    /// A surface stage's own numbers for one material: [`OWN_BYTES`], read
    /// by a pipeline made with [`PipelineDesc::own`]. Rewritten in place.
    Own,
}

/// Sixteen floats.
pub const OWN_BYTES: u32 = 64;

pub const JOINT_BYTES: u32 = 48;
/// The most joints one draw is skinned by.
pub const MAX_JOINTS: u32 = 256;

/// One instance's row: three rows of four floats that place the mesh (a
/// position p goes to the three dot products with (p, 1)), then a tint of
/// four bytes, each 0..=255 for 0..=1.
pub const ROW_BYTES: u32 = 52;

/// The largest block of per-draw constants every backend takes.
pub const MAX_DRAW_CONSTANTS: usize = 128;

/// The largest block of per-pass constants every backend takes.
pub const MAX_FRAME_CONSTANTS: usize = 512;
/// The most bytes of a scene pass's table of lights.
pub const MAX_LIGHT_TABLE: usize = 12288 + MAX_SPOT_SHADOWS * 64 + 32;

/// A pipeline that draws indexed triangles of three-float positions, from
/// both sides.
///
/// A scene pipeline draws into the device's target: colour, visibility and
/// depth, the nearer fragment winning with depth one at the near plane
/// falling to zero far away. Its stages may read the pass's frame constants
/// as the uniform block at set 0, binding 0, and its fragment stage may
/// sample the pass's shadow target, a depth image, at set 0, binding 1, and
/// the draw's texture at set 1, binding 0: blended between texels, repeating,
/// decoded from sRGB, and white for a draw that names none.
///
/// A shadow pipeline has no fragment stage and draws depth alone into a
/// shadow target: zero nearest, one farthest and where nothing is drawn.
pub struct PipelineDesc<'a> {
    pub vertex: &'a [u32],
    /// `None` makes this a shadow pipeline.
    pub fragment: Option<&'a [u32]>,
    /// Bytes from one vertex to the next; the position is its first twelve.
    pub vertex_stride: u32,
    /// Where in a vertex its two-float texture coordinate is, for a vertex
    /// stage that reads one at location 1.
    pub uv_offset: Option<u32>,
    /// Where in a vertex its three-float normal is, for a vertex stage
    /// that reads one at location 8.
    pub normal_offset: Option<u32>,
    /// Bytes of per-draw constants the stages read: a multiple of four, and
    /// not zero but for a show pipeline.
    pub draw_constants: u32,
    /// The vertex stage reads an instance's row: its three placing rows at
    /// locations 2, 3 and 4 and its tint at location 5. Every draw with
    /// this pipeline names rows.
    pub rows: bool,
    /// Where in a vertex its skin is, eight bytes: four joint numbers, then
    /// four weights, each 0..=255 for 0..=1. The vertex stage reads them at
    /// locations 6 (unsigned) and 7 (normalised) and the draw's joints as
    /// `vec4[3 * MAX_JOINTS]`, three rows a joint, in the uniform block at
    /// set 2, binding 0. Every draw with this pipeline names joints, and
    /// the pipeline takes no rows.
    pub skin: Option<u32>,
    /// A scene pipeline that adds to what is drawn instead of replacing
    /// it: its colour is combined with the colour already there, it is
    /// hidden by nearer fragments drawn before it and hides nothing
    /// itself, and it writes neither visibility nor the shown colour. A
    /// pass that draws with one names a [`Pass::show`].
    pub blend: Option<Blend>,
    /// A show pipeline: drawn after a scene pass's draws, into the shown
    /// colour alone, every pixel of it. Its fragment stage samples the
    /// pass's finished colour at set 1, binding 0, unfiltered, with (0, 0)
    /// the top left texel's corner and (1, 1) the bottom right's, and its
    /// one output is the bytes shown. It reads no frame constants, takes
    /// no rows, skin or blend, and a backend may not have one.
    pub show: bool,
    /// A scene pipeline whose fragment stage is a game's own surface stage:
    /// it reads the draw's own numbers as `vec4[4]` in the uniform block
    /// at set 3, binding 0. Every draw with this pipeline names an own
    /// buffer, and the pipeline takes no rows, skin or blend and shows
    /// nothing.
    pub own: bool,
    /// A scene pipeline whose fragment stage lights a finish: it reads the
    /// draw's finish numbers as `vec4[4]` in the uniform block at set 3,
    /// binding 0, and beside the draw's texture four more of its group at
    /// set 1: bindings 1 to 3 as plain numbers, a byte over 255 (measures,
    /// a normal, occlusion), and binding 4 decoded from sRGB like binding
    /// 0; each white where the group names none. Every draw with this
    /// pipeline names an own buffer. It may take rows or a skin and may
    /// blend; it is no surface stage's and shows nothing.
    pub finish: bool,
    /// A shadow pipeline that leaves out where a cut-out surface is
    /// absent: it has a fragment stage, which samples the draw's texture
    /// at set 1, binding 0 and reads the draw's constants, and depth is
    /// written where that stage does not discard. It takes texture
    /// coordinates, may take rows or a skin, and is nothing else.
    pub cut: bool,
    /// A scene depth-only pre-pass pipeline: reverse-Z (`CompareOp::GREATER`,
    /// depth write enabled, 0 colour attachments, cleared to `0.0`). Never
    /// treated as a shadow pipeline even when `fragment` is `None`. May carry
    /// a fragment stage only with `cut: true` for cut-out alpha discard.
    /// Must not be combined with `depth_equal`, `show`, `own`, or `blend.is_some()`.
    pub depth_only: bool,
    /// A scene colour-pass pipeline executed after a depth pre-pass:
    /// `CompareOp::EQUAL`, `depth_write_enable = false`, `depth_test_enable = true`.
    /// Must not be combined with `depth_only`, shadow (`fragment.is_none() || cut`),
    /// `show`, or `blend.is_some()`.
    pub depth_equal: bool,
}

/// How a blending pipeline's colour joins the colour already drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blend {
    /// The sum of the two: the colour's alpha is not read.
    Add,
    /// The colour, already multiplied by its alpha, over the other: the
    /// colour plus the other times one minus alpha.
    Over,
}

/// The instances of one draw: `count` rows of a [`BufferUse::Rows`] buffer
/// from row `first`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rows {
    pub buffer: BufferId,
    pub first: u32,
    pub count: u32,
}

pub struct Draw {
    pub vertices: BufferId,
    pub indices: BufferId,
    pub index_count: u32,
    /// Exactly the pipeline's `draw_constants` bytes.
    pub constants: Vec<u8>,
    /// What a scene pipeline's fragment stage samples; white if `None`.
    /// For a finish pipeline a group names all five of its textures, and
    /// a lone texture is the first of five with the others white.
    pub texture: Option<TextureId>,
    /// Drawn with this pipeline in place of the pass's; it must be of the
    /// same kind (scene or shadow).
    pub pipeline: Option<PipelineId>,
    /// Drawn once for each row, by a pipeline that takes rows; `None` for
    /// one that takes none.
    pub rows: Option<Rows>,
    /// The [`BufferUse::Joints`] buffer a pipeline that skins reads; `None`
    /// for one that does not. A joint number past the buffer's joints
    /// reads zeros.
    pub joints: Option<BufferId>,
    /// The own numbers a surface stage's pipeline reads for this draw.
    pub own: Option<BufferId>,
}

pub struct Pass<'a> {
    pub pipeline: PipelineId,
    /// The shadow target a shadow pipeline draws into, or the one a scene
    /// pipeline samples. A sampled target must have been drawn into.
    pub shadow: TargetId,
    /// Colour where a scene pass draws nothing. Visibility is zero there.
    pub clear: [f32; 4],
    /// At most [`MAX_FRAME_CONSTANTS`] bytes for a scene pass's uniform
    /// block, the rest of which reads as zeros; a shadow pass takes none.
    pub frame_constants: &'a [u8],
    pub draws: &'a [Draw],
    /// After a scene pass's draws, write the shown colour again from the
    /// finished colour: one draw, whose pipeline is a show pipeline. A
    /// scene pass with a blending draw needs it for what
    /// [`Readback::Shown`] reads to be the frame; `None` for a shadow pass.
    pub show: Option<&'a Draw>,
    /// What a scene pass's stages read of the scene's lights; `None` for
    /// a shadow pass and for a scene without lights, whose stages must
    /// then be told so in the frame constants and read neither.
    pub lights: Option<Lights<'a>>,
    /// The sun's maps of what is further from the eye than `shadow`
    /// holds, sampled as depth at set 0 bindings 8 and 9; each must have
    /// been drawn into. `None` reads `shadow`, and so for a shadow pass.
    pub far_shadows: [Option<TargetId>; 2],
    /// Optional opaque/cut-out draws to populate the scene depth buffer
    /// before `draws`. When non-empty, executes a reverse-Z depth-only
    /// pre-pass (`CLEAR` depth to `0.0`, `STORE`), inserts a
    /// `LATE_FRAGMENT_TESTS -> EARLY_FRAGMENT_TESTS` barrier, and runs
    /// `draws` with `LOAD_OP_LOAD` on depth. When empty (`&[]`), runs
    /// standard forward rendering. Must be empty on shadow passes, and every
    /// draw must name a `depth_only` pipeline.
    pub depth_prepass: &'a [Draw],
}

/// A scene pass's lights, for its stages at set 0.
#[derive(Clone, Copy)]
pub struct Lights<'a> {
    /// At most [`MAX_LIGHT_TABLE`] bytes for the uniform block at binding
    /// 2, `vec4[768]`; what it leaves out reads as zeros there, whatever
    /// the frame before had.
    pub table: &'a [u8],
    /// A texture made by [`Device::create_texture_plain`], sampled at
    /// binding 3 unfiltered, its bytes as plain numbers over 255.
    pub cells: TextureId,
    /// The shadow targets of the spots that cast shadows, sampled as
    /// depth at bindings 4 to 7; each must have been drawn into. A
    /// place with `None` reads the pass's own shadow target.
    pub shadows: [Option<TargetId>; MAX_SPOT_SHADOWS],
}

/// The most shadow targets a scene pass samples beside its own.
pub const MAX_SPOT_SHADOWS: usize = 4;

pub trait Device {
    /// The adapter, for evidence. A number means nothing without it.
    fn name(&self) -> String;
    /// Width and height of the target in pixels.
    fn extent(&self) -> (u32, u32);
    /// A vertex or index buffer holds `bytes` until it is destroyed, and an
    /// id is never given out twice. The renderer's kept shadow map relies
    /// on both. [`BufferUse::Rows`] and [`BufferUse::Joints`] buffers are
    /// the exception, rewritten by [`Device::write_buffer`]: whoever keeps
    /// something drawn from them counts their writes.
    fn create_buffer(&mut self, usage: BufferUse, bytes: &[u8]) -> Result<BufferId>;
    /// Replace the bytes of a rows or joints buffer from `offset`.
    /// The range lies inside the buffer and no pass is outstanding.
    fn write_buffer(&mut self, _buffer: BufferId, _offset: u64, _bytes: &[u8]) -> Result<()> {
        Err(Error::Invalid("this device rewrites no buffer"))
    }
    /// Unknown ids are ignored.
    fn destroy_buffer(&mut self, buffer: BufferId);
    fn create_pipeline(&mut self, desc: &PipelineDesc<'_>) -> Result<PipelineId>;
    /// An image of four bytes a texel, rows top to bottom: sRGB-encoded red,
    /// green and blue, then alpha. `rgba` is exactly `width * height * 4` long.
    fn create_texture(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<TextureId>;
    /// The same image read as plain numbers, a byte over 255, with no
    /// decoding: what a finish pipeline samples at bindings 1 to 3.
    fn create_texture_plain(&mut self, _width: u32, _height: u32, _rgba: &[u8]) -> Result<TextureId> {
        Err(Error::Unsupported("textures of plain numbers"))
    }
    /// An image and its smaller levels, the image first: each level half
    /// the one before in width and in height, rounded down and no less
    /// than one, with its width, its height and its texels as
    /// [`Device::create_texture`] takes them; read as colour or, `plain`,
    /// as numbers. A shader reads the level it names, blended between two.
    fn create_texture_levels(&mut self, _plain: bool, _levels: &[(u32, u32, &[u8])]) -> Result<TextureId> {
        Err(Error::Unsupported("textures with levels"))
    }
    /// The five textures of one finish, for a draw to name as its
    /// texture: the base colour, the measures, the normal, the occlusion
    /// and the glow; white where `None`. The second, third and fourth are
    /// plain textures and the others are not. A group is destroyed as a
    /// texture is, and ends with the first of its members to be destroyed.
    fn create_texture_group(&mut self, _members: [Option<TextureId>; 5]) -> Result<TextureId> {
        Err(Error::Unsupported("groups of textures"))
    }
    /// Unknown ids are ignored.
    fn destroy_texture(&mut self, texture: TextureId);
    /// A square depth image of this many pixels a side for shadow passes.
    fn create_shadow_target(&mut self, side: u32) -> Result<TargetId>;
    /// Draw one pass and wait until it is complete.
    fn render(&mut self, pass: &Pass<'_>) -> Result<()>;
    /// The colour of the last scene pass, rows top to bottom.
    fn read_colour(&mut self) -> Result<Vec<[f32; 4]>>;
    /// The two visibility words of the last scene pass, rows top to bottom.
    fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>>;
    /// What the scene passes from now on leave to read. A device that keeps
    /// everything whatever it is told need not override this.
    fn set_readback(&mut self, _readback: Readback) {}
    /// For a measurement: from now on time each shadow pass, each scene
    /// pass, each scene pass's copies (submitted by themselves, which a
    /// device does only while it is timing) and each read of shown bytes.
    fn time_parts(&mut self) {}
    /// The count and the 10th percentile, median and 90th percentile, in microseconds, of the shadow passes,
    /// scene passes, copies and reads timed; `None` if nothing is timed.
    fn parts(&self) -> Option<[(usize, [u64; 3]); 4]> {
        None
    }
    /// Hardware GPU pass durations in microseconds timed since
    /// [`Device::time_parts`]; `None` if nothing is timed or the device
    /// does not support hardware timestamp queries (`valid_bits == 0`).
    fn gpu_parts(&self) -> Option<GpuParts> {
        None
    }
    /// Hardware GPU timestamp counter metadata, if supported by this device.
    fn gpu_timestamp_info(&self) -> Option<GpuTimestampInfo> {
        None
    }
    /// Positive-control calibration comparing hardware GPU timestamp deltas
    /// against host `CLOCK_MONOTONIC` (`Instant`), updating and returning
    /// [`GpuTimestampInfo::calibration_ratio`] when timestamps are supported.
    fn calibrate_gpu_timestamps(&mut self) -> Result<Option<GpuTimestampInfo>> {
        Ok(self.gpu_timestamp_info())
    }
    /// Make now what passes would draw with `pipelines`: shadow passes
    /// with a shadow pipeline, scene passes with any other, in frames that
    /// show themselves by a draw of their own (`showing`) or not. A
    /// device that makes a pipeline whole in `create_pipeline` need not
    /// override this; one that waits for the first draw finds here what
    /// will be drawn with in some later frame.
    fn make_ready(&mut self, _pipelines: &[PipelineId], _showing: bool) -> Result<()> {
        Ok(())
    }
    /// How many pipelines were made so far, in a frame or before the first.
    fn pipelines_made(&self) -> u64 {
        0
    }
    /// How long the last scene pass timed took, in microseconds; `None`
    /// if nothing is timed or none has run.
    fn last_scene(&self) -> Option<u64> {
        None
    }
    /// The last scene pass as it is shown: four bytes a pixel, rows top to
    /// bottom, sRGB-encoded red, green and blue clamped to 0..=1, then 255.
    /// A device with no target of its own for it encodes its colour here.
    fn read_shown(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let colour = self.read_colour()?;
        crate::display::encode(&colour, out).map_err(|_| Error::Invalid("a sample that is not a number"))
    }
    /// Query the §5 per-frame target budget (Curia smoothness + quality bias +
    /// live GPU thermal headroom tier), if supported by this device.
    fn target_budget(&self) -> Option<crate::quality::TargetBudget> {
        None
    }
    /// Adjust the active dynamic render extent inside the pre-allocated surface
    /// without reallocating backing storage (`1 <= width <= extent.0`,
    /// `1 <= height <= extent.1`).
    fn set_render_scale(&mut self, _width: u32, _height: u32) -> Result<()> {
        Ok(())
    }
    /// Toggle Step 1.4 Visibility Buffer + tile-classified compute shading.
    ///
    /// Returns `Ok(true)` when enabled on a supporting backend, `Ok(false)` when
    /// disabled, or `Err` if explicitly enabled on a backend that does not
    /// advertise `CAP_VISBUF`.
    fn set_visbuf(&mut self, enabled: bool) -> Result<bool> {
        if enabled {
            Err(Error::Device(
                "backend does not support visibility buffer shading".to_string(),
            ))
        } else {
            Ok(false)
        }
    }
}

/// What a scene pass leaves for the host to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readback {
    /// Colour as drawn (32-bit float) and visibility: what a check against
    /// the reference, or a dump, needs.
    Check,
    /// Only the frame as it is shown, 8 bits a channel.
    Shown,
    /// Render the shown target (identical pipelines and show pass as [`Self::Shown`])
    /// without transferring pixels back to the host every frame. Callers on
    /// devices that retain the last shown surface (`NativeDevice`) may still
    /// fetch it on demand via `Renderer::read_shown_last`.
    None,
}

impl Readback {
    /// True when the renderer targets the 8-bit display-referred shown surface
    /// (whether or not pixels are read back on every frame).
    pub const fn is_shown_target(self) -> bool {
        matches!(self, Self::Shown | Self::None)
    }
}

/// Hardware GPU timestamp counter metadata reported by a [`Device`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuTimestampInfo {
    pub valid_bits: u32,
    pub period_ns: f32,
    /// Ratio `(gpu_delta_ns / cpu_monotonic_delta_ns)` from positive-control calibration, if measured.
    pub calibration_ratio: Option<f64>,
}

/// Hardware GPU pass durations in microseconds: `(count, [p10, median, p90])`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuParts {
    pub shadow: (usize, [u64; 3]),
    pub depth_prepass: (usize, [u64; 3]),
    pub scene_colour: (usize, [u64; 3]),
    pub show: (usize, [u64; 3]),
}
