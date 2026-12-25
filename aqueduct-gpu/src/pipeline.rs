//! Pipeline state shapes carried inside
//! `PipelineCreatePayload::state_blob`.
//!
//! `state_blob` is opaque at the envelope layer so different
//! backends can carry different state shapes. The tier-2
//! software renderer reads this module's
//! [`Tier2PipelineStateBlob`] (postcard-encoded) to recover
//! the vertex-input layout the guest's `vkCreateGraphics-
//! Pipelines` call described.

use serde::{Deserialize, Serialize};

/// Vertex attribute scalar/vector format. Subset of `VkFormat`
/// covering the formats the tier-2 software path supports.
/// Extend as ICD coverage grows; unknown values surface as
/// `OP_GPU_VALIDATION_ERR` at pipeline-create time.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VertexFormat {
    /// `VK_FORMAT_R32_SFLOAT` — 1 × f32, 4 bytes.
    R32Sfloat       = 1,
    /// `VK_FORMAT_R32G32_SFLOAT` — 2 × f32, 8 bytes.
    R32g32Sfloat    = 2,
    /// `VK_FORMAT_R32G32B32_SFLOAT` — 3 × f32, 12 bytes.
    R32g32b32Sfloat = 3,
    /// `VK_FORMAT_R32G32B32A32_SFLOAT` — 4 × f32, 16 bytes.
    R32g32b32a32Sfloat = 4,
    /// `VK_FORMAT_R8G8B8A8_UNORM` — 4 × u8 in the source vertex
    /// buffer (4 bytes), expanded to 4 × f32 in the assembled
    /// stream (16 bytes).  Per-channel conversion is
    /// `u8 / 255.0`, the spec-defined UNORM decoding.  Lets
    /// real apps feed packed vertex colours.
    R8g8b8a8Unorm   = 5,
    /// `VK_FORMAT_R16G16_SFLOAT` — 2 × f16 in the source
    /// (4 bytes), expanded to 2 × f32 (8 bytes).  Common for
    /// compact UVs / 2D positions.
    R16g16Sfloat    = 6,
    /// `VK_FORMAT_R16G16B16A16_SFLOAT` — 4 × f16 in the
    /// source (8 bytes), expanded to 4 × f32 (16 bytes).
    /// Common for compact positions / normals / colours.
    R16g16b16a16Sfloat = 7,
    /// `VK_FORMAT_A2B10G10R10_UNORM_PACK32` — a 32-bit
    /// packed value (4 bytes): 10-bit R/G/B + 2-bit A,
    /// expanded to 4 × f32 (16 bytes).  R/G/B normalise by
    /// 1023, A by 3.  Common for packed vertex normals.
    A2b10g10r10Unorm = 8,
    /// `VK_FORMAT_R32_SINT` — 1 × i32, 4 bytes.
    R32Sint         = 9,
    /// `VK_FORMAT_R32_UINT` — 1 × u32, 4 bytes.
    R32Uint         = 10,
    /// `VK_FORMAT_R32G32_SINT` — 2 × i32, 8 bytes.
    R32g32Sint      = 11,
    /// `VK_FORMAT_R32G32_UINT` — 2 × u32, 8 bytes.
    R32g32Uint      = 12,
    /// `VK_FORMAT_R32G32B32_SINT` — 3 × i32, 12 bytes.
    R32g32b32Sint   = 13,
    /// `VK_FORMAT_R32G32B32_UINT` — 3 × u32, 12 bytes.
    R32g32b32Uint   = 14,
    /// `VK_FORMAT_R32G32B32A32_SINT` — 4 × i32, 16 bytes.
    R32g32b32a32Sint = 15,
    /// `VK_FORMAT_R32G32B32A32_UINT` — 4 × u32, 16 bytes.
    R32g32b32a32Uint = 16,
    /// `VK_FORMAT_R8_UNORM` — 1 × u8 normalized to f32, 1 byte.
    R8Unorm         = 17,
    /// `VK_FORMAT_R8_SNORM` — 1 × i8 normalized to f32, 1 byte.
    R8Snorm         = 18,
    /// `VK_FORMAT_R8_UINT` — 1 × u8 integer, 1 byte.
    R8Uint          = 19,
    /// `VK_FORMAT_R8_SINT` — 1 × i8 integer, 1 byte.
    R8Sint          = 20,
    /// `VK_FORMAT_R8G8_UNORM` — 2 × u8 normalized to f32, 2 bytes.
    R8g8Unorm       = 21,
    /// `VK_FORMAT_R8G8_SNORM` — 2 × i8 normalized to f32, 2 bytes.
    R8g8Snorm       = 22,
    /// `VK_FORMAT_R8G8_UINT` — 2 × u8 integer, 2 bytes.
    R8g8Uint        = 23,
    /// `VK_FORMAT_R8G8_SINT` — 2 × i8 integer, 2 bytes.
    R8g8Sint        = 24,
    /// `VK_FORMAT_R8G8B8A8_SNORM` — 4 × i8 normalized to f32, 4 bytes.
    R8g8b8a8Snorm   = 25,
    /// `VK_FORMAT_R8G8B8A8_UINT` — 4 × u8 integer, 4 bytes.
    R8g8b8a8Uint    = 26,
    /// `VK_FORMAT_R8G8B8A8_SINT` — 4 × i8 integer, 4 bytes.
    R8g8b8a8Sint    = 27,
    /// `VK_FORMAT_B8G8R8A8_UNORM` — 4 × u8 BGRA normalized to f32 RGBA, 4 bytes.
    B8g8r8a8Unorm   = 28,
    /// `VK_FORMAT_R16_UNORM` — 1 × u16 normalized to f32, 2 bytes.
    R16Unorm        = 29,
    /// `VK_FORMAT_R16_SNORM` — 1 × i16 normalized to f32, 2 bytes.
    R16Snorm        = 30,
    /// `VK_FORMAT_R16_UINT` — 1 × u16 integer, 2 bytes.
    R16Uint         = 31,
    /// `VK_FORMAT_R16_SINT` — 1 × i16 integer, 2 bytes.
    R16Sint         = 32,
    /// `VK_FORMAT_R16_SFLOAT` — 1 × f16, 2 bytes.
    R16Sfloat       = 33,
    /// `VK_FORMAT_R16G16_UNORM` — 2 × u16 normalized to f32, 4 bytes.
    R16g16Unorm     = 34,
    /// `VK_FORMAT_R16G16_SNORM` — 2 × i16 normalized to f32, 4 bytes.
    R16g16Snorm     = 35,
    /// `VK_FORMAT_R16G16_UINT` — 2 × u16 integer, 4 bytes.
    R16g16Uint      = 36,
    /// `VK_FORMAT_R16G16_SINT` — 2 × i16 integer, 4 bytes.
    R16g16Sint      = 37,
    /// `VK_FORMAT_R16G16B16_UNORM` — 3 × u16 normalized to f32, 6 bytes.
    R16g16b16Unorm  = 38,
    /// `VK_FORMAT_R16G16B16_SNORM` — 3 × i16 normalized to f32, 6 bytes.
    R16g16b16Snorm  = 39,
    /// `VK_FORMAT_R16G16B16_UINT` — 3 × u16 integer, 6 bytes.
    R16g16b16Uint   = 40,
    /// `VK_FORMAT_R16G16B16_SINT` — 3 × i16 integer, 6 bytes.
    R16g16b16Sint   = 41,
    /// `VK_FORMAT_R16G16B16_SFLOAT` — 3 × f16, 6 bytes.
    R16g16b16Sfloat = 42,
    /// `VK_FORMAT_R16G16B16A16_UNORM` — 4 × u16 normalized to f32, 8 bytes.
    R16g16b16a16Unorm = 43,
    /// `VK_FORMAT_R16G16B16A16_SNORM` — 4 × i16 normalized to f32, 8 bytes.
    R16g16b16a16Snorm = 44,
    /// `VK_FORMAT_R16G16B16A16_UINT` — 4 × u16 integer, 8 bytes.
    R16g16b16a16Uint  = 45,
    /// `VK_FORMAT_R16G16B16A16_SINT` — 4 × i16 integer, 8 bytes.
    R16g16b16a16Sint  = 46,
}

