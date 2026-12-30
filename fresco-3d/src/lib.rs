//! Private per-connection physical scenes. The launch authority binds a
//! worker to one owner and supplies its token, generation and capacity.

#![deny(clippy::undocumented_unsafe_blocks)]
use std::collections::BTreeMap;
use std::sync::Arc;

use fresco_protocol::mesh::{MeshParams, MAX_TRIANGLES, MAX_VERTICES};
use fresco_protocol::{scene_ops::ATRIUM_CORE_MESH, SceneNodeSetPayload};
use serde::{Deserialize, Serialize};

mod emitter;
mod input;
mod morph;
mod stage;
mod render;
pub mod shade;
pub use emitter::{
    facing, sprayed, EmitterParams, Particle, BLEND_ADD, BLEND_OVER, MAX_EMITTER_PARTICLES, MAX_PARTICLE_VIEW,
    MAX_SCENE_FILL, MAX_SCENE_PARTICLES,
};
pub use input::{input_batch, Hit, Input, HIT_BYTES, INPUT, INPUT_BYTES, MAX_INPUT_BATCH, MAX_INPUT_PLACE, PICK};
pub use morph::{
    cook_targets, Morph, MorphParams, Target, Targets, TargetsAssetParams, COOKED_TARGETS_HEADER, COOKED_TARGETS_MAGIC,
    MAX_SCENE_DELTAS, MAX_TARGETS, MAX_WEIGHT, MORPH, MORPH_WEIGHT_BYTES, TARGETS_ASSET,
};
pub use stage::{admit as admit_stage, Stage, MAX_STAGE_BYTES, MAX_STAGE_WORK, STAGE_INTERFACE, STAGE_OWN_BYTES};
pub use render::{frame_at, primary_at, shaded_as, shaded_at, shaded_without_levels, SurfaceInputs, HEIGHT, MAX_EXTENT, WIDTH};

pub const HELLO: u16 = 1;
pub const QUIT: u16 = 2;
pub const NEGOTIATE: u16 = 3;
pub const COLOUR: u32 = 0x6001;
pub const MAX_AUTHORIZED_OPS: usize = 64;
pub const NEGOTIATE_REQUEST_LEN: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum OperationScope {
    /// Available to any title under ordinary graphics grants.
    Public,
    /// Bundled inside one signed title tree; restricted to that title.
    TitlePrivate,
    /// Redistributable vendor artifact; requires an explicit per-title grant.
    VendorShared,
}

/// One authorized operation entry in a worker connection's generation-local table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizedOperation {
    pub digest: [u8; 32],
    pub name: String,
    pub operation: u32,
    pub schema: u32,
    pub scope: OperationScope,
}

/// Zero-allocation validator for [`AuthorizedOperation`] descriptors.
pub(crate) fn valid_op_descriptor_bytes(operation: u32, schema: u32, name: &[u8]) -> bool {
    if operation == 0 || schema == 0 || name.is_empty() || name.len() > 128 {
        return false;
    }
    let mut i = 0usize;
    while i < name.len() {
        let b = name[i];
        if !(b.is_ascii_alphanumeric() || b == b'.' || b == b'-') {
            return false;
        }
        i += 1;
    }
    true
}

impl AuthorizedOperation {
    pub fn new(
        digest: [u8; 32],
        name: impl Into<String>,
        operation: u32,
        schema: u32,
        scope: OperationScope,
    ) -> Result<Self, OpTableError> {
        let name = name.into();
        if !valid_op_descriptor_bytes(operation, schema, name.as_bytes()) {
            return Err(OpTableError::InvalidDescriptor);
        }
        Ok(Self {
            digest,
            name,
            operation,
            schema,
            scope,
        })
    }

    pub fn negotiate_request(&self) -> [u8; NEGOTIATE_REQUEST_LEN] {
        let mut req = [0u8; NEGOTIATE_REQUEST_LEN];
        req[..32].copy_from_slice(&self.digest);
        req[32..36].copy_from_slice(&self.operation.to_le_bytes());
        req[36..40].copy_from_slice(&self.schema.to_le_bytes());
        req
    }
}

/// Connection- and generation-bound handle returned by `OperationTable::negotiate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiatedBinding {
    pub key: [u8; 32],
    pub owner_token: [u8; 16],
    pub generation: u64,
    pub digest: [u8; 32],
    pub operation: u32,
    pub schema: u32,
    pub scope: OperationScope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpTableError {
    InvalidGeneration,
    InvalidDescriptor,
    Capacity,
    AmbiguousOperation {
        operation: u32,
        existing_digest: [u8; 32],
        conflicting_digest: [u8; 32],
        existing_schema: u32,
        conflicting_schema: u32,
    },
    DuplicateArtifact {
        digest: [u8; 32],
    },
    InvalidRequest,
    Unauthorized,
    WrongConnection,
    StaleGeneration,
    NotNegotiated,
}

impl std::fmt::Display for OpTableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidGeneration => f.write_str("worker generation must be non-zero"),
            Self::InvalidDescriptor => f.write_str("invalid physical operation descriptor"),
            Self::Capacity => f.write_str("authorized operation table capacity exceeded"),
            Self::AmbiguousOperation {
                operation,
                existing_schema,
                conflicting_schema,
                ..
            } => write!(
                f,
                "ambiguous physical operation {operation:#x}: schema {existing_schema} conflicts with {conflicting_schema}"
            ),
            Self::DuplicateArtifact { .. } => f.write_str("duplicate physical artifact digest"),
            Self::InvalidRequest => f.write_str("invalid negotiation request"),
            Self::Unauthorized => f.write_str("operation or artifact is not authorized"),
            Self::WrongConnection => f.write_str("submission connection token mismatch"),
            Self::StaleGeneration => f.write_str("submission generation is stale"),
            Self::NotNegotiated => f.write_str("operation has not been negotiated"),
        }
    }
}

impl std::error::Error for OpTableError {}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Per-connection, per-generation operation table derived exclusively from a
/// worker's authorized artifact set. Rejects colliding operation numbers and
/// schemas instead of permitting a global last-loaded winner.
pub struct OperationTable {
    owner_token: [u8; 16],
    generation: u64,
    descriptors: Vec<AuthorizedOperation>,
    by_operation: BTreeMap<u32, usize>,
    negotiated: BTreeMap<u32, NegotiatedBinding>,
}

impl OperationTable {
    pub fn new(owner_token: [u8; 16], generation: u64) -> Result<Self, OpTableError> {
        if generation == 0 {
            return Err(OpTableError::InvalidGeneration);
        }
        Ok(Self {
            owner_token,
            generation,
            descriptors: Vec::new(),
            by_operation: BTreeMap::new(),
            negotiated: BTreeMap::new(),
        })
    }

    pub fn owner_token(&self) -> [u8; 16] {
        self.owner_token
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn register(&mut self, op: AuthorizedOperation) -> Result<(), OpTableError> {
        if self.descriptors.len() >= MAX_AUTHORIZED_OPS {
            return Err(OpTableError::Capacity);
        }
        if op.operation == 0 || op.schema == 0 || op.name.is_empty() {
            return Err(OpTableError::InvalidDescriptor);
        }
        if let Some(&idx) = self.by_operation.get(&op.operation) {
            let existing = &self.descriptors[idx];
            return Err(OpTableError::AmbiguousOperation {
                operation: op.operation,
                existing_digest: existing.digest,
                conflicting_digest: op.digest,
                existing_schema: existing.schema,
                conflicting_schema: op.schema,
            });
        }
        if self.descriptors.iter().any(|d| d.digest == op.digest) {
            return Err(OpTableError::DuplicateArtifact { digest: op.digest });
        }
        let idx = self.descriptors.len();
        let code = op.operation;
        self.descriptors.push(op);
        self.by_operation.insert(code, idx);
        Ok(())
    }

    pub fn discover(&self) -> &[AuthorizedOperation] {
        &self.descriptors
    }

    pub fn negotiate(&mut self, request: &[u8]) -> Result<NegotiatedBinding, OpTableError> {
        if request.len() != NEGOTIATE_REQUEST_LEN {
            return Err(OpTableError::InvalidRequest);
        }
        let digest: [u8; 32] = request
            .get(..32)
            .and_then(|s| s.try_into().ok())
            .ok_or(OpTableError::InvalidRequest)?;
        let operation = u32::from_le_bytes(
            request
                .get(32..36)
                .and_then(|s| s.try_into().ok())
                .ok_or(OpTableError::InvalidRequest)?,
        );
        let schema = u32::from_le_bytes(
            request
                .get(36..40)
                .and_then(|s| s.try_into().ok())
                .ok_or(OpTableError::InvalidRequest)?,
        );
        let Some(&idx) = self.by_operation.get(&operation) else {
            return Err(OpTableError::Unauthorized);
        };
        let entry = &self.descriptors[idx];
        if entry.digest != digest || entry.schema != schema {
            return Err(OpTableError::Unauthorized);
        }
        let mut material = Vec::with_capacity(25 + 16 + 8 + NEGOTIATE_REQUEST_LEN);
        material.extend_from_slice(b"Fresco physical binding 1");
        material.extend_from_slice(&self.owner_token);
        material.extend_from_slice(&self.generation.to_le_bytes());
        material.extend_from_slice(request);
        let binding = NegotiatedBinding {
            key: aqueduct::cas::hash(&material),
            owner_token: self.owner_token,
            generation: self.generation,
            digest: entry.digest,
            operation: entry.operation,
            schema: entry.schema,
            scope: entry.scope,
        };
        self.negotiated.insert(operation, binding.clone());
        Ok(binding)
    }

    pub fn validate_binding(
        &self,
        owner_token: &[u8; 16],
        generation: u64,
        operation: u32,
        key: &[u8; 32],
    ) -> Result<&NegotiatedBinding, OpTableError> {
        if owner_token != &self.owner_token {
            return Err(OpTableError::WrongConnection);
        }
        if generation != self.generation {
            return Err(OpTableError::StaleGeneration);
        }
        let binding = self
            .negotiated
            .get(&operation)
            .ok_or(OpTableError::NotNegotiated)?;
        if !ct_eq_32(&binding.key, key) {
            return Err(OpTableError::Unauthorized);
        }
        Ok(binding)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ColourParams {
    pub binding: [u8; 32],
    pub gain: f32,
}
pub const SURFACE: u32 = 0x100a;
pub const ENVIRONMENT: u32 = 0x100b;
pub const CAMERA: u32 = 0x100c;
pub const INSTANCE: u32 = 0x100d;
/// The scene's one distant light.
pub const SUN: u32 = 0x1010;
/// A texture loaded by content hash from the title's asset store.
pub const TEXTURE_ASSET: u32 = 0x1011;
/// A surface description: a base colour and, optionally, a texture for it.
pub const MATERIAL: u32 = 0x1012;
/// A geometry with a material at a place in the world.
pub const MODEL: u32 = 0x1013;
/// The longest side of a texture.
pub const MAX_TEXTURE_SIDE: u32 = 4096;
pub const MAX_RECORD: usize = 4096;
/// Largest logical scene grant a launch authority may give one connection.
pub const MAX_SCENE_BYTES: usize = 256 << 20;

/// Ask for this connection's limits; the reply is [`Limits::to_wire`].
pub const LIMITS: u16 = 4;
/// Append elements to one stream of a geometry staged in this transaction.
pub const DATA: u16 = 5;
/// Commit without waiting for the frame. The request is that of the frame-end
/// commit; the reply is the accepted version as a `u64`.
pub const ACCEPT: u16 = 6;
/// Sent by the worker, unasked, when a frame for an accepted version is
/// published: the version it shows and the count of such frames, as `u64`s.
pub const FRAME: u16 = 7;
/// Replace rows of a batch that is committed or staged: node id and first
/// row (`u32` LE each), then whole rows. The commit publishes them.
pub const ROWS: u16 = 10;
/// [`ROWS`] header: node id and first row.
pub const ROWS_HEADER: usize = 8;
/// One geometry drawn with one material once for each of its rows. Its
/// rows arrive in [`DATA`] records, stream [`STREAM_ROWS`], and must be
/// complete before the commit.
pub const BATCH: u32 = 0x1014;
pub const STREAM_ROWS: u8 = 0;
/// A row on the wire: twelve `f32` (three rows mapping [x, y, z, 1] to world
/// metres), then a tint of four bytes, 0..=255 for 0..=1, that multiplies
/// the material's colour (the fourth is kept and not used).
pub const BATCH_ROW_BYTES: usize = 52;
/// Rows one batch may hold.
pub const MAX_BATCH_ROWS: u32 = 1 << 16;
/// The joints of one pose: three rows of four `f32` each (48 bytes a
/// joint) that take a mesh position [x, y, z, 1] to where that joint puts
/// it, in the mesh's own space. They arrive in [`DATA`] records, stream
/// [`STREAM_ROWS`], and a [`ROWS`] record replaces joints it already has.
pub const POSE: u32 = 0x1015;
pub const POSE_JOINT_BYTES: usize = 48;
/// Joints one pose may hold, and so the joints a skin may name.
pub const MAX_POSE_JOINTS: u32 = 256;
/// A geometry with a skin, drawn with a material as a pose moves it: each
/// vertex goes to the sum, over its four joints, of its weight for the
/// joint times where the joint puts it; then the rows place it in the
/// world.
pub const SKINNED: u32 = 0x1016;
/// A source of particles: squares that face the eye, each where a closed
/// formula of the record's numbers puts it ([`EmitterParams::live`]). They
/// are drawn after everything else, hidden by what is nearer, hiding
/// nothing, unlit and without shadows; emitters in the order of their node
/// ids. Setting the record again with a later age moves them.
pub const EMITTER: u32 = 0x1017;
/// A geometry loaded by content hash from the title's asset store.
/// A game's own surface stage, named in the title's asset store by its
/// SHA-256 as a texture is: [`StageAssetParams`]. Its bytes are taken only
/// if [`admit_stage`] takes them; the refusal is the check's own name.
pub const STAGE_ASSET: u32 = 0x1018;
/// A material drawn by a stage: [`StagedParams`]. A model may name one
/// where it would name a material; a batch and a skinned model may not.
pub const STAGED: u32 = 0x1019;
/// Stages one scene may hold.
pub const MAX_SCENE_STAGES: usize = 16;
/// A material of the metallic-roughness model: [`FinishParams`]. A model,
/// a batch and a skinned model may name one where they would name a
/// [`MATERIAL`], which stays the plain scattering surface it was.
pub const FINISH: u32 = 0x101a;
/// A point light or a spot: [`LightParams`]. A scene has at most
/// [`MAX_LIGHTS`]; a surface is lit by those of its cell of the view
/// ([`clusters`]).
pub const LIGHT: u32 = 0x101b;
/// Lights one scene may hold.
pub const MAX_LIGHTS: usize = 256;
/// The farthest a light may reach, in metres.
pub const MAX_LIGHT_RANGE: f32 = 1e4;
/// The most a light may emit, in watts a colour channel.
pub const MAX_LIGHT_POWER: f32 = 1e9;
/// The most lights one cell of the view is lit by.
pub const MAX_CELL_LIGHTS: usize = 32;
/// The most spots of a scene that cast shadows.
pub const MAX_SHADOWED: usize = 4;
/// The widest cone, from its axis in radians, of a spot that casts
/// shadows: its whole cone is drawn into one square map.
pub const MAX_SHADOW_CONE: f32 = 1.2;
/// The cells of the view lights are sorted into: across, down, and in
/// depth.
pub const CELLS: [usize; 3] = [16, 9, 24];
/// The depth, along the way the camera looks, where the first slice of
/// cells ends its reach towards the eye and where the last begins to
/// hold everything beyond: slices between are equal steps of the depth's
/// logarithm.
pub const CELL_DEPTHS: [f32; 2] = [0.1, 1000.0];
/// The most a finish's normal texture may be scaled by, either way.
pub const MAX_NORMAL_SCALE: f32 = 16.0;
pub const GEOMETRY_ASSET: u32 = 0x100f;
/// A mesh with 32-bit indices and optional normals and texture coordinates.
/// Its elements arrive in [`DATA`] records.
pub const GEOMETRY: u32 = 0x100e;
/// [`DATA`] header: node id (u32 LE) and stream.
pub const DATA_HEADER: usize = 5;
pub const STREAM_POSITIONS: u8 = 0;
pub const STREAM_TRIANGLES: u8 = 1;
pub const STREAM_NORMALS: u8 = 2;
pub const STREAM_UVS: u8 = 3;
pub const HAS_NORMALS: u8 = 1;
/// The largest part of a mesh's normal, either way. A normal need not be
/// of length one; one of all zeros says the vertex has none.
pub const MAX_NORMAL: f32 = 1e3;
pub const HAS_UVS: u8 = 2;
/// A skin: for each vertex four joint numbers, then four weights, a byte
/// each, the weights summing to 255. Only a [`SKINNED`] record draws a
/// geometry that has one.
pub const STREAM_SKIN: u8 = 4;
pub const HAS_SKIN: u8 = 4;
/// Geometry triangles one scene may resolve to, counting each placement.
pub const MAX_GEOMETRY_TRIANGLES: u32 = 1 << 20;

/// What this connection may use. Sent in answer to [`LIMITS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub record_bytes: u32,
    pub scene_bytes: u64,
    pub nodes: u32,
    pub geometry_triangles: u32,
    pub view_extent: u32,
}
pub const LIMITS_WIRE: usize = 28;
impl Limits {
    /// Read a [`LIMITS`] reply. `None` for another length or version.
    pub fn from_wire(bytes: &[u8]) -> Option<Self> {
        let wire: &[u8; LIMITS_WIRE] = bytes.try_into().ok()?;
        let u32_at = |at: usize| -> Option<u32> {
            Some(u32::from_le_bytes(wire.get(at..at + 4)?.try_into().ok()?))
        };
        if u32_at(0)? != 1 {
            return None;
        }
        Some(Self {
            record_bytes: u32_at(4)?,
            scene_bytes: u64::from_le_bytes(wire.get(8..16)?.try_into().ok()?),
            nodes: u32_at(16)?,
            geometry_triangles: u32_at(20)?,
            view_extent: u32_at(24)?,
        })
    }

    /// Version 1: five little-endian fields after a u32 version.
    pub fn to_wire(&self) -> [u8; LIMITS_WIRE] {
        let mut out = [0; LIMITS_WIRE];
        out[..4].copy_from_slice(&1u32.to_le_bytes());
        out[4..8].copy_from_slice(&self.record_bytes.to_le_bytes());
        out[8..16].copy_from_slice(&self.scene_bytes.to_le_bytes());
        out[16..20].copy_from_slice(&self.nodes.to_le_bytes());
        out[20..24].copy_from_slice(&self.geometry_triangles.to_le_bytes());
        out[24..28].copy_from_slice(&self.view_extent.to_le_bytes());
        out
    }
}

/// The declaration a [`GEOMETRY`] record carries. Element data follows in
/// [`DATA`] records and must be complete before the commit.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GeometryParams {
    pub vertices: u32,
    pub triangles: u32,
    pub streams: u8,
}

/// Name a cooked geometry in the title's asset store by its SHA-256.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GeometryAssetParams {
    pub hash: [u8; 32],
}

/// Cooked geometry: this header, then positions, triangles as three `u32`,
/// then normals and texture coordinates if their bits are set, with no
/// padding and nothing after. All little-endian.
pub const COOKED_GEOMETRY_MAGIC: [u8; 8] = *b"LUDUSGEO";
/// Magic, `u32` format (1), vertices, triangles, streams.
pub const COOKED_GEOMETRY_HEADER: usize = 24;

/// Write the cooked form of a mesh. Its SHA-256 is its name in an asset store.
pub fn cook_geometry(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    normals: Option<&[[f32; 3]]>,
    uvs: Option<&[[f32; 2]]>,
) -> Result<Vec<u8>, &'static str> {
    cook_skinned_geometry(positions, triangles, normals, uvs, None)
}

/// [`cook_geometry`] for a mesh that may have a skin ([`STREAM_SKIN`]). A
/// mesh with one is format 2, which a reader of format 1 refuses.
pub fn cook_skinned_geometry(
    positions: &[[f32; 3]],
    triangles: &[[u32; 3]],
    normals: Option<&[[f32; 3]]>,
    uvs: Option<&[[f32; 2]]>,
    skin: Option<&[[u8; 8]]>,
) -> Result<Vec<u8>, &'static str> {
    let vertices = u32::try_from(positions.len()).map_err(|_| "capacity")?;
    let count = u32::try_from(triangles.len()).map_err(|_| "capacity")?;
    if normals.is_some_and(|n| n.len() != positions.len() || n.iter().flatten().any(|x| !(x.abs() <= MAX_NORMAL)))
        || uvs.is_some_and(|u| u.len() != positions.len())
        || skin.is_some_and(|s| s.len() != positions.len())
    {
        return Err("invalid");
    }
    let streams = u32::from(
        normals.map_or(0, |_| HAS_NORMALS) | uvs.map_or(0, |_| HAS_UVS) | skin.map_or(0, |_| HAS_SKIN),
    );
    let mut out = COOKED_GEOMETRY_MAGIC.to_vec();
    for word in [if skin.is_some() { 2 } else { 1 }, vertices, count, streams] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend(positions.iter().flatten().flat_map(|v| v.to_le_bytes()));
    out.extend(triangles.iter().flatten().flat_map(|v| v.to_le_bytes()));
    out.extend(normals.into_iter().flatten().flatten().flat_map(|v| v.to_le_bytes()));
    out.extend(uvs.into_iter().flatten().flatten().flat_map(|v| v.to_le_bytes()));
    out.extend(skin.into_iter().flatten().flatten());
    Ok(out)
}

/// The title's cooked assets: a directory, held read-only, whose files are
/// named by the lowercase hex SHA-256 of their bytes. Nothing read from it is
/// trusted until its hash matches the name it was asked for by.
#[derive(Debug)]
pub struct Assets {
    dir: std::os::fd::OwnedFd,
}

impl Assets {
    pub fn new(dir: std::os::fd::OwnedFd) -> Self {
        Self { dir }
    }

    /// The bytes named `hash`, refused if they are longer than `limit`.
    fn load(&self, hash: &[u8; 32], limit: u64) -> Result<Vec<u8>, &'static str> {
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd};
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut name = [0u8; 65];
        for (pair, byte) in name.chunks_exact_mut(2).zip(hash) {
            pair[0] = HEX[usize::from(byte >> 4)];
            pair[1] = HEX[usize::from(byte & 15)];
        }
        let name = std::ffi::CStr::from_bytes_with_nul(&name).map_err(|_| "invalid")?;
        // SAFETY: `dir` is an open descriptor owned by `self`, `name` is a
        // NUL-terminated string that outlives the call, and the flags take
        // no further argument.
        let fd = unsafe {
            libc::openat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err("unavailable");
        }
        // SAFETY: `fd` was just returned by `openat` and nothing else owns it.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let meta = file.metadata().map_err(|_| "unavailable")?;
        if !meta.is_file() {
            return Err("unavailable");
        }
        if meta.len() > limit {
            return Err("capacity");
        }
        let mut bytes = Vec::new();
        // One byte past the limit shows a file that grew after the size check.
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes).map_err(|_| "unavailable")?;
        if u64::try_from(bytes.len()).map_or(true, |n| n > limit) {
            return Err("capacity");
        }
        if !aqueduct::cas::verify(&bytes, hash) {
            return Err("invalid");
        }
        Ok(bytes)
    }
}

/// Cooked texture: this header, then `width * height` texels of four bytes,
/// rows top to bottom, with nothing after. All little-endian.
pub const COOKED_TEXTURE_MAGIC: [u8; 8] = *b"LUDUSTEX";
/// Magic, `u32` format (1), width, height, and the texel format.
pub const COOKED_TEXTURE_HEADER: usize = 24;
/// The one texel format so far: four bytes a texel, red, green, blue and
/// alpha (carried and not yet used). The name is from before finishes:
/// whether the first three are sRGB-encoded colour or plain numbers is
/// decided by what names the texture (a base colour or a glow reads
/// colour; a finish's measures, normal and occlusion read numbers),
/// never by this header, and one image may be named both ways.
pub const TEXEL_RGBA8_SRGB: u32 = 1;

/// Write the cooked form of an image. Its SHA-256 is its name in an asset store.
pub fn cook_texture(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, &'static str> {
    let texels = u64::from(width) * u64::from(height);
    if width == 0
        || height == 0
        || width > MAX_TEXTURE_SIDE
        || height > MAX_TEXTURE_SIDE
        || u64::try_from(rgba.len()) != Ok(texels * 4)
    {
        return Err("invalid");
    }
    let mut out = COOKED_TEXTURE_MAGIC.to_vec();
    for word in [1, width, height, TEXEL_RGBA8_SRGB] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(rgba);
    Ok(out)
}

/// Name a cooked texture in the title's asset store by its SHA-256.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TextureAssetParams {
    pub hash: [u8; 32],
}

/// A retained image. Its first texel is the top left, at UV (0, 0).
#[derive(Clone, Debug)]
pub struct Texture {
    pub width: u32,
    pub height: u32,
    /// Four bytes a texel: sRGB-encoded red, green and blue, then alpha.
    pub rgba: Vec<u8>,
    /// The content hash it was loaded by.
    pub asset: [u8; 32],
}

impl Texture {
    /// Check and take a cooked texture whose bytes already matched `hash`.
    fn from_cooked(bytes: &[u8], hash: [u8; 32]) -> Result<Self, &'static str> {
        let word = |at: usize| -> Option<u32> {
            Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
        };
        if bytes.get(..8) != Some(COOKED_TEXTURE_MAGIC.as_slice())
            || word(8) != Some(1)
            || word(20) != Some(TEXEL_RGBA8_SRGB)
        {
            return Err("invalid");
        }
        let (width, height) = (word(12).ok_or("invalid")?, word(16).ok_or("invalid")?);
        if !(1..=MAX_TEXTURE_SIDE).contains(&width) || !(1..=MAX_TEXTURE_SIDE).contains(&height) {
            return Err("invalid");
        }
        let texels = u64::from(width) * u64::from(height) * 4;
        let rgba = bytes.get(COOKED_TEXTURE_HEADER..).ok_or("invalid")?;
        if u64::try_from(rgba.len()) != Ok(texels) {
            return Err("invalid");
        }
        Ok(Self { width, height, rgba: rgba.to_vec(), asset: hash })
    }

    fn charge(&self) -> usize {
        self.rgba.len().saturating_add(128)
    }

    /// The linear colour at a UV, by the rule every renderer of this scene
    /// follows: the image repeats, texel centres sit at half-texel offsets,
    /// the four nearest texels are decoded from sRGB and then blended by
    /// distance. There are no smaller levels.
    pub fn sample(&self, uv: [f32; 2]) -> [f32; 3] {
        let [r, g, b, _] = self.blended(uv, srgb_to_linear);
        [r, g, b]
    }

    /// The texels at a UV as plain numbers, a byte over 255, blended as
    /// [`Texture::sample`] blends: for a texture that holds measures
    /// (roughness, a normal, occlusion) and not colour.
    pub fn sample_plain(&self, uv: [f32; 2]) -> [f32; 4] {
        self.blended(uv, |byte| f32::from(byte) / 255.0)
    }

    fn blended(&self, uv: [f32; 2], decode: fn(u8) -> f32) -> [f32; 4] {
        blended(self.width, self.height, &self.rgba, uv, decode)
    }

    /// The image and its smaller levels, for one reading of it: each
    /// level half the one before in width and in height, rounded down
    /// and no less than one, to a single texel. A texel of a level is the
    /// mean of the two by two texels under it in the level before (the
    /// last row or column of an odd side is left out, and a side of one
    /// is read twice). Plain numbers and alpha are averaged as bytes,
    /// a half rounded up. Colour is averaged as light, the four added in
    /// reading order, and the texel is the byte whose light is nearest
    /// the mean, the darker of two as near. Every renderer of a scene
    /// holds these same bytes, so a file names level zero and nothing
    /// else.
    pub fn levels(&self, plain: bool) -> Levels {
        let light: [f32; 256] = std::array::from_fn(|byte| srgb_to_linear(byte as u8));
        let nearest = |mean: f32| -> u8 {
            let above = light.partition_point(|l| *l < mean).min(255);
            let below = above.saturating_sub(1);
            if mean - light[below] <= light[above] - mean { below as u8 } else { above as u8 }
        };
        let mut levels = vec![(self.width, self.height, self.rgba.clone())];
        while let Some((w, h, below)) = levels.last() {
            let (w, h) = (*w as usize, *h as usize);
            if w <= 1 && h <= 1 {
                break;
            }
            let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
            let row = |j: usize, out: &mut [u8]| {
                let rows = [2 * j, (2 * j + 1).min(h - 1)];
                for (i, out) in out.chunks_exact_mut(4).enumerate() {
                    let columns = [2 * i, (2 * i + 1).min(w - 1)];
                    let under: [[u8; 4]; 4] = std::array::from_fn(|k| {
                        let at = (rows[k / 2] * w + columns[k % 2]) * 4;
                        std::array::from_fn(|c| below.get(at + c).copied().unwrap_or(0))
                    });
                    for (c, out) in out.iter_mut().enumerate() {
                        *out = if plain || c == 3 {
                            let sum: u32 = under.iter().map(|texel| u32::from(texel[c])).sum();
                            ((sum + 2) / 4) as u8
                        } else {
                            let sum = under.iter().fold(0.0f32, |sum, texel| sum + light[usize::from(texel[c])]);
                            nearest(sum / 4.0)
                        };
                    }
                }
            };
            let mut next = vec![0u8; nw * nh * 4];
            // A large level's rows are shared out among a few threads:
            // each texel is the same whoever makes it.
            let hands = if nw * nh >= 1 << 16 {
                std::thread::available_parallelism().map_or(1, |n| n.get()).min(8)
            } else {
                1
            };
            let share = nh.div_ceil(hands).max(1);
            std::thread::scope(|scope| {
                for (part, out) in next.chunks_mut(share * nw * 4).enumerate() {
                    let row = &row;
                    let mut work = move || {
                        for (j, out) in out.chunks_exact_mut(nw * 4).enumerate() {
                            row(part * share + j, out);
                        }
                    };
                    if hands == 1 {
                        work();
                    } else {
                        scope.spawn(work);
                    }
                }
            });
            levels.push((nw as u32, nh as u32, next));
        }
        Levels { plain, levels }
    }
}

