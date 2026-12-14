//! Frame command stream framing — packed records of `FrameOp` +
//! body bytes, used inside `SubmitFramePayload::command_buf`.
//!
//! Each record carries a fixed 8-byte header:
//!
//! ```text
//!   offset  size  field
//!   0       2     op       (u16, FrameOp::as_u16)
//!   2       1     flags    (currently reserved; must be 0)
//!   3       1     _pad     (must be 0)
//!   4       4     length   (u32, total record bytes including header)
//! ```
//!
//! Followed by `length - 8` bytes of op-specific body. Bodies are
//! laid out as plain little-endian C structs (no postcard / serde
//! framing — at this layer we are on the hot path and want
//! memcpy-friendly encoding).
//!
//! The bodies are not yet typed in this crate; Phase 1 ships the
//! framing machinery and lets clients write raw bytes per op.
//! Phase 2 lands the typed body builders alongside the Vulkan ICD
//! work, where the same Vulkan command-buffer recording surface
//! benefits from strongly-typed encoders.
//!
//! See `docs/spec/aqueduct-gpu.md` §5 for the frame-op table.

use thiserror::Error;

use crate::opcodes::FrameOp;

/// Header size in bytes (op:u16 + flags:u8 + _pad:u8 + length:u32).
pub const RECORD_HEADER_LEN: usize = 8;

/// Build a frame command stream incrementally, then take the
/// underlying byte buffer to hand to `SubmitFramePayload::command_buf`.
///
/// The builder owns a growable `Vec<u8>`; each `push_*` call appends
/// a record header + the caller-supplied body. The builder enforces
/// only that:
///
/// - The body length fits in u32 (i.e. ≤ ~4 GiB; well-bounded for
///   any realistic frame).
/// - The total command-stream size stays under the per-connection
///   `max_frame_bytes` cap negotiated at handshake (caller-supplied
///   here; the client wires it up).
///
/// Semantic validity (e.g., "every `BeginRenderPass` is paired with
/// an `EndRenderPass`", "draws only between Begin/End") is not
/// enforced at this layer. The host endpoint's parser catches
/// violations during dispatch and surfaces them as
/// `OP_GPU_VALIDATION_ERR`.
#[derive(Debug, Clone)]
pub struct FrameBuilder {
    buf: Vec<u8>,
    cap: u32,
}

/// Errors that can occur while building or decoding a frame stream.
#[derive(Debug, Error)]
pub enum FrameDecodeError {
    /// The buffer ran out of bytes mid-record.
    #[error("truncated record at offset {0}")]
    Truncated(usize),
    /// A record's `length` field is smaller than the minimum header.
    #[error("invalid record length {length} at offset {offset}")]
    InvalidLength {
        /// Position in the buffer.
        offset: usize,
        /// The bad length field.
        length: u32,
    },
    /// Recognised but malformed: opcode unknown to this protocol version.
    #[error("unknown frame op {0:#06x} at offset {1}")]
    UnknownOp(u16, usize),
    /// The reserved flags byte was non-zero.
    #[error("non-zero reserved flags byte at offset {0}")]
    InvalidFlags(usize),
    /// Buffer would grow past the configured cap.
    #[error("frame command stream would exceed cap of {cap} bytes")]
    OverCap {
        /// The cap the builder was configured with.
        cap: u32,
    },
    /// A command body failed validation before encoding.
    #[error("invalid frame record body: {0}")]
    InvalidBody(&'static str),
}

impl FrameBuilder {
    /// Create a new builder with the given maximum buffer size in
    /// bytes (typically `HandshakeResponse::max_frame_bytes`).
    pub fn new(max_bytes: u32) -> Self {
        Self { buf: Vec::new(), cap: max_bytes }
    }

    /// Append a record. Returns an error if appending would exceed
    /// the cap or if `body.len() + HEADER_LEN > u32::MAX`.
    pub fn push(&mut self, op: FrameOp, body: &[u8]) -> Result<(), FrameDecodeError> {
        let total = (body.len() as u64) + RECORD_HEADER_LEN as u64;
        if total > u32::MAX as u64 {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::MAX,
            });
        }
        if (self.buf.len() as u64) + total > self.cap as u64 {
            return Err(FrameDecodeError::OverCap { cap: self.cap });
        }
        let total = total as u32;

        // 8-byte header, little-endian.
        self.buf.extend_from_slice(&op.as_u16().to_le_bytes());
        self.buf.push(0); // flags
        self.buf.push(0); // _pad
        self.buf.extend_from_slice(&total.to_le_bytes());
        self.buf.extend_from_slice(body);
        Ok(())
    }

    /// Current size of the command stream in bytes.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether the builder has any records yet.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Clear all records; the buffer's capacity is preserved so
    /// subsequent frames don't re-allocate.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Consume the builder and return the underlying buffer.
    pub fn into_buf(self) -> Vec<u8> {
        self.buf
    }

    /// Borrow the currently-accumulated buffer without consuming
    /// the builder. Useful when a caller needs to peek at the
    /// in-progress record stream (e.g. cmdbuf-recording verification
    /// tests in atrium-vk-icd) while keeping the builder live for
    /// further `push` calls.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Adopt an already-built byte buffer (e.g. one returned by a
    /// prior `into_buf()` that the caller deduplicated against the
    /// previous frame, or a frame replayed from disk). The buffer
    /// MUST be a valid record stream; the builder does not
    /// re-validate. Future `push` calls append normally.
    pub fn from_bytes(max_bytes: u32, buf: Vec<u8>) -> Self {
        Self { buf, cap: max_bytes }
    }

    /// Borrow the underlying buffer (e.g., for benchmarking, or to
    /// hand a slice to `SubmitFramePayload::command_buf` without
    /// consuming the builder).
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }
}

/// Walk a frame command stream record-by-record.
///
/// Used host-side to dispatch each frame op against the backend.
/// `next()` returns `Ok(Some((op, body)))` per record, `Ok(None)`
/// at clean end-of-stream, or `Err(...)` on malformed input.
#[derive(Debug)]
pub struct FrameDecoder<'a> {
    buf: &'a [u8],
    cursor: usize,
}

impl<'a> FrameDecoder<'a> {
    /// Create a decoder over the given command stream.
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, cursor: 0 }
    }

    /// Bytes already consumed.
    pub fn position(&self) -> usize {
        self.cursor
    }

    /// Bytes remaining.
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.cursor)
    }

    /// Read the next record. Returns the typed [`FrameOp`] and a
    /// reference into the underlying buffer for the body. `Ok(None)`
    /// at clean end-of-stream.
    #[allow(clippy::type_complexity)]
    pub fn next(&mut self) -> Result<Option<(FrameOp, &'a [u8])>, FrameDecodeError> {
        if self.cursor == self.buf.len() {
            return Ok(None);
        }
        if self.buf.len() - self.cursor < RECORD_HEADER_LEN {
            return Err(FrameDecodeError::Truncated(self.cursor));
        }

        let header = &self.buf[self.cursor..self.cursor + RECORD_HEADER_LEN];
        let op_u16 = u16::from_le_bytes([header[0], header[1]]);
        let flags = header[2];
        let pad = header[3];
        let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);

        if flags != 0 || pad != 0 {
            return Err(FrameDecodeError::InvalidFlags(self.cursor));
        }
        if (length as usize) < RECORD_HEADER_LEN {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.cursor,
                length,
            });
        }
        if self.buf.len() - self.cursor < length as usize {
            return Err(FrameDecodeError::Truncated(self.cursor));
        }
        let op = FrameOp::from_u16(op_u16)
            .ok_or(FrameDecodeError::UnknownOp(op_u16, self.cursor))?;

        let body_start = self.cursor + RECORD_HEADER_LEN;
        let body_end   = self.cursor + length as usize;
        let body = &self.buf[body_start..body_end];

        self.cursor = body_end;
        Ok(Some((op, body)))
    }
}

// --------------------------------------------------------------
// Typed body layouts (D.1).
//
// Each frame-op body is a packed little-endian C-style struct.
// Layouts mirror the Vulkan command shape so the ICD can encode
// in one memcpy. Bodies grow only at the end; new fields land
// behind a protocol-version bump negotiated in OP_GPU_HANDSHAKE.
// --------------------------------------------------------------

/// Body of [`FrameOp::Draw`] — mirrors `vkCmdDraw`. 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawCmd {
    /// Number of vertices to draw.
    pub vertex_count: u32,
    /// Number of instances to draw (1 for non-instanced).
    pub instance_count: u32,
    /// Index of the first vertex within the bound vertex buffer.
    pub first_vertex: u32,
    /// Instance ID of the first instance.
    pub first_instance: u32,
}

impl DrawCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.vertex_count.to_le_bytes());
        b[4..8].copy_from_slice(&self.instance_count.to_le_bytes());
        b[8..12].copy_from_slice(&self.first_vertex.to_le_bytes());
        b[12..16].copy_from_slice(&self.first_instance.to_le_bytes());
        b
    }

    /// Decode from a body slice. Errors on length mismatch.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "Draw", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            vertex_count:   u32::from_le_bytes(body[0..4].try_into().unwrap()),
            instance_count: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            first_vertex:   u32::from_le_bytes(body[8..12].try_into().unwrap()),
            first_instance: u32::from_le_bytes(body[12..16].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::DrawIndexed`] — mirrors `vkCmdDrawIndexed`.
/// 20 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawIndexedCmd {
    /// Number of indices to consume from the bound index buffer.
    pub index_count: u32,
    /// Number of instances to draw.
    pub instance_count: u32,
    /// Offset (in indices) into the bound index buffer.
    pub first_index: u32,
    /// Signed value added to each index before vertex fetch.
    pub vertex_offset: i32,
    /// Instance ID of the first instance.
    pub first_instance: u32,
}

impl DrawIndexedCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 20;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.index_count.to_le_bytes());
        b[4..8].copy_from_slice(&self.instance_count.to_le_bytes());
        b[8..12].copy_from_slice(&self.first_index.to_le_bytes());
        b[12..16].copy_from_slice(&self.vertex_offset.to_le_bytes());
        b[16..20].copy_from_slice(&self.first_instance.to_le_bytes());
        b
    }

    /// Decode from a body slice. Errors on length mismatch.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "DrawIndexed", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            index_count:    u32::from_le_bytes(body[0..4].try_into().unwrap()),
            instance_count: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            first_index:    u32::from_le_bytes(body[8..12].try_into().unwrap()),
            vertex_offset:  i32::from_le_bytes(body[12..16].try_into().unwrap()),
            first_instance: u32::from_le_bytes(body[16..20].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::BindVertexBuf`] — mirrors
/// `vkCmdBindVertexBuffers` for a single binding slot. 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindVertexBufCmd {
    /// Vertex input binding slot to update.
    pub binding: u32,
    /// Resource ID of the vertex buffer.
    pub buffer_id: u32,
    /// Byte offset into the buffer for the start of vertex data.
    pub offset: u64,
}

impl BindVertexBufCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.binding.to_le_bytes());
        b[4..8].copy_from_slice(&self.buffer_id.to_le_bytes());
        b[8..16].copy_from_slice(&self.offset.to_le_bytes());
        b
    }

    /// Decode from a body slice. Errors on length mismatch.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "BindVertexBuf", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            binding:   u32::from_le_bytes(body[0..4].try_into().unwrap()),
            buffer_id: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            offset:    u64::from_le_bytes(body[8..16].try_into().unwrap()),
        })
    }
}

/// Index element width for [`BindIndexBufCmd::index_type`].
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexType {
    /// 16-bit unsigned indices (`VK_INDEX_TYPE_UINT16`).
    Uint16 = 0,
    /// 32-bit unsigned indices (`VK_INDEX_TYPE_UINT32`).
    Uint32 = 1,
    /// 8-bit unsigned indices (`VK_INDEX_TYPE_UINT8`).
    Uint8 = 2,
}

impl IndexType {
    /// Decode the wire tag.
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(IndexType::Uint16),
            1 => Some(IndexType::Uint32),
            2 => Some(IndexType::Uint8),
            _ => None,
        }
    }
}

/// Body of [`FrameOp::BindIndexBuf`] — mirrors `vkCmdBindIndexBuffer`.
/// 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindIndexBufCmd {
    /// Resource ID of the index buffer.
    pub buffer_id: u32,
    /// Index element type.
    pub index_type: IndexType,
    /// Byte offset into the buffer for the start of index data.
    pub offset: u64,
}

impl BindIndexBufCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.buffer_id.to_le_bytes());
        b[4..8].copy_from_slice(&(self.index_type as u32).to_le_bytes());
        b[8..16].copy_from_slice(&self.offset.to_le_bytes());
        b
    }

    /// Decode from a body slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "BindIndexBuf", expected: Self::SIZE, got: body.len(),
            });
        }
        let buffer_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let it_raw    = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let offset    = u64::from_le_bytes(body[8..16].try_into().unwrap());
        let index_type = IndexType::from_u32(it_raw)
            .ok_or(FrameBodyError::BadIndexType(it_raw))?;
        Ok(Self { buffer_id, index_type, offset })
    }
}

/// Body of [`FrameOp::BindDepthAttachment`] — wires a
/// previously-created depth image into the current render
/// pass. 8 bytes: `{ image_id: u32, clear_value: f32 }`.
///
/// Tier-2 stores the bytes per-image (not per-pass) so the
/// depth values persist across draws within a pass and
/// across passes that reuse the same image (e.g. shadow-map
/// → forward render). `clear_value` is what the depth buffer
/// gets seeded to on the first draw after the bind --
/// typically `1.0` (the far-plane Z).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BindDepthAttachmentCmd {
    /// Daemon-side ResourceId of the depth-format image.
    pub image_id: u32,
    /// Initial depth value used to clear the image when the
    /// render pass starts (Vulkan's `VkClearValue.depth`).
    pub clear_value: f32,
}

impl BindDepthAttachmentCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 8;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.image_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.clear_value.to_le_bytes());
        b
    }

    /// Decode from a body slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "BindDepthAttachment", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            image_id:    u32::from_le_bytes(body[0..4].try_into().unwrap()),
            clear_value: f32::from_le_bytes(body[4..8].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::Dispatch`] — mirrors `vkCmdDispatch`.
/// 12 bytes (`groupCountX/Y/Z` as three little-endian u32s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchCmd {
    /// Number of compute workgroups in X.
    pub group_count_x: u32,
    /// Number of compute workgroups in Y.
    pub group_count_y: u32,
    /// Number of compute workgroups in Z.
    pub group_count_z: u32,
}

impl DispatchCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 12;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.group_count_x.to_le_bytes());
        b[4..8].copy_from_slice(&self.group_count_y.to_le_bytes());
        b[8..12].copy_from_slice(&self.group_count_z.to_le_bytes());
        b
    }

    /// Decode from a body slice. Errors on length mismatch.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "Dispatch", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            group_count_x: u32::from_le_bytes(body[0..4].try_into().unwrap()),
            group_count_y: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            group_count_z: u32::from_le_bytes(body[8..12].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::SetViewport`] — mirrors a single
/// `VkViewport` entry. 24 bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SetViewportCmd {
    /// Viewport upper-left x in framebuffer pixels.
    pub x: f32,
    /// Viewport upper-left y in framebuffer pixels.
    pub y: f32,
    /// Viewport width in pixels.
    pub width: f32,
    /// Viewport height in pixels.
    pub height: f32,
    /// Minimum depth value (typically 0.0).
    pub min_depth: f32,
    /// Maximum depth value (typically 1.0).
    pub max_depth: f32,
}

