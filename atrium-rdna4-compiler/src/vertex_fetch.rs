//! Flexible vertex attribute fetch for the RDNA4 graphics profile.
use crate::{Binary, Error, Options};
use atrium_gir::{Function, Scalar, Stage};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// `VK_FORMAT_R8G8B8A8_UNORM`.
pub const FORMAT_R8G8B8A8_UNORM: u32 = 37;
/// `VK_FORMAT_A2B10G10R10_UNORM_PACK32`.
pub const FORMAT_A2B10G10R10_UNORM: u32 = 58;
/// `VK_FORMAT_R16G16_SFLOAT`.
pub const FORMAT_R16G16_SFLOAT: u32 = 76;
/// `VK_FORMAT_R16G16B16A16_SFLOAT`.
pub const FORMAT_R16G16B16A16_SFLOAT: u32 = 97;
/// `VK_FORMAT_R32_SFLOAT`.
pub const FORMAT_R32_SFLOAT: u32 = 100;
/// `VK_FORMAT_R32G32_SFLOAT`.
pub const FORMAT_R32G32_SFLOAT: u32 = 103;
/// `VK_FORMAT_R32G32B32_SFLOAT`.
pub const FORMAT_R32G32B32_SFLOAT: u32 = 106;
/// `VK_FORMAT_R32G32B32A32_SFLOAT`.
pub const FORMAT_R32G32B32A32_SFLOAT: u32 = 109;

/// Maximum number of vertex buffer bindings supported.
pub const MAX_VERTEX_BINDINGS: u32 = 4;

/// Decoded vertex attribute format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertexFormat {
    /// `VK_FORMAT_R32_SFLOAT`.
    R32Sfloat,
    /// `VK_FORMAT_R32G32_SFLOAT`.
    R32G32Sfloat,
    /// `VK_FORMAT_R32G32B32_SFLOAT`.
    R32G32B32Sfloat,
    /// `VK_FORMAT_R32G32B32A32_SFLOAT`.
    R32G32B32A32Sfloat,
    /// `VK_FORMAT_R8G8B8A8_UNORM`.
    R8G8B8A8Unorm,
    /// `VK_FORMAT_A2B10G10R10_UNORM_PACK32`.
    A2b10g10r10Unorm,
    /// `VK_FORMAT_R16G16_SFLOAT`.
    R16G16Sfloat,
    /// `VK_FORMAT_R16G16B16A16_SFLOAT`.
    R16G16B16A16Sfloat,
}

impl VertexFormat {
    /// Map a Vulkan `VkFormat` value to [`VertexFormat`].
    pub fn from_vk_format(format: u32) -> Option<Self> {
        match format {
            FORMAT_R32_SFLOAT => Some(Self::R32Sfloat),
            FORMAT_R32G32_SFLOAT => Some(Self::R32G32Sfloat),
            FORMAT_R32G32B32_SFLOAT => Some(Self::R32G32B32Sfloat),
            FORMAT_R32G32B32A32_SFLOAT => Some(Self::R32G32B32A32Sfloat),
            FORMAT_R8G8B8A8_UNORM => Some(Self::R8G8B8A8Unorm),
            FORMAT_A2B10G10R10_UNORM => Some(Self::A2b10g10r10Unorm),
            FORMAT_R16G16_SFLOAT => Some(Self::R16G16Sfloat),
            FORMAT_R16G16B16A16_SFLOAT => Some(Self::R16G16B16A16Sfloat),
            _ => None,
        }
    }

    /// Number of decoded scalar components (1..=4).
    pub fn components(self) -> u8 {
        match self {
            Self::R32Sfloat => 1,
            Self::R32G32Sfloat | Self::R16G16Sfloat => 2,
            Self::R32G32B32Sfloat => 3,
            Self::R32G32B32A32Sfloat | Self::R8G8B8A8Unorm | Self::A2b10g10r10Unorm | Self::R16G16B16A16Sfloat => 4,
        }
    }

    /// Byte footprint of one attribute element.
    pub fn byte_size(self) -> u32 {
        match self {
            Self::R32Sfloat | Self::R8G8B8A8Unorm | Self::A2b10g10r10Unorm | Self::R16G16Sfloat => 4,
            Self::R32G32Sfloat | Self::R16G16B16A16Sfloat => 8,
            Self::R32G32B32Sfloat => 12,
            Self::R32G32B32A32Sfloat => 16,
        }
    }
}