/// A texture's levels for one reading ([`Texture::levels`]).
#[derive(Clone, Debug)]
pub struct Levels {
    plain: bool,
    /// Width, height and texels of each level, the image itself first.
    pub levels: Vec<(u32, u32, Vec<u8>)>,
}

impl Levels {
    /// The level a surface reads where its texture coordinates change by
    /// `across` from one pixel to the next along the screen's width and
    /// by `down` along its height: the base-two logarithm of the longer
    /// of the two changes, counted in texels of level zero; zero where
    /// that is under one texel or no number, and no more than the last
    /// level.
    pub fn level(&self, across: [f32; 2], down: [f32; 2]) -> f32 {
        let Some((w, h, _)) = self.levels.first() else { return 0.0 };
        let (w, h) = (*w as f32, *h as f32);
        let long = |d: [f32; 2]| ((d[0] * w) * (d[0] * w) + (d[1] * h) * (d[1] * h)).sqrt();
        let texels = long(across).max(long(down));
        if !(texels > 1.0) {
            return 0.0;
        }
        texels.log2().min((self.levels.len() - 1) as f32)
    }

    /// The reading at a UV and a level: each of the two levels the level
    /// lies between blended between its four nearest texels as
    /// [`Texture::sample`] blends, then the two by how far the level is
    /// from the first. Colour comes back as light, numbers as they are.
    pub fn sample(&self, uv: [f32; 2], level: f32) -> [f32; 4] {
        let last = self.levels.len().saturating_sub(1);
        let level = if level.is_finite() { level.clamp(0.0, last as f32) } else { 0.0 };
        let low = (level.floor() as usize).min(last);
        let part = level - low as f32;
        let decode: fn(u8) -> f32 = if self.plain { |byte| f32::from(byte) / 255.0 } else { srgb_to_linear };
        let at = |n: usize| match self.levels.get(n) {
            Some((w, h, rgba)) => {
                let mut texel = blended(*w, *h, rgba, uv, decode);
                // Alpha is no colour in either reading.
                if !self.plain {
                    texel[3] = blended(*w, *h, rgba, uv, |byte| f32::from(byte) / 255.0)[3];
                }
                texel
            }
            None => [0.0; 4],
        };
        let a = at(low);
        if part <= 0.0 || low == last {
            return a;
        }
        let b = at(low + 1);
        std::array::from_fn(|k| a[k] * (1.0 - part) + b[k] * part)
    }
}

/// The four nearest texels of an image at a UV, each decoded, blended by
/// distance: the image repeats and texel centres sit at half-texel
/// offsets.
fn blended(width: u32, height: u32, rgba: &[u8], uv: [f32; 2], decode: fn(u8) -> f32) -> [f32; 4] {
    {
        let (w, h) = (width as usize, height as usize);
        let x = uv[0] * width as f32 - 0.5;
        let y = uv[1] * height as f32 - 0.5;
        if !x.is_finite() || !y.is_finite() {
            return [0.; 4];
        }
        let (x0, y0) = (x.floor(), y.floor());
        let (fx, fy) = (x - x0, y - y0);
        let wrap = |i: f32, n: usize| (i as i64).rem_euclid(n as i64) as usize;
        let texel = |i: usize, j: usize| -> [f32; 4] {
            let at = (j * w + i) * 4;
            std::array::from_fn(|c| decode(rgba.get(at + c).copied().unwrap_or(0)))
        };
        let (i0, i1) = (wrap(x0, w), wrap(x0 + 1., w));
        let (j0, j1) = (wrap(y0, h), wrap(y0 + 1., h));
        let (a, b, c, d) = (texel(i0, j0), texel(i1, j0), texel(i0, j1), texel(i1, j1));
        std::array::from_fn(|k| {
            (a[k] * (1. - fx) + b[k] * fx) * (1. - fy) + (c[k] * (1. - fx) + d[k] * fx) * fy
        })
    }
}

/// The sRGB transfer function, from an encoded byte to linear light.
pub fn srgb_to_linear(byte: u8) -> f32 {
    let c = f32::from(byte) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// A base colour and, if `base_colour_texture` is not zero, the texture node
/// whose colour multiplies it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MaterialParams {
    pub base_colour: [f32; 3],
    pub base_colour_texture: u32,
}

/// A surface of glTF 2.0's metallic-roughness model, lit by
/// [`shade::Matter`]. Each texture is a texture node, or zero for none,
/// and needs a geometry with UVs; all are read at the same coordinates.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct FinishParams {
    /// Linear, each part in 0..=1; times the texture's colour.
    pub base_colour: [f32; 3],
    pub base_colour_texture: u32,
    /// 0 for a dielectric, 1 for a metal; times the texture's blue.
    pub metallic: f32,
    /// 0 for a mirror, 1 for chalk; times the texture's green.
    pub roughness: f32,
    /// Read as plain numbers, not as colour.
    pub metallic_roughness_texture: u32,
    /// A normal in the surface's own frame, read as plain numbers: red
    /// along the texture's width, green up the image, blue out of the
    /// surface, each from -1 at 0 to 1 at 255.
    pub normal_texture: u32,
    /// Multiplies the normal texture's red and green; within
    /// [`MAX_NORMAL_SCALE`] either way.
    pub normal_scale: f32,
    /// How much of the environment's light reaches the surface, in its
    /// red, read as a plain number.
    pub occlusion_texture: u32,
    /// 0 leaves the occlusion texture out, 1 takes it whole.
    pub occlusion_strength: f32,
    /// Radiance the surface sends of itself, linear; times the texture's
    /// colour.
    pub emissive: [f32; 3],
    pub emissive_texture: u32,
    /// How much of the surface is there, 0..=1; times the alpha of the
    /// base colour texture. Read as [`FinishParams::alpha_mode`] says.
    pub alpha: f32,
    /// [`ALPHA_OPAQUE`], [`ALPHA_CUT`] or [`ALPHA_BLENDED`].
    pub alpha_mode: u32,
    /// For [`ALPHA_CUT`]: the surface is there where its alpha is no
    /// less than this, 0..=1.
    pub alpha_cutoff: f32,
}

/// The surface is all there: its alpha is not read.
pub const ALPHA_OPAQUE: u32 = 0;
/// The surface is there, whole, where its alpha reaches the cutoff, and
/// absent elsewhere: not seen, not lit, and casting no shadow. The test
/// reads the base colour texture's alpha from the image alone, whatever
/// its footprint, so that every pass of every renderer cuts alike.
pub const ALPHA_CUT: u32 = 1;
/// The surface's colour times its alpha joins what is behind it times
/// the rest. It is no one's nearest surface, casts no shadow, and hides
/// nothing; see [`blended_objects`] for the order.
pub const ALPHA_BLENDED: u32 = 2;
/// The most blended objects a frame draws; of more, the farthest are
/// left out.
pub const MAX_BLENDED: usize = 4096;

/// A resolved finish's [`FinishParams::alpha_mode`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Alpha {
    Opaque,
    /// The cutoff.
    Cut(f32),
    Blended,
}

impl FinishParams {
    fn valid(&self) -> bool {
        let unit = |v: &f32| (0.0..=1.0).contains(v);
        self.base_colour.iter().all(unit)
            && unit(&self.metallic)
            && unit(&self.roughness)
            && self.normal_scale.abs() <= MAX_NORMAL_SCALE
            && unit(&self.occlusion_strength)
            && self.emissive.iter().all(|v| (0.0..=1e6).contains(v))
            && unit(&self.alpha)
            && self.alpha_mode <= ALPHA_BLENDED
            && unit(&self.alpha_cutoff)
    }
}

/// The finish of a placement in a resolved scene: [`FinishParams`]
/// without the base colour, which the placement carries as its
/// reflectance and texture, and with its textures found.
#[derive(Clone, Debug)]
pub struct Finish {
    pub metallic: f32,
    pub roughness: f32,
    pub metallic_roughness: Option<Arc<Texture>>,
    pub normal: Option<Arc<Texture>>,
    pub normal_scale: f32,
    pub occlusion: Option<Arc<Texture>>,
    pub occlusion_strength: f32,
    pub emissive: [f32; 3],
    pub emissive_texture: Option<Arc<Texture>>,
    /// The record's alpha: times the base colour texture's.
    pub opacity: f32,
    pub alpha: Alpha,
}

impl Finish {
    /// A finish of these two numbers and nothing else: no texture, no
    /// glow, all there.
    pub fn of(metallic: f32, roughness: f32) -> Self {
        Self {
            metallic,
            roughness,
            metallic_roughness: None,
            normal: None,
            normal_scale: 1.0,
            occlusion: None,
            occlusion_strength: 1.0,
            emissive: [0.0; 3],
            emissive_texture: None,
            opacity: 1.0,
            alpha: Alpha::Opaque,
        }
    }
}

/// The blended objects of a scene in the order a frame draws them,
/// farthest first: each a run of geometry placements (`first`, `count`),
/// one for a model and every row for a batch. An object's distance is
/// from the eye to the centre of its mesh's box where the placement puts
/// it (a pose is not looked at), and for a batch to the centre of the box
/// about its rows' centres; equal distances go by placement number. Of
/// more than [`MAX_BLENDED`] the farthest are left out and counted.
/// Within an object nothing is sorted: rows in row order, triangles in
/// the mesh's order.
pub struct BlendedObjects {
    pub order: Vec<(usize, usize)>,
    pub left_out: usize,
}

pub fn blended_objects(snapshot: &Snapshot) -> BlendedObjects {
    let centre = |placed: &GeometrySurface| -> [f32; 3] {
        let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
        for p in &placed.geometry.positions {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        let [x, y, z]: [f32; 3] = std::array::from_fn(|k| if lo[k] <= hi[k] { (lo[k] + hi[k]) * 0.5 } else { 0.0 });
        match &placed.world_from_mesh {
            Some(rows) => rows.map(|[a, b, c, d]| a * x + b * y + c * z + d),
            None => [x, y, z],
        }
    };
    let mut objects: Vec<(f32, usize, usize)> = Vec::new();
    let mut i = 0;
    while let Some(placed) = snapshot.geometry.get(i) {
        let mut count = 1;
        if let Some(batch) = &placed.batch {
            while snapshot.geometry.get(i + count).and_then(|next| next.batch.as_ref()).is_some_and(|next| next.node == batch.node) {
                count += 1;
            }
        }
        if placed.finish.as_ref().is_some_and(|finish| finish.alpha == Alpha::Blended) {
            let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
            for row in snapshot.geometry.iter().skip(i).take(count) {
                let c = centre(row);
                for k in 0..3 {
                    lo[k] = lo[k].min(c[k]);
                    hi[k] = hi[k].max(c[k]);
                }
            }
            let squared: f32 = (0..3).map(|k| ((lo[k] + hi[k]) * 0.5 - snapshot.camera.origin[k]).powi(2)).sum();
            // A distance that is no number sorts as the farthest.
            objects.push((if squared.is_nan() { f32::INFINITY } else { squared }, i, count));
        }
        i += count;
    }
    objects.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let left_out = objects.len().saturating_sub(MAX_BLENDED);
    BlendedObjects { order: objects.into_iter().skip(left_out).map(|(_, first, count)| (first, count)).collect(), left_out }
}

/// Name a cooked surface stage in the title's asset store by its SHA-256,
/// and say which interface it was cooked for.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StageAssetParams {
    pub hash: [u8; 32],
    pub interface: u32,
}

/// A material whose colour a stage works out: the material's own two
/// numbers, which the stage is given as its base colour, the stage's node,
/// and sixteen numbers the stage reads as its own. Setting the record
/// again changes the numbers; the stage is not sent again.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct StagedParams {
    pub base_colour: [f32; 3],
    pub base_colour_texture: u32,
    pub stage: u32,
    pub own: [f32; 16],
}

/// The stage a placement is drawn by, and the numbers it reads as its own.
#[derive(Clone, Debug)]
pub struct Staged {
    pub stage: Arc<Stage>,
    pub own: [f32; 16],
}

/// A geometry node drawn with a material node. Rows map [x, y, z, 1] to
/// world metres. A textured material needs a geometry with UVs.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ModelParams {
    pub geometry: u32,
    pub material: u32,
    pub world_from_mesh: [[f32; 4]; 3],
}

/// What a [`SKINNED`] record carries: a geometry with a skin, a material,
/// the pose that moves it, and where the posed mesh is.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SkinnedParams {
    pub geometry: u32,
    pub material: u32,
    pub pose: u32,
    pub world_from_mesh: [[f32; 4]; 3],
}

/// The declaration a [`POSE`] record carries.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PoseParams {
    pub joints: u32,
}

/// Three rows that take a mesh position [x, y, z, 1] to where a joint puts it.
pub type Joint = [[f32; 4]; 3];

/// A retained pose: its declaration and the joints received so far.
#[derive(Clone, Debug)]
pub struct Pose {
    pub declared: PoseParams,
    pub joints: Vec<Joint>,
}

impl Pose {
    /// The declared size, charged in full when the record is staged.
    fn charge(&self) -> Option<usize> {
        128usize.checked_add(usize::try_from(self.declared.joints).ok()?.checked_mul(POSE_JOINT_BYTES)?)
    }

    fn complete(&self) -> bool {
        self.joints.len() == self.declared.joints as usize
    }

    /// Whole joints from `bytes`, every number finite and no larger than a
    /// position may be, or nothing.
    fn parse(bytes: &[u8]) -> Result<Vec<Joint>, &'static str> {
        if bytes.is_empty() || bytes.len() % POSE_JOINT_BYTES != 0 {
            return Err("invalid");
        }
        let mut joints = Vec::with_capacity(bytes.len() / POSE_JOINT_BYTES);
        for joint in bytes.chunks_exact(POSE_JOINT_BYTES) {
            let mut rows = [[0f32; 4]; 3];
            for (slot, chunk) in rows.iter_mut().flatten().zip(joint.chunks_exact(4)) {
                let value = f32::from_le_bytes(chunk.try_into().map_err(|_| "invalid")?);
                // `abs() <= bound` is false for a NaN.
                if !(value.abs() <= 1e6) {
                    return Err("invalid");
                }
                *slot = value;
            }
            joints.push(rows);
        }
        Ok(joints)
    }

    /// Append joints, in order, up to the declared count.
    fn append(&mut self, stream: u8, bytes: &[u8]) -> Result<(), &'static str> {
        if stream != STREAM_ROWS {
            return Err("invalid");
        }
        let joints = Self::parse(bytes)?;
        if joints.len() > (self.declared.joints as usize).saturating_sub(self.joints.len()) {
            return Err("invalid");
        }
        self.joints.extend(joints);
        Ok(())
    }

    /// Replace joints from `first`, all of which it already has.
    fn write(&mut self, first: u32, bytes: &[u8]) -> Result<(), &'static str> {
        let joints = Self::parse(bytes)?;
        let first = usize::try_from(first).map_err(|_| "invalid")?;
        let end = first.checked_add(joints.len()).ok_or("invalid")?;
        self.joints.get_mut(first..end).ok_or("invalid")?.copy_from_slice(&joints);
        Ok(())
    }

    fn to_wire(&self) -> Vec<u8> {
        self.joints.iter().flatten().flatten().flat_map(|v| v.to_le_bytes()).collect()
    }
}

/// The declaration a [`BATCH`] record carries.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BatchParams {
    pub geometry: u32,
    pub material: u32,
    pub rows: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BatchRow {
    pub world_from_mesh: [[f32; 4]; 3],
    pub tint: [u8; 4],
}

impl BatchRow {
    /// A row from its [`BATCH_ROW_BYTES`] bytes, placed as validly as any
    /// instance: finite, bounded and not flattened.
    fn from_wire(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; BATCH_ROW_BYTES] = bytes.try_into().ok()?;
        let mut world_from_mesh = [[0f32; 4]; 3];
        for (slot, chunk) in world_from_mesh.iter_mut().flatten().zip(bytes.chunks_exact(4)) {
            *slot = f32::from_le_bytes(chunk.try_into().ok()?);
        }
        let placed = PhysicalInstanceParams {
            surface: PhysicalSurfaceParams { mesh: 0, reflectance: [0.; 3] },
            world_from_mesh,
        };
        let tint = bytes.get(48..)?.try_into().ok()?;
        placed.valid().then_some(Self { world_from_mesh, tint })
    }

    pub fn to_wire(&self) -> [u8; BATCH_ROW_BYTES] {
        let mut out = [0; BATCH_ROW_BYTES];
        for (chunk, v) in out.chunks_exact_mut(4).zip(self.world_from_mesh.iter().flatten()) {
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        out[48..].copy_from_slice(&self.tint);
        out
    }
}

/// A retained batch: its declaration and the rows received so far.
#[derive(Clone, Debug)]
pub struct Batch {
    pub declared: BatchParams,
    pub rows: Vec<BatchRow>,
}

impl Batch {
    /// The declared size, charged in full when the record is staged.
    fn charge(&self) -> Option<usize> {
        128usize.checked_add(usize::try_from(self.declared.rows).ok()?.checked_mul(BATCH_ROW_BYTES)?)
    }

    fn complete(&self) -> bool {
        self.rows.len() == self.declared.rows as usize
    }

    /// Whole rows from `bytes`, each valid, or nothing.
    fn parse(bytes: &[u8]) -> Result<Vec<BatchRow>, &'static str> {
        if bytes.is_empty() || bytes.len() % BATCH_ROW_BYTES != 0 {
            return Err("invalid");
        }
        bytes.chunks_exact(BATCH_ROW_BYTES).map(|row| BatchRow::from_wire(row).ok_or("invalid")).collect()
    }

    /// Append rows, in order, up to the declared count.
    fn append(&mut self, stream: u8, bytes: &[u8]) -> Result<(), &'static str> {
        if stream != STREAM_ROWS {
            return Err("invalid");
        }
        let rows = Self::parse(bytes)?;
        if rows.len() > (self.declared.rows as usize).saturating_sub(self.rows.len()) {
            return Err("invalid");
        }
        self.rows.extend(rows);
        Ok(())
    }

    /// Replace rows from `first`, all of which it already has.
    fn write(&mut self, first: u32, bytes: &[u8]) -> Result<(), &'static str> {
        let rows = Self::parse(bytes)?;
        let first = usize::try_from(first).map_err(|_| "invalid")?;
        let end = first.checked_add(rows.len()).ok_or("invalid")?;
        self.rows.get_mut(first..end).ok_or("invalid")?.copy_from_slice(&rows);
        Ok(())
    }
}

/// A retained mesh above the small-mesh caps.
#[derive(Clone, Debug)]
pub struct Geometry {
    pub declared: GeometryParams,
    /// The content hash it was loaded by, if it came from the asset store.
    pub asset: Option<[u8; 32]>,
    pub positions: Vec<[f32; 3]>,
    pub triangles: Vec<[u32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    /// For each vertex of a skinned mesh, four joint numbers then four
    /// weights that sum to 255.
    pub skin: Vec<[u8; 8]>,
    /// One more than the highest joint number the skin names with a weight.
    pub joints: u32,
}

impl Geometry {
    /// Where a pose puts vertex `i` of this skinned mesh, in mesh space:
    /// the sum, joint by joint in the skin's order, of the weight over 255
    /// times the joint's rows applied to the position. This is the rule a
    /// renderer's vertex stage follows. `None` if the vertex, its skin or a
    /// joint it names is not there.
    pub fn posed(&self, i: usize, pose: &[Joint]) -> Option<[f32; 3]> {
        let [x, y, z] = *self.positions.get(i)?;
        let skin = self.skin.get(i)?;
        let mut out = [0f32; 3];
        for k in 0..4 {
            let weight = f32::from(skin[4 + k]) / 255.0;
            // A joint that holds nothing of the vertex need not exist.
            let rows = match pose.get(usize::from(skin[k])) {
                Some(rows) => rows,
                None if skin[4 + k] == 0 => continue,
                None => return None,
            };
            for (sum, [a, b, c, d]) in out.iter_mut().zip(rows) {
                *sum += weight * (a * x + b * y + c * z + d);
            }
        }
        Some(out)
    }

    /// Where a pose turns the normal of vertex `i` of this skinned mesh:
    /// the same sum as [`posed`](Self::posed), each joint's rows moving
    /// the normal as [`render::moved_normal`] has it. Not of length one.
    /// `None` as for `posed`, or for a mesh without normals.
    pub fn posed_normal(&self, i: usize, pose: &[Joint]) -> Option<[f32; 3]> {
        let n = *self.normals.get(i)?;
        let skin = self.skin.get(i)?;
        let mut out = [0f32; 3];
        for k in 0..4 {
            let weight = f32::from(skin[4 + k]) / 255.0;
            let rows = match pose.get(usize::from(skin[k])) {
                Some(rows) => rows,
                None if skin[4 + k] == 0 => continue,
                None => return None,
            };
            let moved = render::moved_normal(rows, n);
            for (sum, part) in out.iter_mut().zip(moved) {
                *sum += weight * part;
            }
        }
        Some(out)
    }

    fn declare(declared: GeometryParams) -> Result<Self, &'static str> {
        if declared.vertices < 3
            || declared.triangles == 0
            || declared.triangles > MAX_GEOMETRY_TRIANGLES
            || declared.streams & !(HAS_NORMALS | HAS_UVS | HAS_SKIN) != 0
        {
            return Err("invalid");
        }
        let geometry = Self {
            declared,
            asset: None,
            positions: Vec::new(),
            triangles: Vec::new(),
            normals: Vec::new(),
            uvs: Vec::new(),
            skin: Vec::new(),
            joints: 0,
        };
        geometry.charge().ok_or("capacity")?;
        Ok(geometry)
    }

    /// Check and take a cooked geometry whose bytes already matched `hash`.
    pub fn from_cooked(bytes: &[u8], hash: [u8; 32]) -> Result<Self, &'static str> {
        let word = |at: usize| -> Option<u32> {
            Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
        };
        if bytes.get(..8) != Some(COOKED_GEOMETRY_MAGIC.as_slice()) {
            return Err("invalid");
        }
        let format = word(8).ok_or("invalid")?;
        let (vertices, triangles) = (word(12).ok_or("invalid")?, word(16).ok_or("invalid")?);
        let streams = u8::try_from(word(20).ok_or("invalid")?).map_err(|_| "invalid")?;
        // Format 2 is a mesh with a skin, and nothing else is.
        if format != if streams & HAS_SKIN != 0 { 2 } else { 1 } {
            return Err("invalid");
        }
        let mut geometry = Self::declare(GeometryParams { vertices, triangles, streams })?;
        let v = usize::try_from(vertices).map_err(|_| "capacity")?;
        let t = usize::try_from(triangles).map_err(|_| "capacity")?;
        let mut at = COOKED_GEOMETRY_HEADER;
        for (stream, present, len) in [
            (STREAM_POSITIONS, true, v.checked_mul(12)),
            (STREAM_TRIANGLES, true, t.checked_mul(12)),
            (STREAM_NORMALS, streams & HAS_NORMALS != 0, v.checked_mul(12)),
            (STREAM_UVS, streams & HAS_UVS != 0, v.checked_mul(8)),
            (STREAM_SKIN, streams & HAS_SKIN != 0, v.checked_mul(8)),
        ] {
            if present {
                let end = at.checked_add(len.ok_or("capacity")?).ok_or("capacity")?;
                geometry.append(stream, bytes.get(at..end).ok_or("invalid")?)?;
                at = end;
            }
        }
        if at != bytes.len() {
            return Err("invalid");
        }
        geometry.asset = Some(hash);
        Ok(geometry)
    }

    /// The declared size, charged in full when the record is staged, so the
    /// grant bounds what later [`DATA`] records can make the worker hold.
    fn charge(&self) -> Option<usize> {
        let d = &self.declared;
        let v = usize::try_from(d.vertices).ok()?;
        let t = usize::try_from(d.triangles).ok()?;
        let mut per_vertex = 12usize;
        if d.streams & HAS_NORMALS != 0 {
            per_vertex += 12;
        }
        if d.streams & HAS_UVS != 0 {
            per_vertex += 8;
        }
        if d.streams & HAS_SKIN != 0 {
            per_vertex += 8;
        }
        128usize
            .checked_add(v.checked_mul(per_vertex)?)?
            .checked_add(t.checked_mul(12)?)
    }

    fn complete(&self) -> bool {
        let d = &self.declared;
        let (v, t) = (d.vertices as usize, d.triangles as usize);
        self.positions.len() == v
            && self.triangles.len() == t
            && self.normals.len() == if d.streams & HAS_NORMALS != 0 { v } else { 0 }
            && self.uvs.len() == if d.streams & HAS_UVS != 0 { v } else { 0 }
            && self.skin.len() == if d.streams & HAS_SKIN != 0 { v } else { 0 }
    }

    /// Append whole elements to one stream, in order. Nothing is kept from a
    /// record that fails any check.
    fn append(&mut self, stream: u8, bytes: &[u8]) -> Result<(), &'static str> {
        let d = &self.declared;
        let (v, t) = (d.vertices as usize, d.triangles as usize);
        let f32s = |chunk: &[u8]| -> Option<f32> {
            let x = f32::from_le_bytes(chunk.try_into().ok()?);
            (x.abs() <= 1e6).then_some(x)
        };
        fn floats<const N: usize>(
            into: &mut Vec<[f32; N]>,
            limit: usize,
            bytes: &[u8],
            read: impl Fn(&[u8]) -> Option<f32>,
        ) -> Result<(), &'static str> {
            let width = N * 4;
            if bytes.is_empty() || bytes.len() % width != 0 {
                return Err("invalid");
            }
            let count = bytes.len() / width;
            if count > limit.saturating_sub(into.len()) {
                return Err("capacity");
            }
            let mut parsed = Vec::with_capacity(count);
            for element in bytes.chunks_exact(width) {
                let mut out = [0.0; N];
                for (slot, chunk) in out.iter_mut().zip(element.chunks_exact(4)) {
                    *slot = read(chunk).ok_or("invalid")?;
                }
                parsed.push(out);
            }
            into.extend(parsed);
            Ok(())
        }
        match stream {
            STREAM_POSITIONS => floats(&mut self.positions, v, bytes, f32s),
            STREAM_NORMALS if d.streams & HAS_NORMALS != 0 => {
                // A normal is a direction: finite, and no longer than
                // MAX_NORMAL a part, so that moving it cannot overflow.
                let part = |chunk: &[u8]| f32s(chunk).filter(|x| x.abs() <= MAX_NORMAL);
                floats(&mut self.normals, v, bytes, part)
            }
            STREAM_UVS if d.streams & HAS_UVS != 0 => floats(&mut self.uvs, v, bytes, f32s),
            STREAM_SKIN if d.streams & HAS_SKIN != 0 => {
                if bytes.is_empty() || bytes.len() % 8 != 0 {
                    return Err("invalid");
                }
                if bytes.len() / 8 > v.saturating_sub(self.skin.len()) {
                    return Err("capacity");
                }
                let mut parsed = Vec::with_capacity(bytes.len() / 8);
                let mut joints = self.joints;
                for element in bytes.chunks_exact(8) {
                    let skin: [u8; 8] = element.try_into().map_err(|_| "invalid")?;
                    if skin[4..].iter().map(|w| u32::from(*w)).sum::<u32>() != 255 {
                        return Err("invalid");
                    }
                    for k in 0..4 {
                        if skin[4 + k] != 0 {
                            joints = joints.max(u32::from(skin[k]) + 1);
                        }
                    }
                    parsed.push(skin);
                }
                self.skin.extend(parsed);
                self.joints = joints;
                Ok(())
            }
            STREAM_TRIANGLES => {
                if bytes.is_empty() || bytes.len() % 12 != 0 {
                    return Err("invalid");
                }
                let count = bytes.len() / 12;
                if count > t.saturating_sub(self.triangles.len()) {
                    return Err("capacity");
                }
                let mut parsed = Vec::with_capacity(count);
                for element in bytes.chunks_exact(12) {
                    let mut out = [0u32; 3];
                    for (slot, chunk) in out.iter_mut().zip(element.chunks_exact(4)) {
                        let index = u32::from_le_bytes(chunk.try_into().map_err(|_| "invalid")?);
                        if index >= d.vertices {
                            return Err("invalid");
                        }
                        *slot = index;
                    }
                    parsed.push(out);
                }
                self.triangles.extend(parsed);
                Ok(())
            }
            _ => Err("invalid"),
        }
    }
}

/// One placement of a [`Geometry`] in a resolved scene.
#[derive(Clone, Debug)]
pub struct GeometrySurface {
    pub geometry: Arc<Geometry>,
    pub surface: PhysicalSurfaceParams,
    pub world_from_mesh: Option<[[f32; 4]; 3]>,
    /// The texture whose colour multiplies the surface's reflectance. The
    /// geometry then has UVs.
    pub texture: Option<Arc<Texture>>,
    /// For a row of a batch. The rows of one batch follow one another in
    /// row order, and share its geometry and texture.
    pub batch: Option<InBatch>,
    /// For a skinned model: the pose that moves its geometry's vertices
    /// before the rows place them, and the pose's node. The pose has every
    /// joint the geometry's skin names.
    pub pose: Option<(u32, Arc<Pose>)>,
    /// For a model whose material is drawn by a stage. A renderer that
    /// cannot run the stage must not draw the placement as if it had none.
    pub stage: Option<Staged>,
    /// For a placement whose material is a [`FINISH`]; without one it is
    /// the plain scattering surface of a [`MATERIAL`].
    pub finish: Option<Finish>,
}

