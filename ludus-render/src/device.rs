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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PipelineId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferUse {
    Vertex,
    /// 32-bit indices.
    Index,
}

/// The largest block of per-draw constants every backend takes.
pub const MAX_DRAW_CONSTANTS: usize = 128;

/// A pipeline that draws indexed triangles of three-float positions into the
/// device's target: colour, visibility and depth. Triangles are drawn from
/// both sides, and the nearer fragment wins with depth one at the near plane
/// falling to zero far away.
pub struct PipelineDesc<'a> {
    pub vertex: &'a [u32],
    pub fragment: &'a [u32],
    /// Bytes from one vertex to the next; the position is its first twelve.
    pub vertex_stride: u32,
    /// Bytes of per-draw constants both stages read.
    pub draw_constants: u32,
}

pub struct Draw {
    pub vertices: BufferId,
    pub indices: BufferId,
    pub index_count: u32,
    /// Exactly the pipeline's `draw_constants` bytes.
    pub constants: Vec<u8>,
}

pub struct Pass<'a> {
    pub pipeline: PipelineId,
    /// Colour where nothing is drawn. Visibility is zero there.
    pub clear: [f32; 4],
    pub draws: &'a [Draw],
}

pub trait Device {
    /// The adapter, for evidence. A number means nothing without it.
    fn name(&self) -> String;
    /// Width and height of the target in pixels.
    fn extent(&self) -> (u32, u32);
    fn create_buffer(&mut self, usage: BufferUse, bytes: &[u8]) -> Result<BufferId>;
    /// Unknown ids are ignored.
    fn destroy_buffer(&mut self, buffer: BufferId);
    fn create_pipeline(&mut self, desc: &PipelineDesc<'_>) -> Result<PipelineId>;
    /// Draw one pass into the target and wait until it is complete.
    fn render(&mut self, pass: &Pass<'_>) -> Result<()>;
    /// The colour of the last pass, rows top to bottom.
    fn read_colour(&mut self) -> Result<Vec<[f32; 4]>>;
    /// The two visibility words of the last pass, rows top to bottom.
    fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>>;
}
