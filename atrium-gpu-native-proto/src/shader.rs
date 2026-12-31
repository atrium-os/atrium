//! Pure-POD shader binary, ABI, manifest, canonical vertex layout helpers, and
//! isolated compiler stdin/stdout IPC (`ASCC`).
//!
//! `ShaderRef` on the executor wire can ONLY carry `SystemAot(SystemShaderId)`
//! or a pre-compiled `Compiled(CompiledShader)` — raw SPIR-V is structurally
//! unrepresentable on `wire::Request` and only appears in `CompileRequest` for
//! the one-shot `atrium-shader-compile` jail.

use std::io::{Read, Write};

use sha2::{Digest, Sha256};

use crate::aot::SystemShaderId;
use crate::error::{ProtoError, Result};
use crate::framing::{Reader, Writer};
use crate::{
    MAX_BINARY_DWORDS, MAX_COMPILE_REQUEST_BYTES, MAX_COMPILE_RESPONSE_BYTES, MAX_DESC_TABLE_BYTES,
    MAX_INLINE_PUSH_DWORDS, MAX_LDS_BYTES, MAX_SCRATCH_DWORDS, MAX_SGPRS, MAX_SHADER_BINDINGS,
    MAX_SHADER_EXPORTS, MAX_SPIRV_WORDS, MAX_STRING_BYTES, MAX_USER_SGPRS, MAX_VARYINGS,
    MAX_VERTEX_ATTRS, MAX_VERTEX_BINDINGS, MAX_VERTEX_STRIDE, MAX_VGPRS, MAX_WORKGROUP_THREADS,
    MIN_VERTEX_STRIDE, ROW_BYTES,
};

/// Magic bytes for the one-shot compiler stdin/stdout IPC (`ASCC`: Atrium Shader Compile Channel).
pub const COMPILE_IPC_MAGIC: [u8; 4] = *b"ASCC";
/// Version of the one-shot compiler stdin/stdout IPC framing.
pub const COMPILE_IPC_VERSION: u16 = 1;
/// Header byte size for compiler IPC framing (`magic[4] + version[2] + reserved[2] + len[4]`).
pub const COMPILE_IPC_HEADER_BYTES: usize = 12;
/// Identity MRT output remapping `[0, 1, 2, 3]`.
pub const DEFAULT_MRT_REMAP: [u8; 4] = [0, 1, 2, 3];
/// SPIR-V magic word (`0x07230203`).
pub const SPIRV_MAGIC_WORD: u32 = 0x0723_0203;
/// Exact byte length of a per-boot shader attestation HMAC-SHA256 key.
pub const ATTESTATION_KEY_BYTES: usize = 32;
/// Byte length of a sealed per-boot key memfd carrying `(key[32] || key_gen_le[8])`.
pub const ATTESTATION_KEY_GEN_BYTES: usize = ATTESTATION_KEY_BYTES + 8;
/// Byte length of a sealed per-boot native-executor key memfd carrying
/// `(key[32] || key_gen_le[8] || target_frame_us_le[4] || quality_bias[1] || thermal_tier[1] || reserved[2])`.
pub const ATTESTATION_KEY_GEN_BUDGET_BYTES: usize = ATTESTATION_KEY_GEN_BYTES + 8;
/// Exact byte length of a shader attestation HMAC-SHA256 tag.
pub const ATTESTATION_MAC_BYTES: usize = 32;
/// Domain separation prefix for `CompiledShader` HMAC-SHA256 attestation tags.
const ATTESTATION_DOMAIN: &[u8] = b"atrium-shader-attest-v1";
/// Domain separation prefix for generation-tagged `ShaderRef::CompiledGen` HMAC tags.
const ATTESTATION_DOMAIN_GEN: &[u8] = b"atrium-shader-attest-v2";

/// Pure-Rust RFC 2104 HMAC-SHA256 over `msg` keyed by `key`.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let mut h = Sha256::new();
        h.update(key);
        let d = h.finalize();
        k_block[..32].copy_from_slice(&d);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let out = outer.finalize();
    for b in k_block.iter_mut().chain(ipad.iter_mut()).chain(opad.iter_mut()) {
        // SAFETY: volatile zeroization of owned local key-schedule arrays prevents dead-store elision.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    let mut tag = [0u8; 32];
    tag.copy_from_slice(&out);
    tag
}

/// Constant-time 32-byte equality comparison (no early exit on mismatch).
#[inline(never)]
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Supported `VkFormat` constants matching `atrium-rdna4-compiler::vertex_fetch`.
pub mod vertex_format {
    pub const FORMAT_R8_UNORM: u32 = 9;
    pub const FORMAT_R8_SNORM: u32 = 10;
    pub const FORMAT_R8_UINT: u32 = 13;
    pub const FORMAT_R8_SINT: u32 = 14;
    pub const FORMAT_R8G8_UNORM: u32 = 16;
    pub const FORMAT_R8G8_SNORM: u32 = 17;
    pub const FORMAT_R8G8_UINT: u32 = 20;
    pub const FORMAT_R8G8_SINT: u32 = 21;
    pub const FORMAT_R8G8B8A8_UNORM: u32 = 37;
    pub const FORMAT_R8G8B8A8_SNORM: u32 = 38;
    pub const FORMAT_R8G8B8A8_UINT: u32 = 41;
    pub const FORMAT_R8G8B8A8_SINT: u32 = 42;
    pub const FORMAT_B8G8R8A8_UNORM: u32 = 44;
    pub const FORMAT_A2B10G10R10_UNORM: u32 = 58;
    pub const FORMAT_R16_UNORM: u32 = 70;
    pub const FORMAT_R16_SNORM: u32 = 71;
    pub const FORMAT_R16_UINT: u32 = 74;
    pub const FORMAT_R16_SINT: u32 = 75;
    pub const FORMAT_R16_SFLOAT: u32 = 76;
    pub const FORMAT_R16G16_UNORM: u32 = 77;
    pub const FORMAT_R16G16_SNORM: u32 = 78;
    pub const FORMAT_R16G16_UINT: u32 = 81;
    pub const FORMAT_R16G16_SINT: u32 = 82;
    pub const FORMAT_R16G16_SFLOAT: u32 = 83;
    pub const FORMAT_R16G16B16_UNORM: u32 = 84;
    pub const FORMAT_R16G16B16_SNORM: u32 = 85;
    pub const FORMAT_R16G16B16_UINT: u32 = 88;
    pub const FORMAT_R16G16B16_SINT: u32 = 89;
    pub const FORMAT_R16G16B16_SFLOAT: u32 = 90;
    pub const FORMAT_R16G16B16A16_UNORM: u32 = 91;
    pub const FORMAT_R16G16B16A16_SNORM: u32 = 92;
    pub const FORMAT_R16G16B16A16_UINT: u32 = 95;
    pub const FORMAT_R16G16B16A16_SINT: u32 = 96;
    pub const FORMAT_R16G16B16A16_SFLOAT: u32 = 97;
    pub const FORMAT_R32_UINT: u32 = 98;
    pub const FORMAT_R32_SINT: u32 = 99;
    pub const FORMAT_R32_SFLOAT: u32 = 100;
    pub const FORMAT_R32G32_UINT: u32 = 101;
    pub const FORMAT_R32G32_SINT: u32 = 102;
    pub const FORMAT_R32G32_SFLOAT: u32 = 103;
    pub const FORMAT_R32G32B32_UINT: u32 = 104;
    pub const FORMAT_R32G32B32_SINT: u32 = 105;
    pub const FORMAT_R32G32B32_SFLOAT: u32 = 106;
    pub const FORMAT_R32G32B32A32_UINT: u32 = 107;
    pub const FORMAT_R32G32B32A32_SINT: u32 = 108;
    pub const FORMAT_R32G32B32A32_SFLOAT: u32 = 109;

    /// True if `fmt` is one of the 46 vertex attribute formats accepted by the compiler.
    pub fn is_valid_vertex_format(fmt: u32) -> bool {
        matches!(
            fmt,
            FORMAT_R8_UNORM
                | FORMAT_R8_SNORM
                | FORMAT_R8_UINT
                | FORMAT_R8_SINT
                | FORMAT_R8G8_UNORM
                | FORMAT_R8G8_SNORM
                | FORMAT_R8G8_UINT
                | FORMAT_R8G8_SINT
                | FORMAT_R8G8B8A8_UNORM
                | FORMAT_R8G8B8A8_SNORM
                | FORMAT_R8G8B8A8_UINT
                | FORMAT_R8G8B8A8_SINT
                | FORMAT_B8G8R8A8_UNORM
                | FORMAT_A2B10G10R10_UNORM
                | FORMAT_R16_UNORM
                | FORMAT_R16_SNORM
                | FORMAT_R16_UINT
                | FORMAT_R16_SINT
                | FORMAT_R16_SFLOAT
                | FORMAT_R16G16_UNORM
                | FORMAT_R16G16_SNORM
                | FORMAT_R16G16_UINT
                | FORMAT_R16G16_SINT
                | FORMAT_R16G16_SFLOAT
                | FORMAT_R16G16B16_UNORM
                | FORMAT_R16G16B16_SNORM
                | FORMAT_R16G16B16_UINT
                | FORMAT_R16G16B16_SINT
                | FORMAT_R16G16B16_SFLOAT
                | FORMAT_R16G16B16A16_UNORM
                | FORMAT_R16G16B16A16_SNORM
                | FORMAT_R16G16B16A16_UINT
                | FORMAT_R16G16B16A16_SINT
                | FORMAT_R16G16B16A16_SFLOAT
                | FORMAT_R32_UINT
                | FORMAT_R32_SINT
                | FORMAT_R32_SFLOAT
                | FORMAT_R32G32_UINT
                | FORMAT_R32G32_SINT
                | FORMAT_R32G32_SFLOAT
                | FORMAT_R32G32B32_UINT
                | FORMAT_R32G32B32_SINT
                | FORMAT_R32G32B32_SFLOAT
                | FORMAT_R32G32B32A32_UINT
                | FORMAT_R32G32B32A32_SINT
                | FORMAT_R32G32B32A32_SFLOAT
        )
    }
}