/// Which row of which batch a placement is, and what its reflectance was
/// made of: the material's colour times the row's tint over 255.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InBatch {
    pub node: u32,
    pub row: u32,
    pub base: [f32; 3],
    pub tint: [u8; 4],
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalSurfaceParams {
    pub mesh: u32,
    pub reflectance: [f32; 3],
}
/// A retained binding of a local mesh. Rows map [x, y, z, 1] to world metres.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalInstanceParams {
    pub surface: PhysicalSurfaceParams,
    pub world_from_mesh: [[f32; 4]; 3],
}
impl PhysicalInstanceParams {
    fn valid(&self) -> bool {
        let [a, b, c] = self.world_from_mesh.map(|r| r.map(f64::from));
        let det = a[0] * (b[1] * c[2] - b[2] * c[1])
            + a[1] * (b[2] * c[0] - b[0] * c[2])
            + a[2] * (b[0] * c[1] - b[1] * c[0]);
        self.surface.valid()
            && det.abs() >= 1e-12
            && self
                .world_from_mesh
                .iter()
                .flatten()
                .all(|v| v.abs() <= 1e6)
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalEnvironmentParams {
    pub radiance: [f32; 3],
}
/// A light so far away that its rays are parallel. A scene has at most one.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SunParams {
    /// From the scene towards the light. Any length from a thousandth to a
    /// thousand; the resolved scene holds it at length one.
    pub direction: [f32; 3],
    /// What it delivers to a surface facing it, per colour channel.
    pub irradiance: [f32; 3],
}
/// A light at a place, sending the same power every way (a point light)
/// or only into a cone (a spot). It casts no shadow.
///
/// A surface facing the light at distance `d` receives, per colour
/// channel, `power / (4 pi d^2)` watts a square metre, times
/// [`LightParams::window`] of the distance, times for a spot
/// [`LightParams::cone_at`] of the angle from its axis. A spot sends in
/// its cone what a point light of the same power sends there: narrowing
/// the cone does not brighten it (glTF's convention).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct LightParams {
    /// Where it is, in metres; each part within a million.
    pub position: [f32; 3],
    /// Radiant power in watts a colour channel, 0 to [`MAX_LIGHT_POWER`].
    pub power: [f32; 3],
    /// Nothing is lit at this distance or beyond; over 0, at most
    /// [`MAX_LIGHT_RANGE`].
    pub range: f32,
    /// 0 for a point light, 1 for a spot.
    pub spot: u32,
    /// The way a spot points. Any length from a thousandth to a thousand;
    /// the resolved scene holds it at length one. Zeros for a point light.
    pub direction: [f32; 3],
    /// A spot's cone, as angles from its axis in radians: full strength
    /// within the first, none beyond the second, which is over 0 and at
    /// most a quarter turn; the first is no more than the second. Zeros
    /// for a point light.
    pub cone: [f32; 2],
    /// 1 for a spot that casts shadows: its light reaches a surface only
    /// where nothing solid is between them. Such a spot's cone is at
    /// most [`MAX_SHADOW_CONE`] from its axis, and a scene holds at most
    /// [`MAX_SHADOWED`]. 0 for a light that shines through everything.
    pub shadow: u32,
}
impl LightParams {
    fn length(&self) -> f32 {
        self.direction.iter().map(|x| x * x).sum::<f32>().sqrt()
    }
    /// Whether every number is one the record takes.
    pub fn valid(&self) -> bool {
        let placed = self.position.iter().all(|x| x.abs() <= 1e6)
            && self.power.iter().all(|x| (0.0..=MAX_LIGHT_POWER).contains(x))
            && self.range > 0.0
            && self.range <= MAX_LIGHT_RANGE;
        placed
            && match self.shadow {
                0 => true,
                1 => self.spot == 1 && self.cone[1] <= MAX_SHADOW_CONE,
                _ => false,
            }
            && match self.spot {
                0 => self.direction == [0.0; 3] && self.cone == [0.0; 2],
                1 => {
                    self.direction.iter().all(|x| x.abs() <= 1e3)
                        && (1e-3..=1e3).contains(&self.length())
                        && self.cone[0] >= 0.0
                        && self.cone[0] <= self.cone[1]
                        && self.cone[1] > 0.0
                        && self.cone[1] <= std::f32::consts::FRAC_PI_2
                }
                _ => false,
            }
    }
    /// How much of the light's strength is left at `distance`: glTF's
    /// window, one near the light, falling smoothly to nothing at the
    /// range and nothing beyond it.
    pub fn window(&self, distance: f32) -> f32 {
        let part = distance / self.range;
        let left = (1.0 - part * part * part * part).clamp(0.0, 1.0);
        if distance < self.range { left * left } else { 0.0 }
    }
    /// How much of a spot's strength goes the way whose cosine with its
    /// axis is `cosine`: all within the inner angle, none beyond the
    /// outer, between them the square of the cosine's place between the
    /// two angles' cosines. One for a point light.
    pub fn cone_at(&self, cosine: f32) -> f32 {
        if self.spot == 0 {
            return 1.0;
        }
        let (inner, outer) = (self.cone[0].cos(), self.cone[1].cos());
        if cosine <= outer {
            return 0.0;
        }
        if cosine >= inner {
            return 1.0;
        }
        let place = (cosine - outer) / (inner - outer);
        place * place
    }
    /// What a surface at `at` facing the light receives of it, in watts a
    /// square metre a colour channel, and the way from there to the light
    /// at length one. Nothing at the light's own place.
    pub fn reaching(&self, at: [f32; 3]) -> ([f32; 3], [f32; 3]) {
        let to: [f32; 3] = std::array::from_fn(|k| self.position[k] - at[k]);
        let squared: f32 = to.iter().map(|x| x * x).sum();
        let distance = squared.sqrt();
        if !(distance > 0.0 && distance < self.range) {
            return ([0.0; 3], [0.0, 0.0, 1.0]);
        }
        let to = to.map(|x| x / distance);
        let along: f32 = -(0..3).map(|k| to[k] * self.direction[k]).sum::<f32>();
        let share = self.window(distance) * self.cone_at(along) / (4.0 * std::f32::consts::PI * squared);
        (self.power.map(|p| p * share), to)
    }
}

/// The lights each cell of the view is lit by.
pub struct Clusters {
    /// For each cell, across then down then in depth
    /// (`x + CELLS[0] * (y + CELLS[1] * slice)`), the numbers of its
    /// lights in the scene's order, at most [`MAX_CELL_LIGHTS`].
    pub cells: Vec<Vec<u8>>,
    /// Lights left out of cells that had more: counted once a cell.
    pub left_out: usize,
}

/// The slice of cells a point lies in whose depth, along the way the
/// camera looks, is `depth` metres.
pub fn cell_slice(depth: f32) -> usize {
    let [near, far] = CELL_DEPTHS;
    let slices = CELLS[2] as f32;
    let place = slices * (depth / near).ln() / (far / near).ln();
    // No number, or nearer than the first slice: the first.
    if place >= 0.0 { (place as usize).min(CELLS[2] - 1) } else { 0 }
}

/// Bytes per packed cluster texel row (`1` count byte + [`MAX_CELL_LIGHTS`]
/// light indices + `3` padding bytes = `36` bytes = `9` RGBA8 texels).
pub const CLUSTER_TEXEL_ROW_BYTES: usize = 36;

/// Flat internal clustering engine avoiding per-cell heap allocations and
/// hoisting slice depths, frustum slopes, and light power sums out of the
/// crowded-cell ranking loop.
fn clusters_flat(snapshot: &Snapshot, mut emit_cell: impl FnMut(usize, &[u8])) -> usize {
    const TOTAL_CELLS: usize = CELLS[0] * CELLS[1] * CELLS[2];
    let [across, down, slices] = CELLS;
    let n_lights = snapshot.lights.len().min(MAX_LIGHTS);
    if n_lights == 0 {
        for cell in 0..TOTAL_CELLS {
            emit_cell(cell, &[]);
        }
        return 0;
    }

    let camera = &snapshot.camera;
    let (right, up, forward) = facing(camera);
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let from_eye = |p: [f32; 3]| -> [f32; 3] { std::array::from_fn(|k| p[k] - camera.origin[k]) };
    // The picture's plane: its depth, and where its edges are along
    // `right` and `up`, each for one metre of depth.
    let corner = from_eye(camera.lower_left);
    let plane = dot(corner, forward);
    let (width, height) = (dot(camera.horizontal, right), dot(camera.vertical, up));
    let (left, bottom) = (dot(corner, right) / plane, dot(corner, up) / plane);
    let (wide, high) = (width / plane, height / plane);
    // The span of cells along one axis a ball may be seen in: its centre
    // `c` along the axis and `z` in depth, both from the eye; cells
    // `count` over slopes from `low` for `size`. `flip` counts from the
    // far edge (the picture's rows run down).
    let span = |c: f32, z: f32, r: f32, low: f32, size: f32, count: usize, flip: bool| -> (usize, usize) {
        let all = (0, count - 1);
        let long = (c * c + z * z).sqrt();
        if !(long > r) {
            return all;
        }
        let (middle, half) = (c.atan2(z), (r / long).asin());
        let quarter = std::f32::consts::FRAC_PI_2 * 0.999;
        let (a, b) = (middle - half, middle + half);
        if b <= -quarter || a >= quarter {
            // Wholly beside or behind the eye along this axis: the
            // depth span says whether it is seen at all.
            return if a >= quarter { (count - 1, count - 1) } else { (0, 0) };
        }
        let cell = |angle: f32, default: usize| -> usize {
            if angle <= -quarter || angle >= quarter {
                return default;
            }
            let place = (angle.tan() - low) / size * count as f32;
            if place >= 0.0 { (place as usize).min(count - 1) } else { 0 }
        };
        let (first, last) = (cell(a, 0), cell(b, count - 1));
        if flip { (count - 1 - last, count - 1 - first) } else { (first, last) }
    };

    // Single contiguous backing table: cell `c` owns `flat[c * n_lights .. c * n_lights + counts[c]]`.
    let mut flat = vec![0u8; TOTAL_CELLS * n_lights];
    let mut counts = [0u16; TOTAL_CELLS];
    let mut any_crowded = false;
    for (number, light) in snapshot.lights.iter().enumerate().take(n_lights) {
        let c = from_eye(light.position);
        let (x, y, z) = (dot(c, right), dot(c, up), dot(c, forward));
        let r = light.range;
        if !(z + r > 0.0) {
            continue;
        }
        let (x0, x1) = span(x, z, r, left, wide, across, false);
        let (y0, y1) = span(y, z, r, bottom, high, down, true);
        let (s0, s1) = (cell_slice(z - r), cell_slice(z + r));
        let num_u8 = number as u8;
        for slice in s0..=s1 {
            let slice_base = across * down * slice;
            for row in y0..=y1 {
                let row_base = slice_base + across * row;
                for col in x0..=x1 {
                    let cell = row_base + col;
                    let idx = counts[cell] as usize;
                    if idx < n_lights {
                        flat[cell * n_lights + idx] = num_u8;
                        let next = idx + 1;
                        counts[cell] = next as u16;
                        if next > MAX_CELL_LIGHTS {
                            any_crowded = true;
                        }
                    }
                }
            }
        }
    }

    if !any_crowded {
        for cell in 0..TOTAL_CELLS {
            let base = cell * n_lights;
            let count = counts[cell] as usize;
            emit_cell(cell, &flat[base..base + count]);
        }
        return 0;
    }

    // Hoist per-slice depths, per-axis slopes, and per-light power sums once
    // before ranking crowded cells.
    let [near, far] = CELL_DEPTHS;
    let ratio = far / near;
    let slice_depths: [f32; CELLS[2]] =
        std::array::from_fn(|s| near * ratio.powf((s as f32 + 0.5) / slices as f32));
    let u_slopes: [f32; CELLS[0]] =
        std::array::from_fn(|col| left + wide * ((col as f32 + 0.5) / across as f32));
    let v_slopes: [f32; CELLS[1]] =
        std::array::from_fn(|row| bottom + high * (1.0 - (row as f32 + 0.5) / down as f32));
    let light_info: Vec<([f32; 3], f32, f32)> = snapshot
        .lights
        .iter()
        .take(n_lights)
        .map(|l| (l.position, l.range, l.power[0] + l.power[1] + l.power[2]))
        .collect();

    let mut left_out = 0usize;
    let mut ranked: Vec<(f32, u8)> = Vec::with_capacity(n_lights);
    let mut top = [0u8; MAX_CELL_LIGHTS];
    for cell in 0..TOTAL_CELLS {
        let base = cell * n_lights;
        let count = counts[cell] as usize;
        let list = &flat[base..base + count];
        if count <= MAX_CELL_LIGHTS {
            emit_cell(cell, list);
            continue;
        }
        let col = cell % across;
        let row = (cell / across) % down;
        let slice = cell / (across * down);
        let depth = slice_depths[slice];
        let us = u_slopes[col];
        let vs = v_slopes[row];
        let centre = [
            camera.origin[0] + depth * (forward[0] + right[0] * us + up[0] * vs),
            camera.origin[1] + depth * (forward[1] + right[1] * us + up[1] * vs),
            camera.origin[2] + depth * (forward[2] + right[2] * us + up[2] * vs),
        ];
        ranked.clear();
        for &number in list {
            let (pos, range, total_power) = light_info[usize::from(number)];
            let dx = pos[0] - centre[0];
            let dy = pos[1] - centre[1];
            let dz = pos[2] - centre[2];
            let squared = dx * dx + dy * dy + dz * dz;
            let strength = if squared.sqrt() >= range {
                0.0
            } else {
                let s = total_power / squared;
                if s.is_nan() { 0.0 } else { s }
            };
            ranked.push((strength, number));
        }
        // The order is total (strength, then number), so the strongest
        // thirty-two are the same set however they are found.
        ranked.select_nth_unstable_by(MAX_CELL_LIGHTS - 1, |a, b| {
            b.0.total_cmp(&a.0).then(a.1.cmp(&b.1))
        });
        left_out += count - MAX_CELL_LIGHTS;
        for (dst, &(_, number)) in top.iter_mut().zip(&ranked[..MAX_CELL_LIGHTS]) {
            *dst = number;
        }
        top.sort_unstable();
        emit_cell(cell, &top);
    }
    left_out
}

/// Sort a scene's lights into the cells of its view: the one rule for
/// the reference and for a device. A light is in every cell its reach (a
/// ball of its range) may touch, found from the ball's outline in the
/// picture and its span in depth, and perhaps in a few it does not, which
/// changes no picture since it lights nothing past its range. A cell
/// with more than [`MAX_CELL_LIGHTS`] keeps the strongest at its centre
/// (power over distance squared, the three channels summed, nothing for
/// a light whose range ends short of the centre), equal ones by their
/// number, and the rest are counted.
pub fn clusters(snapshot: &Snapshot) -> Clusters {
    const TOTAL_CELLS: usize = CELLS[0] * CELLS[1] * CELLS[2];
    let mut cells: Vec<Vec<u8>> = Vec::with_capacity(TOTAL_CELLS);
    let left_out = clusters_flat(snapshot, |_cell, list| {
        cells.push(list.to_vec());
    });
    Clusters { cells, left_out }
}

/// Sort a scene's lights directly into packed RGBA8 cluster texture rows
/// (`CELLS[0] * CELLS[1] * CELLS[2] * CLUSTER_TEXEL_ROW_BYTES` bytes),
/// returning the count of lights left out of crowded cells without allocating
/// per-cell `Vec<u8>`s.
pub fn clusters_into_texels(snapshot: &Snapshot, out: &mut Vec<u8>) -> usize {
    const TOTAL_CELLS: usize = CELLS[0] * CELLS[1] * CELLS[2];
    let total_bytes = TOTAL_CELLS * CLUSTER_TEXEL_ROW_BYTES;
    out.resize(total_bytes, 0);
    out.fill(0);
    clusters_flat(snapshot, |cell, list| {
        let kept = list.len().min(MAX_CELL_LIGHTS);
        let row = &mut out[cell * CLUSTER_TEXEL_ROW_BYTES..(cell + 1) * CLUSTER_TEXEL_ROW_BYTES];
        row[0] = kept as u8;
        row[1..1 + kept].copy_from_slice(&list[..kept]);
    })
}

/// The cell of the view the point `at` is seen in, for [`Clusters::cells`];
/// `None` behind the eye. A point off the picture's edge is in the
/// nearest cell.
pub fn cell_of(camera: &PhysicalCameraParams, at: [f32; 3]) -> Option<usize> {
    let [across, down, _] = CELLS;
    let (right, up, forward) = facing(camera);
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let p: [f32; 3] = std::array::from_fn(|k| at[k] - camera.origin[k]);
    let corner: [f32; 3] = std::array::from_fn(|k| camera.lower_left[k] - camera.origin[k]);
    let depth = dot(p, forward);
    if !(depth > 0.0) {
        return None;
    }
    let plane = dot(corner, forward);
    let u = (dot(p, right) / depth * plane - dot(corner, right)) / dot(camera.horizontal, right);
    let v = (dot(p, up) / depth * plane - dot(corner, up)) / dot(camera.vertical, up);
    let place = |x: f32, count: usize| if x >= 0.0 { ((x * count as f32) as usize).min(count - 1) } else { 0 };
    Some(place(u, across) + across * (place(1.0 - v, down) + down * cell_slice(depth)))
}

impl SunParams {
    fn length(&self) -> f32 {
        self.direction.iter().map(|x| x * x).sum::<f32>().sqrt()
    }
    fn valid(&self) -> bool {
        self.direction.iter().all(|x| x.abs() <= 1e3)
            && (1e-3..=1e3).contains(&self.length())
            && self.irradiance.iter().all(|v| (0.0..=1e6).contains(v))
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PhysicalCameraParams {
    pub origin: [f32; 3],
    pub lower_left: [f32; 3],
    pub horizontal: [f32; 3],
    pub vertical: [f32; 3],
}

/// Trusted scene resolved from the same candidate as the published frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub surfaces: Vec<(MeshParams, PhysicalSurfaceParams)>,
    /// Placements of [`Geometry`]. Not part of the captured scene file: the
    /// captured graph carries them.
    #[serde(skip)]
    pub geometry: Vec<GeometrySurface>,
    pub camera: PhysicalCameraParams,
    pub environment: PhysicalEnvironmentParams,
    /// The sun, its direction at length one. Not part of the captured scene
    /// file: the captured graph carries it.
    #[serde(skip)]
    pub sun: Option<SunParams>,
    /// The emitters, in the order they are drawn. Not part of the captured
    /// scene file: the captured graph carries them.
    #[serde(skip)]
    pub emitters: Vec<Emitter>,
    /// The point lights and spots, in the order of their node ids, a
    /// spot's direction at length one. Not part of the captured scene
    /// file: the captured graph carries them.
    #[serde(skip)]
    pub lights: Vec<LightParams>,
}

/// An emitter of a resolved scene.
#[derive(Clone, Debug)]
pub struct Emitter {
    /// Its node, which tells a renderer one emitter from another.
    pub node: u32,
    pub params: EmitterParams,
    pub texture: Option<Arc<Texture>>,
}

/// The node each placement of a resolved scene was made from: the
/// small-mesh surfaces, then the geometry placements, each in the
/// snapshot's order.
#[derive(Default)]
struct Named {
    surfaces: Vec<u32>,
    geometry: Vec<u32>,
}

impl Snapshot {
    fn resolve(nodes: &Nodes) -> Result<Self, &'static str> {
        Self::resolve_named(nodes).map(|(snapshot, _)| snapshot)
    }

    fn resolve_named(nodes: &Nodes) -> Result<(Self, Named), &'static str> {
        let mut named = Named::default();
        let (mut camera, mut environment) = (None, None);
        let mut sun = None;
        let mut emitters = Vec::new();
        let mut lights = Vec::new();
        let mut particles = 0u32;
        let mut surfaces = Vec::new();
        let mut geometry = Vec::new();
        let mut triangle_count = 0;
        let mut geometry_triangles = 0u64;
        // Every morph is counted before the first is added up.
        let deltas = nodes.values().map(|node| match node {
            Node::Morph(morph) => match nodes.get(&morph.declared.targets) {
                Some(Node::Targets(targets)) => targets.deltas(),
                _ => 0,
            },
            _ => 0,
        });
        if deltas.fold(0usize, usize::saturating_add) > MAX_SCENE_DELTAS {
            return Err("capacity");
        }
        // What a model or a batch draws: its geometry, its material and
        // the material's texture, which needs a geometry with UVs.
        if nodes.values().filter(|n| matches!(n, Node::Stage(_))).count() > MAX_SCENE_STAGES {
            return Err("capacity");
        }
        // The same, and the stage that draws the material if it has one.
        let staged = |geometry: u32, material: u32| {
            let g = match nodes.get(&geometry) {
                Some(Node::Geometry(g)) => g.clone(),
                Some(Node::Morph(morph)) => morphed(nodes, morph)?,
                _ => return Err("invalid"),
            };
            let textured = |id: u32| match id {
                0 => Ok(None),
                id => match nodes.get(&id) {
                    Some(Node::Texture(t)) if g.declared.streams & HAS_UVS != 0 => Ok(Some(t.clone())),
                    _ => Err("invalid"),
                },
            };
            let (base_colour, base_colour_texture, stage, finish) = match nodes.get(&material) {
                Some(Node::Material(m)) => (m.base_colour, m.base_colour_texture, None, None),
                Some(Node::Finish(m)) => {
                    let finish = Finish {
                        metallic: m.metallic,
                        roughness: m.roughness,
                        metallic_roughness: textured(m.metallic_roughness_texture)?,
                        normal: textured(m.normal_texture)?,
                        normal_scale: m.normal_scale,
                        occlusion: textured(m.occlusion_texture)?,
                        occlusion_strength: m.occlusion_strength,
                        emissive: m.emissive,
                        emissive_texture: textured(m.emissive_texture)?,
                        opacity: m.alpha,
                        alpha: match m.alpha_mode {
                            ALPHA_CUT => Alpha::Cut(m.alpha_cutoff),
                            ALPHA_BLENDED => Alpha::Blended,
                            _ => Alpha::Opaque,
                        },
                    };
                    (m.base_colour, m.base_colour_texture, None, Some(finish))
                }
                Some(Node::Staged(m)) => match nodes.get(&m.stage) {
                    Some(Node::Stage(stage)) => {
                        (m.base_colour, m.base_colour_texture, Some(Staged { stage: stage.clone(), own: m.own }), None)
                    }
                    _ => return Err("invalid"),
                },
                _ => return Err("invalid"),
            };
            let texture = textured(base_colour_texture)?;
            Ok((g, base_colour, texture, stage, finish))
        };
        // What a batch or a skinned model draws: no stage draws those.
        let drawn = |geometry: u32, material: u32| match staged(geometry, material)? {
            (g, base_colour, texture, None, finish) => Ok((g, base_colour, texture, finish)),
            _ => Err("unsupported"),
        };
        // A geometry with a skin is drawn only as a skinned model: its
        // vertices mean nothing until a pose moves them.
        let unskinned = |g: &Arc<Geometry>| if g.declared.streams & HAS_SKIN == 0 { Ok(()) } else { Err("invalid") };
        for (&id, n) in nodes {
            let (surface, transform) = match n {
                Node::Mesh(_) | Node::Colour(_) | Node::Texture(_) | Node::Material(_) => continue,
                Node::Stage(_) | Node::Staged(_) | Node::Finish(_) => continue,
                Node::Model(model) => {
                    let (g, reflectance, texture, stage, finish) = staged(model.geometry, model.material)?;
                    unskinned(&g)?;
                    geometry_triangles += u64::from(g.declared.triangles);
                    if geometry_triangles > u64::from(MAX_GEOMETRY_TRIANGLES) {
                        return Err("capacity");
                    }
                    named.geometry.push(id);
                    geometry.push(GeometrySurface {
                        geometry: g,
                        surface: PhysicalSurfaceParams { mesh: model.geometry, reflectance },
                        world_from_mesh: Some(model.world_from_mesh),
                        texture,
                        batch: None,
                        pose: None,
                        stage,
                        finish,
                    });
                    continue;
                }
                Node::Skinned(model) => {
                    let (g, reflectance, texture, finish) = drawn(model.geometry, model.material)?;
                    let Some(Node::Pose(pose)) = nodes.get(&model.pose) else {
                        return Err("invalid");
                    };
                    // Every joint the skin names is in the pose.
                    if g.declared.streams & HAS_SKIN == 0 || !pose.complete() || g.joints > pose.declared.joints {
                        return Err("invalid");
                    }
                    geometry_triangles += u64::from(g.declared.triangles);
                    if geometry_triangles > u64::from(MAX_GEOMETRY_TRIANGLES) {
                        return Err("capacity");
                    }
                    named.geometry.push(id);
                    geometry.push(GeometrySurface {
                        geometry: g,
                        surface: PhysicalSurfaceParams { mesh: model.geometry, reflectance },
                        world_from_mesh: Some(model.world_from_mesh),
                        texture,
                        batch: None,
                        pose: Some((model.pose, pose.clone())),
                        stage: None,
                        finish,
                    });
                    continue;
                }
                Node::Targets(_) => continue,
                Node::Morph(morph) => {
                    morphed(nodes, morph)?;
                    continue;
                }
                Node::Pose(pose) => {
                    if !pose.complete() {
                        return Err("invalid");
                    }
                    continue;
                }
                Node::Emitter(params) => {
                    let texture = match params.texture {
                        0 => None,
                        id => match nodes.get(&id) {
                            Some(Node::Texture(t)) => Some(t.clone()),
                            _ => return Err("invalid"),
                        },
                    };
                    particles = particles.saturating_add(params.ceiling);
                    if particles > MAX_SCENE_PARTICLES {
                        return Err("capacity");
                    }
                    emitters.push(Emitter { node: id, params: params.clone(), texture });
                    continue;
                }
                Node::Batch(batch) => {
                    if !batch.complete() {
                        return Err("invalid");
                    }
                    let (g, base, texture, finish) = drawn(batch.declared.geometry, batch.declared.material)?;
                    unskinned(&g)?;
                    geometry_triangles +=
                        u64::from(g.declared.triangles) * u64::from(batch.declared.rows);
                    if geometry_triangles > u64::from(MAX_GEOMETRY_TRIANGLES) {
                        return Err("capacity");
                    }
                    for (number, row) in (0u32..).zip(&batch.rows) {
                        // The tint as a shader reads it: a byte over 255.
                        let reflectance = [0, 1, 2].map(|c| base[c] * (f32::from(row.tint[c]) / 255.0));
                        named.geometry.push(id);
                        geometry.push(GeometrySurface {
                            geometry: g.clone(),
                            surface: PhysicalSurfaceParams { mesh: batch.declared.geometry, reflectance },
                            world_from_mesh: Some(row.world_from_mesh),
                            texture: texture.clone(),
                            batch: Some(InBatch { node: id, row: number, base, tint: row.tint }),
                            pose: None,
                            stage: None,
                            finish: finish.clone(),
                        });
                    }
                    continue;
                }
                Node::Geometry(g) => {
                    if !g.complete() {
                        return Err("invalid");
                    }
                    continue;
                }
                Node::Surface(s) => (s, None),
                Node::Instance(i) => (&i.surface, Some(&i.world_from_mesh)),
                Node::Camera(c) => {
                    if camera.replace(c.clone()).is_some() {
                        return Err("invalid");
                    }
                    continue;
                }
                Node::Environment(e) => {
                    if environment.replace(e.clone()).is_some() {
                        return Err("invalid");
                    }
                    continue;
                }
                Node::Light(given) => {
                    let shadowed = lights.iter().filter(|light: &&LightParams| light.shadow == 1).count();
                    if lights.len() >= MAX_LIGHTS || (given.shadow == 1 && shadowed >= MAX_SHADOWED) {
                        return Err("capacity");
                    }
                    let length = given.length();
                    lights.push(LightParams {
                        direction: if given.spot == 1 { given.direction.map(|x| x / length) } else { [0.0; 3] },
                        ..given.clone()
                    });
                    continue;
                }
                Node::Sun(given) => {
                    let length = given.length();
                    let unit = SunParams {
                        direction: given.direction.map(|x| x / length),
                        irradiance: given.irradiance,
                    };
                    if sun.replace(unit).is_some() {
                        return Err("invalid");
                    }
                    continue;
                }
            };
            let mesh = match nodes.get(&surface.mesh) {
                Some(Node::Mesh(mesh)) => mesh,
                Some(Node::Geometry(g)) => {
                    unskinned(g)?;
                    geometry_triangles += u64::from(g.declared.triangles);
                    if geometry_triangles > u64::from(MAX_GEOMETRY_TRIANGLES) {
                        return Err("capacity");
                    }
                    named.geometry.push(id);
                    geometry.push(GeometrySurface {
                        geometry: g.clone(),
                        surface: surface.clone(),
                        world_from_mesh: transform.copied(),
                        texture: None,
                        batch: None,
                        pose: None,
                        stage: None,
                        finish: None,
                    });
                    continue;
                }
                _ => return Err("invalid"),
            };
            triangle_count += mesh.triangles.len();
            if triangle_count > MAX_TRIANGLES {
                return Err("capacity");
            }
            let mut resolved = mesh.as_ref().clone();
            if let Some(rows) = transform {
                for p in &mut resolved.positions {
                    let [x, y, z] = *p;
                    *p = rows.map(|[a, b, c, d]| a * x + b * y + c * z + d);
                    if !valid_xyz(p) {
                        return Err("invalid");
                    }
                }
            }
            named.surfaces.push(id);
            surfaces.push((resolved, surface.clone()));
        }
        let snapshot = Self {
            surfaces,
            geometry,
            camera: camera.ok_or("invalid")?,
            environment: environment.ok_or("invalid")?,
            sun,
            emitters,
            lights,
        };
        Ok((snapshot, named))
    }
}

/// Maximum bytes for a resolved snapshot (shared meshes can appear once per binding).
pub const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;

/// Checked vertex/face counts and byte spans `(verts_bytes, faces_bytes)` for snapshots.
pub(crate) fn checked_mesh_span_bytes(
    verts: usize,
    faces: usize,
    triangles_used: usize,
) -> Option<(usize, usize)> {
    if !(3..=MAX_VERTICES).contains(&verts) {
        return None;
    }
    let rem = MAX_TRIANGLES.checked_sub(triangles_used)?;
    if faces == 0 || faces > rem {
        return None;
    }
    Some((verts.checked_mul(12)?, faces.checked_mul(3)?))
}