impl VertexFormat {
    /// Number of bytes the attribute occupies in the source
    /// vertex buffer.  For SFLOAT formats this equals
    /// `f32_lanes() * 4`; for UNORM / SNORM formats it's
    /// smaller (4 bytes for `R8g8b8a8Unorm`) because the
    /// values are stored quantised.
    pub fn source_byte_size(self) -> usize {
        match self {
            VertexFormat::R8Unorm | VertexFormat::R8Snorm
            | VertexFormat::R8Uint | VertexFormat::R8Sint => 1,
            VertexFormat::R8g8Unorm | VertexFormat::R8g8Snorm
            | VertexFormat::R8g8Uint | VertexFormat::R8g8Sint
            | VertexFormat::R16Unorm | VertexFormat::R16Snorm
            | VertexFormat::R16Uint | VertexFormat::R16Sint
            | VertexFormat::R16Sfloat => 2,
            VertexFormat::R32Sfloat
            | VertexFormat::R8g8b8a8Unorm | VertexFormat::R8g8b8a8Snorm
            | VertexFormat::R8g8b8a8Uint | VertexFormat::R8g8b8a8Sint
            | VertexFormat::B8g8r8a8Unorm
            | VertexFormat::R16g16Unorm | VertexFormat::R16g16Snorm
            | VertexFormat::R16g16Uint | VertexFormat::R16g16Sint
            | VertexFormat::R16g16Sfloat
            | VertexFormat::A2b10g10r10Unorm
            | VertexFormat::R32Sint | VertexFormat::R32Uint => 4,
            VertexFormat::R16g16b16Unorm | VertexFormat::R16g16b16Snorm
            | VertexFormat::R16g16b16Uint | VertexFormat::R16g16b16Sint
            | VertexFormat::R16g16b16Sfloat => 6,
            VertexFormat::R32g32Sfloat
            | VertexFormat::R16g16b16a16Unorm | VertexFormat::R16g16b16a16Snorm
            | VertexFormat::R16g16b16a16Uint | VertexFormat::R16g16b16a16Sint
            | VertexFormat::R16g16b16a16Sfloat
            | VertexFormat::R32g32Sint | VertexFormat::R32g32Uint => 8,
            VertexFormat::R32g32b32Sfloat
            | VertexFormat::R32g32b32Sint | VertexFormat::R32g32b32Uint => 12,
            VertexFormat::R32g32b32a32Sfloat
            | VertexFormat::R32g32b32a32Sint | VertexFormat::R32g32b32a32Uint => 16,
        }
    }

    /// Number of bytes the attribute occupies in the
    /// assembled vertex stream the VS reads.  Always
    /// `f32_lanes() * 4` because the rasterizer feeds the VS
    /// an f32 stream regardless of source quantisation.
    pub fn byte_size(self) -> usize {
        self.f32_lanes() * 4
    }

    /// Number of f32 lanes in one attribute (in the assembled
    /// stream).
    pub fn f32_lanes(self) -> usize {
        match self {
            VertexFormat::R32Sfloat
            | VertexFormat::R32Sint | VertexFormat::R32Uint
            | VertexFormat::R8Unorm | VertexFormat::R8Snorm
            | VertexFormat::R8Uint | VertexFormat::R8Sint
            | VertexFormat::R16Unorm | VertexFormat::R16Snorm
            | VertexFormat::R16Uint | VertexFormat::R16Sint
            | VertexFormat::R16Sfloat => 1,
            VertexFormat::R32g32Sfloat
            | VertexFormat::R32g32Sint | VertexFormat::R32g32Uint
            | VertexFormat::R8g8Unorm | VertexFormat::R8g8Snorm
            | VertexFormat::R8g8Uint | VertexFormat::R8g8Sint
            | VertexFormat::R16g16Unorm | VertexFormat::R16g16Snorm
            | VertexFormat::R16g16Uint | VertexFormat::R16g16Sint
            | VertexFormat::R16g16Sfloat => 2,
            VertexFormat::R32g32b32Sfloat
            | VertexFormat::R32g32b32Sint | VertexFormat::R32g32b32Uint
            | VertexFormat::R16g16b16Unorm | VertexFormat::R16g16b16Snorm
            | VertexFormat::R16g16b16Uint | VertexFormat::R16g16b16Sint
            | VertexFormat::R16g16b16Sfloat => 3,
            VertexFormat::R32g32b32a32Sfloat
            | VertexFormat::R32g32b32a32Sint | VertexFormat::R32g32b32a32Uint
            | VertexFormat::R8g8b8a8Unorm | VertexFormat::R8g8b8a8Snorm
            | VertexFormat::R8g8b8a8Uint | VertexFormat::R8g8b8a8Sint
            | VertexFormat::B8g8r8a8Unorm
            | VertexFormat::R16g16b16a16Unorm | VertexFormat::R16g16b16a16Snorm
            | VertexFormat::R16g16b16a16Uint | VertexFormat::R16g16b16a16Sint
            | VertexFormat::R16g16b16a16Sfloat
            | VertexFormat::A2b10g10r10Unorm => 4,
        }
    }

    /// Decode a wire `u32` tag into a [`VertexFormat`].
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            1 => Self::R32Sfloat,
            2 => Self::R32g32Sfloat,
            3 => Self::R32g32b32Sfloat,
            4 => Self::R32g32b32a32Sfloat,
            5 => Self::R8g8b8a8Unorm,
            6 => Self::R16g16Sfloat,
            7 => Self::R16g16b16a16Sfloat,
            8 => Self::A2b10g10r10Unorm,
            9 => Self::R32Sint,
            10 => Self::R32Uint,
            11 => Self::R32g32Sint,
            12 => Self::R32g32Uint,
            13 => Self::R32g32b32Sint,
            14 => Self::R32g32b32Uint,
            15 => Self::R32g32b32a32Sint,
            16 => Self::R32g32b32a32Uint,
            17 => Self::R8Unorm,
            18 => Self::R8Snorm,
            19 => Self::R8Uint,
            20 => Self::R8Sint,
            21 => Self::R8g8Unorm,
            22 => Self::R8g8Snorm,
            23 => Self::R8g8Uint,
            24 => Self::R8g8Sint,
            25 => Self::R8g8b8a8Snorm,
            26 => Self::R8g8b8a8Uint,
            27 => Self::R8g8b8a8Sint,
            28 => Self::B8g8r8a8Unorm,
            29 => Self::R16Unorm,
            30 => Self::R16Snorm,
            31 => Self::R16Uint,
            32 => Self::R16Sint,
            33 => Self::R16Sfloat,
            34 => Self::R16g16Unorm,
            35 => Self::R16g16Snorm,
            36 => Self::R16g16Uint,
            37 => Self::R16g16Sint,
            38 => Self::R16g16b16Unorm,
            39 => Self::R16g16b16Snorm,
            40 => Self::R16g16b16Uint,
            41 => Self::R16g16b16Sint,
            42 => Self::R16g16b16Sfloat,
            43 => Self::R16g16b16a16Unorm,
            44 => Self::R16g16b16a16Snorm,
            45 => Self::R16g16b16a16Uint,
            46 => Self::R16g16b16a16Sint,
            _ => return None,
        })
    }
}