/// GPU ISA generation target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ShaderTarget {
    Gfx1036 = 1,
    Gfx12 = 2,
}

impl ShaderTarget {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Gfx1036),
            2 => Ok(Self::Gfx12),
            other => Err(ProtoError::InvalidTag {
                what: "ShaderTarget",
                value: u32::from(other),
            }),
        }
    }

    pub fn is_gfx10(self) -> bool {
        matches!(self, Self::Gfx1036)
    }
}

/// Shader execution stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ShaderStage {
    Vertex = 1,
    Fragment = 2,
    Compute = 3,
}

impl ShaderStage {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Self::Vertex),
            2 => Ok(Self::Fragment),
            3 => Ok(Self::Compute),
            other => Err(ProtoError::InvalidTag {
                what: "ShaderStage",
                value: u32::from(other),
            }),
        }
    }
}

/// Fragment varying interpolation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VaryingInterp {
    Smooth = 0,
    NoPerspective = 1,
    Flat = 2,
}

impl VaryingInterp {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Smooth),
            1 => Ok(Self::NoPerspective),
            2 => Ok(Self::Flat),
            other => Err(ProtoError::InvalidTag {
                what: "VaryingInterp",
                value: u32::from(other),
            }),
        }
    }
}

/// Kind of descriptor held in a descriptor array binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DescArrayKind {
    Buffer = 0,
    SampledImage = 1,
    StorageImage = 2,
    Sampler = 3,
    CombinedImageSampler = 4,
    AccelerationStructure = 5,
}

impl DescArrayKind {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::Buffer),
            1 => Ok(Self::SampledImage),
            2 => Ok(Self::StorageImage),
            3 => Ok(Self::Sampler),
            4 => Ok(Self::CombinedImageSampler),
            5 => Ok(Self::AccelerationStructure),
            other => Err(ProtoError::InvalidTag {
                what: "DescArrayKind",
                value: u32::from(other),
            }),
        }
    }
}

/// Descriptor array declaration preserved verbatim in `ShaderAbi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DescArrayDecl {
    pub set: u32,
    pub binding: u32,
    pub kind: DescArrayKind,
    pub max_count: Option<u32>,
}

/// Pure-POD vertex attribute layout matching `atrium-rdna4-compiler::vertex_fetch::VertexAttribute`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VertexAttrDesc {
    pub location: u32,
    pub binding: u32,
    pub format: u32,
    pub offset: u32,
    pub stride: u32,
    pub per_instance: bool,
    pub divisor: u32,
}

/// Build the canonical Ludus vertex attribute list for a pipeline description.
///
/// Uses canonical `divisor: 1` for all attributes (matching `atrium-rdna4-compiler`
/// and `ludus-render/src/vulkan.rs:1256-1318`).
pub fn vertex_attrs_for_pipeline(
    vertex_stride: u32,
    uv_offset: Option<u32>,
    normal_offset: Option<u32>,
    rows: bool,
    skin_offset: Option<u32>,
) -> Result<Vec<VertexAttrDesc>> {
    if !(MIN_VERTEX_STRIDE..=MAX_VERTEX_STRIDE).contains(&vertex_stride) {
        return Err(ProtoError::InvalidResource(
            "vertex_stride out of bounds (12..=2048)",
        ));
    }
    if skin_offset.is_some() && rows {
        return Err(ProtoError::InvalidResource(
            "pipeline cannot enable both skin_offset and rows",
        ));
    }
    let mut attrs = Vec::with_capacity(9);
    attrs.push(VertexAttrDesc {
        location: 0,
        binding: 0,
        format: vertex_format::FORMAT_R32G32B32_SFLOAT,
        offset: 0,
        stride: vertex_stride,
        per_instance: false,
        divisor: 1,
    });
    if let Some(uv) = uv_offset {
        let end = uv
            .checked_add(8)
            .ok_or(ProtoError::ArithmeticOverflow("uv_offset + 8"))?;
        if end > vertex_stride {
            return Err(ProtoError::InvalidResource(
                "uv_offset + 8 exceeds vertex_stride",
            ));
        }
        attrs.push(VertexAttrDesc {
            location: 1,
            binding: 0,
            format: vertex_format::FORMAT_R32G32_SFLOAT,
            offset: uv,
            stride: vertex_stride,
            per_instance: false,
            divisor: 1,
        });
    }
    if let Some(normal) = normal_offset {
        let end = normal
            .checked_add(12)
            .ok_or(ProtoError::ArithmeticOverflow("normal_offset + 12"))?;
        if end > vertex_stride {
            return Err(ProtoError::InvalidResource(
                "normal_offset + 12 exceeds vertex_stride",
            ));
        }
        attrs.push(VertexAttrDesc {
            location: 8,
            binding: 0,
            format: vertex_format::FORMAT_R32G32B32_SFLOAT,
            offset: normal,
            stride: vertex_stride,
            per_instance: false,
            divisor: 1,
        });
    }
    if rows {
        attrs.push(VertexAttrDesc {
            location: 2,
            binding: 1,
            format: vertex_format::FORMAT_R32G32B32A32_SFLOAT,
            offset: 0,
            stride: ROW_BYTES,
            per_instance: true,
            divisor: 1,
        });
        attrs.push(VertexAttrDesc {
            location: 3,
            binding: 1,
            format: vertex_format::FORMAT_R32G32B32A32_SFLOAT,
            offset: 16,
            stride: ROW_BYTES,
            per_instance: true,
            divisor: 1,
        });
        attrs.push(VertexAttrDesc {
            location: 4,
            binding: 1,
            format: vertex_format::FORMAT_R32G32B32A32_SFLOAT,
            offset: 32,
            stride: ROW_BYTES,
            per_instance: true,
            divisor: 1,
        });
        attrs.push(VertexAttrDesc {
            location: 5,
            binding: 1,
            format: vertex_format::FORMAT_R8G8B8A8_UNORM,
            offset: 48,
            stride: ROW_BYTES,
            per_instance: true,
            divisor: 1,
        });
    }
    if let Some(skin) = skin_offset {
        let end = skin
            .checked_add(8)
            .ok_or(ProtoError::ArithmeticOverflow("skin_offset + 8"))?;
        if end > vertex_stride {
            return Err(ProtoError::InvalidResource(
                "skin_offset + 8 exceeds vertex_stride",
            ));
        }
        attrs.push(VertexAttrDesc {
            location: 6,
            binding: 0,
            format: vertex_format::FORMAT_R8G8B8A8_UINT,
            offset: skin,
            stride: vertex_stride,
            per_instance: false,
            divisor: 1,
        });
        let weights_off = skin
            .checked_add(4)
            .ok_or(ProtoError::ArithmeticOverflow("skin_offset + 4"))?;
        attrs.push(VertexAttrDesc {
            location: 7,
            binding: 0,
            format: vertex_format::FORMAT_R8G8B8A8_UNORM,
            offset: weights_off,
            stride: vertex_stride,
            per_instance: false,
            divisor: 1,
        });
    }
    Ok(attrs)
}

/// Deterministic SHA-256 over the canonical little-endian encoding of a vertex attribute list.
pub fn vertex_layout_hash(attrs: &[VertexAttrDesc]) -> [u8; 32] {
    let mut h = Sha256::new();
    for a in attrs {
        h.update(a.location.to_le_bytes());
        h.update(a.binding.to_le_bytes());
        h.update(a.format.to_le_bytes());
        h.update(a.offset.to_le_bytes());
        h.update(a.stride.to_le_bytes());
        h.update([u8::from(a.per_instance)]);
        h.update(a.divisor.to_le_bytes());
    }
    h.finalize().into()
}

/// Compute SHA-256 over the little-endian bytes of SPIR-V words.
pub fn spirv_words_sha256(words: &[u32]) -> [u8; 32] {
    let mut h = Sha256::new();
    for &w in words {
        h.update(w.to_le_bytes());
    }
    h.finalize().into()
}

/// Compute SHA-256 over the little-endian bytes of compiled ISA dwords.
pub fn compute_code_sha256(code: &[u32]) -> [u8; 32] {
    let mut h = Sha256::new();
    for &w in code {
        h.update(w.to_le_bytes());
    }
    h.finalize().into()
}

/// Validate an MRT output remap table.
///
/// Each logical slot must map to a physical MRT `0..=3` or `0xff` (dropped),
/// and no two logical slots may alias the same physical MRT slot.
pub fn validate_mrt_remap(remap: [u8; 4], stage: ShaderStage) -> Result<()> {
    if stage != ShaderStage::Fragment && remap != DEFAULT_MRT_REMAP {
        return Err(ProtoError::InvalidShader(
            "non-fragment shader must use identity mrt_remap [0,1,2,3]",
        ));
    }
    let mut seen = 0u8;
    for slot in remap {
        if slot == 0xff {
            continue;
        }
        if slot > 3 {
            return Err(ProtoError::InvalidShader(
                "mrt_remap entry must be 0..=3 or 0xff",
            ));
        }
        let bit = 1u8 << slot;
        if (seen & bit) != 0 {
            return Err(ProtoError::InvalidShader(
                "duplicate physical slot in mrt_remap",
            ));
        }
        seen |= bit;
    }
    Ok(())
}

