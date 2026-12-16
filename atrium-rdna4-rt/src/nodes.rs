//! Exact AMD GFX12 (RDNA4 / RTIP 3.1) 128-byte BVH8 node layouts and packers.
//!
//! Covers:
//! - 32-bit BVH8 node pointer encoding/decoding
//! - 128-byte [`QuantizedBvh8BoxNode`] with conservative 12-bit quantization
//! - 128-byte [`PrimitiveStructure`] (triangle pairs & compressed multi-pair packets)
//! - 128-byte [`HwInstanceNode`] (TLAS -> BLAS with 3x4 transforms & metadata)
//! - 256-byte [`AccelStructHeader`]

use crate::error::RtError;

/// Alignment and size of every GFX12 BVH8 hardware node in bytes (1024 bits).
pub const NODE_ALIGN_BYTES: usize = 128;

/// Number of 32-bit dwords in a 128-byte GFX12 BVH8 node.
pub const NODE_DWORDS: usize = 32;

/// Sentinel 32-bit node pointer indicating an empty slot or stack bottom.
pub const INVALID_NODE: u32 = 0xFFFF_FFFF;

/// Identity / disabled OBB matrix index in [`QuantizedBvh8BoxNode::obb_matrix_index`].
pub const OBB_IDENTITY_INDEX: u32 = 0x7F;

/// Byte offset of `parent_pointer` inside a 128-byte [`QuantizedBvh8BoxNode`].
pub const QUANTIZED_BVH8_NODE_OFFSET_PARENT_POINTER: usize = 8;

/// Byte offset of `parent_pointer` inside a 128-byte [`HwInstanceNode`].
pub const RTIP3_1_INSTANCE_NODE_PARENT_POINTER_OFFSET: usize = 0x78;

/// Magic number identifying an [`AccelStructHeader`] (`"ATBV"`).
pub const ACCEL_HEADER_MAGIC: u32 = 0x5642_5441;

/// Byte size of [`AccelStructHeader`] (128 bytes, matching GPURT/RADV so node 0
/// sits at byte offset 128 -> `CreateRootNodePointer3_1() == 0x15`).
pub const ACCEL_HEADER_BYTES: usize = 128;

/// Standard GFX12 root node pointer for a non-empty BVH (`(128 >> 3) | 5 = 0x15`).
pub const ROOT_NODE_PTR: u32 = 0x15;

/// 4-bit node type tag encoded in bits `[3:0]` of a 32-bit node pointer and
/// `ChildInfo::node_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NodeType {
    /// 128-byte `PrimitiveStructure` leaf node, triangle pair 0.
    Triangle0 = 0,
    /// 128-byte `PrimitiveStructure` leaf node, triangle pair 1.
    Triangle1 = 1,
    /// 128-byte `PrimitiveStructure` leaf node, triangle pair 2.
    Triangle2 = 2,
    /// 128-byte `PrimitiveStructure` leaf node, triangle pair 3.
    Triangle3 = 3,
    /// Legacy 16-bit floating-point box node (BVH4).
    BoxFp16 = 4,
    /// 128-byte GFX12 quantized 8-wide box node (`QuantizedBVH8BoxNode`).
    BoxQuantizedBvh8 = 5,
    /// 128-byte GFX12 TLAS hardware instance node (`HwInstanceNode`).
    Instance = 6,
    /// 128-byte procedural AABB leaf node.
    Procedural = 7,
}

impl NodeType {
    /// Decode a 4-bit raw node type tag.
    pub fn from_raw(raw: u8) -> Option<Self> {
        match raw & 0xf {
            0 => Some(Self::Triangle0),
            1 => Some(Self::Triangle1),
            2 => Some(Self::Triangle2),
            3 => Some(Self::Triangle3),
            4 => Some(Self::BoxFp16),
            5 => Some(Self::BoxQuantizedBvh8),
            6 => Some(Self::Instance),
            7 => Some(Self::Procedural),
            _ => None,
        }
    }

    /// True if this node type identifies a triangle leaf (`Triangle0..=Triangle3`).
    pub fn is_triangle(self) -> bool {
        matches!(
            self,
            Self::Triangle0 | Self::Triangle1 | Self::Triangle2 | Self::Triangle3
        )
    }

    /// Triangle pair index (`0..=3`) encoded by `Triangle0..=Triangle3`.
    pub fn pair_index(self) -> u8 {
        (self as u8) & 0x3
    }
}

/// Encode a 128-byte aligned byte offset (relative to the acceleration structure
/// base) and [`NodeType`] into a 32-bit GFX12 node pointer.
///
/// Encoding: `bits[31:4] = (byte_offset >> 7) << 0` (equivalently `(byte_offset >> 3) & !0xf`),
/// `bits[3:0] = node_type`.
pub fn pack_node_ptr(byte_offset: u64, node_type: NodeType) -> Result<u32, RtError> {
    if (byte_offset & (NODE_ALIGN_BYTES as u64 - 1)) != 0 {
        return Err(RtError::UnalignedAddress {
            what: "node byte_offset",
            va: byte_offset,
            required_align: NODE_ALIGN_BYTES as u64,
        });
    }
    let shifted = byte_offset >> 3;
    if shifted > u64::from(u32::MAX & !0xf) {
        return Err(RtError::OutOfBounds {
            what: "node byte_offset",
            value: byte_offset,
            max: (u64::from(u32::MAX & !0xf)) << 3,
        });
    }
    let ptr = ((shifted as u32) & !0xf) | (node_type as u32 & 0xf);
    if ptr == INVALID_NODE {
        return Err(RtError::OutOfBounds {
            what: "node pointer",
            value: u64::from(ptr),
            max: u64::from(INVALID_NODE - 1),
        });
    }
    Ok(ptr)
}

/// Extract the byte offset from a 32-bit packed GFX12 node pointer.
pub fn node_ptr_byte_offset(ptr: u32) -> u64 {
    u64::from(ptr & !0xf) << 3
}

/// Extract the [`NodeType`] tag from a 32-bit packed GFX12 node pointer.
pub fn node_ptr_type(ptr: u32) -> Option<NodeType> {
    if ptr == INVALID_NODE {
        return None;
    }
    NodeType::from_raw((ptr & 0xf) as u8)
}

/// 12-byte (3-dword) child descriptor inside [`QuantizedBvh8BoxNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildInfo {
    /// Quantized 12-bit minimum X plane (`0..=4095`).
    pub min_x: u16,
    /// Quantized 12-bit minimum Y plane (`0..=4095`).
    pub min_y: u16,
    /// 4-bit hardware culling flags.
    pub culling_flags: u8,
    /// Reserved 4-bit field.
    pub unused: u8,
    /// Quantized 12-bit minimum Z plane (`0..=4095`).
    pub min_z: u16,
    /// Quantized 12-bit maximum X plane (`0..=4095`).
    pub max_x: u16,
    /// 8-bit instance visibility mask (`0xFF` for BLAS children).
    pub instance_mask: u8,
    /// Quantized 12-bit maximum Y plane (`0..=4095`).
    pub max_y: u16,
    /// Quantized 12-bit maximum Z plane (`0..=4095`).
    pub max_z: u16,
    /// 4-bit [`NodeType`] tag for this child.
    pub node_type: u8,
    /// 4-bit count of contiguous 128-byte blocks occupied by this child (`0` = empty slot).
    pub node_range: u8,
}

impl Default for ChildInfo {
    fn default() -> Self {
        Self::empty()
    }
}

impl ChildInfo {
    /// An empty/invalid child slot (inverted bounds, culling flags `0xf`,
    /// zero mask, zero range: packs to `[0xffff_ffff, 0xfff, 0]`).
    pub const fn empty() -> Self {
        Self {
            min_x: 0xfff,
            min_y: 0xfff,
            culling_flags: 0xf,
            unused: 0xf,
            min_z: 0xfff,
            max_x: 0,
            instance_mask: 0,
            max_y: 0,
            max_z: 0,
            node_type: 0,
            node_range: 0,
        }
    }

    /// True if this slot holds an active child (`node_range > 0` and non-zero mask).
    pub const fn is_valid(&self) -> bool {
        self.node_range > 0 && self.instance_mask != 0
    }

    /// Pack into 3 little-endian 32-bit dwords matching GPURT `ChildInfo`.
    pub const fn pack(&self) -> [u32; 3] {
        let w0 = (self.min_x as u32 & 0xfff)
            | ((self.min_y as u32 & 0xfff) << 12)
            | ((self.culling_flags as u32 & 0xf) << 24)
            | ((self.unused as u32 & 0xf) << 28);
        let w1 = (self.min_z as u32 & 0xfff)
            | ((self.max_x as u32 & 0xfff) << 12)
            | ((self.instance_mask as u32 & 0xff) << 24);
        let w2 = (self.max_y as u32 & 0xfff)
            | ((self.max_z as u32 & 0xfff) << 12)
            | ((self.node_type as u32 & 0xf) << 24)
            | ((self.node_range as u32 & 0xf) << 28);
        [w0, w1, w2]
    }