/// One vertex-input binding (mirrors
/// `VkVertexInputBindingDescription`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertexBindingDesc {
    /// Binding slot number; matches `BindVertexBufCmd::binding`.
    pub binding: u32,
    /// Distance in bytes between successive vertex elements.
    pub stride: u32,
    /// Per-vertex (`false`) or per-instance (`true`). Tier-2
    /// today honors only per-vertex; per-instance is logged +
    /// treated as per-vertex during bring-up.
    pub per_instance: bool,
}

/// One vertex-input attribute (mirrors
/// `VkVertexInputAttributeDescription`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertexAttributeDesc {
    /// Shader input location (matches the SPIR-V `Location`
    /// decoration on the vertex shader's `in` variable).
    pub location: u32,
    /// Source binding slot.
    pub binding: u32,
    /// Attribute format.
    pub format: VertexFormat,
    /// Byte offset within the per-vertex element.
    pub offset: u32,
}

/// The full vertex-input state (mirrors
/// `VkPipelineVertexInputStateCreateInfo`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertexInputState {
    /// One entry per bound vertex buffer slot.
    pub bindings: Vec<VertexBindingDesc>,
    /// One entry per shader-input attribute.
    pub attributes: Vec<VertexAttributeDesc>,
}

impl VertexInputState {
    /// True if any attribute references a binding not present
    /// in `bindings`, reads past the binding's stride, or declares
    /// duplicate binding or attribute location IDs.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_inner(true)
    }

    /// Vulkan-permissive structural validation for native RDNA4 pipelines.
    /// Unlike Tier-2 `validate()`, this permits `attr.offset + source_byte_size > binding.stride`
    /// (legal in Vulkan when separate buffer regions are bound with a non-zero offset).
    pub fn validate_vulkan(&self) -> Result<(), String> {
        self.validate_inner(false)
    }

    fn validate_inner(&self, check_stride_bounds: bool) -> Result<(), String> {
        let mut seen_bindings = std::collections::HashSet::with_capacity(self.bindings.len());
        for b in &self.bindings {
            if !seen_bindings.insert(b.binding) {
                return Err(format!("duplicate vertex binding {}", b.binding));
            }
        }
        let mut seen_locations = std::collections::HashSet::with_capacity(self.attributes.len());
        for attr in &self.attributes {
            if !seen_locations.insert(attr.location) {
                return Err(format!(
                    "duplicate vertex attribute @location {}",
                    attr.location
                ));
            }
            let bind = self.bindings.iter().find(|b| b.binding == attr.binding)
                .ok_or_else(|| format!(
                    "attribute @location {} references unknown binding {}",
                    attr.location, attr.binding))?;
            // Validate against the SOURCE byte size (bytes the
            // attribute occupies in the buffer), not the packed
            // stream size.  For UNORM formats source_byte_size
            // < byte_size since values are quantised down from
            // f32 to u8 in the vertex buffer.
            let end = (attr.offset as usize)
                .checked_add(attr.format.source_byte_size())
                .ok_or_else(|| format!(
                    "attribute @location {} offset {} overflows",
                    attr.location, attr.offset))?;
            if u64::from(attr.offset)
                .checked_add(attr.format.source_byte_size() as u64)
                .is_none_or(|e| e > (1u64 << 31))
            {
                return Err(format!(
                    "attribute @location {} offset {} + size exceeds 2 GiB range",
                    attr.location, attr.offset));
            }
            if check_stride_bounds && end > bind.stride as usize {
                return Err(format!(
                    "attribute @location {} (binding {}, offset {}, size {}) \
                     overruns binding stride {}",
                    attr.location, attr.binding, attr.offset,
                    attr.format.byte_size(), bind.stride));
            }
        }
        Ok(())
    }
}

/// Depth-test state (subset of `VkPipelineDepthStencilStateCreateInfo`).
/// D.6 honors `test_enable` + `write_enable`; compare op is
/// hardcoded LESS in the tier-2 rasterizer (fill_image_triangle
/// R.3 spec).
/// Triangle cull mode, mirror of `VkCullModeFlags`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2CullMode {
    /// No culling (default).
    #[default]
    None,
    /// Cull front-facing triangles.
    Front,
    /// Cull back-facing triangles (the typical default for 3D apps).
    Back,
    /// Cull every triangle.
    FrontAndBack,
}

/// Winding considered front-facing, mirror of `VkFrontFace`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2FrontFace {
    /// Counter-clockwise winding is front (Vulkan default).
    #[default]
    CounterClockwise,
    /// Clockwise winding is front.
    Clockwise,
}

/// Tier-2 raster state extracted from
/// `VkPipelineRasterizationStateCreateInfo`.
///
/// Honoured by `fill_image_triangle` to skip triangles whose
/// post-viewport-mapping winding matches the active cull mode
/// and to apply depth-bias polygon offsets.  `PartialEq` only
/// (not `Eq`) because the depth-bias factors are `f32`.
/// Rasterization polygon mode (`VkPolygonMode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2PolygonMode {
    /// Filled triangles (`VK_POLYGON_MODE_FILL`).
    #[default]
    Fill,
    /// Wireframe edges (`VK_POLYGON_MODE_LINE`).
    Line,
    /// Vertex points (`VK_POLYGON_MODE_POINT`).
    Point,
}

/// Tier-2 rasterizer fixed state, mirror of `VkPipelineRasterizationStateCreateInfo`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Tier2RasterState {
    /// Cull mode.
    pub cull_mode: Tier2CullMode,
    /// Front-face winding.
    pub front_face: Tier2FrontFace,
    /// Polygon rasterization mode (`VK_POLYGON_MODE_*`).
    #[serde(default)]
    pub polygon_mode: Tier2PolygonMode,
    /// When true, the rasterizer is bypassed entirely --
    /// vertex stages still execute (for transform-feedback
    /// side effects) but no fragments are produced.  Mirror
    /// of `VkPipelineRasterizationStateCreateInfo::
    /// rasterizerDiscardEnable`.
    #[serde(default)]
    pub rasterizer_discard: bool,
    /// Pipeline-static depth-bias enable.  When true, the
    /// rasterizer adds
    /// `constant_factor * r + slope_factor * m` (clamped to
    /// `bias_clamp`) to each fragment's interpolated depth
    /// before the depth compare / write.  `r` is the
    /// implementation-defined minimum representable depth
    /// difference; `m` is the maximum gradient
    /// (|dz/dx|, |dz/dy|) across the triangle.
    #[serde(default)]
    pub depth_bias_enable: bool,
    /// Constant depth-bias factor (Vulkan
    /// `depthBiasConstantFactor`).
    #[serde(default)]
    pub depth_bias_constant_factor: f32,
    /// Clamp on the total bias (Vulkan `depthBiasClamp`).
    /// `0.0` disables the clamp.
    #[serde(default)]
    pub depth_bias_clamp: f32,
    /// Slope-scaled bias factor (Vulkan
    /// `depthBiasSlopeFactor`).
    #[serde(default)]
    pub depth_bias_slope_factor: f32,
    /// When true, fragments outside the viewport depth range `[minDepth, maxDepth]`
    /// are clamped instead of depth-clipped (`VkPipelineRasterizationStateCreateInfo::depthClampEnable`).
    #[serde(default)]
    pub depth_clamp_enable: bool,
    /// Optional explicit depth-clip enable override (`VK_EXT_depth_clip_enable`).
    /// `None` preserves Vulkan core semantics (`!depth_clamp_enable`).
    #[serde(default)]
    pub depth_clip_enable: Option<bool>,
    /// True to use the last vertex of a primitive as provoking vertex (`VK_EXT_provoking_vertex`).
    #[serde(default)]
    pub provoking_vertex_last: bool,
    /// Depth bias scaling representation (`VK_EXT_depth_bias_control`: 0=format, 1=force_unorm, 2=float).
    #[serde(default)]
    pub depth_bias_representation: u8,
    /// When true, bypass depth-format exponent rounding factor (`depthBiasExact`).
    #[serde(default)]
    pub depth_bias_exact: bool,
    /// Line rasterization mode (`0=Default, 1=Rectangular, 2=Bresenham`, `VK_{KHR,EXT}_line_rasterization`).
    #[serde(default)]
    pub line_rasterization_mode: u8,
    /// Clamp viewport depth to `[0.0, 1.0]` when `depth_clamp_enable` is active (`VK_EXT_depth_clamp_zero_one`).
    #[serde(default)]
    pub depth_clamp_zero_one: bool,
}