/// Pure-POD mirror of `atrium-rdna4-compiler::Abi`.
///
/// Preserves `gfx10` and `descriptor_table` verbatim across wire serialization
/// and provides checked SGPR and descriptor-table offset arithmetic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShaderAbi {
    pub stage: ShaderStage,
    pub buffers: Vec<(u32, u32)>,
    pub images: Vec<(u32, u32)>,
    pub samplers: Vec<(u32, u32)>,
    pub accel_structs: Vec<(u32, u32)>,
    pub descriptor_arrays: Vec<DescArrayDecl>,
    pub push: bool,
    pub inline_push_dwords: u8,
    pub num_workgroups: bool,
    pub draw_index: bool,
    pub view_index: bool,
    pub descriptor_table: bool,
    pub buffer_sizes: bool,
    pub vertex_buffer_sizes: bool,
    pub vs_params: u8,
    pub gs_prim_export: bool,
    pub gfx10: bool,
    pub vertex_attributes: Vec<VertexAttrDesc>,
}

impl ShaderAbi {
    /// Sorted unique vertex buffer binding indices referenced by `vertex_attributes`.
    pub fn vertex_bindings(&self) -> Vec<u32> {
        let mut b: Vec<u32> = self.vertex_attributes.iter().map(|a| a.binding).collect();
        b.sort_unstable();
        b.dedup();
        b
    }

    /// Number of user SGPRs consumed by push constants (inline dwords or 64-bit pointer).
    pub fn push_user_sgprs_usize(&self) -> usize {
        if self.inline_push_dwords > 0 {
            usize::from(self.inline_push_dwords)
        } else {
            2 * usize::from(self.push)
        }
    }

    /// Number of user SGPRs consumed by buffer/resource addresses.
    pub fn buf_user_sgprs_usize(&self) -> usize {
        if self.descriptor_table {
            2
        } else {
            self.buffers.len().saturating_mul(2)
        }
    }

    /// Number of user SGPRs consumed by buffer/resource addresses as `u8`.
    pub fn buf_user_sgprs(&self) -> u8 {
        u8::try_from(self.buf_user_sgprs_usize()).unwrap_or(u8::MAX)
    }

    /// First user SGPR (`s8` for vertex shaders, `s0` for fragment/compute).
    pub fn user_base(&self) -> u8 {
        if self.stage == ShaderStage::Vertex {
            8
        } else {
            0
        }
    }

    /// SGPRs of the attribute ring descriptor (4 on GFX12 vertex shaders with varyings or `gs_prim_export`).
    pub fn attr_ring_sgprs(&self) -> u8 {
        if !self.gfx10 && (self.vs_params > 0 || self.gs_prim_export) {
            4
        } else {
            0
        }
    }

    /// User SGPRs before buffer/descriptor-table addresses.
    pub fn fixed_user(&self) -> u8 {
        match self.stage {
            ShaderStage::Vertex => 2u8
                .saturating_add(u8::from(self.draw_index))
                .saturating_add(u8::from(self.view_index))
                .saturating_add(self.attr_ring_sgprs()),
            ShaderStage::Fragment => u8::from(self.view_index),
            ShaderStage::Compute => 0,
        }
    }

    /// Total user SGPRs required by this shader ABI.
    pub fn user_sgprs_usize(&self) -> usize {
        usize::from(self.fixed_user())
            .saturating_add(self.buf_user_sgprs_usize())
            .saturating_add(self.push_user_sgprs_usize())
            .saturating_add(3 * usize::from(self.num_workgroups))
            .saturating_add(2 * usize::from(!self.vertex_attributes.is_empty()))
    }

    /// Total user SGPRs as `u8`.
    pub fn user_sgprs(&self) -> u8 {
        u8::try_from(self.user_sgprs_usize()).unwrap_or(u8::MAX)
    }

    /// First user SGPR of the 64-bit descriptor table pointer when `descriptor_table` is true.
    pub fn desc_table_sgpr(&self) -> Option<u8> {
        self.descriptor_table
            .then(|| self.user_base().saturating_add(self.fixed_user()))
    }

    /// Checked byte offset of `buffers[index]` (8-byte `u64` VA) inside the descriptor table.
    pub fn try_desc_buffer_offset(&self, index: usize) -> Result<u32> {
        let bytes = index
            .checked_mul(8)
            .ok_or(ProtoError::ArithmeticOverflow("desc_buffer_offset"))?;
        u32::try_from(bytes).map_err(|_| ProtoError::ArithmeticOverflow("desc_buffer_offset u32"))
    }

    /// Checked byte offset of the first 32-byte `SQ_IMG_RSRC` image entry (32-byte aligned).
    pub fn try_desc_images_base(&self) -> Result<u32> {
        let raw = self.try_desc_buffer_offset(self.buffers.len())?;
        raw.checked_next_multiple_of(32)
            .ok_or(ProtoError::ArithmeticOverflow("desc_images_base"))
    }

    /// Checked byte offset of `images[index]` inside the descriptor table.
    pub fn try_desc_image_offset(&self, index: usize) -> Result<u32> {
        let base = self.try_desc_images_base()?;
        let off = index
            .checked_mul(32)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(ProtoError::ArithmeticOverflow("desc_image_offset"))?;
        base.checked_add(off)
            .ok_or(ProtoError::ArithmeticOverflow("desc_image_offset"))
    }

    /// Checked byte offset of the first 16-byte `SQ_IMG_SAMP` sampler entry (16-byte aligned).
    pub fn try_desc_samplers_base(&self) -> Result<u32> {
        let end = self.try_desc_image_offset(self.images.len())?;
        end.checked_next_multiple_of(16)
            .ok_or(ProtoError::ArithmeticOverflow("desc_samplers_base"))
    }

    /// Checked byte offset of `samplers[index]` inside the descriptor table.
    pub fn try_desc_sampler_offset(&self, index: usize) -> Result<u32> {
        let base = self.try_desc_samplers_base()?;
        let off = index
            .checked_mul(16)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(ProtoError::ArithmeticOverflow("desc_sampler_offset"))?;
        base.checked_add(off)
            .ok_or(ProtoError::ArithmeticOverflow("desc_sampler_offset"))
    }

    /// Checked byte offset of the first 16-byte BVH8 `SQ_IMG_RSRC` entry (16-byte aligned).
    pub fn try_desc_accels_base(&self) -> Result<u32> {
        let end = self.try_desc_sampler_offset(self.samplers.len())?;
        end.checked_next_multiple_of(16)
            .ok_or(ProtoError::ArithmeticOverflow("desc_accels_base"))
    }

    /// Checked byte offset of `accel_structs[index]` inside the descriptor table.
    pub fn try_desc_accel_offset(&self, index: usize) -> Result<u32> {
        let base = self.try_desc_accels_base()?;
        let off = index
            .checked_mul(16)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(ProtoError::ArithmeticOverflow("desc_accel_offset"))?;
        base.checked_add(off)
            .ok_or(ProtoError::ArithmeticOverflow("desc_accel_offset"))
    }

    /// Checked byte offset of the first 16-byte descriptor array header.
    pub fn try_desc_arrays_base(&self) -> Result<u32> {
        let end = self.try_desc_accel_offset(self.accel_structs.len())?;
        end.checked_next_multiple_of(16)
            .ok_or(ProtoError::ArithmeticOverflow("desc_arrays_base"))
    }

    /// Checked byte offset of `descriptor_arrays[index]` inside the descriptor table.
    pub fn try_desc_array_offset(&self, index: usize) -> Result<u32> {
        let base = self.try_desc_arrays_base()?;
        let off = index
            .checked_mul(16)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(ProtoError::ArithmeticOverflow("desc_array_offset"))?;
        base.checked_add(off)
            .ok_or(ProtoError::ArithmeticOverflow("desc_array_offset"))
    }

    /// Checked byte offset of the first `u32` buffer byte size (when `buffer_sizes` is true).
    pub fn try_desc_buffer_sizes_base(&self) -> Result<u32> {
        let end = self.try_desc_array_offset(self.descriptor_arrays.len())?;
        end.checked_next_multiple_of(4)
            .ok_or(ProtoError::ArithmeticOverflow("desc_buffer_sizes_base"))
    }

    /// Checked byte offset of `buffers[index]`'s `u32` byte size inside the descriptor table.
    pub fn try_desc_buffer_size_offset(&self, index: usize) -> Result<u32> {
        let base = self.try_desc_buffer_sizes_base()?;
        let off = index
            .checked_mul(4)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(ProtoError::ArithmeticOverflow("desc_buffer_size_offset"))?;
        base.checked_add(off)
            .ok_or(ProtoError::ArithmeticOverflow("desc_buffer_size_offset"))
    }

    /// Checked total byte size of the descriptor table.
    pub fn try_desc_table_bytes(&self) -> Result<u32> {
        if self.buffer_sizes {
            self.try_desc_buffer_size_offset(self.buffers.len())
        } else {
            self.try_desc_buffer_sizes_base()
        }
    }

    /// SGPR of `gl_BaseVertex` (vertex shaders; `gl_BaseInstance` follows at `+1`).
    pub fn base_vertex_sgpr(&self) -> u8 {
        self.user_base().saturating_add(self.attr_ring_sgprs())
    }

    /// SGPR of `gl_DrawIndex` when `draw_index` is true (`base_vertex_sgpr() + 2`).
    pub fn draw_index_sgpr(&self) -> Option<u8> {
        (self.stage == ShaderStage::Vertex && self.draw_index)
            .then(|| self.base_vertex_sgpr().saturating_add(2))
    }

    /// SGPR of `gl_ViewIndex` when `view_index` is true.
    pub fn view_index_sgpr(&self) -> Option<u8> {
        if !self.view_index {
            return None;
        }
        match self.stage {
            ShaderStage::Vertex => Some(
                self.base_vertex_sgpr()
                    .saturating_add(2)
                    .saturating_add(u8::from(self.draw_index)),
            ),
            ShaderStage::Fragment => Some(self.user_base()),
            ShaderStage::Compute => None,
        }
    }