impl SetViewportCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 24;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.x.to_le_bytes());
        b[4..8].copy_from_slice(&self.y.to_le_bytes());
        b[8..12].copy_from_slice(&self.width.to_le_bytes());
        b[12..16].copy_from_slice(&self.height.to_le_bytes());
        b[16..20].copy_from_slice(&self.min_depth.to_le_bytes());
        b[20..24].copy_from_slice(&self.max_depth.to_le_bytes());
        b
    }

    /// Decode from a body slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "SetViewport", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            x:         f32::from_le_bytes(body[0..4].try_into().unwrap()),
            y:         f32::from_le_bytes(body[4..8].try_into().unwrap()),
            width:     f32::from_le_bytes(body[8..12].try_into().unwrap()),
            height:    f32::from_le_bytes(body[12..16].try_into().unwrap()),
            min_depth: f32::from_le_bytes(body[16..20].try_into().unwrap()),
            max_depth: f32::from_le_bytes(body[20..24].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::SetScissor`] — mirrors a single
/// `VkRect2D` entry expressed in framebuffer pixel
/// coordinates.  16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetScissorCmd {
    /// Upper-left x in framebuffer pixels.
    pub x: u32,
    /// Upper-left y in framebuffer pixels.
    pub y: u32,
    /// Scissor width in pixels.
    pub width: u32,
    /// Scissor height in pixels.
    pub height: u32,
}

impl SetScissorCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.x.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.y.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.width.to_le_bytes());
        b[12..16].copy_from_slice(&self.height.to_le_bytes());
        b
    }

    /// Decode from a body slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "SetScissor", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            x:      u32::from_le_bytes(body[ 0.. 4].try_into().unwrap()),
            y:      u32::from_le_bytes(body[ 4.. 8].try_into().unwrap()),
            width:  u32::from_le_bytes(body[ 8..12].try_into().unwrap()),
            height: u32::from_le_bytes(body[12..16].try_into().unwrap()),
        })
    }
}

/// Maximum descriptor writes in one `BindDescriptors` record.
pub const MAX_DESCRIPTOR_WRITES: usize = 4096;
/// Maximum descriptor array entries in one `BindDescriptorArray` record.
pub const MAX_DESCRIPTOR_ARRAY_WRITES: usize = 1024;
/// Maximum regions in one `CopyBuffer` or `CopyImage` record.
pub const MAX_COPY_REGIONS: usize = 4096;
/// Maximum attachments in one `ClearAttachments` record.
pub const MAX_CLEAR_ATTACHMENTS: usize = 64;
/// Maximum regions in one `ResolveImage` record.
pub const MAX_RESOLVE_REGIONS: usize = 64;
/// Maximum subresource ranges in one `ClearColorImage` or `ClearDepthStencilImage` record.
pub const MAX_CLEAR_RANGES: usize = 32;
/// Maximum inline payload size in one `UpdateBuffer` record (Vulkan 64 KiB cap).
pub const MAX_UPDATE_BUFFER_BYTES: usize = 65_536;
/// Maximum rects in one `ClearAttachments` record.
pub const MAX_CLEAR_RECTS: usize = 4096;
/// Maximum acceleration structure entries in one `BuildAccelerationStructures` record.
pub const MAX_AS_BUILD_ENTRIES: usize = 256;
/// Maximum geometries per acceleration structure build entry.
pub const MAX_AS_BUILD_GEOMETRIES: usize = 4096;
/// Maximum event IDs in one `WaitEvents` record.
pub const MAX_WAIT_EVENTS: usize = 64;

/// `VkDescriptorType::SAMPLER` (0).
pub const DESCRIPTOR_TYPE_SAMPLER: u32 = 0;
/// `VkDescriptorType::COMBINED_IMAGE_SAMPLER` (1).
pub const DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER: u32 = 1;
/// `VkDescriptorType::SAMPLED_IMAGE` (2).
pub const DESCRIPTOR_TYPE_SAMPLED_IMAGE: u32 = 2;
/// `VkDescriptorType::STORAGE_IMAGE` (3).
pub const DESCRIPTOR_TYPE_STORAGE_IMAGE: u32 = 3;
/// `VkDescriptorType::UNIFORM_TEXEL_BUFFER` (4).
pub const DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER: u32 = 4;
/// `VkDescriptorType::STORAGE_TEXEL_BUFFER` (5).
pub const DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER: u32 = 5;
/// `VkDescriptorType::UNIFORM_BUFFER` (6).
pub const DESCRIPTOR_TYPE_UNIFORM_BUFFER: u32 = 6;
/// `VkDescriptorType::STORAGE_BUFFER` (7).
pub const DESCRIPTOR_TYPE_STORAGE_BUFFER: u32 = 7;
/// `VkDescriptorType::UNIFORM_BUFFER_DYNAMIC` (8).
pub const DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC: u32 = 8;
/// `VkDescriptorType::STORAGE_BUFFER_DYNAMIC` (9).
pub const DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC: u32 = 9;
/// `VkDescriptorType::ACCELERATION_STRUCTURE_KHR` (1000150000).
pub const DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR: u32 = 1_000_150_000;

/// Single descriptor write record inside [`FrameOp::BindDescriptors`].
/// 36 bytes little-endian:
/// `{ binding u32, descriptor_type u32, buffer_id u32, image_id u32,
///    sampler_id u32, offset u64, range u64 }`.
///
/// For `DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR`, `buffer_id` carries
/// the daemon acceleration-structure `ResourceId::raw()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DescriptorWrite {
    /// Binding slot index within the descriptor set.
    pub binding: u32,
    /// `VkDescriptorType` numeric value (0..=9 or 1000150000).
    pub descriptor_type: u32,
    /// Buffer `ResourceId::raw()` (or AS `ResourceId::raw()` for `ACCELERATION_STRUCTURE_KHR`).
    pub buffer_id: u32,
    /// Image `ResourceId::raw()` (for image/combined-sampler descriptors) or `VkFormat` (for texel buffers).
    pub image_id: u32,
    /// Sampler `ResourceId::raw()` (for sampler/combined-sampler descriptors).
    pub sampler_id: u32,
    /// Buffer byte offset (0 for non-buffer descriptors).
    pub offset: u64,
    /// Buffer byte range (0 or `u64::MAX` for whole buffer).
    pub range: u64,
}

impl DescriptorWrite {
    /// Serialised record size in bytes.
    pub const SIZE: usize = 36;

    /// Construct a sampler descriptor write (`SAMPLER`, type 0).
    pub const fn sampler(binding: u32, sampler_id: u32) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_SAMPLER,
            buffer_id: 0,
            image_id: 0,
            sampler_id,
            offset: 0,
            range: 0,
        }
    }

    /// Construct a combined image-sampler descriptor write (type 1).
    pub const fn combined_image_sampler(binding: u32, image_id: u32, sampler_id: u32) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            buffer_id: 0,
            image_id,
            sampler_id,
            offset: 0,
            range: 0,
        }
    }

    /// Construct a sampled image descriptor write (`SAMPLED_IMAGE`, type 2).
    pub const fn sampled_image(binding: u32, image_id: u32) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_SAMPLED_IMAGE,
            buffer_id: 0,
            image_id,
            sampler_id: 0,
            offset: 0,
            range: 0,
        }
    }

    /// Construct a storage image descriptor write (`STORAGE_IMAGE`, type 3).
    pub const fn storage_image(binding: u32, image_id: u32) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_STORAGE_IMAGE,
            buffer_id: 0,
            image_id,
            sampler_id: 0,
            offset: 0,
            range: 0,
        }
    }

    /// Construct a uniform texel buffer descriptor write (`UNIFORM_TEXEL_BUFFER`, type 4).
    pub const fn uniform_texel_buffer(
        binding: u32,
        buffer_id: u32,
        vk_format: u32,
        offset: u64,
        range: u64,
    ) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER,
            buffer_id,
            image_id: vk_format,
            sampler_id: 0,
            offset,
            range,
        }
    }

    /// Construct a storage texel buffer descriptor write (`STORAGE_TEXEL_BUFFER`, type 5).
    pub const fn storage_texel_buffer(
        binding: u32,
        buffer_id: u32,
        vk_format: u32,
        offset: u64,
        range: u64,
    ) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER,
            buffer_id,
            image_id: vk_format,
            sampler_id: 0,
            offset,
            range,
        }
    }

    /// Construct a uniform buffer descriptor write (`UNIFORM_BUFFER`, type 6).
    pub const fn uniform_buffer(binding: u32, buffer_id: u32, offset: u64, range: u64) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_UNIFORM_BUFFER,
            buffer_id,
            image_id: 0,
            sampler_id: 0,
            offset,
            range,
        }
    }

    /// Construct a storage buffer descriptor write (`STORAGE_BUFFER`, type 7).
    pub const fn storage_buffer(binding: u32, buffer_id: u32, offset: u64, range: u64) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_STORAGE_BUFFER,
            buffer_id,
            image_id: 0,
            sampler_id: 0,
            offset,
            range,
        }
    }

    /// Construct an acceleration structure descriptor write
    /// (`ACCELERATION_STRUCTURE_KHR`, type 1000150000).
    pub const fn acceleration_structure(binding: u32, as_id: u32) -> Self {
        Self {
            binding,
            descriptor_type: DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR,
            buffer_id: as_id,
            image_id: 0,
            sampler_id: 0,
            offset: 0,
            range: 0,
        }
    }

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.binding.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.descriptor_type.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.buffer_id.to_le_bytes());
        b[12..16].copy_from_slice(&self.image_id.to_le_bytes());
        b[16..20].copy_from_slice(&self.sampler_id.to_le_bytes());
        b[20..28].copy_from_slice(&self.offset.to_le_bytes());
        b[28..36].copy_from_slice(&self.range.to_le_bytes());
        b
    }

    /// Decode from a 36-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "DescriptorWrite", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            binding:         u32::from_le_bytes(body[ 0.. 4].try_into().unwrap()),
            descriptor_type: u32::from_le_bytes(body[ 4.. 8].try_into().unwrap()),
            buffer_id:       u32::from_le_bytes(body[ 8..12].try_into().unwrap()),
            image_id:        u32::from_le_bytes(body[12..16].try_into().unwrap()),
            sampler_id:      u32::from_le_bytes(body[16..20].try_into().unwrap()),
            offset:          u64::from_le_bytes(body[20..28].try_into().unwrap()),
            range:           u64::from_le_bytes(body[28..36].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::BindDescriptors`] — 8-byte header `{ set, write_count }`
/// followed by `write_count` × [`DescriptorWrite`] (36 bytes each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindDescriptorsCmd {
    /// Descriptor set index (`0..maxBoundDescriptorSets`).
    pub set: u32,
    /// Descriptor binding updates in this set.
    pub writes: Vec<DescriptorWrite>,
}

impl BindDescriptorsCmd {
    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(8 + self.writes.len() * DescriptorWrite::SIZE);
        body.extend_from_slice(&self.set.to_le_bytes());
        body.extend_from_slice(&(self.writes.len() as u32).to_le_bytes());
        for w in &self.writes {
            body.extend_from_slice(&w.to_bytes());
        }
        body
    }

    /// Decode from wire bytes with bounded write count.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() < 8 {
            return Err(FrameBodyError::WrongLength {
                op: "BindDescriptors", expected: 8, got: body.len(),
            });
        }
        let set = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let count = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
        if count > MAX_DESCRIPTOR_WRITES {
            return Err(FrameBodyError::CountTooLarge {
                op: "BindDescriptors", count, max: MAX_DESCRIPTOR_WRITES,
            });
        }
        let expected = 8 + count * DescriptorWrite::SIZE;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: "BindDescriptors", expected, got: body.len(),
            });
        }
        let mut writes = Vec::with_capacity(count);
        for i in 0..count {
            let off = 8 + i * DescriptorWrite::SIZE;
            writes.push(DescriptorWrite::from_bytes(&body[off..off + DescriptorWrite::SIZE])?);
        }
        Ok(Self { set, writes })
    }
}

/// Body of [`FrameOp::DrawIndexedIndirect`] — mirrors `vkCmdDrawIndexedIndirect`.
/// 24 bytes: `{ buffer_id u32, _pad u32, offset u64, draw_count u32, stride u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawIndexedIndirectCmd {
    /// Indirect parameter buffer resource ID.
    pub buffer_id: u32,
    /// Byte offset into `buffer_id`.
    pub offset: u64,
    /// Number of indirect draws to execute.
    pub draw_count: u32,
    /// Byte stride between consecutive indirect parameter structs.
    pub stride: u32,
}

impl DrawIndexedIndirectCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 24;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.buffer_id.to_le_bytes());
        b[ 8..16].copy_from_slice(&self.offset.to_le_bytes());
        b[16..20].copy_from_slice(&self.draw_count.to_le_bytes());
        b[20..24].copy_from_slice(&self.stride.to_le_bytes());
        b
    }

    /// Decode from a body slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "DrawIndexedIndirect", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            buffer_id:  u32::from_le_bytes(body[ 0.. 4].try_into().unwrap()),
            offset:     u64::from_le_bytes(body[ 8..16].try_into().unwrap()),
            draw_count: u32::from_le_bytes(body[16..20].try_into().unwrap()),
            stride:     u32::from_le_bytes(body[20..24].try_into().unwrap()),
        })
    }
}

/// Single buffer copy region (`VkBufferCopy`). 24 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferCopyRegion {
    /// Byte offset in the source buffer.
    pub src_offset: u64,
    /// Byte offset in the destination buffer.
    pub dst_offset: u64,
    /// Number of bytes to copy.
    pub size: u64,
}

impl BufferCopyRegion {
    /// Serialised region length in bytes.
    pub const SIZE: usize = 24;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 8].copy_from_slice(&self.src_offset.to_le_bytes());
        b[ 8..16].copy_from_slice(&self.dst_offset.to_le_bytes());
        b[16..24].copy_from_slice(&self.size.to_le_bytes());
        b
    }

    /// Decode from a 24-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "BufferCopyRegion", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            src_offset: u64::from_le_bytes(body[ 0.. 8].try_into().unwrap()),
            dst_offset: u64::from_le_bytes(body[ 8..16].try_into().unwrap()),
            size:       u64::from_le_bytes(body[16..24].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::CopyBuffer`] — mirrors `vkCmdCopyBuffer`.
/// Header (12 bytes): `{ src_buffer_id u32, dst_buffer_id u32, region_count u32 }`,
/// followed by `region_count` × [`BufferCopyRegion`] (24 bytes each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyBufferCmd {
    /// Source buffer resource ID.
    pub src_buffer_id: u32,
    /// Destination buffer resource ID.
    pub dst_buffer_id: u32,
    /// Copy regions.
    pub regions: Vec<BufferCopyRegion>,
}

impl CopyBufferCmd {
    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(12 + self.regions.len() * BufferCopyRegion::SIZE);
        b.extend_from_slice(&self.src_buffer_id.to_le_bytes());
        b.extend_from_slice(&self.dst_buffer_id.to_le_bytes());
        b.extend_from_slice(&(self.regions.len() as u32).to_le_bytes());
        for r in &self.regions {
            b.extend_from_slice(&r.to_bytes());
        }
        b
    }

    /// Decode from wire bytes with bounded region count.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() < 12 {
            return Err(FrameBodyError::WrongLength {
                op: "CopyBuffer", expected: 12, got: body.len(),
            });
        }
        let src_buffer_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let dst_buffer_id = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let count = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
        if count > MAX_COPY_REGIONS {
            return Err(FrameBodyError::CountTooLarge {
                op: "CopyBuffer", count, max: MAX_COPY_REGIONS,
            });
        }
        let expected = 12 + count * BufferCopyRegion::SIZE;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: "CopyBuffer", expected, got: body.len(),
            });
        }
        let mut regions = Vec::with_capacity(count);
        for i in 0..count {
            let off = 12 + i * BufferCopyRegion::SIZE;
            regions.push(BufferCopyRegion::from_bytes(&body[off..off + BufferCopyRegion::SIZE])?);
        }
        Ok(Self { src_buffer_id, dst_buffer_id, regions })
    }
}

/// Image subresource layers (`VkImageSubresourceLayers`). 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSubresourceLayers {
    /// `VkImageAspectFlags`.
    pub aspect_mask: u32,
    /// Mipmap level.
    pub mip_level: u32,
    /// First array layer.
    pub base_array_layer: u32,
    /// Number of array layers.
    pub layer_count: u32,
}

impl ImageSubresourceLayers {
    /// Serialised length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.aspect_mask.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.mip_level.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.base_array_layer.to_le_bytes());
        b[12..16].copy_from_slice(&self.layer_count.to_le_bytes());
        b
    }

    /// Decode from a 16-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "ImageSubresourceLayers", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            aspect_mask:      u32::from_le_bytes(body[ 0.. 4].try_into().unwrap()),
            mip_level:        u32::from_le_bytes(body[ 4.. 8].try_into().unwrap()),
            base_array_layer: u32::from_le_bytes(body[ 8..12].try_into().unwrap()),
            layer_count:      u32::from_le_bytes(body[12..16].try_into().unwrap()),
        })
    }
}

/// Single image copy region (`VkImageCopy`). 68 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageCopyRegion {
    /// Source subresource layers.
    pub src_subresource: ImageSubresourceLayers,
    /// Source `[x, y, z]` texel offset.
    pub src_offset: [i32; 3],
    /// Destination subresource layers.
    pub dst_subresource: ImageSubresourceLayers,
    /// Destination `[x, y, z]` texel offset.
    pub dst_offset: [i32; 3],
    /// `[width, height, depth]` extent in texels.
    pub extent: [u32; 3],
}

impl ImageCopyRegion {
    /// Serialised region length in bytes.
    pub const SIZE: usize = 68;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0..16].copy_from_slice(&self.src_subresource.to_bytes());
        b[16..20].copy_from_slice(&self.src_offset[0].to_le_bytes());
        b[20..24].copy_from_slice(&self.src_offset[1].to_le_bytes());
        b[24..28].copy_from_slice(&self.src_offset[2].to_le_bytes());
        b[28..44].copy_from_slice(&self.dst_subresource.to_bytes());
        b[44..48].copy_from_slice(&self.dst_offset[0].to_le_bytes());
        b[48..52].copy_from_slice(&self.dst_offset[1].to_le_bytes());
        b[52..56].copy_from_slice(&self.dst_offset[2].to_le_bytes());
        b[56..60].copy_from_slice(&self.extent[0].to_le_bytes());
        b[60..64].copy_from_slice(&self.extent[1].to_le_bytes());
        b[64..68].copy_from_slice(&self.extent[2].to_le_bytes());
        b
    }

    /// Decode from a 68-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "ImageCopyRegion", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            src_subresource: ImageSubresourceLayers::from_bytes(&body[0..16])?,
            src_offset: [
                i32::from_le_bytes(body[16..20].try_into().unwrap()),
                i32::from_le_bytes(body[20..24].try_into().unwrap()),
                i32::from_le_bytes(body[24..28].try_into().unwrap()),
            ],
            dst_subresource: ImageSubresourceLayers::from_bytes(&body[28..44])?,
            dst_offset: [
                i32::from_le_bytes(body[44..48].try_into().unwrap()),
                i32::from_le_bytes(body[48..52].try_into().unwrap()),
                i32::from_le_bytes(body[52..56].try_into().unwrap()),
            ],
            extent: [
                u32::from_le_bytes(body[56..60].try_into().unwrap()),
                u32::from_le_bytes(body[60..64].try_into().unwrap()),
                u32::from_le_bytes(body[64..68].try_into().unwrap()),
            ],
        })
    }
}

/// Body of [`FrameOp::CopyImage`] — mirrors `vkCmdCopyImage`.
/// Header (24 bytes): `{ src_image_id u32, dst_image_id u32, src_layout u32,
/// dst_layout u32, region_count u32, _pad u32 }`, followed by `region_count` × 68 B.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyImageCmd {
    /// Source image resource ID.
    pub src_image_id: u32,
    /// Destination image resource ID.
    pub dst_image_id: u32,
    /// Source `VkImageLayout`.
    pub src_layout: u32,
    /// Destination `VkImageLayout`.
    pub dst_layout: u32,
    /// Copy regions.
    pub regions: Vec<ImageCopyRegion>,
}

impl CopyImageCmd {
    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(24 + self.regions.len() * ImageCopyRegion::SIZE);
        b.extend_from_slice(&self.src_image_id.to_le_bytes());
        b.extend_from_slice(&self.dst_image_id.to_le_bytes());
        b.extend_from_slice(&self.src_layout.to_le_bytes());
        b.extend_from_slice(&self.dst_layout.to_le_bytes());
        b.extend_from_slice(&(self.regions.len() as u32).to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        for r in &self.regions {
            b.extend_from_slice(&r.to_bytes());
        }
        b
    }

    /// Decode from wire bytes with bounded region count.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() < 24 {
            return Err(FrameBodyError::WrongLength {
                op: "CopyImage", expected: 24, got: body.len(),
            });
        }
        let src_image_id = u32::from_le_bytes(body[ 0.. 4].try_into().unwrap());
        let dst_image_id = u32::from_le_bytes(body[ 4.. 8].try_into().unwrap());
        let src_layout   = u32::from_le_bytes(body[ 8..12].try_into().unwrap());
        let dst_layout   = u32::from_le_bytes(body[12..16].try_into().unwrap());
        let count        = u32::from_le_bytes(body[16..20].try_into().unwrap()) as usize;
        if count > MAX_COPY_REGIONS {
            return Err(FrameBodyError::CountTooLarge {
                op: "CopyImage", count, max: MAX_COPY_REGIONS,
            });
        }
        let expected = 24 + count * ImageCopyRegion::SIZE;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: "CopyImage", expected, got: body.len(),
            });
        }
        let mut regions = Vec::with_capacity(count);
        for i in 0..count {
            let off = 24 + i * ImageCopyRegion::SIZE;
            regions.push(ImageCopyRegion::from_bytes(&body[off..off + ImageCopyRegion::SIZE])?);
        }
        Ok(Self { src_image_id, dst_image_id, src_layout, dst_layout, regions })
    }
}

/// Single attachment clear entry (`VkClearAttachment`). 24 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearAttachment {
    /// `VkImageAspectFlags` (color / depth / stencil).
    pub aspect_mask: u32,
    /// Color attachment index (ignored for depth/stencil).
    pub color_attachment: u32,
    /// Raw 16-byte `VkClearValue` union.
    pub clear_value: [u8; 16],
}

impl ClearAttachment {
    /// Serialised length in bytes.
    pub const SIZE: usize = 24;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.aspect_mask.to_le_bytes());
        b[4..8].copy_from_slice(&self.color_attachment.to_le_bytes());
        b[8..24].copy_from_slice(&self.clear_value);
        b
    }

    /// Decode from a 24-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "ClearAttachment", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            aspect_mask:      u32::from_le_bytes(body[0..4].try_into().unwrap()),
            color_attachment: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            clear_value:      body[8..24].try_into().unwrap(),
        })
    }
}

