//! Wire request/response messages and Device-equivalent data structures.
//!
//! Covers all 20 client-to-executor requests and 11 executor-to-client
//! responses, including row-striped readbacks (`ReadColour`, `ReadVisibility`,
//! `ReadShown`), chunked uploads (`CreateBuffer`+`WriteBuffer`,
//! `CreateTexture`+`UploadTextureChunk`), depth pre-pass (`depth_only`,
//! `depth_equal`, `depth_prepass`), and hardware GPU timestamps (`GpuParts`,
//! `GpuTimestampInfo`).

use std::io::{Read, Write};

use crate::aot::AotCatalogEntry;
use crate::error::{ProtoError, Result};
use crate::framing::{
    decode_header, encode_header, read_frame, write_frame, Opcode, Reader, Writer,
};
use crate::shader::{ShaderRef, ShaderStage, ShaderTarget};
use crate::{
    FRAME_HEADER_BYTES, MAX_AOT_ENTRIES, MAX_DRAWS, MAX_DRAW_CONSTANTS, MAX_FRAME_BYTES,
    MAX_FRAME_CONSTANTS, MAX_LIGHT_TABLE, MAX_MIP_LEVELS, MAX_PIPELINES, MAX_SPOT_SHADOWS,
    MAX_STRING_BYTES, TEXTURE_GROUP_LEN,
};

/// Server supports the `show` presentation pass.
pub const CAP_SHOW: u32 = 1 << 0;
/// Server supports `ExportShare` with shared memory / DMA-BUF descriptor export.
pub const CAP_EXPORT_SHARE: u32 = 1 << 1;
/// Server supports hardware GPU timestamp queries.
pub const CAP_TIMESTAMPS: u32 = 1 << 2;
/// Server is running the host CPU/software backend (`--backend cpu`).
pub const CAP_CPU_BACKEND: u32 = 1 << 3;
/// Server supports zero-reallocation `SetRenderScale` and `GetTargetBudget`.
pub const CAP_DYNAMIC_RENDER_SCALE: u32 = 1 << 4;
/// Server supports Step 1.4 Visibility Buffer + tile-classified compute shading (`SetVisbuf`).
pub const CAP_VISBUF: u32 = 1 << 5;
/// Server supports source-hash lookup (`LookupShader` + `ShaderRef::CachedSource`)
/// for warm cross-launch reuse of custom app shaders (Finding 3).
pub const CAP_SHADER_SOURCE_CACHE: u32 = 1 << 6;

/// §5 System quality preference from Curia / `gpu-brokerd` (`gpu-policy.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum QualityBias {
    Fidelity = 0,
    Balanced = 1,
    Responsive = 2,
    Fixed = 3,
}

impl QualityBias {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Fidelity),
            1 => Ok(Self::Balanced),
            2 => Ok(Self::Responsive),
            3 => Ok(Self::Fixed),
            other => Err(ProtoError::InvalidTag {
                what: "QualityBias",
                value: u32::from(other),
            }),
        }
    }
}

/// Thermal headroom tier reported by ABI v3 `QUERY_TELEMETRY` / `gpu-brokerd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ThermalTier {
    Nominal = 0,
    Warm = 1,
    Throttling = 2,
    Critical = 3,
}

impl ThermalTier {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Nominal),
            1 => Ok(Self::Warm),
            2 => Ok(Self::Throttling),
            3 => Ok(Self::Critical),
            other => Err(ProtoError::InvalidTag {
                what: "ThermalTier",
                value: u32::from(other),
            }),
        }
    }
}

/// Maximum valid `TargetBudget::target_frame_us` (1 second = 1 Hz floor).
pub const MAX_TARGET_FRAME_US: u32 = 1_000_000;

/// Per-frame timing budget, user quality bias, and live GPU thermal headroom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetBudget {
    /// Target frame time in microseconds (`0` = match display / VRR, max `1_000_000`).
    pub target_frame_us: u32,
    pub quality_bias: QualityBias,
    pub thermal_tier: ThermalTier,
}

impl Default for TargetBudget {
    fn default() -> Self {
        Self {
            target_frame_us: 0,
            quality_bias: QualityBias::Fixed,
            thermal_tier: ThermalTier::Nominal,
        }
    }
}

impl TargetBudget {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        if self.target_frame_us > MAX_TARGET_FRAME_US {
            return Err(ProtoError::CapExceeded {
                what: "TargetBudget.target_frame_us",
                got: u64::from(self.target_frame_us),
                max: u64::from(MAX_TARGET_FRAME_US),
            });
        }
        w.write_u32(self.target_frame_us)?;
        w.write_u8(self.quality_bias as u8)?;
        w.write_u8(self.thermal_tier as u8)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let target_frame_us = r.read_u32()?;
        if target_frame_us > MAX_TARGET_FRAME_US {
            return Err(ProtoError::CapExceeded {
                what: "TargetBudget.target_frame_us",
                got: u64::from(target_frame_us),
                max: u64::from(MAX_TARGET_FRAME_US),
            });
        }
        let quality_bias = QualityBias::from_u8(r.read_u8()?)?;
        let thermal_tier = ThermalTier::from_u8(r.read_u8()?)?;
        Ok(Self {
            target_frame_us,
            quality_bias,
            thermal_tier,
        })
    }

    /// Encode the 8-byte sealed-memfd tail appended after `(key[32] || key_gen_le[8])`:
    /// `target_frame_us_le[4] || quality_bias[1] || thermal_tier[1] || reserved[2] = [0, 0]`.
    pub fn encode_sealed_tail(&self) -> Result<[u8; 8]> {
        if self.target_frame_us > MAX_TARGET_FRAME_US {
            return Err(ProtoError::CapExceeded {
                what: "TargetBudget.target_frame_us",
                got: u64::from(self.target_frame_us),
                max: u64::from(MAX_TARGET_FRAME_US),
            });
        }
        let us = self.target_frame_us.to_le_bytes();
        Ok([
            us[0],
            us[1],
            us[2],
            us[3],
            self.quality_bias as u8,
            self.thermal_tier as u8,
            0,
            0,
        ])
    }

    /// Decode and strictly validate the 8-byte sealed-memfd tail.
    /// Fails closed on `target_frame_us > MAX_TARGET_FRAME_US`, invalid enum tags,
    /// or non-zero reserved bytes.
    pub fn decode_sealed_tail(bytes: &[u8; 8]) -> Result<Self> {
        let target_frame_us = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if target_frame_us > MAX_TARGET_FRAME_US {
            return Err(ProtoError::CapExceeded {
                what: "TargetBudget.target_frame_us",
                got: u64::from(target_frame_us),
                max: u64::from(MAX_TARGET_FRAME_US),
            });
        }
        let quality_bias = QualityBias::from_u8(bytes[4])?;
        let thermal_tier = ThermalTier::from_u8(bytes[5])?;
        if bytes[6] != 0 || bytes[7] != 0 {
            return Err(ProtoError::InvalidTag {
                what: "TargetBudget.reserved",
                value: u32::from(u16::from_le_bytes([bytes[6], bytes[7]])),
            });
        }
        Ok(Self {
            target_frame_us,
            quality_bias,
            thermal_tier,
        })
    }
}