    /// SGPR holding the address of `buffers[i]` when `!self.descriptor_table`.
    pub fn buffer_sgpr(&self, i: usize) -> u8 {
        let sgpr = usize::from(self.user_base())
            .saturating_add(usize::from(self.fixed_user()))
            .saturating_add(i.saturating_mul(2));
        u8::try_from(sgpr).unwrap_or(u8::MAX)
    }

    /// First user SGPR of push constants (inline dwords or 64-bit `push_va`).
    pub fn push_sgpr(&self) -> Option<u8> {
        self.push.then(|| {
            let sgpr = usize::from(self.user_base())
                .saturating_add(usize::from(self.fixed_user()))
                .saturating_add(self.buf_user_sgprs_usize());
            u8::try_from(sgpr).unwrap_or(u8::MAX)
        })
    }

    /// First user SGPR of `(num_workgroups.x, .y, .z)` when `num_workgroups` is true.
    pub fn num_workgroups_sgpr(&self) -> Option<u8> {
        self.num_workgroups.then(|| {
            let sgpr = usize::from(self.user_base())
                .saturating_add(usize::from(self.fixed_user()))
                .saturating_add(self.buf_user_sgprs_usize())
                .saturating_add(self.push_user_sgprs_usize());
            u8::try_from(sgpr).unwrap_or(u8::MAX)
        })
    }

    /// First user SGPR of the single vertex buffer VA when exactly 1 binding is used and `!vertex_buffer_sizes`.
    pub fn vertex_buffer_sgpr(&self) -> Option<u8> {
        (!self.vertex_buffer_sizes && self.vertex_bindings().len() == 1).then(|| {
            let sgpr = usize::from(self.user_base())
                .saturating_add(usize::from(self.fixed_user()))
                .saturating_add(self.buf_user_sgprs_usize())
                .saturating_add(self.push_user_sgprs_usize());
            u8::try_from(sgpr).unwrap_or(u8::MAX)
        })
    }

    /// First user SGPR of the vertex buffer table when `vertex_buffer_sizes` or `> 1` bindings.
    pub fn vertex_table_sgpr(&self) -> Option<u8> {
        let bindings_len = self.vertex_bindings().len();
        ((self.vertex_buffer_sizes && bindings_len > 0) || bindings_len > 1).then(|| {
            let sgpr = usize::from(self.user_base())
                .saturating_add(usize::from(self.fixed_user()))
                .saturating_add(self.buf_user_sgprs_usize())
                .saturating_add(self.push_user_sgprs_usize());
            u8::try_from(sgpr).unwrap_or(u8::MAX)
        })
    }

    /// SGPRs hardware fills before the shader starts.
    pub fn input_sgprs(&self) -> u8 {
        let sgpr = usize::from(self.user_base())
            .saturating_add(self.user_sgprs_usize())
            .saturating_add(usize::from(self.stage == ShaderStage::Fragment));
        u8::try_from(sgpr).unwrap_or(u8::MAX)
    }

    pub(crate) fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(self.stage as u8)?;
        write_binding_list(w, &self.buffers, "abi.buffers")?;
        write_binding_list(w, &self.images, "abi.images")?;
        write_binding_list(w, &self.samplers, "abi.samplers")?;
        write_binding_list(w, &self.accel_structs, "abi.accel_structs")?;
        w.write_vec_capped(
            &self.descriptor_arrays,
            MAX_SHADER_BINDINGS,
            "abi.descriptor_arrays",
            |w, d| {
                w.write_u32(d.set)?;
                w.write_u32(d.binding)?;
                w.write_u8(d.kind as u8)?;
                w.write_option(&d.max_count, |w, &c| w.write_u32(c))
            },
        )?;
        w.write_bool(self.push)?;
        w.write_u8(self.inline_push_dwords)?;
        w.write_bool(self.num_workgroups)?;
        w.write_bool(self.draw_index)?;
        w.write_bool(self.view_index)?;
        w.write_bool(self.descriptor_table)?;
        w.write_bool(self.buffer_sizes)?;
        w.write_bool(self.vertex_buffer_sizes)?;
        w.write_u8(self.vs_params)?;
        w.write_bool(self.gs_prim_export)?;
        w.write_bool(self.gfx10)?;
        write_vertex_attrs(w, &self.vertex_attributes)
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let stage = ShaderStage::from_u8(r.read_u8()?)?;
        let buffers = read_binding_list(r, "abi.buffers")?;
        let images = read_binding_list(r, "abi.images")?;
        let samplers = read_binding_list(r, "abi.samplers")?;
        let accel_structs = read_binding_list(r, "abi.accel_structs")?;
        let descriptor_arrays =
            r.read_vec_capped(MAX_SHADER_BINDINGS, 10, "abi.descriptor_arrays", |r| {
                let set = r.read_u32()?;
                let binding = r.read_u32()?;
                let kind = DescArrayKind::from_u8(r.read_u8()?)?;
                let max_count = r.read_option(|r| r.read_u32())?;
                Ok(DescArrayDecl {
                    set,
                    binding,
                    kind,
                    max_count,
                })
            })?;
        let push = r.read_bool()?;
        let inline_push_dwords = r.read_u8()?;
        let num_workgroups = r.read_bool()?;
        let draw_index = r.read_bool()?;
        let view_index = r.read_bool()?;
        let descriptor_table = r.read_bool()?;
        let buffer_sizes = r.read_bool()?;
        let vertex_buffer_sizes = r.read_bool()?;
        let vs_params = r.read_u8()?;
        let gs_prim_export = r.read_bool()?;
        let gfx10 = r.read_bool()?;
        let vertex_attributes = read_vertex_attrs(r)?;
        Ok(Self {
            stage,
            buffers,
            images,
            samplers,
            accel_structs,
            descriptor_arrays,
            push,
            inline_push_dwords,
            num_workgroups,
            draw_index,
            view_index,
            descriptor_table,
            buffer_sizes,
            vertex_buffer_sizes,
            vs_params,
            gs_prim_export,
            gfx10,
            vertex_attributes,
        })
    }
}

/// Complete hardware-programming metadata for a compiled shader binary.
///
/// Contains all seven fragment-stage hardware flags extracted at compile time
/// so the native GPU executor never parses SPIR-V or GIR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShaderManifest {
    pub target: ShaderTarget,
    pub stage: ShaderStage,
    pub code_len_dwords: u32,
    pub code_sha256: [u8; 32],
    pub source_spirv_sha256: [u8; 32],
    pub mrt_remap: [u8; 4],
    pub vgprs: u32,
    pub sgprs: u32,
    pub lds_bytes: u32,
    pub scratch_dwords: u32,
    pub local_size: [u32; 3],
    pub uses_barrier: bool,
    pub wave64_safe: bool,
    pub ps_input_ena: u32,
    pub exports: Vec<(u8, u8)>,
    pub vs_params: Vec<u32>,
    pub ps_inputs: Vec<(u32, VaryingInterp)>,
    pub ps_primitive_id: bool,
    pub gs_prim_export: bool,
    pub ps_uses_kill: bool,
    pub ps_early_fragment_tests: bool,
    pub ps_writes_depth: bool,
    pub ps_writes_sample_mask: bool,
    pub ps_writes_memory: bool,
    pub ps_f32_output_mask: u8,
    pub ps_col_export_comps: [u8; 4],
    pub abi: ShaderAbi,
}