/// Single clear rectangle (`VkClearRect`). 24 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearRect {
    /// Rectangle X offset.
    pub x: i32,
    /// Rectangle Y offset.
    pub y: i32,
    /// Rectangle width.
    pub width: u32,
    /// Rectangle height.
    pub height: u32,
    /// First array layer.
    pub base_array_layer: u32,
    /// Number of array layers.
    pub layer_count: u32,
}

impl ClearRect {
    /// Serialised length in bytes.
    pub const SIZE: usize = 24;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.x.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.y.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.width.to_le_bytes());
        b[12..16].copy_from_slice(&self.height.to_le_bytes());
        b[16..20].copy_from_slice(&self.base_array_layer.to_le_bytes());
        b[20..24].copy_from_slice(&self.layer_count.to_le_bytes());
        b
    }

    /// Decode from a 24-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "ClearRect", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            x:                i32::from_le_bytes(body[ 0.. 4].try_into().unwrap()),
            y:                i32::from_le_bytes(body[ 4.. 8].try_into().unwrap()),
            width:            u32::from_le_bytes(body[ 8..12].try_into().unwrap()),
            height:           u32::from_le_bytes(body[12..16].try_into().unwrap()),
            base_array_layer: u32::from_le_bytes(body[16..20].try_into().unwrap()),
            layer_count:      u32::from_le_bytes(body[20..24].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::ClearAttachments`] — mirrors `vkCmdClearAttachments`.
/// Header (8 bytes): `{ attachment_count u32, rect_count u32 }`,
/// followed by `attachment_count` × 24 B and `rect_count` × 24 B.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearAttachmentsCmd {
    /// Attachments to clear.
    pub attachments: Vec<ClearAttachment>,
    /// Regions to clear.
    pub rects: Vec<ClearRect>,
}

impl ClearAttachmentsCmd {
    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(
            8 + self.attachments.len() * ClearAttachment::SIZE + self.rects.len() * ClearRect::SIZE,
        );
        b.extend_from_slice(&(self.attachments.len() as u32).to_le_bytes());
        b.extend_from_slice(&(self.rects.len() as u32).to_le_bytes());
        for a in &self.attachments {
            b.extend_from_slice(&a.to_bytes());
        }
        for r in &self.rects {
            b.extend_from_slice(&r.to_bytes());
        }
        b
    }

    /// Decode from wire bytes with bounded counts.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() < 8 {
            return Err(FrameBodyError::WrongLength {
                op: "ClearAttachments", expected: 8, got: body.len(),
            });
        }
        let att_count = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
        let rect_count = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
        if att_count > MAX_CLEAR_ATTACHMENTS {
            return Err(FrameBodyError::CountTooLarge {
                op: "ClearAttachments", count: att_count, max: MAX_CLEAR_ATTACHMENTS,
            });
        }
        if rect_count > MAX_CLEAR_RECTS {
            return Err(FrameBodyError::CountTooLarge {
                op: "ClearAttachments", count: rect_count, max: MAX_CLEAR_RECTS,
            });
        }
        let expected = 8 + att_count * ClearAttachment::SIZE + rect_count * ClearRect::SIZE;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: "ClearAttachments", expected, got: body.len(),
            });
        }
        let mut attachments = Vec::with_capacity(att_count);
        for i in 0..att_count {
            let off = 8 + i * ClearAttachment::SIZE;
            attachments.push(ClearAttachment::from_bytes(&body[off..off + ClearAttachment::SIZE])?);
        }
        let rects_base = 8 + att_count * ClearAttachment::SIZE;
        let mut rects = Vec::with_capacity(rect_count);
        for i in 0..rect_count {
            let off = rects_base + i * ClearRect::SIZE;
            rects.push(ClearRect::from_bytes(&body[off..off + ClearRect::SIZE])?);
        }
        Ok(Self { attachments, rects })
    }
}

/// Geometry input descriptor inside [`BuildAsEntry`]. 56 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildAsGeometry {
    /// `VkGeometryTypeKHR` (0 = Triangles, 1 = Aabbs, 2 = Instances).
    pub geometry_type: u32,
    /// `VkGeometryFlagsKHR`.
    pub flags: u32,
    /// `VkFormat` of vertex positions (Triangles).
    pub vertex_format: u32,
    /// `VkIndexType` (Triangles; `VK_INDEX_TYPE_NONE_KHR` if unindexed).
    pub index_type: u32,
    /// Device address of vertexData / aabbData / instanceData.
    pub data_address: u64,
    /// Stride in bytes for vertices/AABBs, or `arrayOfPointers` (0/1) for Instances.
    pub stride_or_array_of_pointers: u64,
    /// Device address of indexData (Triangles).
    pub index_address: u64,
    /// Device address of transformData (Triangles).
    pub transform_address: u64,
    /// Maximum vertex index + 1 (Triangles).
    pub max_vertex: u32,
}

impl BuildAsGeometry {
    /// Serialised length in bytes.
    pub const SIZE: usize = 56;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.geometry_type.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.flags.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.vertex_format.to_le_bytes());
        b[12..16].copy_from_slice(&self.index_type.to_le_bytes());
        b[16..24].copy_from_slice(&self.data_address.to_le_bytes());
        b[24..32].copy_from_slice(&self.stride_or_array_of_pointers.to_le_bytes());
        b[32..40].copy_from_slice(&self.index_address.to_le_bytes());
        b[40..48].copy_from_slice(&self.transform_address.to_le_bytes());
        b[48..52].copy_from_slice(&self.max_vertex.to_le_bytes());
        b
    }

    /// Decode from a 56-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "BuildAsGeometry", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            geometry_type: u32::from_le_bytes(body[ 0.. 4].try_into().unwrap()),
            flags:         u32::from_le_bytes(body[ 4.. 8].try_into().unwrap()),
            vertex_format: u32::from_le_bytes(body[ 8..12].try_into().unwrap()),
            index_type:    u32::from_le_bytes(body[12..16].try_into().unwrap()),
            data_address:  u64::from_le_bytes(body[16..24].try_into().unwrap()),
            stride_or_array_of_pointers: u64::from_le_bytes(body[24..32].try_into().unwrap()),
            index_address:     u64::from_le_bytes(body[32..40].try_into().unwrap()),
            transform_address: u64::from_le_bytes(body[40..48].try_into().unwrap()),
            max_vertex:        u32::from_le_bytes(body[48..52].try_into().unwrap()),
        })
    }
}

/// Build range info (`VkAccelerationStructureBuildRangeInfoKHR`). 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildAsRangeInfo {
    /// Number of primitives (triangles / AABBs / instances) to build.
    pub primitive_count: u32,
    /// Byte offset into index/vertex/AABB/instance data.
    pub primitive_offset: u32,
    /// First vertex index (Triangles).
    pub first_vertex: u32,
    /// Byte offset into transform data (Triangles).
    pub transform_offset: u32,
}

impl BuildAsRangeInfo {
    /// Serialised length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.primitive_count.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.primitive_offset.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.first_vertex.to_le_bytes());
        b[12..16].copy_from_slice(&self.transform_offset.to_le_bytes());
        b
    }

    /// Decode from a 16-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "BuildAsRangeInfo", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            primitive_count:  u32::from_le_bytes(body[ 0.. 4].try_into().unwrap()),
            primitive_offset: u32::from_le_bytes(body[ 4.. 8].try_into().unwrap()),
            first_vertex:     u32::from_le_bytes(body[ 8..12].try_into().unwrap()),
            transform_offset: u32::from_le_bytes(body[12..16].try_into().unwrap()),
        })
    }
}

/// Single acceleration structure build entry inside [`BuildAccelerationStructuresCmd`].
/// 40-byte header followed by `geometries` (56 B each) and matching `ranges` (16 B each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildAsEntry {
    /// `VkAccelerationStructureTypeKHR` (0 = TLAS, 1 = BLAS, 2 = Generic).
    pub as_kind: u32,
    /// `VkBuildAccelerationStructureFlagsKHR`.
    pub flags: u32,
    /// `VkBuildAccelerationStructureModeKHR` (0 = Build, 1 = Update).
    pub mode: u32,
    /// Source acceleration structure `ResourceId::raw()` (0 if none).
    pub src_as_id: u32,
    /// Destination acceleration structure `ResourceId::raw()`.
    pub dst_as_id: u32,
    /// Scratch buffer GPU virtual address.
    pub scratch_address: u64,
    /// Geometries for this build.
    pub geometries: Vec<BuildAsGeometry>,
    /// Build range infos (1:1 with `geometries`).
    pub ranges: Vec<BuildAsRangeInfo>,
}

impl BuildAsEntry {
    /// Fixed entry header size in bytes.
    pub const HEADER_SIZE: usize = 40;

    /// Encode this entry into `out`.
    pub fn write_to(&self, out: &mut Vec<u8>) {
        let count = self.geometries.len().min(self.ranges.len());
        out.extend_from_slice(&self.as_kind.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.mode.to_le_bytes());
        out.extend_from_slice(&self.src_as_id.to_le_bytes());
        out.extend_from_slice(&self.dst_as_id.to_le_bytes());
        out.extend_from_slice(&(count as u32).to_le_bytes());
        out.extend_from_slice(&self.scratch_address.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        for g in self.geometries.iter().take(count) {
            out.extend_from_slice(&g.to_bytes());
        }
        for r in self.ranges.iter().take(count) {
            out.extend_from_slice(&r.to_bytes());
        }
    }

    /// Decode one entry starting at the front of `slice`, returning `(entry, bytes_consumed)`.
    pub fn decode_from(slice: &[u8]) -> Result<(Self, usize), FrameBodyError> {
        if slice.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "BuildAsEntry", expected: Self::HEADER_SIZE, got: slice.len(),
            });
        }
        let as_kind   = u32::from_le_bytes(slice[ 0.. 4].try_into().unwrap());
        let flags     = u32::from_le_bytes(slice[ 4.. 8].try_into().unwrap());
        let mode      = u32::from_le_bytes(slice[ 8..12].try_into().unwrap());
        let src_as_id = u32::from_le_bytes(slice[12..16].try_into().unwrap());
        let dst_as_id = u32::from_le_bytes(slice[16..20].try_into().unwrap());
        let count     = u32::from_le_bytes(slice[20..24].try_into().unwrap()) as usize;
        let scratch_address = u64::from_le_bytes(slice[24..32].try_into().unwrap());
        if count > MAX_AS_BUILD_GEOMETRIES {
            return Err(FrameBodyError::CountTooLarge {
                op: "BuildAsEntry", count, max: MAX_AS_BUILD_GEOMETRIES,
            });
        }
        let entry_size = Self::HEADER_SIZE
            + count * (BuildAsGeometry::SIZE + BuildAsRangeInfo::SIZE);
        if slice.len() < entry_size {
            return Err(FrameBodyError::WrongLength {
                op: "BuildAsEntry", expected: entry_size, got: slice.len(),
            });
        }
        let mut geometries = Vec::with_capacity(count);
        let mut off = Self::HEADER_SIZE;
        for _ in 0..count {
            geometries.push(BuildAsGeometry::from_bytes(&slice[off..off + BuildAsGeometry::SIZE])?);
            off += BuildAsGeometry::SIZE;
        }
        let mut ranges = Vec::with_capacity(count);
        for _ in 0..count {
            ranges.push(BuildAsRangeInfo::from_bytes(&slice[off..off + BuildAsRangeInfo::SIZE])?);
            off += BuildAsRangeInfo::SIZE;
        }
        Ok((
            Self {
                as_kind,
                flags,
                mode,
                src_as_id,
                dst_as_id,
                scratch_address,
                geometries,
                ranges,
            },
            entry_size,
        ))
    }
}

/// Body of [`FrameOp::BuildAccelerationStructures`] — mirrors
/// `vkCmdBuildAccelerationStructuresKHR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildAccelerationStructuresCmd {
    /// Acceleration structure builds in this command.
    pub entries: Vec<BuildAsEntry>,
}

impl BuildAccelerationStructuresCmd {
    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(4 + self.entries.len() * BuildAsEntry::HEADER_SIZE);
        b.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            e.write_to(&mut b);
        }
        b
    }

    /// Decode from wire bytes with bounded entry count.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() < 4 {
            return Err(FrameBodyError::WrongLength {
                op: "BuildAccelerationStructures", expected: 4, got: body.len(),
            });
        }
        let entry_count = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
        if entry_count > MAX_AS_BUILD_ENTRIES {
            return Err(FrameBodyError::CountTooLarge {
                op: "BuildAccelerationStructures", count: entry_count, max: MAX_AS_BUILD_ENTRIES,
            });
        }
        let mut entries = Vec::with_capacity(entry_count);
        let mut off = 4;
        for _ in 0..entry_count {
            let (entry, used) = BuildAsEntry::decode_from(&body[off..])?;
            entries.push(entry);
            off += used;
        }
        if off != body.len() {
            return Err(FrameBodyError::WrongLength {
                op: "BuildAccelerationStructures", expected: off, got: body.len(),
            });
        }
        Ok(Self { entries })
    }
}

/// Shader binding table region (`VkStridedDeviceAddressRegionKHR`). 24 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StridedDeviceAddressRegion {
    /// GPU virtual address of the start of the SBT table.
    pub device_address: u64,
    /// Byte stride between consecutive records.
    pub stride: u64,
    /// Total byte size of the table.
    pub size: u64,
}

impl StridedDeviceAddressRegion {
    /// Serialised region length in bytes.
    pub const SIZE: usize = 24;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 8].copy_from_slice(&self.device_address.to_le_bytes());
        b[ 8..16].copy_from_slice(&self.stride.to_le_bytes());
        b[16..24].copy_from_slice(&self.size.to_le_bytes());
        b
    }

    /// Decode from a 24-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "StridedDeviceAddressRegion", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            device_address: u64::from_le_bytes(body[ 0.. 8].try_into().unwrap()),
            stride:         u64::from_le_bytes(body[ 8..16].try_into().unwrap()),
            size:           u64::from_le_bytes(body[16..24].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::TraceRays`] — mirrors `vkCmdTraceRaysKHR`. 108 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceRaysCmd {
    /// Ray-generation SBT region.
    pub raygen: StridedDeviceAddressRegion,
    /// Miss SBT region.
    pub miss: StridedDeviceAddressRegion,
    /// Hit-group SBT region.
    pub hit: StridedDeviceAddressRegion,
    /// Callable SBT region.
    pub callable: StridedDeviceAddressRegion,
    /// Ray launch width.
    pub width: u32,
    /// Ray launch height.
    pub height: u32,
    /// Ray launch depth.
    pub depth: u32,
}

impl TraceRaysCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 108;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 24].copy_from_slice(&self.raygen.to_bytes());
        b[24.. 48].copy_from_slice(&self.miss.to_bytes());
        b[48.. 72].copy_from_slice(&self.hit.to_bytes());
        b[72.. 96].copy_from_slice(&self.callable.to_bytes());
        b[96..100].copy_from_slice(&self.width.to_le_bytes());
        b[100..104].copy_from_slice(&self.height.to_le_bytes());
        b[104..108].copy_from_slice(&self.depth.to_le_bytes());
        b
    }

    /// Decode from a 108-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "TraceRays", expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            raygen:   StridedDeviceAddressRegion::from_bytes(&body[ 0..24])?,
            miss:     StridedDeviceAddressRegion::from_bytes(&body[24..48])?,
            hit:      StridedDeviceAddressRegion::from_bytes(&body[48..72])?,
            callable: StridedDeviceAddressRegion::from_bytes(&body[72..96])?,
            width:    u32::from_le_bytes(body[ 96..100].try_into().unwrap()),
            height:   u32::from_le_bytes(body[100..104].try_into().unwrap()),
            depth:    u32::from_le_bytes(body[104..108].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::TraceRaysIndirect`] — mirrors `vkCmdTraceRaysIndirectKHR`. 104 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceRaysIndirectCmd {
    /// Ray-generation SBT region.
    pub raygen: StridedDeviceAddressRegion,
    /// Miss SBT region.
    pub miss: StridedDeviceAddressRegion,
    /// Hit-group SBT region.
    pub hit: StridedDeviceAddressRegion,
    /// Callable SBT region.
    pub callable: StridedDeviceAddressRegion,
    /// GPU device address of `VkTraceRaysIndirectCommandKHR` (`width, height, depth`).
    pub indirect_device_address: u64,
}