/// Buffer usage class matching `ludus-render::device::BufferUse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BufferUse {
    Vertex = 1,
    Index = 2,
    Rows = 3,
    Joints = 4,
    Own = 5,
}

impl BufferUse {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Vertex),
            2 => Ok(Self::Index),
            3 => Ok(Self::Rows),
            4 => Ok(Self::Joints),
            5 => Ok(Self::Own),
            other => Err(ProtoError::InvalidTag {
                what: "BufferUse",
                value: u32::from(other),
            }),
        }
    }
}

/// Colour attachment blend mode matching `ludus-render::device::Blend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BlendMode {
    Add = 1,
    Over = 2,
}

impl BlendMode {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Add),
            2 => Ok(Self::Over),
            other => Err(ProtoError::InvalidTag {
                what: "BlendMode",
                value: u32::from(other),
            }),
        }
    }
}

/// Target readback profile matching `ludus-render::device::Readback`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ReadbackMode {
    Check = 1,
    Shown = 2,
}

impl ReadbackMode {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Check),
            2 => Ok(Self::Shown),
            other => Err(ProtoError::InvalidTag {
                what: "ReadbackMode",
                value: u32::from(other),
            }),
        }
    }
}

/// Render target exported by `Request::ExportShare`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ShareTarget {
    Shown = 1,
    Colour = 2,
}

impl ShareTarget {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Shown),
            2 => Ok(Self::Colour),
            other => Err(ProtoError::InvalidTag {
                what: "ShareTarget",
                value: u32::from(other),
            }),
        }
    }
}

/// Pixel format of an exported shared image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ShareFormat {
    Rgba8Unorm = 1,
    Rgba32F = 2,
}

impl ShareFormat {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Rgba8Unorm),
            2 => Ok(Self::Rgba32F),
            other => Err(ProtoError::InvalidTag {
                what: "ShareFormat",
                value: u32::from(other),
            }),
        }
    }
}

/// Hardware GPU timestamp capabilities and positive-control calibration ratio.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuTimestampInfo {
    pub valid_bits: u32,
    pub period_ns: f32,
    pub calibration_ratio: Option<f64>,
}

impl GpuTimestampInfo {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u32(self.valid_bits)?;
        w.write_f32(self.period_ns)?;
        w.write_option(&self.calibration_ratio, |w, &r| w.write_f64(r))
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let valid_bits = r.read_u32()?;
        let period_ns = r.read_f32()?;
        let calibration_ratio = r.read_option(|r| r.read_f64())?;
        Ok(Self {
            valid_bits,
            period_ns,
            calibration_ratio,
        })
    }
}

/// Hardware GPU pass durations in microseconds: `(count, [p10, median, p90])`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuParts {
    pub shadow: (u64, [u64; 3]),
    pub depth_prepass: (u64, [u64; 3]),
    pub scene_colour: (u64, [u64; 3]),
    pub show: (u64, [u64; 3]),
}

impl GpuParts {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        write_timing_stat(w, self.shadow)?;
        write_timing_stat(w, self.depth_prepass)?;
        write_timing_stat(w, self.scene_colour)?;
        write_timing_stat(w, self.show)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            shadow: read_timing_stat(r)?,
            depth_prepass: read_timing_stat(r)?,
            scene_colour: read_timing_stat(r)?,
            show: read_timing_stat(r)?,
        })
    }
}

/// Pipeline creation description mirroring `ludus-render::device::PipelineDesc`,
/// replacing raw SPIR-V with pre-compiled `ShaderRef`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineCreateDesc {
    pub vertex: ShaderRef,
    pub fragment: Option<ShaderRef>,
    pub vertex_stride: u32,
    pub uv_offset: Option<u32>,
    pub normal_offset: Option<u32>,
    pub draw_constants: u32,
    pub rows: bool,
    pub skin_offset: Option<u32>,
    pub blend: Option<BlendMode>,
    pub show: bool,
    pub own: bool,
    pub finish: bool,
    pub cut: bool,
    pub depth_only: bool,
    pub depth_equal: bool,
}