impl ShaderManifest {
    pub(crate) fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(self.target as u8)?;
        w.write_u8(self.stage as u8)?;
        w.write_u32(self.code_len_dwords)?;
        w.write_raw(&self.code_sha256)?;
        w.write_raw(&self.source_spirv_sha256)?;
        w.write_raw(&self.mrt_remap)?;
        w.write_u32(self.vgprs)?;
        w.write_u32(self.sgprs)?;
        w.write_u32(self.lds_bytes)?;
        w.write_u32(self.scratch_dwords)?;
        w.write_u32(self.local_size[0])?;
        w.write_u32(self.local_size[1])?;
        w.write_u32(self.local_size[2])?;
        w.write_bool(self.uses_barrier)?;
        w.write_bool(self.wave64_safe)?;
        w.write_u32(self.ps_input_ena)?;
        w.write_vec_capped(&self.exports, MAX_SHADER_EXPORTS, "manifest.exports", |w, &(t, m)| {
            w.write_u8(t)?;
            w.write_u8(m)
        })?;
        w.write_vec_capped(&self.vs_params, MAX_VARYINGS, "manifest.vs_params", |w, &loc| {
            w.write_u32(loc)
        })?;
        w.write_vec_capped(
            &self.ps_inputs,
            MAX_VARYINGS,
            "manifest.ps_inputs",
            |w, &(loc, interp)| {
                w.write_u32(loc)?;
                w.write_u8(interp as u8)
            },
        )?;
        w.write_bool(self.ps_primitive_id)?;
        w.write_bool(self.gs_prim_export)?;
        w.write_bool(self.ps_uses_kill)?;
        w.write_bool(self.ps_early_fragment_tests)?;
        w.write_bool(self.ps_writes_depth)?;
        w.write_bool(self.ps_writes_sample_mask)?;
        w.write_bool(self.ps_writes_memory)?;
        w.write_u8(self.ps_f32_output_mask)?;
        w.write_raw(&self.ps_col_export_comps)?;
        self.abi.encode(w)
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let target = ShaderTarget::from_u8(r.read_u8()?)?;
        let stage = ShaderStage::from_u8(r.read_u8()?)?;
        let code_len_dwords = r.read_u32()?;
        let code_sha256 = r.read_fixed::<32>()?;
        let source_spirv_sha256 = r.read_fixed::<32>()?;
        let mrt_remap = r.read_fixed::<4>()?;
        let vgprs = r.read_u32()?;
        let sgprs = r.read_u32()?;
        let lds_bytes = r.read_u32()?;
        let scratch_dwords = r.read_u32()?;
        let local_size = [r.read_u32()?, r.read_u32()?, r.read_u32()?];
        let uses_barrier = r.read_bool()?;
        let wave64_safe = r.read_bool()?;
        let ps_input_ena = r.read_u32()?;
        let exports = r.read_vec_capped(MAX_SHADER_EXPORTS, 2, "manifest.exports", |r| {
            Ok((r.read_u8()?, r.read_u8()?))
        })?;
        let vs_params = r.read_vec_capped(MAX_VARYINGS, 4, "manifest.vs_params", |r| r.read_u32())?;
        let ps_inputs = r.read_vec_capped(MAX_VARYINGS, 5, "manifest.ps_inputs", |r| {
            let loc = r.read_u32()?;
            let interp = VaryingInterp::from_u8(r.read_u8()?)?;
            Ok((loc, interp))
        })?;
        let ps_primitive_id = r.read_bool()?;
        let gs_prim_export = r.read_bool()?;
        let ps_uses_kill = r.read_bool()?;
        let ps_early_fragment_tests = r.read_bool()?;
        let ps_writes_depth = r.read_bool()?;
        let ps_writes_sample_mask = r.read_bool()?;
        let ps_writes_memory = r.read_bool()?;
        let ps_f32_output_mask = r.read_u8()?;
        let ps_col_export_comps = r.read_fixed::<4>()?;
        let abi = ShaderAbi::decode(r)?;
        Ok(Self {
            target,
            stage,
            code_len_dwords,
            code_sha256,
            source_spirv_sha256,
            mrt_remap,
            vgprs,
            sgprs,
            lds_bytes,
            scratch_dwords,
            local_size,
            uses_barrier,
            wave64_safe,
            ps_input_ena,
            exports,
            vs_params,
            ps_inputs,
            ps_primitive_id,
            gs_prim_export,
            ps_uses_kill,
            ps_early_fragment_tests,
            ps_writes_depth,
            ps_writes_sample_mask,
            ps_writes_memory,
            ps_f32_output_mask,
            ps_col_export_comps,
            abi,
        })
    }
}

/// A compiled RDNA2/RDNA4 machine-code binary paired with its validated manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledShader {
    pub manifest: ShaderManifest,
    pub code: Vec<u32>,
    /// Per-boot HMAC-SHA256 provenance tag computed by `atrium-shader-compile`
    /// over `(ATTESTATION_DOMAIN || manifest || code)` and verified by
    /// `atrium-gpu-native-executor` before loading `ShaderRef::Compiled`.
    /// Zeroed for read-only AOT archive entries (`ShaderRef::SystemAot`) and
    /// executor-owned on-disk cache entries.
    pub attestation_mac: [u8; ATTESTATION_MAC_BYTES],
}

impl CompiledShader {
    /// Enforce every hardware, ABI, digest, and stage invariant before mapping
    /// shader code under GPU W^X (`BIND_READONLY | BIND_EXEC`).
    pub fn validate(&self, expected_target: Option<ShaderTarget>) -> Result<()> {
        let m = &self.manifest;
        let abi = &m.abi;

        if let Some(exp) = expected_target {
            if m.target != exp {
                return Err(ProtoError::InvalidShader("shader target mismatch"));
            }
        }
        if m.stage != abi.stage {
            return Err(ProtoError::InvalidShader("manifest stage != abi stage"));
        }
        if abi.gfx10 != m.target.is_gfx10() {
            return Err(ProtoError::InvalidShader(
                "abi.gfx10 does not match manifest target",
            ));
        }
        validate_mrt_remap(m.mrt_remap, m.stage)?;

        if self.code.is_empty() {
            return Err(ProtoError::InvalidShader("empty shader binary"));
        }
        if self.code.len() > MAX_BINARY_DWORDS {
            return Err(ProtoError::CapExceeded {
                what: "shader code dwords",
                got: self.code.len() as u64,
                max: MAX_BINARY_DWORDS as u64,
            });
        }
        if (m.code_len_dwords as usize) != self.code.len() {
            return Err(ProtoError::InvalidShader(
                "manifest.code_len_dwords != code.len()",
            ));
        }
        if compute_code_sha256(&self.code) != m.code_sha256 {
            return Err(ProtoError::ChecksumMismatch("shader code_sha256"));
        }

        if m.vgprs == 0 || m.vgprs > MAX_VGPRS {
            return Err(ProtoError::InvalidShader("vgprs out of 1..=256"));
        }
        if m.sgprs == 0 || m.sgprs > MAX_SGPRS {
            return Err(ProtoError::InvalidShader("sgprs out of 1..=106"));
        }
        if m.sgprs < u32::from(abi.input_sgprs()) {
            return Err(ProtoError::InvalidShader(
                "sgprs is less than abi.input_sgprs()",
            ));
        }
        if m.lds_bytes > MAX_LDS_BYTES {
            return Err(ProtoError::CapExceeded {
                what: "lds_bytes",
                got: u64::from(m.lds_bytes),
                max: u64::from(MAX_LDS_BYTES),
            });
        }
        if m.scratch_dwords > MAX_SCRATCH_DWORDS {
            return Err(ProtoError::CapExceeded {
                what: "scratch_dwords",
                got: u64::from(m.scratch_dwords),
                max: u64::from(MAX_SCRATCH_DWORDS),
            });
        }

        if abi.inline_push_dwords > MAX_INLINE_PUSH_DWORDS {
            return Err(ProtoError::InvalidShader("inline_push_dwords > 8"));
        }
        if abi.inline_push_dwords > 0 && !abi.push {
            return Err(ProtoError::InvalidShader(
                "inline_push_dwords > 0 requires abi.push = true",
            ));
        }
        if abi.user_sgprs_usize() > MAX_USER_SGPRS {
            return Err(ProtoError::CapExceeded {
                what: "user_sgprs",
                got: abi.user_sgprs_usize() as u64,
                max: MAX_USER_SGPRS as u64,
            });
        }

        for (list_len, what) in [
            (abi.buffers.len(), "abi.buffers"),
            (abi.images.len(), "abi.images"),
            (abi.samplers.len(), "abi.samplers"),
            (abi.accel_structs.len(), "abi.accel_structs"),
            (abi.descriptor_arrays.len(), "abi.descriptor_arrays"),
        ] {
            if list_len > MAX_SHADER_BINDINGS {
                return Err(ProtoError::CapExceeded {
                    what,
                    got: list_len as u64,
                    max: MAX_SHADER_BINDINGS as u64,
                });
            }
        }

        let requires_desc_table = !abi.images.is_empty()
            || !abi.samplers.is_empty()
            || !abi.accel_structs.is_empty()
            || !abi.descriptor_arrays.is_empty()
            || abi.buffer_sizes;
        if requires_desc_table && !abi.descriptor_table {
            return Err(ProtoError::InvalidShader(
                "shader uses table resources but abi.descriptor_table is false",
            ));
        }

        let desc_bytes = abi.try_desc_table_bytes()?;
        if desc_bytes > MAX_DESC_TABLE_BYTES {
            return Err(ProtoError::CapExceeded {
                what: "desc_table_bytes",
                got: u64::from(desc_bytes),
                max: u64::from(MAX_DESC_TABLE_BYTES),
            });
        }

        if abi.vertex_attributes.len() > MAX_VERTEX_ATTRS {
            return Err(ProtoError::CapExceeded {
                what: "abi.vertex_attributes",
                got: abi.vertex_attributes.len() as u64,
                max: MAX_VERTEX_ATTRS as u64,
            });
        }
        if m.stage != ShaderStage::Vertex && !abi.vertex_attributes.is_empty() {
            return Err(ProtoError::InvalidShader(
                "only vertex shaders may declare vertex_attributes",
            ));
        }
        validate_vertex_attrs(&abi.vertex_attributes)?;

        if m.exports.len() > MAX_SHADER_EXPORTS {
            return Err(ProtoError::CapExceeded {
                what: "manifest.exports",
                got: m.exports.len() as u64,
                max: MAX_SHADER_EXPORTS as u64,
            });
        }
        for &(tgt, mask) in &m.exports {
            if mask > 0x0f {
                return Err(ProtoError::InvalidShader("export component mask > 0x0f"));
            }
            // 0..=7: MRT0..7, 8: MRTZ, 9: GFX10.3-only NULL, 12..=15: POS0..3, 20: PRIM, 32..=63: PARAM0..31
            let valid_tgt = match tgt {
                9 => m.target.is_gfx10(),
                0..=8 | 12..=15 | 20 | 32..=63 => true,
                _ => false,
            };
            if !valid_tgt {
                return Err(ProtoError::InvalidShader("invalid export target id"));
            }
        }

        match m.stage {
            ShaderStage::Vertex => {
                if !m.ps_inputs.is_empty()
                    || m.ps_primitive_id
                    || m.ps_uses_kill
                    || m.ps_early_fragment_tests
                    || m.ps_writes_depth
                    || m.ps_writes_sample_mask
                    || m.ps_writes_memory
                    || m.ps_input_ena != 0
                    || m.ps_f32_output_mask != 0
                    || m.ps_col_export_comps != [0; 4]
                    || abi.num_workgroups
                {
                    return Err(ProtoError::InvalidShader(
                        "vertex shader contains fragment/compute-only flags",
                    ));
                }
                if m.vs_params.len() > MAX_VARYINGS {
                    return Err(ProtoError::CapExceeded {
                        what: "manifest.vs_params",
                        got: m.vs_params.len() as u64,
                        max: MAX_VARYINGS as u64,
                    });
                }
                if m.vs_params.len() != usize::from(abi.vs_params) {
                    return Err(ProtoError::InvalidShader(
                        "manifest.vs_params.len() != abi.vs_params",
                    ));
                }
                for (i, &loc) in m.vs_params.iter().enumerate() {
                    if m.vs_params[..i].contains(&loc) {
                        return Err(ProtoError::InvalidShader(
                            "duplicate location in manifest.vs_params",
                        ));
                    }
                }
                if m.gs_prim_export != abi.gs_prim_export {
                    return Err(ProtoError::InvalidShader(
                        "manifest.gs_prim_export != abi.gs_prim_export",
                    ));
                }
                if m.target.is_gfx10() && m.gs_prim_export {
                    return Err(ProtoError::InvalidShader(
                        "gs_prim_export is unsupported on gfx1036",
                    ));
                }
            }
            ShaderStage::Fragment => {
                if !m.vs_params.is_empty()
                    || abi.vs_params != 0
                    || m.gs_prim_export
                    || abi.gs_prim_export
                    || abi.draw_index
                    || abi.num_workgroups
                    || abi.vertex_buffer_sizes
                {
                    return Err(ProtoError::InvalidShader(
                        "fragment shader contains vertex/compute-only flags",
                    ));
                }
                if m.ps_inputs.len() > MAX_VARYINGS {
                    return Err(ProtoError::CapExceeded {
                        what: "manifest.ps_inputs",
                        got: m.ps_inputs.len() as u64,
                        max: MAX_VARYINGS as u64,
                    });
                }
                for (i, &(loc, _)) in m.ps_inputs.iter().enumerate() {
                    if m.ps_inputs[..i].iter().any(|&(prev, _)| prev == loc) {
                        return Err(ProtoError::InvalidShader(
                            "duplicate location in manifest.ps_inputs",
                        ));
                    }
                }
                if !m.ps_col_export_comps.iter().all(|&c| c <= 4) {
                    return Err(ProtoError::InvalidShader(
                        "ps_col_export_comps component count > 4",
                    ));
                }
            }
            ShaderStage::Compute => {
                if !m.exports.is_empty()
                    || !m.vs_params.is_empty()
                    || !m.ps_inputs.is_empty()
                    || abi.vs_params != 0
                    || m.gs_prim_export
                    || abi.gs_prim_export
                    || m.ps_primitive_id
                    || m.ps_uses_kill
                    || m.ps_early_fragment_tests
                    || m.ps_writes_depth
                    || m.ps_writes_sample_mask
                    || m.ps_writes_memory
                    || m.ps_input_ena != 0
                    || m.ps_f32_output_mask != 0
                    || m.ps_col_export_comps != [0; 4]
                    || abi.draw_index
                    || abi.view_index
                    || abi.vertex_buffer_sizes
                {
                    return Err(ProtoError::InvalidShader(
                        "compute shader contains graphics-only flags",
                    ));
                }
                let [lx, ly, lz] = m.local_size;
                if lx == 0 || ly == 0 || lz == 0 {
                    return Err(ProtoError::InvalidShader(
                        "compute local_size component must be >= 1",
                    ));
                }
                let threads = lx
                    .checked_mul(ly)
                    .and_then(|v| v.checked_mul(lz))
                    .ok_or(ProtoError::ArithmeticOverflow("compute local_size product"))?;
                if threads > MAX_WORKGROUP_THREADS {
                    return Err(ProtoError::CapExceeded {
                        what: "compute workgroup threads",
                        got: u64::from(threads),
                        max: u64::from(MAX_WORKGROUP_THREADS),
                    });
                }
            }
        }
        Ok(())
    }

