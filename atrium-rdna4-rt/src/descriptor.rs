//! 4-dword GFX12 (RDNA4) BVH8 `SQ_IMG_RSRC` descriptor builder and decoder.
//!
//! Hardware ray-tracing instructions (`IMAGE_BVH8_INTERSECT_RAY`) bind the
//! acceleration structure as a 128-bit (4-dword) `SQ_IMG_RSRC` descriptor in
//! four 4-aligned SGPRs (`S_LOAD_B128` from the `accel_structs` table).

use crate::error::RtError;

/// Hardware BVH8 resource type tag (`SQ_RSRC_IMG_RESERVED_15`) in
/// `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_BVH: u32 = 15;

/// Required GPU virtual address alignment for a BVH8 acceleration structure
/// base address (`BASE_ADDRESS` stores bits `[39:8]`).
pub const BVH_BASE_VA_ALIGN: u64 = 256;

/// Minimum valid BVH8 buffer size in bytes (one 128-byte node).
pub const BVH_MIN_SIZE_BYTES: u64 = 128;

/// 48-bit GPU virtual address limit on RDNA4.
const VA_LIMIT: u64 = 1u64 << 48;

/// Maximum addressable size of a BVH8 `SQ_IMG_RSRC` buffer (`(0x3fff_ffff + 1) * 8 = 8 GiB`).
const BVH_MAX_SIZE_BYTES: u64 = (WORD2_SIZE_MASK + 1) << 3;

/// Bit shift of `SQ_IMG_RSRC_WORD3.TYPE` on GFX10..GFX12.
const WORD3_TYPE_SHIFT: u32 = 28;
/// Bit shift of the GFX12 BVH pointer-flags enable bit in `SQ_IMG_RSRC_WORD3`.
const WORD3_POINTER_FLAGS_SHIFT: u32 = 24;
/// Bit shift of the 2-bit box-sorting heuristic mode in `SQ_IMG_RSRC_WORD3`.
const WORD3_BOX_SORT_SHIFT: u32 = 22;
/// Bit mask for the 24-bit `BASE_ADDRESS_HI[63:40]` field in `SQ_IMG_RSRC_WORD1`.
const WORD1_BASE_HI_MASK: u64 = 0x00ff_ffff;
/// Bit mask for the 30-bit record bound in `SQ_IMG_RSRC_WORD2`.
const WORD2_SIZE_MASK: u64 = 0x3fff_ffff;

/// Hardware bounding-box traversal sorting mode encoded in `SQ_IMG_RSRC_WORD3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum BoxSortMode {
    /// Disable hardware box sorting (emit children in slot order).
    Disabled = 0,
    /// Sort hitting children front-to-back by ray entry `t` (default).
    #[default]
    Closest = 1,
    /// Sort by largest intersection interval.
    Largest = 2,
    /// Sort by midpoint distance.
    Midpoint = 3,
}

impl BoxSortMode {
    fn from_raw(raw: u32) -> Self {
        match raw & 0x3 {
            0 => Self::Disabled,
            1 => Self::Closest,
            2 => Self::Largest,
            _ => Self::Midpoint,
        }
    }
}

/// Decoded fields of a 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BvhRsrcInfo {
    /// 256-byte aligned BVH base virtual address.
    pub base_va: u64,
    /// Encoded buffer size in bytes (`(word2 + 1) * 8`, or 0 if word2 == 0).
    pub size_bytes: u64,
    /// Hardware resource type nibble (`15` for BVH).
    pub rsrc_type: u32,
    /// Hardware box sorting mode.
    pub box_sort: BoxSortMode,
    /// Whether hardware node pointer culling flags are enabled.
    pub pointer_flags: bool,
}