impl TraceRaysIndirectCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 104;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..24].copy_from_slice(&self.raygen.to_bytes());
        b[24..48].copy_from_slice(&self.miss.to_bytes());
        b[48..72].copy_from_slice(&self.hit.to_bytes());
        b[72..96].copy_from_slice(&self.callable.to_bytes());
        b[96..104].copy_from_slice(&self.indirect_device_address.to_le_bytes());
        b
    }

    /// Decode from a 104-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "TraceRaysIndirect",
                expected: Self::SIZE,
                got: body.len(),
            });
        }
        Ok(Self {
            raygen: StridedDeviceAddressRegion::from_bytes(&body[0..24])?,
            miss: StridedDeviceAddressRegion::from_bytes(&body[24..48])?,
            hit: StridedDeviceAddressRegion::from_bytes(&body[48..72])?,
            callable: StridedDeviceAddressRegion::from_bytes(&body[72..96])?,
            indirect_device_address: u64::from_le_bytes(body[96..104].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::TraceRaysIndirect2`] — mirrors `vkCmdTraceRaysIndirect2KHR`. 8 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceRaysIndirect2Cmd {
    /// GPU device address of `VkTraceRaysIndirectCommand2KHR`.
    pub indirect_device_address: u64,
}

impl TraceRaysIndirect2Cmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 8;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.indirect_device_address.to_le_bytes()
    }

    /// Decode from an 8-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "TraceRaysIndirect2",
                expected: Self::SIZE,
                got: body.len(),
            });
        }
        Ok(Self {
            indirect_device_address: u64::from_le_bytes(body[0..8].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::CopyAccelerationStructure`] — mirrors
/// `vkCmdCopyAccelerationStructureKHR`. 12 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyAccelerationStructureCmd {
    /// Source acceleration structure native resource ID.
    pub src_as_id: u32,
    /// Destination acceleration structure native resource ID.
    pub dst_as_id: u32,
    /// `VkCopyAccelerationStructureModeKHR` (`0` = Clone, `1` = Compact).
    pub mode: u32,
}

impl CopyAccelerationStructureCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 12;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.src_as_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.dst_as_id.to_le_bytes());
        b[8..12].copy_from_slice(&self.mode.to_le_bytes());
        b
    }

    /// Decode from a 12-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "CopyAccelerationStructure",
                expected: Self::SIZE,
                got: body.len(),
            });
        }
        Ok(Self {
            src_as_id: u32::from_le_bytes(body[0..4].try_into().unwrap()),
            dst_as_id: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            mode: u32::from_le_bytes(body[8..12].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::CopyAccelerationStructureToMemory`] — mirrors
/// `vkCmdCopyAccelerationStructureToMemoryKHR`. 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyAccelerationStructureToMemoryCmd {
    /// Source acceleration structure native resource ID.
    pub src_as_id: u32,
    /// `VkCopyAccelerationStructureModeKHR` (`2` = Serialize).
    pub mode: u32,
    /// Destination GPU virtual address.
    pub dst_device_address: u64,
}

impl CopyAccelerationStructureToMemoryCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.src_as_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.mode.to_le_bytes());
        b[8..16].copy_from_slice(&self.dst_device_address.to_le_bytes());
        b
    }

    /// Decode from a 16-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: "CopyAccelerationStructureToMemory",
                expected: Self::SIZE,
                got: body.len(),
            });
        }
        Ok(Self {
            src_as_id: u32::from_le_bytes(body[0..4].try_into().unwrap()),
            mode: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            dst_device_address: u64::from_le_bytes(body[8..16].try_into().unwrap()),
        })
    }
}

/// Body of [`FrameOp::WriteAccelerationStructuresProperties`] — mirrors
/// `vkCmdWriteAccelerationStructuresPropertiesKHR`. `16 + 4*N` bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteAccelerationStructuresPropertiesCmd {
    /// Wire [`QueryType`] tag (`2` = CompactedSize, `3` = SerializationSize).
    pub query_type: u32,
    /// Destination query pool native resource ID.
    pub query_pool_id: u32,
    /// Starting slot in the query pool.
    pub first_query: u32,
    /// Source acceleration structure native resource IDs.
    pub as_ids: Vec<u32>,
}

impl WriteAccelerationStructuresPropertiesCmd {
    /// Encode into a variable-length little-endian byte vector.
    pub fn to_bytes(&self) -> Vec<u8> {
        let count = self.as_ids.len() as u32;
        let mut out = Vec::with_capacity(16 + self.as_ids.len() * 4);
        out.extend_from_slice(&self.query_type.to_le_bytes());
        out.extend_from_slice(&self.query_pool_id.to_le_bytes());
        out.extend_from_slice(&self.first_query.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        for &id in &self.as_ids {
            out.extend_from_slice(&id.to_le_bytes());
        }
        out
    }

    /// Decode from a little-endian body slice, rejecting truncated or oversized lists.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        if body.len() < 16 {
            return Err(FrameBodyError::WrongLength {
                op: "WriteAccelerationStructuresProperties",
                expected: 16,
                got: body.len(),
            });
        }
        let query_type = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let query_pool_id = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let first_query = u32::from_le_bytes(body[8..12].try_into().unwrap());
        let count = u32::from_le_bytes(body[12..16].try_into().unwrap()) as usize;
        if count > MAX_AS_BUILD_ENTRIES {
            return Err(FrameBodyError::CountTooLarge {
                op: "WriteAccelerationStructuresProperties",
                count,
                max: MAX_AS_BUILD_ENTRIES,
            });
        }
        let expected = 16 + count * 4;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: "WriteAccelerationStructuresProperties",
                expected,
                got: body.len(),
            });
        }
        let mut as_ids = Vec::with_capacity(count);
        for i in 0..count {
            let off = 16 + i * 4;
            as_ids.push(u32::from_le_bytes(body[off..off + 4].try_into().unwrap()));
        }
        Ok(Self {
            query_type,
            query_pool_id,
            first_query,
            as_ids,
        })
    }
}

/// Errors raised by typed body decoders.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameBodyError {
    /// The body slice was not the size the decoder expects.
    #[error("body for {op} has wrong length: expected {expected}, got {got}")]
    WrongLength {
        /// Op name (e.g. "Draw").
        op: &'static str,
        /// Required size in bytes.
        expected: usize,
        /// Actual size in bytes.
        got: usize,
    },
    /// A variable-length record's declared count exceeded the safety cap.
    #[error("body for {op} count {count} exceeds maximum {max}")]
    CountTooLarge {
        /// Op name.
        op: &'static str,
        /// Declared count.
        count: usize,
        /// Maximum allowed count.
        max: usize,
    },
    /// A variable-length record's declared count was zero where at least one is required.
    #[error("body for {op} must have count >= 1")]
    CountZero {
        /// Op name.
        op: &'static str,
    },
    /// `BindIndexBufCmd::index_type` was not a recognised tag.
    #[error("unknown index type {0}")]
    BadIndexType(u32),
    /// A floating-point field was NaN or infinite where a finite value is required.
    #[error("body for {op} contains non-finite float")]
    InvalidFloat {
        /// Op name.
        op: &'static str,
    },
    /// A field violated required byte alignment.
    #[error("body for {op} field {field} is not {align}-byte aligned")]
    Unaligned {
        /// Op name.
        op: &'static str,
        /// Field name.
        field: &'static str,
        /// Required alignment in bytes.
        align: usize,
    },
    /// A wire field carried an out-of-range or unknown discriminant.
    #[error("body for {op} has invalid {field} value {val}")]
    InvalidValue {
        /// Op name.
        op: &'static str,
        /// Field name.
        field: &'static str,
        /// Invalid numeric value.
        val: u32,
    },
}

// Convenience push_* methods for FrameBuilder. Each just encodes
// the body and forwards to push().
impl FrameBuilder {
    /// Encode and append a [`FrameOp::Draw`] record.
    pub fn push_draw(&mut self, cmd: DrawCmd) -> Result<(), FrameDecodeError> {
        self.push(FrameOp::Draw, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::DrawIndexed`] record.
    pub fn push_draw_indexed(&mut self, cmd: DrawIndexedCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::DrawIndexed, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::BindVertexBuf`] record.
    pub fn push_bind_vertex_buf(&mut self, cmd: BindVertexBufCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::BindVertexBuf, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::BindIndexBuf`] record.
    pub fn push_bind_index_buf(&mut self, cmd: BindIndexBufCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::BindIndexBuf, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::SetViewport`] record.
    pub fn push_set_viewport(&mut self, cmd: SetViewportCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::SetViewport, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::Dispatch`] record.
    pub fn push_dispatch(&mut self, cmd: DispatchCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::Dispatch, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::BindDescriptors`] record.
    pub fn push_bind_descriptors(&mut self, set: u32, writes: &[DescriptorWrite])
        -> Result<(), FrameDecodeError>
    {
        let cmd = BindDescriptorsCmd { set, writes: writes.to_vec() };
        self.push(FrameOp::BindDescriptors, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::BindDescriptors`] record
    /// binding storage buffers (descriptor type 7) on set 0 —
    /// the compute-pass shape: each `(binding, buffer_id)` pair
    /// applies to every subsequent [`FrameOp::Dispatch`] until
    /// rebound. Bindings travel IN the frame stream so a
    /// multi-pass frame (G-buffer pass then resolve pass) can
    /// give each dispatch its own set.
    pub fn push_bind_storage_buffers(&mut self, binds: &[(u32, u32)])
        -> Result<(), FrameDecodeError>
    {
        let writes: Vec<DescriptorWrite> = binds
            .iter()
            .map(|&(binding, buffer_id)| DescriptorWrite::storage_buffer(binding, buffer_id, 0, 0))
            .collect();
        self.push_bind_descriptors(0, &writes)
    }

    /// Encode and append a [`FrameOp::BindDepthAttachment`] record.
    pub fn push_bind_depth_attachment(&mut self, cmd: BindDepthAttachmentCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::BindDepthAttachment, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::DrawIndexedIndirect`] record.
    pub fn push_draw_indexed_indirect(&mut self, cmd: DrawIndexedIndirectCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::DrawIndexedIndirect, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::CopyBuffer`] record.
    pub fn push_copy_buffer(&mut self, cmd: &CopyBufferCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::CopyBuffer, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::CopyImage`] record.
    pub fn push_copy_image(&mut self, cmd: &CopyImageCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::CopyImage, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::ClearAttachments`] record.
    pub fn push_clear_attachments(&mut self, cmd: &ClearAttachmentsCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::ClearAttachments, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::BuildAccelerationStructures`] record.
    pub fn push_build_acceleration_structures(&mut self, cmd: &BuildAccelerationStructuresCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::BuildAccelerationStructures, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::TraceRays`] record.
    pub fn push_trace_rays(&mut self, cmd: &TraceRaysCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::TraceRays, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::TraceRaysIndirect`] record.
    pub fn push_trace_rays_indirect(&mut self, cmd: &TraceRaysIndirectCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::TraceRaysIndirect, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::TraceRaysIndirect2`] record.
    pub fn push_trace_rays_indirect2(&mut self, cmd: TraceRaysIndirect2Cmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::TraceRaysIndirect2, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::CopyAccelerationStructure`] record.
    pub fn push_copy_acceleration_structure(&mut self, cmd: CopyAccelerationStructureCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::CopyAccelerationStructure, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::CopyAccelerationStructureToMemory`] record.
    pub fn push_copy_acceleration_structure_to_memory(
        &mut self,
        cmd: CopyAccelerationStructureToMemoryCmd,
    ) -> Result<(), FrameDecodeError> {
        self.push(FrameOp::CopyAccelerationStructureToMemory, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::WriteAccelerationStructuresProperties`] record.
    pub fn push_write_acceleration_structures_properties(
        &mut self,
        cmd: &WriteAccelerationStructuresPropertiesCmd,
    ) -> Result<(), FrameDecodeError> {
        if cmd.as_ids.len() > MAX_AS_BUILD_ENTRIES {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::try_from(cmd.as_ids.len()).unwrap_or(u32::MAX),
            });
        }
        self.push(FrameOp::WriteAccelerationStructuresProperties, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::BindDescriptorArray`] record.
    pub fn push_bind_descriptor_array(&mut self, cmd: &BindDescriptorArrayCmd)
        -> Result<(), FrameDecodeError>
    {
        if cmd.entries.len() > MAX_DESCRIPTOR_ARRAY_WRITES {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::try_from(cmd.entries.len()).unwrap_or(u32::MAX),
            });
        }
        self.push(FrameOp::BindDescriptorArray, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::DrawIndirectCount`] record.
    pub fn push_draw_indirect_count(&mut self, cmd: DrawIndirectCountCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::DrawIndirectCount, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::DrawIndexedIndirectCount`] record.
    pub fn push_draw_indexed_indirect_count(&mut self, cmd: DrawIndexedIndirectCountCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::DrawIndexedIndirectCount, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::DrawMulti`] record.
    pub fn push_draw_multi(&mut self, cmd: &DrawMultiCmd)
        -> Result<(), FrameDecodeError>
    {
        let count = u32::try_from(cmd.draws.len())
            .ok()
            .filter(|&n| n <= MAX_MULTI_DRAW_COUNT)
            .ok_or(FrameDecodeError::InvalidBody("DrawMulti count exceeds MAX_MULTI_DRAW_COUNT"))?;
        let mut body = Vec::with_capacity(
            DrawMultiCmd::HEADER_SIZE + (count as usize) * MultiDrawItem::SIZE,
        );
        cmd.write_into(&mut body);
        self.push(FrameOp::DrawMulti, &body)
    }

    /// Encode and append a [`FrameOp::DrawMultiIndexed`] record.
    pub fn push_draw_multi_indexed(&mut self, cmd: &DrawMultiIndexedCmd)
        -> Result<(), FrameDecodeError>
    {
        let count = u32::try_from(cmd.draws.len())
            .ok()
            .filter(|&n| n <= MAX_MULTI_DRAW_COUNT)
            .ok_or(FrameDecodeError::InvalidBody(
                "DrawMultiIndexed count exceeds MAX_MULTI_DRAW_COUNT",
            ))?;
        let mut body = Vec::with_capacity(
            DrawMultiIndexedCmd::HEADER_SIZE + (count as usize) * MultiDrawIndexedItem::SIZE,
        );
        cmd.write_into(&mut body);
        self.push(FrameOp::DrawMultiIndexed, &body)
    }

    /// Encode and append a [`FrameOp::SetVertexInput`] record.
    pub fn push_set_vertex_input(&mut self, cmd: &SetVertexInputCmd)
        -> Result<(), FrameDecodeError>
    {
        let b_cnt = u32::try_from(cmd.bindings.len())
            .ok()
            .filter(|&n| n <= MAX_SET_VERTEX_BINDINGS)
            .ok_or(FrameDecodeError::InvalidBody(
                "SetVertexInput binding count exceeds MAX_SET_VERTEX_BINDINGS",
            ))?;
        let a_cnt = u32::try_from(cmd.attributes.len())
            .ok()
            .filter(|&n| n <= MAX_SET_VERTEX_ATTRS)
            .ok_or(FrameDecodeError::InvalidBody(
                "SetVertexInput attribute count exceeds MAX_SET_VERTEX_ATTRS",
            ))?;
        let mut body = Vec::with_capacity(
            SetVertexInputCmd::HEADER_SIZE
                + (b_cnt as usize) * SetVertexBindingItem::SIZE
                + (a_cnt as usize) * SetVertexAttrItem::SIZE,
        );
        cmd.write_into(&mut body);
        self.push(FrameOp::SetVertexInput, &body)
    }

    /// Encode and append a [`FrameOp::ResetQueryPool`] record.
    pub fn push_reset_query_pool(&mut self, cmd: ResetQueryPoolCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::ResetQueryPool, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::WriteTimestamp`] record.
    pub fn push_write_timestamp(&mut self, cmd: WriteTimestampCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::WriteTimestamp, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::BeginQuery`] record.
    pub fn push_begin_query(&mut self, cmd: BeginQueryCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::BeginQuery, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::EndQuery`] record.
    pub fn push_end_query(&mut self, cmd: EndQueryCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::EndQuery, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::CopyQueryPoolResults`] record.
    pub fn push_copy_query_pool_results(&mut self, cmd: CopyQueryPoolResultsCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::CopyQueryPoolResults, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::ResolveImage`] record.
    /// Rejects empty or oversized region lists (`1..=MAX_RESOLVE_REGIONS`).
    pub fn push_resolve_image(&mut self, cmd: &ResolveImageCmd)
        -> Result<(), FrameDecodeError>
    {
        if cmd.regions.is_empty() || cmd.regions.len() > MAX_RESOLVE_REGIONS {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::try_from(cmd.regions.len()).unwrap_or(u32::MAX),
            });
        }
        self.push(FrameOp::ResolveImage, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::DispatchBase`] record.
    pub fn push_dispatch_base(&mut self, cmd: DispatchBaseCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::DispatchBase, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::ClearColorImage`] record.
    /// Rejects empty or oversized subresource range lists (`1..=MAX_CLEAR_RANGES`).
    pub fn push_clear_color_image(&mut self, cmd: &ClearColorImageCmd)
        -> Result<(), FrameDecodeError>
    {
        if cmd.ranges.is_empty() || cmd.ranges.len() > MAX_CLEAR_RANGES {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::try_from(cmd.ranges.len()).unwrap_or(u32::MAX),
            });
        }
        self.push(FrameOp::ClearColorImage, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::ClearDepthStencilImage`] record.
    /// Rejects empty or oversized range lists (`1..=MAX_CLEAR_RANGES`) and non-finite `depth`.
    pub fn push_clear_depth_stencil_image(&mut self, cmd: &ClearDepthStencilImageCmd)
        -> Result<(), FrameDecodeError>
    {
        if !cmd.depth.is_finite() {
            return Err(FrameDecodeError::InvalidBody(
                "ClearDepthStencilImage depth must be finite",
            ));
        }
        if cmd.ranges.is_empty() || cmd.ranges.len() > MAX_CLEAR_RANGES {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::try_from(cmd.ranges.len()).unwrap_or(u32::MAX),
            });
        }
        self.push(FrameOp::ClearDepthStencilImage, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::UpdateBuffer`] record.
    /// Rejects unaligned `offset` or `data.len()`, empty `data`, or `data.len() > MAX_UPDATE_BUFFER_BYTES`.
    pub fn push_update_buffer(&mut self, cmd: &UpdateBufferCmd)
        -> Result<(), FrameDecodeError>
    {
        if cmd.offset % 4 != 0 {
            return Err(FrameDecodeError::InvalidBody(
                "UpdateBuffer offset must be 4-byte aligned",
            ));
        }
        if cmd.data.is_empty() || cmd.data.len() > MAX_UPDATE_BUFFER_BYTES {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::try_from(cmd.data.len()).unwrap_or(u32::MAX),
            });
        }
        if cmd.data.len() % 4 != 0 {
            return Err(FrameDecodeError::InvalidBody(
                "UpdateBuffer data length must be 4-byte aligned",
            ));
        }
        self.push(FrameOp::UpdateBuffer, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::SetBlendConstants`] record.
    pub fn push_set_blend_constants(&mut self, cmd: SetBlendConstantsCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::SetBlendConstants, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::SetViewIndex`] record.
    pub fn push_set_view_index(&mut self, view_index: u32)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::SetViewIndex, &view_index.to_le_bytes())
    }

    /// Encode and append a [`FrameOp::SetEvent`] record.
    pub fn push_set_event(&mut self, cmd: SetEventCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::SetEvent, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::ResetEvent`] record.
    pub fn push_reset_event(&mut self, cmd: ResetEventCmd)
        -> Result<(), FrameDecodeError>
    {
        self.push(FrameOp::ResetEvent, &cmd.to_bytes())
    }

    /// Encode and append a [`FrameOp::WaitEvents`] record.
    /// Rejects empty or oversized event ID lists (`1..=MAX_WAIT_EVENTS`).
    pub fn push_wait_events(&mut self, cmd: &WaitEventsCmd)
        -> Result<(), FrameDecodeError>
    {
        if cmd.event_ids.is_empty() || cmd.event_ids.len() > MAX_WAIT_EVENTS {
            return Err(FrameDecodeError::InvalidLength {
                offset: self.buf.len(),
                length: u32::try_from(cmd.event_ids.len()).unwrap_or(u32::MAX),
            });
        }
        self.push(FrameOp::WaitEvents, &cmd.to_bytes())
    }
}

#[inline]
fn read_i32_le(body: &[u8], off: usize, op: &'static str) -> Result<i32, FrameBodyError> {
    let end = off.checked_add(4).ok_or(FrameBodyError::WrongLength {
        op,
        expected: usize::MAX,
        got: body.len(),
    })?;
    let bytes: [u8; 4] = body
        .get(off..end)
        .and_then(|s| s.try_into().ok())
        .ok_or(FrameBodyError::WrongLength {
            op,
            expected: end,
            got: body.len(),
        })?;
    Ok(i32::from_le_bytes(bytes))
}

#[inline]
fn read_u32_le(body: &[u8], off: usize, op: &'static str) -> Result<u32, FrameBodyError> {
    let end = off.checked_add(4).ok_or(FrameBodyError::WrongLength {
        op,
        expected: usize::MAX,
        got: body.len(),
    })?;
    let bytes: [u8; 4] = body
        .get(off..end)
        .and_then(|s| s.try_into().ok())
        .ok_or(FrameBodyError::WrongLength {
            op,
            expected: end,
            got: body.len(),
        })?;
    Ok(u32::from_le_bytes(bytes))
}

#[inline]
fn read_f32_le(body: &[u8], off: usize, op: &'static str) -> Result<f32, FrameBodyError> {
    let end = off.checked_add(4).ok_or(FrameBodyError::WrongLength {
        op,
        expected: usize::MAX,
        got: body.len(),
    })?;
    let bytes: [u8; 4] = body
        .get(off..end)
        .and_then(|s| s.try_into().ok())
        .ok_or(FrameBodyError::WrongLength {
            op,
            expected: end,
            got: body.len(),
        })?;
    Ok(f32::from_le_bytes(bytes))
}

#[inline]
fn read_u64_le(body: &[u8], off: usize, op: &'static str) -> Result<u64, FrameBodyError> {
    let end = off.checked_add(8).ok_or(FrameBodyError::WrongLength {
        op,
        expected: usize::MAX,
        got: body.len(),
    })?;
    let bytes: [u8; 8] = body
        .get(off..end)
        .and_then(|s| s.try_into().ok())
        .ok_or(FrameBodyError::WrongLength {
            op,
            expected: end,
            got: body.len(),
        })?;
    Ok(u64::from_le_bytes(bytes))
}

/// Body of [`FrameOp::BindDescriptorArray`] — 16-byte header
/// `{ set, binding, first_array_element, count }` followed by `count` × [`DescriptorWrite`] (36 bytes each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindDescriptorArrayCmd {
    /// Descriptor set index (`0..maxBoundDescriptorSets`).
    pub set: u32,
    /// Binding slot index within `set`.
    pub binding: u32,
    /// Starting array element index (`dstArrayElement`).
    pub first_array_element: u32,
    /// Descriptor entries to write starting at `first_array_element`.
    pub entries: Vec<DescriptorWrite>,
}

impl BindDescriptorArrayCmd {
    /// Fixed header size in bytes.
    pub const HEADER_SIZE: usize = 16;

    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let count = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        let mut body = Vec::with_capacity(
            Self::HEADER_SIZE.saturating_add(self.entries.len().saturating_mul(DescriptorWrite::SIZE)),
        );
        body.extend_from_slice(&self.set.to_le_bytes());
        body.extend_from_slice(&self.binding.to_le_bytes());
        body.extend_from_slice(&self.first_array_element.to_le_bytes());
        body.extend_from_slice(&count.to_le_bytes());
        for entry in &self.entries {
            body.extend_from_slice(&entry.to_bytes());
        }
        body
    }

    /// Decode from wire bytes with strict length and bounded count checks.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "BindDescriptorArray";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::HEADER_SIZE, got: body.len(),
            });
        }
        let set                 = read_u32_le(body,  0, OP)?;
        let binding             = read_u32_le(body,  4, OP)?;
        let first_array_element = read_u32_le(body,  8, OP)?;
        let count_u32           = read_u32_le(body, 12, OP)?;
        let count = usize::try_from(count_u32).map_err(|_| FrameBodyError::CountTooLarge {
            op: OP, count: usize::MAX, max: MAX_DESCRIPTOR_ARRAY_WRITES,
        })?;
        if count > MAX_DESCRIPTOR_ARRAY_WRITES {
            return Err(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_DESCRIPTOR_ARRAY_WRITES,
            });
        }
        let entries_bytes = count
            .checked_mul(DescriptorWrite::SIZE)
            .ok_or(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_DESCRIPTOR_ARRAY_WRITES,
            })?;
        let expected = Self::HEADER_SIZE
            .checked_add(entries_bytes)
            .ok_or(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_DESCRIPTOR_ARRAY_WRITES,
            })?;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected, got: body.len(),
            });
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = Self::HEADER_SIZE + i * DescriptorWrite::SIZE;
            let slice = body.get(off..off + DescriptorWrite::SIZE).ok_or(
                FrameBodyError::WrongLength { op: OP, expected, got: body.len() },
            )?;
            entries.push(DescriptorWrite::from_bytes(slice)?);
        }
        Ok(Self { set, binding, first_array_element, entries })
    }
}

/// Body of [`FrameOp::DrawIndirectCount`] — mirrors `vkCmdDrawIndirectCount`.
/// 32 bytes: `{ buffer_id u32, offset u64, count_buffer_id u32, count_offset u64, max_draw_count u32, stride u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawIndirectCountCmd {
    /// Indirect draw parameter buffer resource ID.
    pub buffer_id: u32,
    /// Byte offset into `buffer_id`.
    pub offset: u64,
    /// Buffer resource ID containing the 32-bit draw count.
    pub count_buffer_id: u32,
    /// Byte offset into `count_buffer_id`.
    pub count_offset: u64,
    /// Maximum number of draws to execute.
    pub max_draw_count: u32,
    /// Byte stride between consecutive indirect parameter structs.
    pub stride: u32,
}

impl DrawIndirectCountCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 32;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.buffer_id.to_le_bytes());
        b[ 4..12].copy_from_slice(&self.offset.to_le_bytes());
        b[12..16].copy_from_slice(&self.count_buffer_id.to_le_bytes());
        b[16..24].copy_from_slice(&self.count_offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.max_draw_count.to_le_bytes());
        b[28..32].copy_from_slice(&self.stride.to_le_bytes());
        b
    }

    /// Decode from a 32-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "DrawIndirectCount";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            buffer_id:       read_u32_le(body,  0, OP)?,
            offset:          read_u64_le(body,  4, OP)?,
            count_buffer_id: read_u32_le(body, 12, OP)?,
            count_offset:    read_u64_le(body, 16, OP)?,
            max_draw_count:  read_u32_le(body, 24, OP)?,
            stride:          read_u32_le(body, 28, OP)?,
        })
    }
}