impl PipelineCreateDesc {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        self.vertex.encode(w)?;
        w.write_option(&self.fragment, |w, sr| sr.encode(w))?;
        w.write_u32(self.vertex_stride)?;
        w.write_option(&self.uv_offset, |w, &v| w.write_u32(v))?;
        w.write_option(&self.normal_offset, |w, &v| w.write_u32(v))?;
        w.write_u32(self.draw_constants)?;
        w.write_bool(self.rows)?;
        w.write_option(&self.skin_offset, |w, &v| w.write_u32(v))?;
        w.write_option(&self.blend, |w, &b| w.write_u8(b as u8))?;
        w.write_bool(self.show)?;
        w.write_bool(self.own)?;
        w.write_bool(self.finish)?;
        w.write_bool(self.cut)?;
        w.write_bool(self.depth_only)?;
        w.write_bool(self.depth_equal)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let vertex = ShaderRef::decode(r)?;
        let fragment = r.read_option(ShaderRef::decode)?;
        let vertex_stride = r.read_u32()?;
        let uv_offset = r.read_option(|r| r.read_u32())?;
        let normal_offset = r.read_option(|r| r.read_u32())?;
        let draw_constants = r.read_u32()?;
        let rows = r.read_bool()?;
        let skin_offset = r.read_option(|r| r.read_u32())?;
        let blend = r.read_option(|r| BlendMode::from_u8(r.read_u8()?))?;
        let show = r.read_bool()?;
        let own = r.read_bool()?;
        let finish = r.read_bool()?;
        let cut = r.read_bool()?;
        let depth_only = r.read_bool()?;
        let depth_equal = r.read_bool()?;
        Ok(Self {
            vertex,
            fragment,
            vertex_stride,
            uv_offset,
            normal_offset,
            draw_constants,
            rows,
            skin_offset,
            blend,
            show,
            own,
            finish,
            cut,
            depth_only,
            depth_equal,
        })
    }
}

/// Instanced row buffer slice (`ludus-render::device::Rows`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowsDesc {
    pub buffer: u32,
    pub first: u32,
    pub count: u32,
}

impl RowsDesc {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u32(self.buffer)?;
        w.write_u32(self.first)?;
        w.write_u32(self.count)
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            buffer: r.read_u32()?,
            first: r.read_u32()?,
            count: r.read_u32()?,
        })
    }
}

/// Single indexed draw command (`ludus-render::device::Draw`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawDesc {
    pub vertices: u32,
    pub indices: u32,
    pub index_count: u32,
    pub constants: Vec<u8>,
    pub texture: Option<u32>,
    pub pipeline: Option<u32>,
    pub rows: Option<RowsDesc>,
    pub joints: Option<u32>,
    pub own: Option<u32>,
}

impl DrawDesc {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u32(self.vertices)?;
        w.write_u32(self.indices)?;
        w.write_u32(self.index_count)?;
        w.write_bytes_capped(&self.constants, MAX_DRAW_CONSTANTS, "draw.constants")?;
        w.write_option(&self.texture, |w, &v| w.write_u32(v))?;
        w.write_option(&self.pipeline, |w, &v| w.write_u32(v))?;
        w.write_option(&self.rows, |w, rd| rd.encode(w))?;
        w.write_option(&self.joints, |w, &v| w.write_u32(v))?;
        w.write_option(&self.own, |w, &v| w.write_u32(v))
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let vertices = r.read_u32()?;
        let indices = r.read_u32()?;
        let index_count = r.read_u32()?;
        let constants = r.read_bytes_capped(MAX_DRAW_CONSTANTS, "draw.constants")?;
        let texture = r.read_option(|r| r.read_u32())?;
        let pipeline = r.read_option(|r| r.read_u32())?;
        let rows = r.read_option(RowsDesc::decode)?;
        let joints = r.read_option(|r| r.read_u32())?;
        let own = r.read_option(|r| r.read_u32())?;
        Ok(Self {
            vertices,
            indices,
            index_count,
            constants,
            texture,
            pipeline,
            rows,
            joints,
            own,
        })
    }
}

/// Scene light grid table and optional spot shadow maps (`ludus-render::device::Lights`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LightsDesc {
    pub table: Vec<u8>,
    pub cells: u32,
    pub shadows: [Option<u32>; MAX_SPOT_SHADOWS],
}

impl LightsDesc {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_bytes_capped(&self.table, MAX_LIGHT_TABLE, "lights.table")?;
        w.write_u32(self.cells)?;
        for slot in &self.shadows {
            w.write_option(slot, |w, &v| w.write_u32(v))?;
        }
        Ok(())
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let table = r.read_bytes_capped(MAX_LIGHT_TABLE, "lights.table")?;
        let cells = r.read_u32()?;
        let mut shadows = [None; MAX_SPOT_SHADOWS];
        for slot in &mut shadows {
            *slot = r.read_option(|r| r.read_u32())?;
        }
        Ok(Self {
            table,
            cells,
            shadows,
        })
    }
}

/// Full shadow or scene render pass (`ludus-render::device::Pass` + `depth_prepass`).
#[derive(Debug, Clone, PartialEq)]
pub struct PassDesc {
    pub pipeline: u32,
    pub shadow: u32,
    pub clear: [f32; 4],
    pub frame_constants: Vec<u8>,
    pub depth_prepass: Vec<DrawDesc>,
    pub draws: Vec<DrawDesc>,
    pub show: Option<Box<DrawDesc>>,
    pub lights: Option<LightsDesc>,
    pub far_shadows: [Option<u32>; 2],
}