    /// Unpack from 3 little-endian 32-bit dwords.
    pub const fn unpack(w: [u32; 3]) -> Self {
        Self {
            min_x: (w[0] & 0xfff) as u16,
            min_y: ((w[0] >> 12) & 0xfff) as u16,
            culling_flags: ((w[0] >> 24) & 0xf) as u8,
            unused: ((w[0] >> 28) & 0xf) as u8,
            min_z: (w[1] & 0xfff) as u16,
            max_x: ((w[1] >> 12) & 0xfff) as u16,
            instance_mask: ((w[1] >> 24) & 0xff) as u8,
            max_y: (w[2] & 0xfff) as u16,
            max_z: ((w[2] >> 12) & 0xfff) as u16,
            node_type: ((w[2] >> 24) & 0xf) as u8,
            node_range: ((w[2] >> 28) & 0xf) as u8,
        }
    }
}

/// 128-byte (32-dword) GFX12 quantized 8-wide BVH internal box node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuantizedBvh8BoxNode {
    /// Packed 32-bit node pointer of the first contiguous internal child node.
    pub internal_node_base_offset: u32,
    /// Packed 32-bit node pointer of the first contiguous leaf child node.
    pub leaf_node_base_offset: u32,
    /// Packed 32-bit pointer to this node's parent (`INVALID_NODE` for root).
    pub parent_pointer: u32,
    /// Full-precision FP32 anchor origin `[x, y, z]`.
    pub origin: [f32; 3],
    /// Shared IEEE-754 biased exponent for X child bounds (`scale = 2^(x_exponent - 127)`).
    pub x_exponent: u8,
    /// Shared IEEE-754 biased exponent for Y child bounds.
    pub y_exponent: u8,
    /// Shared IEEE-754 biased exponent for Z child bounds.
    pub z_exponent: u8,
    /// Index of this node within its parent (`0..=7`).
    pub child_index: u8,
    /// Number of valid children (`0..=8`).
    pub child_count: u8,
    /// Oriented bounding box rotation matrix index (`0x7F` = identity/axis-aligned).
    pub obb_matrix_index: u32,
    /// Up to 8 quantized child bounding boxes and metadata.
    pub child_infos: [ChildInfo; 8],
}

/// Input specification for one child slot when constructing a [`QuantizedBvh8BoxNode`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxChildInput {
    /// Child world/object-space AABB minimum corner.
    pub min: [f32; 3],
    /// Child world/object-space AABB maximum corner.
    pub max: [f32; 3],
    /// Child [`NodeType`].
    pub node_type: NodeType,
    /// Contiguous 128-byte blocks occupied by this child (`1..=15`, normally `1`).
    pub node_range: u8,
    /// 8-bit visibility mask (`0xFF` for BLAS children, instance mask for TLAS).
    pub instance_mask: u8,
    /// 4-bit culling flags.
    pub culling_flags: u8,
}

/// Compute a conservative IEEE-754 biased exponent `e` (`1..=254`) so that
/// `origin + 2^(e - 127) >= max_val` for finite `origin <= max_val`
/// (hardware divides `aligned_extent = 2^(exp - 127)` by 4096 internally).
fn conservative_axis_exponent(origin: f32, max_val: f32) -> Result<u8, RtError> {
    let extent_raw = max_val - origin;
    if !extent_raw.is_finite() {
        return Err(RtError::InvalidEncoding {
            what: "BVH8 box node axis extent overflow",
            raw: extent_raw.to_bits(),
        });
    }
    let extent = extent_raw.max(0.0);
    if extent == 0.0 {
        return Ok(((origin.abs().max(1.0).to_bits() >> 23) as i32 - 8).clamp(1, 254) as u8);
    }
    let aligned_bits = (extent.to_bits().saturating_add(0x007f_ffff)) & 0x7f80_0000;
    let mut exp = ((aligned_bits >> 23) as i32).clamp(1, 254);
    while exp < 254 && origin + f32::from_bits((exp as u32) << 23) < max_val {
        exp += 1;
    }
    if origin + f32::from_bits((exp as u32) << 23) < max_val {
        return Err(RtError::OutOfBounds {
            what: "BVH8 box node axis extent exceeds 2^127",
            value: u64::from(extent.to_bits()),
            max: u64::from(254u32 << 23),
        });
    }
    Ok(exp as u8)
}

/// Conservatively quantize `[cmin, cmax]` into 12-bit `[qmin, qmax]` (`0..=4095`)
/// guaranteeing `origin + qmin * scale <= cmin` and `origin + (qmax + 1) * scale >= cmax`,
/// where `scale = 2^(exp - 127) / 4096`.
fn quantize_axis_interval(origin: f32, exp: u8, cmin: f32, cmax: f32) -> (u16, u16) {
    let aligned_extent = f32::from_bits(u32::from(exp) << 23);
    if aligned_extent == 0.0 || !aligned_extent.is_finite() {
        return (0, 0);
    }
    let scale = aligned_extent / 4096.0;
    let mut q_min = ((cmin - origin) / aligned_extent * 4096.0)
        .floor()
        .clamp(0.0, 4095.0) as u16;
    while q_min > 0 && origin + f32::from(q_min) * scale > cmin {
        q_min -= 1;
    }
    let mut q_max = (((cmax - origin) / aligned_extent * 4096.0).ceil() as i32 - 1)
        .clamp(0, 4095) as u16;
    while q_max < 4095 && origin + f32::from(q_max + 1) * scale < cmax {
        q_max += 1;
    }
    (q_min, q_max)
}

impl QuantizedBvh8BoxNode {
    /// Construct and conservatively quantize a [`QuantizedBvh8BoxNode`] from up to
    /// 8 children.
    pub fn from_children(
        internal_node_base_offset: u32,
        leaf_node_base_offset: u32,
        parent_pointer: u32,
        child_index: u8,
        children: &[BoxChildInput],
    ) -> Result<Self, RtError> {
        if children.len() > 8 {
            return Err(RtError::OutOfBounds {
                what: "BVH8 child count",
                value: children.len() as u64,
                max: 8,
            });
        }
        if children.is_empty() {
            return Ok(Self {
                internal_node_base_offset,
                leaf_node_base_offset,
                parent_pointer,
                origin: [0.0; 3],
                x_exponent: 1,
                y_exponent: 1,
                z_exponent: 1,
                child_index: child_index & 0xf,
                child_count: 0,
                obb_matrix_index: OBB_IDENTITY_INDEX,
                child_infos: [ChildInfo::empty(); 8],
            });
        }

        let mut pmin = [f32::INFINITY; 3];
        let mut pmax = [f32::NEG_INFINITY; 3];
        for c in children {
            if c.node_range == 0 || c.node_range > 15 {
                return Err(RtError::OutOfBounds {
                    what: "ChildInfo.node_range",
                    value: u64::from(c.node_range),
                    max: 15,
                });
            }
            for a in 0..3 {
                if !c.min[a].is_finite() || !c.max[a].is_finite() {
                    return Err(RtError::InvalidEncoding {
                        what: "non-finite child AABB coordinate",
                        raw: c.min[a].to_bits(),
                    });
                }
                if c.min[a] > c.max[a] {
                    return Err(RtError::InvalidEncoding {
                        what: "inverted child AABB",
                        raw: c.min[a].to_bits(),
                    });
                }
                pmin[a] = pmin[a].min(c.min[a]);
                pmax[a] = pmax[a].max(c.max[a]);
            }
        }

        let x_exponent = conservative_axis_exponent(pmin[0], pmax[0])?;
        let y_exponent = conservative_axis_exponent(pmin[1], pmax[1])?;
        let z_exponent = conservative_axis_exponent(pmin[2], pmax[2])?;

        let mut child_infos = [ChildInfo::empty(); 8];
        for (i, c) in children.iter().enumerate() {
            let (min_x, max_x) = quantize_axis_interval(pmin[0], x_exponent, c.min[0], c.max[0]);
            let (min_y, max_y) = quantize_axis_interval(pmin[1], y_exponent, c.min[1], c.max[1]);
            let (min_z, max_z) = quantize_axis_interval(pmin[2], z_exponent, c.min[2], c.max[2]);
            child_infos[i] = ChildInfo {
                min_x,
                min_y,
                culling_flags: c.culling_flags & 0xf,
                unused: 0,
                min_z,
                max_x,
                instance_mask: c.instance_mask,
                max_y,
                max_z,
                node_type: (c.node_type as u8) & 0xf,
                node_range: c.node_range,
            };
        }

        Ok(Self {
            internal_node_base_offset,
            leaf_node_base_offset,
            parent_pointer,
            origin: pmin,
            x_exponent,
            y_exponent,
            z_exponent,
            child_index: child_index & 0xf,
            child_count: children.len() as u8,
            obb_matrix_index: OBB_IDENTITY_INDEX,
            child_infos,
        })
    }