/// Body of [`FrameOp::DrawIndexedIndirectCount`] — mirrors `vkCmdDrawIndexedIndirectCount`.
/// 32 bytes: `{ buffer_id u32, offset u64, count_buffer_id u32, count_offset u64, max_draw_count u32, stride u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawIndexedIndirectCountCmd {
    /// Indirect draw parameter buffer resource ID.
    pub buffer_id: u32,
    /// Byte offset into `buffer_id`.
    pub offset: u64,
    /// Buffer resource ID containing the 32-bit draw count.
    pub count_buffer_id: u32,
    /// Byte offset into `count_buffer_id`.
    pub count_offset: u64,
    /// Maximum number of draws to execute.
    pub max_draw_count: u32,
    /// Byte stride between consecutive indirect parameter structs.
    pub stride: u32,
}

impl DrawIndexedIndirectCountCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 32;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.buffer_id.to_le_bytes());
        b[ 4..12].copy_from_slice(&self.offset.to_le_bytes());
        b[12..16].copy_from_slice(&self.count_buffer_id.to_le_bytes());
        b[16..24].copy_from_slice(&self.count_offset.to_le_bytes());
        b[24..28].copy_from_slice(&self.max_draw_count.to_le_bytes());
        b[28..32].copy_from_slice(&self.stride.to_le_bytes());
        b
    }

    /// Decode from a 32-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "DrawIndexedIndirectCount";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            buffer_id:       read_u32_le(body,  0, OP)?,
            offset:          read_u64_le(body,  4, OP)?,
            count_buffer_id: read_u32_le(body, 12, OP)?,
            count_offset:    read_u64_le(body, 16, OP)?,
            max_draw_count:  read_u32_le(body, 24, OP)?,
            stride:          read_u32_le(body, 28, OP)?,
        })
    }
}

/// Maximum number of sub-draws permitted in a single [`DrawMultiCmd`] or
/// [`DrawMultiIndexedCmd`] frame record.
pub const MAX_MULTI_DRAW_COUNT: u32 = 4096;

/// One sub-draw entry in [`DrawMultiCmd`] (mirrors `VkMultiDrawInfoEXT`, 8 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiDrawItem {
    /// First vertex index for this draw.
    pub first_vertex: u32,
    /// Vertex count for this draw.
    pub vertex_count: u32,
}

impl MultiDrawItem {
    /// Serialised entry size in bytes.
    pub const SIZE: usize = 8;
}

/// Body of [`FrameOp::DrawMulti`] — mirrors `vkCmdDrawMultiEXT`.
/// Wire layout: `{ instance_count u32, first_instance u32, draw_count u32 }` (12B)
/// followed by `draw_count * { first_vertex u32, vertex_count u32 }` (8B each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawMultiCmd {
    /// Number of instances to render per draw item.
    pub instance_count: u32,
    /// First instance ID passed to vertex shaders.
    pub first_instance: u32,
    /// Sequence of `(first_vertex, vertex_count)` draws.
    pub draws: Vec<MultiDrawItem>,
}

impl DrawMultiCmd {
    /// Fixed header size in bytes before the variable item array.
    pub const HEADER_SIZE: usize = 12;

    fn write_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.instance_count.to_le_bytes());
        out.extend_from_slice(&self.first_instance.to_le_bytes());
        out.extend_from_slice(&(self.draws.len() as u32).to_le_bytes());
        for d in &self.draws {
            out.extend_from_slice(&d.first_vertex.to_le_bytes());
            out.extend_from_slice(&d.vertex_count.to_le_bytes());
        }
    }

    /// Encode into a freshly allocated wire byte vector.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::HEADER_SIZE + self.draws.len() * MultiDrawItem::SIZE);
        self.write_into(&mut out);
        out
    }

    /// Decode from wire bytes with strict length and bounded `draw_count` checks.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "DrawMulti";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP,
                expected: Self::HEADER_SIZE,
                got: body.len(),
            });
        }
        let instance_count = read_u32_le(body, 0, OP)?;
        let first_instance = read_u32_le(body, 4, OP)?;
        let draw_count_u32 = read_u32_le(body, 8, OP)?;
        let max = MAX_MULTI_DRAW_COUNT as usize;
        let count = usize::try_from(draw_count_u32)
            .map_err(|_| FrameBodyError::CountTooLarge { op: OP, count: usize::MAX, max })?;
        if count > max {
            return Err(FrameBodyError::CountTooLarge { op: OP, count, max });
        }
        let entries_bytes = count
            .checked_mul(MultiDrawItem::SIZE)
            .ok_or(FrameBodyError::CountTooLarge { op: OP, count, max })?;
        let expected = Self::HEADER_SIZE
            .checked_add(entries_bytes)
            .ok_or(FrameBodyError::CountTooLarge { op: OP, count, max })?;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength { op: OP, expected, got: body.len() });
        }
        let mut draws = Vec::with_capacity(count);
        for i in 0..count {
            let off = Self::HEADER_SIZE + i * MultiDrawItem::SIZE;
            draws.push(MultiDrawItem {
                first_vertex: read_u32_le(body, off, OP)?,
                vertex_count: read_u32_le(body, off + 4, OP)?,
            });
        }
        Ok(Self { instance_count, first_instance, draws })
    }
}

/// One sub-draw entry in [`DrawMultiIndexedCmd`] (mirrors `VkMultiDrawIndexedInfoEXT`, 12 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiDrawIndexedItem {
    /// First index within the bound index buffer.
    pub first_index: u32,
    /// Number of indices to draw.
    pub index_count: u32,
    /// Signed offset added to each index before vertex fetch.
    pub vertex_offset: i32,
}

impl MultiDrawIndexedItem {
    /// Serialised entry size in bytes.
    pub const SIZE: usize = 12;
}

/// Body of [`FrameOp::DrawMultiIndexed`] — mirrors `vkCmdDrawMultiIndexedEXT`.
/// Wire layout: `{ instance_count u32, first_instance u32, draw_count u32 }` (12B)
/// followed by `draw_count * { first_index u32, index_count u32, vertex_offset i32 }` (12B each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawMultiIndexedCmd {
    /// Number of instances to render per draw item.
    pub instance_count: u32,
    /// First instance ID passed to vertex shaders.
    pub first_instance: u32,
    /// Sequence of indexed sub-draws.
    pub draws: Vec<MultiDrawIndexedItem>,
}

impl DrawMultiIndexedCmd {
    /// Fixed header size in bytes before the variable item array.
    pub const HEADER_SIZE: usize = 12;

    fn write_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.instance_count.to_le_bytes());
        out.extend_from_slice(&self.first_instance.to_le_bytes());
        out.extend_from_slice(&(self.draws.len() as u32).to_le_bytes());
        for d in &self.draws {
            out.extend_from_slice(&d.first_index.to_le_bytes());
            out.extend_from_slice(&d.index_count.to_le_bytes());
            out.extend_from_slice(&d.vertex_offset.to_le_bytes());
        }
    }

    /// Encode into a freshly allocated wire byte vector.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(Self::HEADER_SIZE + self.draws.len() * MultiDrawIndexedItem::SIZE);
        self.write_into(&mut out);
        out
    }

    /// Decode from wire bytes with strict length and bounded `draw_count` checks.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "DrawMultiIndexed";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP,
                expected: Self::HEADER_SIZE,
                got: body.len(),
            });
        }
        let instance_count = read_u32_le(body, 0, OP)?;
        let first_instance = read_u32_le(body, 4, OP)?;
        let draw_count_u32 = read_u32_le(body, 8, OP)?;
        let max = MAX_MULTI_DRAW_COUNT as usize;
        let count = usize::try_from(draw_count_u32)
            .map_err(|_| FrameBodyError::CountTooLarge { op: OP, count: usize::MAX, max })?;
        if count > max {
            return Err(FrameBodyError::CountTooLarge { op: OP, count, max });
        }
        let entries_bytes = count
            .checked_mul(MultiDrawIndexedItem::SIZE)
            .ok_or(FrameBodyError::CountTooLarge { op: OP, count, max })?;
        let expected = Self::HEADER_SIZE
            .checked_add(entries_bytes)
            .ok_or(FrameBodyError::CountTooLarge { op: OP, count, max })?;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength { op: OP, expected, got: body.len() });
        }
        let mut draws = Vec::with_capacity(count);
        for i in 0..count {
            let off = Self::HEADER_SIZE + i * MultiDrawIndexedItem::SIZE;
            draws.push(MultiDrawIndexedItem {
                first_index:   read_u32_le(body, off, OP)?,
                index_count:   read_u32_le(body, off + 4, OP)?,
                vertex_offset: read_i32_le(body, off + 8, OP)?,
            });
        }
        Ok(Self { instance_count, first_instance, draws })
    }
}

/// Hard safety limit on dynamic vertex bindings in [`SetVertexInputCmd`].
pub const MAX_SET_VERTEX_BINDINGS: u32 = 16;

/// Hard safety limit on dynamic vertex attributes in [`SetVertexInputCmd`].
pub const MAX_SET_VERTEX_ATTRS: u32 = 32;

/// One dynamic vertex binding description in [`SetVertexInputCmd`] (16 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetVertexBindingItem {
    /// Binding slot index.
    pub binding: u32,
    /// Byte stride between consecutive elements.
    pub stride: u32,
    /// True for `VK_VERTEX_INPUT_RATE_INSTANCE`.
    pub per_instance: bool,
    /// Instance rate divisor (`0`, `1`, or general divisor).
    pub divisor: u32,
}

impl SetVertexBindingItem {
    /// Serialised item size in bytes.
    pub const SIZE: usize = 16;
}

/// One dynamic vertex attribute description in [`SetVertexInputCmd`] (16 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetVertexAttrItem {
    /// Shader input location.
    pub location: u32,
    /// Source vertex binding slot.
    pub binding: u32,
    /// Attribute vertex format.
    pub format: crate::pipeline::VertexFormat,
    /// Byte offset from the start of each binding element.
    pub offset: u32,
}

impl SetVertexAttrItem {
    /// Serialised item size in bytes.
    pub const SIZE: usize = 16;
}

/// Body of [`FrameOp::SetVertexInput`] — mirrors `vkCmdSetVertexInputEXT`.
/// Wire layout: `{ binding_count u32, attr_count u32 }` (8B)
/// followed by `binding_count * 16B` and `attr_count * 16B`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SetVertexInputCmd {
    /// Dynamic vertex binding descriptions.
    pub bindings: Vec<SetVertexBindingItem>,
    /// Dynamic vertex attribute descriptions.
    pub attributes: Vec<SetVertexAttrItem>,
}

impl SetVertexInputCmd {
    /// Fixed header size in bytes before the variable binding/attribute arrays.
    pub const HEADER_SIZE: usize = 8;

    fn write_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.bindings.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.attributes.len() as u32).to_le_bytes());
        for b in &self.bindings {
            out.extend_from_slice(&b.binding.to_le_bytes());
            out.extend_from_slice(&b.stride.to_le_bytes());
            out.extend_from_slice(&u32::from(b.per_instance).to_le_bytes());
            out.extend_from_slice(&b.divisor.to_le_bytes());
        }
        for a in &self.attributes {
            out.extend_from_slice(&a.location.to_le_bytes());
            out.extend_from_slice(&a.binding.to_le_bytes());
            out.extend_from_slice(&(a.format as u32).to_le_bytes());
            out.extend_from_slice(&a.offset.to_le_bytes());
        }
    }

    /// Encode into a freshly allocated wire byte vector.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            Self::HEADER_SIZE
                + self.bindings.len() * SetVertexBindingItem::SIZE
                + self.attributes.len() * SetVertexAttrItem::SIZE,
        );
        self.write_into(&mut out);
        out
    }

    /// Decode from wire bytes with strict length, count, and format/enum checks.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "SetVertexInput";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP,
                expected: Self::HEADER_SIZE,
                got: body.len(),
            });
        }
        let b_cnt_u32 = read_u32_le(body, 0, OP)?;
        let a_cnt_u32 = read_u32_le(body, 4, OP)?;
        let max_b = MAX_SET_VERTEX_BINDINGS as usize;
        let max_a = MAX_SET_VERTEX_ATTRS as usize;
        let b_cnt = usize::try_from(b_cnt_u32)
            .map_err(|_| FrameBodyError::CountTooLarge { op: OP, count: usize::MAX, max: max_b })?;
        if b_cnt > max_b {
            return Err(FrameBodyError::CountTooLarge { op: OP, count: b_cnt, max: max_b });
        }
        let a_cnt = usize::try_from(a_cnt_u32)
            .map_err(|_| FrameBodyError::CountTooLarge { op: OP, count: usize::MAX, max: max_a })?;
        if a_cnt > max_a {
            return Err(FrameBodyError::CountTooLarge { op: OP, count: a_cnt, max: max_a });
        }
        let b_bytes = b_cnt
            .checked_mul(SetVertexBindingItem::SIZE)
            .ok_or(FrameBodyError::CountTooLarge { op: OP, count: b_cnt, max: max_b })?;
        let a_bytes = a_cnt
            .checked_mul(SetVertexAttrItem::SIZE)
            .ok_or(FrameBodyError::CountTooLarge { op: OP, count: a_cnt, max: max_a })?;
        let expected = Self::HEADER_SIZE
            .checked_add(b_bytes)
            .and_then(|n| n.checked_add(a_bytes))
            .ok_or(FrameBodyError::CountTooLarge { op: OP, count: a_cnt, max: max_a })?;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength { op: OP, expected, got: body.len() });
        }
        let mut bindings = Vec::with_capacity(b_cnt);
        let mut off = Self::HEADER_SIZE;
        for _ in 0..b_cnt {
            let binding = read_u32_le(body, off, OP)?;
            let stride = read_u32_le(body, off + 4, OP)?;
            let pi_raw = read_u32_le(body, off + 8, OP)?;
            if pi_raw > 1 {
                return Err(FrameBodyError::InvalidValue { op: OP, field: "per_instance", val: pi_raw });
            }
            let divisor = read_u32_le(body, off + 12, OP)?;
            bindings.push(SetVertexBindingItem {
                binding,
                stride,
                per_instance: pi_raw != 0,
                divisor,
            });
            off += SetVertexBindingItem::SIZE;
        }
        let mut attributes = Vec::with_capacity(a_cnt);
        for _ in 0..a_cnt {
            let location = read_u32_le(body, off, OP)?;
            let binding = read_u32_le(body, off + 4, OP)?;
            let fmt_raw = read_u32_le(body, off + 8, OP)?;
            let format = crate::pipeline::VertexFormat::from_u32(fmt_raw)
                .ok_or(FrameBodyError::InvalidValue { op: OP, field: "format", val: fmt_raw })?;
            let attr_off = read_u32_le(body, off + 12, OP)?;
            attributes.push(SetVertexAttrItem {
                location,
                binding,
                format,
                offset: attr_off,
            });
            off += SetVertexAttrItem::SIZE;
        }
        Ok(Self { bindings, attributes })
    }
}

