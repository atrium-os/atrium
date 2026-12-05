//! Software GFX12 (RDNA4) BVH8 traversal oracle matching `IMAGE_BVH8_INTERSECT_RAY`
//! and `DS_BVH_STACK_PUSH8_POP1_RTN_B32` semantics.

use crate::error::RtError;
use crate::nodes::{
    instance_flags, node_ptr_byte_offset, node_ptr_type, AccelStructHeader, AccelStructKind,
    HwInstanceNode, NodeType, PrimitiveStructure, PrimitiveTriangle, QuantizedBvh8BoxNode,
    INVALID_NODE, NODE_ALIGN_BYTES,
};

/// Maximum traversal stack depth (bounded per AGENTS.md).
pub const MAX_TRAVERSAL_STACK: usize = 128;

/// Maximum nodes visited per ray to guarantee bounded loop termination on corrupt buffers.
pub const MAX_TRAVERSAL_STEPS: usize = 1_048_576;

/// Vulkan / SPIR-V ray flags (`SpvRayFlagsMask`).
pub mod ray_flags {
    /// No special ray flags.
    pub const NONE: u32 = 0;
    /// Treat all intersections as opaque.
    pub const OPAQUE: u32 = 0x01;
    /// Treat all intersections as non-opaque.
    pub const NO_OPAQUE: u32 = 0x02;
    /// Terminate traversal immediately on the first accepted hit (shadow rays).
    pub const TERMINATE_ON_FIRST_HIT: u32 = 0x04;
    /// Skip closest-hit shader execution.
    pub const SKIP_CLOSEST_HIT: u32 = 0x08;
    /// Cull back-facing triangles.
    pub const CULL_BACK_FACING: u32 = 0x10;
    /// Cull front-facing triangles.
    pub const CULL_FRONT_FACING: u32 = 0x20;
    /// Cull opaque geometry.
    pub const CULL_OPAQUE: u32 = 0x40;
    /// Cull non-opaque geometry.
    pub const CULL_NO_OPAQUE: u32 = 0x80;
    /// Skip triangle primitives.
    pub const SKIP_TRIANGLES: u32 = 0x100;
    /// Skip procedural AABB primitives.
    pub const SKIP_AABBS: u32 = 0x200;
}

/// Ray query / `traceRayEXT` input parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ray {
    /// World-space ray origin.
    pub origin: [f32; 3],
    /// World-space ray direction (need not be unit length).
    pub direction: [f32; 3],
    /// Minimum valid intersection distance `t`.
    pub t_min: f32,
    /// Maximum valid intersection distance `t`.
    pub t_max: f32,
    /// 8-bit visibility mask tested against instance/child masks.
    pub cull_mask: u8,
    /// [`ray_flags`] bitmask.
    pub flags: u32,
}

impl Ray {
    /// Convenience constructor for a standard primary ray (`cull_mask = 0xFF`, no flags).
    pub const fn primary(origin: [f32; 3], direction: [f32; 3], t_min: f32, t_max: f32) -> Self {
        Self {
            origin,
            direction,
            t_min,
            t_max,
            cull_mask: 0xff,
            flags: ray_flags::NONE,
        }
    }

    /// Convenience constructor for a shadow ray (`TERMINATE_ON_FIRST_HIT | OPAQUE`).
    pub const fn shadow(origin: [f32; 3], direction: [f32; 3], t_min: f32, t_max: f32) -> Self {
        Self {
            origin,
            direction,
            t_min,
            t_max,
            cull_mask: 0xff,
            flags: ray_flags::TERMINATE_ON_FIRST_HIT | ray_flags::OPAQUE,
        }
    }
}

/// Closest (or first) intersection returned by the GFX12 BVH8 traversal oracle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayHit {
    /// Hit distance `t` along the input ray.
    pub t: f32,
    /// Barycentric coordinates `(u, v)` (`P = (1 - u - v)*v0 + u*v1 + v*v2`).
    pub bary: [f32; 2],
    /// Primitive index (`gl_PrimitiveID`).
    pub prim_id: u32,
    /// Geometry index (`gl_GeometryIndexEXT`).
    pub geom_id: u32,
    /// TLAS instance index (`gl_InstanceID`, `0` for BLAS-only trace).
    pub instance_id: u32,
    /// 24-bit instance custom index (`gl_InstanceCustomIndexEXT`, `0` for BLAS-only trace).
    pub instance_custom_index: u32,
    /// Instance SBT record offset.
    pub sbt_offset: u32,
    /// True if the hit was front-facing after applying instance flip flags.
    pub front_face: bool,
    /// Effective opacity after applying instance & ray flags.
    pub opaque: bool,
    /// World-to-object 3x4 matrix (identity for BLAS-only trace).
    pub world_to_object: [[f32; 4]; 3],
    /// Object-to-world 3x4 matrix (identity for BLAS-only trace).
    pub object_to_world: [[f32; 4]; 3],
}