    /// Recompute `origin`, shared axis exponents, and 12-bit quantized child
    /// bounding boxes in place from updated child AABBs `[(min, max)]`,
    /// preserving node pointers, masks, types, and ranges.
    ///
    /// Returns the union `(min, max)` of all children.
    pub fn refit_bounds(
        &mut self,
        child_aabbs: &[([f32; 3], [f32; 3])],
    ) -> Result<([f32; 3], [f32; 3]), RtError> {
        let count = usize::from(self.child_count);
        if count == 0 || count > 8 {
            return Err(RtError::OutOfBounds {
                what: "QuantizedBvh8BoxNode.child_count",
                value: u64::from(self.child_count),
                max: 8,
            });
        }
        if child_aabbs.len() != count {
            return Err(RtError::InvalidLength {
                what: "QuantizedBvh8BoxNode::refit_bounds child_aabbs",
                expected: count,
                got: child_aabbs.len(),
            });
        }

        let mut pmin = [f32::INFINITY; 3];
        let mut pmax = [f32::NEG_INFINITY; 3];
        for (i, &(cmin, cmax)) in child_aabbs.iter().enumerate() {
            let range = self.child_infos[i].node_range;
            if range == 0 || range > 15 {
                return Err(RtError::OutOfBounds {
                    what: "ChildInfo.node_range",
                    value: u64::from(range),
                    max: 15,
                });
            }
            for a in 0..3 {
                if !cmin[a].is_finite() || !cmax[a].is_finite() {
                    return Err(RtError::InvalidEncoding {
                        what: "non-finite child AABB coordinate",
                        raw: cmin[a].to_bits(),
                    });
                }
                if cmin[a] > cmax[a] {
                    return Err(RtError::InvalidEncoding {
                        what: "inverted child AABB",
                        raw: cmin[a].to_bits(),
                    });
                }
                pmin[a] = pmin[a].min(cmin[a]);
                pmax[a] = pmax[a].max(cmax[a]);
            }
        }

        let x_exponent = conservative_axis_exponent(pmin[0], pmax[0])?;
        let y_exponent = conservative_axis_exponent(pmin[1], pmax[1])?;
        let z_exponent = conservative_axis_exponent(pmin[2], pmax[2])?;

        for (i, &(cmin, cmax)) in child_aabbs.iter().enumerate() {
            let (min_x, max_x) = quantize_axis_interval(pmin[0], x_exponent, cmin[0], cmax[0]);
            let (min_y, max_y) = quantize_axis_interval(pmin[1], y_exponent, cmin[1], cmax[1]);
            let (min_z, max_z) = quantize_axis_interval(pmin[2], z_exponent, cmin[2], cmax[2]);
            self.child_infos[i].min_x = min_x;
            self.child_infos[i].min_y = min_y;
            self.child_infos[i].min_z = min_z;
            self.child_infos[i].max_x = max_x;
            self.child_infos[i].max_y = max_y;
            self.child_infos[i].max_z = max_z;
        }

        self.origin = pmin;
        self.x_exponent = x_exponent;
        self.y_exponent = y_exponent;
        self.z_exponent = z_exponent;
        Ok((pmin, pmax))
    }

    /// Dequantize child `idx`'s world/object-space AABB `(min, max)`.
    /// Returns `None` if `idx >= 8` or the child slot is empty.
    pub fn dequantize_child_aabb(&self, idx: usize) -> Option<([f32; 3], [f32; 3])> {
        let info = self.child_infos.get(idx)?;
        if info.node_range == 0 {
            return None;
        }
        let sx = f32::from_bits(u32::from(self.x_exponent) << 23) / 4096.0;
        let sy = f32::from_bits(u32::from(self.y_exponent) << 23) / 4096.0;
        let sz = f32::from_bits(u32::from(self.z_exponent) << 23) / 4096.0;
        let min = [
            self.origin[0] + f32::from(info.min_x) * sx,
            self.origin[1] + f32::from(info.min_y) * sy,
            self.origin[2] + f32::from(info.min_z) * sz,
        ];
        let max = [
            self.origin[0] + ((u32::from(info.max_x) + 1) as f32) * sx,
            self.origin[1] + ((u32::from(info.max_y) + 1) as f32) * sy,
            self.origin[2] + ((u32::from(info.max_z) + 1) as f32) * sz,
        ];
        Some((min, max))
    }

    /// Compute the resolved 32-bit child node pointer for slot `idx` (`0..8`) by
    /// advancing either the internal or leaf cursor by `node_range * 16` per
    /// preceding sibling in the same pool.
    pub fn child_node_ptr(&self, idx: usize) -> Option<u32> {
        let target = self.child_infos.get(idx)?;
        if target.node_range == 0 {
            return None;
        }
        let target_ty = NodeType::from_raw(target.node_type)?;
        let is_internal = matches!(target_ty, NodeType::BoxQuantizedBvh8 | NodeType::BoxFp16);

        let mut offset_128b: u32 = 0;
        for slot in &self.child_infos[..idx] {
            if slot.node_range == 0 {
                continue;
            }
            let ty = NodeType::from_raw(slot.node_type)?;
            let slot_internal = matches!(ty, NodeType::BoxQuantizedBvh8 | NodeType::BoxFp16);
            if slot_internal == is_internal {
                offset_128b = offset_128b.saturating_add(u32::from(slot.node_range));
            }
        }
        let base = if is_internal {
            self.internal_node_base_offset
        } else {
            self.leaf_node_base_offset
        };
        if base == INVALID_NODE {
            return None;
        }
        let base_off_units = (base & !0xf).checked_add(offset_128b << 4)?;
        Some(base_off_units | u32::from(target.node_type & 0xf))
    }

    /// Pack into 32 little-endian 32-bit dwords (128 bytes).
    pub fn pack(&self) -> [u32; NODE_DWORDS] {
        let mut dw = [0u32; NODE_DWORDS];
        dw[0] = self.internal_node_base_offset;
        dw[1] = self.leaf_node_base_offset;
        dw[2] = self.parent_pointer;
        dw[3] = self.origin[0].to_bits();
        dw[4] = self.origin[1].to_bits();
        dw[5] = self.origin[2].to_bits();
        dw[6] = u32::from(self.x_exponent)
            | (u32::from(self.y_exponent) << 8)
            | (u32::from(self.z_exponent) << 16)
            | (u32::from(self.child_index & 0xf) << 24)
            | (u32::from(self.child_count.saturating_sub(1) & 0xf) << 28);
        dw[7] = self.obb_matrix_index;
        for (i, c) in self.child_infos.iter().enumerate() {
            let p = c.pack();
            let base = 8 + i * 3;
            dw[base] = p[0];
            dw[base + 1] = p[1];
            dw[base + 2] = p[2];
        }
        dw
    }

    /// Unpack from 32 little-endian 32-bit dwords.
    pub fn unpack(dw: &[u32; NODE_DWORDS]) -> Self {
        let mut child_infos = [ChildInfo::empty(); 8];
        for (i, c) in child_infos.iter_mut().enumerate() {
            let base = 8 + i * 3;
            *c = ChildInfo::unpack([dw[base], dw[base + 1], dw[base + 2]]);
        }
        let child_count = if child_infos[0].node_range > 0 {
            (((dw[6] >> 28) & 0xf) as u8) + 1
        } else {
            0
        };
        Self {
            internal_node_base_offset: dw[0],
            leaf_node_base_offset: dw[1],
            parent_pointer: dw[2],
            origin: [
                f32::from_bits(dw[3]),
                f32::from_bits(dw[4]),
                f32::from_bits(dw[5]),
            ],
            x_exponent: (dw[6] & 0xff) as u8,
            y_exponent: ((dw[6] >> 8) & 0xff) as u8,
            z_exponent: ((dw[6] >> 16) & 0xff) as u8,
            child_index: ((dw[6] >> 24) & 0xf) as u8,
            child_count,
            obb_matrix_index: dw[7],
            child_infos,
        }
    }

    /// Serialize to 128 little-endian bytes.
    pub fn to_bytes(&self) -> [u8; NODE_ALIGN_BYTES] {
        dwords_to_bytes(&self.pack())
    }

    /// Deserialize from a 128-byte slice.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RtError> {
        let dw = bytes_to_dwords("QuantizedBvh8BoxNode", bytes)?;
        Ok(Self::unpack(&dw))
    }
}

/// A single triangle stored inside a GFX12 [`PrimitiveStructure`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrimitiveTriangle {
    /// Vertex 0 `[x, y, z]`.
    pub v0: [f32; 3],
    /// Vertex 1 `[x, y, z]`.
    pub v1: [f32; 3],
    /// Vertex 2 `[x, y, z]`.
    pub v2: [f32; 3],
    /// 30-bit geometry index (`0..=0x3FFF_FFFF`).
    pub geom_id: u32,
    /// 31-bit primitive index (`0..=0x7FFF_FFFF`).
    pub prim_id: u32,
    /// Opaque geometry flag.
    pub opaque: bool,
    /// Double-sided flag.
    pub double_sided: bool,
}

/// Size of one triangle-pair descriptor (`triDesc`) in bits inside a 1024-bit
/// [`PrimitiveStructure`].
pub const TRI_PAIR_DESC_BITS: usize = 29;

/// Exact GPURT `PrimitiveStructure` bit midpoint for an uncompressed pair:
/// `52 (header) + 576 (6*3*32 vertices) + 245 (unused) + 30 (geom1) + 30 (geom0) = 933`.
const UNCOMPRESSED_INDEX_SECTION_MIDPOINT: usize = 933;

/// Number of header bits in a GPURT `PrimitiveStructure` (`52` bits).
const PRIM_HEADER_BITS: usize = 52;

/// 128-byte (1024-bit, 32-dword) GFX12 RTIP 3.1 `PrimitiveStructure` leaf node.
///
/// Supports:
/// - **Uncompressed pair** (1 or 2 triangles with full 32-bit `f32` vertices),
///   matching the exact GPURT `WritePairPrimStruct` bit diagram:
///   `Header(52) | Vertices(576) | Unused(245) | geomId1(30) | geomId0(30) | primId0(31) | primId1(31) | triDesc(29) = 1024 bits`.
/// - **Compressed multi-pair packet** (up to 4 pairs = 8 triangles) when shared
///   prefix + delta-bit vertex compression fits within the 1024-bit budget.
#[derive(Debug, Clone, PartialEq)]
pub struct PrimitiveStructure {
    /// Triangle pairs stored in this 128-byte leaf node (1..=4 pairs).
    pub pairs: Vec<(PrimitiveTriangle, Option<PrimitiveTriangle>)>,
    /// True if encoded as compressed shared-prefix vertex payloads, false if
    /// encoded with full 32-bit uncompressed floats.
    pub compressed: bool,
    /// Marks the final 128-byte block in a multi-block primitive range
    /// (`TRI_DESC_PRIM_RANGE_STOP_BIT`).
    pub prim_range_stop: bool,
}