impl PassDesc {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        let total_draws = self
            .draws
            .len()
            .checked_add(self.depth_prepass.len())
            .ok_or(ProtoError::ArithmeticOverflow("pass total draws"))?;
        if total_draws > MAX_DRAWS {
            return Err(ProtoError::CapExceeded {
                what: "pass draws",
                got: total_draws as u64,
                max: MAX_DRAWS as u64,
            });
        }
        w.write_u32(self.pipeline)?;
        w.write_u32(self.shadow)?;
        for &c in &self.clear {
            w.write_f32(c)?;
        }
        w.write_bytes_capped(
            &self.frame_constants,
            MAX_FRAME_CONSTANTS,
            "pass.frame_constants",
        )?;
        w.write_vec_capped(
            &self.depth_prepass,
            MAX_DRAWS,
            "pass.depth_prepass",
            |w, d| d.encode(w),
        )?;
        w.write_vec_capped(&self.draws, MAX_DRAWS, "pass.draws", |w, d| d.encode(w))?;
        w.write_option(&self.show, |w, d| d.encode(w))?;
        w.write_option(&self.lights, |w, l| l.encode(w))?;
        w.write_option(&self.far_shadows[0], |w, &v| w.write_u32(v))?;
        w.write_option(&self.far_shadows[1], |w, &v| w.write_u32(v))
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let pipeline = r.read_u32()?;
        let shadow = r.read_u32()?;
        let clear = [r.read_f32()?, r.read_f32()?, r.read_f32()?, r.read_f32()?];
        let frame_constants = r.read_bytes_capped(MAX_FRAME_CONSTANTS, "pass.frame_constants")?;
        // Minimum encoded DrawDesc is 21 bytes (3*u32 + 4B len + 5*bool).
        let depth_prepass =
            r.read_vec_capped(MAX_DRAWS, 21, "pass.depth_prepass", DrawDesc::decode)?;
        let remaining_draws = MAX_DRAWS - depth_prepass.len();
        let draws = r.read_vec_capped(remaining_draws, 21, "pass.draws", DrawDesc::decode)?;
        let show = r.read_option(|r| Ok(Box::new(DrawDesc::decode(r)?)))?;
        let lights = r.read_option(LightsDesc::decode)?;
        let far_shadows = [
            r.read_option(|r| r.read_u32())?,
            r.read_option(|r| r.read_u32())?,
        ];
        Ok(Self {
            pipeline,
            shadow,
            clear,
            frame_constants,
            depth_prepass,
            draws,
            show,
            lights,
            far_shadows,
        })
    }
}

/// Client-to-executor wire request (20 ops).
///
/// Raw SPIR-V is structurally unrepresentable in `Request`.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Handshake {
        client_version: u16,
        width: u32,
        height: u32,
        flags: u32,
    },
    CreateBuffer {
        id: u32,
        usage: BufferUse,
        total_bytes: u64,
        data: Vec<u8>,
    },
    WriteBuffer {
        id: u32,
        offset: u64,
        data: Vec<u8>,
    },
    DestroyBuffer {
        id: u32,
    },
    CreateTexture {
        id: u32,
        plain: bool,
        levels: Vec<(u32, u32)>,
        data: Vec<u8>,
    },
    UploadTextureChunk {
        id: u32,
        offset: u64,
        data: Vec<u8>,
    },
    CreateTextureGroup {
        id: u32,
        members: [Option<u32>; TEXTURE_GROUP_LEN],
    },
    DestroyTexture {
        id: u32,
    },
    CreateShadowTarget {
        id: u32,
        side: u32,
    },
    LoadCompiledPipeline {
        id: u32,
        desc: Box<PipelineCreateDesc>,
    },
    MakeReady {
        pipelines: Vec<u32>,
        showing: bool,
    },
    SetReadback {
        mode: ReadbackMode,
    },
    RenderPass {
        pass: Box<PassDesc>,
    },
    ReadColour {
        start_row: u32,
        row_count: u32,
    },
    ReadVisibility {
        start_row: u32,
        row_count: u32,
    },
    ReadShown {
        start_row: u32,
        row_count: u32,
    },
    ExportShare {
        target: ShareTarget,
    },
    SetTiming {
        enabled: bool,
        calibrate_gpu: bool,
    },
    GetTiming,
    Shutdown,
    GetTargetBudget,
    SetRenderScale {
        render_width: u32,
        render_height: u32,
    },
    SetVisbuf {
        enabled: bool,
    },
    LookupShader {
        stage: ShaderStage,
        source_spirv_sha256: [u8; 32],
        vertex_layout_hash: [u8; 32],
        mrt_remap: [u8; 4],
        compiler_version: u32,
    },
}

impl Request {
    /// Return the wire `Opcode` for this request.
    pub fn opcode(&self) -> Opcode {
        match self {
            Request::Handshake { .. } => Opcode::Handshake,
            Request::CreateBuffer { .. } => Opcode::CreateBuffer,
            Request::WriteBuffer { .. } => Opcode::WriteBuffer,
            Request::DestroyBuffer { .. } => Opcode::DestroyBuffer,
            Request::CreateTexture { .. } => Opcode::CreateTexture,
            Request::UploadTextureChunk { .. } => Opcode::UploadTextureChunk,
            Request::CreateTextureGroup { .. } => Opcode::CreateTextureGroup,
            Request::DestroyTexture { .. } => Opcode::DestroyTexture,
            Request::CreateShadowTarget { .. } => Opcode::CreateShadowTarget,
            Request::LoadCompiledPipeline { .. } => Opcode::LoadCompiledPipeline,
            Request::MakeReady { .. } => Opcode::MakeReady,
            Request::SetReadback { .. } => Opcode::SetReadback,
            Request::RenderPass { .. } => Opcode::RenderPass,
            Request::ReadColour { .. } => Opcode::ReadColour,
            Request::ReadVisibility { .. } => Opcode::ReadVisibility,
            Request::ReadShown { .. } => Opcode::ReadShown,
            Request::ExportShare { .. } => Opcode::ExportShare,
            Request::SetTiming { .. } => Opcode::SetTiming,
            Request::GetTiming => Opcode::GetTiming,
            Request::Shutdown => Opcode::Shutdown,
            Request::GetTargetBudget => Opcode::GetTargetBudget,
            Request::SetRenderScale { .. } => Opcode::SetRenderScale,
            Request::SetVisbuf { .. } => Opcode::SetVisbuf,
            Request::LookupShader { .. } => Opcode::LookupShader,
        }
    }