/// Tier-2 primitive topology, mirror of
/// `VkPrimitiveTopology`.  Only the two triangle modes are
/// implemented today; the others are reserved on the wire
/// so app pipelines that declare them round-trip, but the
/// daemon falls back to TriangleList rasterization.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2PrimitiveTopology {
    /// Independent triangles from successive triples of
    /// vertices (the legacy default).
    #[default]
    TriangleList,
    /// Triangle strip; consecutive triangles share an edge.
    /// Vulkan's spec swaps the order of v[i+1] / v[i] for
    /// odd-numbered triangles to keep the winding consistent.
    TriangleStrip,
    /// Point list: each vertex is rasterized as a single
    /// 1x1 fragment at its window position.  The fragment
    /// shader runs once per point with that vertex's varyings.
    PointList,
    /// Line list: successive vertex pairs form independent
    /// 1px-wide line segments, rasterized by DDA with
    /// perspective-correct varying interpolation along each.
    LineList,
    /// Line strip: a connected polyline; segment `i` joins
    /// vertex `i` and `i+1`.  Same DDA rasterization as
    /// LineList, just a different segment-index walk.
    LineStrip,
    /// Triangle fan: all triangles share vertex 0; triangle `i`
    /// is `(0, i+1, i+2)`.  Same triangle rasterization as
    /// TriangleList, just a different index walk.
    TriangleFan,
    /// Reserved / unimplemented (list-with-adjacency, patches).
    /// Daemon treats these as TriangleList for now.
    Other,
}

/// Tier-2 depth compare op, mirror of `VkCompareOp`.
/// Encodes the rule used to decide whether a fragment's
/// `gl_FragCoord.z` passes the depth test against the
/// existing depth-buffer slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2CompareOp {
    /// The test never passes.
    Never,
    /// Pass when new < existing (Vulkan's typical default).
    #[default]
    Less,
    /// Pass when new == existing.
    Equal,
    /// Pass when new <= existing.
    LessOrEqual,
    /// Pass when new > existing.
    Greater,
    /// Pass when new != existing.
    NotEqual,
    /// Pass when new >= existing.
    GreaterOrEqual,
    /// The test always passes.
    Always,
}

/// Tier-2 depth-test state, mirror of
/// `VkPipelineDepthStencilStateCreateInfo`'s
/// depth-test/write enables.  `PartialEq` only (not `Eq`)
/// because the bounds fields are `f32`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Tier2DepthState {
    /// When true, fragments only pass if their depth is less
    /// than the existing depth-buffer value.
    pub test_enable: bool,
    /// When true (and test_enable is true), passing fragments
    /// overwrite the depth-buffer slot.
    pub write_enable: bool,
    /// Compare rule for the test (Vulkan `depthCompareOp`).
    /// Defaults to `Less` so blob round-trips that pre-date
    /// this field still decode with the legacy hardcoded
    /// rasterizer behaviour.
    #[serde(default)]
    pub compare_op: Tier2CompareOp,
    /// Depth bounds test (`depthBoundsTestEnable`).  When
    /// true, the rasterizer additionally discards fragments
    /// whose depth-attachment value at the destination
    /// pixel falls outside `[min_depth_bounds,
    /// max_depth_bounds]`.  Vulkan's spec compares the
    /// existing buffer value, not the new fragment depth.
    #[serde(default)]
    pub bounds_test_enable: bool,
    /// Inclusive lower bound for the depth bounds test.
    #[serde(default)]
    pub min_depth_bounds: f32,
    /// Inclusive upper bound for the depth bounds test.
    /// Defaults to 1.0 so a blob round-tripped from an old
    /// daemon (bounds_test_enable=false everywhere) doesn't
    /// accidentally collapse the bounds range when the test
    /// is later toggled on dynamically.
    #[serde(default = "default_max_bounds")]
    pub max_depth_bounds: f32,
}

fn default_max_bounds() -> f32 { 1.0 }

/// Per-face stencil ops, mirror of `VkStencilOp`.  Applied
/// when a fragment exits the stencil/depth gates in one of
/// the three outcomes (fail / pass / pass-but-depth-fail).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2StencilOp {
    /// Leave the stencil value untouched.
    #[default]
    Keep,
    /// Set the stencil value to zero.
    Zero,
    /// Set the stencil value to the reference.
    Replace,
    /// Increment with saturation at u8::MAX.
    IncrementAndClamp,
    /// Decrement with saturation at 0.
    DecrementAndClamp,
    /// Bitwise NOT.
    Invert,
    /// Increment with wrap-around past u8::MAX.
    IncrementAndWrap,
    /// Decrement with wrap-around past 0.
    DecrementAndWrap,
}

/// Per-face stencil state, mirror of `VkStencilOpState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier2StencilOpState {
    /// Op when the stencil test fails.
    pub fail_op: Tier2StencilOp,
    /// Op when both stencil + depth tests pass.
    pub pass_op: Tier2StencilOp,
    /// Op when the stencil test passes but the depth test fails.
    pub depth_fail_op: Tier2StencilOp,
    /// Compare rule for the stencil test.
    pub compare_op: Tier2CompareOp,
    /// AND mask applied to reference + buffer values
    /// before the stencil compare.
    pub compare_mask: u32,
    /// AND mask applied to the new stencil value before
    /// writing into the buffer (`buffer = (buffer &
    /// ~write_mask) | (new & write_mask)`).
    pub write_mask: u32,
    /// Reference value compared against the stencil buffer
    /// and substituted by the `Replace` op.
    pub reference: u32,
}

/// Tier-2 stencil-test state, mirror of
/// `VkPipelineDepthStencilStateCreateInfo`'s stencil fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier2StencilState {
    /// Whether the stencil test is enabled.
    pub test_enable: bool,
    /// Per-face state for front-facing triangles.
    pub front: Tier2StencilOpState,
    /// Per-face state for back-facing triangles.
    pub back: Tier2StencilOpState,
}