/// Helper for writing arbitrary bit slices into a 1024-bit (`[u32; 32]`) buffer.
struct Bits1024 {
    dw: [u32; NODE_DWORDS],
}

#[inline]
pub(crate) fn bit_span_ok(bit_offset: usize, width: usize) -> bool {
    width > 0 && width <= 64 && bit_offset.checked_add(width).is_some_and(|end| end <= 1024)
}

impl Bits1024 {
    fn new() -> Self {
        Self { dw: [0u32; NODE_DWORDS] }
    }

    #[inline]
    fn write_bits(&mut self, bit_offset: usize, width: usize, value: u64) {
        if !bit_span_ok(bit_offset, width) {
            return;
        }
        let val = if width == 64 {
            value
        } else {
            value & ((1u64 << width) - 1)
        };
        let word = bit_offset >> 5;
        let shift = bit_offset & 31;
        self.dw[word] |= (val << shift) as u32;
        if shift + width > 32 {
            self.dw[word + 1] |= (val >> (32 - shift)) as u32;
            if shift + width > 64 {
                self.dw[word + 2] |= (val >> (64 - shift)) as u32;
            }
        }
    }

    #[inline]
    fn read_bits(&self, bit_offset: usize, width: usize) -> u64 {
        if !bit_span_ok(bit_offset, width) {
            return 0;
        }
        let word = bit_offset >> 5;
        let shift = bit_offset & 31;
        let mut out = u64::from(self.dw[word]) >> shift;
        if shift + width > 32 {
            out |= u64::from(self.dw[word + 1]) << (32 - shift);
            if shift + width > 64 {
                out |= u64::from(self.dw[word + 2]) << (64 - shift);
            }
        }
        if width == 64 {
            out
        } else {
            out & ((1u64 << width) - 1)
        }
    }
}

fn pack_tri_pair_desc(
    v0_i: [u8; 3],
    tri0_opaque: bool,
    tri0_ds: bool,
    v1_i: [u8; 3],
    tri1_opaque: bool,
    tri1_ds: bool,
    prim_range_stop: bool,
) -> u32 {
    u32::from(prim_range_stop)
        | (u32::from(tri1_ds) << 1)
        | (u32::from(tri1_opaque) << 2)
        | (u32::from(v1_i[0] & 0xf) << 3)
        | (u32::from(v1_i[1] & 0xf) << 7)
        | (u32::from(v1_i[2] & 0xf) << 11)
        | (u32::from(tri0_ds) << 15)
        | (u32::from(tri0_opaque) << 16)
        | (u32::from(v0_i[0] & 0xf) << 17)
        | (u32::from(v0_i[1] & 0xf) << 21)
        | (u32::from(v0_i[2] & 0xf) << 25)
}

fn unpack_tri_pair_desc(raw: u32) -> ([u8; 3], bool, bool, [u8; 3], bool, bool, bool) {
    let stop = (raw & 1) != 0;
    let tri1_ds = ((raw >> 1) & 1) != 0;
    let tri1_opaque = ((raw >> 2) & 1) != 0;
    let v1_i = [
        ((raw >> 3) & 0xf) as u8,
        ((raw >> 7) & 0xf) as u8,
        ((raw >> 11) & 0xf) as u8,
    ];
    let tri0_ds = ((raw >> 15) & 1) != 0;
    let tri0_opaque = ((raw >> 16) & 1) != 0;
    let v0_i = [
        ((raw >> 17) & 0xf) as u8,
        ((raw >> 21) & 0xf) as u8,
        ((raw >> 25) & 0xf) as u8,
    ];
    (v0_i, tri0_opaque, tri0_ds, v1_i, tri1_opaque, tri1_ds, stop)
}

impl PrimitiveStructure {
    /// Construct an uncompressed 128-byte [`PrimitiveStructure`] holding 1 or 2
    /// triangles with full FP32 precision.
    pub fn from_pair(
        tri0: PrimitiveTriangle,
        tri1: Option<PrimitiveTriangle>,
    ) -> Result<Self, RtError> {
        validate_tri_ids(&tri0)?;
        if let Some(t1) = tri1 {
            validate_tri_ids(&t1)?;
        }
        Ok(Self {
            pairs: vec![(tri0, tri1)],
            compressed: false,
            prim_range_stop: true,
        })
    }

    /// Construct a compressed multi-pair [`PrimitiveStructure`] for up to 8
    /// triangles (4 pairs) when they share a common high-bit prefix and fit into
    /// 1024 bits. Returns `Ok(None)` if the vertices require wider payloads.
    pub fn try_compressed(tris: &[PrimitiveTriangle]) -> Result<Option<Self>, RtError> {
        if tris.is_empty() || tris.len() > 8 {
            return Ok(None);
        }
        for t in tris {
            validate_tri_ids(t)?;
        }

        // Collect unique vertices (max 16 because indices are 4-bit).
        let mut unique_verts: Vec<[f32; 3]> = Vec::new();
        let mut tri_indices: Vec<[u8; 3]> = Vec::with_capacity(tris.len());
        for t in tris {
            let mut idx = [0u8; 3];
            for (k, v) in [t.v0, t.v1, t.v2].iter().enumerate() {
                if let Some(pos) = unique_verts
                    .iter()
                    .position(|u| u[0].to_bits() == v[0].to_bits() && u[1].to_bits() == v[1].to_bits() && u[2].to_bits() == v[2].to_bits())
                {
                    idx[k] = pos as u8;
                } else if unique_verts.len() < 15 {
                    idx[k] = unique_verts.len() as u8;
                    unique_verts.push(*v);
                } else {
                    return Ok(None);
                }
            }
            tri_indices.push(idx);
        }

        // Compute per-axis shared prefix & payload bit lengths across unique vertices.
        let anchor = unique_verts[0];
        let mut diff = [0u32; 3];
        for v in &unique_verts {
            for a in 0..3 {
                diff[a] |= v[a].to_bits() ^ anchor[a].to_bits();
            }
        }
        let mut payload_len = [1usize; 3];
        for a in 0..3 {
            let needed = (32 - diff[a].leading_zeros() as usize).max(1);
            payload_len[a] = needed.min(32);
        }
        if payload_len == [32, 32, 32] {
            return Ok(None);
        }

        let pair_count = (tris.len() + 1) / 2;
        let geom_anchor = tris[0].geom_id;
        let prim_anchor = tris[0].prim_id;
        let geom_payload_bits = if tris.iter().all(|t| t.geom_id == geom_anchor) {
            0usize
        } else {
            30usize
        };
        let prim_payload_bits = if tris.iter().all(|t| t.prim_id == prim_anchor) {
            0usize
        } else {
            31usize
        };

        let prefix_bits: usize = payload_len
            .iter()
            .map(|&p| 32usize.saturating_sub(p))
            .sum();
        let verts_bits = unique_verts.len() * (payload_len[0] + payload_len[1] + payload_len[2]);
        let id_bits = 30 + tris.len().saturating_sub(1) * geom_payload_bits
            + 31
            + tris.len().saturating_sub(1) * prim_payload_bits;
        let desc_bits = pair_count * TRI_PAIR_DESC_BITS;
        let vertex_count_field = 4; // 4-bit unique vertex count stored right after header.

        if PRIM_HEADER_BITS + vertex_count_field + prefix_bits + verts_bits + id_bits + desc_bits
            > 1024
        {
            return Ok(None);
        }

        // Group into pairs.
        let mut pairs = Vec::with_capacity(pair_count);
        for p in 0..pair_count {
            let t0 = tris[p * 2];
            let t1 = tris.get(p * 2 + 1).copied();
            pairs.push((t0, t1));
        }

        Ok(Some(Self {
            pairs,
            compressed: true,
            prim_range_stop: true,
        }))
    }