/// A pipeline attribute resolved against its binding description. Format uses
/// the Vulkan VkFormat value. The compiler does not inspect an app's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexAttribute {
    /// Shader input location.
    pub location: u32,
    /// Vertex buffer binding.
    pub binding: u32,
    /// VkFormat of the source data.
    pub format: u32,
    /// Bytes from the start of the element to the attribute.
    pub offset: u32,
    /// Byte distance between successive elements.
    pub stride: u32,
    /// True for VK_VERTEX_INPUT_RATE_INSTANCE.
    pub per_instance: bool,
}

/// Packed 32-bit XYZ positions at binding and location zero.
pub const PACKED_POSITION: VertexAttribute = VertexAttribute {
    location: 0,
    binding: 0,
    format: 106, // VK_FORMAT_R32G32B32_SFLOAT
    offset: 0,
    stride: 12,
    per_instance: false,
};

/// The position and RGBA fields of a single interleaved vertex.
pub const POSITION_COLOR: [VertexAttribute; 2] = [
    VertexAttribute {
        stride: 28,
        ..PACKED_POSITION
    },
    VertexAttribute {
        location: 1,
        format: 109, // VK_FORMAT_R32G32B32A32_SFLOAT
        offset: 12,
        stride: 28,
        ..PACKED_POSITION
    },
];

/// Checked vertex layouts supported by the compiler and graphics service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Three packed position floats.
    Position,
    /// Three position floats followed by four color floats.
    PositionColor,
}

impl Layout {
    /// The complete binding-zero attribute descriptions.
    pub fn attributes(self) -> &'static [VertexAttribute] {
        match self {
            Self::Position => &[PACKED_POSITION],
            Self::PositionColor => &POSITION_COLOR,
        }
    }

    /// Bytes between consecutive vertices.
    pub fn stride(self) -> u32 {
        self.attributes()[0].stride
    }
}

/// Compile with an explicit fetch layout (up to 4 bindings, arbitrary strides/offsets,
/// per-vertex or per-instance rate, and all supported [`VertexFormat`]s).
pub fn compile(f: &Function, attributes: &[VertexAttribute]) -> Result<Binary, Error> {
    compile_with(f, attributes, &Options::default())
}

/// [`compile`] with explicit compiler options.
pub fn compile_with(
    f: &Function,
    attributes: &[VertexAttribute],
    options: &Options,
) -> Result<Binary, Error> {
    compile_with_prim_export(f, attributes, false, options)
}

/// [`compile_with`] additionally enabling NGG `gs_prim_id` (`v1`) export to
/// the attribute ring when `gs_prim_export` is true (required when the paired
/// fragment shader reads `BuiltIn::PrimitiveId`).
pub fn compile_with_prim_export(
    f: &Function,
    attributes: &[VertexAttribute],
    gs_prim_export: bool,
    options: &Options,
) -> Result<Binary, Error> {
    if f.stage != Stage::Vertex {
        return Err(Error::Unsupported(
            "vertex fetch layout only applies to vertex shaders".into(),
        ));
    }
    let mut locations = HashSet::new();
    let mut bindings: HashMap<u32, (u32, bool)> = HashMap::new();
    for a in attributes {
        if a.binding >= MAX_VERTEX_BINDINGS {
            return Err(Error::Unsupported(format!(
                "vertex binding {} exceeds maximum {MAX_VERTEX_BINDINGS}",
                a.binding
            )));
        }
        let Some(fmt) = VertexFormat::from_vk_format(a.format) else {
            return Err(Error::Unsupported(format!(
                "unsupported vertex VkFormat {}",
                a.format
            )));
        };
        if a.offset % 4 != 0 || a.stride % 4 != 0 {
            return Err(Error::Unsupported(
                "vertex attribute offset and stride must be 4-byte aligned".into(),
            ));
        }
        if u64::from(a.offset) + u64::from(fmt.byte_size()) > (1 << 31) {
            return Err(Error::Unsupported(
                "vertex attribute offset + byte_size exceeds 2 GiB range".into(),
            ));
        }
        if !locations.insert(a.location) {
            return Err(Error::Unsupported(format!(
                "duplicate vertex attribute location {}",
                a.location
            )));
        }
        if let Some(&(stride, per_instance)) = bindings.get(&a.binding) {
            if stride != a.stride || per_instance != a.per_instance {
                return Err(Error::Unsupported(format!(
                    "conflicting stride/rate on vertex binding {}",
                    a.binding
                )));
            }
        } else {
            bindings.insert(a.binding, (a.stride, a.per_instance));
        }
    }
    for input in &f.inputs {
        if input.ty.scalar() != Scalar::F32 {
            return Err(Error::Unsupported(
                "non-f32 vertex shader input requires matching integer fetch".into(),
            ));
        }
        if !attributes.iter().any(|a| a.location == input.location) {
            return Err(Error::Unsupported(format!(
                "vertex shader input location {} missing from fetch attributes",
                input.location
            )));
        }
    }
    let mut abi = crate::Abi::for_function(f);
    abi.vertex_attributes = attributes.to_vec();
    abi.set_gs_prim_export(gs_prim_export);
    crate::compile_with_abi(f, options, abi)
}

