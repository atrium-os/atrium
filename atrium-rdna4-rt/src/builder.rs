//! Host/CPU BVH builders (binned-SAH and 30-bit Morton LBVH) with 8-wide
//! collapse and GFX12 (RDNA4 / RTIP 3.1) node packing for BLAS and TLAS.

use std::collections::{HashMap, VecDeque};

use crate::descriptor::bvh_rsrc_descriptor;
use crate::error::{RtError, MAX_INSTANCES, MAX_PRIMITIVES};
use crate::nodes::{
    invert_3x4, node_ptr_byte_offset, node_ptr_type, pack_node_ptr, AccelStructHeader,
    AccelStructKind, BoxChildInput, HwInstanceNode, NodeType, PrimitiveStructure,
    PrimitiveTriangle, QuantizedBvh8BoxNode, ACCEL_HEADER_BYTES, INVALID_NODE, NODE_ALIGN_BYTES,
    NODE_DWORDS, ROOT_NODE_PTR,
};

/// Build quality preset for CPU BVH construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuildQuality {
    /// 30-bit Morton code LBVH with radix/bit-split hierarchy (fast builds).
    FastLbvh,
    /// 12-bin Surface Area Heuristic (SAH) top-down builder (highest traversal quality).
    #[default]
    HighQualitySah,
}

/// Options controlling BLAS / TLAS construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildOptions {
    /// Binary hierarchy build strategy before 8-wide collapse.
    pub quality: BuildQuality,
    /// Attempt shared-prefix vertex compression for up to 8 triangles per leaf
    /// (`PrimitiveStructure::try_compressed`), falling back to uncompressed pairs.
    pub compress_leaves: bool,
    /// 256-byte aligned GPU virtual address assigned to the built buffer.
    pub base_va: u64,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            quality: BuildQuality::HighQualitySah,
            compress_leaves: false,
            base_va: 0,
        }
    }
}

/// Single triangle input for BLAS construction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TriangleInput {
    /// Vertex 0 `[x, y, z]`.
    pub v0: [f32; 3],
    /// Vertex 1 `[x, y, z]`.
    pub v1: [f32; 3],
    /// Vertex 2 `[x, y, z]`.
    pub v2: [f32; 3],
    /// 30-bit geometry index.
    pub geom_id: u32,
    /// 31-bit primitive index.
    pub prim_id: u32,
    /// Opaque geometry flag.
    pub opaque: bool,
    /// Double-sided flag.
    pub double_sided: bool,
}

impl TriangleInput {
    /// Convert to [`PrimitiveTriangle`].
    pub fn to_primitive(self) -> PrimitiveTriangle {
        PrimitiveTriangle {
            v0: self.v0,
            v1: self.v1,
            v2: self.v2,
            geom_id: self.geom_id,
            prim_id: self.prim_id,
            opaque: self.opaque,
            double_sided: self.double_sided,
        }
    }
}

/// Indexed or non-indexed triangle mesh slice for BLAS construction.
#[derive(Debug, Clone, Copy)]
pub struct MeshGeometry<'a> {
    /// Vertex positions (`[x, y, z]`).
    pub vertices: &'a [[f32; 3]],
    /// Optional triangle index buffer (length must be a multiple of 3).
    pub indices: Option<&'a [u32]>,
    /// 30-bit geometry index.
    pub geom_id: u32,
    /// Opaque geometry flag.
    pub opaque: bool,
    /// Double-sided flag.
    pub double_sided: bool,
}

impl<'a> MeshGeometry<'a> {
    /// Expand and validate mesh vertices/indices into [`TriangleInput`] records.
    pub fn to_triangles(&self) -> Result<Vec<TriangleInput>, RtError> {
        let tri_count = match self.indices {
            Some(idx) => {
                if idx.len() % 3 != 0 {
                    return Err(RtError::InvalidLength {
                        what: "MeshGeometry.indices",
                        expected: idx.len() + (3 - idx.len() % 3),
                        got: idx.len(),
                    });
                }
                idx.len() / 3
            }
            None => {
                if self.vertices.len() % 3 != 0 {
                    return Err(RtError::InvalidLength {
                        what: "MeshGeometry.vertices",
                        expected: self.vertices.len() + (3 - self.vertices.len() % 3),
                        got: self.vertices.len(),
                    });
                }
                self.vertices.len() / 3
            }
        };
        if tri_count > MAX_PRIMITIVES {
            return Err(RtError::OutOfBounds {
                what: "triangle count",
                value: tri_count as u64,
                max: MAX_PRIMITIVES as u64,
            });
        }
        let mut out = Vec::with_capacity(tri_count);
        match self.indices {
            Some(idx) => {
                for p in 0..tri_count {
                    let i0 = idx[p * 3] as usize;
                    let i1 = idx[p * 3 + 1] as usize;
                    let i2 = idx[p * 3 + 2] as usize;
                    let max_v = self.vertices.len().saturating_sub(1) as u64;
                    if i0 >= self.vertices.len() || i1 >= self.vertices.len() || i2 >= self.vertices.len() {
                        return Err(RtError::OutOfBounds {
                            what: "vertex index",
                            value: i0.max(i1).max(i2) as u64,
                            max: max_v,
                        });
                    }
                    out.push(TriangleInput {
                        v0: self.vertices[i0],
                        v1: self.vertices[i1],
                        v2: self.vertices[i2],
                        geom_id: self.geom_id,
                        prim_id: p as u32,
                        opaque: self.opaque,
                        double_sided: self.double_sided,
                    });
                }
            }
            None => {
                for p in 0..tri_count {
                    out.push(TriangleInput {
                        v0: self.vertices[p * 3],
                        v1: self.vertices[p * 3 + 1],
                        v2: self.vertices[p * 3 + 2],
                        geom_id: self.geom_id,
                        prim_id: p as u32,
                        opaque: self.opaque,
                        double_sided: self.double_sided,
                    });
                }
            }
        }
        Ok(out)
    }
}

/// Single BLAS instance input for TLAS construction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InstanceInput {
    /// Row-major 3x4 object-to-world affine transform (`VkTransformMatrixKHR`).
    pub object_to_world: [[f32; 4]; 3],
    /// 256-byte aligned GPU VA of the target BLAS buffer.
    pub blas_va: u64,
    /// Root node pointer of the target BLAS (normally [`ROOT_NODE_PTR`] = `0x15`).
    pub blas_root_node_ptr: u32,
    /// Object-space AABB minimum of the target BLAS.
    pub blas_aabb_min: [f32; 3],
    /// Object-space AABB maximum of the target BLAS.
    pub blas_aabb_max: [f32; 3],
    /// 24-bit custom instance index (`gl_InstanceCustomIndexEXT`).
    pub instance_custom_index: u32,
    /// Sequential TLAS instance index (`gl_InstanceID`).
    pub instance_id: u32,
    /// 8-bit visibility mask.
    pub mask: u8,
    /// 24-bit SBT hit-group offset.
    pub sbt_offset: u32,
    /// 8-bit [`crate::nodes::instance_flags`].
    pub flags: u8,
}

/// Built device-ready GFX12 BVH8 buffer (BLAS or TLAS).
#[derive(Debug, Clone)]
pub struct BuiltBvh {
    /// Packed header + 128-byte aligned nodes ready for GPU upload.
    pub bytes: Vec<u8>,
    /// Parsed acceleration structure header.
    pub header: AccelStructHeader,
    /// Root node pointer (`0x15` when non-empty, `INVALID_NODE` when empty).
    pub root_node_ptr: u32,
    /// Assigned 256-byte aligned base GPU VA.
    pub base_va: u64,
    /// Byte offsets of every [`HwInstanceNode`] in a TLAS (empty for BLAS).
    pub instance_node_offsets: Vec<usize>,
}

impl BuiltBvh {
    /// Re-anchor this BVH buffer at a new 256-byte aligned GPU virtual address,
    /// patching the embedded [`AccelStructHeader::self_va`].
    pub fn retarget_base_va(&mut self, new_base_va: u64) -> Result<(), RtError> {
        if (new_base_va & 0xff) != 0 {
            return Err(RtError::UnalignedAddress {
                what: "BVH base_va",
                va: new_base_va,
                required_align: 256,
            });
        }
        self.base_va = new_base_va;
        self.header.self_va = new_base_va;
        let hdr = self.header.to_bytes();
        self.bytes[..ACCEL_HEADER_BYTES].copy_from_slice(&hdr);
        Ok(())
    }

    /// Patch the `blas_va` and `blas_root_node_ptr` inside TLAS instance node
    /// `instance_slot` (`0..self.instance_node_offsets.len()`).
    pub fn retarget_instance_blas(
        &mut self,
        instance_slot: usize,
        new_blas_va: u64,
        new_blas_root_node_ptr: u32,
    ) -> Result<(), RtError> {
        if (new_blas_va & 0xff) != 0 {
            return Err(RtError::UnalignedAddress {
                what: "new_blas_va",
                va: new_blas_va,
                required_align: 256,
            });
        }
        let off = *self.instance_node_offsets.get(instance_slot).ok_or(
            RtError::OutOfBounds {
                what: "TLAS instance_slot",
                value: instance_slot as u64,
                max: self.instance_node_offsets.len().saturating_sub(1) as u64,
            },
        )?;
        let mut node = HwInstanceNode::from_bytes(&self.bytes[off..off + NODE_ALIGN_BYTES])?;
        node.blas_va = new_blas_va;
        node.blas_root_node_ptr = new_blas_root_node_ptr;
        let packed = node.to_bytes()?;
        self.bytes[off..off + NODE_ALIGN_BYTES].copy_from_slice(&packed);
        Ok(())
    }

    /// Build the 4-dword GFX12 `SQ_IMG_RSRC` descriptor for this acceleration structure.
    pub fn descriptor(&self) -> Result<[u32; 4], RtError> {
        bvh_rsrc_descriptor(self.base_va, self.bytes.len() as u64)
    }
}