    /// Encode this request's payload (without the 12-byte header).
    pub fn encode_payload(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        match self {
            Request::Handshake {
                client_version,
                width,
                height,
                flags,
            } => {
                w.write_u16(*client_version)?;
                w.write_u32(*width)?;
                w.write_u32(*height)?;
                w.write_u32(*flags)?;
            }
            Request::CreateBuffer {
                id,
                usage,
                total_bytes,
                data,
            } => {
                w.write_u32(*id)?;
                w.write_u8(*usage as u8)?;
                w.write_u64(*total_bytes)?;
                w.write_bytes_capped(data, MAX_FRAME_BYTES, "create_buffer.data")?;
            }
            Request::WriteBuffer { id, offset, data } => {
                w.write_u32(*id)?;
                w.write_u64(*offset)?;
                w.write_bytes_capped(data, MAX_FRAME_BYTES, "write_buffer.data")?;
            }
            Request::DestroyBuffer { id } => {
                w.write_u32(*id)?;
            }
            Request::CreateTexture {
                id,
                plain,
                levels,
                data,
            } => {
                w.write_u32(*id)?;
                w.write_bool(*plain)?;
                w.write_vec_capped(levels, MAX_MIP_LEVELS, "create_texture.levels", |w, &(tw, th)| {
                    w.write_u32(tw)?;
                    w.write_u32(th)
                })?;
                w.write_bytes_capped(data, MAX_FRAME_BYTES, "create_texture.data")?;
            }
            Request::UploadTextureChunk { id, offset, data } => {
                w.write_u32(*id)?;
                w.write_u64(*offset)?;
                w.write_bytes_capped(data, MAX_FRAME_BYTES, "upload_texture_chunk.data")?;
            }
            Request::CreateTextureGroup { id, members } => {
                w.write_u32(*id)?;
                for slot in members {
                    w.write_option(slot, |w, &tid| w.write_u32(tid))?;
                }
            }
            Request::DestroyTexture { id } => {
                w.write_u32(*id)?;
            }
            Request::CreateShadowTarget { id, side } => {
                w.write_u32(*id)?;
                w.write_u32(*side)?;
            }
            Request::LoadCompiledPipeline { id, desc } => {
                w.write_u32(*id)?;
                desc.encode(&mut w)?;
            }
            Request::MakeReady { pipelines, showing } => {
                w.write_vec_capped(pipelines, MAX_PIPELINES, "make_ready.pipelines", |w, &pid| {
                    w.write_u32(pid)
                })?;
                w.write_bool(*showing)?;
            }
            Request::SetReadback { mode } => {
                w.write_u8(*mode as u8)?;
            }
            Request::RenderPass { pass } => {
                pass.encode(&mut w)?;
            }
            Request::ReadColour {
                start_row,
                row_count,
            }
            | Request::ReadVisibility {
                start_row,
                row_count,
            }
            | Request::ReadShown {
                start_row,
                row_count,
            } => {
                w.write_u32(*start_row)?;
                w.write_u32(*row_count)?;
            }
            Request::ExportShare { target } => {
                w.write_u8(*target as u8)?;
            }
            Request::SetTiming {
                enabled,
                calibrate_gpu,
            } => {
                w.write_bool(*enabled)?;
                w.write_bool(*calibrate_gpu)?;
            }
            Request::GetTiming | Request::Shutdown | Request::GetTargetBudget => {}
            Request::SetRenderScale {
                render_width,
                render_height,
            } => {
                w.write_u32(*render_width)?;
                w.write_u32(*render_height)?;
            }
            Request::SetVisbuf { enabled } => {
                w.write_bool(*enabled)?;
            }
            Request::LookupShader {
                stage,
                source_spirv_sha256,
                vertex_layout_hash,
                mrt_remap,
                compiler_version,
            } => {
                w.write_u8(*stage as u8)?;
                w.write_raw(source_spirv_sha256)?;
                w.write_raw(vertex_layout_hash)?;
                w.write_raw(mrt_remap)?;
                w.write_u32(*compiler_version)?;
            }
        }
        Ok(w.into_bytes())
    }