/// Per-channel blend factor; mirror of the tier-2 rasterizer's
/// internal `BlendFactor`. Subset of Vulkan `VkBlendFactor`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2BlendFactor {
    /// `VK_BLEND_FACTOR_ZERO`.
    Zero              = 0,
    /// `VK_BLEND_FACTOR_ONE`.
    One               = 1,
    /// `VK_BLEND_FACTOR_SRC_COLOR`.
    SrcColor          = 2,
    /// `VK_BLEND_FACTOR_ONE_MINUS_SRC_COLOR`.
    OneMinusSrcColor  = 3,
    /// `VK_BLEND_FACTOR_DST_COLOR`.
    DstColor          = 4,
    /// `VK_BLEND_FACTOR_ONE_MINUS_DST_COLOR`.
    OneMinusDstColor  = 5,
    /// `VK_BLEND_FACTOR_SRC_ALPHA`.
    SrcAlpha          = 6,
    /// `VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA`.
    OneMinusSrcAlpha  = 7,
    /// `VK_BLEND_FACTOR_DST_ALPHA`.
    DstAlpha          = 8,
    /// `VK_BLEND_FACTOR_ONE_MINUS_DST_ALPHA`.
    OneMinusDstAlpha  = 9,
    /// `VK_BLEND_FACTOR_CONSTANT_COLOR`.
    ConstantColor          = 10,
    /// `VK_BLEND_FACTOR_ONE_MINUS_CONSTANT_COLOR`.
    OneMinusConstantColor  = 11,
    /// `VK_BLEND_FACTOR_CONSTANT_ALPHA`.
    ConstantAlpha          = 12,
    /// `VK_BLEND_FACTOR_ONE_MINUS_CONSTANT_ALPHA`.
    OneMinusConstantAlpha  = 13,
}

/// Blend equation. R.5 v1 supports `Add` only.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2BlendOp {
    /// `VK_BLEND_OP_ADD`.
    Add = 0,
}

/// Logical framebuffer operation, mirror of Vulkan `VkLogicOp` (`0..=15`).
#[repr(u32)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier2LogicOp {
    /// `VK_LOGIC_OP_CLEAR` (`0`, result = 0).
    Clear        = 0,
    /// `VK_LOGIC_OP_AND` (`1`, result = s & d).
    And          = 1,
    /// `VK_LOGIC_OP_AND_REVERSE` (`2`, result = s & !d).
    AndReverse   = 2,
    /// `VK_LOGIC_OP_COPY` (`3`, result = s).
    #[default]
    Copy         = 3,
    /// `VK_LOGIC_OP_AND_INVERTED` (`4`, result = !s & d).
    AndInverted  = 4,
    /// `VK_LOGIC_OP_NO_OP` (`5`, result = d).
    NoOp         = 5,
    /// `VK_LOGIC_OP_XOR` (`6`, result = s ^ d).
    Xor          = 6,
    /// `VK_LOGIC_OP_OR` (`7`, result = s | d).
    Or           = 7,
    /// `VK_LOGIC_OP_NOR` (`8`, result = !(s | d)).
    Nor          = 8,
    /// `VK_LOGIC_OP_EQUIVALENT` (`9`, result = !(s ^ d)).
    Equivalent   = 9,
    /// `VK_LOGIC_OP_INVERT` (`10`, result = !d).
    Invert       = 10,
    /// `VK_LOGIC_OP_OR_REVERSE` (`11`, result = s | !d).
    OrReverse    = 11,
    /// `VK_LOGIC_OP_COPY_INVERTED` (`12`, result = !s).
    CopyInverted = 12,
    /// `VK_LOGIC_OP_OR_INVERTED` (`13`, result = !s | d).
    OrInverted   = 13,
    /// `VK_LOGIC_OP_NAND` (`14`, result = !(s & d)).
    Nand         = 14,
    /// `VK_LOGIC_OP_SET` (`15`, result = all 1s).
    Set          = 15,
}

impl Tier2LogicOp {
    /// Convert a Vulkan `VkLogicOp` integer (`0..=15`) into a [`Tier2LogicOp`].
    pub const fn from_vk(v: u32) -> Option<Self> {
        Some(match v {
            0  => Self::Clear,
            1  => Self::And,
            2  => Self::AndReverse,
            3  => Self::Copy,
            4  => Self::AndInverted,
            5  => Self::NoOp,
            6  => Self::Xor,
            7  => Self::Or,
            8  => Self::Nor,
            9  => Self::Equivalent,
            10 => Self::Invert,
            11 => Self::OrReverse,
            12 => Self::CopyInverted,
            13 => Self::OrInverted,
            14 => Self::Nand,
            15 => Self::Set,
            _  => return None,
        })
    }

    /// Return the Vulkan `VkLogicOp` integer value (`0..=15`).
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Per-attachment colour-blend + write-mask state (mirror of
/// `VkPipelineColorBlendAttachmentState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier2BlendState {
    /// When false, the source colour replaces the destination
    /// verbatim (modulo write_mask). Factor / op fields ignored.
    pub enable: bool,
    /// Source factor for the colour channels (RGB).
    pub color_src: Tier2BlendFactor,
    /// Destination factor for the colour channels (RGB).
    pub color_dst: Tier2BlendFactor,
    /// Source factor for the alpha channel.
    pub alpha_src: Tier2BlendFactor,
    /// Destination factor for the alpha channel.
    pub alpha_dst: Tier2BlendFactor,
    /// Colour-channel blend op.
    pub color_op: Tier2BlendOp,
    /// Alpha-channel blend op.
    pub alpha_op: Tier2BlendOp,
    /// Per-channel write enables (R, G, B, A).
    pub write_mask_rgba: [bool; 4],
}

impl Default for Tier2BlendState {
    /// Source-replace + all-channel write mask (the implicit
    /// pre-blend behaviour).
    fn default() -> Self {
        Self {
            enable: false,
            color_src: Tier2BlendFactor::One,
            color_dst: Tier2BlendFactor::Zero,
            alpha_src: Tier2BlendFactor::One,
            alpha_dst: Tier2BlendFactor::Zero,
            color_op: Tier2BlendOp::Add,
            alpha_op: Tier2BlendOp::Add,
            write_mask_rgba: [true; 4],
        }
    }
}

/// Tier-2 compute pipeline state blob — postcard-encoded
/// inside `PipelineCreatePayload::state_blob` when the
/// pipeline kind is `Compute`. Carries the SPIR-V
/// `LocalSize` (workgroup dimensions) since the Tier-2
/// dispatcher needs it to drive the (groupCount ×
/// local_size) invocation loop without re-parsing SPIR-V.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tier2ComputeStateBlob {
    /// `local_size_x` from the SPIR-V `LocalSize` execution
    /// mode (or `LocalSizeId` for spec-constant sizing).
    pub local_size_x: u32,
    /// `local_size_y`.
    pub local_size_y: u32,
    /// `local_size_z`.
    pub local_size_z: u32,
    /// Number of distinct StorageBuffer bindings the shader
    /// declares (across set 0; multi-set isn't modeled yet).
    /// When `<= 1`, the dispatcher passes a single SSBO
    /// pointer in X2 (legacy path).  When `>= 2`, X2 becomes
    /// a descriptor-table base: an array of `ssbo_binding_count`
    /// u64 pointers, one per binding.  Populated by the ICD
    /// at vkCreateComputePipelines from a SPIR-V scan.
    pub ssbo_binding_count: u32,
    /// Total byte size of the per-workgroup scratch buffer the
    /// shader needs for `StorageClass::Workgroup` variables
    /// (0 if it declares none).  The dispatcher allocates a
    /// buffer of this size per worker thread and passes its
    /// base pointer as the 10th cs_main argument.
    pub workgroup_size: u32,
    /// `VkSpecializationInfo` overrides for this pipeline
    /// stage: each `(SpecId, value)` substitutes the host's
    /// 32-bit bit pattern for the SPIR-V `OpSpecConstant`'s
    /// declared default.  Empty = no specialisation (the
    /// SPIR-V defaults apply).  The daemon routes a non-
    /// empty list through `Tier2Registry::register_with_spec_overrides`,
    /// which produces a distinct compiled artifact + ID per
    /// `(spirv, overrides)` pair.
    pub spec_overrides: Vec<(u32, u32)>,
    /// `true` when the SPIR-V contains at least one
    /// `OpControlBarrier` (opcode 224).  Tells the Tier-2
    /// dispatcher to use Arc-150's parallel-lane mode (one
    /// OS thread per invocation, sharing an
    /// `Arc<std::sync::Barrier>`).  When `false` and
    /// `lx * ly * lz > 1`, the dispatcher MUST stay serial:
    /// without a barrier the lanes are observably-equivalent
    /// to executing in any order, so the cheaper serial
    /// loop is the right choice -- AND it gives a stable
    /// "last-writer wins" order that pre-150 shaders may
    /// (incorrectly but historically) rely on.  Populated
    /// by the ICD at vkCreateComputePipelines via a SPIR-V
    /// scan.
    pub uses_barrier: bool,
    /// When true, enable bounds-checked OOB buffer access (`VK_EXT_pipeline_robustness` / `robustBufferAccess`).
    #[serde(default)]
    pub robust_buffer_access: bool,
}