/// Binding of a BLAS GPU VA to its host-accessible packed GFX12 BVH8 byte slice
/// for software TLAS -> BLAS traversal.
#[derive(Debug, Clone, Copy)]
pub struct BlasBinding<'a> {
    /// 256-byte aligned BLAS GPU virtual address referenced by [`HwInstanceNode::blas_va`].
    pub base_va: u64,
    /// Packed BLAS bytes (`BuiltBvh::bytes`).
    pub bytes: &'a [u8],
}

/// Software equivalent of one `IMAGE_BVH8_INTERSECT_RAY` box-node test.
///
/// Dequantizes all valid child AABBs of `node`, filters by `cull_mask`, tests
/// slab intersections against `[t_min, t_max]`, sorts hitting children
/// front-to-back by entry `t`, and returns the 8 child pointers (`INVALID_NODE`
/// for missed/empty slots) plus the number of hitting children.
pub fn image_bvh8_intersect_box(
    node: &QuantizedBvh8BoxNode,
    ray_origin: [f32; 3],
    ray_inv_dir: [f32; 3],
    t_min: f32,
    t_max: f32,
    cull_mask: u8,
) -> ([u32; 8], u8) {
    let mut hits: [(f32, u32); 8] = [(f32::INFINITY, INVALID_NODE); 8];
    let mut hit_count = 0usize;

    for i in 0..8 {
        let info = &node.child_infos[i];
        if !info.is_valid() || (info.instance_mask & cull_mask) == 0 {
            continue;
        }
        let Some((bmin, bmax)) = node.dequantize_child_aabb(i) else {
            continue;
        };
        let Some(ptr) = node.child_node_ptr(i) else {
            continue;
        };
        if let Some(t_enter) = intersect_aabb_slab(ray_origin, ray_inv_dir, t_min, t_max, bmin, bmax)
        {
            hits[hit_count] = (t_enter, ptr);
            hit_count += 1;
        }
    }

    hits[..hit_count].sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut out = [INVALID_NODE; 8];
    for i in 0..hit_count {
        out[i] = hits[i].1;
    }
    (out, hit_count as u8)
}

fn validate_ray(ray: &Ray) -> Result<(), RtError> {
    for &c in ray.origin.iter().chain(ray.direction.iter()) {
        if !c.is_finite() {
            return Err(RtError::InvalidEncoding {
                what: "non-finite Ray coordinate",
                raw: c.to_bits(),
            });
        }
    }
    if !ray.t_min.is_finite() {
        return Err(RtError::InvalidEncoding {
            what: "non-finite Ray.t_min",
            raw: ray.t_min.to_bits(),
        });
    }
    if !ray.t_max.is_finite() {
        return Err(RtError::InvalidEncoding {
            what: "non-finite Ray.t_max",
            raw: ray.t_max.to_bits(),
        });
    }
    if ray.t_min > ray.t_max {
        return Err(RtError::InvalidEncoding {
            what: "Ray.t_min > Ray.t_max",
            raw: ray.t_min.to_bits(),
        });
    }
    Ok(())
}

/// Trace a ray through a single BLAS byte buffer (`BuiltBvh::bytes`).
pub fn trace_blas(bvh_bytes: &[u8], ray: Ray) -> Result<Option<RayHit>, RtError> {
    validate_ray(&ray)?;
    let hdr = AccelStructHeader::from_bytes(bvh_bytes)?;
    if hdr.kind != AccelStructKind::BottomLevel {
        return Err(RtError::InvalidEncoding {
            what: "trace_blas expected BottomLevel AS",
            raw: hdr.kind as u32,
        });
    }
    if hdr.root_node_ptr == INVALID_NODE {
        return Ok(None);
    }
    let identity = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ];
    trace_blas_internal(
        bvh_bytes,
        hdr.root_node_ptr,
        ray,
        0,
        0,
        0,
        0,
        identity,
        identity,
    )
}