/// Build a GFX12 BVH8 BLAS from triangle inputs.
pub fn build_blas(tris: &[TriangleInput], opts: BuildOptions) -> Result<BuiltBvh, RtError> {
    if (opts.base_va & 0xff) != 0 {
        return Err(RtError::UnalignedAddress {
            what: "BuildOptions.base_va",
            va: opts.base_va,
            required_align: 256,
        });
    }
    if tris.len() > MAX_PRIMITIVES {
        return Err(RtError::OutOfBounds {
            what: "triangle count",
            value: tris.len() as u64,
            max: MAX_PRIMITIVES as u64,
        });
    }
    if tris.is_empty() {
        return Ok(empty_bvh(AccelStructKind::BottomLevel, opts.base_va));
    }

    let mut items: Vec<BuildItem> = Vec::with_capacity(tris.len());
    let mut scene_min = [f32::INFINITY; 3];
    let mut scene_max = [f32::NEG_INFINITY; 3];
    for t in tris {
        let (bmin, bmax) = tri_aabb(t);
        for a in 0..3 {
            if !bmin[a].is_finite() || !bmax[a].is_finite() {
                return Err(RtError::InvalidEncoding {
                    what: "non-finite triangle vertex",
                    raw: bmin[a].to_bits(),
                });
            }
            scene_min[a] = scene_min[a].min(bmin[a]);
            scene_max[a] = scene_max[a].max(bmax[a]);
        }
        items.push(BuildItem {
            min: bmin,
            max: bmax,
            centroid: [
                0.5 * (bmin[0] + bmax[0]),
                0.5 * (bmin[1] + bmax[1]),
                0.5 * (bmin[2] + bmax[2]),
            ],
        });
    }

    let max_leaf = if opts.compress_leaves { 8 } else { 2 };
    let mut order: Vec<usize> = (0..items.len()).collect();
    let mut bin_nodes = Vec::with_capacity(items.len() * 2);
    let root_bin = match opts.quality {
        BuildQuality::HighQualitySah => {
            build_sah_recursive(&items, &mut order, 0, items.len(), max_leaf, &mut bin_nodes)
        }
        BuildQuality::FastLbvh => build_lbvh(&items, &mut order, max_leaf, &mut bin_nodes),
    };

    // Pack into 8-wide tree starting at byte offset 128 (`ACCEL_HEADER_BYTES`).
    let mut node_dwords: Vec<[u32; 32]> = Vec::with_capacity(tris.len());
    let mut internal_count = 0u32;
    let mut leaf_count = 0u32;

    // Force a root box node at slot 0 (byte offset 128 -> 0x15) even for tiny meshes.
    node_dwords.push([0u32; 32]);
    internal_count += 1;

    struct PendingBox {
        slot: usize,
        children: Vec<usize>,
        parent_ptr: u32,
        child_index: u8,
    }

    let root_children = match &bin_nodes[root_bin] {
        BinNode::Leaf { .. } => vec![root_bin],
        BinNode::Internal { .. } => collect_8_children(&bin_nodes, root_bin),
    };

    let mut queue = VecDeque::with_capacity(tris.len() / 2 + 1);
    queue.push_back(PendingBox {
        slot: 0,
        children: root_children,
        parent_ptr: INVALID_NODE,
        child_index: 0,
    });

    enum LeafPacked {
        Single([u32; 32]),
        Multi(Vec<[u32; 32]>),
    }

    let mut child_inputs = Vec::with_capacity(8);
    let mut internal_children = Vec::with_capacity(8);
    let mut leaf_children: Vec<(u8, [f32; 3], [f32; 3], LeafPacked)> = Vec::with_capacity(8);
    let mut leaf_block_map: Vec<(u8, u8)> = Vec::with_capacity(8);

    while let Some(pending) = queue.pop_front() {
        child_inputs.clear();
        internal_children.clear();
        leaf_children.clear();
        leaf_block_map.clear();

        for (c_idx, &bin_idx) in pending.children.iter().enumerate() {
            match &bin_nodes[bin_idx] {
                BinNode::Internal { min, max, .. } => {
                    internal_children.push((c_idx as u8, bin_idx, *min, *max));
                }
                BinNode::Leaf { start, end, min, max } => {
                    let slice = &order[*start..*end];
                    let packed = if !opts.compress_leaves && !slice.is_empty() && slice.len() <= 2 {
                        let t0 = tris[slice[0]].to_primitive();
                        let t1 = slice.get(1).map(|&i| tris[i].to_primitive());
                        LeafPacked::Single(PrimitiveStructure::pack_uncompressed_pair(t0, t1, true)?)
                    } else {
                        let leaf_nodes = pack_leaf_tris(tris, slice, opts.compress_leaves)?;
                        let mut dwords = Vec::with_capacity(leaf_nodes.len());
                        for blk in leaf_nodes {
                            dwords.push(blk.pack()?);
                        }
                        LeafPacked::Multi(dwords)
                    };
                    leaf_children.push((c_idx as u8, *min, *max, packed));
                }
            }
        }

        let internal_base_slot = node_dwords.len();
        let internal_base_ptr = if internal_children.is_empty() {
            INVALID_NODE
        } else {
            let off = (ACCEL_HEADER_BYTES + internal_base_slot * NODE_ALIGN_BYTES) as u64;
            pack_node_ptr(off, NodeType::BoxQuantizedBvh8)?
        };
        let parent_self_ptr = pack_node_ptr(
            (ACCEL_HEADER_BYTES + pending.slot * NODE_ALIGN_BYTES) as u64,
            NodeType::BoxQuantizedBvh8,
        )?;

        for &(c_idx, bin_idx, _, _) in &internal_children {
            let child_slot = node_dwords.len();
            node_dwords.push([0u32; 32]);
            internal_count += 1;
            let grand_children = collect_8_children(&bin_nodes, bin_idx);
            queue.push_back(PendingBox {
                slot: child_slot,
                children: grand_children,
                parent_ptr: parent_self_ptr,
                child_index: c_idx,
            });
        }

        let leaf_base_slot = node_dwords.len();
        let leaf_base_ptr = if leaf_children.is_empty() {
            INVALID_NODE
        } else {
            let off = (ACCEL_HEADER_BYTES + leaf_base_slot * NODE_ALIGN_BYTES) as u64;
            pack_node_ptr(off, NodeType::Triangle0)?
        };

        for (c_idx, _, _, packed) in leaf_children.drain(..) {
            let block_count = match &packed {
                LeafPacked::Single(_) => 1u8,
                LeafPacked::Multi(v) => {
                    if v.is_empty() || v.len() > 15 {
                        return Err(RtError::OutOfBounds {
                            what: "leaf PrimitiveStructure block count",
                            value: v.len() as u64,
                            max: 15,
                        });
                    }
                    v.len() as u8
                }
            };
            match packed {
                LeafPacked::Single(dw) => {
                    node_dwords.push(dw);
                    leaf_count += 1;
                }
                LeafPacked::Multi(dwords) => {
                    for dw in dwords {
                        node_dwords.push(dw);
                        leaf_count += 1;
                    }
                }
            }
            leaf_block_map.push((c_idx, block_count));
        }

        for &bin_idx in &pending.children {
            match &bin_nodes[bin_idx] {
                BinNode::Internal { min, max, .. } => {
                    child_inputs.push(BoxChildInput {
                        min: *min,
                        max: *max,
                        node_type: NodeType::BoxQuantizedBvh8,
                        node_range: 1,
                        instance_mask: 0xff,
                        culling_flags: 0,
                    });
                }
                BinNode::Leaf { min, max, .. } => {
                    let c_idx = child_inputs.len() as u8;
                    let range = leaf_block_map
                        .iter()
                        .find(|(idx, _)| *idx == c_idx)
                        .map(|(_, r)| *r)
                        .unwrap_or(1);
                    child_inputs.push(BoxChildInput {
                        min: *min,
                        max: *max,
                        node_type: NodeType::Triangle0,
                        node_range: range,
                        instance_mask: 0xff,
                        culling_flags: 0,
                    });
                }
            }
        }

        let box_node = QuantizedBvh8BoxNode::from_children(
            internal_base_ptr,
            leaf_base_ptr,
            pending.parent_ptr,
            pending.child_index,
            &child_inputs,
        )?;
        node_dwords[pending.slot] = box_node.pack();
    }

    finalize_built_bvh(
        AccelStructKind::BottomLevel,
        ROOT_NODE_PTR,
        opts.base_va,
        scene_min,
        scene_max,
        internal_count,
        leaf_count,
        tris.len() as u32,
        &node_dwords,
        Vec::new(),
    )
}

/// Procedural axis-aligned bounding box input for [`build_blas_aabbs`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AabbInput {
    /// Minimum `[x, y, z]` corner in BLAS object space.
    pub min: [f32; 3],
    /// Maximum `[x, y, z]` corner in BLAS object space.
    pub max: [f32; 3],
    /// 30-bit geometry index.
    pub geom_id: u32,
    /// 29-bit primitive index within `geom_id`.
    pub prim_id: u32,
    /// Whether `VK_GEOMETRY_OPAQUE_BIT_KHR` is set on the geometry.
    pub opaque: bool,
}