/// Build the canonical 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor for a BVH
/// buffer at `base_va` of length `size_bytes`.
///
/// Enables `BoxSortMode::Closest` and hardware pointer flags.
pub fn bvh_rsrc_descriptor(base_va: u64, size_bytes: u64) -> Result<[u32; 4], RtError> {
    bvh_rsrc_descriptor_with_flags(base_va, size_bytes, BoxSortMode::Closest, true)
}

/// Build a 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor with explicit box-sort
/// and pointer-flag settings.
pub fn bvh_rsrc_descriptor_with_flags(
    base_va: u64,
    size_bytes: u64,
    box_sort: BoxSortMode,
    pointer_flags: bool,
) -> Result<[u32; 4], RtError> {
    if base_va == 0 {
        return Err(RtError::UnalignedAddress {
            what: "BVH base_va (null)",
            va: base_va,
            required_align: BVH_BASE_VA_ALIGN,
        });
    }
    if (base_va & (BVH_BASE_VA_ALIGN - 1)) != 0 {
        return Err(RtError::UnalignedAddress {
            what: "BVH base_va",
            va: base_va,
            required_align: BVH_BASE_VA_ALIGN,
        });
    }
    if size_bytes < BVH_MIN_SIZE_BYTES {
        return Err(RtError::InvalidLength {
            what: "BVH buffer size",
            expected: BVH_MIN_SIZE_BYTES as usize,
            got: size_bytes as usize,
        });
    }
    if size_bytes % 8 != 0 {
        return Err(RtError::InvalidLength {
            what: "BVH buffer size (must be 8-byte aligned)",
            expected: ((size_bytes + 7) & !7) as usize,
            got: size_bytes as usize,
        });
    }
    if size_bytes > BVH_MAX_SIZE_BYTES {
        return Err(RtError::OutOfBounds {
            what: "BVH buffer size",
            value: size_bytes,
            max: BVH_MAX_SIZE_BYTES,
        });
    }
    if base_va.checked_add(size_bytes).is_none_or(|end| end > VA_LIMIT) {
        return Err(RtError::OutOfBounds {
            what: "BVH VA range exceeds 48-bit limit",
            value: base_va.saturating_add(size_bytes),
            max: VA_LIMIT,
        });
    }

    let word0 = ((base_va >> 8) & 0xffff_ffff) as u32;
    let word1 = ((base_va >> 40) & WORD1_BASE_HI_MASK) as u32;
    let records = ((size_bytes >> 3) - 1) as u32;
    let word2 = records;
    let word3 = (SQ_RSRC_IMG_TYPE_BVH << WORD3_TYPE_SHIFT)
        | (u32::from(pointer_flags) << WORD3_POINTER_FLAGS_SHIFT)
        | ((box_sort as u32) << WORD3_BOX_SORT_SHIFT);

    Ok([word0, word1, word2, word3])
}

/// Decode and validate a 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor.
pub fn decode_bvh_rsrc_descriptor(words: [u32; 4]) -> Result<BvhRsrcInfo, RtError> {
    let rsrc_type = (words[3] >> WORD3_TYPE_SHIFT) & 0xf;
    if rsrc_type != SQ_RSRC_IMG_TYPE_BVH {
        return Err(RtError::InvalidEncoding {
            what: "SQ_IMG_RSRC.TYPE",
            raw: rsrc_type,
        });
    }
    let base_lo = (u64::from(words[0])) << 8;
    let base_hi = (u64::from(words[1]) & WORD1_BASE_HI_MASK) << 40;
    let base_va = base_lo | base_hi;
    let size_bytes = (u64::from(words[2] & (WORD2_SIZE_MASK as u32)) + 1) << 3;
    let pointer_flags = ((words[3] >> WORD3_POINTER_FLAGS_SHIFT) & 1) != 0;
    let box_sort = BoxSortMode::from_raw(words[3] >> WORD3_BOX_SORT_SHIFT);

    Ok(BvhRsrcInfo {
        base_va,
        size_bytes,
        rsrc_type,
        box_sort,
        pointer_flags,
    })
}