/// Body of [`FrameOp::ResetQueryPool`] — mirrors `vkCmdResetQueryPool`.
/// 12 bytes: `{ pool_id u32, first_query u32, query_count u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetQueryPoolCmd {
    /// Target query pool resource ID.
    pub pool_id: u32,
    /// First query slot index to reset.
    pub first_query: u32,
    /// Number of consecutive query slots to reset.
    pub query_count: u32,
}

impl ResetQueryPoolCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 12;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.pool_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.first_query.to_le_bytes());
        b[8..12].copy_from_slice(&self.query_count.to_le_bytes());
        b
    }

    /// Decode from a 12-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "ResetQueryPool";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            pool_id:     read_u32_le(body, 0, OP)?,
            first_query: read_u32_le(body, 4, OP)?,
            query_count: read_u32_le(body, 8, OP)?,
        })
    }
}

/// Body of [`FrameOp::WriteTimestamp`] — mirrors `vkCmdWriteTimestamp`.
/// 12 bytes: `{ pool_id u32, query u32, stage u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteTimestampCmd {
    /// Target query pool resource ID.
    pub pool_id: u32,
    /// Query slot index within the pool.
    pub query: u32,
    /// Pipeline stage flags (`VkPipelineStageFlags` / `VkPipelineStageFlags2`).
    pub stage: u32,
}

impl WriteTimestampCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 12;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.pool_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.query.to_le_bytes());
        b[8..12].copy_from_slice(&self.stage.to_le_bytes());
        b
    }

    /// Decode from a 12-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "WriteTimestamp";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            pool_id: read_u32_le(body, 0, OP)?,
            query:   read_u32_le(body, 4, OP)?,
            stage:   read_u32_le(body, 8, OP)?,
        })
    }
}

/// Body of [`FrameOp::BeginQuery`] — mirrors `vkCmdBeginQuery`.
/// 12 bytes: `{ pool_id u32, query u32, flags u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BeginQueryCmd {
    /// Target query pool resource ID.
    pub pool_id: u32,
    /// Query slot index within the pool.
    pub query: u32,
    /// `VkQueryControlFlags` (e.g. `VK_QUERY_CONTROL_PRECISE_BIT`).
    pub flags: u32,
}

impl BeginQueryCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 12;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.pool_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.query.to_le_bytes());
        b[8..12].copy_from_slice(&self.flags.to_le_bytes());
        b
    }

    /// Decode from a 12-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "BeginQuery";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            pool_id: read_u32_le(body, 0, OP)?,
            query:   read_u32_le(body, 4, OP)?,
            flags:   read_u32_le(body, 8, OP)?,
        })
    }
}

/// Body of [`FrameOp::EndQuery`] — mirrors `vkCmdEndQuery`.
/// 8 bytes: `{ pool_id u32, query u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndQueryCmd {
    /// Target query pool resource ID.
    pub pool_id: u32,
    /// Query slot index within the pool.
    pub query: u32,
}

impl EndQueryCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 8;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.pool_id.to_le_bytes());
        b[4..8].copy_from_slice(&self.query.to_le_bytes());
        b
    }

    /// Decode from an 8-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "EndQuery";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            pool_id: read_u32_le(body, 0, OP)?,
            query:   read_u32_le(body, 4, OP)?,
        })
    }
}

/// Body of [`FrameOp::CopyQueryPoolResults`] — mirrors `vkCmdCopyQueryPoolResults`.
/// 36 bytes: `{ pool_id u32, first_query u32, query_count u32, dst_buffer_id u32, dst_offset u64, stride u64, flags u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyQueryPoolResultsCmd {
    /// Source query pool resource ID.
    pub pool_id: u32,
    /// First query slot index to copy.
    pub first_query: u32,
    /// Number of consecutive query slots to copy.
    pub query_count: u32,
    /// Destination buffer resource ID.
    pub dst_buffer_id: u32,
    /// Byte offset into `dst_buffer_id`.
    pub dst_offset: u64,
    /// Byte stride between consecutive query results in `dst_buffer_id`.
    pub stride: u64,
    /// `VkQueryResultFlags` bitmask.
    pub flags: u32,
}

impl CopyQueryPoolResultsCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 36;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.pool_id.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.first_query.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.query_count.to_le_bytes());
        b[12..16].copy_from_slice(&self.dst_buffer_id.to_le_bytes());
        b[16..24].copy_from_slice(&self.dst_offset.to_le_bytes());
        b[24..32].copy_from_slice(&self.stride.to_le_bytes());
        b[32..36].copy_from_slice(&self.flags.to_le_bytes());
        b
    }

    /// Decode from a 36-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "CopyQueryPoolResults";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            pool_id:       read_u32_le(body,  0, OP)?,
            first_query:   read_u32_le(body,  4, OP)?,
            query_count:   read_u32_le(body,  8, OP)?,
            dst_buffer_id: read_u32_le(body, 12, OP)?,
            dst_offset:    read_u64_le(body, 16, OP)?,
            stride:        read_u64_le(body, 24, OP)?,
            flags:         read_u32_le(body, 32, OP)?,
        })
    }
}

/// Single multisample image resolve region (`VkImageResolve`). 36 bytes little-endian:
/// `{ src_x i32, src_y i32, dst_x i32, dst_y i32, width u32, height u32,
///    src_layer u32, dst_layer u32, layer_count u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolveImageRegion {
    /// Source texel X offset.
    pub src_x: i32,
    /// Source texel Y offset.
    pub src_y: i32,
    /// Destination texel X offset.
    pub dst_x: i32,
    /// Destination texel Y offset.
    pub dst_y: i32,
    /// Region width in texels.
    pub width: u32,
    /// Region height in texels.
    pub height: u32,
    /// First source array layer.
    pub src_layer: u32,
    /// First destination array layer.
    pub dst_layer: u32,
    /// Number of array layers to resolve.
    pub layer_count: u32,
}

impl ResolveImageRegion {
    /// Serialised region length in bytes.
    pub const SIZE: usize = 36;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.src_x.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.src_y.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.dst_x.to_le_bytes());
        b[12..16].copy_from_slice(&self.dst_y.to_le_bytes());
        b[16..20].copy_from_slice(&self.width.to_le_bytes());
        b[20..24].copy_from_slice(&self.height.to_le_bytes());
        b[24..28].copy_from_slice(&self.src_layer.to_le_bytes());
        b[28..32].copy_from_slice(&self.dst_layer.to_le_bytes());
        b[32..36].copy_from_slice(&self.layer_count.to_le_bytes());
        b
    }

    /// Decode from a 36-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "ResolveImageRegion";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            src_x:       read_i32_le(body,  0, OP)?,
            src_y:       read_i32_le(body,  4, OP)?,
            dst_x:       read_i32_le(body,  8, OP)?,
            dst_y:       read_i32_le(body, 12, OP)?,
            width:       read_u32_le(body, 16, OP)?,
            height:      read_u32_le(body, 20, OP)?,
            src_layer:   read_u32_le(body, 24, OP)?,
            dst_layer:   read_u32_le(body, 28, OP)?,
            layer_count: read_u32_le(body, 32, OP)?,
        })
    }
}

/// Body of [`FrameOp::ResolveImage`] — mirrors `vkCmdResolveImage`.
/// Header (12 bytes): `{ src_image_id u32, dst_image_id u32, region_count u32 }`,
/// followed by `region_count` × [`ResolveImageRegion`] (36 bytes each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveImageCmd {
    /// Multisampled source image resource ID.
    pub src_image_id: u32,
    /// Single-sampled destination image resource ID.
    pub dst_image_id: u32,
    /// Resolve regions (`1..=MAX_RESOLVE_REGIONS`).
    pub regions: Vec<ResolveImageRegion>,
}

impl ResolveImageCmd {
    /// Fixed header size in bytes.
    pub const HEADER_SIZE: usize = 12;

    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let count = u32::try_from(self.regions.len()).unwrap_or(u32::MAX);
        let mut b = Vec::with_capacity(
            Self::HEADER_SIZE
                .saturating_add(self.regions.len().saturating_mul(ResolveImageRegion::SIZE)),
        );
        b.extend_from_slice(&self.src_image_id.to_le_bytes());
        b.extend_from_slice(&self.dst_image_id.to_le_bytes());
        b.extend_from_slice(&count.to_le_bytes());
        for r in &self.regions {
            b.extend_from_slice(&r.to_bytes());
        }
        b
    }

    /// Decode from wire bytes with strict length and bounded region count checks
    /// (`1..=MAX_RESOLVE_REGIONS`).
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "ResolveImage";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::HEADER_SIZE, got: body.len(),
            });
        }
        let src_image_id = read_u32_le(body, 0, OP)?;
        let dst_image_id = read_u32_le(body, 4, OP)?;
        let count_u32    = read_u32_le(body, 8, OP)?;
        let count = usize::try_from(count_u32).map_err(|_| FrameBodyError::CountTooLarge {
            op: OP, count: usize::MAX, max: MAX_RESOLVE_REGIONS,
        })?;
        if count == 0 {
            return Err(FrameBodyError::CountZero { op: OP });
        }
        if count > MAX_RESOLVE_REGIONS {
            return Err(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_RESOLVE_REGIONS,
            });
        }
        let regions_bytes = count
            .checked_mul(ResolveImageRegion::SIZE)
            .ok_or(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_RESOLVE_REGIONS,
            })?;
        let expected = Self::HEADER_SIZE
            .checked_add(regions_bytes)
            .ok_or(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_RESOLVE_REGIONS,
            })?;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected, got: body.len(),
            });
        }
        let mut regions = Vec::with_capacity(count);
        for i in 0..count {
            let region_off = i
                .checked_mul(ResolveImageRegion::SIZE)
                .and_then(|n| Self::HEADER_SIZE.checked_add(n))
                .ok_or(FrameBodyError::WrongLength {
                    op: OP, expected, got: body.len(),
                })?;
            let region_end = region_off
                .checked_add(ResolveImageRegion::SIZE)
                .ok_or(FrameBodyError::WrongLength {
                    op: OP, expected, got: body.len(),
                })?;
            let slice = body.get(region_off..region_end).ok_or(
                FrameBodyError::WrongLength { op: OP, expected, got: body.len() },
            )?;
            regions.push(ResolveImageRegion::from_bytes(slice)?);
        }
        Ok(Self { src_image_id, dst_image_id, regions })
    }
}

/// Body of [`FrameOp::DispatchBase`] — mirrors `vkCmdDispatchBase`.
/// 24 bytes little-endian: `{ base_x, base_y, base_z, group_x, group_y, group_z }` (`u32` each).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchBaseCmd {
    /// Base workgroup X offset.
    pub base_x: u32,
    /// Base workgroup Y offset.
    pub base_y: u32,
    /// Base workgroup Z offset.
    pub base_z: u32,
    /// Number of compute workgroups in X.
    pub group_x: u32,
    /// Number of compute workgroups in Y.
    pub group_y: u32,
    /// Number of compute workgroups in Z.
    pub group_z: u32,
}

impl DispatchBaseCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 24;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.base_x.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.base_y.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.base_z.to_le_bytes());
        b[12..16].copy_from_slice(&self.group_x.to_le_bytes());
        b[16..20].copy_from_slice(&self.group_y.to_le_bytes());
        b[20..24].copy_from_slice(&self.group_z.to_le_bytes());
        b
    }

    /// Decode from a 24-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "DispatchBase";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            base_x:  read_u32_le(body,  0, OP)?,
            base_y:  read_u32_le(body,  4, OP)?,
            base_z:  read_u32_le(body,  8, OP)?,
            group_x: read_u32_le(body, 12, OP)?,
            group_y: read_u32_le(body, 16, OP)?,
            group_z: read_u32_le(body, 20, OP)?,
        })
    }
}

/// Image subresource range (`VkImageSubresourceRange`). 20 bytes little-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSubresourceRangeWire {
    /// `VkImageAspectFlags` bitmask.
    pub aspect_mask: u32,
    /// First mipmap level accessible to the operation.
    pub base_mip_level: u32,
    /// Number of mipmap levels (`VK_REMAINING_MIP_LEVELS` = `u32::MAX`).
    pub level_count: u32,
    /// First array layer accessible to the operation.
    pub base_array_layer: u32,
    /// Number of array layers (`VK_REMAINING_ARRAY_LAYERS` = `u32::MAX`).
    pub layer_count: u32,
}

impl ImageSubresourceRangeWire {
    /// Serialised range length in bytes.
    pub const SIZE: usize = 20;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.aspect_mask.to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.base_mip_level.to_le_bytes());
        b[ 8..12].copy_from_slice(&self.level_count.to_le_bytes());
        b[12..16].copy_from_slice(&self.base_array_layer.to_le_bytes());
        b[16..20].copy_from_slice(&self.layer_count.to_le_bytes());
        b
    }

    /// Decode from a 20-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "ImageSubresourceRangeWire";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            aspect_mask:      read_u32_le(body,  0, OP)?,
            base_mip_level:   read_u32_le(body,  4, OP)?,
            level_count:      read_u32_le(body,  8, OP)?,
            base_array_layer: read_u32_le(body, 12, OP)?,
            layer_count:      read_u32_le(body, 16, OP)?,
        })
    }
}

fn decode_subresource_ranges(
    body: &[u8],
    header_size: usize,
    count_u32: u32,
    op: &'static str,
) -> Result<Vec<ImageSubresourceRangeWire>, FrameBodyError> {
    let count = usize::try_from(count_u32).map_err(|_| FrameBodyError::CountTooLarge {
        op,
        count: usize::MAX,
        max: MAX_CLEAR_RANGES,
    })?;
    if count == 0 {
        return Err(FrameBodyError::CountZero { op });
    }
    if count > MAX_CLEAR_RANGES {
        return Err(FrameBodyError::CountTooLarge {
            op,
            count,
            max: MAX_CLEAR_RANGES,
        });
    }
    let ranges_bytes = count
        .checked_mul(ImageSubresourceRangeWire::SIZE)
        .ok_or(FrameBodyError::CountTooLarge {
            op,
            count,
            max: MAX_CLEAR_RANGES,
        })?;
    let expected = header_size
        .checked_add(ranges_bytes)
        .ok_or(FrameBodyError::CountTooLarge {
            op,
            count,
            max: MAX_CLEAR_RANGES,
        })?;
    if body.len() != expected {
        return Err(FrameBodyError::WrongLength {
            op,
            expected,
            got: body.len(),
        });
    }
    let mut ranges = Vec::with_capacity(count);
    for i in 0..count {
        let range_off = i
            .checked_mul(ImageSubresourceRangeWire::SIZE)
            .and_then(|n| header_size.checked_add(n))
            .ok_or(FrameBodyError::WrongLength {
                op,
                expected,
                got: body.len(),
            })?;
        let range_end = range_off
            .checked_add(ImageSubresourceRangeWire::SIZE)
            .ok_or(FrameBodyError::WrongLength {
                op,
                expected,
                got: body.len(),
            })?;
        let slice = body.get(range_off..range_end).ok_or(FrameBodyError::WrongLength {
            op,
            expected,
            got: body.len(),
        })?;
        ranges.push(ImageSubresourceRangeWire::from_bytes(slice)?);
    }
    Ok(ranges)
}

/// Body of [`FrameOp::ClearColorImage`] — mirrors `vkCmdClearColorImage`.
/// Header (24 bytes): `{ image_id u32, clear_words [u32; 4], range_count u32 }`,
/// followed by `range_count` × [`ImageSubresourceRangeWire`] (20 bytes each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearColorImageCmd {
    /// Target colour image resource ID.
    pub image_id: u32,
    /// Raw 4 × 32-bit colour clear words (`VkClearColorValue`).
    pub clear_words: [u32; 4],
    /// Subresource ranges to clear (`1..=MAX_CLEAR_RANGES`).
    pub ranges: Vec<ImageSubresourceRangeWire>,
}

impl ClearColorImageCmd {
    /// Fixed header size in bytes.
    pub const HEADER_SIZE: usize = 24;

    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let count = u32::try_from(self.ranges.len()).unwrap_or(u32::MAX);
        let mut b = Vec::with_capacity(
            Self::HEADER_SIZE
                .saturating_add(self.ranges.len().saturating_mul(ImageSubresourceRangeWire::SIZE)),
        );
        b.extend_from_slice(&self.image_id.to_le_bytes());
        for w in self.clear_words {
            b.extend_from_slice(&w.to_le_bytes());
        }
        b.extend_from_slice(&count.to_le_bytes());
        for r in &self.ranges {
            b.extend_from_slice(&r.to_bytes());
        }
        b
    }

    /// Decode from wire bytes with strict length and bounded range count (`1..=MAX_CLEAR_RANGES`).
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "ClearColorImage";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::HEADER_SIZE, got: body.len(),
            });
        }
        let image_id = read_u32_le(body, 0, OP)?;
        let clear_words = [
            read_u32_le(body,  4, OP)?,
            read_u32_le(body,  8, OP)?,
            read_u32_le(body, 12, OP)?,
            read_u32_le(body, 16, OP)?,
        ];
        let count_u32 = read_u32_le(body, 20, OP)?;
        let ranges = decode_subresource_ranges(body, Self::HEADER_SIZE, count_u32, OP)?;
        Ok(Self { image_id, clear_words, ranges })
    }
}

/// Body of [`FrameOp::ClearDepthStencilImage`] — mirrors `vkCmdClearDepthStencilImage`.
/// Header (20 bytes): `{ image_id u32, depth f32, stencil u32, aspect_mask u32, range_count u32 }`,
/// followed by `range_count` × [`ImageSubresourceRangeWire`] (20 bytes each).
#[derive(Debug, Clone, PartialEq)]
pub struct ClearDepthStencilImageCmd {
    /// Target depth/stencil image resource ID.
    pub image_id: u32,
    /// Depth clear value (`VkClearDepthStencilValue::depth`, must be finite).
    pub depth: f32,
    /// Stencil clear value (`VkClearDepthStencilValue::stencil`).
    pub stencil: u32,
    /// `VkImageAspectFlags` bitmask (depth and/or stencil).
    pub aspect_mask: u32,
    /// Subresource ranges to clear (`1..=MAX_CLEAR_RANGES`).
    pub ranges: Vec<ImageSubresourceRangeWire>,
}