    /// Encode the canonical `(manifest || code)` payload without `attestation_mac`.
    ///
    /// Used both as the domain-separated HMAC-SHA256 input and as the
    /// boot-independent key/body for executor-owned on-disk shader caches.
    pub fn encode_unauthenticated_bytes(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        self.manifest.encode(&mut w)?;
        w.write_vec_capped(&self.code, MAX_BINARY_DWORDS, "shader.code", |w, &dw| {
            w.write_u32(dw)
        })?;
        Ok(w.into_bytes())
    }

    /// Compute the per-boot HMAC-SHA256 provenance tag over `(domain || manifest || code)`.
    pub fn compute_attestation_mac(
        &self,
        key: &[u8; ATTESTATION_KEY_BYTES],
    ) -> Result<[u8; ATTESTATION_MAC_BYTES]> {
        let body = self.encode_unauthenticated_bytes()?;
        let mut msg = Vec::with_capacity(ATTESTATION_DOMAIN.len() + body.len());
        msg.extend_from_slice(ATTESTATION_DOMAIN);
        msg.extend_from_slice(&body);
        Ok(hmac_sha256(key, &msg))
    }

    /// Populate `self.attestation_mac` with the HMAC-SHA256 tag for `key`.
    pub fn sign(&mut self, key: &[u8; ATTESTATION_KEY_BYTES]) -> Result<()> {
        self.attestation_mac = self.compute_attestation_mac(key)?;
        Ok(())
    }

    /// Verify `self.attestation_mac` in constant time against `key`.
    ///
    /// Fails closed on any mismatch or all-zero tag.
    pub fn verify_attestation(&self, key: &[u8; ATTESTATION_KEY_BYTES]) -> Result<()> {
        if ct_eq_32(&self.attestation_mac, &[0u8; ATTESTATION_MAC_BYTES]) {
            return Err(ProtoError::ChecksumMismatch("shader attestation_mac"));
        }
        let expected = self.compute_attestation_mac(key)?;
        if !ct_eq_32(&self.attestation_mac, &expected) {
            return Err(ProtoError::ChecksumMismatch("shader attestation_mac"));
        }
        Ok(())
    }

    /// Compute the generation-bound HMAC-SHA256 tag over
    /// `(ATTESTATION_DOMAIN_GEN || key_gen_le || manifest || code)`.
    /// When `key_gen == 0`, delegates to the v1 domain (`compute_attestation_mac`).
    pub fn compute_attestation_mac_with_gen(
        &self,
        key: &[u8; ATTESTATION_KEY_BYTES],
        key_gen: u64,
    ) -> Result<[u8; ATTESTATION_MAC_BYTES]> {
        if key_gen == 0 {
            return self.compute_attestation_mac(key);
        }
        let body = self.encode_unauthenticated_bytes()?;
        let mut msg = Vec::with_capacity(ATTESTATION_DOMAIN_GEN.len() + 8 + body.len());
        msg.extend_from_slice(ATTESTATION_DOMAIN_GEN);
        msg.extend_from_slice(&key_gen.to_le_bytes());
        msg.extend_from_slice(&body);
        Ok(hmac_sha256(key, &msg))
    }

    /// Populate `self.attestation_mac` with the generation-bound HMAC-SHA256 tag.
    pub fn sign_with_gen(
        &mut self,
        key: &[u8; ATTESTATION_KEY_BYTES],
        key_gen: u64,
    ) -> Result<()> {
        self.attestation_mac = self.compute_attestation_mac_with_gen(key, key_gen)?;
        Ok(())
    }

    /// Verify `self.attestation_mac` in constant time against `(key, key_gen)`.
    pub fn verify_attestation_with_gen(
        &self,
        key: &[u8; ATTESTATION_KEY_BYTES],
        key_gen: u64,
    ) -> Result<()> {
        if ct_eq_32(&self.attestation_mac, &[0u8; ATTESTATION_MAC_BYTES]) {
            return Err(ProtoError::ChecksumMismatch("shader attestation_mac"));
        }
        let expected = self.compute_attestation_mac_with_gen(key, key_gen)?;
        if !ct_eq_32(&self.attestation_mac, &expected) {
            return Err(ProtoError::ChecksumMismatch("shader attestation_mac"));
        }
        Ok(())
    }

    /// Return a clone with `attestation_mac` zeroed (for persistent executor-owned disk caches).
    pub fn without_attestation(&self) -> Self {
        let mut copy = self.clone();
        copy.attestation_mac = [0u8; ATTESTATION_MAC_BYTES];
        copy
    }

    /// Encode this `CompiledShader` into a standalone byte vector.
    pub fn encode_bytes(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        self.encode(&mut w)?;
        Ok(w.into_bytes())
    }

    /// Decode a standalone `CompiledShader` byte vector (enforces exact EOF).
    pub fn decode_bytes(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes);
        let cs = Self::decode(&mut r)?;
        r.ensure_eof()?;
        Ok(cs)
    }

    pub(crate) fn encode(&self, w: &mut Writer) -> Result<()> {
        self.manifest.encode(w)?;
        w.write_vec_capped(&self.code, MAX_BINARY_DWORDS, "shader.code", |w, &dw| {
            w.write_u32(dw)
        })?;
        w.write_raw(&self.attestation_mac)
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let manifest = ShaderManifest::decode(r)?;
        let code = r.read_vec_capped(MAX_BINARY_DWORDS, 4, "shader.code", |r| r.read_u32())?;
        let attestation_mac = r.read_fixed::<ATTESTATION_MAC_BYTES>()?;
        Ok(Self {
            manifest,
            code,
            attestation_mac,
        })
    }
}

