//! Vertex attributes admitted by the first non-indexed graphics profile.
use crate::{Binary, Error, Options};
use atrium_gir::{Function, Scalar, Stage, Ty};
use std::ops::Range;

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

/// Compile with an explicit fetch layout. The graphics service must validate
/// the real buffer with the matching [`Layout::draw_range`] before submission.
pub fn compile(f: &Function, attributes: &[VertexAttribute]) -> Result<Binary, Error> {
    let layout = [Layout::Position, Layout::PositionColor]
        .into_iter()
        .find(|layout| {
            let expected = layout.attributes();
            expected.len() == attributes.len() && expected.iter().all(|a| attributes.contains(a))
        });
    let Some(layout) = layout else {
        return Err(Error::Unsupported("unsupported vertex fetch layout".into()));
    };
    if f.stage != Stage::Vertex
        || f.inputs.len() != attributes.len()
        || !attributes.iter().all(|a| {
            f.inputs.iter().any(|i| {
                i.location == a.location
                    && i.ty == Ty::V(Scalar::F32, if a.location == 0 { 3 } else { 4 })
            })
        })
    {
        return Err(Error::Unsupported(
            "vertex shader inputs do not match the fetch layout".into(),
        ));
    }
    let mut abi = crate::Abi::for_function(f);
    abi.vertex_fetch = Some(layout);
    abi.promote_descriptor_table_if_needed();
    crate::compile_with_abi(f, &Options::default(), abi)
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
        let invalid = || {
            Error::Unsupported("vertex fetch outside bound buffer or native address range".into())
        };
        if binding_offset % 4 != 0 || binding_offset > buffer_bytes {
            return Err(invalid());
        }
        if vertex_count == 0 {
            return Ok(binding_offset..binding_offset);
        }
        let stride = u64::from(self.stride());
        let start = u64::from(first_vertex) * stride;
        let end = (u64::from(first_vertex) + u64::from(vertex_count)) * stride;
        // Keep the byte offset in the nonnegative signed-dword range on GFX12.
        if end > 1 << 31 {
            return Err(invalid());
        }
        let end = binding_offset
            .checked_add(end)
            .filter(|&n| n <= buffer_bytes)
            .ok_or_else(invalid)?;
        Ok((binding_offset + start)..end)
    }
}