    /// Encode this request as a complete 12-byte header + payload frame.
    pub fn encode_frame(&self) -> Result<Vec<u8>> {
        let payload = self.encode_payload()?;
        let hdr = encode_header(self.opcode(), payload.len())?;
        let total = FRAME_HEADER_BYTES
            .checked_add(payload.len())
            .ok_or(ProtoError::ArithmeticOverflow("request frame length"))?;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// Decode a request payload given its validated header `Opcode`.
    pub fn decode_payload(op: Opcode, payload: &[u8]) -> Result<Self> {
        if !op.is_request() {
            return Err(ProtoError::UnknownOpcode(op as u16));
        }
        let mut r = Reader::new(payload);
        let req = match op {
            Opcode::Handshake => Request::Handshake {
                client_version: r.read_u16()?,
                width: r.read_u32()?,
                height: r.read_u32()?,
                flags: r.read_u32()?,
            },
            Opcode::CreateBuffer => Request::CreateBuffer {
                id: r.read_u32()?,
                usage: BufferUse::from_u8(r.read_u8()?)?,
                total_bytes: r.read_u64()?,
                data: r.read_bytes_capped(MAX_FRAME_BYTES, "create_buffer.data")?,
            },
            Opcode::WriteBuffer => Request::WriteBuffer {
                id: r.read_u32()?,
                offset: r.read_u64()?,
                data: r.read_bytes_capped(MAX_FRAME_BYTES, "write_buffer.data")?,
            },
            Opcode::DestroyBuffer => Request::DestroyBuffer { id: r.read_u32()? },
            Opcode::CreateTexture => Request::CreateTexture {
                id: r.read_u32()?,
                plain: r.read_bool()?,
                levels: r.read_vec_capped(MAX_MIP_LEVELS, 8, "create_texture.levels", |r| {
                    Ok((r.read_u32()?, r.read_u32()?))
                })?,
                data: r.read_bytes_capped(MAX_FRAME_BYTES, "create_texture.data")?,
            },
            Opcode::UploadTextureChunk => Request::UploadTextureChunk {
                id: r.read_u32()?,
                offset: r.read_u64()?,
                data: r.read_bytes_capped(MAX_FRAME_BYTES, "upload_texture_chunk.data")?,
            },
            Opcode::CreateTextureGroup => {
                let id = r.read_u32()?;
                let mut members = [None; TEXTURE_GROUP_LEN];
                for slot in &mut members {
                    *slot = r.read_option(|r| r.read_u32())?;
                }
                Request::CreateTextureGroup { id, members }
            }
            Opcode::DestroyTexture => Request::DestroyTexture { id: r.read_u32()? },
            Opcode::CreateShadowTarget => Request::CreateShadowTarget {
                id: r.read_u32()?,
                side: r.read_u32()?,
            },
            Opcode::LoadCompiledPipeline => Request::LoadCompiledPipeline {
                id: r.read_u32()?,
                desc: Box::new(PipelineCreateDesc::decode(&mut r)?),
            },
            Opcode::MakeReady => Request::MakeReady {
                pipelines: r.read_vec_capped(MAX_PIPELINES, 4, "make_ready.pipelines", |r| {
                    r.read_u32()
                })?,
                showing: r.read_bool()?,
            },
            Opcode::SetReadback => Request::SetReadback {
                mode: ReadbackMode::from_u8(r.read_u8()?)?,
            },
            Opcode::RenderPass => Request::RenderPass {
                pass: Box::new(PassDesc::decode(&mut r)?),
            },
            Opcode::ReadColour => Request::ReadColour {
                start_row: r.read_u32()?,
                row_count: r.read_u32()?,
            },
            Opcode::ReadVisibility => Request::ReadVisibility {
                start_row: r.read_u32()?,
                row_count: r.read_u32()?,
            },
            Opcode::ReadShown => Request::ReadShown {
                start_row: r.read_u32()?,
                row_count: r.read_u32()?,
            },
            Opcode::ExportShare => Request::ExportShare {
                target: ShareTarget::from_u8(r.read_u8()?)?,
            },
            Opcode::SetTiming => Request::SetTiming {
                enabled: r.read_bool()?,
                calibrate_gpu: r.read_bool()?,
            },
            Opcode::GetTiming => Request::GetTiming,
            Opcode::Shutdown => Request::Shutdown,
            Opcode::GetTargetBudget => Request::GetTargetBudget,
            Opcode::SetRenderScale => Request::SetRenderScale {
                render_width: r.read_u32()?,
                render_height: r.read_u32()?,
            },
            Opcode::SetVisbuf => Request::SetVisbuf {
                enabled: r.read_bool()?,
            },
            Opcode::LookupShader => Request::LookupShader {
                stage: ShaderStage::from_u8(r.read_u8()?)?,
                source_spirv_sha256: r.read_fixed::<32>()?,
                vertex_layout_hash: r.read_fixed::<32>()?,
                mrt_remap: r.read_fixed::<4>()?,
                compiler_version: r.read_u32()?,
            },
            _ => return Err(ProtoError::UnknownOpcode(op as u16)),
        };
        r.ensure_eof()?;
        Ok(req)
    }

    /// Validate header and decode a complete `AGNP` request frame slice.
    pub fn decode_frame(frame: &[u8]) -> Result<Self> {
        let hdr = decode_header(frame)?;
        let expected = FRAME_HEADER_BYTES
            .checked_add(hdr.len as usize)
            .ok_or(ProtoError::ArithmeticOverflow("request frame total"))?;
        if frame.len() < expected {
            return Err(ProtoError::Truncated {
                needed: expected,
                remaining: frame.len(),
            });
        }
        if frame.len() > expected {
            return Err(ProtoError::TrailingBytes(frame.len() - expected));
        }
        let payload = frame
            .get(FRAME_HEADER_BYTES..expected)
            .ok_or(ProtoError::Truncated {
                needed: expected,
                remaining: frame.len(),
            })?;
        Self::decode_payload(hdr.op, payload)
    }
}

/// Executor-to-client wire response (11 ops).
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Response {
    Ok,
    Handshake {
        server_version: u16,
        shader_target: ShaderTarget,
        caps_flags: u32,
        width: u32,
        height: u32,
        adapter_name: String,
        timestamp_info: Option<GpuTimestampInfo>,
        max_frame_bytes: u32,
        aot_catalog: Vec<AotCatalogEntry>,
    },
    MakeReady {
        pipelines_made: u64,
    },
    RenderPass {
        last_scene_us: Option<u64>,
        pipelines_made: u64,
    },
    ReadColour {
        start_row: u32,
        row_count: u32,
        row_stride_bytes: u32,
        data: Vec<u8>,
    },
    ReadVisibility {
        start_row: u32,
        row_count: u32,
        row_stride_bytes: u32,
        data: Vec<u8>,
    },
    ReadShown {
        start_row: u32,
        row_count: u32,
        row_stride_bytes: u32,
        data: Vec<u8>,
    },
    ExportShare {
        width: u32,
        height: u32,
        stride_bytes: u32,
        size_bytes: u64,
        format: ShareFormat,
        has_fd: bool,
    },
    SetTiming {
        timestamp_info: Option<GpuTimestampInfo>,
    },
    GetTiming {
        cpu_parts: Option<[(u64, [u64; 3]); 4]>,
        gpu_parts: Option<GpuParts>,
        timestamp_info: Option<GpuTimestampInfo>,
        last_scene_us: Option<u64>,
        pipelines_made: u64,
    },
    TargetBudget {
        budget: TargetBudget,
    },
    LookupShader {
        hit: bool,
    },
    Error {
        code: u16,
        message: String,
    },
}

impl Response {
    /// Return the wire `Opcode` for this response.
    pub fn opcode(&self) -> Opcode {
        match self {
            Response::Ok => Opcode::ReplyOk,
            Response::Handshake { .. } => Opcode::ReplyHandshake,
            Response::MakeReady { .. } => Opcode::ReplyMakeReady,
            Response::RenderPass { .. } => Opcode::ReplyRenderPass,
            Response::ReadColour { .. } => Opcode::ReplyReadColour,
            Response::ReadVisibility { .. } => Opcode::ReplyReadVisibility,
            Response::ReadShown { .. } => Opcode::ReplyReadShown,
            Response::ExportShare { .. } => Opcode::ReplyExportShare,
            Response::SetTiming { .. } => Opcode::ReplySetTiming,
            Response::GetTiming { .. } => Opcode::ReplyGetTiming,
            Response::TargetBudget { .. } => Opcode::ReplyTargetBudget,
            Response::LookupShader { .. } => Opcode::ReplyLookupShader,
            Response::Error { .. } => Opcode::ReplyError,
        }
    }