/// Build a GFX12 BVH8 bottom-level acceleration structure from procedural AABBs.
pub fn build_blas_aabbs(aabbs: &[AabbInput], opts: BuildOptions) -> Result<BuiltBvh, RtError> {
    if (opts.base_va & 0xff) != 0 {
        return Err(RtError::UnalignedAddress {
            what: "BuildOptions.base_va",
            va: opts.base_va,
            required_align: 256,
        });
    }
    if aabbs.len() > MAX_PRIMITIVES {
        return Err(RtError::OutOfBounds {
            what: "AABB count",
            value: aabbs.len() as u64,
            max: MAX_PRIMITIVES as u64,
        });
    }
    if aabbs.is_empty() {
        return Ok(empty_bvh(AccelStructKind::BottomLevel, opts.base_va));
    }

    let mut items: Vec<BuildItem> = Vec::with_capacity(aabbs.len());
    let mut scene_min = [f32::INFINITY; 3];
    let mut scene_max = [f32::NEG_INFINITY; 3];
    for aabb in aabbs {
        for axis in 0..3 {
            if !aabb.min[axis].is_finite() || !aabb.max[axis].is_finite() || aabb.min[axis] > aabb.max[axis] {
                return Err(RtError::InvalidEncoding {
                    what: "invalid AABB bounds",
                    raw: aabb.min[axis].to_bits(),
                });
            }
            scene_min[axis] = scene_min[axis].min(aabb.min[axis]);
            scene_max[axis] = scene_max[axis].max(aabb.max[axis]);
        }
        items.push(BuildItem {
            min: aabb.min,
            max: aabb.max,
            centroid: [
                0.5 * (aabb.min[0] + aabb.max[0]),
                0.5 * (aabb.min[1] + aabb.max[1]),
                0.5 * (aabb.min[2] + aabb.max[2]),
            ],
        });
    }

    let mut order: Vec<usize> = (0..items.len()).collect();
    let mut bin_nodes = Vec::with_capacity(items.len() * 2);
    let root_bin = match opts.quality {
        BuildQuality::HighQualitySah => {
            build_sah_recursive(&items, &mut order, 0, items.len(), 1, &mut bin_nodes)
        }
        BuildQuality::FastLbvh => build_lbvh(&items, &mut order, 1, &mut bin_nodes),
    };

    let mut node_dwords: Vec<[u32; 32]> = Vec::with_capacity(aabbs.len() * 2);
    let mut internal_count = 0u32;
    let mut leaf_count = 0u32;

    node_dwords.push([0u32; 32]);
    internal_count += 1;

    struct PendingBox {
        slot: usize,
        children: Vec<usize>,
        parent_ptr: u32,
        child_index: u8,
    }

    let root_children = match &bin_nodes[root_bin] {
        BinNode::Leaf { .. } => vec![root_bin],
        BinNode::Internal { .. } => collect_8_children(&bin_nodes, root_bin),
    };

    let mut queue = VecDeque::with_capacity(aabbs.len() + 1);
    queue.push_back(PendingBox {
        slot: 0,
        children: root_children,
        parent_ptr: INVALID_NODE,
        child_index: 0,
    });

    while let Some(pending) = queue.pop_front() {
        let mut child_inputs = Vec::with_capacity(pending.children.len());
        let mut internal_children = Vec::new();
        let mut leaf_children = Vec::new();

        for (c_idx, &bin_idx) in pending.children.iter().enumerate() {
            match &bin_nodes[bin_idx] {
                BinNode::Internal { min, max, .. } => {
                    internal_children.push((c_idx as u8, bin_idx, *min, *max));
                }
                BinNode::Leaf { start, end, min, max } => {
                    if end - start != 1 {
                        return Err(RtError::OutOfBounds {
                            what: "procedural BLAS leaf count",
                            value: (end - start) as u64,
                            max: 1,
                        });
                    }
                    let aabb_idx = order[*start];
                    leaf_children.push((aabb_idx, *min, *max));
                }
            }
        }

        let parent_self_ptr = pack_node_ptr(
            (ACCEL_HEADER_BYTES + pending.slot * NODE_ALIGN_BYTES) as u64,
            NodeType::BoxQuantizedBvh8,
        )?;

        let internal_base_slot = node_dwords.len();
        let internal_base_ptr = if internal_children.is_empty() {
            INVALID_NODE
        } else {
            let off = (ACCEL_HEADER_BYTES + internal_base_slot * NODE_ALIGN_BYTES) as u64;
            pack_node_ptr(off, NodeType::BoxQuantizedBvh8)?
        };

        for (c_idx, bin_idx, _, _) in &internal_children {
            let child_slot = node_dwords.len();
            node_dwords.push([0u32; 32]);
            internal_count += 1;
            let grand_children = collect_8_children(&bin_nodes, *bin_idx);
            queue.push_back(PendingBox {
                slot: child_slot,
                children: grand_children,
                parent_ptr: parent_self_ptr,
                child_index: *c_idx,
            });
        }

        let leaf_base_slot = node_dwords.len();
        let leaf_base_ptr = if leaf_children.is_empty() {
            INVALID_NODE
        } else {
            let off = (ACCEL_HEADER_BYTES + leaf_base_slot * NODE_ALIGN_BYTES) as u64;
            pack_node_ptr(off, NodeType::Procedural)?
        };

        for (aabb_idx, _, _) in &leaf_children {
            let aabb = aabbs[*aabb_idx];
            let mut dw = [0u32; NODE_DWORDS];
            dw[0] = aabb.prim_id;
            dw[1] = aabb.geom_id;
            dw[2] = u32::from(aabb.opaque);
            node_dwords.push(dw);
            leaf_count += 1;
        }

        for &bin_idx in &pending.children {
            match &bin_nodes[bin_idx] {
                BinNode::Internal { min, max, .. } => {
                    child_inputs.push(BoxChildInput {
                        min: *min,
                        max: *max,
                        node_type: NodeType::BoxQuantizedBvh8,
                        node_range: 1,
                        instance_mask: 0xff,
                        culling_flags: 0,
                    });
                }
                BinNode::Leaf { min, max, .. } => {
                    child_inputs.push(BoxChildInput {
                        min: *min,
                        max: *max,
                        node_type: NodeType::Procedural,
                        node_range: 1,
                        instance_mask: 0xff,
                        culling_flags: 0,
                    });
                }
            }
        }

        let box_node = QuantizedBvh8BoxNode::from_children(
            internal_base_ptr,
            leaf_base_ptr,
            pending.parent_ptr,
            pending.child_index,
            &child_inputs,
        )?;
        node_dwords[pending.slot] = box_node.pack();
    }

    finalize_built_bvh(
        AccelStructKind::BottomLevel,
        ROOT_NODE_PTR,
        opts.base_va,
        scene_min,
        scene_max,
        internal_count,
        leaf_count,
        aabbs.len() as u32,
        &node_dwords,
        Vec::new(),
    )
}

/// Build a GFX12 BVH8 TLAS from [`InstanceInput`] entries.
pub fn build_tlas(instances: &[InstanceInput], opts: BuildOptions) -> Result<BuiltBvh, RtError> {
    if (opts.base_va & 0xff) != 0 {
        return Err(RtError::UnalignedAddress {
            what: "BuildOptions.base_va",
            va: opts.base_va,
            required_align: 256,
        });
    }
    if instances.len() > MAX_INSTANCES {
        return Err(RtError::OutOfBounds {
            what: "instance count",
            value: instances.len() as u64,
            max: MAX_INSTANCES as u64,
        });
    }
    if instances.is_empty() {
        return Ok(empty_bvh(AccelStructKind::TopLevel, opts.base_va));
    }

    let mut items: Vec<BuildItem> = Vec::with_capacity(instances.len());
    let mut scene_min = [f32::INFINITY; 3];
    let mut scene_max = [f32::NEG_INFINITY; 3];
    let mut inv_mats = Vec::with_capacity(instances.len());

    for inst in instances {
        if (inst.blas_va & 0xff) != 0 {
            return Err(RtError::UnalignedAddress {
                what: "InstanceInput.blas_va",
                va: inst.blas_va,
                required_align: 256,
            });
        }
        inv_mats.push(invert_3x4(&inst.object_to_world)?);
        let (wmin, wmax) =
            transform_aabb(&inst.object_to_world, inst.blas_aabb_min, inst.blas_aabb_max);
        for a in 0..3 {
            scene_min[a] = scene_min[a].min(wmin[a]);
            scene_max[a] = scene_max[a].max(wmax[a]);
        }
        items.push(BuildItem {
            min: wmin,
            max: wmax,
            centroid: [
                0.5 * (wmin[0] + wmax[0]),
                0.5 * (wmin[1] + wmax[1]),
                0.5 * (wmin[2] + wmax[2]),
            ],
        });
    }

    let mut order: Vec<usize> = (0..items.len()).collect();
    let mut bin_nodes = Vec::with_capacity(items.len() * 2);
    let root_bin = match opts.quality {
        BuildQuality::HighQualitySah => {
            build_sah_recursive(&items, &mut order, 0, items.len(), 1, &mut bin_nodes)
        }
        BuildQuality::FastLbvh => build_lbvh(&items, &mut order, 1, &mut bin_nodes),
    };

    let mut node_dwords: Vec<[u32; 32]> = Vec::new();
    let mut internal_count = 0u32;
    let mut leaf_count = 0u32;
    let mut instance_node_offsets = vec![0usize; instances.len()];

    node_dwords.push([0u32; 32]);
    internal_count += 1;

    struct PendingBox {
        slot: usize,
        children: Vec<usize>,
        parent_ptr: u32,
        child_index: u8,
    }

    let root_children = match &bin_nodes[root_bin] {
        BinNode::Leaf { .. } => vec![root_bin],
        BinNode::Internal { .. } => collect_8_children(&bin_nodes, root_bin),
    };

    let mut queue = VecDeque::new();
    queue.push_back(PendingBox {
        slot: 0,
        children: root_children,
        parent_ptr: INVALID_NODE,
        child_index: 0,
    });

    while let Some(pending) = queue.pop_front() {
        let mut child_inputs = Vec::with_capacity(pending.children.len());
        let mut internal_children = Vec::new();
        let mut leaf_children = Vec::new();

        for (c_idx, &bin_idx) in pending.children.iter().enumerate() {
            match &bin_nodes[bin_idx] {
                BinNode::Internal { min, max, .. } => {
                    internal_children.push((c_idx as u8, bin_idx, *min, *max));
                }
                BinNode::Leaf { start, end, min, max } => {
                    if end - start != 1 {
                        return Err(RtError::OutOfBounds {
                            what: "TLAS leaf instance count",
                            value: (end - start) as u64,
                            max: 1,
                        });
                    }
                    let inst_idx = order[*start];
                    leaf_children.push((inst_idx, *min, *max));
                }
            }
        }

        let parent_self_ptr = pack_node_ptr(
            (ACCEL_HEADER_BYTES + pending.slot * NODE_ALIGN_BYTES) as u64,
            NodeType::BoxQuantizedBvh8,
        )?;

        let internal_base_slot = node_dwords.len();
        let internal_base_ptr = if internal_children.is_empty() {
            INVALID_NODE
        } else {
            let off = (ACCEL_HEADER_BYTES + internal_base_slot * NODE_ALIGN_BYTES) as u64;
            pack_node_ptr(off, NodeType::BoxQuantizedBvh8)?
        };

        for (c_idx, bin_idx, _, _) in &internal_children {
            let child_slot = node_dwords.len();
            node_dwords.push([0u32; 32]);
            internal_count += 1;
            let grand_children = collect_8_children(&bin_nodes, *bin_idx);
            queue.push_back(PendingBox {
                slot: child_slot,
                children: grand_children,
                parent_ptr: parent_self_ptr,
                child_index: *c_idx,
            });
        }

        let leaf_base_slot = node_dwords.len();
        let leaf_base_ptr = if leaf_children.is_empty() {
            INVALID_NODE
        } else {
            let off = (ACCEL_HEADER_BYTES + leaf_base_slot * NODE_ALIGN_BYTES) as u64;
            pack_node_ptr(off, NodeType::Instance)?
        };

        for (inst_idx, _, _) in &leaf_children {
            let inst = instances[*inst_idx];
            let slot = node_dwords.len();
            let byte_off = ACCEL_HEADER_BYTES + slot * NODE_ALIGN_BYTES;
            instance_node_offsets[*inst_idx] = byte_off;
            let hw = HwInstanceNode {
                world_to_object: inv_mats[*inst_idx],
                blas_va: inst.blas_va,
                instance_custom_index: inst.instance_custom_index,
                mask: inst.mask,
                sbt_offset: inst.sbt_offset,
                flags: inst.flags,
                object_to_world: inst.object_to_world,
                instance_id: inst.instance_id,
                blas_root_node_ptr: inst.blas_root_node_ptr,
                parent_pointer: parent_self_ptr,
                reserved_meta: 0,
            };
            node_dwords.push(hw.pack()?);
            leaf_count += 1;
        }

        for &bin_idx in &pending.children {
            match &bin_nodes[bin_idx] {
                BinNode::Internal { min, max, .. } => {
                    child_inputs.push(BoxChildInput {
                        min: *min,
                        max: *max,
                        node_type: NodeType::BoxQuantizedBvh8,
                        node_range: 1,
                        instance_mask: 0xff,
                        culling_flags: 0,
                    });
                }
                BinNode::Leaf { start, min, max, .. } => {
                    let inst = instances[order[*start]];
                    child_inputs.push(BoxChildInput {
                        min: *min,
                        max: *max,
                        node_type: NodeType::Instance,
                        node_range: 1,
                        instance_mask: inst.mask,
                        culling_flags: 0,
                    });
                }
            }
        }

        let box_node = QuantizedBvh8BoxNode::from_children(
            internal_base_ptr,
            leaf_base_ptr,
            pending.parent_ptr,
            pending.child_index,
            &child_inputs,
        )?;
        node_dwords[pending.slot] = box_node.pack();
    }

    finalize_built_bvh(
        AccelStructKind::TopLevel,
        ROOT_NODE_PTR,
        opts.base_va,
        scene_min,
        scene_max,
        internal_count,
        leaf_count,
        instances.len() as u32,
        &node_dwords,
        instance_node_offsets,
    )
}