/// Byte window for a draw with `stride` bytes per element.
pub fn draw_range_for(
    stride: u32,
    buffer_bytes: u64,
    binding_offset: u64,
    first_vertex: u32,
    vertex_count: u32,
) -> Result<Range<u64>, Error> {
    draw_range_for_attrs(
        stride,
        &[],
        buffer_bytes,
        binding_offset,
        first_vertex,
        vertex_count,
    )
}

/// Byte window for a draw with `stride` bytes per element and explicit
/// [`VertexAttribute`]s (validating each attribute's `offset + byte_size`
/// even when `stride == 0`).
pub fn draw_range_for_attrs(
    stride: u32,
    attributes: &[VertexAttribute],
    buffer_bytes: u64,
    binding_offset: u64,
    first_vertex: u32,
    vertex_count: u32,
) -> Result<Range<u64>, Error> {
    let invalid = || {
        Error::Unsupported("vertex fetch outside bound buffer or native address range".into())
    };
    if binding_offset % 4 != 0 || binding_offset > buffer_bytes {
        return Err(invalid());
    }
    let mut max_attr_end: u64 = 0;
    for attr in attributes {
        let fmt = VertexFormat::from_vk_format(attr.format).ok_or_else(invalid)?;
        if attr.offset % 4 != 0 {
            return Err(invalid());
        }
        let attr_end = u64::from(attr.offset)
            .checked_add(u64::from(fmt.byte_size()))
            .ok_or_else(invalid)?;
        max_attr_end = max_attr_end.max(attr_end);
    }
    if vertex_count == 0 {
        return Ok(binding_offset..binding_offset);
    }
    let stride = u64::from(stride);
    let start = u64::from(first_vertex)
        .checked_mul(stride)
        .ok_or_else(invalid)?;
    let stride_end = u64::from(first_vertex)
        .checked_add(u64::from(vertex_count))
        .and_then(|n| n.checked_mul(stride))
        .ok_or_else(invalid)?;
    let last_elem_start = u64::from(first_vertex)
        .checked_add(u64::from(vertex_count - 1))
        .and_then(|n| n.checked_mul(stride))
        .ok_or_else(invalid)?;
    let attr_end = last_elem_start
        .checked_add(max_attr_end)
        .ok_or_else(invalid)?;
    let end = stride_end.max(attr_end);
    // Keep the byte offset in the nonnegative signed-dword range on GFX12.
    if end > 1 << 31 {
        return Err(invalid());
    }
    let phys_start = binding_offset.checked_add(start).ok_or_else(invalid)?;
    let phys_end = binding_offset
        .checked_add(end)
        .filter(|&n| n <= buffer_bytes)
        .ok_or_else(invalid)?;
    Ok(phys_start..phys_end)
}

/// Byte window for the packed-position profile.
pub fn draw_range(
    buffer_bytes: u64,
    binding_offset: u64,
    first_vertex: u32,
    vertex_count: u32,
) -> Result<Range<u64>, Error> {
    Layout::Position.draw_range(buffer_bytes, binding_offset, first_vertex, vertex_count)
}

impl Layout {
    /// Byte window including the binding offset. Reject draws that exceed
    /// either the physical buffer or the GLOBAL signed-dword lane offset.
    pub fn draw_range(
        self,
        buffer_bytes: u64,
        binding_offset: u64,
        first_vertex: u32,
        vertex_count: u32,
    ) -> Result<Range<u64>, Error> {
        draw_range_for_attrs(
            self.stride(),
            self.attributes(),
            buffer_bytes,
            binding_offset,
            first_vertex,
            vertex_count,
        )
    }
}