    /// Encode this response's payload (without the 12-byte header).
    pub fn encode_payload(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        match self {
            Response::Ok => {}
            Response::Handshake {
                server_version,
                shader_target,
                caps_flags,
                width,
                height,
                adapter_name,
                timestamp_info,
                max_frame_bytes,
                aot_catalog,
            } => {
                w.write_u16(*server_version)?;
                w.write_u8(*shader_target as u8)?;
                w.write_u32(*caps_flags)?;
                w.write_u32(*width)?;
                w.write_u32(*height)?;
                w.write_string_capped(adapter_name, MAX_STRING_BYTES, "handshake.adapter_name")?;
                w.write_option(timestamp_info, |w, info| info.encode(w))?;
                w.write_u32(*max_frame_bytes)?;
                w.write_vec_capped(aot_catalog, MAX_AOT_ENTRIES, "handshake.aot_catalog", |w, e| {
                    e.encode(w)
                })?;
            }
            Response::MakeReady { pipelines_made } => {
                w.write_u64(*pipelines_made)?;
            }
            Response::RenderPass {
                last_scene_us,
                pipelines_made,
            } => {
                w.write_option(last_scene_us, |w, &v| w.write_u64(v))?;
                w.write_u64(*pipelines_made)?;
            }
            Response::ReadColour {
                start_row,
                row_count,
                row_stride_bytes,
                data,
            }
            | Response::ReadVisibility {
                start_row,
                row_count,
                row_stride_bytes,
                data,
            }
            | Response::ReadShown {
                start_row,
                row_count,
                row_stride_bytes,
                data,
            } => {
                w.write_u32(*start_row)?;
                w.write_u32(*row_count)?;
                w.write_u32(*row_stride_bytes)?;
                w.write_bytes_capped(data, MAX_FRAME_BYTES, "readback.data")?;
            }
            Response::ExportShare {
                width,
                height,
                stride_bytes,
                size_bytes,
                format,
                has_fd,
            } => {
                w.write_u32(*width)?;
                w.write_u32(*height)?;
                w.write_u32(*stride_bytes)?;
                w.write_u64(*size_bytes)?;
                w.write_u8(*format as u8)?;
                w.write_bool(*has_fd)?;
            }
            Response::SetTiming { timestamp_info } => {
                w.write_option(timestamp_info, |w, info| info.encode(w))?;
            }
            Response::GetTiming {
                cpu_parts,
                gpu_parts,
                timestamp_info,
                last_scene_us,
                pipelines_made,
            } => {
                w.write_option(cpu_parts, |w, parts| {
                    for &slot in parts {
                        write_timing_stat(w, slot)?;
                    }
                    Ok(())
                })?;
                w.write_option(gpu_parts, |w, gp| gp.encode(w))?;
                w.write_option(timestamp_info, |w, info| info.encode(w))?;
                w.write_option(last_scene_us, |w, &v| w.write_u64(v))?;
                w.write_u64(*pipelines_made)?;
            }
            Response::TargetBudget { budget } => {
                budget.encode(&mut w)?;
            }
            Response::LookupShader { hit } => {
                w.write_bool(*hit)?;
            }
            Response::Error { code, message } => {
                w.write_u16(*code)?;
                w.write_string_capped(message, MAX_STRING_BYTES, "reply_error.message")?;
            }
        }
        Ok(w.into_bytes())
    }