/// Triangle slice for one geometry passed to [`refit_blas_geometries`].
#[derive(Debug, Clone, Copy)]
pub struct BlasGeometryInput<'a> {
    /// 30-bit geometry index (`geom_id` stored during `build_blas`).
    pub geom_id: u32,
    /// Updated triangle vertex positions `[[v0, v1, v2], ...]` indexed by `prim_id`.
    pub triangles: &'a [[[f32; 3]; 3]],
}

/// Refit an existing GFX12 BVH8 BLAS buffer in place for updated triangle vertex
/// positions (`VK_BUILD_ACCELERATION_STRUCTURE_MODE_UPDATE_KHR`), preserving tree
/// topology.
///
/// Validates the header, node layout, primitive count, vertex finiteness, and
/// leaf capacity before mutating `bvh_bytes`.
pub fn refit_blas(bvh_bytes: &mut [u8], triangles: &[[[f32; 3]; 3]]) -> Result<(), RtError> {
    if triangles.len() > MAX_PRIMITIVES {
        return Err(RtError::OutOfBounds {
            what: "triangle count",
            value: triangles.len() as u64,
            max: MAX_PRIMITIVES as u64,
        });
    }
    validate_finite_triangles(triangles)?;
    let mut seen = vec![false; triangles.len()];
    refit_blas_with_lookup(bvh_bytes, triangles.len(), |_geom_id, prim_id| {
        let idx = usize::try_from(prim_id).map_err(|_| RtError::OutOfBounds {
            what: "BLAS refit prim_id",
            value: u64::from(prim_id),
            max: triangles.len().saturating_sub(1) as u64,
        })?;
        let tri = triangles.get(idx).ok_or(RtError::OutOfBounds {
            what: "BLAS refit prim_id",
            value: u64::from(prim_id),
            max: triangles.len().saturating_sub(1) as u64,
        })?;
        if seen[idx] {
            return Err(RtError::InvalidEncoding {
                what: "duplicate prim_id in refit_blas (use refit_blas_geometries)",
                raw: prim_id,
            });
        }
        seen[idx] = true;
        Ok(*tri)
    })
}

/// Refit an existing multi-geometry GFX12 BVH8 BLAS buffer in place by matching
/// `(geom_id, prim_id)` against `geometries`.
///
/// Validates the header, node layout, total primitive count, vertex finiteness,
/// and leaf capacity before mutating `bvh_bytes`.
pub fn refit_blas_geometries(
    bvh_bytes: &mut [u8],
    geometries: &[BlasGeometryInput<'_>],
) -> Result<(), RtError> {
    if geometries.len() > MAX_PRIMITIVES {
        return Err(RtError::OutOfBounds {
            what: "geometry count",
            value: geometries.len() as u64,
            max: MAX_PRIMITIVES as u64,
        });
    }
    type GeomEntry<'a> = (usize, &'a [[[f32; 3]; 3]]);
    let mut total_tris = 0usize;
    let mut geom_map: HashMap<u32, GeomEntry<'_>> = HashMap::with_capacity(geometries.len());
    let mut seen: Vec<Vec<bool>> = Vec::with_capacity(geometries.len());

    for (slot, g) in geometries.iter().enumerate() {
        if g.geom_id > 0x3fff_ffff {
            return Err(RtError::OutOfBounds {
                what: "BlasGeometryInput.geom_id",
                value: u64::from(g.geom_id),
                max: 0x3fff_ffff,
            });
        }
        if g.triangles.len() > 0x7fff_ffff {
            return Err(RtError::OutOfBounds {
                what: "BlasGeometryInput.triangles",
                value: g.triangles.len() as u64,
                max: 0x7fff_ffff,
            });
        }
        total_tris = total_tris
            .checked_add(g.triangles.len())
            .filter(|&n| n <= MAX_PRIMITIVES)
            .ok_or(RtError::OutOfBounds {
                what: "triangle count",
                value: MAX_PRIMITIVES as u64 + 1,
                max: MAX_PRIMITIVES as u64,
            })?;
        validate_finite_triangles(g.triangles)?;
        if geom_map.insert(g.geom_id, (slot, g.triangles)).is_some() {
            return Err(RtError::InvalidEncoding {
                what: "duplicate geom_id in refit_blas_geometries",
                raw: g.geom_id,
            });
        }
        seen.push(vec![false; g.triangles.len()]);
    }

    refit_blas_with_lookup(bvh_bytes, total_tris, |geom_id, prim_id| {
        let &(slot, tris) = geom_map.get(&geom_id).ok_or(RtError::OutOfBounds {
            what: "BLAS refit geom_id",
            value: u64::from(geom_id),
            max: 0x3fff_ffff,
        })?;
        let idx = usize::try_from(prim_id).map_err(|_| RtError::OutOfBounds {
            what: "BLAS refit prim_id",
            value: u64::from(prim_id),
            max: tris.len().saturating_sub(1) as u64,
        })?;
        let tri = tris.get(idx).ok_or(RtError::OutOfBounds {
            what: "BLAS refit prim_id",
            value: u64::from(prim_id),
            max: tris.len().saturating_sub(1) as u64,
        })?;
        if seen[slot][idx] {
            return Err(RtError::InvalidEncoding {
                what: "duplicate (geom_id, prim_id) in BLAS leaf",
                raw: prim_id,
            });
        }
        seen[slot][idx] = true;
        Ok(*tri)
    })
}

