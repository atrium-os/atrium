//! Host/CPU BVH builders (binned-SAH and 30-bit Morton LBVH) with 8-wide
//! collapse and GFX12 (RDNA4 / RTIP 3.1) node packing for BLAS and TLAS.

use std::collections::VecDeque;

use crate::descriptor::bvh_rsrc_descriptor;
use crate::error::{RtError, MAX_INSTANCES, MAX_PRIMITIVES};
use crate::nodes::{
    invert_3x4, pack_node_ptr, AccelStructHeader, AccelStructKind, BoxChildInput, HwInstanceNode,
    NodeType, PrimitiveStructure, PrimitiveTriangle, QuantizedBvh8BoxNode, ACCEL_HEADER_BYTES,
    INVALID_NODE, NODE_ALIGN_BYTES, ROOT_NODE_PTR,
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
    let mut node_dwords: Vec<[u32; 32]> = Vec::new();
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
                    let slice = &order[*start..*end];
                    let leaf_nodes = pack_leaf_tris(tris, slice, opts.compress_leaves)?;
                    leaf_children.push((c_idx as u8, *min, *max, leaf_nodes));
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
            pack_node_ptr(off, NodeType::Triangle0)?
        };

        let mut leaf_block_map: Vec<(u8, u8)> = Vec::with_capacity(leaf_children.len());
        for (c_idx, _, _, blocks) in leaf_children {
            if blocks.is_empty() || blocks.len() > 15 {
                return Err(RtError::OutOfBounds {
                    what: "leaf PrimitiveStructure block count",
                    value: blocks.len() as u64,
                    max: 15,
                });
            }
            let block_count = blocks.len() as u8;
            for blk in blocks {
                node_dwords.push(blk.pack()?);
                leaf_count += 1;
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
    let mut bytes = Vec::with_capacity(total_bytes);
    bytes.extend_from_slice(&header.to_bytes());
    for dw in node_dwords {
        for word in dw {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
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
    let (bmin, bmax) = range_bounds(items, &order[start..end]);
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

    let (cmin, cmax) = centroid_bounds(items, &order[start..end]);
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

fn surface_area(min: [f32; 3], max: [f32; 3]) -> f32 {
    let dx = (max[0] - min[0]).max(0.0);
    let dy = (max[1] - min[1]).max(0.0);
    let dz = (max[2] - min[2]).max(0.0);
    2.0 * (dx * dy + dy * dz + dz * dx)
}