    /// Pack an uncompressed 1-or-2-triangle 128-byte [`PrimitiveStructure`] directly without heap allocation.
    pub fn pack_uncompressed_pair(
        tri0: PrimitiveTriangle,
        tri1_opt: Option<PrimitiveTriangle>,
        prim_range_stop: bool,
    ) -> Result<[u32; NODE_DWORDS], RtError> {
        validate_tri_ids(&tri0)?;
        if let Some(t1) = tri1_opt {
            validate_tri_ids(&t1)?;
        }
        let mut b = Bits1024::new();

        // Header [0..52)
        b.write_bits(0, 5, 31); // payloadXLengthMinusOne
        b.write_bits(5, 5, 31); // payloadYLengthMinusOne
        b.write_bits(10, 5, 31); // payloadZLengthMinusOne
        b.write_bits(15, 5, 0); // trailingZeroLength
        b.write_bits(20, 4, 15); // geomIdAnchorSize / 2 -> 30 bits
        b.write_bits(24, 4, 15); // geomIdPayloadSize / 2 -> 30 bits
        b.write_bits(28, 3, 0); // triPairCount - 1 = 0
        b.write_bits(31, 1, 0); // unorm16 = false
        b.write_bits(32, 5, 31); // primIdAnchorSize = 31
        b.write_bits(37, 5, 31); // primIdPayloadSize = 31
        b.write_bits(42, 10, UNCOMPRESSED_INDEX_SECTION_MIDPOINT as u64);

        // Vertices [52..628) (6 * 96 bits = 576 bits)
        let zero_tri = PrimitiveTriangle {
            v0: [0.0; 3],
            v1: [0.0; 3],
            v2: [0.0; 3],
            geom_id: 0,
            prim_id: 0,
            opaque: false,
            double_sided: false,
        };
        let tri1 = tri1_opt.unwrap_or(zero_tri);
        let verts = [tri0.v0, tri0.v1, tri0.v2, tri1.v0, tri1.v1, tri1.v2];
        let mut cursor = PRIM_HEADER_BITS;
        for v in verts {
            for &c in &v {
                b.write_bits(cursor, 32, u64::from(c.to_bits()));
                cursor += 32;
            }
        }

        // IDs around indexSectionMidpoint = 933
        b.write_bits(873, 30, u64::from(tri1.geom_id));
        b.write_bits(903, 30, u64::from(tri0.geom_id));
        b.write_bits(933, 31, u64::from(tri0.prim_id));
        b.write_bits(964, 31, u64::from(tri1.prim_id));

        // triDesc[0] at 1024 - 29 = 995
        let v1_idx = if tri1_opt.is_some() { [3, 4, 5] } else { [0, 0, 0] };
        let tri_desc = pack_tri_pair_desc(
            [0, 1, 2],
            tri0.opaque,
            tri0.double_sided,
            v1_idx,
            tri1.opaque,
            tri1.double_sided,
            prim_range_stop,
        );
        b.write_bits(1024 - TRI_PAIR_DESC_BITS, TRI_PAIR_DESC_BITS, u64::from(tri_desc));
        Ok(b.dw)
    }

    /// Pack into 32 little-endian 32-bit dwords (128 bytes / 1024 bits).
    pub fn pack(&self) -> Result<[u32; NODE_DWORDS], RtError> {
        if self.pairs.is_empty() || self.pairs.len() > 4 {
            return Err(RtError::OutOfBounds {
                what: "PrimitiveStructure pair count",
                value: self.pairs.len() as u64,
                max: 4,
            });
        }

        if !self.compressed {
            if self.pairs.len() != 1 {
                return Err(RtError::OutOfBounds {
                    what: "uncompressed PrimitiveStructure pair count",
                    value: self.pairs.len() as u64,
                    max: 1,
                });
            }
            let (tri0, tri1_opt) = self.pairs[0];
            return Self::pack_uncompressed_pair(tri0, tri1_opt, self.prim_range_stop);
        }

        // Compressed multi-pair encoding.
        let mut tris = Vec::with_capacity(self.pairs.len() * 2);
        for (t0, t1) in &self.pairs {
            validate_tri_ids(t0)?;
            tris.push(*t0);
            if let Some(t1) = t1 {
                validate_tri_ids(t1)?;
                tris.push(*t1);
            }
        }
        let mut unique_verts: Vec<[f32; 3]> = Vec::new();
        let mut pair_indices: Vec<([u8; 3], Option<[u8; 3]>)> = Vec::with_capacity(self.pairs.len());
        let mut push_vert = |v: [f32; 3]| -> Result<u8, RtError> {
            if let Some(pos) = unique_verts.iter().position(|u| {
                u[0].to_bits() == v[0].to_bits()
                    && u[1].to_bits() == v[1].to_bits()
                    && u[2].to_bits() == v[2].to_bits()
            }) {
                return Ok(pos as u8);
            }
            if unique_verts.len() >= 15 {
                return Err(RtError::OutOfBounds {
                    what: "compressed PrimitiveStructure unique vertices",
                    value: unique_verts.len() as u64 + 1,
                    max: 15,
                });
            }
            let idx = unique_verts.len() as u8;
            unique_verts.push(v);
            Ok(idx)
        };
        for (t0, t1_opt) in &self.pairs {
            let i0 = [push_vert(t0.v0)?, push_vert(t0.v1)?, push_vert(t0.v2)?];
            let i1 = if let Some(t1) = t1_opt {
                Some([push_vert(t1.v0)?, push_vert(t1.v1)?, push_vert(t1.v2)?])
            } else {
                None
            };
            pair_indices.push((i0, i1));
        }

        let anchor = unique_verts[0];
        let mut diff = [0u32; 3];
        for v in &unique_verts {
            for a in 0..3 {
                diff[a] |= v[a].to_bits() ^ anchor[a].to_bits();
            }
        }
        let mut payload_len = [1usize; 3];
        for a in 0..3 {
            payload_len[a] = (32 - diff[a].leading_zeros() as usize).max(1).min(32);
        }
        if payload_len == [32, 32, 32] {
            // Ensure compressed flag is distinguishable by leaving prefix >= 1 bit on axis 0 if needed,
            // or caller uses uncompressed mode when payload is full 32 bits.
            return Err(RtError::OutOfBounds {
                what: "compressed PrimitiveStructure payload width",
                value: 32,
                max: 31,
            });
        }

        let geom_anchor = tris[0].geom_id;
        let prim_anchor = tris[0].prim_id;
        let geom_payload_bits = if tris.iter().all(|t| t.geom_id == geom_anchor) {
            0usize
        } else {
            30usize
        };
        let prim_payload_bits = if tris.iter().all(|t| t.prim_id == prim_anchor) {
            0usize
        } else {
            31usize
        };

        let desc_total_bits = self.pairs.len() * TRI_PAIR_DESC_BITS;
        let prim_section_bits = 31 + tris.len().saturating_sub(1) * prim_payload_bits;
        let geom_section_bits = 30 + tris.len().saturating_sub(1) * geom_payload_bits;
        let prefix_bits: usize = payload_len.iter().map(|&p| 32usize.saturating_sub(p)).sum();
        let verts_bits = unique_verts.len() * (payload_len[0] + payload_len[1] + payload_len[2]);
        let verts_end = PRIM_HEADER_BITS + 4 + prefix_bits + verts_bits;
        let total_bits = verts_end + geom_section_bits + prim_section_bits + desc_total_bits;
        if total_bits > 1024 {
            return Err(RtError::OutOfBounds {
                what: "compressed PrimitiveStructure bit budget",
                value: total_bits as u64,
                max: 1024,
            });
        }

        let mut b = Bits1024::new();
        let midpoint = 1024 - desc_total_bits - prim_section_bits;

        b.write_bits(0, 5, (payload_len[0] - 1) as u64);
        b.write_bits(5, 5, (payload_len[1] - 1) as u64);
        b.write_bits(10, 5, (payload_len[2] - 1) as u64);
        b.write_bits(15, 5, 0);
        b.write_bits(20, 4, 15);
        b.write_bits(24, 4, (geom_payload_bits / 2) as u64);
        b.write_bits(28, 3, (self.pairs.len() - 1) as u64);
        b.write_bits(31, 1, 0);
        b.write_bits(32, 5, 31);
        b.write_bits(37, 5, prim_payload_bits as u64);
        b.write_bits(42, 10, midpoint as u64);

        let mut cursor = PRIM_HEADER_BITS;
        b.write_bits(cursor, 4, unique_verts.len() as u64);
        cursor += 4;
        for a in 0..3 {
            let plen = 32 - payload_len[a];
            if plen > 0 {
                let prefix = u64::from(anchor[a].to_bits()) >> payload_len[a];
                b.write_bits(cursor, plen, prefix);
                cursor += plen;
            }
        }
        for v in &unique_verts {
            for a in 0..3 {
                let mask = if payload_len[a] == 32 {
                    u64::from(u32::MAX)
                } else {
                    (1u64 << payload_len[a]) - 1
                };
                b.write_bits(cursor, payload_len[a], u64::from(v[a].to_bits()) & mask);
                cursor += payload_len[a];
            }
        }

        // Write geometry IDs backwards from midpoint, prim IDs forwards from midpoint.
        let mut g_cursor = midpoint;
        g_cursor -= 30;
        b.write_bits(g_cursor, 30, u64::from(geom_anchor));
        let mut p_cursor = midpoint;
        b.write_bits(p_cursor, 31, u64::from(prim_anchor));
        p_cursor += 31;

        let mut tri_flat_idx = 0usize;
        for (p_idx, (t0, t1_opt)) in self.pairs.iter().enumerate() {
            if tri_flat_idx > 0 {
                if geom_payload_bits > 0 {
                    g_cursor -= geom_payload_bits;
                    b.write_bits(g_cursor, geom_payload_bits, u64::from(t0.geom_id));
                }
                if prim_payload_bits > 0 {
                    b.write_bits(p_cursor, prim_payload_bits, u64::from(t0.prim_id));
                    p_cursor += prim_payload_bits;
                }
            }
            tri_flat_idx += 1;
            if let Some(t1) = t1_opt {
                if geom_payload_bits > 0 {
                    g_cursor -= geom_payload_bits;
                    b.write_bits(g_cursor, geom_payload_bits, u64::from(t1.geom_id));
                }
                if prim_payload_bits > 0 {
                    b.write_bits(p_cursor, prim_payload_bits, u64::from(t1.prim_id));
                    p_cursor += prim_payload_bits;
                }
                tri_flat_idx += 1;
            }
            let (i0, i1_opt) = pair_indices[p_idx];
            // Index 0xf is reserved as the absent-tri1 sentinel (unique_verts max is 15 -> 0..=14),
            // so a degenerate tri1 with v0 == v1 == v2 (indices [k, k, k], k < 15) is preserved.
            let i1 = i1_opt.unwrap_or([0xf, 0xf, 0xf]);
            let (t1_op, t1_ds) = t1_opt.map_or((false, false), |t| (t.opaque, t.double_sided));
            let desc = pack_tri_pair_desc(
                i0,
                t0.opaque,
                t0.double_sided,
                i1,
                t1_op,
                t1_ds,
                self.prim_range_stop && (p_idx + 1 == self.pairs.len()),
            );
            let desc_off = 1024 - TRI_PAIR_DESC_BITS * (p_idx + 1);
            b.write_bits(desc_off, TRI_PAIR_DESC_BITS, u64::from(desc));
        }

        debug_assert!(cursor <= g_cursor);
        Ok(b.dw)
    }