/// Refit an existing GFX12 BVH8 TLAS buffer in place for updated instances
/// (`VK_BUILD_ACCELERATION_STRUCTURE_MODE_UPDATE_KHR`), preserving tree
/// topology.
///
/// Validates the TLAS header, node layout, instance count, transform finiteness
/// and invertibility, 256-byte aligned non-zero BLAS VAs, and `blas_headers`
/// bounds before mutating `bvh_bytes`.
pub fn refit_tlas(
    bvh_bytes: &mut [u8],
    instances: &[InstanceInput],
    blas_headers: &[AccelStructHeader],
) -> Result<(), RtError> {
    if instances.len() > MAX_INSTANCES {
        return Err(RtError::OutOfBounds {
            what: "instance count",
            value: instances.len() as u64,
            max: MAX_INSTANCES as u64,
        });
    }
    let mut hdr = validate_header_for_refit(bvh_bytes, AccelStructKind::TopLevel)?;
    if instances.len() != hdr.primitive_count as usize {
        return Err(RtError::InvalidLength {
            what: "TLAS refit instance count",
            expected: hdr.primitive_count as usize,
            got: instances.len(),
        });
    }

    let mut blas_map: HashMap<u64, &AccelStructHeader> = HashMap::with_capacity(blas_headers.len());
    for bh in blas_headers {
        if bh.kind != AccelStructKind::BottomLevel {
            return Err(RtError::InvalidEncoding {
                what: "refit_tlas blas_headers kind",
                raw: bh.kind as u32,
            });
        }
        if bh.self_va == 0 || (bh.self_va & 0xff) != 0 {
            return Err(RtError::UnalignedAddress {
                what: "refit_tlas BLAS header self_va",
                va: bh.self_va,
                required_align: 256,
            });
        }
        validate_aabb("refit_tlas BLAS header AABB", bh.aabb_min, bh.aabb_max)?;
        if let Some(prev) = blas_map.insert(bh.self_va, bh) {
            if *prev != *bh {
                return Err(RtError::InvalidEncoding {
                    what: "conflicting BLAS headers for same self_va",
                    raw: bh.self_va as u32,
                });
            }
        }
    }

    let mut prepared_hw: Vec<HwInstanceNode> = Vec::with_capacity(instances.len());
    let mut prepared_aabbs: Vec<([f32; 3], [f32; 3])> = Vec::with_capacity(instances.len());
    let mut inst_map: HashMap<u32, usize> = HashMap::with_capacity(instances.len());

    for (idx, inst) in instances.iter().enumerate() {
        if inst.blas_va == 0 || (inst.blas_va & 0xff) != 0 {
            return Err(RtError::UnalignedAddress {
                what: "InstanceInput.blas_va",
                va: inst.blas_va,
                required_align: 256,
            });
        }
        validate_aabb(
            "InstanceInput BLAS AABB",
            inst.blas_aabb_min,
            inst.blas_aabb_max,
        )?;
        let bh = blas_map.get(&inst.blas_va).ok_or(RtError::OutOfBounds {
            what: "TLAS refit blas_va header lookup",
            value: inst.blas_va,
            max: u64::MAX,
        })?;
        if inst.blas_root_node_ptr != bh.root_node_ptr {
            return Err(RtError::InvalidEncoding {
                what: "InstanceInput.blas_root_node_ptr mismatch with BLAS header",
                raw: inst.blas_root_node_ptr,
            });
        }
        let inv = invert_3x4(&inst.object_to_world)?;
        let (wmin, wmax) = transform_aabb(&inst.object_to_world, bh.aabb_min, bh.aabb_max);
        validate_aabb("transformed TLAS instance AABB", wmin, wmax)?;

        let hw = HwInstanceNode {
            world_to_object: inv,
            blas_va: inst.blas_va,
            instance_custom_index: inst.instance_custom_index,
            mask: inst.mask,
            sbt_offset: inst.sbt_offset,
            flags: inst.flags,
            object_to_world: inst.object_to_world,
            instance_id: inst.instance_id,
            blas_root_node_ptr: inst.blas_root_node_ptr,
            parent_pointer: INVALID_NODE,
            reserved_meta: 0,
        };
        let _ = hw.pack()?;
        if inst_map.insert(inst.instance_id, idx).is_some() {
            return Err(RtError::InvalidEncoding {
                what: "duplicate instance_id in refit_tlas",
                raw: inst.instance_id,
            });
        }
        prepared_hw.push(hw);
        prepared_aabbs.push((wmin, wmax));
    }

    if hdr.root_node_ptr == INVALID_NODE {
        return Ok(());
    }

    let mut seen_inst = vec![false; instances.len()];
    let mut leaf_updates: Vec<(usize, [u32; NODE_DWORDS])> = Vec::with_capacity(instances.len());
    let mut matched_instances = 0usize;

    let (box_updates, (root_min, root_max)) =
        walk_and_refit_boxes(bvh_bytes, &hdr, |child_off, ty, range_blocks| {
            if ty != NodeType::Instance {
                return Err(RtError::InvalidEncoding {
                    what: "unexpected TLAS child node type",
                    raw: ty as u32,
                });
            }
            if range_blocks != 1 {
                return Err(RtError::OutOfBounds {
                    what: "TLAS HwInstanceNode block range",
                    value: u64::from(range_blocks),
                    max: 1,
                });
            }
            let orig = HwInstanceNode::from_bytes(&bvh_bytes[child_off..child_off + NODE_ALIGN_BYTES])?;
            let &inst_idx = inst_map.get(&orig.instance_id).ok_or(RtError::OutOfBounds {
                what: "TLAS refit instance_id lookup",
                value: u64::from(orig.instance_id),
                max: u64::MAX,
            })?;
            if seen_inst[inst_idx] {
                return Err(RtError::InvalidEncoding {
                    what: "duplicate HwInstanceNode instance_id in TLAS",
                    raw: orig.instance_id,
                });
            }
            seen_inst[inst_idx] = true;
            matched_instances += 1;

            let updated = HwInstanceNode {
                parent_pointer: orig.parent_pointer,
                reserved_meta: orig.reserved_meta,
                ..prepared_hw[inst_idx]
            };
            leaf_updates.push((child_off, updated.pack()?));
            Ok((prepared_aabbs[inst_idx], Some(updated.mask)))
        })?;

    if matched_instances != instances.len() {
        return Err(RtError::InvalidLength {
            what: "TLAS refit matched instance count",
            expected: instances.len(),
            got: matched_instances,
        });
    }

    hdr.aabb_min = root_min;
    hdr.aabb_max = root_max;
    commit_refit_updates(bvh_bytes, &hdr, &leaf_updates, &box_updates);
    Ok(())
}

fn validate_finite_triangles(triangles: &[[[f32; 3]; 3]]) -> Result<(), RtError> {
    for tri in triangles {
        for v in tri {
            for &c in v {
                if !c.is_finite() {
                    return Err(RtError::InvalidEncoding {
                        what: "non-finite triangle vertex",
                        raw: c.to_bits(),
                    });
                }
            }
        }
    }
    Ok(())
}

fn validate_aabb(what: &'static str, min: [f32; 3], max: [f32; 3]) -> Result<(), RtError> {
    for a in 0..3 {
        if !min[a].is_finite() || !max[a].is_finite() || min[a] > max[a] {
            return Err(RtError::InvalidEncoding {
                what,
                raw: min[a].to_bits(),
            });
        }
    }
    Ok(())
}

fn validate_header_for_refit(
    bvh_bytes: &[u8],
    expected_kind: AccelStructKind,
) -> Result<AccelStructHeader, RtError> {
    let hdr = AccelStructHeader::from_bytes(bvh_bytes)?;
    if hdr.kind != expected_kind {
        return Err(RtError::InvalidEncoding {
            what: "AccelStructHeader.kind",
            raw: hdr.kind as u32,
        });
    }
    if (hdr.self_va & 0xff) != 0 {
        return Err(RtError::UnalignedAddress {
            what: "AccelStructHeader.self_va",
            va: hdr.self_va,
            required_align: 256,
        });
    }
    let size_bytes = usize::try_from(hdr.size_bytes).map_err(|_| RtError::OutOfBounds {
        what: "AccelStructHeader.size_bytes",
        value: hdr.size_bytes,
        max: usize::MAX as u64,
    })?;
    if size_bytes < ACCEL_HEADER_BYTES || (size_bytes % NODE_ALIGN_BYTES) != 0 {
        return Err(RtError::InvalidLength {
            what: "AccelStructHeader.size_bytes",
            expected: ACCEL_HEADER_BYTES,
            got: size_bytes,
        });
    }
    if bvh_bytes.len() < size_bytes {
        return Err(RtError::InvalidLength {
            what: "BVH buffer",
            expected: size_bytes,
            got: bvh_bytes.len(),
        });
    }
    let num_slots = (size_bytes - ACCEL_HEADER_BYTES) / NODE_ALIGN_BYTES;
    if hdr.root_node_ptr == INVALID_NODE {
        if hdr.internal_node_count != 0 || hdr.leaf_node_count != 0 || hdr.primitive_count != 0 {
            return Err(RtError::InvalidEncoding {
                what: "empty AccelStructHeader counts",
                raw: hdr.primitive_count,
            });
        }
    } else {
        let root_ty = node_ptr_type(hdr.root_node_ptr).ok_or(RtError::InvalidEncoding {
            what: "AccelStructHeader.root_node_ptr",
            raw: hdr.root_node_ptr,
        })?;
        if root_ty != NodeType::BoxQuantizedBvh8 {
            return Err(RtError::InvalidEncoding {
                what: "AccelStructHeader.root_node_ptr type",
                raw: root_ty as u32,
            });
        }
        let root_off = node_ptr_byte_offset(hdr.root_node_ptr);
        let root_off_usize = usize::try_from(root_off).map_err(|_| RtError::OutOfBounds {
            what: "AccelStructHeader.root_node_ptr offset",
            value: root_off,
            max: size_bytes as u64,
        })?;
        if root_off_usize < ACCEL_HEADER_BYTES
            || (root_off_usize % NODE_ALIGN_BYTES) != 0
            || root_off_usize
                .checked_add(NODE_ALIGN_BYTES)
                .is_none_or(|e| e > size_bytes)
        {
            return Err(RtError::OutOfBounds {
                what: "AccelStructHeader.root_node_ptr offset",
                value: root_off,
                max: size_bytes as u64,
            });
        }
        if hdr.internal_node_count == 0 || hdr.leaf_node_count == 0 || hdr.primitive_count == 0 {
            return Err(RtError::InvalidEncoding {
                what: "non-empty AccelStructHeader zero counts",
                raw: hdr.primitive_count,
            });
        }
        let total_nodes = (hdr.internal_node_count as usize)
            .checked_add(hdr.leaf_node_count as usize)
            .ok_or(RtError::OutOfBounds {
                what: "AccelStructHeader node count",
                value: u64::MAX,
                max: num_slots as u64,
            })?;
        if total_nodes > num_slots {
            return Err(RtError::OutOfBounds {
                what: "AccelStructHeader node count",
                value: total_nodes as u64,
                max: num_slots as u64,
            });
        }
    }
    Ok(hdr)
}