    /// Encode this response as a complete 12-byte header + payload frame.
    pub fn encode_frame(&self) -> Result<Vec<u8>> {
        let payload = self.encode_payload()?;
        let hdr = encode_header(self.opcode(), payload.len())?;
        let total = FRAME_HEADER_BYTES
            .checked_add(payload.len())
            .ok_or(ProtoError::ArithmeticOverflow("response frame length"))?;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&hdr);
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// Decode a response payload given its validated header `Opcode`.
    pub fn decode_payload(op: Opcode, payload: &[u8]) -> Result<Self> {
        if !op.is_response() {
            return Err(ProtoError::UnknownOpcode(op as u16));
        }
        let mut r = Reader::new(payload);
        let resp = match op {
            Opcode::ReplyOk => Response::Ok,
            Opcode::ReplyHandshake => Response::Handshake {
                server_version: r.read_u16()?,
                shader_target: ShaderTarget::from_u8(r.read_u8()?)?,
                caps_flags: r.read_u32()?,
                width: r.read_u32()?,
                height: r.read_u32()?,
                adapter_name: r.read_string_capped(MAX_STRING_BYTES, "handshake.adapter_name")?,
                timestamp_info: r.read_option(GpuTimestampInfo::decode)?,
                max_frame_bytes: r.read_u32()?,
                // Each AotCatalogEntry is 2 + 1 + 32 + 32 + 4 = 71 bytes.
                aot_catalog: r.read_vec_capped(
                    MAX_AOT_ENTRIES,
                    71,
                    "handshake.aot_catalog",
                    AotCatalogEntry::decode,
                )?,
            },
            Opcode::ReplyMakeReady => Response::MakeReady {
                pipelines_made: r.read_u64()?,
            },
            Opcode::ReplyRenderPass => Response::RenderPass {
                last_scene_us: r.read_option(|r| r.read_u64())?,
                pipelines_made: r.read_u64()?,
            },
            Opcode::ReplyReadColour => Response::ReadColour {
                start_row: r.read_u32()?,
                row_count: r.read_u32()?,
                row_stride_bytes: r.read_u32()?,
                data: r.read_bytes_capped(MAX_FRAME_BYTES, "readback.data")?,
            },
            Opcode::ReplyReadVisibility => Response::ReadVisibility {
                start_row: r.read_u32()?,
                row_count: r.read_u32()?,
                row_stride_bytes: r.read_u32()?,
                data: r.read_bytes_capped(MAX_FRAME_BYTES, "readback.data")?,
            },
            Opcode::ReplyReadShown => Response::ReadShown {
                start_row: r.read_u32()?,
                row_count: r.read_u32()?,
                row_stride_bytes: r.read_u32()?,
                data: r.read_bytes_capped(MAX_FRAME_BYTES, "readback.data")?,
            },
            Opcode::ReplyExportShare => Response::ExportShare {
                width: r.read_u32()?,
                height: r.read_u32()?,
                stride_bytes: r.read_u32()?,
                size_bytes: r.read_u64()?,
                format: ShareFormat::from_u8(r.read_u8()?)?,
                has_fd: r.read_bool()?,
            },
            Opcode::ReplySetTiming => Response::SetTiming {
                timestamp_info: r.read_option(GpuTimestampInfo::decode)?,
            },
            Opcode::ReplyGetTiming => Response::GetTiming {
                cpu_parts: r.read_option(|r| {
                    Ok([
                        read_timing_stat(r)?,
                        read_timing_stat(r)?,
                        read_timing_stat(r)?,
                        read_timing_stat(r)?,
                    ])
                })?,
                gpu_parts: r.read_option(GpuParts::decode)?,
                timestamp_info: r.read_option(GpuTimestampInfo::decode)?,
                last_scene_us: r.read_option(|r| r.read_u64())?,
                pipelines_made: r.read_u64()?,
            },
            Opcode::ReplyTargetBudget => Response::TargetBudget {
                budget: TargetBudget::decode(&mut r)?,
            },
            Opcode::ReplyLookupShader => Response::LookupShader {
                hit: r.read_bool()?,
            },
            Opcode::ReplyError => Response::Error {
                code: r.read_u16()?,
                message: r.read_string_capped(MAX_STRING_BYTES, "reply_error.message")?,
            },
            _ => return Err(ProtoError::UnknownOpcode(op as u16)),
        };
        r.ensure_eof()?;
        Ok(resp)
    }

    /// Validate header and decode a complete `AGNP` response frame slice.
    pub fn decode_frame(frame: &[u8]) -> Result<Self> {
        let hdr = decode_header(frame)?;
        let expected = FRAME_HEADER_BYTES
            .checked_add(hdr.len as usize)
            .ok_or(ProtoError::ArithmeticOverflow("response frame total"))?;
        if frame.len() < expected {
            return Err(ProtoError::Truncated {
                needed: expected,
                remaining: frame.len(),
            });
        }
        if frame.len() > expected {
            return Err(ProtoError::TrailingBytes(frame.len() - expected));
        }
        let payload = frame
            .get(FRAME_HEADER_BYTES..expected)
            .ok_or(ProtoError::Truncated {
                needed: expected,
                remaining: frame.len(),
            })?;
        Self::decode_payload(hdr.op, payload)
    }
}

/// Read and decode one bounded `Request` frame from `r`.
pub fn read_request<R: Read>(r: &mut R) -> Result<Request> {
    let (hdr, payload) = read_frame(r)?;
    Request::decode_payload(hdr.op, &payload)
}

/// Encode and write one bounded `Request` frame to `w`.
pub fn write_request<W: Write>(w: &mut W, req: &Request) -> Result<()> {
    let payload = req.encode_payload()?;
    write_frame(w, req.opcode(), &payload)
}

/// Read and decode one bounded `Response` frame from `r`.
pub fn read_response<R: Read>(r: &mut R) -> Result<Response> {
    let (hdr, payload) = read_frame(r)?;
    Response::decode_payload(hdr.op, &payload)
}

/// Encode and write one bounded `Response` frame to `w`.
pub fn write_response<W: Write>(w: &mut W, resp: &Response) -> Result<()> {
    let payload = resp.encode_payload()?;
    write_frame(w, resp.opcode(), &payload)
}

fn write_timing_stat(w: &mut Writer, stat: (u64, [u64; 3])) -> Result<()> {
    w.write_u64(stat.0)?;
    w.write_u64(stat.1[0])?;
    w.write_u64(stat.1[1])?;
    w.write_u64(stat.1[2])
}

fn read_timing_stat(r: &mut Reader<'_>) -> Result<(u64, [u64; 3])> {
    Ok((r.read_u64()?, [r.read_u64()?, r.read_u64()?, r.read_u64()?]))
}