    /// Unpack a 32-dword (128-byte) [`PrimitiveStructure`].
    pub fn unpack(dw: &[u32; NODE_DWORDS]) -> Result<Self, RtError> {
        let mut b = Bits1024::new();
        b.dw = *dw;

        let px_len = (b.read_bits(0, 5) as usize) + 1;
        let py_len = (b.read_bits(5, 5) as usize) + 1;
        let pz_len = (b.read_bits(10, 5) as usize) + 1;
        let trailing_zero = b.read_bits(15, 5) as usize;
        let geom_anchor_sz = (b.read_bits(20, 4) as usize) * 2;
        let geom_payload_sz = (b.read_bits(24, 4) as usize) * 2;
        let pair_count = (b.read_bits(28, 3) as usize) + 1;
        let prim_anchor_sz = b.read_bits(32, 5) as usize;
        let prim_payload_sz = b.read_bits(37, 5) as usize;

        if pair_count > 4 {
            return Err(RtError::OutOfBounds {
                what: "PrimitiveStructure pair_count",
                value: pair_count as u64,
                max: 4,
            });
        }

        let is_uncompressed =
            px_len == 32 && py_len == 32 && pz_len == 32 && trailing_zero == 0 && pair_count == 1;

        if is_uncompressed {
            let mut verts = [[0.0f32; 3]; 6];
            let mut cursor = PRIM_HEADER_BITS;
            for v in &mut verts {
                for c in v.iter_mut() {
                    *c = f32::from_bits(b.read_bits(cursor, 32) as u32);
                    cursor += 32;
                }
            }
            let geom1 = b.read_bits(873, geom_anchor_sz.min(30)) as u32;
            let geom0 = b.read_bits(903, geom_anchor_sz.min(30)) as u32;
            let prim0 = b.read_bits(933, prim_anchor_sz.min(31)) as u32;
            let prim1 = b.read_bits(964, prim_payload_sz.min(31)) as u32;
            let desc = b.read_bits(1024 - TRI_PAIR_DESC_BITS, TRI_PAIR_DESC_BITS) as u32;
            let (i0, op0, ds0, i1, op1, ds1, stop) = unpack_tri_pair_desc(desc);

            let tri0 = PrimitiveTriangle {
                v0: verts[(i0[0] as usize).min(5)],
                v1: verts[(i0[1] as usize).min(5)],
                v2: verts[(i0[2] as usize).min(5)],
                geom_id: geom0,
                prim_id: prim0,
                opaque: op0,
                double_sided: ds0,
            };
            let tri1 = if !(i1[0] == i1[1] && i1[1] == i1[2]) {
                Some(PrimitiveTriangle {
                    v0: verts[(i1[0] as usize).min(5)],
                    v1: verts[(i1[1] as usize).min(5)],
                    v2: verts[(i1[2] as usize).min(5)],
                    geom_id: geom1,
                    prim_id: prim1,
                    opaque: op1,
                    double_sided: ds1,
                })
            } else {
                None
            };
            return Ok(Self {
                pairs: vec![(tri0, tri1)],
                compressed: false,
                prim_range_stop: stop,
            });
        }

        let midpoint = b.read_bits(42, 10) as usize;
        let desc_start = 1024 - pair_count * TRI_PAIR_DESC_BITS;

        let mut cursor = PRIM_HEADER_BITS;
        let unique_count = b.read_bits(cursor, 4) as usize;
        cursor += 4;
        if unique_count == 0 || unique_count > 15 {
            return Err(RtError::InvalidEncoding {
                what: "PrimitiveStructure unique_count",
                raw: unique_count as u32,
            });
        }

        let payload_len = [px_len, py_len, pz_len];
        let prefix_bits: usize = payload_len.iter().map(|&p| 32usize.saturating_sub(p)).sum();
        let verts_bits = unique_count * (px_len + py_len + pz_len);
        let verts_end = cursor + prefix_bits + verts_bits;
        if midpoint < verts_end + 30 || midpoint + 31 > desc_start {
            return Err(RtError::InvalidEncoding {
                what: "PrimitiveStructure index_section_midpoint",
                raw: midpoint as u32,
            });
        }

        let mut prefixes = [0u32; 3];
        for a in 0..3 {
            let plen = 32 - payload_len[a];
            if plen > 0 {
                prefixes[a] = (b.read_bits(cursor, plen) as u32) << payload_len[a];
                cursor += plen;
            }
        }
        let mut verts = Vec::with_capacity(unique_count);
        for _ in 0..unique_count {
            let mut v = [0.0f32; 3];
            for a in 0..3 {
                let raw = b.read_bits(cursor, payload_len[a]) as u32;
                cursor += payload_len[a];
                v[a] = f32::from_bits(prefixes[a] | raw);
            }
            verts.push(v);
        }

        let mut g_cursor = midpoint - 30;
        let geom_anchor = b.read_bits(g_cursor, 30) as u32;
        let mut p_cursor = midpoint;
        let prim_anchor = b.read_bits(p_cursor, 31) as u32;
        p_cursor += 31;

        let mut pairs = Vec::with_capacity(pair_count);
        let mut flat_idx = 0usize;
        let mut last_stop = true;
        for p_idx in 0..pair_count {
            let desc_off = 1024 - TRI_PAIR_DESC_BITS * (p_idx + 1);
            let desc = b.read_bits(desc_off, TRI_PAIR_DESC_BITS) as u32;
            let (i0, op0, ds0, i1, op1, ds1, stop) = unpack_tri_pair_desc(desc);
            last_stop = stop;
            if (i0[0] as usize) >= unique_count
                || (i0[1] as usize) >= unique_count
                || (i0[2] as usize) >= unique_count
            {
                return Err(RtError::OutOfBounds {
                    what: "compressed vertex index",
                    value: u64::from(i0[0].max(i0[1]).max(i0[2])),
                    max: (unique_count - 1) as u64,
                });
            }
            let (g0, p0) = if flat_idx == 0 {
                (geom_anchor, prim_anchor)
            } else {
                let g = if geom_payload_sz > 0 {
                    if g_cursor < cursor + geom_payload_sz {
                        return Err(RtError::OutOfBounds {
                            what: "PrimitiveStructure geometry ID bit budget",
                            value: cursor as u64,
                            max: g_cursor as u64,
                        });
                    }
                    g_cursor -= geom_payload_sz;
                    b.read_bits(g_cursor, geom_payload_sz) as u32
                } else {
                    geom_anchor
                };
                let p = if prim_payload_sz > 0 {
                    if p_cursor + prim_payload_sz > desc_start {
                        return Err(RtError::OutOfBounds {
                            what: "PrimitiveStructure primitive ID bit budget",
                            value: (p_cursor + prim_payload_sz) as u64,
                            max: desc_start as u64,
                        });
                    }
                    let v = b.read_bits(p_cursor, prim_payload_sz) as u32;
                    p_cursor += prim_payload_sz;
                    v
                } else {
                    prim_anchor
                };
                (g, p)
            };
            flat_idx += 1;
            let tri0 = PrimitiveTriangle {
                v0: verts[i0[0] as usize],
                v1: verts[i0[1] as usize],
                v2: verts[i0[2] as usize],
                geom_id: g0,
                prim_id: p0,
                opaque: op0,
                double_sided: ds0,
            };

            let tri1 = if i1 != [0xf, 0xf, 0xf] {
                if (i1[0] as usize) >= unique_count
                    || (i1[1] as usize) >= unique_count
                    || (i1[2] as usize) >= unique_count
                {
                    return Err(RtError::OutOfBounds {
                        what: "compressed vertex index",
                        value: u64::from(i1[0].max(i1[1]).max(i1[2])),
                        max: (unique_count - 1) as u64,
                    });
                }
                let g1 = if geom_payload_sz > 0 {
                    if g_cursor < cursor + geom_payload_sz {
                        return Err(RtError::OutOfBounds {
                            what: "PrimitiveStructure geometry ID bit budget",
                            value: cursor as u64,
                            max: g_cursor as u64,
                        });
                    }
                    g_cursor -= geom_payload_sz;
                    b.read_bits(g_cursor, geom_payload_sz) as u32
                } else {
                    geom_anchor
                };
                let p1 = if prim_payload_sz > 0 {
                    if p_cursor + prim_payload_sz > desc_start {
                        return Err(RtError::OutOfBounds {
                            what: "PrimitiveStructure primitive ID bit budget",
                            value: (p_cursor + prim_payload_sz) as u64,
                            max: desc_start as u64,
                        });
                    }
                    let v = b.read_bits(p_cursor, prim_payload_sz) as u32;
                    p_cursor += prim_payload_sz;
                    v
                } else {
                    prim_anchor
                };
                flat_idx += 1;
                Some(PrimitiveTriangle {
                    v0: verts[i1[0] as usize],
                    v1: verts[i1[1] as usize],
                    v2: verts[i1[2] as usize],
                    geom_id: g1,
                    prim_id: p1,
                    opaque: op1,
                    double_sided: ds1,
                })
            } else {
                None
            };
            pairs.push((tri0, tri1));
        }

        Ok(Self {
            pairs,
            compressed: true,
            prim_range_stop: last_stop,
        })
    }