fn refit_blas_with_lookup<F>(
    bvh_bytes: &mut [u8],
    total_tris: usize,
    mut lookup_tri: F,
) -> Result<(), RtError>
where
    F: FnMut(u32, u32) -> Result<[[f32; 3]; 3], RtError>,
{
    let mut hdr = validate_header_for_refit(bvh_bytes, AccelStructKind::BottomLevel)?;
    if total_tris != hdr.primitive_count as usize {
        return Err(RtError::InvalidLength {
            what: "BLAS refit primitive_count",
            expected: hdr.primitive_count as usize,
            got: total_tris,
        });
    }
    if hdr.root_node_ptr == INVALID_NODE {
        return Ok(());
    }

    let mut leaf_updates: Vec<(usize, [u32; NODE_DWORDS])> =
        Vec::with_capacity(hdr.leaf_node_count as usize);
    let mut matched_tris = 0usize;

    let (box_updates, (root_min, root_max)) =
        walk_and_refit_boxes(bvh_bytes, &hdr, |child_off, ty, range_blocks| {
            if !ty.is_triangle() {
                return Err(RtError::InvalidEncoding {
                    what: "unexpected BLAS child node type",
                    raw: ty as u32,
                });
            }
            let mut leaf_min = [f32::INFINITY; 3];
            let mut leaf_max = [f32::NEG_INFINITY; 3];
            for blk_idx in 0..usize::from(range_blocks) {
                let blk_off = child_off + blk_idx * NODE_ALIGN_BYTES;
                let mut prim =
                    PrimitiveStructure::from_bytes(&bvh_bytes[blk_off..blk_off + NODE_ALIGN_BYTES])?;
                let expect_stop = blk_idx + 1 == usize::from(range_blocks);
                if prim.prim_range_stop != expect_stop {
                    return Err(RtError::InvalidEncoding {
                        what: "PrimitiveStructure.prim_range_stop",
                        raw: u32::from(prim.prim_range_stop),
                    });
                }
                for (t0, t1_opt) in &mut prim.pairs {
                    let verts0 = lookup_tri(t0.geom_id, t0.prim_id)?;
                    t0.v0 = verts0[0];
                    t0.v1 = verts0[1];
                    t0.v2 = verts0[2];
                    matched_tris += 1;
                    grow_tri_aabb(&mut leaf_min, &mut leaf_max, &verts0);
                    if let Some(ref mut t1) = t1_opt {
                        let verts1 = lookup_tri(t1.geom_id, t1.prim_id)?;
                        t1.v0 = verts1[0];
                        t1.v1 = verts1[1];
                        t1.v2 = verts1[2];
                        matched_tris += 1;
                        grow_tri_aabb(&mut leaf_min, &mut leaf_max, &verts1);
                    }
                }
                let dw = if !prim.compressed {
                    prim.pack()?
                } else {
                    let updated_tris = prim.triangles();
                    if let Some(mut pkt) = PrimitiveStructure::try_compressed(&updated_tris)? {
                        pkt.prim_range_stop = prim.prim_range_stop;
                        pkt.pack()?
                    } else if updated_tris.len() <= 2 {
                        let mut pkt = PrimitiveStructure::from_pair(
                            updated_tris[0],
                            updated_tris.get(1).copied(),
                        )?;
                        pkt.prim_range_stop = prim.prim_range_stop;
                        pkt.pack()?
                    } else {
                        return Err(RtError::OutOfBounds {
                            what: "compressed PrimitiveStructure refit capacity",
                            value: updated_tris.len().div_ceil(2) as u64,
                            max: 1,
                        });
                    }
                };
                leaf_updates.push((blk_off, dw));
            }
            validate_aabb("refit BLAS leaf AABB", leaf_min, leaf_max)?;
            Ok(((leaf_min, leaf_max), None))
        })?;

    if matched_tris != total_tris {
        return Err(RtError::InvalidLength {
            what: "BLAS refit matched primitive count",
            expected: total_tris,
            got: matched_tris,
        });
    }

    hdr.aabb_min = root_min;
    hdr.aabb_max = root_max;
    commit_refit_updates(bvh_bytes, &hdr, &leaf_updates, &box_updates);
    Ok(())
}

type BoxUpdateList = Vec<(usize, [u32; NODE_DWORDS])>;
type AabbPair = ([f32; 3], [f32; 3]);

fn walk_and_refit_boxes<F>(
    bvh_bytes: &[u8],
    hdr: &AccelStructHeader,
    mut refit_leaf: F,
) -> Result<(BoxUpdateList, AabbPair), RtError>
where
    F: FnMut(usize, NodeType, u8) -> Result<(([f32; 3], [f32; 3]), Option<u8>), RtError>,
{
    let size_bytes = hdr.size_bytes as usize;
    let num_slots = (size_bytes - ACCEL_HEADER_BYTES) / NODE_ALIGN_BYTES;
    let root_off = node_ptr_byte_offset(hdr.root_node_ptr) as usize;
    let root_slot = (root_off - ACCEL_HEADER_BYTES) / NODE_ALIGN_BYTES;

    let mut visited = vec![false; num_slots];
    visited[root_slot] = true;

    struct PendingBoxRefit {
        slot: usize,
        node: QuantizedBvh8BoxNode,
        child_slots: [(bool, usize); 8],
        child_masks: [Option<u8>; 8],
    }

    let mut box_order: Vec<PendingBoxRefit> =
        Vec::with_capacity(hdr.internal_node_count as usize);
    let mut leaf_aabbs: Vec<([f32; 3], [f32; 3])> = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back(root_slot);
    let mut visited_leaf_blocks = 0u32;

    while let Some(box_slot) = queue.pop_front() {
        let off = ACCEL_HEADER_BYTES + box_slot * NODE_ALIGN_BYTES;
        let box_node = QuantizedBvh8BoxNode::from_bytes(&bvh_bytes[off..off + NODE_ALIGN_BYTES])?;
        let child_count = usize::from(box_node.child_count);
        if child_count == 0 || child_count > 8 {
            return Err(RtError::OutOfBounds {
                what: "QuantizedBvh8BoxNode.child_count",
                value: u64::from(box_node.child_count),
                max: 8,
            });
        }
        for empty_slot in &box_node.child_infos[child_count..] {
            if empty_slot.node_range != 0 {
                return Err(RtError::InvalidEncoding {
                    what: "QuantizedBvh8BoxNode trailing child_info",
                    raw: u32::from(empty_slot.node_range),
                });
            }
        }

        let mut child_slots = [(false, 0usize); 8];
        let mut child_masks = [None; 8];

        for i in 0..child_count {
            let info = &box_node.child_infos[i];
            if info.node_range == 0 || info.node_range > 15 {
                return Err(RtError::OutOfBounds {
                    what: "ChildInfo.node_range",
                    value: u64::from(info.node_range),
                    max: 15,
                });
            }
            let ty = NodeType::from_raw(info.node_type).ok_or(RtError::InvalidEncoding {
                what: "ChildInfo.node_type",
                raw: u32::from(info.node_type),
            })?;
            let child_ptr = box_node.child_node_ptr(i).ok_or(RtError::InvalidEncoding {
                what: "QuantizedBvh8BoxNode child pointer",
                raw: i as u32,
            })?;
            let child_off_u64 = node_ptr_byte_offset(child_ptr);
            let child_off = usize::try_from(child_off_u64).map_err(|_| RtError::OutOfBounds {
                what: "BVH8 child node offset",
                value: child_off_u64,
                max: size_bytes as u64,
            })?;
            let range_blocks = usize::from(info.node_range);
            let range_bytes = range_blocks
                .checked_mul(NODE_ALIGN_BYTES)
                .ok_or(RtError::OutOfBounds {
                    what: "BVH8 child node byte range",
                    value: u64::MAX,
                    max: size_bytes as u64,
                })?;
            let end_off = child_off.checked_add(range_bytes).ok_or(RtError::OutOfBounds {
                what: "BVH8 child node end offset",
                value: u64::MAX,
                max: size_bytes as u64,
            })?;
            if child_off < ACCEL_HEADER_BYTES
                || (child_off % NODE_ALIGN_BYTES) != 0
                || end_off > size_bytes
            {
                return Err(RtError::OutOfBounds {
                    what: "BVH8 child node offset",
                    value: child_off_u64,
                    max: size_bytes as u64,
                });
            }
            let child_slot = (child_off - ACCEL_HEADER_BYTES) / NODE_ALIGN_BYTES;
            for slot_visited in &mut visited[child_slot..child_slot + range_blocks] {
                if *slot_visited {
                    return Err(RtError::InvalidEncoding {
                        what: "BVH8 node cycle or overlapping range",
                        raw: child_ptr,
                    });
                }
                *slot_visited = true;
            }

            if ty == NodeType::BoxQuantizedBvh8 {
                if range_blocks != 1 {
                    return Err(RtError::OutOfBounds {
                        what: "QuantizedBvh8BoxNode child range",
                        value: range_blocks as u64,
                        max: 1,
                    });
                }
                child_slots[i] = (true, child_slot);
                queue.push_back(child_slot);
            } else {
                visited_leaf_blocks = visited_leaf_blocks
                    .checked_add(u32::from(info.node_range))
                    .ok_or(RtError::OutOfBounds {
                        what: "BVH8 visited leaf blocks",
                        value: u64::MAX,
                        max: u64::from(hdr.leaf_node_count),
                    })?;
                let (leaf_aabb, new_mask) = refit_leaf(child_off, ty, info.node_range)?;
                let leaf_idx = leaf_aabbs.len();
                leaf_aabbs.push(leaf_aabb);
                child_slots[i] = (false, leaf_idx);
                child_masks[i] = new_mask;
            }
        }

        box_order.push(PendingBoxRefit {
            slot: box_slot,
            node: box_node,
            child_slots,
            child_masks,
        });
    }

    if box_order.len() != hdr.internal_node_count as usize {
        return Err(RtError::InvalidLength {
            what: "BVH8 reachable internal node count",
            expected: hdr.internal_node_count as usize,
            got: box_order.len(),
        });
    }
    if visited_leaf_blocks != hdr.leaf_node_count {
        return Err(RtError::InvalidLength {
            what: "BVH8 reachable leaf node count",
            expected: hdr.leaf_node_count as usize,
            got: visited_leaf_blocks as usize,
        });
    }

    let mut slot_aabbs = vec![([0.0f32; 3], [0.0f32; 3]); num_slots];
    let mut box_updates = Vec::with_capacity(box_order.len());

    for mut entry in box_order.into_iter().rev() {
        let cnt = usize::from(entry.node.child_count);
        let mut child_aabbs = Vec::with_capacity(cnt);
        for i in 0..cnt {
            if let Some(mask) = entry.child_masks[i] {
                entry.node.child_infos[i].instance_mask = mask;
            }
            let (is_internal, idx) = entry.child_slots[i];
            let aabb = if is_internal {
                slot_aabbs[idx]
            } else {
                leaf_aabbs[idx]
            };
            child_aabbs.push(aabb);
        }
        let node_aabb = entry.node.refit_bounds(&child_aabbs)?;
        slot_aabbs[entry.slot] = node_aabb;
        let off = ACCEL_HEADER_BYTES + entry.slot * NODE_ALIGN_BYTES;
        box_updates.push((off, entry.node.pack()));
    }

    Ok((box_updates, slot_aabbs[root_slot]))
}