impl Default for Tier2ComputeStateBlob {
    /// Vulkan's spec default: 1x1x1 if a shader doesn't
    /// declare `LocalSize`. Apps should override.
    fn default() -> Self {
        Self {
            local_size_x: 1, local_size_y: 1, local_size_z: 1,
            ssbo_binding_count: 0,
            workgroup_size: 0,
            spec_overrides: Vec::new(),
            uses_barrier: false,
            robust_buffer_access: false,
        }
    }
}

/// Tier-2 pipeline state blob — postcard-encoded inside
/// [`super::payloads::PipelineCreatePayload::state_blob`] when
/// the target backend is the tier-2 software renderer.
///
/// Other backends are free to encode their own state shape;
/// the session decodes opportunistically (failure to decode
/// means the pipeline isn't tier-2-shaped, not an error).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tier2PipelineStateBlob {
    /// Vertex-input layout for the bound vertex shader.
    pub vertex_input: VertexInputState,
    /// Depth-test state. `None` means "disabled" -- the draw
    /// runs with no depth attachment.
    #[serde(default)]
    pub depth: Option<Tier2DepthState>,
    /// Colour-blend state for colour attachment 0. `None` is
    /// equivalent to the default (source replace + all-channel
    /// write mask).
    #[serde(default)]
    pub blend: Option<Tier2BlendState>,
    /// Per-attachment colour-blend state for MRT attachments
    /// 1..N (attachment 0's state lives in `blend`).  Empty
    /// for single-attachment pipelines.  Vulkan lets each
    /// colour attachment carry its own
    /// `VkPipelineColorBlendAttachmentState`.
    #[serde(default)]
    pub blend_extra: Vec<Tier2BlendState>,
    /// Cull mode + front-face winding extracted from
    /// `VkPipelineRasterizationStateCreateInfo`. `None`
    /// preserves the legacy "no culling" behaviour.
    #[serde(default)]
    pub raster: Option<Tier2RasterState>,
    /// Primitive topology from
    /// `VkPipelineInputAssemblyStateCreateInfo`.  Defaults
    /// to `TriangleList` for backward compatibility with
    /// blobs that pre-date this field.
    #[serde(default)]
    pub topology: Tier2PrimitiveTopology,
    /// Primitive-restart enable from
    /// `VkPipelineInputAssemblyStateCreateInfo`.  When true
    /// + topology = TriangleStrip, indices equal to the
    /// type-max sentinel (`0xFFFF` for u16, `0xFFFFFFFF`
    /// for u32) terminate the current strip and start a
    /// new one with the following vertex.
    #[serde(default)]
    pub primitive_restart_enable: bool,
    /// Stencil-test state extracted from
    /// `VkPipelineDepthStencilStateCreateInfo`'s stencil
    /// fields.  `None` preserves the legacy "stencil off"
    /// behaviour.
    #[serde(default)]
    pub stencil: Option<Tier2StencilState>,
    /// Total bytes the VS writes through Location-decorated
    /// `Output`-storage variables.  Lets the dispatcher size
    /// the per-vertex varying capture buffer fed to
    /// `fill_image_triangle::DrawTriangle::varyings_per_vertex`.
    /// 0 = no varyings (the VS only emits `BuiltIn` outputs);
    /// dispatcher skips capture + passes `null` for
    /// `in_varyings_ptr` to the FS.  Populated by the ICD at
    /// vkCreateGraphicsPipelines via a SPIR-V scan of the VS
    /// module.
    #[serde(default)]
    pub vs_varying_bytes: u32,
    /// True when the FS samples a texture with implicit LOD
    /// (`OpImageSampleImplicitLod` + variants).  Gates the
    /// rasterizer's per-pixel implicit mip selection so
    /// explicit-LOD-only shaders keep their shared texture
    /// descriptor intact.  Populated by the ICD via a
    /// SPIR-V scan of the FS module.
    #[serde(default)]
    pub fs_uses_implicit_lod: bool,
    /// MSAA rasterization sample count from
    /// `VkPipelineMultisampleStateCreateInfo::rasterization
    /// Samples` (1 = no MSAA).  The rasterizer does coverage-
    /// resolved multisampling when > 1.
    #[serde(default = "default_sample_count")]
    pub sample_count: u32,
    /// True when the fragment shader uses screen-space
    /// derivative ops (`OpDPdx`/`DPdy`/`Fwidth` + Fine/Coarse
    /// variants).  Gates the rasterizer's 2x2-quad lockstep
    /// re-execution path: derivative shaders shade in quads so
    /// the runtime `atrium_deriv` helper can return real
    /// finite-difference values.  Populated by the ICD via a
    /// SPIR-V scan of the FS module.
    #[serde(default)]
    pub fs_uses_derivatives: bool,
    /// True when the fragment shader writes `gl_FragDepth` (the
    /// SPIR-V `DepthReplacing` execution mode).  Gates the
    /// rasterizer's late-depth path: depth test + write run after
    /// the FS against the shader-produced depth instead of the
    /// interpolated `gl_FragCoord.z`.  Populated by the ICD via a
    /// scan of the FS module.
    #[serde(default)]
    pub fs_writes_depth: bool,
    /// Whether colour logic operations are enabled across the colour
    /// attachments (`VkPipelineColorBlendStateCreateInfo::logicOpEnable`).
    #[serde(default)]
    pub logic_op_enable: bool,
    /// Colour logic operation when `logic_op_enable` is true
    /// (`VkPipelineColorBlendStateCreateInfo::logicOp`). Defaults to
    /// [`Tier2LogicOp::Copy`].
    #[serde(default)]
    pub logic_op: Tier2LogicOp,
    /// Static blend constant colour from
    /// `VkPipelineColorBlendStateCreateInfo::blendConstants`.
    /// Defaults to `[0.0; 4]` when `pColorBlendState` is null or on
    /// blobs encoded before this field existed.
    #[serde(default)]
    pub blend_constants: [f32; 4],
    /// `(binding, divisor)` pairs from `VkPipelineVertexInputDivisorStateCreateInfo`.
    /// Omitted bindings default to divisor `1`.
    #[serde(default)]
    pub binding_divisors: Vec<(u32, u32)>,
    /// True when dynamic rendering `VkPipelineRenderingCreateInfo::depthAttachmentFormat == VK_FORMAT_UNDEFINED`.
    #[serde(default)]
    pub depth_attachment_unused: bool,
    /// True when dynamic rendering `VkPipelineRenderingCreateInfo::stencilAttachmentFormat == VK_FORMAT_UNDEFINED`.
    #[serde(default)]
    pub stencil_attachment_unused: bool,
    /// Per-attachment bitmask from `VkPipelineColorWriteCreateInfoEXT` (`u32::MAX` = all enabled).
    #[serde(default = "default_color_write_enable_mask")]
    pub color_write_enable_mask: u32,
    /// True when `VK_DYNAMIC_STATE_VERTEX_INPUT_EXT` is enabled (`vkCmdSetVertexInputEXT`).
    #[serde(default)]
    pub dynamic_vertex_input: bool,
    /// `VkSpecializationInfo` overrides for the vertex shader stage.
    #[serde(default)]
    pub vs_spec_overrides: Vec<(u32, u32)>,
    /// `VkSpecializationInfo` overrides for the fragment shader stage.
    #[serde(default)]
    pub fs_spec_overrides: Vec<(u32, u32)>,
    /// True when `VK_EXT_depth_clip_control` sets `negativeOneToOne = VK_TRUE`.
    #[serde(default)]
    pub negative_one_to_one: bool,
    /// When true, enable bounds-checked OOB buffer access (`VK_EXT_pipeline_robustness` / `robustBufferAccess`).
    #[serde(default)]
    pub robust_buffer_access: bool,
}