impl ClearDepthStencilImageCmd {
    /// Fixed header size in bytes.
    pub const HEADER_SIZE: usize = 20;

    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let count = u32::try_from(self.ranges.len()).unwrap_or(u32::MAX);
        let mut b = Vec::with_capacity(
            Self::HEADER_SIZE
                .saturating_add(self.ranges.len().saturating_mul(ImageSubresourceRangeWire::SIZE)),
        );
        b.extend_from_slice(&self.image_id.to_le_bytes());
        b.extend_from_slice(&self.depth.to_le_bytes());
        b.extend_from_slice(&self.stencil.to_le_bytes());
        b.extend_from_slice(&self.aspect_mask.to_le_bytes());
        b.extend_from_slice(&count.to_le_bytes());
        for r in &self.ranges {
            b.extend_from_slice(&r.to_bytes());
        }
        b
    }

    /// Decode from wire bytes with strict length, finite `depth`, and bounded range count (`1..=MAX_CLEAR_RANGES`).
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "ClearDepthStencilImage";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::HEADER_SIZE, got: body.len(),
            });
        }
        let image_id    = read_u32_le(body,  0, OP)?;
        let depth       = read_f32_le(body,  4, OP)?;
        if !depth.is_finite() {
            return Err(FrameBodyError::InvalidFloat { op: OP });
        }
        let stencil     = read_u32_le(body,  8, OP)?;
        let aspect_mask = read_u32_le(body, 12, OP)?;
        let count_u32   = read_u32_le(body, 16, OP)?;
        let ranges = decode_subresource_ranges(body, Self::HEADER_SIZE, count_u32, OP)?;
        Ok(Self { image_id, depth, stencil, aspect_mask, ranges })
    }
}

/// Body of [`FrameOp::UpdateBuffer`] — mirrors `vkCmdUpdateBuffer`.
/// Header (16 bytes): `{ buffer_id u32, offset u64, data_size u32 }`,
/// followed by `data_size` inline bytes (`1..=MAX_UPDATE_BUFFER_BYTES`, 4-byte aligned).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateBufferCmd {
    /// Destination buffer resource ID.
    pub buffer_id: u32,
    /// Byte offset into `buffer_id` (must be 4-byte aligned).
    pub offset: u64,
    /// Inline update bytes (`1..=MAX_UPDATE_BUFFER_BYTES`, length 4-byte aligned).
    pub data: Vec<u8>,
}

impl UpdateBufferCmd {
    /// Fixed header size in bytes.
    pub const HEADER_SIZE: usize = 16;

    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let size = u32::try_from(self.data.len()).unwrap_or(u32::MAX);
        let mut b = Vec::with_capacity(Self::HEADER_SIZE.saturating_add(self.data.len()));
        b.extend_from_slice(&self.buffer_id.to_le_bytes());
        b.extend_from_slice(&self.offset.to_le_bytes());
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&self.data);
        b
    }

    /// Decode from wire bytes with strict alignment, size bounds, and exact length checks.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "UpdateBuffer";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::HEADER_SIZE, got: body.len(),
            });
        }
        let buffer_id     = read_u32_le(body,  0, OP)?;
        let offset        = read_u64_le(body,  4, OP)?;
        let data_size_u32 = read_u32_le(body, 12, OP)?;
        if offset % 4 != 0 {
            return Err(FrameBodyError::Unaligned {
                op: OP,
                field: "offset",
                align: 4,
            });
        }
        let data_size = usize::try_from(data_size_u32).map_err(|_| FrameBodyError::CountTooLarge {
            op: OP,
            count: usize::MAX,
            max: MAX_UPDATE_BUFFER_BYTES,
        })?;
        if data_size == 0 {
            return Err(FrameBodyError::CountZero { op: OP });
        }
        if data_size > MAX_UPDATE_BUFFER_BYTES {
            return Err(FrameBodyError::CountTooLarge {
                op: OP,
                count: data_size,
                max: MAX_UPDATE_BUFFER_BYTES,
            });
        }
        if data_size % 4 != 0 {
            return Err(FrameBodyError::Unaligned {
                op: OP,
                field: "size",
                align: 4,
            });
        }
        let expected = Self::HEADER_SIZE
            .checked_add(data_size)
            .ok_or(FrameBodyError::CountTooLarge {
                op: OP,
                count: data_size,
                max: MAX_UPDATE_BUFFER_BYTES,
            })?;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: OP,
                expected,
                got: body.len(),
            });
        }
        let data = body
            .get(Self::HEADER_SIZE..expected)
            .ok_or(FrameBodyError::WrongLength {
                op: OP,
                expected,
                got: body.len(),
            })?
            .to_vec();
        Ok(Self { buffer_id, offset, data })
    }
}

/// Body of [`FrameOp::SetBlendConstants`] — mirrors `vkCmdSetBlendConstants`.
/// 16 bytes little-endian: four `f32`s `[R, G, B, A]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SetBlendConstantsCmd {
    /// RGBA blend constant components.
    pub constants: [f32; 4],
}

impl SetBlendConstantsCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 16;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[ 0.. 4].copy_from_slice(&self.constants[0].to_le_bytes());
        b[ 4.. 8].copy_from_slice(&self.constants[1].to_le_bytes());
        b[ 8..12].copy_from_slice(&self.constants[2].to_le_bytes());
        b[12..16].copy_from_slice(&self.constants[3].to_le_bytes());
        b
    }

    /// Decode from a 16-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "SetBlendConstants";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            constants: [
                read_f32_le(body,  0, OP)?,
                read_f32_le(body,  4, OP)?,
                read_f32_le(body,  8, OP)?,
                read_f32_le(body, 12, OP)?,
            ],
        })
    }
}

/// Body of [`FrameOp::SetViewIndex`] — sets active multiview index.
/// 4 bytes little-endian: `{ view_index u32 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetViewIndexCmd {
    /// Active multiview layer index.
    pub view_index: u32,
}

impl SetViewIndexCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 4;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        self.view_index.to_le_bytes()
    }

    /// Decode from a 4-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "SetViewIndex";
        if body.len() != Self::SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::SIZE, got: body.len(),
            });
        }
        Ok(Self {
            view_index: read_u32_le(body, 0, OP)?,
        })
    }
}

impl From<u32> for SetViewIndexCmd {
    fn from(view_index: u32) -> Self {
        Self { view_index }
    }
}

fn encode_event_stage(event_id: u32, stage_mask: u64) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[0..4].copy_from_slice(&event_id.to_le_bytes());
    b[4..12].copy_from_slice(&stage_mask.to_le_bytes());
    b
}

fn decode_event_stage(body: &[u8], op: &'static str) -> Result<(u32, u64), FrameBodyError> {
    if body.len() != 12 {
        return Err(FrameBodyError::WrongLength {
            op, expected: 12, got: body.len(),
        });
    }
    Ok((read_u32_le(body, 0, op)?, read_u64_le(body, 4, op)?))
}

/// Body of [`FrameOp::SetEvent`] — mirrors `vkCmdSetEvent` / `vkCmdSetEvent2`.
/// 12 bytes little-endian: `{ event_id u32, stage_mask u64 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetEventCmd {
    /// GPU event identifier.
    pub event_id: u32,
    /// Pipeline stage mask (`VkPipelineStageFlags2`).
    pub stage_mask: u64,
}

impl SetEventCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 12;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        encode_event_stage(self.event_id, self.stage_mask)
    }

    /// Decode from a 12-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        let (event_id, stage_mask) = decode_event_stage(body, "SetEvent")?;
        Ok(Self { event_id, stage_mask })
    }
}

/// Body of [`FrameOp::ResetEvent`] — mirrors `vkCmdResetEvent` / `vkCmdResetEvent2`.
/// 12 bytes little-endian: `{ event_id u32, stage_mask u64 }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetEventCmd {
    /// GPU event identifier.
    pub event_id: u32,
    /// Pipeline stage mask (`VkPipelineStageFlags2`).
    pub stage_mask: u64,
}

impl ResetEventCmd {
    /// Serialised body length in bytes.
    pub const SIZE: usize = 12;

    /// Encode into a fixed-size little-endian byte array.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        encode_event_stage(self.event_id, self.stage_mask)
    }

    /// Decode from a 12-byte slice.
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        let (event_id, stage_mask) = decode_event_stage(body, "ResetEvent")?;
        Ok(Self { event_id, stage_mask })
    }
}

/// Body of [`FrameOp::WaitEvents`] — mirrors `vkCmdWaitEvents` / `vkCmdWaitEvents2`.
/// Header (20 bytes): `{ event_count u32, src_stage_mask u64, dst_stage_mask u64 }`,
/// followed by `event_count` × `u32` event IDs (`1..=MAX_WAIT_EVENTS`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitEventsCmd {
    /// Source pipeline stage mask (`VkPipelineStageFlags2`).
    pub src_stage_mask: u64,
    /// Destination pipeline stage mask (`VkPipelineStageFlags2`).
    pub dst_stage_mask: u64,
    /// GPU event identifiers to wait on (`1..=MAX_WAIT_EVENTS`).
    pub event_ids: Vec<u32>,
}

impl WaitEventsCmd {
    /// Fixed header size in bytes.
    pub const HEADER_SIZE: usize = 20;