/// Executor wire shader reference.
///
/// Raw SPIR-V is structurally unrepresentable in `ShaderRef` and therefore
/// cannot be sent over the executor wire protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShaderRef {
    /// Pre-compiled system shader resolved from the executor's read-only AOT archive.
    SystemAot(SystemShaderId),
    /// Pre-compiled shader emitted by the one-shot `atrium-shader-compile` jail (key_gen = 0).
    Compiled(Box<CompiledShader>),
    /// Generation-tagged compiled shader (`key_gen >= 1`) emitted by `atrium-shader-compile`
    /// under `gpu-brokerd` (`docs/spec/gpu-brokerd.md` §5.2.3).
    CompiledGen {
        key_gen: u64,
        shader: Box<CompiledShader>,
    },
    /// Reference to a previously HMAC-verified app shader persisted in the
    /// executor's own persona-key-group cache, keyed by source SPIR-V hash,
    /// vertex layout hash, MRT remap, and compiler version (Finding 3).
    CachedSource {
        source_spirv_sha256: [u8; 32],
        vertex_layout_hash: [u8; 32],
        mrt_remap: [u8; 4],
        compiler_version: u32,
    },
}

impl ShaderRef {
    pub(crate) fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            ShaderRef::SystemAot(id) => {
                if id.0 == 0 {
                    return Err(ProtoError::InvalidShader(
                        "SystemShaderId must be 1-based (>= 1)",
                    ));
                }
                w.write_u8(1)?;
                w.write_u16(id.0)
            }
            ShaderRef::Compiled(cs) => {
                w.write_u8(2)?;
                cs.encode(w)
            }
            ShaderRef::CompiledGen { key_gen, shader } => {
                if *key_gen == 0 {
                    return Err(ProtoError::InvalidShader(
                        "CompiledGen key_gen must be non-zero (>= 1)",
                    ));
                }
                w.write_u8(3)?;
                w.write_u64(*key_gen)?;
                shader.encode(w)
            }
            ShaderRef::CachedSource {
                source_spirv_sha256,
                vertex_layout_hash,
                mrt_remap,
                compiler_version,
            } => {
                if *compiler_version == 0 {
                    return Err(ProtoError::InvalidShader(
                        "CachedSource compiler_version must be non-zero",
                    ));
                }
                w.write_u8(4)?;
                w.write_raw(source_spirv_sha256)?;
                w.write_raw(vertex_layout_hash)?;
                w.write_raw(mrt_remap)?;
                w.write_u32(*compiler_version)
            }
        }
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        match r.read_u8()? {
            1 => {
                let id = r.read_u16()?;
                if id == 0 {
                    return Err(ProtoError::InvalidShader(
                        "SystemShaderId must be 1-based (>= 1)",
                    ));
                }
                Ok(ShaderRef::SystemAot(SystemShaderId(id)))
            }
            2 => Ok(ShaderRef::Compiled(Box::new(CompiledShader::decode(r)?))),
            3 => {
                let key_gen = r.read_u64()?;
                if key_gen == 0 {
                    return Err(ProtoError::InvalidShader(
                        "CompiledGen key_gen must be non-zero (>= 1)",
                    ));
                }
                Ok(ShaderRef::CompiledGen {
                    key_gen,
                    shader: Box::new(CompiledShader::decode(r)?),
                })
            }
            4 => {
                let source_spirv_sha256 = r.read_fixed::<32>()?;
                let vertex_layout_hash = r.read_fixed::<32>()?;
                let mrt_remap = r.read_fixed::<4>()?;
                let compiler_version = r.read_u32()?;
                if compiler_version == 0 {
                    return Err(ProtoError::InvalidShader(
                        "CachedSource compiler_version must be non-zero",
                    ));
                }
                Ok(ShaderRef::CachedSource {
                    source_spirv_sha256,
                    vertex_layout_hash,
                    mrt_remap,
                    compiler_version,
                })
            }
            other => Err(ProtoError::InvalidTag {
                what: "ShaderRef",
                value: u32::from(other),
            }),
        }
    }
}

/// Request sent on stdin to the isolated `atrium-shader-compile --stdio` jail.
///
/// NEVER part of `wire::Request` (the native GPU executor never receives SPIR-V).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileRequest {
    pub target: ShaderTarget,
    pub stage: ShaderStage,
    pub vertex_attrs: Vec<VertexAttrDesc>,
    /// For `Vertex`: requests `gs_prim_export` (per-primitive `PrimitiveId` attribute export).
    pub ps_primitive_id: bool,
    /// For `Fragment`: requests Wave64 PS when safe (auto-falls back to Wave32 if unsafe).
    pub ps_wave64: bool,
    /// For `Fragment`: physical MRT remap (`[0, 1, 2, 3]` default; `0xff` drops a logical slot).
    pub mrt_remap: [u8; 4],
    /// Raw SPIR-V words (`1..=MAX_SPIRV_WORDS`, `spirv_words[0] == 0x07230203`).
    pub spirv_words: Vec<u32>,
}

impl CompileRequest {
    /// Validate framing-level bounds and invariants on a compiler request.
    pub fn validate(&self) -> Result<()> {
        if self.stage != ShaderStage::Vertex && !self.vertex_attrs.is_empty() {
            return Err(ProtoError::InvalidShader(
                "only vertex compile requests may specify vertex_attrs",
            ));
        }
        if self.vertex_attrs.len() > MAX_VERTEX_ATTRS {
            return Err(ProtoError::CapExceeded {
                what: "compile_request.vertex_attrs",
                got: self.vertex_attrs.len() as u64,
                max: MAX_VERTEX_ATTRS as u64,
            });
        }
        validate_vertex_attrs(&self.vertex_attrs)?;
        validate_mrt_remap(self.mrt_remap, self.stage)?;
        if self.spirv_words.is_empty() {
            return Err(ProtoError::InvalidShader("empty spirv_words"));
        }
        if self.spirv_words.len() > MAX_SPIRV_WORDS {
            return Err(ProtoError::CapExceeded {
                what: "compile_request.spirv_words",
                got: self.spirv_words.len() as u64,
                max: MAX_SPIRV_WORDS as u64,
            });
        }
        if self.spirv_words.first().copied() != Some(SPIRV_MAGIC_WORD) {
            return Err(ProtoError::InvalidShader("bad SPIR-V magic word"));
        }
        Ok(())
    }
}

/// Response emitted on stdout by the isolated `atrium-shader-compile --stdio` jail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileResponse {
    Ok(Box<CompiledShader>),
    /// Generation-tagged compiled shader (`key_gen >= 1`) attested with the
    /// broker's per-boot HMAC key generation (`key[32] || key_gen_le[8]`).
    OkGen {
        key_gen: u64,
        shader: Box<CompiledShader>,
    },
    Err(String),
}