    /// Flatten all triangles across all encoded pairs in this node.
    pub fn triangles(&self) -> Vec<PrimitiveTriangle> {
        let mut out = Vec::with_capacity(self.pairs.len() * 2);
        for (t0, t1) in &self.pairs {
            out.push(*t0);
            if let Some(t1) = t1 {
                out.push(*t1);
            }
        }
        out
    }

    /// Serialize to 128 little-endian bytes.
    pub fn to_bytes(&self) -> Result<[u8; NODE_ALIGN_BYTES], RtError> {
        Ok(dwords_to_bytes(&self.pack()?))
    }

    /// Deserialize from a 128-byte slice.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RtError> {
        let dw = bytes_to_dwords("PrimitiveStructure", bytes)?;
        Self::unpack(&dw)
    }
}

fn validate_tri_ids(tri: &PrimitiveTriangle) -> Result<(), RtError> {
    if tri.geom_id > 0x3fff_ffff {
        return Err(RtError::OutOfBounds {
            what: "PrimitiveTriangle.geom_id",
            value: u64::from(tri.geom_id),
            max: 0x3fff_ffff,
        });
    }
    if tri.prim_id > 0x7fff_ffff {
        return Err(RtError::OutOfBounds {
            what: "PrimitiveTriangle.prim_id",
            value: u64::from(tri.prim_id),
            max: 0x7fff_ffff,
        });
    }
    Ok(())
}

/// Vulkan `VkGeometryInstanceFlagBitsKHR` bits stored in [`HwInstanceNode::flags`].
pub mod instance_flags {
    /// Disable triangle face culling (`VK_GEOMETRY_INSTANCE_TRIANGLE_FACING_CULL_DISABLE_BIT_KHR`).
    pub const TRIANGLE_FACING_CULL_DISABLE: u8 = 0x01;
    /// Flip front-facing winding (`VK_GEOMETRY_INSTANCE_TRIANGLE_FLIP_FACING_BIT_KHR`).
    pub const TRIANGLE_FLIP_FACING: u8 = 0x02;
    /// Treat all geometry in the instance as opaque (`VK_GEOMETRY_INSTANCE_FORCE_OPAQUE_BIT_KHR`).
    pub const FORCE_OPAQUE: u8 = 0x04;
    /// Treat all geometry in the instance as non-opaque (`VK_GEOMETRY_INSTANCE_FORCE_NO_OPAQUE_BIT_KHR`).
    pub const FORCE_NO_OPAQUE: u8 = 0x08;
}

/// 128-byte (32-dword) GFX12 RTIP 3.1 TLAS `HwInstanceNode`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HwInstanceNode {
    /// Row-major 3x4 world-to-object affine matrix (`0x00..0x30`).
    pub world_to_object: [[f32; 4]; 3],
    /// 64-bit GPU virtual address of the target BLAS (`0x30..0x38`).
    pub blas_va: u64,
    /// 24-bit `instanceCustomIndex` (`0x38..0x3C` bits `[23:0]`).
    pub instance_custom_index: u32,
    /// 8-bit visibility mask (`0x38..0x3C` bits `[31:24]`).
    pub mask: u8,
    /// 24-bit `instanceShaderBindingTableRecordOffset` (`0x3C..0x40` bits `[23:0]`).
    pub sbt_offset: u32,
    /// 8-bit [`instance_flags`] (`0x3C..0x40` bits `[31:24]`).
    pub flags: u8,
    /// Row-major 3x4 object-to-world affine matrix (`0x40..0x70`).
    pub object_to_world: [[f32; 4]; 3],
    /// Sequential TLAS instance index `gl_InstanceID` (`0x70..0x74`).
    pub instance_id: u32,
    /// Packed 32-bit root node pointer within the target BLAS (`0x74..0x78`).
    pub blas_root_node_ptr: u32,
    /// Packed 32-bit parent pointer inside the TLAS (`0x78..0x7C`).
    pub parent_pointer: u32,
    /// Reserved metadata (`0x7C..0x80`).
    pub reserved_meta: u32,
}

impl HwInstanceNode {
    /// Pack into 32 little-endian 32-bit dwords (128 bytes).
    pub fn pack(&self) -> Result<[u32; NODE_DWORDS], RtError> {
        if self.instance_custom_index > 0x00ff_ffff {
            return Err(RtError::OutOfBounds {
                what: "HwInstanceNode.instance_custom_index",
                value: u64::from(self.instance_custom_index),
                max: 0x00ff_ffff,
            });
        }
        if self.sbt_offset > 0x00ff_ffff {
            return Err(RtError::OutOfBounds {
                what: "HwInstanceNode.sbt_offset",
                value: u64::from(self.sbt_offset),
                max: 0x00ff_ffff,
            });
        }

        let mut dw = [0u32; NODE_DWORDS];
        for r in 0..3 {
            for c in 0..4 {
                dw[r * 4 + c] = self.world_to_object[r][c].to_bits();
                dw[16 + r * 4 + c] = self.object_to_world[r][c].to_bits();
            }
        }
        dw[12] = (self.blas_va & 0xffff_ffff) as u32;
        dw[13] = (self.blas_va >> 32) as u32;
        dw[14] = (self.instance_custom_index & 0x00ff_ffff) | (u32::from(self.mask) << 24);
        dw[15] = (self.sbt_offset & 0x00ff_ffff) | (u32::from(self.flags) << 24);
        dw[28] = self.instance_id;
        dw[29] = self.blas_root_node_ptr;
        dw[30] = self.parent_pointer;
        dw[31] = self.reserved_meta;
        Ok(dw)
    }

    /// Unpack from 32 little-endian 32-bit dwords.
    pub fn unpack(dw: &[u32; NODE_DWORDS]) -> Self {
        let mut world_to_object = [[0.0f32; 4]; 3];
        let mut object_to_world = [[0.0f32; 4]; 3];
        for r in 0..3 {
            for c in 0..4 {
                world_to_object[r][c] = f32::from_bits(dw[r * 4 + c]);
                object_to_world[r][c] = f32::from_bits(dw[16 + r * 4 + c]);
            }
        }
        let blas_va = u64::from(dw[12]) | (u64::from(dw[13]) << 32);
        Self {
            world_to_object,
            blas_va,
            instance_custom_index: dw[14] & 0x00ff_ffff,
            mask: ((dw[14] >> 24) & 0xff) as u8,
            sbt_offset: dw[15] & 0x00ff_ffff,
            flags: ((dw[15] >> 24) & 0xff) as u8,
            object_to_world,
            instance_id: dw[28],
            blas_root_node_ptr: dw[29],
            parent_pointer: dw[30],
            reserved_meta: dw[31],
        }
    }

    /// Serialize to 128 little-endian bytes.
    pub fn to_bytes(&self) -> Result<[u8; NODE_ALIGN_BYTES], RtError> {
        Ok(dwords_to_bytes(&self.pack()?))
    }

    /// Deserialize from a 128-byte slice.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RtError> {
        let dw = bytes_to_dwords("HwInstanceNode", bytes)?;
        Ok(Self::unpack(&dw))
    }
}

/// Compute the inverse of a row-major 3x4 affine transformation matrix.
pub fn invert_3x4(m: &[[f32; 4]; 3]) -> Result<[[f32; 4]; 3], RtError> {
    for row in m {
        for &entry in row {
            if !entry.is_finite() {
                return Err(RtError::SingularTransform);
            }
        }
    }
    let a00 = f64::from(m[0][0]);
    let a01 = f64::from(m[0][1]);
    let a02 = f64::from(m[0][2]);
    let tx = f64::from(m[0][3]);
    let a10 = f64::from(m[1][0]);
    let a11 = f64::from(m[1][1]);
    let a12 = f64::from(m[1][2]);
    let ty = f64::from(m[1][3]);
    let a20 = f64::from(m[2][0]);
    let a21 = f64::from(m[2][1]);
    let a22 = f64::from(m[2][2]);
    let tz = f64::from(m[2][3]);

    let c00 = a11 * a22 - a12 * a21;
    let c01 = -(a10 * a22 - a12 * a20);
    let c02 = a10 * a21 - a11 * a20;
    let det = a00 * c00 + a01 * c01 + a02 * c02;
    if !det.is_finite() || det.abs() < 1e-18 {
        return Err(RtError::SingularTransform);
    }
    let inv_det = 1.0 / det;

    let b00 = c00 * inv_det;
    let b01 = -(a01 * a22 - a02 * a21) * inv_det;
    let b02 = (a01 * a12 - a02 * a11) * inv_det;
    let b10 = c01 * inv_det;
    let b11 = (a00 * a22 - a02 * a20) * inv_det;
    let b12 = -(a00 * a12 - a02 * a10) * inv_det;
    let b20 = c02 * inv_det;
    let b21 = -(a00 * a21 - a01 * a20) * inv_det;
    let b22 = (a00 * a11 - a01 * a10) * inv_det;

    let itx = -(b00 * tx + b01 * ty + b02 * tz);
    let ity = -(b10 * tx + b11 * ty + b12 * tz);
    let itz = -(b20 * tx + b21 * ty + b22 * tz);

    let out = [
        [b00 as f32, b01 as f32, b02 as f32, itx as f32],
        [b10 as f32, b11 as f32, b12 as f32, ity as f32],
        [b20 as f32, b21 as f32, b22 as f32, itz as f32],
    ];
    for row in &out {
        for &entry in row {
            if !entry.is_finite() {
                return Err(RtError::SingularTransform);
            }
        }
    }
    Ok(out)
}