fn default_sample_count() -> u32 { 1 }
fn default_color_write_enable_mask() -> u32 { u32::MAX }

/// The same state as a blob that names no field: one sample, every colour
/// write enabled. A derived `Default` would give a zero write-enable mask,
/// which draws nothing.
impl Default for Tier2PipelineStateBlob {
    fn default() -> Self {
        Self {
            vertex_input: VertexInputState::default(),
            depth: None,
            blend: None,
            blend_extra: Vec::new(),
            raster: None,
            topology: Tier2PrimitiveTopology::default(),
            primitive_restart_enable: false,
            stencil: None,
            vs_varying_bytes: 0,
            fs_uses_implicit_lod: false,
            sample_count: default_sample_count(),
            fs_uses_derivatives: false,
            fs_writes_depth: false,
            logic_op_enable: false,
            logic_op: Tier2LogicOp::default(),
            blend_constants: [0.0; 4],
            binding_divisors: Vec::new(),
            depth_attachment_unused: false,
            stencil_attachment_unused: false,
            color_write_enable_mask: default_color_write_enable_mask(),
            dynamic_vertex_input: false,
            vs_spec_overrides: Vec::new(),
            fs_spec_overrides: Vec::new(),
            negative_one_to_one: false,
            robust_buffer_access: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_blob_matches_an_empty_decoded_blob() {
        let d = Tier2PipelineStateBlob::default();
        assert_eq!(d.color_write_enable_mask, u32::MAX);
        assert_eq!(d.sample_count, 1);
    }

    #[test]
    fn vertex_input_state_validates_referenced_bindings() {
        let st = VertexInputState {
            bindings: vec![
                VertexBindingDesc { binding: 0, stride: 12, per_instance: false },
            ],
            attributes: vec![
                VertexAttributeDesc {
                    location: 0, binding: 0,
                    format: VertexFormat::R32g32b32Sfloat, offset: 0,
                },
            ],
        };
        assert!(st.validate().is_ok());
    }

    #[test]
    fn vertex_input_state_rejects_unknown_binding() {
        let st = VertexInputState {
            bindings: vec![],
            attributes: vec![VertexAttributeDesc {
                location: 0, binding: 7,
                format: VertexFormat::R32Sfloat, offset: 0,
            }],
        };
        assert!(st.validate().is_err());
    }

    #[test]
    fn vertex_input_state_rejects_overrun() {
        let st = VertexInputState {
            bindings: vec![VertexBindingDesc {
                binding: 0, stride: 8, per_instance: false,
            }],
            attributes: vec![VertexAttributeDesc {
                location: 0, binding: 0,
                format: VertexFormat::R32g32b32Sfloat, offset: 0,
            }],
        };
        let err = st.validate().unwrap_err();
        assert!(err.contains("overruns"), "{err}");
    }

    #[test]
    fn vertex_input_state_rejects_duplicate_binding_and_location_and_overflow() {
        let dup_bind = VertexInputState {
            bindings: vec![
                VertexBindingDesc { binding: 0, stride: 12, per_instance: false },
                VertexBindingDesc { binding: 0, stride: 16, per_instance: false },
            ],
            attributes: vec![],
        };
        assert!(dup_bind.validate().unwrap_err().contains("duplicate vertex binding"));

        let dup_loc = VertexInputState {
            bindings: vec![VertexBindingDesc { binding: 0, stride: 24, per_instance: false }],
            attributes: vec![
                VertexAttributeDesc { location: 1, binding: 0, format: VertexFormat::R32Sfloat, offset: 0 },
                VertexAttributeDesc { location: 1, binding: 0, format: VertexFormat::R32Sfloat, offset: 4 },
            ],
        };
        assert!(dup_loc.validate().unwrap_err().contains("duplicate vertex attribute"));

        let huge_off = VertexInputState {
            bindings: vec![VertexBindingDesc { binding: 0, stride: u32::MAX, per_instance: false }],
            attributes: vec![VertexAttributeDesc {
                location: 0,
                binding: 0,
                format: VertexFormat::R32g32b32a32Sfloat,
                offset: u32::MAX - 2,
            }],
        };
        assert!(huge_off.validate().is_err());
    }

    #[test]
    fn tier2_pipeline_state_blob_postcard_roundtrip() {
        let blob = Tier2PipelineStateBlob {
            vertex_input: VertexInputState {
                bindings: vec![VertexBindingDesc {
                    binding: 0, stride: 20, per_instance: false,
                }],
                attributes: vec![
                    VertexAttributeDesc {
                        location: 0, binding: 0,
                        format: VertexFormat::R32g32b32Sfloat, offset: 0,
                    },
                    VertexAttributeDesc {
                        location: 1, binding: 0,
                        format: VertexFormat::R32g32Sfloat, offset: 12,
                    },
                ],
            },
            depth: None,
            blend: None,
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back.vertex_input, blob.vertex_input);
        assert_eq!(back.depth, blob.depth);
    }

    #[test]
    fn validate_vulkan_allows_offset_exceeding_stride() {
        let vi = VertexInputState {
            bindings: vec![VertexBindingDesc {
                binding: 1,
                stride: 8,
                per_instance: false,
            }],
            attributes: vec![VertexAttributeDesc {
                location: 1,
                binding: 1,
                format: VertexFormat::R32g32Sfloat,
                offset: 64,
            }],
        };
        assert!(vi.validate().is_err());
        assert!(vi.validate_vulkan().is_ok());

        let bad_missing = VertexInputState {
            bindings: vec![],
            attributes: vi.attributes.clone(),
        };
        assert!(bad_missing.validate_vulkan().is_err());

        let bad_dup_loc = VertexInputState {
            bindings: vi.bindings.clone(),
            attributes: vec![
                VertexAttributeDesc {
                    location: 0,
                    binding: 1,
                    format: VertexFormat::R32Sint,
                    offset: 0,
                },
                VertexAttributeDesc {
                    location: 0,
                    binding: 1,
                    format: VertexFormat::R32Uint,
                    offset: 4,
                },
            ],
        };
        assert!(bad_dup_loc.validate_vulkan().is_err());

        let bad_overflow = VertexInputState {
            bindings: vi.bindings,
            attributes: vec![VertexAttributeDesc {
                location: 0,
                binding: 1,
                format: VertexFormat::R32Sint,
                offset: (1u32 << 31) - 2,
            }],
        };
        assert!(bad_overflow.validate_vulkan().is_err());
    }

    #[test]
    fn tier2_pipeline_state_blob_with_depth_and_blend_roundtrip() {
        let blob = Tier2PipelineStateBlob {
            vertex_input: VertexInputState::default(),
            depth: Some(Tier2DepthState {
                test_enable: true, write_enable: true,
                ..Default::default()
            }),
            blend: Some(Tier2BlendState {
                enable: true,
                color_src: Tier2BlendFactor::SrcAlpha,
                color_dst: Tier2BlendFactor::OneMinusSrcAlpha,
                alpha_src: Tier2BlendFactor::One,
                alpha_dst: Tier2BlendFactor::Zero,
                color_op: Tier2BlendOp::Add,
                alpha_op: Tier2BlendOp::Add,
                write_mask_rgba: [true, true, true, false],
            }),
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back.depth, blob.depth);
        assert_eq!(back.blend, blob.blend);
    }

    #[test]
    fn tier2_raster_polygon_mode_roundtrip() {
        let blob = Tier2PipelineStateBlob {
            raster: Some(Tier2RasterState {
                cull_mode: Tier2CullMode::Back,
                front_face: Tier2FrontFace::Clockwise,
                polygon_mode: Tier2PolygonMode::Line,
                depth_clamp_enable: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        let r = back.raster.unwrap();
        assert_eq!(r.polygon_mode, Tier2PolygonMode::Line);
        assert!(r.depth_clamp_enable);
    }

    #[test]
    fn tier2_logic_op_all_variants_and_blob_roundtrip() {
        assert_eq!(Tier2LogicOp::default(), Tier2LogicOp::Copy);
        assert_eq!(Tier2LogicOp::from_vk(16), None);
        assert_eq!(Tier2LogicOp::from_vk(u32::MAX), None);

        let all = [
            Tier2LogicOp::Clear,
            Tier2LogicOp::And,
            Tier2LogicOp::AndReverse,
            Tier2LogicOp::Copy,
            Tier2LogicOp::AndInverted,
            Tier2LogicOp::NoOp,
            Tier2LogicOp::Xor,
            Tier2LogicOp::Or,
            Tier2LogicOp::Nor,
            Tier2LogicOp::Equivalent,
            Tier2LogicOp::Invert,
            Tier2LogicOp::OrReverse,
            Tier2LogicOp::CopyInverted,
            Tier2LogicOp::OrInverted,
            Tier2LogicOp::Nand,
            Tier2LogicOp::Set,
        ];
        for (idx, &op) in all.iter().enumerate() {
            let vk = u32::try_from(idx).unwrap();
            assert_eq!(op.as_u32(), vk);
            assert_eq!(Tier2LogicOp::from_vk(vk), Some(op));

            let blob = Tier2PipelineStateBlob {
                logic_op_enable: true,
                logic_op: op,
                ..Default::default()
            };
            let bytes = postcard::to_allocvec(&blob).unwrap();
            let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
            assert!(back.logic_op_enable);
            assert_eq!(back.logic_op, op);
        }

        let default_blob = Tier2PipelineStateBlob::default();
        assert!(!default_blob.logic_op_enable);
        assert_eq!(default_blob.logic_op, Tier2LogicOp::Copy);
        let bytes = postcard::to_allocvec(&default_blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        assert!(!back.logic_op_enable);
        assert_eq!(back.logic_op, Tier2LogicOp::Copy);
    }

    #[test]
    fn tier2_blend_factor_constant_color_roundtrip() {
        for factor in [
            Tier2BlendFactor::ConstantColor,
            Tier2BlendFactor::OneMinusConstantColor,
            Tier2BlendFactor::ConstantAlpha,
            Tier2BlendFactor::OneMinusConstantAlpha,
        ] {
            let blob = Tier2PipelineStateBlob {
                blend: Some(Tier2BlendState {
                    enable: true,
                    color_src: factor,
                    color_dst: factor,
                    alpha_src: factor,
                    alpha_dst: factor,
                    color_op: Tier2BlendOp::Add,
                    alpha_op: Tier2BlendOp::Add,
                    write_mask_rgba: [true; 4],
                }),
                ..Default::default()
            };
            let bytes = postcard::to_allocvec(&blob).unwrap();
            let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
            assert_eq!(back.blend, blob.blend);
        }
    }

    #[test]
    fn tier2_blend_constants_roundtrip_and_default() {
        assert_eq!(Tier2PipelineStateBlob::default().blend_constants, [0.0; 4]);
        let blob = Tier2PipelineStateBlob {
            blend_constants: [0.25, 0.5, 0.75, 1.0],
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back.blend_constants, [0.25, 0.5, 0.75, 1.0]);
    }

    #[test]
    fn tier2_wave39_fields_roundtrip_and_default() {
        let def = Tier2PipelineStateBlob::default();
        assert!(def.binding_divisors.is_empty());
        assert!(!def.depth_attachment_unused);
        assert!(!def.stencil_attachment_unused);

        let blob = Tier2PipelineStateBlob {
            binding_divisors: vec![(0, 0), (2, 3)],
            depth_attachment_unused: true,
            stencil_attachment_unused: true,
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back.binding_divisors, vec![(0, 0), (2, 3)]);
        assert!(back.depth_attachment_unused);
        assert!(back.stencil_attachment_unused);
    }

    #[test]
    fn tier2_wave41_fields_roundtrip_and_default() {
        let def = Tier2PipelineStateBlob::default();
        assert!(!def.negative_one_to_one);
        let r_def = Tier2RasterState::default();
        assert_eq!(r_def.depth_clip_enable, None);
        assert!(!r_def.provoking_vertex_last);

        let blob = Tier2PipelineStateBlob {
            raster: Some(Tier2RasterState {
                depth_clamp_enable: true,
                depth_clip_enable: Some(true),
                provoking_vertex_last: true,
                ..Default::default()
            }),
            negative_one_to_one: true,
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        let r = back.raster.unwrap();
        assert!(r.depth_clamp_enable);
        assert_eq!(r.depth_clip_enable, Some(true));
        assert!(r.provoking_vertex_last);
        assert!(back.negative_one_to_one);
    }

    #[test]
    fn tier2_wave44_fields_roundtrip_and_default() {
        let def = Tier2PipelineStateBlob::default();
        assert!(!def.robust_buffer_access);
        let c_def = Tier2ComputeStateBlob::default();
        assert!(!c_def.robust_buffer_access);
        let r_def = Tier2RasterState::default();
        assert_eq!(r_def.depth_bias_representation, 0);
        assert!(!r_def.depth_bias_exact);

        let blob = Tier2PipelineStateBlob {
            raster: Some(Tier2RasterState {
                depth_bias_enable: true,
                depth_bias_representation: 2,
                depth_bias_exact: true,
                ..Default::default()
            }),
            robust_buffer_access: true,
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        let r = back.raster.unwrap();
        assert_eq!(r.depth_bias_representation, 2);
        assert!(r.depth_bias_exact);
        assert!(back.robust_buffer_access);

        let c_blob = Tier2ComputeStateBlob {
            robust_buffer_access: true,
            ..Default::default()
        };
        let c_bytes = postcard::to_allocvec(&c_blob).unwrap();
        let c_back: Tier2ComputeStateBlob = postcard::from_bytes(&c_bytes).unwrap();
        assert!(c_back.robust_buffer_access);
    }

    #[test]
    fn tier2_wave45_fields_roundtrip_and_default() {
        let r_def = Tier2RasterState::default();
        assert_eq!(r_def.line_rasterization_mode, 0);
        assert!(!r_def.depth_clamp_zero_one);
        let blob = Tier2PipelineStateBlob {
            raster: Some(Tier2RasterState {
                line_rasterization_mode: 2,
                depth_clamp_zero_one: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let bytes = postcard::to_allocvec(&blob).unwrap();
        let back: Tier2PipelineStateBlob = postcard::from_bytes(&bytes).unwrap();
        let r = back.raster.unwrap();
        assert_eq!(r.line_rasterization_mode, 2);
        assert!(r.depth_clamp_zero_one);
    }
}