fn encode_compile_ipc_frame(payload: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    if payload.len() > max_bytes {
        return Err(ProtoError::FrameTooLarge {
            len: u32::try_from(payload.len()).unwrap_or(u32::MAX),
            max: max_bytes as u32,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| ProtoError::FrameTooLarge {
        len: u32::MAX,
        max: max_bytes as u32,
    })?;
    let total = COMPILE_IPC_HEADER_BYTES
        .checked_add(payload.len())
        .ok_or(ProtoError::ArithmeticOverflow("compile ipc frame length"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&COMPILE_IPC_MAGIC);
    out.extend_from_slice(&COMPILE_IPC_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn decode_compile_ipc_header(hdr: &[u8], max_bytes: usize) -> Result<usize> {
    if hdr.len() < COMPILE_IPC_HEADER_BYTES {
        return Err(ProtoError::Truncated {
            needed: COMPILE_IPC_HEADER_BYTES,
            remaining: hdr.len(),
        });
    }
    let magic: [u8; 4] = hdr
        .get(0..4)
        .and_then(|s| s.try_into().ok())
        .ok_or(ProtoError::Truncated {
            needed: 4,
            remaining: hdr.len(),
        })?;
    if magic != COMPILE_IPC_MAGIC {
        return Err(ProtoError::BadMagic(magic));
    }
    let version = u16::from_le_bytes(
        hdr.get(4..6)
            .and_then(|s| s.try_into().ok())
            .ok_or(ProtoError::Truncated {
                needed: 6,
                remaining: hdr.len(),
            })?,
    );
    if version != COMPILE_IPC_VERSION {
        return Err(ProtoError::UnsupportedVersion(version));
    }
    let reserved = u16::from_le_bytes(
        hdr.get(6..8)
            .and_then(|s| s.try_into().ok())
            .ok_or(ProtoError::Truncated {
                needed: 8,
                remaining: hdr.len(),
            })?,
    );
    if reserved != 0 {
        return Err(ProtoError::InvalidTag {
            what: "compile_ipc reserved",
            value: u32::from(reserved),
        });
    }
    let len = u32::from_le_bytes(
        hdr.get(8..12)
            .and_then(|s| s.try_into().ok())
            .ok_or(ProtoError::Truncated {
                needed: 12,
                remaining: hdr.len(),
            })?,
    );
    if (len as usize) > max_bytes {
        return Err(ProtoError::FrameTooLarge {
            len,
            max: max_bytes as u32,
        });
    }
    Ok(len as usize)
}

/// Encode a `CompileRequest` into an `ASCC`-framed byte vector.
pub fn encode_compile_request(req: &CompileRequest) -> Result<Vec<u8>> {
    req.validate()?;
    let mut w = Writer::with_max_bytes(MAX_COMPILE_REQUEST_BYTES);
    w.write_u8(req.target as u8)?;
    w.write_u8(req.stage as u8)?;
    write_vertex_attrs(&mut w, &req.vertex_attrs)?;
    w.write_bool(req.ps_primitive_id)?;
    w.write_bool(req.ps_wave64)?;
    w.write_raw(&req.mrt_remap)?;
    w.write_vec_capped(
        &req.spirv_words,
        MAX_SPIRV_WORDS,
        "compile_request.spirv_words",
        |w, &word| w.write_u32(word),
    )?;
    encode_compile_ipc_frame(w.as_slice(), MAX_COMPILE_REQUEST_BYTES)
}

/// Decode an `ASCC`-framed `CompileRequest` slice (enforces exact length and invariants).
pub fn decode_compile_request(frame: &[u8]) -> Result<CompileRequest> {
    let payload_len = decode_compile_ipc_header(frame, MAX_COMPILE_REQUEST_BYTES)?;
    let expected = COMPILE_IPC_HEADER_BYTES
        .checked_add(payload_len)
        .ok_or(ProtoError::ArithmeticOverflow("compile request total"))?;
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
        .get(COMPILE_IPC_HEADER_BYTES..expected)
        .ok_or(ProtoError::Truncated {
            needed: expected,
            remaining: frame.len(),
        })?;
    decode_compile_request_payload(payload)
}

fn decode_compile_request_payload(payload: &[u8]) -> Result<CompileRequest> {
    let mut r = Reader::new(payload);
    let target = ShaderTarget::from_u8(r.read_u8()?)?;
    let stage = ShaderStage::from_u8(r.read_u8()?)?;
    let vertex_attrs = read_vertex_attrs(&mut r)?;
    let ps_primitive_id = r.read_bool()?;
    let ps_wave64 = r.read_bool()?;
    let mrt_remap = r.read_fixed::<4>()?;
    let spirv_words = r.read_vec_capped(
        MAX_SPIRV_WORDS,
        4,
        "compile_request.spirv_words",
        |r| r.read_u32(),
    )?;
    r.ensure_eof()?;
    let req = CompileRequest {
        target,
        stage,
        vertex_attrs,
        ps_primitive_id,
        ps_wave64,
        mrt_remap,
        spirv_words,
    };
    req.validate()?;
    Ok(req)
}

fn ensure_stream_eof<R: Read>(r: &mut R) -> Result<()> {
    let mut extra = [0u8; 1];
    loop {
        match r.read(&mut extra) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(ProtoError::TrailingBytes(1)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(ProtoError::from(e)),
        }
    }
}

/// Read one bounded `ASCC`-framed `CompileRequest` from a stream (`stdin`), rejecting trailing bytes.
pub fn read_compile_request<R: Read>(r: &mut R) -> Result<CompileRequest> {
    let mut hdr = [0u8; COMPILE_IPC_HEADER_BYTES];
    r.read_exact(&mut hdr)?;
    let payload_len = decode_compile_ipc_header(&hdr, MAX_COMPILE_REQUEST_BYTES)?;
    let mut payload = vec![0u8; payload_len];
    if !payload.is_empty() {
        r.read_exact(&mut payload)?;
    }
    ensure_stream_eof(r)?;
    decode_compile_request_payload(&payload)
}

/// Write one bounded `ASCC`-framed `CompileRequest` to a stream.
pub fn write_compile_request<W: Write>(w: &mut W, req: &CompileRequest) -> Result<()> {
    let bytes = encode_compile_request(req)?;
    w.write_all(&bytes)?;
    Ok(())
}

/// Encode a `CompileResponse` into an `ASCC`-framed byte vector.
pub fn encode_compile_response(resp: &CompileResponse) -> Result<Vec<u8>> {
    let mut w = Writer::with_max_bytes(MAX_COMPILE_RESPONSE_BYTES);
    match resp {
        CompileResponse::Ok(cs) => {
            w.write_u8(1)?;
            cs.encode(&mut w)?;
        }
        CompileResponse::OkGen { key_gen, shader } => {
            if *key_gen == 0 {
                return Err(ProtoError::InvalidShader(
                    "CompileResponse::OkGen key_gen must be non-zero (>= 1)",
                ));
            }
            w.write_u8(2)?;
            w.write_u64(*key_gen)?;
            shader.encode(&mut w)?;
        }
        CompileResponse::Err(msg) => {
            w.write_u8(0)?;
            w.write_string_capped(msg, MAX_STRING_BYTES, "compile_response.err")?;
        }
    }
    encode_compile_ipc_frame(w.as_slice(), MAX_COMPILE_RESPONSE_BYTES)
}

/// Decode an `ASCC`-framed `CompileResponse` slice (enforces exact length).
pub fn decode_compile_response(frame: &[u8]) -> Result<CompileResponse> {
    let payload_len = decode_compile_ipc_header(frame, MAX_COMPILE_RESPONSE_BYTES)?;
    let expected = COMPILE_IPC_HEADER_BYTES
        .checked_add(payload_len)
        .ok_or(ProtoError::ArithmeticOverflow("compile response total"))?;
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
        .get(COMPILE_IPC_HEADER_BYTES..expected)
        .ok_or(ProtoError::Truncated {
            needed: expected,
            remaining: frame.len(),
        })?;
    decode_compile_response_payload(payload)
}

fn decode_compile_response_payload(payload: &[u8]) -> Result<CompileResponse> {
    let mut r = Reader::new(payload);
    let resp = match r.read_u8()? {
        0 => CompileResponse::Err(r.read_string_capped(MAX_STRING_BYTES, "compile_response.err")?),
        1 => CompileResponse::Ok(Box::new(CompiledShader::decode(&mut r)?)),
        2 => {
            let key_gen = r.read_u64()?;
            if key_gen == 0 {
                return Err(ProtoError::InvalidShader(
                    "CompileResponse::OkGen key_gen must be non-zero (>= 1)",
                ));
            }
            CompileResponse::OkGen {
                key_gen,
                shader: Box::new(CompiledShader::decode(&mut r)?),
            }
        }
        other => {
            return Err(ProtoError::InvalidTag {
                what: "CompileResponse",
                value: u32::from(other),
            })
        }
    };
    r.ensure_eof()?;
    Ok(resp)
}

/// Read one bounded `ASCC`-framed `CompileResponse` from a stream (`stdout`), rejecting trailing bytes.
pub fn read_compile_response<R: Read>(r: &mut R) -> Result<CompileResponse> {
    let mut hdr = [0u8; COMPILE_IPC_HEADER_BYTES];
    r.read_exact(&mut hdr)?;
    let payload_len = decode_compile_ipc_header(&hdr, MAX_COMPILE_RESPONSE_BYTES)?;
    let mut payload = vec![0u8; payload_len];
    if !payload.is_empty() {
        r.read_exact(&mut payload)?;
    }
    ensure_stream_eof(r)?;
    decode_compile_response_payload(&payload)
}

/// Write one bounded `ASCC`-framed `CompileResponse` to a stream.
pub fn write_compile_response<W: Write>(w: &mut W, resp: &CompileResponse) -> Result<()> {
    let bytes = encode_compile_response(resp)?;
    w.write_all(&bytes)?;
    Ok(())
}

fn write_binding_list(w: &mut Writer, list: &[(u32, u32)], what: &'static str) -> Result<()> {
    w.write_vec_capped(list, MAX_SHADER_BINDINGS, what, |w, &(set, binding)| {
        w.write_u32(set)?;
        w.write_u32(binding)
    })
}

fn read_binding_list(r: &mut Reader<'_>, what: &'static str) -> Result<Vec<(u32, u32)>> {
    r.read_vec_capped(MAX_SHADER_BINDINGS, 8, what, |r| {
        Ok((r.read_u32()?, r.read_u32()?))
    })
}

fn write_vertex_attrs(w: &mut Writer, attrs: &[VertexAttrDesc]) -> Result<()> {
    w.write_vec_capped(attrs, MAX_VERTEX_ATTRS, "vertex_attributes", |w, a| {
        w.write_u32(a.location)?;
        w.write_u32(a.binding)?;
        w.write_u32(a.format)?;
        w.write_u32(a.offset)?;
        w.write_u32(a.stride)?;
        w.write_bool(a.per_instance)?;
        w.write_u32(a.divisor)
    })
}

fn read_vertex_attrs(r: &mut Reader<'_>) -> Result<Vec<VertexAttrDesc>> {
    r.read_vec_capped(MAX_VERTEX_ATTRS, 25, "vertex_attributes", |r| {
        Ok(VertexAttrDesc {
            location: r.read_u32()?,
            binding: r.read_u32()?,
            format: r.read_u32()?,
            offset: r.read_u32()?,
            stride: r.read_u32()?,
            per_instance: r.read_bool()?,
            divisor: r.read_u32()?,
        })
    })
}

fn validate_vertex_attrs(attrs: &[VertexAttrDesc]) -> Result<()> {
    for (i, a) in attrs.iter().enumerate() {
        if a.location >= 32 {
            return Err(ProtoError::InvalidShader("vertex attribute location >= 32"));
        }
        if attrs[..i].iter().any(|prev| prev.location == a.location) {
            return Err(ProtoError::InvalidShader(
                "duplicate vertex attribute location",
            ));
        }
        if a.binding >= MAX_VERTEX_BINDINGS {
            return Err(ProtoError::InvalidShader(
                "vertex attribute binding >= MAX_VERTEX_BINDINGS",
            ));
        }
        if !vertex_format::is_valid_vertex_format(a.format) {
            return Err(ProtoError::InvalidShader(
                "unsupported vertex attribute format",
            ));
        }
        if a.offset > MAX_VERTEX_STRIDE || a.stride > MAX_VERTEX_STRIDE {
            return Err(ProtoError::InvalidShader(
                "vertex attribute offset/stride > MAX_VERTEX_STRIDE",
            ));
        }
        if a.stride == 0 && a.offset > 0 {
            return Err(ProtoError::InvalidShader(
                "vertex attribute offset must be 0 when stride is 0",
            ));
        }
        if a.stride > 0 && a.offset >= a.stride {
            return Err(ProtoError::InvalidShader(
                "vertex attribute offset must be < stride",
            ));
        }
        if a.per_instance && a.divisor == 0 {
            return Err(ProtoError::InvalidShader(
                "per-instance vertex attribute divisor must be >= 1",
            ));
        }
    }
    Ok(())
}