/// Trace a ray through a TLAS byte buffer and its bound BLAS buffers.
pub fn trace_tlas(
    tlas_bytes: &[u8],
    blas_bindings: &[BlasBinding<'_>],
    ray: Ray,
) -> Result<Option<RayHit>, RtError> {
    validate_ray(&ray)?;
    let hdr = AccelStructHeader::from_bytes(tlas_bytes)?;
    if hdr.kind != AccelStructKind::TopLevel {
        return Err(RtError::InvalidEncoding {
            what: "trace_tlas expected TopLevel AS",
            raw: hdr.kind as u32,
        });
    }
    if hdr.root_node_ptr == INVALID_NODE || ray.t_max < ray.t_min {
        return Ok(None);
    }

    let inv_dir = safe_inv_dir(ray.direction);
    let mut stack = [INVALID_NODE; MAX_TRAVERSAL_STACK];
    let mut sp = 0usize;
    let mut cur = hdr.root_node_ptr;
    let mut best: Option<RayHit> = None;
    let mut cur_tmax = ray.t_max;
    let mut steps = 0usize;

    while cur != INVALID_NODE {
        steps += 1;
        if steps > MAX_TRAVERSAL_STEPS {
            return Err(RtError::OutOfBounds {
                what: "TLAS traversal steps",
                value: steps as u64,
                max: MAX_TRAVERSAL_STEPS as u64,
            });
        }
        let off = node_ptr_byte_offset(cur) as usize;
        let ty = node_ptr_type(cur).ok_or(RtError::InvalidEncoding {
            what: "TLAS node type",
            raw: cur,
        })?;
        let slice = node_slice(tlas_bytes, off)?;

        match ty {
            NodeType::BoxQuantizedBvh8 => {
                let box_node = QuantizedBvh8BoxNode::from_bytes(slice)?;
                let (children, hit_count) = image_bvh8_intersect_box(
                    &box_node,
                    ray.origin,
                    inv_dir,
                    ray.t_min,
                    cur_tmax,
                    ray.cull_mask,
                );
                // Push far-to-near so closest is popped first (DS_BVH_STACK_PUSH8_POP1 semantics).
                for i in (0..hit_count as usize).rev() {
                    if sp >= MAX_TRAVERSAL_STACK {
                        return Err(RtError::OutOfBounds {
                            what: "TLAS traversal stack depth",
                            value: sp as u64 + 1,
                            max: MAX_TRAVERSAL_STACK as u64,
                        });
                    }
                    stack[sp] = children[i];
                    sp += 1;
                }
            }
            NodeType::Instance => {
                let inst = HwInstanceNode::from_bytes(slice)?;
                if (inst.mask & ray.cull_mask) != 0 && inst.blas_root_node_ptr != INVALID_NODE {
                    let blas = blas_bindings
                        .iter()
                        .find(|b| b.base_va == inst.blas_va)
                        .ok_or(RtError::OutOfBounds {
                            what: "TLAS instance blas_va lookup",
                            value: inst.blas_va,
                            max: u64::MAX,
                        })?;
                    let obj_origin = transform_point(&inst.world_to_object, ray.origin);
                    let obj_dir = transform_vector(&inst.world_to_object, ray.direction);
                    let obj_ray = Ray {
                        origin: obj_origin,
                        direction: obj_dir,
                        t_min: ray.t_min,
                        t_max: cur_tmax,
                        cull_mask: ray.cull_mask,
                        flags: ray.flags,
                    };
                    if let Some(hit) = trace_blas_internal(
                        blas.bytes,
                        inst.blas_root_node_ptr,
                        obj_ray,
                        inst.instance_id,
                        inst.instance_custom_index,
                        inst.sbt_offset,
                        inst.flags,
                        inst.world_to_object,
                        inst.object_to_world,
                    )? {
                        cur_tmax = hit.t;
                        best = Some(hit);
                        if (ray.flags & ray_flags::TERMINATE_ON_FIRST_HIT) != 0 {
                            return Ok(best);
                        }
                    }
                }
            }
            _ => {
                return Err(RtError::InvalidEncoding {
                    what: "unexpected TLAS node type",
                    raw: ty as u32,
                });
            }
        }

        if sp == 0 {
            break;
        }
        sp -= 1;
        cur = stack[sp];
    }

    Ok(best)
}

#[allow(clippy::too_many_arguments)]
fn trace_blas_internal(
    bvh_bytes: &[u8],
    root_ptr: u32,
    ray: Ray,
    instance_id: u32,
    instance_custom_index: u32,
    sbt_offset: u32,
    inst_flags: u8,
    world_to_object: [[f32; 4]; 3],
    object_to_world: [[f32; 4]; 3],
) -> Result<Option<RayHit>, RtError> {
    if ray.t_max < ray.t_min || (ray.flags & ray_flags::SKIP_TRIANGLES) != 0 {
        return Ok(None);
    }

    let inv_dir = safe_inv_dir(ray.direction);
    let mut stack = [INVALID_NODE; MAX_TRAVERSAL_STACK];
    let mut sp = 0usize;
    let mut cur = root_ptr;
    let mut best: Option<RayHit> = None;
    let mut cur_tmax = ray.t_max;
    let mut steps = 0usize;

    while cur != INVALID_NODE {
        steps += 1;
        if steps > MAX_TRAVERSAL_STEPS {
            return Err(RtError::OutOfBounds {
                what: "BLAS traversal steps",
                value: steps as u64,
                max: MAX_TRAVERSAL_STEPS as u64,
            });
        }
        let off = node_ptr_byte_offset(cur) as usize;
        let ty = node_ptr_type(cur).ok_or(RtError::InvalidEncoding {
            what: "BLAS node type",
            raw: cur,
        })?;
        let slice = node_slice(bvh_bytes, off)?;

        match ty {
            NodeType::BoxQuantizedBvh8 => {
                let box_node = QuantizedBvh8BoxNode::from_bytes(slice)?;
                let (children, hit_count) = image_bvh8_intersect_box(
                    &box_node,
                    ray.origin,
                    inv_dir,
                    ray.t_min,
                    cur_tmax,
                    0xff,
                );
                for i in (0..hit_count as usize).rev() {
                    if sp >= MAX_TRAVERSAL_STACK {
                        return Err(RtError::OutOfBounds {
                            what: "BLAS traversal stack depth",
                            value: sp as u64 + 1,
                            max: MAX_TRAVERSAL_STACK as u64,
                        });
                    }
                    stack[sp] = children[i];
                    sp += 1;
                }
            }
            t if t.is_triangle() => {
                let mut block_off = off;
                loop {
                    let block_slice = node_slice(bvh_bytes, block_off)?;
                    let prim_node = PrimitiveStructure::from_bytes(block_slice)?;
                    for tri in prim_node.triangles() {
                        if let Some(hit) = test_primitive_triangle(
                            &tri,
                            &ray,
                            cur_tmax,
                            instance_id,
                            instance_custom_index,
                            sbt_offset,
                            inst_flags,
                            world_to_object,
                            object_to_world,
                        ) {
                            cur_tmax = hit.t;
                            best = Some(hit);
                            if (ray.flags & ray_flags::TERMINATE_ON_FIRST_HIT) != 0 {
                                return Ok(best);
                            }
                        }
                    }
                    if prim_node.prim_range_stop {
                        break;
                    }
                    block_off = block_off.saturating_add(NODE_ALIGN_BYTES);
                }
            }
            NodeType::Procedural => {
                // Procedural AABB hits are handled by intersection shaders; skip here.
            }
            _ => {
                return Err(RtError::InvalidEncoding {
                    what: "unexpected BLAS node type",
                    raw: ty as u32,
                });
            }
        }

        if sp == 0 {
            break;
        }
        sp -= 1;
        cur = stack[sp];
    }

    Ok(best)
}

#[allow(clippy::too_many_arguments)]
fn test_primitive_triangle(
    tri: &PrimitiveTriangle,
    ray: &Ray,
    cur_tmax: f32,
    instance_id: u32,
    instance_custom_index: u32,
    sbt_offset: u32,
    inst_flags: u8,
    world_to_object: [[f32; 4]; 3],
    object_to_world: [[f32; 4]; 3],
) -> Option<RayHit> {
    let mut opaque = tri.opaque;
    if (inst_flags & instance_flags::FORCE_OPAQUE) != 0 {
        opaque = true;
    } else if (inst_flags & instance_flags::FORCE_NO_OPAQUE) != 0 {
        opaque = false;
    }
    if (ray.flags & ray_flags::OPAQUE) != 0 {
        opaque = true;
    } else if (ray.flags & ray_flags::NO_OPAQUE) != 0 {
        opaque = false;
    }

    if opaque && (ray.flags & ray_flags::CULL_OPAQUE) != 0 {
        return None;
    }
    if !opaque && (ray.flags & ray_flags::CULL_NO_OPAQUE) != 0 {
        return None;
    }

    let (t, u, v, raw_front_face) =
        intersect_triangle_mt(ray.origin, ray.direction, tri.v0, tri.v1, tri.v2)?;
    if t < ray.t_min || t > cur_tmax {
        return None;
    }

    let front_face = if (inst_flags & instance_flags::TRIANGLE_FLIP_FACING) != 0 {
        !raw_front_face
    } else {
        raw_front_face
    };

    let cull_disabled =
        tri.double_sided || (inst_flags & instance_flags::TRIANGLE_FACING_CULL_DISABLE) != 0;
    if !cull_disabled {
        if !front_face && (ray.flags & ray_flags::CULL_BACK_FACING) != 0 {
            return None;
        }
        if front_face && (ray.flags & ray_flags::CULL_FRONT_FACING) != 0 {
            return None;
        }
    }

    Some(RayHit {
        t,
        bary: [u, v],
        prim_id: tri.prim_id,
        geom_id: tri.geom_id,
        instance_id,
        instance_custom_index,
        sbt_offset,
        front_face,
        opaque,
        world_to_object,
        object_to_world,
    })
}

fn node_slice(bytes: &[u8], off: usize) -> Result<&[u8], RtError> {
    if off.saturating_add(NODE_ALIGN_BYTES) > bytes.len() {
        return Err(RtError::InvalidLength {
            what: "BVH node slice",
            expected: off + NODE_ALIGN_BYTES,
            got: bytes.len(),
        });
    }
    Ok(&bytes[off..off + NODE_ALIGN_BYTES])
}

fn safe_inv_dir(d: [f32; 3]) -> [f32; 3] {
    [
        if d[0] == 0.0 { f32::INFINITY } else { 1.0 / d[0] },
        if d[1] == 0.0 { f32::INFINITY } else { 1.0 / d[1] },
        if d[2] == 0.0 { f32::INFINITY } else { 1.0 / d[2] },
    ]
}

fn intersect_aabb_slab(
    origin: [f32; 3],
    inv_dir: [f32; 3],
    t_min: f32,
    t_max: f32,
    bmin: [f32; 3],
    bmax: [f32; 3],
) -> Option<f32> {
    let mut t0 = t_min;
    let mut t1 = t_max;
    for a in 0..3 {
        if inv_dir[a].is_infinite() {
            if origin[a] < bmin[a] || origin[a] > bmax[a] {
                return None;
            }
            continue;
        }
        let ta = (bmin[a] - origin[a]) * inv_dir[a];
        let tb = (bmax[a] - origin[a]) * inv_dir[a];
        let lo = ta.min(tb);
        let hi = ta.max(tb);
        t0 = t0.max(lo);
        t1 = t1.min(hi);
        if t1 < t0 {
            return None;
        }
    }
    Some(t0)
}

fn intersect_triangle_mt(
    orig: [f32; 3],
    dir: [f32; 3],
    v0: [f32; 3],
    v1: [f32; 3],
    v2: [f32; 3],
) -> Option<(f32, f32, f32, bool)> {
    let e1 = [v1[0] - v0[0], v1[1] - v0[1], v1[2] - v0[2]];
    let e2 = [v2[0] - v0[0], v2[1] - v0[1], v2[2] - v0[2]];
    let pvec = cross(dir, e2);
    let det = dot(e1, pvec);
    if det.abs() < 1e-12 {
        return None;
    }
    let front_face = det > 0.0;
    let inv_det = 1.0 / det;
    let tvec = [orig[0] - v0[0], orig[1] - v0[1], orig[2] - v0[2]];
    let u = dot(tvec, pvec) * inv_det;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let qvec = cross(tvec, e1);
    let v = dot(dir, qvec) * inv_det;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = dot(e2, qvec) * inv_det;
    Some((t, u, v, front_face))
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn transform_point(m: &[[f32; 4]; 3], p: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2] + m[0][3],
        m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2] + m[1][3],
        m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2] + m[2][3],
    ]
}

fn transform_vector(m: &[[f32; 4]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}