/// Checked byte charge for a retained mesh node (`128 + positions * 12 + triangles * 3`).
pub(crate) fn checked_mesh_charge(positions_len: usize, triangles_len: usize) -> Option<usize> {
    let pos_bytes = positions_len.checked_mul(12)?;
    let tri_bytes = triangles_len.checked_mul(3)?;
    128usize.checked_add(pos_bytes)?.checked_add(tri_bytes)
}

/// Decode a trusted-side capture with all vector lengths bounded before allocation.
pub fn decode_snapshot(bytes: &[u8]) -> Result<Snapshot, &'static str> {
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err("invalid");
    }
    let (count, mut rest) = postcard::take_from_bytes::<usize>(bytes).map_err(|_| "invalid")?;
    if count > MAX_TRIANGLES {
        return Err("invalid");
    }
    let mut surfaces = Vec::with_capacity(count);
    let mut triangles = 0;
    for _ in 0..count {
        let start = rest;
        let (verts, xyz) = postcard::take_from_bytes::<usize>(start).map_err(|_| "invalid")?;
        if !(3..=MAX_VERTICES).contains(&verts) {
            return Err("invalid");
        }
        let Some((verts_bytes, _)) = checked_mesh_span_bytes(verts, 1, 0) else {
            return Err("invalid");
        };
        let list = xyz.get(verts_bytes..).ok_or("invalid")?;
        let (faces, indices) = postcard::take_from_bytes::<usize>(list).map_err(|_| "invalid")?;
        let Some((_, faces_bytes)) = checked_mesh_span_bytes(verts, faces, triangles) else {
            return Err("invalid");
        };
        triangles += faces;
        let next = indices.get(faces_bytes..).ok_or("invalid")?;
        let raw_len = start.len().checked_sub(next.len()).ok_or("invalid")?;
        let raw = start.get(..raw_len).ok_or("invalid")?;
        let mesh = MeshParams::from_wire(raw).ok_or("invalid")?;
        let (surface, tail) =
            postcard::take_from_bytes::<PhysicalSurfaceParams>(next).map_err(|_| "invalid")?;
        if !mesh.positions.iter().all(valid_xyz) || !surface.valid() {
            return Err("invalid");
        }
        surfaces.push((mesh, surface));
        rest = tail;
    }
    let (camera, tail) =
        postcard::take_from_bytes::<PhysicalCameraParams>(rest).map_err(|_| "invalid")?;
    let environment: PhysicalEnvironmentParams = decode_exact(tail)?;
    if !camera.valid() || !environment.valid() {
        return Err("invalid");
    }
    Ok(Snapshot {
        surfaces,
        geometry: Vec::new(),
        camera,
        environment,
        sun: None,
        emitters: Vec::new(),
        lights: Vec::new(),
    })
}

fn valid_xyz(v: &[f32; 3]) -> bool {
    v.iter().all(|c| c.abs() <= 1e6)
}
impl PhysicalSurfaceParams {
    fn valid(&self) -> bool {
        self.reflectance.iter().all(|v| (0.0..=1.0).contains(v))
    }
}
impl PhysicalCameraParams {
    fn valid(&self) -> bool {
        [
            &self.origin,
            &self.lower_left,
            &self.vertical,
            &self.horizontal,
        ]
        .into_iter()
        .all(valid_xyz)
            && render::valid_camera(self)
    }
}
impl PhysicalEnvironmentParams {
    fn valid(&self) -> bool {
        self.radiance.iter().all(|v| (0.0..=1e6).contains(v))
    }
}

/// Decode the existing NODE_SET wire shape without trusting its vector length.
pub fn decode_set(bytes: &[u8]) -> Result<SceneNodeSetPayload, &'static str> {
    let (node_id, rest) = postcard::take_from_bytes::<u32>(bytes).map_err(|_| "invalid")?;
    let (op_id, rest) = postcard::take_from_bytes::<u32>(rest).map_err(|_| "invalid")?;
    let (n, params) = postcard::take_from_bytes::<usize>(rest).map_err(|_| "invalid")?;
    if params.len() != n || n > MAX_RECORD {
        return Err("invalid");
    }
    Ok(SceneNodeSetPayload {
        node_id,
        op_id,
        params: params.to_vec(),
    })
}

/// Require exact framing even for small, fixed-size postcard records.
pub fn decode_exact<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, &'static str> {
    let (v, rest) = postcard::take_from_bytes(bytes).map_err(|_| "invalid")?;
    if !rest.is_empty() {
        return Err("invalid");
    }
    Ok(v)
}

#[derive(Clone)]
enum Node {
    Mesh(Arc<MeshParams>),
    Geometry(Arc<Geometry>),
    Surface(PhysicalSurfaceParams),
    Instance(PhysicalInstanceParams),
    Colour(ColourParams),
    Environment(PhysicalEnvironmentParams),
    Sun(SunParams),
    Light(LightParams),
    Texture(Arc<Texture>),
    Material(MaterialParams),
    Finish(FinishParams),
    Model(ModelParams),
    Batch(Arc<Batch>),
    Pose(Arc<Pose>),
    Targets(Arc<Targets>),
    Morph(Arc<Morph>),
    Skinned(SkinnedParams),
    Emitter(EmitterParams),
    Stage(Arc<Stage>),
    Staged(StagedParams),
    Camera(PhysicalCameraParams),
}
impl Node {
    fn charge(&self) -> usize {
        // Include map/value overhead in the logical capacity allowance; saturate instead of wrapping.
        match self {
            Self::Mesh(m) => checked_mesh_charge(m.positions.len(), m.triangles.len()).unwrap_or(usize::MAX),
            Self::Geometry(g) => g.charge().unwrap_or(usize::MAX),
            Self::Texture(t) => t.charge(),
            Self::Stage(stage) => stage.charge(),
            Self::Batch(b) => b.charge().unwrap_or(usize::MAX),
            Self::Pose(p) => p.charge().unwrap_or(usize::MAX),
            Self::Targets(t) => t.charge(),
            Self::Morph(m) => m.charge(),
            // What a renderer holds for its particles: a row each.
            Self::Emitter(e) => 128usize.saturating_add((e.ceiling as usize).saturating_mul(BATCH_ROW_BYTES)),
            _ => 128,
        }
    }
    fn parse(p: &SceneNodeSetPayload, binding: Option<&[u8; 32]>) -> Result<Self, &'static str> {
        Ok(match p.op_id {
            ATRIUM_CORE_MESH => {
                let m = MeshParams::from_wire(&p.params).ok_or("invalid")?;
                if !m.positions.iter().all(valid_xyz) {
                    return Err("invalid");
                }
                Self::Mesh(Arc::new(m))
            }
            GEOMETRY => Self::Geometry(Arc::new(Geometry::declare(decode_exact(&p.params)?)?)),
            COLOUR => {
                let key = binding.ok_or("unsupported")?;
                let c: ColourParams = decode_exact(&p.params)?;
                if !ct_eq_32(&c.binding, key) {
                    return Err("unavailable");
                }
                if !(0.0..=4.0).contains(&c.gain) {
                    return Err("invalid");
                }
                Self::Colour(c)
            }
            INSTANCE => {
                let i: PhysicalInstanceParams = decode_exact(&p.params)?;
                if !i.valid() {
                    return Err("invalid");
                }
                Self::Instance(i)
            }
            SURFACE => {
                let s: PhysicalSurfaceParams = decode_exact(&p.params)?;
                if !s.valid() {
                    return Err("invalid");
                }
                Self::Surface(s)
            }
            ENVIRONMENT => {
                let e: PhysicalEnvironmentParams = decode_exact(&p.params)?;
                if !e.valid() {
                    return Err("invalid");
                }
                Self::Environment(e)
            }
            MATERIAL => {
                let m: MaterialParams = decode_exact(&p.params)?;
                if !m.base_colour.iter().all(|v| (0.0..=1.0).contains(v)) {
                    return Err("invalid");
                }
                Self::Material(m)
            }
            FINISH => {
                let m: FinishParams = decode_exact(&p.params)?;
                if !m.valid() {
                    return Err("invalid");
                }
                Self::Finish(m)
            }
            STAGED => {
                let m: StagedParams = decode_exact(&p.params)?;
                let own = m.own.iter().all(|v| v.is_finite() && v.abs() <= 1e6);
                if !m.base_colour.iter().all(|v| (0.0..=1.0).contains(v)) || !own || m.stage == 0 {
                    return Err("invalid");
                }
                Self::Staged(m)
            }
            MODEL => {
                let m: ModelParams = decode_exact(&p.params)?;
                let placed = PhysicalInstanceParams {
                    surface: PhysicalSurfaceParams { mesh: m.geometry, reflectance: [0.; 3] },
                    world_from_mesh: m.world_from_mesh,
                };
                if !placed.valid() {
                    return Err("invalid");
                }
                Self::Model(m)
            }
            SKINNED => {
                let m: SkinnedParams = decode_exact(&p.params)?;
                let placed = PhysicalInstanceParams {
                    surface: PhysicalSurfaceParams { mesh: m.geometry, reflectance: [0.; 3] },
                    world_from_mesh: m.world_from_mesh,
                };
                if !placed.valid() {
                    return Err("invalid");
                }
                Self::Skinned(m)
            }
            POSE => {
                let declared: PoseParams = decode_exact(&p.params)?;
                if !(1..=MAX_POSE_JOINTS).contains(&declared.joints) {
                    return Err("invalid");
                }
                Self::Pose(Arc::new(Pose { declared, joints: Vec::new() }))
            }
            MORPH => Self::Morph(Arc::new(Morph::declare(decode_exact(&p.params)?)?)),
            BATCH => {
                let declared: BatchParams = decode_exact(&p.params)?;
                if !(1..=MAX_BATCH_ROWS).contains(&declared.rows) {
                    return Err("invalid");
                }
                Self::Batch(Arc::new(Batch { declared, rows: Vec::new() }))
            }
            EMITTER => {
                let e: EmitterParams = decode_exact(&p.params)?;
                if !e.valid() {
                    return Err("invalid");
                }
                Self::Emitter(e)
            }
            LIGHT => {
                let light: LightParams = decode_exact(&p.params)?;
                if !light.valid() {
                    return Err("invalid");
                }
                Self::Light(light)
            }
            SUN => {
                let sun: SunParams = decode_exact(&p.params)?;
                if !sun.valid() {
                    return Err("invalid");
                }
                Self::Sun(sun)
            }
            CAMERA => {
                let c: PhysicalCameraParams = decode_exact(&p.params)?;
                if !c.valid() {
                    return Err("invalid");
                }
                Self::Camera(c)
            }
            _ => return Err("unsupported"),
        })
    }
}

/// Encode all retained nodes, including unbound resources, in node-ID order.
fn graph_bytes(nodes: &Nodes) -> Result<Vec<u8>, &'static str> {
    let mut raw = Vec::new();
    for (&id, node) in nodes {
        let (op_id, params) = match node {
            Node::Mesh(m) => (ATRIUM_CORE_MESH, fresco_protocol::encode(m.as_ref())),
            Node::Geometry(g) => match g.asset {
                Some(hash) => (GEOMETRY_ASSET, fresco_protocol::encode(&GeometryAssetParams { hash })),
                None => (GEOMETRY, fresco_protocol::encode(&g.declared)),
            },
            Node::Colour(c) => (COLOUR, fresco_protocol::encode(c)),
            Node::Instance(i) => (INSTANCE, fresco_protocol::encode(i)),
            Node::Surface(s) => (SURFACE, fresco_protocol::encode(s)),
            Node::Camera(c) => (CAMERA, fresco_protocol::encode(c)),
            Node::Environment(e) => (ENVIRONMENT, fresco_protocol::encode(e)),
            Node::Sun(sun) => (SUN, fresco_protocol::encode(sun)),
            Node::Light(light) => (LIGHT, fresco_protocol::encode(light)),
            Node::Texture(t) => {
                (TEXTURE_ASSET, fresco_protocol::encode(&TextureAssetParams { hash: t.asset }))
            }
            Node::Material(m) => (MATERIAL, fresco_protocol::encode(m)),
            Node::Finish(m) => (FINISH, fresco_protocol::encode(m)),
            Node::Stage(stage) => (
                STAGE_ASSET,
                fresco_protocol::encode(&StageAssetParams { hash: stage.asset, interface: STAGE_INTERFACE }),
            ),
            Node::Staged(m) => (STAGED, fresco_protocol::encode(m)),
            Node::Model(m) => (MODEL, fresco_protocol::encode(m)),
            Node::Batch(b) => (BATCH, fresco_protocol::encode(&b.declared)),
            Node::Pose(p) => (POSE, fresco_protocol::encode(&p.declared)),
            Node::Targets(t) => (TARGETS_ASSET, fresco_protocol::encode(&TargetsAssetParams { hash: t.asset })),
            Node::Morph(m) => (MORPH, fresco_protocol::encode(&m.declared)),
            Node::Skinned(m) => (SKINNED, fresco_protocol::encode(m)),
            Node::Emitter(e) => (EMITTER, fresco_protocol::encode(e)),
        };
        let payload = fresco_protocol::encode(&SceneNodeSetPayload {
            node_id: id,
            op_id,
            params: params.map_err(|_| "output")?,
        })
        .map_err(|_| "output")?;
        let header = aqueduct::Header::new(
            fresco_protocol::CLASS_DISPLAY,
            fresco_protocol::control::OP_SCENE_NODE_SET,
            0,
            u32::try_from(payload.len()).map_err(|_| "output")?,
        );
        aqueduct::envelope::write_message(&mut raw, header, &payload).map_err(|_| "output")?;
        let streams: Vec<(u8, Vec<u8>)> = match node {
            // A geometry from the store is recorded by its name alone.
            Node::Geometry(g) if g.asset.is_none() => vec![
                (STREAM_POSITIONS, g.positions.iter().flatten().flat_map(|v| v.to_le_bytes()).collect()),
                (STREAM_TRIANGLES, g.triangles.iter().flatten().flat_map(|v| v.to_le_bytes()).collect()),
                (STREAM_NORMALS, g.normals.iter().flatten().flat_map(|v| v.to_le_bytes()).collect()),
                (STREAM_UVS, g.uvs.iter().flatten().flat_map(|v| v.to_le_bytes()).collect()),
                (STREAM_SKIN, g.skin.iter().flatten().copied().collect()),
            ],
            Node::Pose(p) => vec![(STREAM_ROWS, p.to_wire())],
            Node::Morph(m) => vec![(STREAM_ROWS, m.to_wire())],
            Node::Batch(b) => vec![(STREAM_ROWS, b.rows.iter().flat_map(BatchRow::to_wire).collect())],
            _ => Vec::new(),
        };
        {
            for (stream, bytes) in &streams {
                // 3744 is a multiple of every element size (a row's 52 and a
                // joint's 48 too) and fits a record.
                for chunk in bytes.chunks(3744) {
                    let mut payload = id.to_le_bytes().to_vec();
                    payload.push(*stream);
                    payload.extend_from_slice(chunk);
                    let header = aqueduct::Header::new(
                        fresco_protocol::CLASS_DISPLAY,
                        DATA,
                        0,
                        u32::try_from(payload.len()).map_err(|_| "output")?,
                    );
                    aqueduct::envelope::write_message(&mut raw, header, &payload)
                        .map_err(|_| "output")?;
                }
            }
        }
    }
    Ok(raw)
}

type Nodes = BTreeMap<u32, Node>;

/// What a scene is charged: each node, and for each morph the mesh its
/// weights make, which is as large as the geometry it names.
fn charged(nodes: &Nodes) -> usize {
    let made = |node: &Node| match node {
        Node::Morph(m) => match nodes.get(&m.declared.geometry) {
            Some(Node::Geometry(g)) => g.charge().unwrap_or(usize::MAX),
            _ => 0,
        },
        _ => 0,
    };
    nodes.values().fold(0, |sum: usize, node| sum.saturating_add(node.charge()).saturating_add(made(node)))
}

/// The mesh a morph of the scene makes. What it names has to be there and
/// fit, whether or not anything draws it.
fn morphed(nodes: &Nodes, morph: &Morph) -> Result<Arc<Geometry>, &'static str> {
    match (nodes.get(&morph.declared.geometry), nodes.get(&morph.declared.targets)) {
        (Some(Node::Geometry(g)), Some(Node::Targets(t))) if g.complete() => morph.mesh(g, t),
        _ => Err("invalid"),
    }
}

pub struct Session {
    grant: usize,
    active: Nodes,
    edits: BTreeMap<u32, Option<Node>>,
    failed: Option<&'static str>,
    pub version: u64,
    /// The newest version whose frame was published or given up on. It is
    /// behind `version` only between an accept and its presentation.
    presented: u64,
    assets: Option<Assets>,
    identity: Option<([u8; 16], u64)>,
    binding: Option<[u8; 32]>,
    bound_colour: Option<NegotiatedBinding>,
}

impl Session {
    pub fn new(grant: usize) -> Result<Self, &'static str> {
        if !(1..=MAX_SCENE_BYTES).contains(&grant) {
            return Err("invalid grant");
        }
        Ok(Self {
            grant,
            active: Nodes::new(),
            edits: BTreeMap::new(),
            failed: None,
            version: 0,
            presented: 0,
            assets: None,
            identity: None,
            binding: None,
            bound_colour: None,
        })
    }

    /// Create a session bound to one connection token and generation.
    pub fn new_for_connection(
        grant: usize,
        owner_token: [u8; 16],
        generation: u64,
    ) -> Result<Self, &'static str> {
        if generation == 0 {
            return Err("invalid generation");
        }
        let mut session = Self::new(grant)?;
        session.identity = Some((owner_token, generation));
        Ok(session)
    }

    pub fn used(&self) -> usize {
        charged(&self.active)
    }

    pub fn invalidate(&mut self) {
        self.failed = Some("invalid");
    }
    pub fn rollback(&mut self) {
        self.edits.clear();
        self.failed = None;
    }

    fn stage(&mut self, id: u32, value: Option<Node>) -> Result<(), &'static str> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        // Bound even a transaction consisting entirely of clears of absent IDs.
        // The app has one committed grant and at most one staging grant.
        if self.edits.len() >= 260 && !self.edits.contains_key(&id) {
            return Err("capacity");
        }
        let other: usize = self
            .edits
            .iter()
            .filter(|(k, _)| **k != id)
            .map(|(_, v)| v.as_ref().map_or(64, Node::charge))
            .sum();
        if other + value.as_ref().map_or(64, Node::charge) > self.grant {
            return Err("capacity");
        }
        self.edits.insert(id, value);
        Ok(())
    }

    pub fn set(&mut self, p: &SceneNodeSetPayload) -> Result<(), &'static str> {
        let result = (|| {
            let new = if p.op_id == GEOMETRY_ASSET {
                Node::Geometry(self.asset(&p.params)?)
            } else if p.op_id == TEXTURE_ASSET {
                Node::Texture(self.texture(&p.params)?)
            } else if p.op_id == TARGETS_ASSET {
                Node::Targets(self.targets(&p.params)?)
            } else if p.op_id == STAGE_ASSET {
                Node::Stage(self.surface_stage(&p.params)?)
            } else {
                Node::parse(p, self.binding.as_ref())?
            };
            let old = match self.edits.get(&p.node_id) {
                Some(value) => value.as_ref(),
                None => self.active.get(&p.node_id),
            };
            if old.is_some_and(|v| std::mem::discriminant(v) != std::mem::discriminant(&new)) {
                return Err("invalid");
            }
            self.stage(p.node_id, Some(new))
        })();
        if let Err(e) = result {
            self.failed = Some(e);
        }
        result
    }
    /// Give this connection its title's asset store.
    pub fn set_assets(&mut self, assets: Assets) {
        self.assets = Some(assets);
    }

    /// The geometry named by a [`GEOMETRY_ASSET`] record. One already held
    /// under that hash is shared; otherwise it is read, checked against the
    /// hash and validated like any geometry. It is charged like one too.
    fn asset(&self, params: &[u8]) -> Result<Arc<Geometry>, &'static str> {
        let GeometryAssetParams { hash } = decode_exact(params)?;
        let held = self
            .edits
            .values()
            .filter_map(Option::as_ref)
            .chain(self.active.values())
            .find_map(|node| match node {
                Node::Geometry(g) if g.asset == Some(hash) => Some(g.clone()),
                _ => None,
            });
        if let Some(geometry) = held {
            return Ok(geometry);
        }
        let assets = self.assets.as_ref().ok_or("unavailable")?;
        let limit = u64::try_from(self.grant.saturating_add(COOKED_GEOMETRY_HEADER))
            .map_err(|_| "capacity")?;
        Ok(Arc::new(Geometry::from_cooked(&assets.load(&hash, limit)?, hash)?))
    }

    /// The texture named by a [`TEXTURE_ASSET`] record, shared, read and
    /// checked as a geometry asset is.
    fn texture(&self, params: &[u8]) -> Result<Arc<Texture>, &'static str> {
        let TextureAssetParams { hash } = decode_exact(params)?;
        let held = self
            .edits
            .values()
            .filter_map(Option::as_ref)
            .chain(self.active.values())
            .find_map(|node| match node {
                Node::Texture(t) if t.asset == hash => Some(t.clone()),
                _ => None,
            });
        if let Some(texture) = held {
            return Ok(texture);
        }
        let assets = self.assets.as_ref().ok_or("unavailable")?;
        let limit = u64::try_from(self.grant.saturating_add(COOKED_TEXTURE_HEADER))
            .map_err(|_| "capacity")?;
        Ok(Arc::new(Texture::from_cooked(&assets.load(&hash, limit)?, hash)?))
    }

    /// The targets named by a [`TARGETS_ASSET`] record, shared, read and
    /// checked as a geometry asset is.
    fn targets(&self, params: &[u8]) -> Result<Arc<Targets>, &'static str> {
        let TargetsAssetParams { hash } = decode_exact(params)?;
        let held = self
            .edits
            .values()
            .filter_map(Option::as_ref)
            .chain(self.active.values())
            .find_map(|node| match node {
                Node::Targets(t) if t.asset == hash => Some(t.clone()),
                _ => None,
            });
        if let Some(targets) = held {
            return Ok(targets);
        }
        let assets = self.assets.as_ref().ok_or("unavailable")?;
        let limit = u64::try_from(self.grant.saturating_add(COOKED_TARGETS_HEADER)).map_err(|_| "capacity")?;
        Ok(Arc::new(Targets::from_cooked(&assets.load(&hash, limit)?, hash)?))
    }

    /// The stage named by a [`STAGE_ASSET`] record, shared, read as a
    /// texture asset is and admitted by [`admit_stage`].
    fn surface_stage(&self, params: &[u8]) -> Result<Arc<Stage>, &'static str> {
        let StageAssetParams { hash, interface } = decode_exact(params)?;
        if interface != STAGE_INTERFACE {
            return Err("stage: cooked for another interface");
        }
        let held = self
            .edits
            .values()
            .filter_map(Option::as_ref)
            .chain(self.active.values())
            .find_map(|node| match node {
                Node::Stage(stage) if stage.asset == hash => Some(stage.clone()),
                _ => None,
            });
        if let Some(stage) = held {
            return Ok(stage);
        }
        let assets = self.assets.as_ref().ok_or("unavailable")?;
        Ok(Arc::new(Stage::from_bytes(&assets.load(&hash, MAX_STAGE_BYTES as u64)?, hash)?))
    }

    /// One [`DATA`] record: append to a geometry declared earlier in this
    /// transaction. A committed geometry is immutable; replace it by
    /// declaring it again.
    pub fn data(&mut self, payload: &[u8]) -> Result<(), &'static str> {
        let result = (|| {
            if let Some(e) = self.failed {
                return Err(e);
            }
            let id = payload
                .get(..4)
                .and_then(|b| b.try_into().ok())
                .map(u32::from_le_bytes)
                .ok_or("invalid")?;
            let stream = *payload.get(4).ok_or("invalid")?;
            let bytes = payload.get(DATA_HEADER..).ok_or("invalid")?;
            match self.edits.get_mut(&id) {
                // Staged geometry has one holder until its commit publishes it.
                Some(Some(Node::Geometry(staged))) => Arc::get_mut(staged).ok_or("invalid")?.append(stream, bytes),
                Some(Some(Node::Batch(staged))) => Arc::get_mut(staged).ok_or("invalid")?.append(stream, bytes),
                Some(Some(Node::Pose(staged))) => Arc::get_mut(staged).ok_or("invalid")?.append(stream, bytes),
                Some(Some(Node::Morph(staged))) => Arc::get_mut(staged).ok_or("invalid")?.append(stream, bytes),
                _ => Err("invalid"),
            }
        })();
        if let Err(e) = result {
            self.failed = Some(e);
        }
        result
    }

    /// One [`ROWS`] record: replace rows a batch already has, joints a
    /// pose already has or weights a morph already has, staged in this transaction or committed. The
    /// committed one is untouched until the commit; its copy is staged and
    /// charged like any edit.
    pub fn rows(&mut self, payload: &[u8]) -> Result<(), &'static str> {
        let result = (|| {
            if let Some(e) = self.failed {
                return Err(e);
            }
            let word = |at: usize| {
                payload.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes).ok_or("invalid")
            };
            let (id, first) = (word(0)?, word(4)?);
            let bytes = payload.get(ROWS_HEADER..).ok_or("invalid")?;
            if !self.edits.contains_key(&id) {
                let copy = match self.active.get(&id) {
                    Some(Node::Batch(held)) => Node::Batch(Arc::new(Batch::clone(held))),
                    Some(Node::Pose(held)) => Node::Pose(Arc::new(Pose::clone(held))),
                    Some(Node::Morph(held)) => Node::Morph(Arc::new(held.edited())),
                    _ => return Err("invalid"),
                };
                self.stage(id, Some(copy))?;
            }
            match self.edits.get_mut(&id) {
                Some(Some(Node::Batch(staged))) => Arc::get_mut(staged).ok_or("invalid")?.write(first, bytes),
                Some(Some(Node::Pose(staged))) => Arc::get_mut(staged).ok_or("invalid")?.write(first, bytes),
                Some(Some(Node::Morph(staged))) => Arc::get_mut(staged).ok_or("invalid")?.write(first, bytes),
                _ => Err("invalid"),
            }
        })();
        if let Err(e) = result {
            self.failed = Some(e);
        }
        result
    }

    pub fn limits(&self) -> Limits {
        Limits {
            record_bytes: MAX_RECORD as u32,
            scene_bytes: self.grant as u64,
            nodes: 260,
            geometry_triangles: MAX_GEOMETRY_TRIANGLES,
            view_extent: render::MAX_EXTENT as u32,
        }
    }

    pub fn clear(&mut self, id: u32) -> Result<(), &'static str> {
        let r = self.stage(id, None);
        if let Err(e) = r {
            self.failed = Some(e);
        }
        r
    }

    /// Install one operation binding after trusted worker-side negotiation.
    pub fn bind_colour(&mut self, key: [u8; 32]) {
        self.binding = Some(key);
        self.bound_colour = None;
    }

    /// Install a connection- and generation-verified operation binding.
    /// Rejects foreign-connection or stale-generation bindings without
    /// mutating committed scene state or existing bindings.
    pub fn bind_operation(&mut self, binding: NegotiatedBinding) -> Result<(), &'static str> {
        if let Some((token, generation)) = self.identity {
            if binding.owner_token != token || binding.generation != generation {
                return Err("unavailable");
            }
        }
        if binding.operation != COLOUR {
            return Err("unsupported");
        }
        self.binding = Some(binding.key);
        self.bound_colour = Some(binding);
        Ok(())
    }

    pub fn active_binding(&self) -> Option<&NegotiatedBinding> {
        self.bound_colour.as_ref()
    }

    /// Validate connection identity and generation before committing.
    /// Rejections roll back staged edits without altering committed state.
    pub fn commit_for(
        &mut self,
        owner_token: &[u8; 16],
        generation: u64,
        expected: u64,
        effect: impl FnOnce(&Snapshot, f32, u64) -> Result<Vec<[f32; 4]>, &'static str>,
        publish: impl FnOnce(u64, &Snapshot, &[u8], &[[f32; 4]]) -> std::io::Result<()>,
    ) -> Result<u64, &'static str> {
        if let Some((expected_token, expected_generation)) = self.identity {
            if owner_token != &expected_token || generation != expected_generation {
                self.rollback();
                return Err("unavailable");
            }
        }
        if let Some(bound) = &self.bound_colour {
            if &bound.owner_token != owner_token || bound.generation != generation {
                self.rollback();
                return Err("unavailable");
            }
        }
        self.commit_with(expected, effect, publish)
    }

    /// Render and publish the candidate first. A failure leaves the old
    /// version live. The publication callback receives a completed CPU image.
    pub fn commit(
        &mut self,
        expected: u64,
        publish: impl FnOnce(u64, &Snapshot, &[u8], &[[f32; 4]]) -> std::io::Result<()>,
    ) -> Result<u64, &'static str> {
        self.commit_with(expected, |_, _, _| Err("unsupported"), publish)
    }

    pub fn commit_with(
        &mut self,
        expected: u64,
        effect: impl FnOnce(&Snapshot, f32, u64) -> Result<Vec<[f32; 4]>, &'static str>,
        publish: impl FnOnce(u64, &Snapshot, &[u8], &[[f32; 4]]) -> std::io::Result<()>,
    ) -> Result<u64, &'static str> {
        let r = (|| {
            let (candidate, snapshot, gain, version) = self.candidate(expected)?;
            let pixels = match gain {
                None => render::frame(&snapshot)?,
                Some(gain) => effect(&snapshot, gain, version)?,
            };
            publish(version, &snapshot, &graph_bytes(&candidate)?, &pixels)
                .map_err(|_| "output")?;
            self.active = candidate;
            self.version = version;
            self.presented = version;
            Ok(version)
        })();
        self.rollback();
        r
    }

    /// The staged edits applied to the committed scene and checked in full,
    /// with the gain of its one effect node if it has one.
    fn candidate(&self, expected: u64) -> Result<(Nodes, Snapshot, Option<f32>, u64), &'static str> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        if self.version != expected {
            return Err("invalid");
        }
        let mut candidate = self.active.clone();
        for (id, edit) in &self.edits {
            match edit {
                Some(n) => {
                    candidate.insert(*id, n.clone());
                }
                None => {
                    candidate.remove(id);
                }
            }
        }
        if candidate.len() > 260
            || charged(&candidate) > self.grant
        {
            return Err("capacity");
        }
        let snapshot = Snapshot::resolve(&candidate)?;
        let version = self.version.checked_add(1).ok_or("invalid")?;
        let gain = effect_gain(&candidate, &snapshot)?;
        Ok((candidate, snapshot, gain, version))
    }

    /// Make the staged edits the committed scene without drawing them. The
    /// checks are those of `commit_for`; the frame follows from `present`.
    pub fn accept_for(
        &mut self,
        owner_token: &[u8; 16],
        generation: u64,
        expected: u64,
    ) -> Result<u64, &'static str> {
        let r = (|| {
            if let Some((token, live)) = self.identity {
                if owner_token != &token || generation != live {
                    return Err("unavailable");
                }
            }
            if let Some(bound) = &self.bound_colour {
                if &bound.owner_token != owner_token || bound.generation != generation {
                    return Err("unavailable");
                }
            }
            let (candidate, _, _, version) = self.candidate(expected)?;
            self.active = candidate;
            self.version = version;
            Ok(version)
        })();
        self.rollback();
        r
    }

    /// True while an accepted version has no frame yet.
    pub fn frame_due(&self) -> bool {
        self.presented != self.version
    }
    /// How many accepted versions the published frame is behind.
    pub fn frames_behind(&self) -> u64 {
        self.version.saturating_sub(self.presented)
    }

    /// What the newest accepted version has at the point (`x`, `y`) of a
    /// picture of it `width` by `height` pixels, and that version. The
    /// nearest surface there: a cut-out one where it is there, and a
    /// blended one, unlike in [`primary_at`], wherever it is not wholly
    /// clear, for a pane is what one points at and not what is behind it.
    /// Particles are nothing.
    pub fn pick(&self, width: u32, height: u32, x: f32, y: f32) -> Result<(u64, Option<Hit>), &'static str> {
        let (snapshot, named) = Snapshot::resolve_named(&self.active)?;
        let hit = render::pick(&snapshot, [width, height], [x, y])?;
        let hit = hit.map(|(placement, distance)| {
            let small = named.surfaces.len();
            // A placement number was made from a `u32`.
            let at = placement as usize;
            match at.checked_sub(small) {
                None => named.surfaces.get(at).map(|&node| Hit { node, row: None, distance }),
                Some(at) => named.geometry.get(at).zip(snapshot.geometry.get(at)).map(|(&node, placed)| {
                    Hit { node, row: placed.batch.map(|batch| batch.row), distance }
                }),
            }
            .ok_or("invalid")
        });
        Ok((self.version, hit.transpose()?))
    }

    /// For a worker with its own renderer: the newest accepted version and
    /// its resolved scene if no frame has been made for it, and `None`
    /// otherwise. The version counts as presented from this call on, whether
    /// or not the caller manages to draw it.
    pub fn take_frame_due(&mut self) -> Result<Option<(u64, Snapshot)>, &'static str> {
        if !self.frame_due() {
            return Ok(None);
        }
        self.presented = self.version;
        if effect_gain(&self.active, &Snapshot::resolve(&self.active)?)?.is_some() {
            return Err("unsupported");
        }
        Ok(Some((self.version, Snapshot::resolve(&self.active)?)))
    }

    /// Draw and publish the newest accepted version, skipping any accepted
    /// before it. A failure gives up on this version: the scene stays
    /// accepted and the last published frame stays on show.
    pub fn present(
        &mut self,
        effect: impl FnOnce(&Snapshot, f32, u64) -> Result<Vec<[f32; 4]>, &'static str>,
        publish: impl FnOnce(u64, &Snapshot, &[u8], &[[f32; 4]]) -> std::io::Result<()>,
    ) -> Result<Option<u64>, &'static str> {
        if !self.frame_due() {
            return Ok(None);
        }
        let version = self.version;
        self.presented = version;
        let snapshot = Snapshot::resolve(&self.active)?;
        let pixels = match effect_gain(&self.active, &snapshot)? {
            None => render::frame(&snapshot)?,
            Some(gain) => effect(&snapshot, gain, version)?,
        };
        publish(version, &snapshot, &graph_bytes(&self.active)?, &pixels).map_err(|_| "output")?;
        Ok(Some(version))
    }
}