fn commit_refit_updates(
    bvh_bytes: &mut [u8],
    hdr: &AccelStructHeader,
    leaf_updates: &[(usize, [u32; NODE_DWORDS])],
    box_updates: &[(usize, [u32; NODE_DWORDS])],
) {
    bvh_bytes[..ACCEL_HEADER_BYTES].copy_from_slice(&hdr.to_bytes());
    for &(off, ref dw) in leaf_updates {
        write_node_dwords(&mut bvh_bytes[off..off + NODE_ALIGN_BYTES], dw);
    }
    for &(off, ref dw) in box_updates {
        write_node_dwords(&mut bvh_bytes[off..off + NODE_ALIGN_BYTES], dw);
    }
}

fn write_node_dwords(dst: &mut [u8], dw: &[u32; NODE_DWORDS]) {
    for (i, word) in dw.iter().enumerate() {
        dst[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
}

fn grow_tri_aabb(bmin: &mut [f32; 3], bmax: &mut [f32; 3], verts: &[[f32; 3]; 3]) {
    for v in verts {
        for a in 0..3 {
            bmin[a] = bmin[a].min(v[a]);
            bmax[a] = bmax[a].max(v[a]);
        }
    }
}

fn empty_bvh(kind: AccelStructKind, base_va: u64) -> BuiltBvh {
    let header = AccelStructHeader {
        kind,
        root_node_ptr: INVALID_NODE,
        self_va: base_va,
        size_bytes: ACCEL_HEADER_BYTES as u64,
        aabb_min: [0.0; 3],
        aabb_max: [0.0; 3],
        internal_node_count: 0,
        leaf_node_count: 0,
        primitive_count: 0,
    };
    let bytes = header.to_bytes().to_vec();
    BuiltBvh {
        bytes,
        header,
        root_node_ptr: INVALID_NODE,
        base_va,
        instance_node_offsets: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_built_bvh(
    kind: AccelStructKind,
    root_node_ptr: u32,
    base_va: u64,
    aabb_min: [f32; 3],
    aabb_max: [f32; 3],
    internal_node_count: u32,
    leaf_node_count: u32,
    primitive_count: u32,
    node_dwords: &[[u32; 32]],
    instance_node_offsets: Vec<usize>,
) -> Result<BuiltBvh, RtError> {
    let total_bytes = ACCEL_HEADER_BYTES + node_dwords.len() * NODE_ALIGN_BYTES;
    let header = AccelStructHeader {
        kind,
        root_node_ptr,
        self_va: base_va,
        size_bytes: total_bytes as u64,
        aabb_min,
        aabb_max,
        internal_node_count,
        leaf_node_count,
        primitive_count,
    };
    let mut bytes = vec![0u8; total_bytes];
    bytes[..ACCEL_HEADER_BYTES].copy_from_slice(&header.to_bytes());
    for (slot_idx, dw) in node_dwords.iter().enumerate() {
        write_node_dwords(
            &mut bytes[ACCEL_HEADER_BYTES + slot_idx * NODE_ALIGN_BYTES
                ..ACCEL_HEADER_BYTES + (slot_idx + 1) * NODE_ALIGN_BYTES],
            dw,
        );
    }
    Ok(BuiltBvh {
        bytes,
        header,
        root_node_ptr,
        base_va,
        instance_node_offsets,
    })
}

fn pack_leaf_tris(
    tris: &[TriangleInput],
    slice: &[usize],
    compress: bool,
) -> Result<Vec<PrimitiveStructure>, RtError> {
    let prims: Vec<PrimitiveTriangle> = slice.iter().map(|&i| tris[i].to_primitive()).collect();
    if compress && prims.len() <= 8 {
        if let Some(pkt) = PrimitiveStructure::try_compressed(&prims)? {
            return Ok(vec![pkt]);
        }
    }
    let mut out = Vec::with_capacity((prims.len() + 1) / 2);
    for chunk in prims.chunks(2) {
        let t0 = chunk[0];
        let t1 = chunk.get(1).copied();
        let mut pkt = PrimitiveStructure::from_pair(t0, t1)?;
        pkt.prim_range_stop = false;
        out.push(pkt);
    }
    if out.len() > 15 {
        return Err(RtError::OutOfBounds {
            what: "leaf PrimitiveStructure block count",
            value: out.len() as u64,
            max: 15,
        });
    }
    if let Some(last) = out.last_mut() {
        last.prim_range_stop = true;
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct BuildItem {
    min: [f32; 3],
    max: [f32; 3],
    centroid: [f32; 3],
}

enum BinNode {
    Leaf {
        start: usize,
        end: usize,
        min: [f32; 3],
        max: [f32; 3],
    },
    Internal {
        left: usize,
        right: usize,
        min: [f32; 3],
        max: [f32; 3],
    },
}

impl BinNode {
    fn bounds(&self) -> ([f32; 3], [f32; 3]) {
        match *self {
            Self::Leaf { min, max, .. } | Self::Internal { min, max, .. } => (min, max),
        }
    }
}

fn collect_8_children(nodes: &[BinNode], root_bin: usize) -> Vec<usize> {
    let mut work = match nodes[root_bin] {
        BinNode::Internal { left, right, .. } => vec![left, right],
        BinNode::Leaf { .. } => return vec![root_bin],
    };
    while work.len() < 8 {
        let mut best_pos = None;
        let mut best_area = -1.0f32;
        for (pos, &nid) in work.iter().enumerate() {
            if matches!(nodes[nid], BinNode::Internal { .. }) {
                let (bmin, bmax) = nodes[nid].bounds();
                let area = surface_area(bmin, bmax);
                if area > best_area {
                    best_area = area;
                    best_pos = Some(pos);
                }
            }
        }
        let Some(pos) = best_pos else { break };
        let nid = work[pos];
        if let BinNode::Internal { left, right, .. } = nodes[nid] {
            work[pos] = left;
            work.insert(pos + 1, right);
        }
    }
    work
}

fn build_sah_recursive(
    items: &[BuildItem],
    order: &mut [usize],
    start: usize,
    end: usize,
    max_leaf: usize,
    out: &mut Vec<BinNode>,
) -> usize {
    let count = end - start;
    let ((bmin, bmax), (cmin, cmax)) = range_and_centroid_bounds(items, &order[start..end]);
    if count <= max_leaf {
        let id = out.len();
        out.push(BinNode::Leaf {
            start,
            end,
            min: bmin,
            max: bmax,
        });
        return id;
    }

    const BINS: usize = 12;
    let mut best_cost = f32::INFINITY;
    let mut best_axis = 0usize;
    let mut best_split = 0usize;

    for axis in 0..3 {
        let extent = cmax[axis] - cmin[axis];
        if extent <= 1e-12 {
            continue;
        }
        let mut bin_counts = [0usize; BINS];
        let mut bin_mins = [[f32::INFINITY; 3]; BINS];
        let mut bin_maxs = [[f32::NEG_INFINITY; 3]; BINS];
        let scale = (BINS as f32) / extent;
        for &it_idx in &order[start..end] {
            let b = (((items[it_idx].centroid[axis] - cmin[axis]) * scale) as usize)
                .min(BINS - 1);
            bin_counts[b] += 1;
            grow_aabb(&mut bin_mins[b], &mut bin_maxs[b], items[it_idx].min, items[it_idx].max);
        }

        let mut left_area = [0.0f32; BINS - 1];
        let mut left_cnt = [0usize; BINS - 1];
        let mut cur_min = [f32::INFINITY; 3];
        let mut cur_max = [f32::NEG_INFINITY; 3];
        let mut cur_cnt = 0usize;
        for i in 0..(BINS - 1) {
            cur_cnt += bin_counts[i];
            if bin_counts[i] > 0 {
                grow_aabb(&mut cur_min, &mut cur_max, bin_mins[i], bin_maxs[i]);
            }
            left_cnt[i] = cur_cnt;
            left_area[i] = if cur_cnt > 0 {
                surface_area(cur_min, cur_max)
            } else {
                0.0
            };
        }

        cur_min = [f32::INFINITY; 3];
        cur_max = [f32::NEG_INFINITY; 3];
        cur_cnt = 0;
        for i in (1..BINS).rev() {
            cur_cnt += bin_counts[i];
            if bin_counts[i] > 0 {
                grow_aabb(&mut cur_min, &mut cur_max, bin_mins[i], bin_maxs[i]);
            }
            let r_area = if cur_cnt > 0 {
                surface_area(cur_min, cur_max)
            } else {
                0.0
            };
            let l_cnt = left_cnt[i - 1];
            if l_cnt > 0 && cur_cnt > 0 {
                let cost = (l_cnt as f32) * left_area[i - 1] + (cur_cnt as f32) * r_area;
                if cost < best_cost {
                    best_cost = cost;
                    best_axis = axis;
                    best_split = i;
                }
            }
        }
    }

    let mid = if best_cost.is_finite() {
        let extent = cmax[best_axis] - cmin[best_axis];
        let scale = (BINS as f32) / extent;
        let mut l = start;
        let mut r = end;
        while l < r {
            let b = (((items[order[l]].centroid[best_axis] - cmin[best_axis]) * scale) as usize)
                .min(BINS - 1);
            if b < best_split {
                l += 1;
            } else {
                r -= 1;
                order.swap(l, r);
            }
        }
        if l == start || l == end {
            start + count / 2
        } else {
            l
        }
    } else {
        // Fallback median split on largest centroid extent.
        let mut axis = 0usize;
        let mut max_ext = cmax[0] - cmin[0];
        for a in 1..3 {
            let ext = cmax[a] - cmin[a];
            if ext > max_ext {
                max_ext = ext;
                axis = a;
            }
        }
        order[start..end].sort_by(|&a, &b| {
            items[a].centroid[axis].total_cmp(&items[b].centroid[axis])
        });
        start + count / 2
    };

    let left = build_sah_recursive(items, order, start, mid, max_leaf, out);
    let right = build_sah_recursive(items, order, mid, end, max_leaf, out);
    let id = out.len();
    out.push(BinNode::Internal {
        left,
        right,
        min: bmin,
        max: bmax,
    });
    id
}

fn build_lbvh(
    items: &[BuildItem],
    order: &mut [usize],
    max_leaf: usize,
    out: &mut Vec<BinNode>,
) -> usize {
    let (cmin, cmax) = centroid_bounds(items, order);
    let ext = [
        (cmax[0] - cmin[0]).max(1e-12),
        (cmax[1] - cmin[1]).max(1e-12),
        (cmax[2] - cmin[2]).max(1e-12),
    ];
    let mut morton: Vec<(u32, usize)> = order
        .iter()
        .map(|&idx| {
            let nx = ((items[idx].centroid[0] - cmin[0]) / ext[0]).clamp(0.0, 1.0);
            let ny = ((items[idx].centroid[1] - cmin[1]) / ext[1]).clamp(0.0, 1.0);
            let nz = ((items[idx].centroid[2] - cmin[2]) / ext[2]).clamp(0.0, 1.0);
            (morton30(nx, ny, nz), idx)
        })
        .collect();
    morton.sort_unstable_by_key(|&(code, _)| code);
    for (dst, &(_, idx)) in order.iter_mut().zip(&morton) {
        *dst = idx;
    }
    let codes: Vec<u32> = morton.iter().map(|&(c, _)| c).collect();
    build_lbvh_range(items, order, &codes, 0, order.len(), 29, max_leaf, out)
}

#[allow(clippy::too_many_arguments)]
fn build_lbvh_range(
    items: &[BuildItem],
    order: &[usize],
    codes: &[u32],
    start: usize,
    end: usize,
    bit: i32,
    max_leaf: usize,
    out: &mut Vec<BinNode>,
) -> usize {
    let (bmin, bmax) = range_bounds(items, &order[start..end]);
    if end - start <= max_leaf {
        let id = out.len();
        out.push(BinNode::Leaf {
            start,
            end,
            min: bmin,
            max: bmax,
        });
        return id;
    }
    if bit < 0 {
        let mid = start + (end - start) / 2;
        let left = build_lbvh_range(items, order, codes, start, mid, -1, max_leaf, out);
        let right = build_lbvh_range(items, order, codes, mid, end, -1, max_leaf, out);
        let id = out.len();
        out.push(BinNode::Internal {
            left,
            right,
            min: bmin,
            max: bmax,
        });
        return id;
    }
    let first_code = codes[start];
    let last_code = codes[end - 1];
    if first_code == last_code {
        let mid = start + (end - start) / 2;
        let left = build_lbvh_range(items, order, codes, start, mid, -1, max_leaf, out);
        let right = build_lbvh_range(items, order, codes, mid, end, -1, max_leaf, out);
        let id = out.len();
        out.push(BinNode::Internal {
            left,
            right,
            min: bmin,
            max: bmax,
        });
        return id;
    }
    let common_prefix = (first_code ^ last_code).leading_zeros() as i32;
    let split_bit = 31 - common_prefix;
    let mask = 1u32 << split_bit;
    let split = codes[start..end].partition_point(|&c| (c & mask) == 0) + start;
    let mid = if split == start || split == end {
        start + (end - start) / 2
    } else {
        split
    };
    let left = build_lbvh_range(items, order, codes, start, mid, split_bit - 1, max_leaf, out);
    let right = build_lbvh_range(items, order, codes, mid, end, split_bit - 1, max_leaf, out);
    let id = out.len();
    out.push(BinNode::Internal {
        left,
        right,
        min: bmin,
        max: bmax,
    });
    id
}

/// 30-bit Morton code (`10` bits per normalized coordinate in `[0, 1]`).
pub fn morton30(nx: f32, ny: f32, nz: f32) -> u32 {
    let x = ((nx.clamp(0.0, 1.0) * 1023.0) as u32).min(1023);
    let y = ((ny.clamp(0.0, 1.0) * 1023.0) as u32).min(1023);
    let z = ((nz.clamp(0.0, 1.0) * 1023.0) as u32).min(1023);
    (expand_bits10(x) << 2) | (expand_bits10(y) << 1) | expand_bits10(z)
}

fn expand_bits10(v: u32) -> u32 {
    let mut x = v & 0x3ff;
    x = (x | (x << 16)) & 0x0300_00ff;
    x = (x | (x << 8)) & 0x0300_f00f;
    x = (x | (x << 4)) & 0x030c_30c3;
    x = (x | (x << 2)) & 0x0924_9249;
    x
}

fn tri_aabb(t: &TriangleInput) -> ([f32; 3], [f32; 3]) {
    let min = [
        t.v0[0].min(t.v1[0]).min(t.v2[0]),
        t.v0[1].min(t.v1[1]).min(t.v2[1]),
        t.v0[2].min(t.v1[2]).min(t.v2[2]),
    ];
    let max = [
        t.v0[0].max(t.v1[0]).max(t.v2[0]),
        t.v0[1].max(t.v1[1]).max(t.v2[1]),
        t.v0[2].max(t.v1[2]).max(t.v2[2]),
    ];
    (min, max)
}

fn transform_aabb(m: &[[f32; 4]; 3], min: [f32; 3], max: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let mut out_min = [f32::INFINITY; 3];
    let mut out_max = [f32::NEG_INFINITY; 3];
    for mask in 0..8 {
        let p = [
            if (mask & 1) == 0 { min[0] } else { max[0] },
            if (mask & 2) == 0 { min[1] } else { max[1] },
            if (mask & 4) == 0 { min[2] } else { max[2] },
        ];
        for r in 0..3 {
            let v = m[r][0] * p[0] + m[r][1] * p[1] + m[r][2] * p[2] + m[r][3];
            out_min[r] = out_min[r].min(v);
            out_max[r] = out_max[r].max(v);
        }
    }
    (out_min, out_max)
}

fn range_bounds(items: &[BuildItem], slice: &[usize]) -> ([f32; 3], [f32; 3]) {
    let mut bmin = [f32::INFINITY; 3];
    let mut bmax = [f32::NEG_INFINITY; 3];
    for &i in slice {
        grow_aabb(&mut bmin, &mut bmax, items[i].min, items[i].max);
    }
    (bmin, bmax)
}

fn centroid_bounds(items: &[BuildItem], slice: &[usize]) -> ([f32; 3], [f32; 3]) {
    let mut cmin = [f32::INFINITY; 3];
    let mut cmax = [f32::NEG_INFINITY; 3];
    for &i in slice {
        for a in 0..3 {
            cmin[a] = cmin[a].min(items[i].centroid[a]);
            cmax[a] = cmax[a].max(items[i].centroid[a]);
        }
    }
    (cmin, cmax)
}

fn grow_aabb(bmin: &mut [f32; 3], bmax: &mut [f32; 3], min: [f32; 3], max: [f32; 3]) {
    for a in 0..3 {
        bmin[a] = bmin[a].min(min[a]);
        bmax[a] = bmax[a].max(max[a]);
    }
}

fn range_and_centroid_bounds(
    items: &[BuildItem],
    slice: &[usize],
) -> (([f32; 3], [f32; 3]), ([f32; 3], [f32; 3])) {
    let mut bmin = [f32::INFINITY; 3];
    let mut bmax = [f32::NEG_INFINITY; 3];
    let mut cmin = [f32::INFINITY; 3];
    let mut cmax = [f32::NEG_INFINITY; 3];
    for &i in slice {
        let it = &items[i];
        grow_aabb(&mut bmin, &mut bmax, it.min, it.max);
        for a in 0..3 {
            cmin[a] = cmin[a].min(it.centroid[a]);
            cmax[a] = cmax[a].max(it.centroid[a]);
        }
    }
    ((bmin, bmax), (cmin, cmax))
}

fn surface_area(min: [f32; 3], max: [f32; 3]) -> f32 {
    let dx = (max[0] - min[0]).max(0.0);
    let dy = (max[1] - min[1]).max(0.0);
    let dz = (max[2] - min[2]).max(0.0);
    2.0 * (dx * dy + dy * dz + dz * dx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::{trace_blas, Ray};

    #[test]
    fn wave23_fast_blas_512_roundtrip() {
        let mut tris = Vec::with_capacity(512);
        for i in 0..512u32 {
            let col = (i % 32) as f32;
            let row = (i / 32) as f32;
            let x0 = -1.0 + col * 0.05;
            let y0 = -1.0 + row * 0.1;
            tris.push(TriangleInput {
                v0: [x0, y0, 1.0],
                v1: [x0 + 0.04, y0, 1.0],
                v2: [x0, y0 + 0.08, 1.0],
                geom_id: 0,
                prim_id: i,
                opaque: true,
                double_sided: false,
            });
        }
        let bvh = build_blas(
            &tris,
            BuildOptions {
                quality: BuildQuality::HighQualitySah,
                compress_leaves: false,
                base_va: 0x1_0000_0000,
            },
        )
        .unwrap();
        let hit = trace_blas(
            &bvh.bytes,
            Ray::primary([-0.99, -0.99, 0.0], [0.0, 0.0, 1.0], 0.001, 100.0),
        )
        .unwrap()
        .expect("expected BLAS hit on triangle 0");
        assert_eq!(hit.prim_id, 0);
    }
}