    /// Encode to wire bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let count = u32::try_from(self.event_ids.len()).unwrap_or(u32::MAX);
        let mut b = Vec::with_capacity(
            Self::HEADER_SIZE.saturating_add(self.event_ids.len().saturating_mul(4)),
        );
        b.extend_from_slice(&count.to_le_bytes());
        b.extend_from_slice(&self.src_stage_mask.to_le_bytes());
        b.extend_from_slice(&self.dst_stage_mask.to_le_bytes());
        for &event_id in &self.event_ids {
            b.extend_from_slice(&event_id.to_le_bytes());
        }
        b
    }

    /// Decode from wire bytes with strict length and bounded event count (`1..=MAX_WAIT_EVENTS`).
    pub fn from_bytes(body: &[u8]) -> Result<Self, FrameBodyError> {
        const OP: &str = "WaitEvents";
        if body.len() < Self::HEADER_SIZE {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected: Self::HEADER_SIZE, got: body.len(),
            });
        }
        let count_u32      = read_u32_le(body,  0, OP)?;
        let src_stage_mask = read_u64_le(body,  4, OP)?;
        let dst_stage_mask = read_u64_le(body, 12, OP)?;
        let count = usize::try_from(count_u32).map_err(|_| FrameBodyError::CountTooLarge {
            op: OP, count: usize::MAX, max: MAX_WAIT_EVENTS,
        })?;
        if count == 0 {
            return Err(FrameBodyError::CountZero { op: OP });
        }
        if count > MAX_WAIT_EVENTS {
            return Err(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_WAIT_EVENTS,
            });
        }
        let ids_bytes = count
            .checked_mul(4)
            .ok_or(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_WAIT_EVENTS,
            })?;
        let expected = Self::HEADER_SIZE
            .checked_add(ids_bytes)
            .ok_or(FrameBodyError::CountTooLarge {
                op: OP, count, max: MAX_WAIT_EVENTS,
            })?;
        if body.len() != expected {
            return Err(FrameBodyError::WrongLength {
                op: OP, expected, got: body.len(),
            });
        }
        let mut event_ids = Vec::with_capacity(count);
        for i in 0..count {
            let off = i
                .checked_mul(4)
                .and_then(|n| Self::HEADER_SIZE.checked_add(n))
                .ok_or(FrameBodyError::WrongLength {
                    op: OP, expected, got: body.len(),
                })?;
            event_ids.push(read_u32_le(body, off, OP)?);
        }
        Ok(Self { src_stage_mask, dst_stage_mask, event_ids })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_builder() {
        let b = FrameBuilder::new(64);
        assert_eq!(b.len(), 0);
        assert!(b.is_empty());
    }

    #[test]
    fn single_record_roundtrip() {
        let mut b = FrameBuilder::new(64);
        b.push(FrameOp::Draw, &[1, 2, 3, 4]).unwrap();
        let buf = b.into_buf();
        assert_eq!(buf.len(), RECORD_HEADER_LEN + 4);

        let mut d = FrameDecoder::new(&buf);
        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::Draw);
        assert_eq!(body, &[1, 2, 3, 4]);
        assert!(d.next().unwrap().is_none());
    }

    #[test]
    fn multi_record_sequence() {
        let mut b = FrameBuilder::new(256);
        b.push(FrameOp::BeginRenderPass, &[0xAA; 8]).unwrap();
        b.push(FrameOp::BindPipeline,    &[0xBB; 4]).unwrap();
        b.push(FrameOp::Draw,            &[0xCC; 16]).unwrap();
        b.push(FrameOp::EndRenderPass,   &[]).unwrap();
        let buf = b.into_buf();

        let mut d = FrameDecoder::new(&buf);
        let (op, _) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BeginRenderPass);
        let (op, _) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BindPipeline);
        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::Draw);
        assert_eq!(body.len(), 16);
        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::EndRenderPass);
        assert_eq!(body.len(), 0);
        assert!(d.next().unwrap().is_none());
    }

    #[test]
    fn cap_enforcement() {
        let mut b = FrameBuilder::new(20);
        b.push(FrameOp::Draw, &[0; 4]).unwrap();
        // header (8) + 4-byte body = 12; another 12 = 24, over cap.
        let r = b.push(FrameOp::Draw, &[0; 4]);
        assert!(matches!(r, Err(FrameDecodeError::OverCap { .. })));
    }

    #[test]
    fn decoder_rejects_truncated() {
        let mut b = FrameBuilder::new(64);
        b.push(FrameOp::Draw, &[1, 2, 3, 4]).unwrap();
        let mut buf = b.into_buf();
        buf.pop(); // chop the last body byte
        let mut d = FrameDecoder::new(&buf);
        let r = d.next();
        assert!(matches!(r, Err(FrameDecodeError::Truncated(_))));
    }

    #[test]
    fn decoder_rejects_unknown_op() {
        // Hand-craft an envelope with an opcode we don't recognise.
        let mut buf = vec![];
        buf.extend_from_slice(&0xFFFFu16.to_le_bytes());
        buf.push(0); // flags
        buf.push(0); // pad
        buf.extend_from_slice(&(RECORD_HEADER_LEN as u32).to_le_bytes());
        let mut d = FrameDecoder::new(&buf);
        let r = d.next();
        assert!(matches!(r, Err(FrameDecodeError::UnknownOp(0xFFFF, 0))));
    }

    #[test]
    fn draw_cmd_roundtrip() {
        let cmd = DrawCmd {
            vertex_count: 3, instance_count: 1,
            first_vertex: 0, first_instance: 0,
        };
        let bytes = cmd.to_bytes();
        assert_eq!(bytes.len(), DrawCmd::SIZE);
        assert_eq!(DrawCmd::from_bytes(&bytes).unwrap(), cmd);

        let cmd2 = DrawCmd {
            vertex_count: 0xDEAD_BEEF, instance_count: 7,
            first_vertex: 42, first_instance: 0xCAFE,
        };
        assert_eq!(DrawCmd::from_bytes(&cmd2.to_bytes()).unwrap(), cmd2);
    }

    #[test]
    fn draw_indexed_cmd_roundtrip() {
        let cmd = DrawIndexedCmd {
            index_count: 36, instance_count: 1,
            first_index: 12, vertex_offset: -8, first_instance: 0,
        };
        let bytes = cmd.to_bytes();
        assert_eq!(bytes.len(), DrawIndexedCmd::SIZE);
        assert_eq!(DrawIndexedCmd::from_bytes(&bytes).unwrap(), cmd);
    }

    #[test]
    fn bind_vertex_buf_cmd_roundtrip() {
        let cmd = BindVertexBufCmd {
            binding: 2, buffer_id: 0x1000_0042,
            offset: 0x0000_0001_2345_6789,
        };
        let bytes = cmd.to_bytes();
        assert_eq!(bytes.len(), BindVertexBufCmd::SIZE);
        assert_eq!(BindVertexBufCmd::from_bytes(&bytes).unwrap(), cmd);
    }

    #[test]
    fn bind_index_buf_cmd_roundtrip() {
        for it in [IndexType::Uint16, IndexType::Uint32, IndexType::Uint8] {
            let cmd = BindIndexBufCmd {
                buffer_id: 0x2000_0007, index_type: it, offset: 4096,
            };
            let bytes = cmd.to_bytes();
            assert_eq!(bytes.len(), BindIndexBufCmd::SIZE);
            assert_eq!(BindIndexBufCmd::from_bytes(&bytes).unwrap(), cmd);
        }
    }

    #[test]
    fn bind_index_buf_cmd_bad_index_type() {
        let mut bytes = BindIndexBufCmd {
            buffer_id: 1, index_type: IndexType::Uint16, offset: 0,
        }.to_bytes();
        bytes[4..8].copy_from_slice(&99u32.to_le_bytes());
        let r = BindIndexBufCmd::from_bytes(&bytes);
        assert_eq!(r, Err(FrameBodyError::BadIndexType(99)));
    }

    #[test]
    fn bind_depth_attachment_cmd_roundtrip() {
        let cmd = BindDepthAttachmentCmd {
            image_id: 0x1234_5678, clear_value: 1.0,
        };
        let b = cmd.to_bytes();
        assert_eq!(b.len(), BindDepthAttachmentCmd::SIZE);
        assert_eq!(BindDepthAttachmentCmd::from_bytes(&b).unwrap(), cmd);
    }

    #[test]
    fn dispatch_cmd_roundtrip() {
        let cmd = DispatchCmd { group_count_x: 8, group_count_y: 4, group_count_z: 1 };
        let b = cmd.to_bytes();
        assert_eq!(b.len(), DispatchCmd::SIZE);
        assert_eq!(DispatchCmd::from_bytes(&b).unwrap(), cmd);
    }

    #[test]
    fn set_viewport_cmd_roundtrip() {
        let cmd = SetViewportCmd {
            x: 0.0, y: 0.0, width: 1920.0, height: 1080.0,
            min_depth: 0.0, max_depth: 1.0,
        };
        let bytes = cmd.to_bytes();
        assert_eq!(bytes.len(), SetViewportCmd::SIZE);
        assert_eq!(SetViewportCmd::from_bytes(&bytes).unwrap(), cmd);
    }

    #[test]
    fn body_decoder_rejects_wrong_length() {
        assert!(matches!(
            DrawCmd::from_bytes(&[0u8; 12]),
            Err(FrameBodyError::WrongLength { op: "Draw", expected: 16, got: 12 }),
        ));
        assert!(matches!(
            DrawIndexedCmd::from_bytes(&[0u8; 16]),
            Err(FrameBodyError::WrongLength { op: "DrawIndexed", .. }),
        ));
    }

    #[test]
    fn builder_push_typed_helpers() {
        let mut b = FrameBuilder::new(1024);
        b.push_bind_vertex_buf(BindVertexBufCmd {
            binding: 0, buffer_id: 7, offset: 0,
        }).unwrap();
        b.push_set_viewport(SetViewportCmd {
            x: 0.0, y: 0.0, width: 800.0, height: 600.0,
            min_depth: 0.0, max_depth: 1.0,
        }).unwrap();
        b.push_draw(DrawCmd {
            vertex_count: 3, instance_count: 1,
            first_vertex: 0, first_instance: 0,
        }).unwrap();
        let buf = b.into_buf();

        let mut d = FrameDecoder::new(&buf);
        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BindVertexBuf);
        let bv = BindVertexBufCmd::from_bytes(body).unwrap();
        assert_eq!(bv.binding, 0);
        assert_eq!(bv.buffer_id, 7);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::SetViewport);
        let vp = SetViewportCmd::from_bytes(body).unwrap();
        assert_eq!(vp.width, 800.0);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::Draw);
        let dr = DrawCmd::from_bytes(body).unwrap();
        assert_eq!(dr.vertex_count, 3);

        assert!(d.next().unwrap().is_none());
    }

    #[test]
    fn decoder_rejects_invalid_flags() {
        let mut buf = vec![];
        buf.extend_from_slice(&FrameOp::Draw.as_u16().to_le_bytes());
        buf.push(0x01); // non-zero flags
        buf.push(0);
        buf.extend_from_slice(&(RECORD_HEADER_LEN as u32).to_le_bytes());
        let mut d = FrameDecoder::new(&buf);
        let r = d.next();
        assert!(matches!(r, Err(FrameDecodeError::InvalidFlags(0))));
    }

    #[test]
    fn bind_descriptors_supports_all_descriptor_types() {
        let writes = vec![
            DescriptorWrite::sampler(0, 10),
            DescriptorWrite::combined_image_sampler(1, 20, 11),
            DescriptorWrite::sampled_image(2, 21),
            DescriptorWrite::storage_image(3, 22),
            DescriptorWrite::uniform_buffer(4, 30, 64, 256),
            DescriptorWrite::storage_buffer(5, 31, 0, u64::MAX),
            DescriptorWrite::acceleration_structure(6, 40),
        ];
        let mut b = FrameBuilder::new(4096);
        b.push_bind_descriptors(2, &writes).unwrap();
        let buf = b.into_buf();
        let mut d = FrameDecoder::new(&buf);
        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BindDescriptors);
        let decoded = BindDescriptorsCmd::from_bytes(body).unwrap();
        assert_eq!(decoded.set, 2);
        assert_eq!(decoded.writes, writes);
    }

    #[test]
    fn copy_and_indirect_and_clear_and_rt_cmds_roundtrip() {
        let mut b = FrameBuilder::new(8192);
        let copy_buf = CopyBufferCmd {
            src_buffer_id: 1,
            dst_buffer_id: 2,
            regions: vec![BufferCopyRegion { src_offset: 16, dst_offset: 32, size: 128 }],
        };
        let copy_img = CopyImageCmd {
            src_image_id: 3,
            dst_image_id: 4,
            src_layout: 6,
            dst_layout: 7,
            regions: vec![ImageCopyRegion {
                src_subresource: ImageSubresourceLayers {
                    aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1,
                },
                src_offset: [1, 2, 0],
                dst_subresource: ImageSubresourceLayers {
                    aspect_mask: 1, mip_level: 1, base_array_layer: 0, layer_count: 1,
                },
                dst_offset: [3, 4, 0],
                extent: [64, 32, 1],
            }],
        };
        let draw_ii = DrawIndexedIndirectCmd {
            buffer_id: 5, offset: 64, draw_count: 3, stride: 20,
        };
        let clear = ClearAttachmentsCmd {
            attachments: vec![ClearAttachment {
                aspect_mask: 1, color_attachment: 0, clear_value: [0xAA; 16],
            }],
            rects: vec![ClearRect {
                x: 0, y: 0, width: 100, height: 200, base_array_layer: 0, layer_count: 1,
            }],
        };
        let build_as = BuildAccelerationStructuresCmd {
            entries: vec![BuildAsEntry {
                as_kind: 1,
                flags: 0x1,
                mode: 0,
                src_as_id: 0,
                dst_as_id: 42,
                scratch_address: 0xDEAD_0000,
                geometries: vec![BuildAsGeometry {
                    geometry_type: 0,
                    flags: 1,
                    vertex_format: 106,
                    index_type: 1,
                    data_address: 0x1000_0000,
                    stride_or_array_of_pointers: 12,
                    index_address: 0x2000_0000,
                    transform_address: 0,
                    max_vertex: 3,
                }],
                ranges: vec![BuildAsRangeInfo {
                    primitive_count: 1,
                    primitive_offset: 0,
                    first_vertex: 0,
                    transform_offset: 0,
                }],
            }],
        };
        let trace = TraceRaysCmd {
            raygen: StridedDeviceAddressRegion { device_address: 0x100, stride: 32, size: 32 },
            miss: StridedDeviceAddressRegion { device_address: 0x200, stride: 32, size: 64 },
            hit: StridedDeviceAddressRegion { device_address: 0x300, stride: 32, size: 96 },
            callable: StridedDeviceAddressRegion::default(),
            width: 1920,
            height: 1080,
            depth: 1,
        };

        b.push_copy_buffer(&copy_buf).unwrap();
        b.push_copy_image(&copy_img).unwrap();
        b.push_draw_indexed_indirect(draw_ii).unwrap();
        b.push_clear_attachments(&clear).unwrap();
        b.push_build_acceleration_structures(&build_as).unwrap();
        b.push_trace_rays(&trace).unwrap();

        let bytes = b.into_buf();
        let mut d = FrameDecoder::new(&bytes);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::CopyBuffer);
        assert_eq!(CopyBufferCmd::from_bytes(body).unwrap(), copy_buf);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::CopyImage);
        assert_eq!(CopyImageCmd::from_bytes(body).unwrap(), copy_img);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::DrawIndexedIndirect);
        assert_eq!(DrawIndexedIndirectCmd::from_bytes(body).unwrap(), draw_ii);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::ClearAttachments);
        assert_eq!(ClearAttachmentsCmd::from_bytes(body).unwrap(), clear);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BuildAccelerationStructures);
        assert_eq!(BuildAccelerationStructuresCmd::from_bytes(body).unwrap(), build_as);

        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::TraceRays);
        assert_eq!(TraceRaysCmd::from_bytes(body).unwrap(), trace);

        assert!(d.next().unwrap().is_none());
    }

    #[test]
    fn variable_body_decoders_reject_hostile_counts() {
        let mut bad_desc = [0u8; 8];
        bad_desc[4..8].copy_from_slice(&((MAX_DESCRIPTOR_WRITES as u32) + 1).to_le_bytes());
        assert!(matches!(
            BindDescriptorsCmd::from_bytes(&bad_desc),
            Err(FrameBodyError::CountTooLarge { op: "BindDescriptors", .. }),
        ));

        let mut bad_copy = [0u8; 12];
        bad_copy[8..12].copy_from_slice(&((MAX_COPY_REGIONS as u32) + 1).to_le_bytes());
        assert!(matches!(
            CopyBufferCmd::from_bytes(&bad_copy),
            Err(FrameBodyError::CountTooLarge { op: "CopyBuffer", .. }),
        ));

        let bad_as = ((MAX_AS_BUILD_ENTRIES as u32) + 1).to_le_bytes();
        assert!(matches!(
            BuildAccelerationStructuresCmd::from_bytes(&bad_as),
            Err(FrameBodyError::CountTooLarge { op: "BuildAccelerationStructures", .. }),
        ));

        let copy_as = CopyAccelerationStructureCmd {
            src_as_id: 7,
            dst_as_id: 9,
            mode: 1,
        };
        assert_eq!(CopyAccelerationStructureCmd::from_bytes(&copy_as.to_bytes()).unwrap(), copy_as);
        assert!(matches!(
            CopyAccelerationStructureCmd::from_bytes(&[0u8; 8]),
            Err(FrameBodyError::WrongLength { op: "CopyAccelerationStructure", expected: 12, got: 8 }),
        ));

        let write_props = WriteAccelerationStructuresPropertiesCmd {
            query_type: 2,
            query_pool_id: 11,
            first_query: 3,
            as_ids: vec![7, 9],
        };
        assert_eq!(
            WriteAccelerationStructuresPropertiesCmd::from_bytes(&write_props.to_bytes()).unwrap(),
            write_props
        );
        let mut bad_props = [0u8; 16];
        bad_props[12..16].copy_from_slice(&((MAX_AS_BUILD_ENTRIES as u32) + 1).to_le_bytes());
        assert!(matches!(
            WriteAccelerationStructuresPropertiesCmd::from_bytes(&bad_props),
            Err(FrameBodyError::CountTooLarge { op: "WriteAccelerationStructuresProperties", .. }),
        ));

        let tri1 = TraceRaysIndirectCmd {
            raygen: StridedDeviceAddressRegion { device_address: 0x1000, stride: 32, size: 32 },
            miss: StridedDeviceAddressRegion { device_address: 0x2000, stride: 32, size: 64 },
            hit: StridedDeviceAddressRegion { device_address: 0x3000, stride: 64, size: 128 },
            callable: StridedDeviceAddressRegion::default(),
            indirect_device_address: 0x4000,
        };
        assert_eq!(TraceRaysIndirectCmd::from_bytes(&tri1.to_bytes()).unwrap(), tri1);
        assert!(matches!(
            TraceRaysIndirectCmd::from_bytes(&[0u8; 100]),
            Err(FrameBodyError::WrongLength { op: "TraceRaysIndirect", expected: 104, got: 100 }),
        ));

        let tri2 = TraceRaysIndirect2Cmd {
            indirect_device_address: 0x5000_0080,
        };
        assert_eq!(TraceRaysIndirect2Cmd::from_bytes(&tri2.to_bytes()).unwrap(), tri2);
        assert!(matches!(
            TraceRaysIndirect2Cmd::from_bytes(&[0u8; 4]),
            Err(FrameBodyError::WrongLength { op: "TraceRaysIndirect2", expected: 8, got: 4 }),
        ));

        let to_mem = CopyAccelerationStructureToMemoryCmd {
            src_as_id: 17,
            mode: 2,
            dst_device_address: 0x8000_1200,
        };
        assert_eq!(
            CopyAccelerationStructureToMemoryCmd::from_bytes(&to_mem.to_bytes()).unwrap(),
            to_mem
        );
        assert!(matches!(
            CopyAccelerationStructureToMemoryCmd::from_bytes(&[0u8; 12]),
            Err(FrameBodyError::WrongLength {
                op: "CopyAccelerationStructureToMemory",
                expected: 16,
                got: 12,
            }),
        ));

        let dm = DrawMultiCmd {
            instance_count: 3,
            first_instance: 2,
            draws: vec![
                MultiDrawItem { first_vertex: 0, vertex_count: 6 },
                MultiDrawItem { first_vertex: 6, vertex_count: 12 },
            ],
        };
        assert_eq!(DrawMultiCmd::from_bytes(&dm.to_bytes()).unwrap(), dm);
        let mut bad_dm = [0u8; 12];
        bad_dm[8..12].copy_from_slice(&(MAX_MULTI_DRAW_COUNT + 1).to_le_bytes());
        assert!(matches!(
            DrawMultiCmd::from_bytes(&bad_dm),
            Err(FrameBodyError::CountTooLarge { op: "DrawMulti", .. }),
        ));
        assert!(matches!(
            DrawMultiCmd::from_bytes(&[0u8; 16]),
            Err(FrameBodyError::WrongLength { op: "DrawMulti", expected: 12, got: 16 }),
        ));

        let dmi = DrawMultiIndexedCmd {
            instance_count: 2,
            first_instance: 5,
            draws: vec![
                MultiDrawIndexedItem { first_index: 0, index_count: 3, vertex_offset: -4 },
                MultiDrawIndexedItem { first_index: 3, index_count: 6, vertex_offset: 12 },
            ],
        };
        assert_eq!(DrawMultiIndexedCmd::from_bytes(&dmi.to_bytes()).unwrap(), dmi);
        let mut bad_dmi = [0u8; 12];
        bad_dmi[8..12].copy_from_slice(&(MAX_MULTI_DRAW_COUNT + 1).to_le_bytes());
        assert!(matches!(
            DrawMultiIndexedCmd::from_bytes(&bad_dmi),
            Err(FrameBodyError::CountTooLarge { op: "DrawMultiIndexed", .. }),
        ));
        assert!(matches!(
            DrawMultiIndexedCmd::from_bytes(&[0u8; 16]),
            Err(FrameBodyError::WrongLength { op: "DrawMultiIndexed", expected: 12, got: 16 }),
        ));

        let mut fb = FrameBuilder::new(4096);
        fb.push_draw_multi(&dm).unwrap();
        fb.push_draw_multi_indexed(&dmi).unwrap();
        let mut dec = FrameDecoder::new(fb.as_slice());
        let (op0, b0) = dec.next().unwrap().unwrap();
        assert_eq!(op0, FrameOp::DrawMulti);
        assert_eq!(DrawMultiCmd::from_bytes(b0).unwrap(), dm);
        let (op1, b1) = dec.next().unwrap().unwrap();
        assert_eq!(op1, FrameOp::DrawMultiIndexed);
        assert_eq!(DrawMultiIndexedCmd::from_bytes(b1).unwrap(), dmi);
        assert!(dec.next().unwrap().is_none());
    }

    #[test]
    fn set_vertex_input_cmd_roundtrip_and_rejects_bad_inputs() {
        let cmd = SetVertexInputCmd {
            bindings: vec![
                SetVertexBindingItem { binding: 0, stride: 16, per_instance: false, divisor: 1 },
                SetVertexBindingItem { binding: 1, stride: 12, per_instance: true, divisor: 3 },
            ],
            attributes: vec![
                SetVertexAttrItem {
                    location: 0,
                    binding: 0,
                    format: crate::pipeline::VertexFormat::R32g32b32a32Sfloat,
                    offset: 0,
                },
                SetVertexAttrItem {
                    location: 1,
                    binding: 1,
                    format: crate::pipeline::VertexFormat::R32g32b32Uint,
                    offset: 4,
                },
            ],
        };
        let bytes = cmd.to_bytes();
        assert_eq!(SetVertexInputCmd::from_bytes(&bytes).unwrap(), cmd);

        // Trailing byte rejected.
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(matches!(
            SetVertexInputCmd::from_bytes(&extra),
            Err(FrameBodyError::WrongLength { op: "SetVertexInput", .. })
        ));

        // Out-of-bounds per_instance (>1) rejected.
        let mut bad_pi = bytes.clone();
        bad_pi[8 + 8..8 + 12].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(
            SetVertexInputCmd::from_bytes(&bad_pi),
            Err(FrameBodyError::InvalidValue { op: "SetVertexInput", field: "per_instance", val: 2 })
        ));

        // Unknown VertexFormat rejected.
        let mut bad_fmt = bytes.clone();
        let attr_fmt_off = SetVertexInputCmd::HEADER_SIZE + 2 * SetVertexBindingItem::SIZE + 8;
        bad_fmt[attr_fmt_off..attr_fmt_off + 4].copy_from_slice(&999u32.to_le_bytes());
        assert!(matches!(
            SetVertexInputCmd::from_bytes(&bad_fmt),
            Err(FrameBodyError::InvalidValue { op: "SetVertexInput", field: "format", val: 999 })
        ));

        // Excessive binding count rejected.
        let mut bad_cnt = [0u8; 8];
        bad_cnt[0..4].copy_from_slice(&(MAX_SET_VERTEX_BINDINGS + 1).to_le_bytes());
        assert!(matches!(
            SetVertexInputCmd::from_bytes(&bad_cnt),
            Err(FrameBodyError::CountTooLarge { op: "SetVertexInput", .. })
        ));

        let mut fb = FrameBuilder::new(4096);
        fb.push_set_vertex_input(&cmd).unwrap();
        let mut dec = FrameDecoder::new(fb.as_slice());
        let (op, b) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::SetVertexInput);
        assert_eq!(SetVertexInputCmd::from_bytes(b).unwrap(), cmd);
        assert!(dec.next().unwrap().is_none());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_frame_decoder_step_termination_and_bounds() {
        let buf: [u8; 16] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let cursor: usize = kani::any();
        kani::assume(cursor <= len);

        let mut dec = FrameDecoder { buf: &buf[..len], cursor };
        let rem_before = dec.remaining();
        let pos_before = dec.position();
        assert_eq!(rem_before, len - pos_before);

        match dec.next() {
            Ok(Some((op, body))) => {
                assert!(rem_before >= RECORD_HEADER_LEN);
                assert!(dec.remaining() < rem_before);
                assert_eq!(dec.position(), pos_before + RECORD_HEADER_LEN + body.len());
                assert!(dec.position() <= len);
                assert_eq!(dec.remaining(), len - dec.position());
                assert_eq!(FrameOp::from_u16(op.as_u16()), Some(op));
            }
            Ok(None) => {
                assert_eq!(rem_before, 0);
                assert_eq!(dec.position(), len);
                assert_eq!(dec.remaining(), 0);
            }
            Err(err) => {
                assert_eq!(dec.position(), pos_before);
                assert_eq!(dec.remaining(), rem_before);
                match err {
                    FrameDecodeError::Truncated(off) => assert_eq!(off, pos_before),
                    FrameDecodeError::InvalidFlags(off) => {
                        assert_eq!(off, pos_before);
                        assert!(rem_before >= RECORD_HEADER_LEN);
                    }
                    FrameDecodeError::InvalidLength { offset, length } => {
                        assert_eq!(offset, pos_before);
                        assert!(rem_before >= RECORD_HEADER_LEN);
                        assert!((length as usize) < RECORD_HEADER_LEN);
                    }
                    FrameDecodeError::UnknownOp(op_u16, off) => {
                        assert_eq!(off, pos_before);
                        assert!(FrameOp::from_u16(op_u16).is_none());
                    }
                    FrameDecodeError::OverCap { .. } | FrameDecodeError::InvalidBody(_) => {
                        unreachable!("FrameDecoder::next never returns OverCap or InvalidBody");
                    }
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn prove_frame_decoder_stream_terminates() {
        let buf: [u8; 32] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());

        let mut dec = FrameDecoder::new(&buf[..len]);
        let mut terminated = false;
        for _ in 0..=(32 / RECORD_HEADER_LEN) {
            let rem = dec.remaining();
            match dec.next() {
                Ok(Some(_)) => {
                    assert!(dec.remaining() < rem);
                }
                Ok(None) => {
                    assert_eq!(rem, 0);
                    terminated = true;
                    break;
                }
                Err(_) => {
                    assert_eq!(dec.remaining(), rem);
                    terminated = true;
                    break;
                }
            }
        }
        assert!(terminated);
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn prove_frame_builder_and_decoder_roundtrip() {
        let cap: u32 = kani::any();
        let op_idx: usize = kani::any();
        kani::assume(op_idx < FrameOp::ALL.len());
        let op = FrameOp::ALL[op_idx];

        let body_buf: [u8; 16] = kani::any();
        let body_len: usize = kani::any();
        kani::assume(body_len <= body_buf.len());

        let mut b = FrameBuilder::new(cap);
        let res = b.push(op, &body_buf[..body_len]);
        if RECORD_HEADER_LEN + body_len > cap as usize {
            assert!(matches!(res, Err(FrameDecodeError::OverCap { .. })));
        } else {
            res.expect("record within cap must push");
            assert_eq!(b.len(), RECORD_HEADER_LEN + body_len);
            let mut dec = FrameDecoder::new(b.as_slice());
            let (dec_op, dec_body) = dec.next().expect("no decode error").expect("some record");
            assert_eq!(dec_op, op);
            assert_eq!(dec_body, &body_buf[..body_len]);
            assert!(dec.next().expect("no trailing error").is_none());
        }
    }
}