/// At most one effect node, and none beside geometry or a sun: the admitted
/// effect programs read the small-mesh layout and know no light.
fn effect_gain(nodes: &Nodes, snapshot: &Snapshot) -> Result<Option<f32>, &'static str> {
    let mut effects = nodes.values().filter_map(|node| match node {
        Node::Colour(c) => Some(c),
        _ => None,
    });
    match (effects.next(), effects.next()) {
        (None, _) => Ok(None),
        (Some(_), None) if !snapshot.geometry.is_empty() || snapshot.sun.is_some() => {
            Err("unsupported")
        }
        (Some(c), None) => Ok(Some(c.gain)),
        _ => Err("invalid"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn set<T: Serialize>(s: &mut Session, id: u32, kind: u32, v: T) -> Result<(), &'static str> {
        s.set(&SceneNodeSetPayload {
            node_id: id,
            op_id: kind,
            params: fresco_protocol::encode(&v).unwrap(),
        })
    }
    fn configured() -> Session {
        let mut s = Session::new(600).unwrap();
        set(
            &mut s,
            1,
            ATRIUM_CORE_MESH,
            MeshParams {
                positions: vec![[2., 1., 0.], [2., 0., 0.], [3., 1., 0.]],
                triangles: vec![[0, 1, 2]],
            },
        )
        .unwrap();
        set(
            &mut s,
            2,
            SURFACE,
            PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [1.; 3],
            },
        )
        .unwrap();
        set(
            &mut s,
            3,
            ENVIRONMENT,
            PhysicalEnvironmentParams { radiance: [0.5; 3] },
        )
        .unwrap();
        set(
            &mut s,
            4,
            CAMERA,
            PhysicalCameraParams {
                origin: [0., 0., 1.],
                lower_left: [0., 0., 0.],
                horizontal: [1., 0., 0.],
                vertical: [0., 1., 0.],
            },
        )
        .unwrap();
        assert_eq!(
            s.commit(0, |_, snapshot, _, pixels| {
                assert!(pixels.iter().all(|&px| px == [0.5, 0.5, 0.5, 1.]));
                let raw = fresco_protocol::encode(snapshot).unwrap();
                assert!(decode_snapshot(&raw).is_ok());
                assert!(decode_snapshot(&raw[..raw.len() - 1]).is_err());
                assert!(decode_snapshot(&[u8::MAX; 20]).is_err());
                Ok(())
            }),
            Ok(1)
        );
        s
    }
    #[test]
    fn failed_edits_preserve_versions_and_pixels() {
        let mut s = configured();
        s.clear(1).unwrap();
        assert_eq!(
            s.commit(1, |_, _, _, _| panic!("dangling mesh rendered")),
            Err("invalid")
        );
        set(
            &mut s,
            5,
            SURFACE,
            PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [1.; 3],
            },
        )
        .unwrap();
        assert_eq!(
            s.commit(1, |_, _, _, _| panic!("over-budget scene rendered")),
            Err("capacity")
        );
        assert_eq!(s.version, 1);
        assert_eq!(
            s.commit(1, |_, _, _, _| Err(std::io::Error::other("injected"))),
            Err("output")
        );
        assert_eq!(s.version, 1);
        assert_eq!(
            s.commit(1, |_, _, _, pixels| {
                assert_eq!(pixels[0], [0.5, 0.5, 0.5, 1.]);
                Ok(())
            }),
            Ok(2)
        );
    }
    #[test]
    fn invalid_instance_never_publishes_and_can_be_retried() {
        let mut session = configured();
        let mut instance = PhysicalInstanceParams {
            surface: PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [0.5; 3],
            },
            world_from_mesh: [[-2., 0., 0., 1.], [0., 3., 0., 0.], [0., 0., 1., 0.]],
        };
        // Remove the existing surface first so the replacement fits this grant.
        session.clear(2).unwrap();
        set(&mut session, 5, INSTANCE, instance.clone()).unwrap();
        session
            .commit(1, |_, s, _, _| {
                assert_eq!(s.surfaces[0].0.positions[0], [-3., 3., 0.]);
                Ok(())
            })
            .unwrap();
        for factor in [0., f32::NAN, f32::INFINITY] {
            instance.world_from_mesh[0][0] = factor;
            assert_eq!(
                set(&mut session, 5, INSTANCE, instance.clone()),
                Err("invalid")
            );
            assert_eq!(session.commit(2, |_, _, _, _| panic!()), Err("invalid"));
        }
        instance.world_from_mesh[0][0] = 1e6;
        set(&mut session, 5, INSTANCE, instance).unwrap();
        assert_eq!(session.commit(2, |_, _, _, _| panic!()), Err("invalid"));
        session
            .commit(2, |_, s, _, _| {
                assert_eq!(s.surfaces[0].0.positions[0], [-3., 3., 0.]);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn validate_staged_types_and_snapshot_lengths() {
        let mut s = configured();
        assert_eq!(
            set(
                &mut s,
                4,
                ENVIRONMENT,
                PhysicalEnvironmentParams { radiance: [0.; 3] }
            ),
            Err("invalid")
        );
        assert_eq!(s.commit(1, |_, _, _, _| panic!()), Err("invalid"));
        let clear = SceneNodeSetPayload {
            node_id: 42,
            op_id: SURFACE,
            params: vec![0; 3],
        };
        let mut wire = fresco_protocol::encode(&clear).unwrap();
        assert!(decode_set(&wire).is_ok());
        wire.pop();
        assert!(decode_set(&wire).is_err());
        assert!(decode_set(&[0xff; 10]).is_err());
    }

    fn seed_scene(session: &mut Session, radiance: [f32; 3]) {
        set(
            session,
            1,
            ATRIUM_CORE_MESH,
            MeshParams {
                positions: vec![[2., 1., 0.], [2., 0., 0.], [3., 1., 0.]],
                triangles: vec![[0, 1, 2]],
            },
        )
        .unwrap();
        set(
            session,
            2,
            SURFACE,
            PhysicalSurfaceParams {
                mesh: 1,
                reflectance: [1.; 3],
            },
        )
        .unwrap();
        set(
            session,
            3,
            ENVIRONMENT,
            PhysicalEnvironmentParams { radiance },
        )
        .unwrap();
        set(
            session,
            4,
            CAMERA,
            PhysicalCameraParams {
                origin: [0., 0., 1.],
                lower_left: [0., 0., 0.],
                horizontal: [1., 0., 0.],
                vertical: [0., 1., 0.],
            },
        )
        .unwrap();
    }

    #[test]
    fn title_boundary_rejects_collisions_unauthorized_ops_and_stale_bindings_without_scene_changes()
    {
        let public_op = AuthorizedOperation::new(
            [0x11; 32],
            "org.atrium.fresco.colour",
            COLOUR,
            1,
            OperationScope::Public,
        )
        .unwrap();
        let restricted_op = AuthorizedOperation::new(
            [0x22; 32],
            "com.vendor.preserve",
            COLOUR,
            1,
            OperationScope::VendorShared,
        )
        .unwrap();

        // (a) Public and restricted bundles claiming the same op number (0x6001)
        // must be rejected as ambiguous on one worker (no last-loaded winner).
        let owner_a = [0xa0; 16];
        let mut table_a1 = OperationTable::new(owner_a, 1).unwrap();
        table_a1.register(public_op.clone()).unwrap();
        assert_eq!(
            table_a1.register(restricted_op.clone()),
            Err(OpTableError::AmbiguousOperation {
                operation: COLOUR,
                existing_digest: [0x11; 32],
                conflicting_digest: [0x22; 32],
                existing_schema: 1,
                conflicting_schema: 1,
            })
        );
        assert_eq!(table_a1.discover(), &[public_op.clone()]);

        // A separate restricted title has its own disjoint table and binding.
        let owner_b = [0xb0; 16];
        let mut table_b1 = OperationTable::new(owner_b, 1).unwrap();
        table_b1.register(restricted_op.clone()).unwrap();
        let restricted_binding = table_b1
            .negotiate(&restricted_op.negotiate_request())
            .unwrap();
        assert_eq!(restricted_binding.scope, OperationScope::VendorShared);

        // (b) Title A with only the public grant cannot negotiate the restricted
        // artifact, and submitting a restricted binding fails without mutating scene state.
        assert_eq!(
            table_a1.negotiate(&restricted_op.negotiate_request()),
            Err(OpTableError::Unauthorized)
        );
        let public_binding_g1 = table_a1.negotiate(&public_op.negotiate_request()).unwrap();
        assert_eq!(public_binding_g1.scope, OperationScope::Public);
        assert_ne!(public_binding_g1.key, restricted_binding.key);

        let mut session_a1 = Session::new_for_connection(4096, owner_a, 1).unwrap();
        session_a1.bind_operation(public_binding_g1.clone()).unwrap();
        seed_scene(&mut session_a1, [0.75, 0.5, 0.25]);
        set(
            &mut session_a1,
            5,
            COLOUR,
            ColourParams {
                binding: public_binding_g1.key,
                gain: 0.5,
            },
        )
        .unwrap();
        let swizzle_pixel = |s: &Snapshot, gain: f32| -> [f32; 4] {
            let [r, g, b] = s.environment.radiance.map(|c| c * gain);
            [b, g, r, 1.0]
        };
        assert_eq!(
            session_a1.commit_for(
                &owner_a,
                1,
                0,
                |s, gain, _| Ok(vec![swizzle_pixel(s, gain); WIDTH * HEIGHT]),
                |v, _, _, px| {
                    assert_eq!(v, 1);
                    assert_eq!(px[0], [0.125, 0.25, 0.375, 1.0]);
                    Ok(())
                },
            ),
            Ok(1)
        );
        let used_after_v1 = session_a1.used();

        // Attempting to bind the foreign restricted handle or submit a scene edit
        // using it fails without changing version, active nodes, or active binding.
        assert_eq!(
            session_a1.bind_operation(restricted_binding.clone()),
            Err("unavailable")
        );
        assert_eq!(session_a1.active_binding(), Some(&public_binding_g1));
        set(
            &mut session_a1,
            3,
            ENVIRONMENT,
            PhysicalEnvironmentParams { radiance: [0.1; 3] },
        )
        .unwrap();
        assert_eq!(
            set(
                &mut session_a1,
                5,
                COLOUR,
                ColourParams {
                    binding: restricted_binding.key,
                    gain: 1.0,
                },
            ),
            Err("unavailable")
        );
        assert_eq!(
            session_a1.commit_for(
                &owner_a,
                1,
                1,
                |_, _, _| panic!("unauthorized op must not render"),
                |_, _, _, _| panic!("unauthorized op must not publish"),
            ),
            Err("unavailable")
        );
        assert_eq!(session_a1.version, 1);
        assert_eq!(session_a1.used(), used_after_v1);
        // Confirm committed scene still holds original radiance [0.75, 0.5, 0.25].
        assert_eq!(
            session_a1.commit_for(
                &owner_a,
                1,
                1,
                |s, gain, _| Ok(vec![swizzle_pixel(s, gain); WIDTH * HEIGHT]),
                |_, s, _, px| {
                    assert_eq!(s.environment.radiance, [0.75, 0.5, 0.25]);
                    assert_eq!(px[0], [0.125, 0.25, 0.375, 1.0]);
                    Ok(())
                },
            ),
            Ok(2)
        );

        // (c) Worker restarts on generation 2 (same owner_token): old generation-1
        // binding and old generation-1 commit are rejected without scene changes.
        let mut table_a2 = OperationTable::new(owner_a, 2).unwrap();
        table_a2.register(public_op.clone()).unwrap();
        let public_binding_g2 = table_a2.negotiate(&public_op.negotiate_request()).unwrap();
        assert_ne!(public_binding_g2.key, public_binding_g1.key);
        assert_eq!(
            table_a2.validate_binding(&owner_a, 1, COLOUR, &public_binding_g1.key),
            Err(OpTableError::StaleGeneration)
        );

        let mut session_a2 = Session::new_for_connection(4096, owner_a, 2).unwrap();
        // Stale generation-1 NegotiatedBinding refused by bind_operation.
        assert_eq!(
            session_a2.bind_operation(public_binding_g1.clone()),
            Err("unavailable")
        );
        session_a2.bind_operation(public_binding_g2.clone()).unwrap();
        seed_scene(&mut session_a2, [0.75, 0.5, 0.25]);
        // Stale generation-1 key inside ColourParams refused on set + commit.
        assert_eq!(
            set(
                &mut session_a2,
                5,
                COLOUR,
                ColourParams {
                    binding: public_binding_g1.key,
                    gain: 0.5,
                },
            ),
            Err("unavailable")
        );
        assert_eq!(
            session_a2.commit_for(
                &owner_a,
                2,
                0,
                |_, _, _| panic!("stale binding must not render"),
                |_, _, _, _| panic!("stale binding must not publish"),
            ),
            Err("unavailable")
        );
        assert_eq!(session_a2.version, 0);
        assert_eq!(session_a2.used(), 0);

        // Fresh generation-2 binding succeeds; stale generation-1 commit handle fails.
        seed_scene(&mut session_a2, [0.75, 0.5, 0.25]);
        set(
            &mut session_a2,
            5,
            COLOUR,
            ColourParams {
                binding: public_binding_g2.key,
                gain: 0.5,
            },
        )
        .unwrap();
        assert_eq!(
            session_a2.commit_for(
                &owner_a,
                1,
                0,
                |_, _, _| panic!("stale generation handle must not render"),
                |_, _, _, _| panic!("stale generation handle must not publish"),
            ),
            Err("unavailable")
        );
        assert_eq!(session_a2.version, 0);

        seed_scene(&mut session_a2, [0.75, 0.5, 0.25]);
        set(
            &mut session_a2,
            5,
            COLOUR,
            ColourParams {
                binding: public_binding_g2.key,
                gain: 0.5,
            },
        )
        .unwrap();
        assert_eq!(
            session_a2.commit_for(
                &owner_a,
                2,
                0,
                |s, gain, _| Ok(vec![swizzle_pixel(s, gain); WIDTH * HEIGHT]),
                |v, _, _, px| {
                    assert_eq!(v, 1);
                    assert_eq!(px[0], [0.125, 0.25, 0.375, 1.0]);
                    Ok(())
                },
            ),
            Ok(1)
        );
    }
}

#[cfg(test)]
mod w17_tests {
    use super::*;

    #[test]
    fn op_descriptor_mesh_span_and_charge_bounds() {
        assert!(valid_op_descriptor_bytes(1, 1, b"atrium.colour-1"));
        assert!(!valid_op_descriptor_bytes(0, 1, b"op"));
        assert!(!valid_op_descriptor_bytes(1, 0, b"op"));
        assert!(!valid_op_descriptor_bytes(1, 1, b""));
        assert!(!valid_op_descriptor_bytes(1, 1, &[b'a'; 129]));
        assert!(!valid_op_descriptor_bytes(1, 1, b"bad/op"));

        assert_eq!(checked_mesh_span_bytes(3, 1, 0), Some((36, 3)));
        assert_eq!(checked_mesh_span_bytes(2, 1, 0), None);
        assert_eq!(checked_mesh_span_bytes(MAX_VERTICES + 1, 1, 0), None);
        assert_eq!(checked_mesh_span_bytes(3, 1, MAX_TRIANGLES), None);
        assert_eq!(checked_mesh_span_bytes(3, 1, MAX_TRIANGLES + 1), None);

        assert_eq!(checked_mesh_charge(0, 0), Some(128));
        assert_eq!(checked_mesh_charge(usize::MAX, 0), None);
        assert_eq!(checked_mesh_charge(0, usize::MAX), None);
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_valid_op_descriptor_bytes_enforces_tokens_and_nonzero_ids() {
        let op: u32 = kani::any();
        let schema: u32 = kani::any();
        let buf: [u8; 8] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let name = &buf[..len];
        let ok = valid_op_descriptor_bytes(op, schema, name);
        if ok {
            assert!(op != 0 && schema != 0 && !name.is_empty());
        } else if op != 0 && schema != 0 && len == 0 {
            assert!(!ok);
        }
    }

    #[kani::proof]
    fn prove_checked_mesh_span_bytes_enforces_vertex_and_triangle_caps() {
        let verts: usize = kani::any();
        let faces: usize = kani::any();
        let used: usize = kani::any();
        match checked_mesh_span_bytes(verts, faces, used) {
            Some((vb, fb)) => {
                assert!(verts >= 3 && verts <= MAX_VERTICES);
                assert!(used < MAX_TRIANGLES);
                assert!(faces >= 1 && used + faces <= MAX_TRIANGLES);
                assert_eq!(vb, verts * 12);
                assert_eq!(fb, faces * 3);
            }
            None => {
                assert!(
                    verts < 3
                        || verts > MAX_VERTICES
                        || used >= MAX_TRIANGLES
                        || faces == 0
                        || faces > MAX_TRIANGLES - used
                );
            }
        }
    }

    #[kani::proof]
    fn prove_checked_mesh_charge_no_wraparound() {
        let p: usize = kani::any();
        let t: usize = kani::any();
        if let Some(c) = checked_mesh_charge(p, t) {
            assert!(c >= 128);
            assert!(p <= (usize::MAX - 128) / 12);
            assert!(t <= (usize::MAX - 128) / 3);
        }
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::*;

    fn set<T: Serialize>(s: &mut Session, id: u32, kind: u32, v: T) -> Result<(), &'static str> {
        s.set(&SceneNodeSetPayload {
            node_id: id,
            op_id: kind,
            params: fresco_protocol::encode(&v).unwrap(),
        })
    }
    fn data(s: &mut Session, id: u32, stream: u8, bytes: &[u8]) -> Result<(), &'static str> {
        for chunk in bytes.chunks(4080) {
            let mut payload = id.to_le_bytes().to_vec();
            payload.push(stream);
            payload.extend_from_slice(chunk);
            s.data(&payload)?;
        }
        Ok(())
    }
    fn le(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn indices(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn view(s: &mut Session) {
        set(s, 900, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [1.; 3] }).unwrap();
        set(
            s,
            901,
            CAMERA,
            PhysicalCameraParams {
                origin: [0., 0., 2.],
                lower_left: [-1., -1., 1.],
                horizontal: [2., 0., 0.],
                vertical: [0., 2., 0.],
            },
        )
        .unwrap();
    }
    const QUAD: [f32; 12] = [-2., -2., 0., 0., -2., 0., 0., 2., 0., -2., 2., 0.];

    fn commit_pixels(s: &mut Session, expected: u64) -> Result<Vec<[f32; 4]>, &'static str> {
        let mut out = Vec::new();
        s.commit(expected, |_, _, _, pixels| {
            out = pixels.to_vec();
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn a_geometry_draws_the_same_pixels_as_the_small_mesh_it_copies() {
        let mut small = Session::new(4096).unwrap();
        set(
            &mut small,
            1,
            ATRIUM_CORE_MESH,
            MeshParams {
                positions: QUAD.chunks(3).map(|c| [c[0], c[1], c[2]]).collect(),
                triangles: vec![[0, 1, 2], [0, 2, 3]],
            },
        )
        .unwrap();
        let surface = PhysicalSurfaceParams { mesh: 1, reflectance: [0.4, 0.5, 0.6] };
        set(&mut small, 2, SURFACE, surface.clone()).unwrap();
        view(&mut small);
        let expected = commit_pixels(&mut small, 0).unwrap();
        assert!(expected.iter().any(|px| px[0] != 1.0));

        let mut wide = Session::new(4096).unwrap();
        let declared = GeometryParams { vertices: 4, triangles: 2, streams: HAS_NORMALS | HAS_UVS };
        set(&mut wide, 1, GEOMETRY, declared).unwrap();
        data(&mut wide, 1, STREAM_POSITIONS, &le(&QUAD)).unwrap();
        data(&mut wide, 1, STREAM_TRIANGLES, &indices(&[0, 1, 2, 0, 2, 3])).unwrap();
        data(&mut wide, 1, STREAM_NORMALS, &le(&[0., 0., 1.].repeat(4))).unwrap();
        data(&mut wide, 1, STREAM_UVS, &le(&[0., 0., 1., 0., 1., 1., 0., 1.])).unwrap();
        set(&mut wide, 2, SURFACE, surface).unwrap();
        view(&mut wide);
        assert_eq!(commit_pixels(&mut wide, 0).unwrap(), expected);
    }

    #[test]
    fn a_hundred_thousand_triangle_geometry_loads_in_records_and_renders() {
        // A 256 x 256 grid of quads facing the camera: 131,072 triangles and
        // more vertices than a 16-bit index reaches.
        let n = 256u32;
        let mut positions = Vec::new();
        for y in 0..=n {
            for x in 0..=n {
                positions.extend([x as f32 * 4.0 / n as f32 - 2.0, y as f32 * 4.0 / n as f32 - 2.0, 0.0]);
            }
        }
        let mut tris = Vec::new();
        for y in 0..n {
            for x in 0..n {
                let a = y * (n + 1) + x;
                tris.extend([a, a + 1, a + n + 2, a, a + n + 2, a + n + 1]);
            }
        }
        let declared = GeometryParams { vertices: (n + 1) * (n + 1), triangles: n * n * 2, streams: 0 };
        assert!(declared.triangles > 100_000 && declared.vertices > 65_536);

        // The old ceiling of 64 KiB refuses it and leaves the session usable.
        let mut tight = Session::new(65_536).unwrap();
        view(&mut tight);
        assert_eq!(commit_pixels(&mut tight, 0).unwrap().len(), WIDTH * HEIGHT);
        assert_eq!(set(&mut tight, 1, GEOMETRY, declared.clone()), Err("capacity"));
        assert_eq!(tight.commit(1, |_, _, _, _| panic!("over-grant scene rendered")), Err("capacity"));
        assert_eq!(tight.version, 1);
        assert_eq!(commit_pixels(&mut tight, 1).unwrap().len(), WIDTH * HEIGHT);

        let mut s = Session::new(4 << 20).unwrap();
        set(&mut s, 1, GEOMETRY, declared).unwrap();
        data(&mut s, 1, STREAM_POSITIONS, &le(&positions)).unwrap();
        data(&mut s, 1, STREAM_TRIANGLES, &indices(&tris)).unwrap();
        set(&mut s, 2, SURFACE, PhysicalSurfaceParams { mesh: 1, reflectance: [0.5; 3] }).unwrap();
        view(&mut s);
        let mut graph_len = 0;
        s.commit(0, |_, snapshot, graph, pixels| {
            graph_len = graph.len();
            assert_eq!(snapshot.geometry.len(), 1);
            // The grid fills the view, so no pixel shows the bare environment.
            assert!(pixels.iter().all(|px| px[0] < 1.0 && px[0] > 0.0), "{:?}", pixels[0]);
            Ok(())
        })
        .unwrap();
        assert!(graph_len > positions.len() * 4 + tris.len() * 4);
        assert!(s.used() > 2_000_000 && s.used() <= 4 << 20);

        // A camera edit sends no geometry and keeps the committed mesh.
        view(&mut s);
        assert_eq!(s.commit(1, |_, snapshot, _, _| {
            assert_eq!(snapshot.geometry[0].geometry.triangles.len(), 131_072);
            Ok(())
        }), Ok(2));
    }

    #[test]
    fn incomplete_out_of_range_and_late_data_never_publish() {
        let declared = GeometryParams { vertices: 4, triangles: 2, streams: 0 };
        let fresh = || {
            let mut s = Session::new(4096).unwrap();
            view(&mut s);
            s.commit(0, |_, _, _, _| Ok(())).unwrap();
            set(&mut s, 1, GEOMETRY, declared.clone()).unwrap();
            s
        };
        let refused = |s: &mut Session, reason| {
            assert_eq!(s.commit(1, |_, _, _, _| panic!("bad geometry rendered")), Err(reason));
            assert_eq!(s.version, 1);
        };

        let mut s = fresh();
        data(&mut s, 1, STREAM_POSITIONS, &le(&QUAD)).unwrap();
        refused(&mut s, "invalid"); // no triangles arrived

        let mut s = fresh();
        assert_eq!(data(&mut s, 1, STREAM_TRIANGLES, &indices(&[0, 1, 4])), Err("invalid"));
        refused(&mut s, "invalid");

        let mut s = fresh();
        assert_eq!(data(&mut s, 1, STREAM_POSITIONS, &le(&[f32::NAN, 0., 0.])), Err("invalid"));
        refused(&mut s, "invalid");

        let mut s = fresh();
        assert_eq!(data(&mut s, 1, STREAM_POSITIONS, &le(&QUAD.repeat(2))), Err("capacity"));
        refused(&mut s, "capacity");

        let mut s = fresh();
        assert_eq!(data(&mut s, 1, STREAM_NORMALS, &le(&[0., 0., 1.])), Err("invalid")); // not declared
        refused(&mut s, "invalid");

        let mut s = fresh();
        assert_eq!(data(&mut s, 1, STREAM_POSITIONS, &[0; 7]), Err("invalid")); // partial element
        refused(&mut s, "invalid");

        for bad in [
            GeometryParams { vertices: 2, triangles: 1, streams: 0 },
            GeometryParams { vertices: 3, triangles: 0, streams: 0 },
            GeometryParams { vertices: 3, triangles: MAX_GEOMETRY_TRIANGLES + 1, streams: 0 },
            GeometryParams { vertices: 3, triangles: 1, streams: 8 },
        ] {
            let mut s = Session::new(MAX_SCENE_BYTES).unwrap();
            assert_eq!(set(&mut s, 1, GEOMETRY, bad), Err("invalid"));
        }

        // Committed geometry takes no more data, and a later commit still works.
        let mut s = fresh();
        data(&mut s, 1, STREAM_POSITIONS, &le(&QUAD)).unwrap();
        data(&mut s, 1, STREAM_TRIANGLES, &indices(&[0, 1, 2, 0, 2, 3])).unwrap();
        set(&mut s, 2, SURFACE, PhysicalSurfaceParams { mesh: 1, reflectance: [0.5; 3] }).unwrap();
        assert_eq!(s.commit(1, |_, _, _, _| Ok(())), Ok(2));
        assert_eq!(data(&mut s, 1, STREAM_POSITIONS, &le(&QUAD)), Err("invalid"));
        assert_eq!(s.commit(2, |_, _, _, _| panic!("late data rendered")), Err("invalid"));
        assert_eq!(s.commit(2, |_, _, _, _| Ok(())), Ok(3));
    }

    #[test]
    fn accept_publishes_nothing_and_present_draws_only_the_newest_version() {
        let mut s = Session::new(4096).unwrap();
        let token = [7; 16];
        view(&mut s);
        assert_eq!(s.accept_for(&token, 1, 0), Ok(1));
        assert!(s.frame_due());
        set(&mut s, 900, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [0.25; 3] }).unwrap();
        assert_eq!(s.accept_for(&token, 1, 1), Ok(2));
        assert_eq!(s.frames_behind(), 2);

        let mut shown = Vec::new();
        let drawn = s.present(|_, _, _| Err("unsupported"), |v, snapshot, _, px| {
            shown.push((v, snapshot.environment.radiance[0], px[0][0]));
            Ok(())
        });
        assert_eq!(drawn, Ok(Some(2)));
        assert_eq!(shown, [(2, 0.25, 0.25)]);
        assert!(!s.frame_due());
        assert_eq!(s.present(|_, _, _| panic!("drawn twice"), |_, _, _, _| panic!("shown twice")), Ok(None));

        // A refused accept changes nothing and leaves nothing to draw.
        set(&mut s, 900, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [f32::NAN; 3] }).ok();
        assert!(s.accept_for(&token, 1, 2).is_err());
        assert_eq!(s.accept_for(&token, 1, 7), Err("invalid"));
        assert_eq!((s.version, s.frame_due()), (2, false));

        // A waiting commit after an accept leaves no frame owed.
        view(&mut s);
        assert_eq!(s.accept_for(&token, 1, 2), Ok(3));
        view(&mut s);
        assert_eq!(s.commit(3, |_, _, _, _| Ok(())), Ok(4));
        assert!(!s.frame_due());
    }

    struct Store(std::path::PathBuf);
    impl Store {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("fresco-3d-assets-{}-{tag}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn name(hash: &[u8; 32]) -> String {
            hash.iter().map(|b| format!("{b:02x}")).collect()
        }
        /// Store `bytes` under their own hash and return it.
        fn put(&self, bytes: &[u8]) -> [u8; 32] {
            let hash = aqueduct::cas::hash(bytes);
            std::fs::write(self.0.join(Self::name(&hash)), bytes).unwrap();
            hash
        }
        fn open(&self) -> Assets {
            Assets::new(std::fs::File::open(&self.0).unwrap().into())
        }
    }
    impl Drop for Store {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn quad_positions() -> Vec<[f32; 3]> {
        QUAD.chunks(3).map(|c| [c[0], c[1], c[2]]).collect()
    }

    #[test]
    fn a_geometry_named_by_hash_draws_like_the_same_mesh_sent_in_records() {
        let store = Store::new("draw");
        let normals = [[0., 0., 1.]; 4];
        let cooked =
            cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], Some(&normals), None).unwrap();
        let hash = store.put(&cooked);
        let surface = PhysicalSurfaceParams { mesh: 1, reflectance: [0.4, 0.5, 0.6] };

        let mut sent = Session::new(4096).unwrap();
        let declared = GeometryParams { vertices: 4, triangles: 2, streams: HAS_NORMALS };
        set(&mut sent, 1, GEOMETRY, declared).unwrap();
        data(&mut sent, 1, STREAM_POSITIONS, &le(&QUAD)).unwrap();
        data(&mut sent, 1, STREAM_TRIANGLES, &indices(&[0, 1, 2, 0, 2, 3])).unwrap();
        data(&mut sent, 1, STREAM_NORMALS, &le(&[0., 0., 1.].repeat(4))).unwrap();
        set(&mut sent, 2, SURFACE, surface.clone()).unwrap();
        view(&mut sent);
        let expected = commit_pixels(&mut sent, 0).unwrap();

        let mut s = Session::new(4096).unwrap();
        s.set_assets(store.open());
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash }).unwrap();
        // A second node naming the same bytes holds the same copy.
        set(&mut s, 5, GEOMETRY_ASSET, GeometryAssetParams { hash }).unwrap();
        set(&mut s, 2, SURFACE, surface).unwrap();
        view(&mut s);
        let mut graph_len = 0;
        s.commit(0, |_, snapshot, graph, pixels| {
            assert_eq!(pixels, expected.as_slice());
            assert_eq!(snapshot.geometry[0].geometry.asset, Some(hash));
            graph_len = graph.len();
            Ok(())
        })
        .unwrap();
        // The capture names the asset; it does not carry its bytes again.
        assert!(graph_len < 400, "{graph_len}");
        let held: Vec<_> = s
            .active
            .values()
            .filter_map(|n| match n {
                Node::Geometry(g) => Some(g.clone()),
                _ => None,
            })
            .collect();
        assert!(Arc::ptr_eq(&held[0], &held[1]));
        // Data records cannot extend what the store supplied.
        set(&mut s, 9, GEOMETRY_ASSET, GeometryAssetParams { hash }).unwrap();
        assert_eq!(data(&mut s, 9, STREAM_POSITIONS, &le(&QUAD)), Err("invalid"));
    }

    #[test]
    fn a_bad_missing_or_oversized_asset_is_refused_and_the_old_frame_stays() {
        let store = Store::new("refuse");
        let good = cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, None).unwrap();
        let good_hash = store.put(&good);

        // Bytes that do not match the name they are stored under.
        let lying = [0x5a; 32];
        std::fs::write(store.0.join(Store::name(&lying)), &good).unwrap();
        // A name that leads out of the store.
        let linked = [0x6b; 32];
        std::os::unix::fs::symlink(
            store.0.join(Store::name(&good_hash)),
            store.0.join(Store::name(&linked)),
        )
        .unwrap();
        // Honest hashes over malformed content.
        let mut short = good.clone();
        short.pop();
        let mut long = good.clone();
        long.push(0);
        let mut magic = good.clone();
        magic[0] ^= 1;
        let mut index = good.clone();
        let at = COOKED_GEOMETRY_HEADER + 4 * 12;
        index[at..at + 4].copy_from_slice(&4u32.to_le_bytes());
        let mut streams = good.clone();
        streams[20] = HAS_UVS; // declares UVs the file does not hold
        let malformed: Vec<[u8; 32]> =
            [&short, &long, &magic, &index, &streams, &good[..10].to_vec()].map(|b| store.put(b)).to_vec();
        // 60,000 triangles need more than a 64 KiB grant.
        let grid: Vec<[u32; 3]> = (0..60_000).map(|_| [0, 1, 2]).collect();
        let big = store.put(&cook_geometry(&quad_positions(), &grid, None, None).unwrap());

        let fresh = |with_store: bool| {
            let mut s = Session::new(65_536).unwrap();
            if with_store {
                s.set_assets(store.open());
            }
            view(&mut s);
            s.commit(0, |_, _, _, _| Ok(())).unwrap();
            s
        };
        let refused = |mut s: Session, hash: [u8; 32], reason: &str| {
            assert_eq!(set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash }), Err(reason));
            set(&mut s, 2, SURFACE, PhysicalSurfaceParams { mesh: 1, reflectance: [0.5; 3] }).ok();
            assert_eq!(s.commit(1, |_, _, _, _| panic!("refused asset drawn")), Err(reason));
            assert_eq!(s.version, 1);
            // The connection carries on with the scene it had.
            view(&mut s);
            assert_eq!(s.commit(1, |_, snapshot, _, _| {
                assert!(snapshot.geometry.is_empty());
                Ok(())
            }), Ok(2));
        };
        refused(fresh(false), good_hash, "unavailable");
        refused(fresh(true), [0x11; 32], "unavailable");
        refused(fresh(true), linked, "unavailable");
        refused(fresh(true), lying, "invalid");
        for hash in malformed {
            refused(fresh(true), hash, "invalid");
        }
        refused(fresh(true), big, "capacity");

        // The positive control: the same store serves the good one.
        let mut s = fresh(true);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: good_hash }).unwrap();
        set(&mut s, 2, SURFACE, PhysicalSurfaceParams { mesh: 1, reflectance: [0.5; 3] }).unwrap();
        assert_eq!(s.commit(1, |_, snapshot, _, _| {
            assert_eq!(snapshot.geometry.len(), 1);
            Ok(())
        }), Ok(2));
    }

    #[test]
    fn a_scene_takes_lights_within_their_limits_and_holds_a_spots_direction_at_length_one() {
        let mut s = Session::new(1 << 17).unwrap();
        view(&mut s);
        let point = LightParams { position: [1., 2., 3.], power: [10., 20., 30.], range: 5., spot: 0, direction: [0.; 3], cone: [0.; 2], shadow: 0 };
        let spot = LightParams { spot: 1, direction: [0., -3., 4.], cone: [0.2, 0.5], ..point.clone() };
        // Lights are held in the order of their nodes.
        set(&mut s, 61, LIGHT, spot.clone()).unwrap();
        set(&mut s, 60, LIGHT, point.clone()).unwrap();
        s.commit(0, |_, snapshot, _, _| {
            assert_eq!(snapshot.lights.len(), 2);
            assert_eq!(snapshot.lights[0], point);
            assert_eq!(snapshot.lights[1], LightParams { direction: [0., -0.6, 0.8], ..spot.clone() });
            Ok(())
        })
        .unwrap();
        let quarter = std::f32::consts::FRAC_PI_2;
        for bad in [
            LightParams { position: [2e6, 0., 0.], ..point.clone() },
            LightParams { position: [f32::NAN, 0., 0.], ..point.clone() },
            LightParams { power: [-1., 0., 0.], ..point.clone() },
            LightParams { power: [f32::INFINITY; 3], ..point.clone() },
            LightParams { power: [2e9, 0., 0.], ..point.clone() },
            LightParams { range: 0., ..point.clone() },
            LightParams { range: f32::NAN, ..point.clone() },
            LightParams { range: 2e4, ..point.clone() },
            LightParams { spot: 2, ..point.clone() },
            // A point light says nothing of a direction or a cone.
            LightParams { direction: [0., 0., 1.], ..point.clone() },
            LightParams { cone: [0., 0.3], ..point.clone() },
            LightParams { direction: [0.; 3], ..spot.clone() },
            LightParams { direction: [0., 0., 1e4], ..spot.clone() },
            LightParams { direction: [f32::NAN, 0., 1.], ..spot.clone() },
            LightParams { cone: [0.6, 0.5], ..spot.clone() },
            LightParams { cone: [0., 0.], ..spot.clone() },
            LightParams { cone: [-0.1, 0.5], ..spot.clone() },
            LightParams { cone: [0.2, quarter + 0.01], ..spot.clone() },
            LightParams { cone: [f32::NAN, 0.5], ..spot.clone() },
            LightParams { cone: [0.2, f32::NAN], ..spot.clone() },
            // Only a spot casts shadows, and one no wider than its map.
            LightParams { shadow: 1, ..point.clone() },
            LightParams { shadow: 2, ..spot.clone() },
            LightParams { shadow: 1, cone: [0.2, MAX_SHADOW_CONE + 0.01], ..spot.clone() },
        ] {
            assert_eq!(set(&mut s, 62, LIGHT, bad.clone()), Err("invalid"), "{bad:?}");
            assert_eq!(s.commit(1, |_, _, _, _| panic!("a bad light drawn")), Err("invalid"));
        }
        // The widest cone is a quarter turn; and a scene holds so many
        // lights and no more.
        set(&mut s, 62, LIGHT, LightParams { cone: [quarter, quarter], ..spot.clone() }).unwrap();
        for id in 63..60 + MAX_LIGHTS as u32 {
            set(&mut s, id, LIGHT, point.clone()).unwrap();
        }
        assert_eq!(s.commit(1, |_, snapshot, _, _| {
            assert_eq!(snapshot.lights.len(), MAX_LIGHTS);
            Ok(())
        }), Ok(2));
        set(&mut s, 60 + MAX_LIGHTS as u32, LIGHT, point).unwrap();
        assert_eq!(s.commit(2, |_, _, _, _| panic!("too many lights drawn")), Err("capacity"));
    }

    #[test]
    fn a_scene_takes_four_spots_that_cast_shadows_and_no_fifth() {
        let mut s = Session::new(1 << 14).unwrap();
        view(&mut s);
        let spot = LightParams {
            position: [1., 2., 3.],
            power: [10., 20., 30.],
            range: 5.,
            spot: 1,
            direction: [0., -1., 0.],
            cone: [0.2, MAX_SHADOW_CONE],
            shadow: 1,
        };
        for id in 0..MAX_SHADOWED as u32 {
            set(&mut s, 60 + id, LIGHT, spot.clone()).unwrap();
        }
        // Spots that cast none are not counted.
        set(&mut s, 70, LIGHT, LightParams { shadow: 0, ..spot.clone() }).unwrap();
        assert_eq!(
            s.commit(0, |_, snapshot, _, _| {
                assert_eq!(snapshot.lights.iter().filter(|light| light.shadow == 1).count(), MAX_SHADOWED);
                assert_eq!(snapshot.lights.len(), MAX_SHADOWED + 1);
                Ok(())
            }),
            Ok(1)
        );
        set(&mut s, 71, LIGHT, spot).unwrap();
        assert_eq!(s.commit(1, |_, _, _, _| panic!("a fifth shadow drawn")), Err("capacity"));
    }

    #[test]
    fn a_scene_takes_one_valid_sun_and_holds_its_direction_at_length_one() {
        let mut s = Session::new(4096).unwrap();
        view(&mut s);
        let sun = SunParams { direction: [0., 3., 4.], irradiance: [1., 2., 3.] };
        set(&mut s, 50, SUN, sun.clone()).unwrap();
        let mut graph = Vec::new();
        s.commit(0, |_, snapshot, bytes, _| {
            let held = snapshot.sun.as_ref().unwrap();
            assert_eq!(held.direction, [0., 0.6, 0.8]);
            assert_eq!(held.irradiance, [1., 2., 3.]);
            graph = bytes.to_vec();
            Ok(())
        })
        .unwrap();
        // The capture carries the record as it was sent.
        let sent = fresco_protocol::encode(&sun).unwrap();
        assert!(graph.windows(sent.len()).any(|w| w == sent));

        for bad in [
            SunParams { direction: [0.; 3], irradiance: [1.; 3] },
            SunParams { direction: [f32::NAN, 0., 1.], irradiance: [1.; 3] },
            SunParams { direction: [0., 0., 1e4], irradiance: [1.; 3] },
            SunParams { direction: [0., 0., 1.], irradiance: [-1., 0., 0.] },
            SunParams { direction: [0., 0., 1.], irradiance: [f32::INFINITY; 3] },
        ] {
            assert_eq!(set(&mut s, 50, SUN, bad), Err("invalid"));
            assert_eq!(s.commit(1, |_, _, _, _| panic!("bad sun drawn")), Err("invalid"));
        }
        // A second sun fails the commit and leaves the first.
        set(&mut s, 51, SUN, sun).unwrap();
        assert_eq!(s.commit(1, |_, _, _, _| panic!("two suns drawn")), Err("invalid"));
        s.clear(50).unwrap();
        assert_eq!(s.commit(1, |_, snapshot, _, _| {
            assert!(snapshot.sun.is_none());
            Ok(())
        }), Ok(2));
    }

    #[test]
    fn an_emitter_is_taken_charged_for_its_ceiling_and_moved_by_setting_it_again() {
        let fountain = |age: f32, ceiling: u32| EmitterParams {
            origin: [0., 1., 0.],
            age,
            rate: 10.0,
            lifetime: 2.0,
            direction: [0., 1., 0.],
            spread: 0.3,
            speed: [1.0, 2.0],
            gravity: [0., -9.8, 0.],
            size: [0.1, 0.3],
            colour: [[1.0, 0.8, 0.2, 1.0], [1.0, 0.1, 0.0, 0.0]],
            texture: 0,
            blend: BLEND_ADD,
            soft: true,
            seed: 3,
            ceiling,
        };
        let mut s = Session::new(1 << 20).unwrap();
        view(&mut s);
        let version = s.commit(0, |_, _, _, _| Ok(())).unwrap();
        let before = s.used();
        set(&mut s, 60, EMITTER, fountain(0.55, 20)).unwrap();
        let mut graph = Vec::new();
        let version = s
            .commit(version, |_, snapshot, bytes, _| {
                assert_eq!(snapshot.emitters.len(), 1);
                assert_eq!(snapshot.emitters[0].node, 60);
                // Born at 0, 0.1 .. 0.5.
                assert_eq!(snapshot.emitters[0].params.live().len(), 6);
                graph = bytes.to_vec();
                Ok(())
            })
            .unwrap();
        // Charged for every particle it may have, whatever its age.
        assert_eq!(s.used() - before, 128 + 20 * BATCH_ROW_BYTES);
        let sent = fresco_protocol::encode(&fountain(0.55, 20)).unwrap();
        assert!(graph.windows(sent.len()).any(|w| w == sent), "the capture carries the record as sent");
        // Set again, later: the same node, the same charge, more particles.
        set(&mut s, 60, EMITTER, fountain(5.0, 20)).unwrap();
        let version = s
            .commit(version, |_, snapshot, _, _| {
                assert_eq!(snapshot.emitters[0].params.live().len(), 20);
                Ok(())
            })
            .unwrap();
        assert_eq!(s.used() - before, 128 + 20 * BATCH_ROW_BYTES);

        // Refused: a ceiling too small for the rate, a number out of
        // range, a texture that is not one, and more than a scene may hold.
        assert_eq!(set(&mut s, 61, EMITTER, fountain(0.0, 19)), Err("invalid"));
        s.rollback();
        assert_eq!(set(&mut s, 61, EMITTER, EmitterParams { rate: f32::NAN, ..fountain(0.0, 20) }), Err("invalid"));
        s.rollback();
        set(&mut s, 61, EMITTER, EmitterParams { texture: 60, ..fountain(0.0, 20) }).unwrap();
        assert_eq!(s.commit(version, |_, _, _, _| panic!("an emitter drawn with no texture")), Err("invalid"));
        s.rollback();
        let mut big = Session::new(MAX_SCENE_BYTES).unwrap();
        view(&mut big);
        for id in 0..=MAX_SCENE_PARTICLES / MAX_EMITTER_PARTICLES {
            set(&mut big, 100 + id, EMITTER, fountain(0.0, MAX_EMITTER_PARTICLES)).unwrap();
        }
        assert_eq!(big.commit(0, |_, _, _, _| panic!("too many particles drawn")), Err("capacity"));
        // Without one of them the rest fit. Everything staged was rolled
        // back, so it is set again.
        big.rollback();
        view(&mut big);
        for id in 1..=MAX_SCENE_PARTICLES / MAX_EMITTER_PARTICLES {
            set(&mut big, 100 + id, EMITTER, fountain(0.0, MAX_EMITTER_PARTICLES)).unwrap();
        }
        assert!(big.commit(0, |_, snapshot, _, _| {
            assert_eq!(snapshot.emitters.len(), 16);
            Ok(())
        }).is_ok());
    }

    #[test]
    fn a_texture_samples_by_the_published_rule() {
        // Two texels: black on the left, white on the right.
        let t = Texture {
            width: 2,
            height: 1,
            rgba: vec![0, 0, 0, 255, 255, 255, 255, 255],
            asset: [0; 32],
        };
        assert_eq!(t.sample([0.25, 0.5]), [0.; 3]); // a texel centre
        assert_eq!(t.sample([0.75, 0.5]), [1.; 3]);
        assert_eq!(t.sample([0.5, 0.5]), [0.5; 3]); // halfway, in linear light
        assert_eq!(t.sample([0.0, 0.5]), [0.5; 3]); // the edge blends with the repeat
        assert_eq!(t.sample([1.25, -3.5]), [0.; 3]); // and the image repeats
        assert_eq!(t.sample([f32::NAN, 0.]), [0.; 3]);
        // sRGB 188 is half of full linear light, to within a byte's step.
        assert!((srgb_to_linear(188) - 0.5).abs() < 0.01);
        assert_eq!((srgb_to_linear(0), srgb_to_linear(255)), (0., 1.));
    }

    #[test]
    fn a_batch_is_its_rows_as_placements_and_takes_new_rows_only_at_a_commit() {
        let store = Store::new("batch");
        let quad = store.put(&cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, None).unwrap());
        // Row `i`: the quad at a tenth of its size, `i` to the right, tinted.
        let row = |i: u32, tint: [u8; 4]| BatchRow {
            world_from_mesh: [[0.1, 0., 0., i as f32], [0., 0.1, 0., 0.], [0., 0., 0.1, 0.]],
            tint,
        };
        let wire = |rows: &[BatchRow]| rows.iter().flat_map(BatchRow::to_wire).collect::<Vec<u8>>();
        let send = |s: &mut Session, id: u32, bytes: &[u8]| {
            let mut payload = id.to_le_bytes().to_vec();
            payload.push(STREAM_ROWS);
            payload.extend_from_slice(bytes);
            s.data(&payload)
        };
        let write = |s: &mut Session, id: u32, first: u32, bytes: &[u8]| {
            let mut payload = [id.to_le_bytes(), first.to_le_bytes()].concat();
            payload.extend_from_slice(bytes);
            s.rows(&payload)
        };
        let rows: Vec<BatchRow> = (0..100).map(|i| row(i, [255, (i * 2) as u8, 0, 255])).collect();

        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
        set(&mut s, 4, BATCH, BatchParams { geometry: 1, material: 3, rows: 100 }).unwrap();
        // In two records, as a long batch arrives.
        send(&mut s, 4, &wire(&rows[..60])).unwrap();
        send(&mut s, 4, &wire(&rows[60..])).unwrap();
        s.commit(0, |_, snapshot, graph, _| {
            assert_eq!(snapshot.geometry.len(), 100);
            for (i, placed) in (0u32..).zip(&snapshot.geometry) {
                let tint = [255, (i * 2) as u8, 0, 255];
                assert_eq!(placed.batch, Some(InBatch { node: 4, row: i, base: [0.5; 3], tint }));
                assert_eq!(placed.world_from_mesh, Some(rows[i as usize].world_from_mesh));
                let green = 0.5 * (f32::from((i * 2) as u8) / 255.0);
                assert_eq!(placed.surface.reflectance, [0.5, green, 0.]);
            }
            // The capture carries the declaration and every row.
            assert!(graph.len() > 100 * BATCH_ROW_BYTES, "{}", graph.len());
            Ok(())
        })
        .unwrap();

        // Rows written to the committed batch show only after a commit.
        let moved = row(7, [0, 0, 255, 255]);
        write(&mut s, 4, 40, &wire(&[moved, moved])).unwrap();
        s.commit(1, |_, snapshot, _, _| {
            assert_eq!(snapshot.geometry.len(), 100);
            for i in [40, 41] {
                assert_eq!(snapshot.geometry[i].world_from_mesh, Some(moved.world_from_mesh));
                assert_eq!(snapshot.geometry[i].surface.reflectance, [0., 0., 0.5]);
            }
            assert_eq!(snapshot.geometry[39].world_from_mesh, Some(rows[39].world_from_mesh));
            assert_eq!(snapshot.geometry[42].world_from_mesh, Some(rows[42].world_from_mesh));
            Ok(())
        })
        .unwrap();

        // Each of these fails its commit and leaves version 2 on show.
        let refuse = |s: &mut Session, reason: &str| {
            assert_eq!(s.commit(2, |_, _, _, _| panic!("bad batch drawn")), Err(reason));
            assert_eq!(s.version, 2);
        };
        // Rows past the end, a row range that wraps, half a row, no rows.
        assert_eq!(write(&mut s, 4, 99, &wire(&[moved, moved])), Err("invalid"));
        refuse(&mut s, "invalid");
        assert_eq!(write(&mut s, 4, u32::MAX, &wire(&[moved, moved])), Err("invalid"));
        refuse(&mut s, "invalid");
        assert_eq!(write(&mut s, 4, 0, &wire(&[moved])[..51]), Err("invalid"));
        refuse(&mut s, "invalid");
        assert_eq!(write(&mut s, 4, 0, &[]), Err("invalid"));
        refuse(&mut s, "invalid");
        // Rows for a node that is not a batch, or is not there.
        assert_eq!(write(&mut s, 3, 0, &wire(&[moved])), Err("invalid"));
        refuse(&mut s, "invalid");
        assert_eq!(write(&mut s, 77, 0, &wire(&[moved])), Err("invalid"));
        refuse(&mut s, "invalid");
        // A row that is not a number, one flattened to nothing, one a
        // million and one metres away.
        let mut bad = moved;
        bad.world_from_mesh[1][3] = f32::NAN;
        assert_eq!(write(&mut s, 4, 0, &wire(&[bad])), Err("invalid"));
        refuse(&mut s, "invalid");
        bad.world_from_mesh = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 0., 0.]];
        assert_eq!(write(&mut s, 4, 0, &wire(&[bad])), Err("invalid"));
        refuse(&mut s, "invalid");
        bad.world_from_mesh = [[1., 0., 0., 1.000_001e6], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        assert_eq!(write(&mut s, 4, 0, &wire(&[bad])), Err("invalid"));
        refuse(&mut s, "invalid");
        // A batch declared with no rows, with too many, or committed short.
        assert_eq!(set(&mut s, 5, BATCH, BatchParams { geometry: 1, material: 3, rows: 0 }), Err("invalid"));
        refuse(&mut s, "invalid");
        assert_eq!(
            set(&mut s, 5, BATCH, BatchParams { geometry: 1, material: 3, rows: MAX_BATCH_ROWS + 1 }),
            Err("invalid")
        );
        refuse(&mut s, "invalid");
        set(&mut s, 5, BATCH, BatchParams { geometry: 1, material: 3, rows: 3 }).unwrap();
        send(&mut s, 5, &wire(&rows[..2])).unwrap();
        refuse(&mut s, "invalid");
        // More rows than declared; rows on another stream.
        set(&mut s, 5, BATCH, BatchParams { geometry: 1, material: 3, rows: 3 }).unwrap();
        assert_eq!(send(&mut s, 5, &wire(&rows[..4])), Err("invalid"));
        refuse(&mut s, "invalid");
        set(&mut s, 5, BATCH, BatchParams { geometry: 1, material: 3, rows: 1 }).unwrap();
        let mut payload = 5u32.to_le_bytes().to_vec();
        payload.push(1);
        payload.extend_from_slice(&wire(&rows[..1]));
        assert_eq!(s.data(&payload), Err("invalid"));
        refuse(&mut s, "invalid");
        // A batch naming a geometry that is not there.
        set(&mut s, 5, BATCH, BatchParams { geometry: 99, material: 3, rows: 1 }).unwrap();
        send(&mut s, 5, &wire(&rows[..1])).unwrap();
        refuse(&mut s, "invalid");
        // More rows than the grant holds: charged when declared.
        assert_eq!(set(&mut s, 5, BATCH, BatchParams { geometry: 1, material: 3, rows: 2000 }), Err("capacity"));
        refuse(&mut s, "capacity");
        // The scene before all that is still the one held.
        s.commit(2, |_, snapshot, _, _| {
            assert_eq!(snapshot.geometry.len(), 100);
            assert_eq!(snapshot.geometry[40].surface.reflectance, [0., 0., 0.5]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_batch_counts_every_row_against_the_triangle_limit() {
        let store = Store::new("batch-triangles");
        // 2,000 triangles a row: 525 rows pass the limit of 2^20.
        let n = 1001u32;
        let positions: Vec<[f32; 3]> = (0..=n).map(|i| [i as f32, (i % 2) as f32, 0.]).collect();
        let triangles: Vec<[u32; 3]> = (0..2000).map(|i| [i % (n - 1), i % (n - 1) + 1, i % (n - 1) + 2]).collect();
        let strip = store.put(&cook_geometry(&positions, &triangles, None, None).unwrap());
        let place = BatchRow { world_from_mesh: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]], tint: [255; 4] };
        for (rows, outcome) in [(525u32, Err("capacity")), (524, Ok(()))] {
            let mut s = Session::new(1 << 20).unwrap();
            s.set_assets(store.open());
            view(&mut s);
            set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: strip }).unwrap();
            set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
            set(&mut s, 4, BATCH, BatchParams { geometry: 1, material: 3, rows }).unwrap();
            for _ in 0..rows {
                let mut payload = 4u32.to_le_bytes().to_vec();
                payload.push(STREAM_ROWS);
                payload.extend_from_slice(&place.to_wire());
                s.data(&payload).unwrap();
            }
            assert_eq!(s.commit(0, |_, _, _, _| Ok(())).map(|_| ()), outcome, "{rows} rows");
        }
    }

    /// Two joints: the first leaves the mesh where it is, the second
    /// carries it `shift` along x.
    fn joints(shift: f32) -> Vec<u8> {
        [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.], [1., 0., 0., shift], [0., 1., 0., 0.], [0., 0., 1., 0.]]
            .iter()
            .flatten()
            .flat_map(|v: &f32| v.to_le_bytes())
            .collect()
    }

    #[test]
    fn a_skinned_model_is_its_mesh_where_its_pose_puts_it() {
        let store = Store::new("skin");
        let triangles = [[0, 1, 2], [0, 2, 3]];
        // The whole quad hangs on the second joint.
        let held = store.put(
            &cook_skinned_geometry(&quad_positions(), &triangles, None, None, Some(&[[0, 1, 0, 0, 0, 255, 0, 0]; 4]))
                .unwrap(),
        );
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: held }).unwrap();
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
        set(&mut s, 4, POSE, PoseParams { joints: 2 }).unwrap();
        data(&mut s, 4, STREAM_ROWS, &joints(2.0)).unwrap();
        set(&mut s, 5, SKINNED, SkinnedParams { geometry: 1, material: 3, pose: 4, world_from_mesh: place }).unwrap();
        // The quad spans x in [-2, 0] at rest; the view is 64 pixels over
        // [-2, 2]. Carried two along x it is seen on the right alone.
        let (left, right) = (32 * 64 + 16, 32 * 64 + 48);
        let mut graph_len = 0;
        s.commit(0, |_, snapshot, graph, _| {
            graph_len = graph.len();
            let (node, pose) = snapshot.geometry[0].pose.as_ref().unwrap();
            assert_eq!((*node, pose.joints.len()), (4, 2));
            let seen = render::primary_at(snapshot, 64, 64).unwrap();
            assert_eq!((seen[left], seen[right].map(|s| s.0)), (None, Some(0)));
            let lit = render::shaded_at(snapshot, 64, 64).unwrap();
            assert_eq!((lit[left], lit[right]), ([1., 1., 1., 1.], [0.5, 0.5, 0.5, 1.]));
            Ok(())
        })
        .unwrap();
        // The skin went by its name and the pose in its 96 bytes.
        assert!(graph_len < 700, "{graph_len}");

        // New joints for a committed pose are a version of their own, and
        // the one on show is not touched before its commit.
        let mut payload = [4u32.to_le_bytes(), 1u32.to_le_bytes()].concat();
        payload.extend_from_slice(&joints(0.0)[48..]);
        s.rows(&payload).unwrap();
        s.commit(1, |_, snapshot, _, _| {
            let seen = render::primary_at(snapshot, 64, 64).unwrap();
            assert_eq!((seen[left].map(|s| s.0), seen[right]), (Some(0), None));
            Ok(())
        })
        .unwrap();

        // A vertex shared between joints lies between where each puts it,
        // by weights over 255, summed in the skin's order.
        let shared = store.put(
            &cook_skinned_geometry(&quad_positions(), &triangles, None, None, Some(&[[0, 1, 0, 0, 51, 204, 0, 0]; 4]))
                .unwrap(),
        );
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: shared }).unwrap();
        let mut payload = [4u32.to_le_bytes(), 1u32.to_le_bytes()].concat();
        payload.extend_from_slice(&joints(2.5)[48..]);
        s.rows(&payload).unwrap();
        s.commit(2, |_, snapshot, _, _| {
            let placed = &snapshot.geometry[0];
            let pose = &placed.pose.as_ref().unwrap().1.joints;
            let at = placed.geometry.posed(0, pose).unwrap();
            let [x, y, z] = quad_positions()[0];
            let want = (51.0f32 / 255.0) * x + (204.0f32 / 255.0) * (x + 2.5);
            assert_eq!(at, [want, (51.0f32 / 255.0) * y + (204.0f32 / 255.0) * y, z * (51.0f32 / 255.0) + z * (204.0f32 / 255.0)]);
            // Two along x, four fifths of the way: [-2, 0] becomes [0, 2].
            let seen = render::primary_at(snapshot, 64, 64).unwrap();
            assert_eq!((seen[left], seen[right].map(|s| s.0)), (None, Some(0)));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_pick_names_what_the_reference_sees_at_every_pixel() {
        let store = Store::new("pick");
        let triangles = [[0, 1, 2], [0, 2, 3]];
        let quad = store.put(&cook_geometry(&quad_positions(), &triangles, None, None).unwrap());
        let held = store.put(
            &cook_skinned_geometry(&quad_positions(), &triangles, None, None, Some(&[[0, 1, 0, 0, 0, 255, 0, 0]; 4]))
                .unwrap(),
        );
        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
        set(&mut s, 6, GEOMETRY_ASSET, GeometryAssetParams { hash: held }).unwrap();
        // A small mesh low on the left, half a metre behind the rest.
        set(
            &mut s,
            40,
            ATRIUM_CORE_MESH,
            MeshParams { positions: vec![[-2., -2., -0.5], [0.5, -2., -0.5], [-2., 1.5, -0.5]], triangles: vec![[0, 1, 2]] },
        )
        .unwrap();
        set(&mut s, 41, SURFACE, PhysicalSurfaceParams { mesh: 40, reflectance: [0.5; 3] }).unwrap();
        // A batch above it, declared before the model that leans through it.
        set(&mut s, 7, BATCH, BatchParams { geometry: 1, material: 3, rows: 12 }).unwrap();
        let rows: Vec<u8> = (0..12u8)
            .flat_map(|i| {
                let x = f32::from(i % 4) * 0.7 - 0.6;
                let y = f32::from(i / 4) * 0.6 - 0.2;
                let z = f32::from(i) * 0.03 - 0.2;
                BatchRow { world_from_mesh: [[0.3, 0., 0., x], [0., 0.12, 0., y], [0., 0., 0.3, z]], tint: [255; 4] }
                    .to_wire()
            })
            .collect();
        data(&mut s, 7, STREAM_ROWS, &rows).unwrap();
        let leaning = [[0.4, 0., 0., 0.6], [0., 0.3, 0.5, 0.1], [0.3, -0.5, 0.4, 0.1]];
        set(&mut s, 8, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: leaning }).unwrap();
        // A skinned quad that rests out of view to the left; its pose
        // brings it low on the right.
        set(&mut s, 9, POSE, PoseParams { joints: 2 }).unwrap();
        data(&mut s, 9, STREAM_ROWS, &joints(40.0)).unwrap();
        let far = [[0.4, 0., 0., -14.6], [0., 0.2, 0., -1.2], [0., 0., 1., 0.]];
        set(&mut s, 10, SKINNED, SkinnedParams { geometry: 6, material: 3, pose: 9, world_from_mesh: far }).unwrap();

        let mut seen = Vec::new();
        s.commit(0, |_, snapshot, _, _| {
            let nodes: Vec<u32> = std::iter::once(41).chain(std::iter::repeat_n(7, 12)).chain([8, 10]).collect();
            assert_eq!(nodes.len(), 1 + snapshot.geometry.len());
            seen = render::primary_at(snapshot, 64, 48)
                .unwrap()
                .into_iter()
                .map(|seen| {
                    seen.map(|(at, distance)| {
                        let at = at as usize;
                        let row = at.checked_sub(1).and_then(|g| snapshot.geometry[g].batch).map(|b| b.row);
                        Hit { node: nodes[at], row, distance }
                    })
                })
                .collect();
            Ok(())
        })
        .unwrap();
        for (pixel, seen) in seen.iter().enumerate() {
            let (x, y) = ((pixel % 64) as f32 + 0.5, (pixel / 64) as f32 + 0.5);
            assert_eq!(s.pick(64, 48, x, y), Ok((1, *seen)), "at {x}, {y}");
        }
        // Every one of them is somewhere in that picture, as is nothing.
        let named = |node: u32| seen.iter().flatten().filter(|hit| hit.node == node).count();
        let rows: std::collections::BTreeSet<u32> = seen.iter().flatten().filter_map(|hit| hit.row).collect();
        assert!(named(41) > 50 && named(8) > 50 && named(10) > 50, "{} {} {}", named(41), named(8), named(10));
        assert_eq!(rows.len(), 12);
        assert!(seen.iter().filter(|seen| seen.is_none()).count() > 50);

        // A picture's edges are in it, and nothing past them or of no size.
        assert!(s.pick(64, 48, 0.0, 0.0).is_ok() && s.pick(64, 48, 64.0, 48.0).is_ok());
        for (w, h, x, y) in [
            (64, 48, -0.1, 1.0),
            (64, 48, 1.0, 48.1),
            (64, 48, f32::NAN, 1.0),
            (0, 48, 0.0, 1.0),
            (64, u32::MAX, 1.0, 1.0),
        ] {
            assert_eq!(s.pick(w, h, x, y), Err("invalid"), "{w} {h} {x} {y}");
        }
        // Of an edit not committed nothing is said; a scene that never was
        // has nothing to ask about.
        set(&mut s, 8, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: far }).unwrap();
        let on_model = seen.iter().position(|hit| hit.is_some_and(|hit| hit.node == 8)).unwrap();
        let (x, y) = ((on_model % 64) as f32 + 0.5, (on_model / 64) as f32 + 0.5);
        assert_eq!(s.pick(64, 48, x, y), Ok((1, seen[on_model])));
        assert_eq!(Session::new(65_536).unwrap().pick(64, 48, 1.0, 1.0), Err("invalid"));
    }

    #[test]
    fn skins_and_poses_are_refused_where_they_do_not_fit() {
        let store = Store::new("skin-refused");
        let triangles = [[0, 1, 2], [0, 2, 3]];
        let skin = |skin: [u8; 8]| cook_skinned_geometry(&quad_positions(), &triangles, None, None, Some(&[skin; 4])).unwrap();
        let good = skin([0, 1, 0, 0, 100, 155, 0, 0]);
        let held = store.put(&good);
        let bare = store.put(&cook_geometry(&quad_positions(), &triangles, None, None).unwrap());
        // Weights that do not sum to 255; a skin under the format of a
        // mesh without one, and the other way round; a skin cut short.
        let light = store.put(&skin([0, 1, 0, 0, 100, 154, 0, 0]));
        let heavy = store.put(&skin([0, 1, 0, 0, 255, 255, 255, 255]));
        let mut old = good.clone();
        old[8] = 1;
        let old = store.put(&old);
        let mut new = cook_geometry(&quad_positions(), &triangles, None, None).unwrap();
        new[8] = 2;
        let new = store.put(&new);
        let cut = store.put(&good[..good.len() - 1]);
        // The third joint named with a weight, and named with none.
        let third = store.put(&skin([0, 2, 0, 0, 100, 155, 0, 0]));
        let unheld = store.put(&skin([0, 1, 200, 0, 100, 155, 0, 0]));
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];

        let fresh = || {
            let mut s = Session::new(65_536).unwrap();
            s.set_assets(store.open());
            view(&mut s);
            set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
            s
        };
        for (i, hash) in [light, heavy, old, new, cut].into_iter().enumerate() {
            let mut s = fresh();
            assert_eq!(set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash }), Err("invalid"), "geometry {i}");
        }
        // A pose of no joints or of too many, and joints that are not numbers or too far.
        let mut s = fresh();
        assert_eq!(set(&mut s, 4, POSE, PoseParams { joints: 0 }), Err("invalid"));
        let mut s = fresh();
        assert_eq!(set(&mut s, 4, POSE, PoseParams { joints: MAX_POSE_JOINTS + 1 }), Err("invalid"));
        for bad in [f32::NAN, f32::INFINITY, 1.000_001e6] {
            let mut s = fresh();
            set(&mut s, 4, POSE, PoseParams { joints: 2 }).unwrap();
            assert_eq!(data(&mut s, 4, STREAM_ROWS, &joints(bad)), Err("invalid"), "{bad}");
        }
        // More joints than declared, part of a joint, another stream.
        let mut s = fresh();
        set(&mut s, 4, POSE, PoseParams { joints: 1 }).unwrap();
        assert_eq!(data(&mut s, 4, STREAM_ROWS, &joints(0.0)), Err("invalid"));
        let mut s = fresh();
        set(&mut s, 4, POSE, PoseParams { joints: 2 }).unwrap();
        assert_eq!(data(&mut s, 4, STREAM_ROWS, &joints(0.0)[..47]), Err("invalid"));
        let mut s = fresh();
        set(&mut s, 4, POSE, PoseParams { joints: 2 }).unwrap();
        assert_eq!(data(&mut s, 4, STREAM_TRIANGLES, &joints(0.0)), Err("invalid"));

        // What a commit refuses. Each case is the good scene with one thing wrong.
        type Case<'a> = (&'a str, Box<dyn Fn(&mut Session) + 'a>);
        let scene = |s: &mut Session, geometry: [u8; 32], declared: u32, sent: usize| {
            set(s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: geometry }).unwrap();
            set(s, 4, POSE, PoseParams { joints: declared }).unwrap();
            let mut bytes = joints(1.0);
            bytes.extend(joints(1.0));
            data(s, 4, STREAM_ROWS, &bytes[..sent * 48]).unwrap();
        };
        let skinned = |s: &mut Session, geometry: u32, pose: u32| {
            set(s, 5, SKINNED, SkinnedParams { geometry, material: 3, pose, world_from_mesh: place }).unwrap();
        };
        let cases: Vec<Case> = vec![
            ("a pose short of a joint it declared", Box::new(|s| { scene(s, held, 2, 1); skinned(s, 1, 4); })),
            ("a pose without a joint the skin names", Box::new(|s| { scene(s, third, 2, 2); skinned(s, 1, 4); })),
            ("a skinned model of a mesh with no skin", Box::new(|s| { scene(s, bare, 2, 2); skinned(s, 1, 4); })),
            ("a skinned model whose pose is not a pose", Box::new(|s| { scene(s, held, 2, 2); skinned(s, 1, 3); })),
            ("a skinned model whose pose is not there", Box::new(|s| { scene(s, held, 2, 2); skinned(s, 1, 77); })),
            ("a model of a mesh with a skin", Box::new(|s| {
                scene(s, held, 2, 2);
                set(s, 5, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: place }).unwrap();
            })),
            ("a batch of a mesh with a skin", Box::new(|s| {
                scene(s, held, 2, 2);
                set(s, 5, BATCH, BatchParams { geometry: 1, material: 3, rows: 1 }).unwrap();
                let row = BatchRow { world_from_mesh: place, tint: [255; 4] };
                data(s, 5, STREAM_ROWS, &row.to_wire()).unwrap();
            })),
            ("a surface of a mesh with a skin", Box::new(|s| {
                scene(s, held, 2, 2);
                set(s, 5, SURFACE, PhysicalSurfaceParams { mesh: 1, reflectance: [0.5; 3] }).unwrap();
            })),
        ];
        for (what, wrong) in &cases {
            let mut s = fresh();
            wrong(&mut s);
            assert_eq!(s.commit(0, |_, _, _, _| panic!("{what} was drawn")).map(|_| ()), Err("invalid"), "{what}");
        }
        // The controls: the good scene, a joint named with no weight that
        // the pose lacks, and a pose with joints to spare.
        for (what, geometry, declared) in [("good", held, 2), ("unheld", unheld, 2), ("spare", held, 4)] {
            let mut s = fresh();
            scene(&mut s, geometry, declared, declared as usize);
            skinned(&mut s, 1, 4);
            s.commit(0, |_, _, _, _| Ok(())).unwrap_or_else(|e| panic!("{what}: {e}"));
            // New joints only for joints it has, whole, and numbers.
            for (first, bytes) in [(declared, 48), (declared - 1, 96), (0, 47), (u32::MAX, 48), (0, 0)] {
                let mut payload = [4u32.to_le_bytes(), first.to_le_bytes()].concat();
                let mut both = joints(1.0);
                both.extend(joints(1.0));
                payload.extend_from_slice(&both[..bytes]);
                assert_eq!(s.rows(&payload), Err("invalid"), "{what}: {bytes} bytes at {first}");
                assert_eq!(s.commit(1, |_, _, _, _| panic!("drawn")).map(|_| ()), Err("invalid"));
            }
            let mut payload = [4u32.to_le_bytes(), 0u32.to_le_bytes()].concat();
            payload.extend_from_slice(&joints(f32::NAN)[48..]);
            assert_eq!(s.rows(&payload), Err("invalid"));
            assert_eq!(s.commit(1, |_, _, _, _| panic!("drawn")).map(|_| ()), Err("invalid"));
            s.commit(1, |_, _, _, _| Ok(())).unwrap();
        }
    }

    /// Targets of the quad: the first carries all of it two along x and
    /// leans its normals; the second lifts its first corner.
    fn quad_targets() -> Vec<Target> {
        vec![
            Target { vertices: vec![0, 1, 2, 3], positions: vec![[2., 0., 0.]; 4], normals: vec![[0.5, 0., 0.]; 4] },
            Target { vertices: vec![0], positions: vec![[0., 0.25, 1.]], normals: vec![[0., 1., -1.]] },
        ]
    }

    fn weigh(s: &mut Session, first: u32, weights: &[f32]) -> Result<(), &'static str> {
        s.rows(&[&9u32.to_le_bytes()[..], &first.to_le_bytes(), &le(weights)].concat())
    }

    #[test]
    fn a_morph_is_its_mesh_with_each_target_added_at_its_weight() {
        let store = Store::new("morph");
        let triangles = [[0, 1, 2], [0, 2, 3]];
        let quad = store.put(&cook_geometry(&quad_positions(), &triangles, Some(&[[0., 0., 1.]; 4]), None).unwrap());
        let targets = store.put(&cook_targets(4, &quad_targets(), true).unwrap());
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut s, 2, TARGETS_ASSET, TargetsAssetParams { hash: targets }).unwrap();
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
        set(&mut s, 9, MORPH, MorphParams { geometry: 1, targets: 2, weights: 2 }).unwrap();
        data(&mut s, 9, STREAM_ROWS, &le(&[0.0, 0.0])).unwrap();
        // One is drawn from the morph, one from the geometry itself.
        set(&mut s, 4, MODEL, ModelParams { geometry: 9, material: 3, world_from_mesh: place }).unwrap();
        let away = [[1., 0., 0., 50.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        set(&mut s, 5, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: away }).unwrap();
        let (left, right) = (32 * 64 + 16, 32 * 64 + 48);
        let mut version = 0;
        let mut look = |s: &mut Session| {
            let mut out = None;
            s.commit(version, |_, snapshot, graph, _| {
                let seen = render::primary_at(snapshot, 64, 64).unwrap();
                let [morphed, bare] = [0, 1].map(|i| snapshot.geometry[i].geometry.clone());
                assert_eq!((&bare.positions, &bare.normals), (&quad_positions(), &vec![[0., 0., 1.]; 4]));
                // Its meshes go by their names and its weights in 8 bytes.
                assert!(graph.len() < 700, "{}", graph.len());
                out = Some((morphed, bare, seen[left].is_some(), seen[right].is_some()));
                Ok(())
            })
            .unwrap();
            version += 1;
            out.unwrap()
        };
        // Every weight at zero is the geometry itself.
        let (morphed, bare, on_left, on_right) = look(&mut s);
        assert!(Arc::ptr_eq(&morphed, &bare));
        assert_eq!((on_left, on_right), (true, false));
        // By hand, at three weights of the first and two of the second:
        // x + 2a, and for the first corner y + b/4 and z + b; the normal
        // (a/2, 0, 1), and for the first corner (a/2, b, 1 - b).
        for (a, b, lies) in [(1.0f32, 0.0f32, (false, true)), (0.5, 0.0, (false, false)), (-0.25, 0.5, (true, false))] {
            weigh(&mut s, 0, &[a, b]).unwrap();
            let (morphed, _, on_left, on_right) = look(&mut s);
            for (i, [x, y, z]) in quad_positions().into_iter().enumerate() {
                let b = if i == 0 { b } else { 0.0 };
                assert_eq!(morphed.positions[i], [x + 2.0 * a, y + b * 0.25, z + b], "{a} {b} {i}");
                assert_eq!(morphed.normals[i], [a * 0.5, b, 1.0 - b], "{a} {b} {i}");
            }
            assert_eq!(morphed.triangles, triangles);
            // Halfway it covers [-1, 1], neither place looked at.
            if a != 0.5 {
                assert_eq!((on_left, on_right), lies, "{a}");
            }
            // The same weights are the same mesh, whatever else moves; new
            // ones, though equal, may be another.
            set(&mut s, 5, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: away }).unwrap();
            assert!(Arc::ptr_eq(&look(&mut s).0, &morphed));
        }
        // One weight alone; the other stays.
        weigh(&mut s, 1, &[0.0]).unwrap();
        assert_eq!(look(&mut s).0.positions[0], [-2.5, -2., 0.]);
        // The mesh under it is replaced, and the morph with it.
        let small: Vec<[f32; 3]> = quad_positions().iter().map(|p| p.map(|x| x * 0.5)).collect();
        let small = store.put(&cook_geometry(&small, &triangles, Some(&[[0., 0., 1.]; 4]), None).unwrap());
        set(&mut s, 6, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut s, 5, MODEL, ModelParams { geometry: 6, material: 3, world_from_mesh: away }).unwrap();
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: small }).unwrap();
        assert_eq!(look(&mut s).0.positions[0], [-1.5, -1., 0.]);
        // A weight sent and taken back before a commit leaves the scene.
        weigh(&mut s, 0, &[1.0]).unwrap();
        s.rollback();
        set(&mut s, 5, MODEL, ModelParams { geometry: 6, material: 3, world_from_mesh: away }).unwrap();
        assert_eq!(look(&mut s).0.positions[0], [-1.5, -1., 0.]);
    }

    #[test]
    fn a_pose_moves_what_a_morph_makes() {
        let store = Store::new("morph-skin");
        let triangles = [[0, 1, 2], [0, 2, 3]];
        let skin = [[0, 1, 0, 0, 0, 255, 0, 0]; 4];
        let quad = store.put(&cook_skinned_geometry(&quad_positions(), &triangles, None, None, Some(&skin)).unwrap());
        let up = Target { vertices: vec![1, 3], positions: vec![[0., 1., 0.]; 2], normals: vec![] };
        let targets = store.put(&cook_targets(4, &[up], false).unwrap());
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut s, 2, TARGETS_ASSET, TargetsAssetParams { hash: targets }).unwrap();
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
        set(&mut s, 4, POSE, PoseParams { joints: 2 }).unwrap();
        data(&mut s, 4, STREAM_ROWS, &joints(2.0)).unwrap();
        set(&mut s, 9, MORPH, MorphParams { geometry: 1, targets: 2, weights: 1 }).unwrap();
        data(&mut s, 9, STREAM_ROWS, &le(&[0.5])).unwrap();
        set(&mut s, 5, SKINNED, SkinnedParams { geometry: 9, material: 3, pose: 4, world_from_mesh: place }).unwrap();
        s.commit(0, |_, snapshot, _, _| {
            let placed = &snapshot.geometry[0];
            let pose = &placed.pose.as_ref().unwrap().1.joints;
            for (i, [x, y, z]) in quad_positions().into_iter().enumerate() {
                let y = if i % 2 == 1 { y + 0.5 } else { y };
                assert_eq!(placed.geometry.posed(i, pose), Some([x + 2.0, y, z]), "{i}");
            }
            Ok(())
        })
        .unwrap();
        // A mesh with a skin is no more a plain model for being morphed.
        set(&mut s, 6, MODEL, ModelParams { geometry: 9, material: 3, world_from_mesh: place }).unwrap();
        assert_eq!(s.commit(1, |_, _, _, _| Ok(())), Err("invalid"));
    }

    #[test]
    fn morphs_and_targets_are_refused_where_they_do_not_fit() {
        let good = cook_targets(4, &quad_targets(), true).unwrap();
        assert_eq!(Targets::from_cooked(&good, [7; 32]).unwrap().targets, quad_targets());
        // Every shorter file, one with a byte over, and one word at a time
        // set to what it may not be.
        for n in 0..good.len() {
            assert!(Targets::from_cooked(&good[..n], [0; 32]).is_err(), "{n} bytes");
        }
        assert!(Targets::from_cooked(&[&good[..], &[0]].concat(), [0; 32]).is_err());
        let nan = f32::NAN.to_bits();
        for (what, at, word) in [
            ("format", 8, 2),
            ("vertices", 12, 2),
            ("fewer vertices than a target names", 12, 3),
            ("no targets", 16, 0),
            ("too many targets", 16, MAX_TARGETS + 1),
            ("streams", 20, u32::from(HAS_UVS)),
            ("more changes than bytes", 24, u32::MAX),
            ("a vertex twice", 32, 0),
            ("a vertex out of the mesh", 40, 4),
            ("a change that is no number", 44, nan),
            ("a change too far", 44, 1.1e6f32.to_bits()),
            ("a normal too long", 92, 1.1e3f32.to_bits()),
        ] {
            let mut bad = good.clone();
            bad[at..at + 4].copy_from_slice(&word.to_le_bytes());
            assert!(Targets::from_cooked(&bad, [0; 32]).is_err(), "{what}");
        }
        assert!(cook_targets(4, &[], false).is_err());
        assert!(cook_targets(4, &quad_targets(), false).is_err());

        let store = Store::new("morph-refused");
        let triangles = [[0, 1, 2], [0, 2, 3]];
        let bare = store.put(&cook_geometry(&quad_positions(), &triangles, None, None).unwrap());
        let quad = store.put(&cook_geometry(&quad_positions(), &triangles, Some(&[[0., 0., 1.]; 4]), None).unwrap());
        let targets = store.put(&good);
        let fewer = Target { vertices: vec![0], positions: vec![[1.; 3]], normals: vec![] };
        let fewer = store.put(&cook_targets(3, &[fewer.clone(), fewer], false).unwrap());
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let scene = |grant: usize, geometry: [u8; 32], targets: [u8; 32], weights: u32, sent: &[f32]| {
            let mut s = Session::new(grant).unwrap();
            s.set_assets(store.open());
            view(&mut s);
            set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: geometry }).unwrap();
            set(&mut s, 2, TARGETS_ASSET, TargetsAssetParams { hash: targets }).unwrap();
            set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 0 }).unwrap();
            set(&mut s, 9, MORPH, MorphParams { geometry: 1, targets: 2, weights }).unwrap();
            data(&mut s, 9, STREAM_ROWS, &le(sent)).unwrap();
            set(&mut s, 4, MODEL, ModelParams { geometry: 9, material: 3, world_from_mesh: place }).unwrap();
            s
        };
        let refused = |mut s: Session, what: &str| {
            assert_eq!(s.commit(0, |_, _, _, _| panic!("{what} was drawn")), Err("invalid"), "{what}");
        };
        refused(scene(65_536, quad, targets, 2, &[1.0]), "a weight short");
        refused(scene(65_536, quad, targets, 1, &[1.0]), "fewer weights than targets");
        refused(scene(65_536, quad, targets, 3, &[1.0; 3]), "more weights than targets");
        refused(scene(65_536, bare, targets, 2, &[1.0; 2]), "normals changed of a mesh without them");
        refused(scene(65_536, quad, fewer, 2, &[1.0; 2]), "targets of a smaller mesh");
        // Not drawn is refused too, and so are the wrong kinds of node.
        for (geometry, by) in [(2, 2), (1, 1), (9, 2), (77, 2), (1, 77)] {
            let mut s = scene(65_536, quad, targets, 2, &[1.0; 2]);
            s.clear(4).unwrap();
            set(&mut s, 9, MORPH, MorphParams { geometry, targets: by, weights: 2 }).unwrap();
            data(&mut s, 9, STREAM_ROWS, &le(&[1.0; 2])).unwrap();
            refused(s, "a morph of the wrong nodes");
        }
        // A surface draws no morph.
        let mut s = scene(65_536, quad, targets, 2, &[1.0; 2]);
        set(&mut s, 5, SURFACE, PhysicalSurfaceParams { mesh: 9, reflectance: [0.5; 3] }).unwrap();
        refused(s, "a surface of a morph");
        for weights in [0, MAX_TARGETS + 1] {
            let mut s = Session::new(65_536).unwrap();
            assert_eq!(set(&mut s, 9, MORPH, MorphParams { geometry: 1, targets: 2, weights }), Err("invalid"));
        }
        // Weights out of range, past the end, or in part.
        let mut s = scene(65_536, quad, targets, 2, &[1.0; 2]);
        s.commit(0, |_, _, _, _| Ok(())).unwrap();
        for (first, weights) in [(0, &[f32::NAN][..]), (0, &[16.1]), (0, &[-16.1]), (1, &[1.0; 2]), (u32::MAX, &[1.0]), (0, &[])] {
            assert_eq!(weigh(&mut s, first, weights), Err("invalid"), "{first} {weights:?}");
            s.rollback();
        }
        weigh(&mut s, 0, &[16.0, -16.0]).unwrap();
        s.commit(1, |_, _, _, _| Ok(())).unwrap();

        // The mesh it makes is charged: a grant that holds all but one byte
        // of it refuses the commit.
        let all = s.used();
        let quad_bytes = 128 + 4 * 24 + 2 * 12;
        assert_eq!(all, 2 * quad_bytes + (128 + 256 + 5 * 28) + (128 + 8) + 4 * 128);
        scene(all, quad, targets, 2, &[1.0; 2]).commit(0, |_, _, _, _| Ok(())).unwrap();
        let mut s = scene(all - 1, quad, targets, 2, &[1.0; 2]);
        assert_eq!(s.commit(0, |_, _, _, _| Ok(())), Err("capacity"));
    }

    #[test]
    fn a_scene_adds_up_no_more_changes_than_its_bound() {
        // Sixteen times 2^18 changes are the bound; one morph more passes it.
        let vertices = 1u32 << 11;
        let positions = vec![[0.; 3]; vertices as usize];
        let store = Store::new("morph-bound");
        let geometry = store.put(&cook_geometry(&positions, &[[0, 1, 2]], None, None).unwrap());
        let every = Target { vertices: (0..vertices).collect(), positions: vec![[0.; 3]; vertices as usize], normals: vec![] };
        let targets = store.put(&cook_targets(vertices, &vec![every; 128], false).unwrap());
        let mut s = Session::new(64 << 20).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: geometry }).unwrap();
        set(&mut s, 2, TARGETS_ASSET, TargetsAssetParams { hash: targets }).unwrap();
        let add = |s: &mut Session, id: u32| {
            set(s, id, MORPH, MorphParams { geometry: 1, targets: 2, weights: 128 }).unwrap();
            data(s, id, STREAM_ROWS, &le(&[0.0; 128])).unwrap();
        };
        (10..26).for_each(|id| add(&mut s, id));
        s.commit(0, |_, _, _, _| Ok(())).unwrap();
        add(&mut s, 26);
        assert_eq!(s.commit(1, |_, _, _, _| Ok(())), Err("capacity"));
    }

    #[test]
    fn a_model_is_drawn_by_a_stage_from_the_titles_store_if_the_stage_is_admitted() {
        use crate::stage::tests::{i, stage, ENTRY_BLOCK};
        let store = Store::new("stage");
        let quad = store.put(&cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, None).unwrap());
        let good = stage(&[], &[], &[], &[]);
        let toon = store.put(&good);
        let looping = store.put(&stage(&[], &[], &[], &[i(249, &[ENTRY_BLOCK])]));
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let own: [f32; 16] = std::array::from_fn(|k| k as f32);
        let staged = |own: [f32; 16]| StagedParams { base_colour: [0.5; 3], base_colour_texture: 0, stage: 2, own };

        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        s.commit(0, |_, _, _, _| Ok(())).unwrap();
        let before = s.used();
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut s, 2, STAGE_ASSET, StageAssetParams { hash: toon, interface: STAGE_INTERFACE }).unwrap();
        set(&mut s, 3, STAGED, staged(own)).unwrap();
        set(&mut s, 4, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: place }).unwrap();
        let mut first = None;
        s.commit(1, |_, snapshot, _, _| {
            let drawn = snapshot.geometry[0].stage.as_ref().unwrap();
            assert_eq!((drawn.stage.asset, drawn.own, drawn.stage.words.len()), (toon, own, good.len() / 4));
            first = Some(drawn.stage.clone());
            // The reference cannot run a stage, and says so; with a
            // stand-in the quad is what the stand-in makes of what the
            // stage is given: base 0.5 under an environment of one.
            assert_eq!(render::shaded_at(snapshot, 64, 64).err(), Some("unsupported"));
            let lit = render::shaded_as(snapshot, 64, 64, &|staged, given| {
                assert_eq!((given.base, given.light, given.normal), ([0.5; 3], [1.; 3], [0., 0., 1.]));
                [staged.own[1], given.base[0], given.light[2] * 0.25]
            })
            .unwrap();
            assert_eq!(lit[32 * 64 + 5], [1., 0.5, 0.25, 1.]);
            assert_eq!(lit[32 * 64 + 40], [1., 1., 1., 1.]); // past the quad
            Ok(())
        })
        .unwrap();
        // The stage is charged for its words.
        let charged = s.used() - before;
        assert!(charged >= good.len() + 128 && charged < good.len() + 2048, "{charged}");

        // Its numbers set again are the same stage with other numbers.
        set(&mut s, 3, STAGED, staged([7.; 16])).unwrap();
        s.commit(2, |_, snapshot, _, _| {
            let drawn = snapshot.geometry[0].stage.as_ref().unwrap();
            assert!(Arc::ptr_eq(&drawn.stage, first.as_ref().unwrap()));
            assert_eq!(drawn.own, [7.; 16]);
            Ok(())
        })
        .unwrap();
        // The same asset named by a second node is not read again.
        set(&mut s, 9, STAGE_ASSET, StageAssetParams { hash: toon, interface: STAGE_INTERFACE }).unwrap();
        s.commit(3, |_, _, _, _| Ok(())).unwrap();

        let refuse = |s: &mut Session, reason: &str| {
            assert_eq!(s.commit(4, |_, _, _, _| panic!("a refused stage was drawn")), Err(reason));
            assert_eq!(s.version, 4);
        };
        // A stage that is refused is refused by the check's own name.
        let bad = StageAssetParams { hash: looping, interface: STAGE_INTERFACE };
        assert_eq!(set(&mut s, 10, STAGE_ASSET, bad), Err("stage: a loop"));
        refuse(&mut s, "stage: a loop");
        let other = StageAssetParams { hash: toon, interface: STAGE_INTERFACE + 1 };
        assert_eq!(set(&mut s, 10, STAGE_ASSET, other), Err("stage: cooked for another interface"));
        refuse(&mut s, "stage: cooked for another interface");
        let absent = StageAssetParams { hash: [3; 32], interface: STAGE_INTERFACE };
        assert_eq!(set(&mut s, 10, STAGE_ASSET, absent), Err("unavailable"));
        refuse(&mut s, "unavailable");
        // Numbers that are none, and no stage named.
        let mut none = own;
        none[15] = f32::NAN;
        assert_eq!(set(&mut s, 11, STAGED, staged(none)), Err("invalid"));
        refuse(&mut s, "invalid");
        assert_eq!(set(&mut s, 11, STAGED, StagedParams { stage: 0, ..staged(own) }), Err("invalid"));
        refuse(&mut s, "invalid");
        // A staged material naming what is no stage.
        set(&mut s, 11, STAGED, StagedParams { stage: 1, ..staged(own) }).unwrap();
        set(&mut s, 12, MODEL, ModelParams { geometry: 1, material: 11, world_from_mesh: place }).unwrap();
        refuse(&mut s, "invalid");
        // A batch drawn by a stage: no stage draws rows.
        set(&mut s, 13, BATCH, BatchParams { geometry: 1, material: 3, rows: 1 }).unwrap();
        let mut payload = 13u32.to_le_bytes().to_vec();
        payload.push(STREAM_ROWS);
        for x in place.iter().flatten() {
            payload.extend_from_slice(&x.to_le_bytes());
        }
        payload.extend_from_slice(&[255; 4]);
        s.data(&payload).unwrap();
        refuse(&mut s, "unsupported");
    }

    #[test]
    fn a_textures_levels_are_halves_averaged_by_its_reading_and_read_between_by_their_footprint() {
        // Five by three: black and white columns, alpha falling.
        let mut rgba = Vec::new();
        for y in 0..3u8 {
            for x in 0..5u8 {
                let v = if x % 2 == 0 { 0 } else { 255 };
                rgba.extend_from_slice(&[v, v, 100, 255 - 60 * y]);
            }
        }
        let texture = Texture { width: 5, height: 3, rgba, asset: [0; 32] };
        let (plain, colour) = (texture.levels(true), texture.levels(false));
        let sizes = |l: &Levels| l.levels.iter().map(|(w, h, t)| (*w, *h, t.len())).collect::<Vec<_>>();
        assert_eq!(sizes(&plain), [(5, 3, 60), (2, 1, 8), (1, 1, 4)]);
        assert_eq!(sizes(&colour), sizes(&plain));
        assert_eq!(plain.levels[0].2, texture.rgba);
        // A black and a white texel, twice: the mean of the numbers is a
        // half, 128; the mean of the light is a half, which encodes as
        // 188. Blue is flat either way; alpha is averaged plainly in both.
        assert_eq!(plain.levels[1].2[..4], [128, 128, 100, 225]);
        assert_eq!(colour.levels[1].2[..4], [188, 188, 100, 225]);
        // The last column and row are left out of the level above.
        assert_eq!(plain.levels[1].2[4..], [128, 128, 100, 225]);
        assert_eq!(colour.levels[2].2, [188, 188, 100, 225]);
        // A byte is its own nearest, and a mean between two bytes' light
        // goes to the nearer: flat colour stays as it was at every level.
        let flat = Texture { width: 4, height: 4, rgba: [7, 130, 251, 9].repeat(16), asset: [0; 32] };
        for reading in [false, true] {
            assert!(flat.levels(reading).levels.iter().all(|(_, _, t)| t.chunks(4).all(|texel| texel == [7, 130, 251, 9])));
        }
        // A texture of the largest side: thirteen levels, in bounded time.
        let big = Texture { width: 4096, height: 4096, rgba: vec![90; 4096 * 4096 * 4], asset: [0; 32] };
        let began = std::time::Instant::now();
        assert_eq!(big.levels(false).levels.len(), 13);
        eprintln!("levels of a 4096 square as colour: {:?}", began.elapsed());

        // One texel a pixel and less: level zero. Four texels: level two,
        // no more than the last. The longer of the two changes counts.
        assert_eq!(plain.level([0.2, 0.0], [0.0, 1.0 / 3.0]), 0.0);
        assert_eq!(plain.level([0.01, 0.0], [0.0, 0.01]), 0.0);
        assert!((plain.level([0.4, 0.0], [0.0, 0.1]) - 1.0).abs() < 1e-6);
        assert!((plain.level([0.1, 0.0], [0.0, 0.5]) - 0.5849625).abs() < 1e-5);
        assert_eq!(plain.level([8.0, 0.0], [0.0, 0.0]), 2.0);
        assert_eq!(plain.level([f32::NAN, 0.0], [0.0, 0.0]), 0.0);
        assert_eq!(plain.level([f32::INFINITY, 0.0], [0.0, 0.0]), 2.0);

        // Level zero is the image as it was always read; between two
        // levels the two readings are blended by the level's part.
        let uv = [0.3, 0.5];
        assert_eq!(plain.sample(uv, 0.0), texture.sample_plain(uv));
        let [r, g, b] = texture.sample(uv);
        assert_eq!(colour.sample(uv, 0.0)[..3], [r, g, b]);
        let (zero, one, two) = (plain.sample(uv, 0.0), plain.sample(uv, 1.0), plain.sample(uv, 2.0));
        assert!((one[0] - 128.0 / 255.0).abs() < 1e-6 && (two[0] - 128.0 / 255.0).abs() < 1e-6);
        let between = plain.sample(uv, 0.25);
        for k in 0..4 {
            assert!((between[k] - (0.75 * zero[k] + 0.25 * one[k])).abs() < 1e-6);
        }
        assert_eq!(plain.sample(uv, 9.0), two);
        assert_eq!(plain.sample(uv, f32::NAN), zero);
        assert_eq!(plain.sample(uv, -1.0), zero);
    }

    #[test]
    fn a_finish_is_lit_by_the_published_formula_with_each_texture_in_its_place() {
        let store = Store::new("finish");
        // u grows with x, v shrinks as y grows: up the image is +y.
        let uvs = [[0., 1.], [1., 1.], [1., 0.], [0., 0.]];
        let quad = store.put(
            &cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, Some(&uvs)).unwrap(),
        );
        let bare =
            store.put(&cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, None).unwrap());
        let four = |a: [u8; 4], b: [u8; 4]| cook_texture(4, 1, &[a, a, b, b].concat()).unwrap();
        // Left: chalk, no metal. Right: half as rough, all metal. Red is
        // not read.
        let measures = store.put(&four([200, 255, 0, 255], [200, 128, 255, 255]));
        // Left: straight out. Right: leaning towards growing u and up the
        // image by the same amount.
        let lean = store.put(&four([128, 128, 255, 255], [218, 218, 218, 255]));
        // Left: open to the sky. Right: a quarter open.
        let open = store.put(&four([255, 9, 9, 255], [64, 9, 9, 255]));
        let glow = store.put(&four([255, 0, 0, 255], [0, 0, 255, 255]));
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
        let sun = SunParams { direction: [0.3, 0.4, 1.0], irradiance: [2.0, 1.5, 1.0] };
        let towards = {
            let long = sun.direction.iter().map(|x| x * x).sum::<f32>().sqrt();
            sun.direction.map(|x| x / long)
        };

        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 902, SUN, sun.clone()).unwrap();
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        for (id, hash) in [(2, measures), (3, lean), (4, open), (5, glow)] {
            set(&mut s, id, TEXTURE_ASSET, TextureAssetParams { hash }).unwrap();
        }
        let plain = FinishParams {
            base_colour: [0.8, 0.5, 0.2],
            base_colour_texture: 0,
            metallic: 1.0,
            roughness: 1.0,
            metallic_roughness_texture: 0,
            normal_texture: 0,
            normal_scale: 1.0,
            occlusion_texture: 0,
            occlusion_strength: 1.0,
            emissive: [0.0; 3],
            emissive_texture: 0,
            alpha: 1.0,
            alpha_mode: ALPHA_OPAQUE,
            alpha_cutoff: 0.5,
        };
        set(&mut s, 6, MODEL, ModelParams { geometry: 1, material: 7, world_from_mesh: place }).unwrap();

        // The quad spans x in [-2, 0] at z = 0; the view is 64 pixels
        // over [-2, 2] seen from (0, 0, 2). Column 5 lies between the
        // left pair of texels, column 24 between the right pair.
        let seen_from = |column: usize| {
            let at = [-2. + (column as f32 + 0.5) / 16., (1. - 32.5 / 64.) * 4. - 2., 0.];
            let d = [0. - at[0], 0. - at[1], 2. - at[2]];
            let long = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
            d.map(|x| x / long)
        };
        let close = |got: [f32; 4], want: [f32; 3], what: &str| {
            for k in 0..3 {
                assert!((got[k] - want[k]).abs() <= 2e-4 * want[k].max(1.0), "{what}: {got:?} for {want:?}");
            }
        };
        let add = |a: [f32; 3], b: [f32; 3]| [a[0] + b[0], a[1] + b[1], a[2] + b[2]];
        let mul = |a: [f32; 3], b: [f32; 3]| [a[0] * b[0], a[1] * b[1], a[2] * b[2]];
        let up = [0., 0., 1.];
        let mut version = 0;
        let mut shade = |s: &mut Session, finish: &FinishParams| {
            set(s, 7, FINISH, finish.clone()).unwrap();
            let mut lit = Vec::new();
            s.commit(version, |_, snapshot, _, _| {
                lit = render::shaded_at(snapshot, 64, 64).unwrap();
                Ok(())
            })
            .unwrap();
            version += 1;
            (lit[32 * 64 + 5], lit[32 * 64 + 24])
        };

        // Its own numbers alone: the environment is one from every side.
        let matter = |metallic, roughness| shade::Matter { base: plain.base_colour, metallic, roughness };
        let whole = |m: shade::Matter, n, column| {
            add(m.under_sky(n, seen_from(column)), mul(m.lit(n, seen_from(column), towards), sun.irradiance))
        };
        let (left, right) = shade(&mut s, &plain);
        close(left, whole(matter(1.0, 1.0), up, 5), "numbers alone, left");
        close(right, whole(matter(1.0, 1.0), up, 24), "numbers alone, right");

        // Roughness from green and metal from blue, times the numbers.
        let (left, right) = shade(&mut s, &FinishParams { metallic_roughness_texture: 2, ..plain.clone() });
        close(left, whole(matter(0.0, 1.0), up, 5), "measures, left");
        close(right, whole(matter(1.0, 128.0 / 255.0), up, 24), "measures, right");
        assert!((0..3).any(|k| (left[k] - whole(matter(1.0, 1.0), up, 5)[k]).abs() > 0.05), "the texture changed nothing");

        // The normal texture: red along +x here, green along +y, at a
        // scale of a half.
        let (left, right) =
            shade(&mut s, &FinishParams { normal_texture: 3, normal_scale: 0.5, ..plain.clone() });
        let (x, z) = ((218.0f32 / 255.0 * 2.0 - 1.0) * 0.5, 218.0f32 / 255.0 * 2.0 - 1.0);
        let long = (2.0 * x * x + z * z).sqrt();
        let leaning = [x / long, x / long, z / long];
        let straight = {
            let (x, z) = ((128.0f32 / 255.0 * 2.0 - 1.0) * 0.5, 1.0f32);
            let long = (2.0 * x * x + z * z).sqrt();
            [x / long, x / long, z / long]
        };
        close(left, whole(matter(1.0, 1.0), straight, 5), "normal texture, left");
        close(right, whole(matter(1.0, 1.0), leaning, 24), "normal texture, right");
        // Green the other way up would lean it towards -y instead.
        let wrong = whole(matter(1.0, 1.0), [leaning[0], -leaning[1], leaning[2]], 24);
        assert!((0..3).any(|k| (right[k] - wrong[k]).abs() > 0.02), "green up or down cannot be told");

        // Occlusion dims the environment's part alone, by its strength.
        let (left, right) =
            shade(&mut s, &FinishParams { occlusion_texture: 4, occlusion_strength: 0.5, ..plain.clone() });
        close(left, whole(matter(1.0, 1.0), up, 5), "occlusion, left");
        let m = matter(1.0, 1.0);
        let dimmed = 1.0 + 0.5 * (64.0 / 255.0 - 1.0);
        let want = add(
            m.under_sky(up, seen_from(24)).map(|x| x * dimmed),
            mul(m.lit(up, seen_from(24), towards), sun.irradiance),
        );
        close(right, want, "occlusion, right");

        // What it sends of itself is added, the texture read as colour.
        let (left, right) =
            shade(&mut s, &FinishParams { emissive: [3.0, 2.0, 0.5], emissive_texture: 5, ..plain.clone() });
        close(left, add(whole(m, up, 5), [3.0, 0.0, 0.0]), "glow, left");
        close(right, add(whole(m, up, 24), [0.0, 0.0, 0.5]), "glow, right");

        // A texture stretched to a line across the mesh (every v the
        // same) has no frame to turn a normal in: the normal texture is
        // left out, exactly, and nothing unreal is drawn.
        let line = store.put(
            &cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, Some(&[[0., 0.5], [1., 0.5], [1., 0.5], [0., 0.5]]))
                .unwrap(),
        );
        let mut stretched = Session::new(65_536).unwrap();
        stretched.set_assets(store.open());
        view(&mut stretched);
        set(&mut stretched, 902, SUN, sun.clone()).unwrap();
        set(&mut stretched, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: line }).unwrap();
        set(&mut stretched, 3, TEXTURE_ASSET, TextureAssetParams { hash: lean }).unwrap();
        set(&mut stretched, 6, MODEL, ModelParams { geometry: 1, material: 7, world_from_mesh: place }).unwrap();
        let mut pictures = Vec::new();
        for (version, normal_texture) in [(0, 3), (1, 0)] {
            set(&mut stretched, 7, FINISH, FinishParams { normal_texture, ..plain.clone() }).unwrap();
            stretched
                .commit(version, |_, snapshot, _, _| {
                    pictures.push(render::shaded_at(snapshot, 64, 64).unwrap());
                    Ok(())
                })
                .unwrap();
        }
        assert!(pictures[0].iter().flatten().all(|x| x.is_finite()));
        assert_eq!(pictures[0], pictures[1], "a normal texture with no frame was read");
        close(pictures[0][32 * 64 + 24], whole(matter(1.0, 1.0), up, 24), "stretched to a line");

        // A batch draws a finish too, its tint on the base colour.
        let mut rows = Session::new(65_536).unwrap();
        rows.set_assets(store.open());
        view(&mut rows);
        set(&mut rows, 902, SUN, sun.clone()).unwrap();
        set(&mut rows, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut rows, 7, FINISH, plain.clone()).unwrap();
        set(&mut rows, 6, BATCH, BatchParams { geometry: 1, material: 7, rows: 1 }).unwrap();
        let mut payload = 6u32.to_le_bytes().to_vec();
        payload.push(STREAM_ROWS);
        for x in place.iter().flatten() {
            payload.extend_from_slice(&x.to_le_bytes());
        }
        payload.extend_from_slice(&[255, 51, 0, 255]);
        rows.data(&payload).unwrap();
        rows.commit(0, |_, snapshot, _, _| {
            let lit = render::shaded_at(snapshot, 64, 64).unwrap();
            let tinted = shade::Matter { base: [0.8, 0.5 * (51.0 / 255.0), 0.0], metallic: 1.0, roughness: 1.0 };
            close(lit[32 * 64 + 5], whole(tinted, up, 5), "a batch's row");
            Ok(())
        })
        .unwrap();

        // Each of these is refused and leaves the last version on show.
        for bad in [
            FinishParams { roughness: 1.5, ..plain.clone() },
            FinishParams { metallic: -0.1, ..plain.clone() },
            FinishParams { normal_scale: 17.0, ..plain.clone() },
            FinishParams { normal_scale: f32::NAN, ..plain.clone() },
            FinishParams { occlusion_strength: 2.0, ..plain.clone() },
            FinishParams { emissive: [f32::INFINITY, 0.0, 0.0], ..plain.clone() },
            FinishParams { base_colour: [1.5, 0.0, 0.0], ..plain.clone() },
            FinishParams { alpha: 1.5, ..plain.clone() },
            FinishParams { alpha: f32::NAN, ..plain.clone() },
            FinishParams { alpha_mode: 3, ..plain.clone() },
            FinishParams { alpha_cutoff: -0.1, ..plain.clone() },
        ] {
            assert_eq!(set(&mut s, 8, FINISH, bad), Err("invalid"));
        }
        let refuse = |s: &mut Session, reason: &str| {
            assert_eq!(s.commit(version, |_, _, _, _| panic!("a bad finish drawn")), Err(reason));
        };
        refuse(&mut s, "invalid");
        // A texture that is no texture node, and one on a mesh without
        // coordinates to read it at.
        set(&mut s, 8, FINISH, FinishParams { occlusion_texture: 1, ..plain.clone() }).unwrap();
        set(&mut s, 9, MODEL, ModelParams { geometry: 1, material: 8, world_from_mesh: place }).unwrap();
        refuse(&mut s, "invalid");
        set(&mut s, 8, FINISH, FinishParams { normal_texture: 3, ..plain.clone() }).unwrap();
        set(&mut s, 10, GEOMETRY_ASSET, GeometryAssetParams { hash: bare }).unwrap();
        set(&mut s, 9, MODEL, ModelParams { geometry: 10, material: 8, world_from_mesh: place }).unwrap();
        refuse(&mut s, "invalid");
    }

    #[test]
    fn a_model_draws_its_material_and_its_texture_by_hash() {
        let store = Store::new("texture");
        let uvs = [[0., 1.], [1., 1.], [1., 0.], [0., 0.]];
        let quad = store.put(
            &cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, Some(&uvs)).unwrap(),
        );
        let bare =
            store.put(&cook_geometry(&quad_positions(), &[[0, 1, 2], [0, 2, 3]], None, None).unwrap());
        // Two red texels then two green, at full strength: between the
        // centres of a pair the blend is that pair's colour alone.
        let (red, green) = ([255, 0, 0, 255], [0, 255, 0, 255]);
        let image = store.put(&cook_texture(4, 1, &[red, red, green, green].concat()).unwrap());
        let place = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];

        let mut s = Session::new(65_536).unwrap();
        s.set_assets(store.open());
        view(&mut s);
        set(&mut s, 1, GEOMETRY_ASSET, GeometryAssetParams { hash: quad }).unwrap();
        set(&mut s, 2, TEXTURE_ASSET, TextureAssetParams { hash: image }).unwrap();
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 2 }).unwrap();
        set(&mut s, 4, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: place }).unwrap();
        let mut graph_len = 0;
        s.commit(0, |_, snapshot, graph, _| {
            graph_len = graph.len();
            let placed = &snapshot.geometry[0];
            assert_eq!(placed.surface.reflectance, [0.5; 3]);
            assert_eq!(placed.texture.as_ref().unwrap().asset, image);
            // The quad spans x in [-2, 0]; the view is 64 pixels over [-2, 2].
            let lit = render::shaded_at(snapshot, 64, 64).unwrap();
            assert_eq!(lit[32 * 64 + 5], [0.5, 0., 0., 1.]); // x = -1.66, between the reds
            assert_eq!(lit[32 * 64 + 24], [0., 0.5, 0., 1.]); // x = -0.47, between the greens
            assert_eq!(lit[32 * 64 + 40], [1., 1., 1., 1.]); // past the quad
            // The path tracer colours the same points the same way.
            let traced = render::frame_at(snapshot, 64, 64).unwrap();
            for i in [32 * 64 + 5, 32 * 64 + 24] {
                assert!(traced[i].iter().zip(&lit[i]).all(|(a, b)| (a - b).abs() < 1e-4));
            }
            Ok(())
        })
        .unwrap();
        assert!(graph_len < 700, "{graph_len}");

        // Each of these fails its commit and leaves version 1 on show.
        let refuse = |s: &mut Session, reason: &str| {
            assert_eq!(s.commit(1, |_, _, _, _| panic!("bad model drawn")), Err(reason));
            assert_eq!(s.version, 1);
        };
        // A textured material on a geometry without UVs.
        set(&mut s, 5, GEOMETRY_ASSET, GeometryAssetParams { hash: bare }).unwrap();
        set(&mut s, 6, MODEL, ModelParams { geometry: 5, material: 3, world_from_mesh: place }).unwrap();
        refuse(&mut s, "invalid");
        // A material naming a node that is not a texture.
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.5; 3], base_colour_texture: 1 }).unwrap();
        refuse(&mut s, "invalid");
        // A model naming a material that is not there.
        set(&mut s, 6, MODEL, ModelParams { geometry: 1, material: 99, world_from_mesh: place }).unwrap();
        refuse(&mut s, "invalid");
        // A base colour out of range, and a flat transform.
        assert_eq!(
            set(&mut s, 7, MATERIAL, MaterialParams { base_colour: [1.5, 0., 0.], base_colour_texture: 0 }),
            Err("invalid")
        );
        refuse(&mut s, "invalid");
        assert_eq!(
            set(&mut s, 6, MODEL, ModelParams { geometry: 1, material: 3, world_from_mesh: [[0.; 4]; 3] }),
            Err("invalid")
        );
        refuse(&mut s, "invalid");

        // Textures in the store are checked like geometry.
        let mut cooked = cook_texture(2, 1, &[0; 8]).unwrap();
        cooked.push(0);
        let long = store.put(&cooked);
        cooked.truncate(COOKED_TEXTURE_HEADER + 4);
        let short = store.put(&cooked);
        let mut odd = cook_texture(1, 1, &[0; 4]).unwrap();
        odd[20] = 9; // an unknown texel format
        let odd = store.put(&odd);
        for hash in [long, short, odd] {
            assert_eq!(set(&mut s, 8, TEXTURE_ASSET, TextureAssetParams { hash }), Err("invalid"));
            refuse(&mut s, "invalid");
        }
        assert_eq!(set(&mut s, 8, TEXTURE_ASSET, TextureAssetParams { hash: [3; 32] }), Err("unavailable"));
        refuse(&mut s, "unavailable");
        assert!(cook_texture(0, 1, &[]).is_err() && cook_texture(2, 2, &[0; 15]).is_err());
        // A texture larger than the grant is refused by size.
        let big = store.put(&cook_texture(256, 256, &vec![7; 256 * 256 * 4]).unwrap());
        assert_eq!(set(&mut s, 8, TEXTURE_ASSET, TextureAssetParams { hash: big }), Err("capacity"));
        refuse(&mut s, "capacity");

        // An untextured material draws its colour alone.
        set(&mut s, 3, MATERIAL, MaterialParams { base_colour: [0.25; 3], base_colour_texture: 0 }).unwrap();
        assert_eq!(s.commit(1, |_, snapshot, _, _| {
            assert!(snapshot.geometry[0].texture.is_none());
            assert_eq!(render::shaded_at(snapshot, 64, 64).unwrap()[32 * 64 + 5], [0.25, 0.25, 0.25, 1.]);
            Ok(())
        }), Ok(2));
    }

    #[test]
    fn limits_report_the_grant_and_the_fixed_bounds() {
        let s = Session::new(123_456).unwrap();
        let wire = s.limits().to_wire();
        assert_eq!(wire.len(), LIMITS_WIRE);
        assert_eq!(u32::from_le_bytes(wire[..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wire[4..8].try_into().unwrap()), MAX_RECORD as u32);
        assert_eq!(u64::from_le_bytes(wire[8..16].try_into().unwrap()), 123_456);
        assert_eq!(u32::from_le_bytes(wire[20..24].try_into().unwrap()), MAX_GEOMETRY_TRIANGLES);
        assert_eq!(u32::from_le_bytes(wire[24..28].try_into().unwrap()), MAX_EXTENT as u32);
        assert!(Session::new(MAX_SCENE_BYTES + 1).is_err());
        assert_eq!(Limits::from_wire(&wire), Some(s.limits()));
        assert_eq!(Limits::from_wire(&wire[..27]), None);
        let mut other = wire;
        other[0] = 2;
        assert_eq!(Limits::from_wire(&other), None);
    }

    #[test]
    fn clusters_into_texels_matches_clusters_on_crowded_96_light_scene() {
        let camera = PhysicalCameraParams {
            origin: [0.0, 2.0, 8.0],
            lower_left: [-1.0, 1.0, 7.0],
            horizontal: [2.0, 0.0, 0.0],
            vertical: [0.0, 2.0, 0.0],
        };
        let mut lights = Vec::new();
        for i in 0..96usize {
            let a = (i as f32) * 0.27;
            let r = 1.5 + (i % 7) as f32 * 0.6;
            lights.push(LightParams {
                position: [a.cos() * r, 1.0 + ((i % 5) as f32) * 0.4, -2.0 + a.sin() * r],
                power: [20.0 + (i as f32), 15.0, 10.0],
                range: 18.0,
                spot: 0,
                direction: [0.0, -1.0, 0.0],
                cone: [0.0, 0.0],
                shadow: 0,
            });
        }
        let snap = Snapshot {
            surfaces: Vec::new(),
            geometry: Vec::new(),
            camera,
            environment: PhysicalEnvironmentParams { radiance: [0.1; 3] },
            sun: None,
            emitters: Vec::new(),
            lights,
        };

        let cl = clusters(&snap);
        assert!(cl.left_out > 0, "96 overlapping lights must crowd cells");
        assert_eq!(cl.cells.len(), CELLS[0] * CELLS[1] * CELLS[2]);

        let mut texels = vec![0xAA; 17]; // dirty pre-existing buffer must be overwritten cleanly
        let left_out = clusters_into_texels(&snap, &mut texels);
        assert_eq!(left_out, cl.left_out);
        assert_eq!(texels.len(), cl.cells.len() * CLUSTER_TEXEL_ROW_BYTES);

        for (i, cell) in cl.cells.iter().enumerate() {
            let row = &texels[i * CLUSTER_TEXEL_ROW_BYTES..(i + 1) * CLUSTER_TEXEL_ROW_BYTES];
            assert_eq!(row[0] as usize, cell.len());
            assert_eq!(&row[1..1 + cell.len()], cell.as_slice());
            assert!(row[1 + cell.len()..].iter().all(|&b| b == 0));
        }
    }
}