/// Acceleration structure kind stored in [`AccelStructHeader::kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum AccelStructKind {
    /// Top-level acceleration structure (TLAS).
    TopLevel = 0,
    /// Bottom-level acceleration structure (BLAS).
    BottomLevel = 1,
}

impl AccelStructKind {
    fn from_raw(raw: u32) -> Result<Self, RtError> {
        match raw {
            0 => Ok(Self::TopLevel),
            1 => Ok(Self::BottomLevel),
            _ => Err(RtError::InvalidEncoding {
                what: "AccelStructKind",
                raw,
            }),
        }
    }
}

/// 128-byte header at offset 0 of a built GFX12 BVH8 buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccelStructHeader {
    /// Kind (`TopLevel` or `BottomLevel`).
    pub kind: AccelStructKind,
    /// Packed 32-bit root node pointer (`INVALID_NODE` when empty).
    pub root_node_ptr: u32,
    /// Base virtual address assigned to this buffer.
    pub self_va: u64,
    /// Total buffer size in bytes (including header).
    pub size_bytes: u64,
    /// World/object-space AABB minimum corner.
    pub aabb_min: [f32; 3],
    /// World/object-space AABB maximum corner.
    pub aabb_max: [f32; 3],
    /// Number of 128-byte internal box nodes.
    pub internal_node_count: u32,
    /// Number of 128-byte leaf nodes (`PrimitiveStructure` or `HwInstanceNode`).
    pub leaf_node_count: u32,
    /// Number of input primitives (triangles or instances).
    pub primitive_count: u32,
}

impl AccelStructHeader {
    /// Serialize into a 128-byte header block.
    pub fn to_bytes(&self) -> [u8; ACCEL_HEADER_BYTES] {
        let mut out = [0u8; ACCEL_HEADER_BYTES];
        let mut w = [0u32; 16];
        w[0] = ACCEL_HEADER_MAGIC;
        w[1] = self.kind as u32;
        w[2] = self.root_node_ptr;
        w[3] = (self.self_va & 0xffff_ffff) as u32;
        w[4] = (self.self_va >> 32) as u32;
        w[5] = (self.size_bytes & 0xffff_ffff) as u32;
        w[6] = (self.size_bytes >> 32) as u32;
        w[7] = self.aabb_min[0].to_bits();
        w[8] = self.aabb_min[1].to_bits();
        w[9] = self.aabb_min[2].to_bits();
        w[10] = self.aabb_max[0].to_bits();
        w[11] = self.aabb_max[1].to_bits();
        w[12] = self.aabb_max[2].to_bits();
        w[13] = self.internal_node_count;
        w[14] = self.leaf_node_count;
        w[15] = self.primitive_count;
        for (i, word) in w.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    /// Deserialize from the leading 256 bytes of a BVH buffer.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RtError> {
        if bytes.len() < ACCEL_HEADER_BYTES {
            return Err(RtError::InvalidLength {
                what: "AccelStructHeader",
                expected: ACCEL_HEADER_BYTES,
                got: bytes.len(),
            });
        }
        let mut w = [0u32; 16];
        for i in 0..16 {
            w[i] = u32::from_le_bytes([
                bytes[i * 4],
                bytes[i * 4 + 1],
                bytes[i * 4 + 2],
                bytes[i * 4 + 3],
            ]);
        }
        if w[0] != ACCEL_HEADER_MAGIC {
            return Err(RtError::InvalidEncoding {
                what: "AccelStructHeader.magic",
                raw: w[0],
            });
        }
        Ok(Self {
            kind: AccelStructKind::from_raw(w[1])?,
            root_node_ptr: w[2],
            self_va: u64::from(w[3]) | (u64::from(w[4]) << 32),
            size_bytes: u64::from(w[5]) | (u64::from(w[6]) << 32),
            aabb_min: [
                f32::from_bits(w[7]),
                f32::from_bits(w[8]),
                f32::from_bits(w[9]),
            ],
            aabb_max: [
                f32::from_bits(w[10]),
                f32::from_bits(w[11]),
                f32::from_bits(w[12]),
            ],
            internal_node_count: w[13],
            leaf_node_count: w[14],
            primitive_count: w[15],
        })
    }
}

fn dwords_to_bytes(dw: &[u32; NODE_DWORDS]) -> [u8; NODE_ALIGN_BYTES] {
    let mut out = [0u8; NODE_ALIGN_BYTES];
    for (i, word) in dw.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

fn bytes_to_dwords(what: &'static str, bytes: &[u8]) -> Result<[u32; NODE_DWORDS], RtError> {
    if bytes.len() < NODE_ALIGN_BYTES {
        return Err(RtError::InvalidLength {
            what,
            expected: NODE_ALIGN_BYTES,
            got: bytes.len(),
        });
    }
    let mut dw = [0u32; NODE_DWORDS];
    for i in 0..NODE_DWORDS {
        dw[i] = u32::from_le_bytes([
            bytes[i * 4],
            bytes[i * 4 + 1],
            bytes[i * 4 + 2],
            bytes[i * 4 + 3],
        ]);
    }
    Ok(dw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave23_bits1024_word_ops_roundtrip() {
        let cases: &[(usize, usize, u64)] = &[
            (0, 1, 1),
            (0, 5, 31),
            (15, 29, 0x1555_aaaa),
            (30, 31, 0x7fff_ffff),
            (31, 32, 0xdead_beef),
            (31, 64, 0x0123_4567_89ab_cdef),
            (96, 48, 0xabcd_ef01_2345),
            (512, 32, 0xcafe_babe),
            (960, 64, 0xfedc_ba98_7654_3210),
        ];
        for &(off, width, val) in cases {
            let mut b = Bits1024::new();
            b.write_bits(off, width, val);
            let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
            assert_eq!(b.read_bits(off, width), val & mask, "off={off} width={width}");
            // Verify bit-by-bit clear outside the written range.
            if off > 0 {
                assert_eq!(b.read_bits(off - 1, 1), 0);
            }
            if off + width < 1024 {
                assert_eq!(b.read_bits(off + width, 1), 0);
            }
        }
    }
}

#[cfg(test)]
mod w18_tests {
    use super::*;

    #[test]
    fn bits1024_node_ptr_and_align_reject_oob_and_overflow() {
        let mut b = Bits1024::new();
        b.write_bits(1020, 8, 0xff);
        b.write_bits(usize::MAX, 4, 1);
        b.write_bits(0, 65, 1);
        assert_eq!(b.read_bits(1020, 8), 0);
        assert_eq!(b.read_bits(0, 65), 0);

        assert!(pack_node_ptr(127, NodeType::BoxFp16).is_err());
        assert!(matches!(
            pack_node_ptr(u64::MAX - 127, NodeType::BoxFp16),
            Err(RtError::OutOfBounds { .. })
        ));
        let p = pack_node_ptr(256, NodeType::BoxQuantizedBvh8).unwrap();
        assert_eq!(node_ptr_byte_offset(p), 256);

        assert_eq!(crate::sbt::checked_align_up(100, 0), None);
        assert_eq!(crate::sbt::checked_align_up(100, 3), None);
        assert_eq!(crate::sbt::checked_align_up(u64::MAX, 64), None);
        assert_eq!(crate::sbt::checked_align_up(65, 64), Some(128));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn bit_span_ok_prevents_oob_access() {
        let off: usize = kani::any();
        let w: usize = kani::any();
        if bit_span_ok(off, w) {
            assert!((1..=64).contains(&w));
            assert!(off + w <= 1024);
            let mut b = Bits1024::new();
            b.write_bits(off, w, 0xaaaa_5555);
            let _ = b.read_bits(off, w);
        }
    }

    #[kani::proof]
    fn checked_align_up_never_overflows_and_is_aligned() {
        let val: u64 = kani::any();
        let align: u64 = kani::any();
        if let Some(aligned) = crate::sbt::checked_align_up(val, align) {
            assert!(align.is_power_of_two());
            assert!(aligned >= val);
            assert_eq!(aligned & (align - 1), 0);
        }
    }

    #[kani::proof]
    fn pack_node_ptr_roundtrips_offset_and_tag() {
        let off: u64 = kani::any();
        kani::assume((off & (NODE_ALIGN_BYTES as u64 - 1)) == 0);
        kani::assume(off <= ((u32::MAX & !0xf) as u64) << 3);
        let p = pack_node_ptr(off, NodeType::BoxQuantizedBvh8).unwrap();
        assert_eq!(node_ptr_byte_offset(p), off);
        assert_eq!(node_ptr_type(p), Some(NodeType::BoxQuantizedBvh8));
    }
}
