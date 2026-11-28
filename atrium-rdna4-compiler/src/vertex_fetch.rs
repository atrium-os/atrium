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

/// Compile a vertex shader using the explicit packed-position ABI. Before
/// submission the graphics service must validate the bound buffer with
/// [`draw_range`] and provide its own buffer address plus the binding offset.
pub fn compile(f: &Function, attributes: &[VertexAttribute]) -> Result<Binary, Error> {
    if attributes != [PACKED_POSITION]
        || f.stage != Stage::Vertex
        || !matches!(f.inputs.as_slice(), [input] if input.location == 0 && input.ty == Ty::V(Scalar::F32, 3))
    {
        return Err(Error::Unsupported(
            "vertex fetch needs one per-vertex packed R32G32B32_SFLOAT at binding 0 location 0"
                .into(),
        ));
    }
    let mut abi = crate::Abi::for_function(f);
    abi.packed_position = true;
    crate::compile_with_abi(f, &Options::default(), abi)
}

/// Byte window of a non-indexed draw relative to its buffer, including the
/// byte offset supplied to BindVertexBuffers. The GLOBAL instruction uses a
/// 32-bit lane offset, so reject any work that could overflow that operand.
pub fn draw_range(
    buffer_bytes: u64,
    binding_offset: u64,
    first_vertex: u32,
    vertex_count: u32,
) -> Result<Range<u64>, Error> {
    let invalid =
        || Error::Unsupported("vertex fetch outside bound buffer or native address range".into());
    if binding_offset % 4 != 0 || binding_offset > buffer_bytes {
        return Err(invalid());
    }
    if vertex_count == 0 {
        return Ok(binding_offset..binding_offset);
    }
    let stride = u64::from(PACKED_POSITION.stride);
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
