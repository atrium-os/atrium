//! Hardware Ray Tracing (`SPV_KHR_ray_query` + `SPV_KHR_ray_tracing`) lowering for GFX12 (RDNA4).
//!
//! Lowers `RayQuery*` operations directly to native GFX12 BVH8 hardware instructions:
//! - `IMAGE_BVH8_INTERSECT_RAY` (`ENC_VIMAGE` op 129, 128-bit `RSRC`, 11 input VGPRs, 10 output VGPRs)
//! - Explicit per-lane LDS traversal stack (`DS_STORE_B32` / `DS_LOAD_B32`) + `S_WAIT_BVHCNT`
//!
//! Also provides [`link_rt_uber_gir`] and [`compile_rt_uber_kernel`] to link RayGen, Miss,
//! ClosestHit, AnyHit, Intersection, and Callable GIR stages into a single RDNA4 compute
//! kernel using hardware BVH8 ray queries and Shader Binding Table (SBT) dispatch.

use crate::isel::Isel;
use crate::mir::*;
use crate::{compile_with, Binary, Error, Options};
use atrium_gir::*;
use std::collections::HashMap;

/// Root BVH8 node pointer byte offset (dword 2 in `AccelStructHeader` at byte offset 8).
const ACCEL_ROOT_NODE_OFFSET: i32 = 8;
/// Default root BVH8 node pointer when starting at offset 128 (`QuantizedBVH8BoxNode` = 5).
const DEFAULT_ROOT_NODE_PTR: u32 = ((128 >> 3) & !0xf) | 5;
/// Hardware sentinel for invalid / missed BVH8 child node slots.
const INVALID_NODE: u32 = 0xffff_ffff;
/// Maximum number of 32-bit node pointers stored in a lane's LDS traversal stack.
const BVH_STACK_DEPTH: u32 = 32;
/// Compact per-lane LDS stack depth for Wave 24 (`wg_threads >= 64`), halving LDS for 2x occupancy.
const BVH_STACK_DEPTH_W24: u32 = 16;
/// Maximum overflow node pointers stored per lane in scratch (`256 B` per aliased slot).
const BVH_SPILL_DEPTH: u32 = 64;
/// Per-invocation LDS traversal stack stride in bytes (32 dwords per lane).
pub const BVH_STACK_STRIDE_BYTES: u32 = BVH_STACK_DEPTH * 4;
/// Maximum BVH traversal loop iterations per `ray_query_proceed` call (GPU hang guard).
const BVH_STEP_BUDGET: u32 = 16384;

/// Constant GFX12 global 42-bit BVH8 `SQ_IMG_RSRC` (matching Mesa `create_bvh_descriptor`):
/// `sort_triangles_first | box_sort_enable`, `bvh_size = 1<<42`,
/// `compressed_format_en | wide_sort_en | instance_en | pointer_flags | triangle_return_mode=IJ | (1<<31)`.
const GFX12_GLOBAL_BVH_RSRC: [u32; 4] = [0, 0x8010_0000, 0xffff_ffff, 0x81ea_03ff];

/// Ray flags (Vulkan / `SPV_KHR_ray_query` `RayFlags`).
const RAY_FLAG_OPAQUE: u32 = 1;
const RAY_FLAG_NO_OPAQUE: u32 = 2;
const RAY_FLAG_TERMINATE_ON_FIRST_HIT: u32 = 4;
const RAY_FLAG_SKIP_CLOSEST_HIT_SHADER: u32 = 8;
const RAY_FLAG_CULL_BACK_FACING: u32 = 0x10;
const RAY_FLAG_CULL_FRONT_FACING: u32 = 0x20;
const RAY_FLAG_CULL_OPAQUE: u32 = 0x40;
const RAY_FLAG_CULL_NO_OPAQUE: u32 = 0x80;
const RAY_FLAG_SKIP_TRIANGLES: u32 = 0x100;
const RAY_FLAG_SKIP_AABBS: u32 = 0x200;

/// Hardware TLAS instance flags (`VkGeometryInstanceFlagsKHR`, bits `[31:24]` of dword `0x3c`).
const INST_FLAG_CULL_DISABLE: u32 = 0x01;
const INST_FLAG_FLIP_FACING: u32 = 0x02;
const INST_FLAG_FORCE_OPAQUE: u32 = 0x04;
const INST_FLAG_FORCE_NO_OPAQUE: u32 = 0x08;

/// Maximum inline recursion depth when `ClosestHit` issues nested `TraceRay` (e.g., shadow rays).
const MAX_RT_INLINE_DEPTH: usize = 2;

/// VGPR base + dword component offset within an allocation (`O::R(vr, off)`).
#[derive(Clone, Copy)]
pub(crate) struct VSlot {
    pub(crate) vr: VR,
    pub(crate) off: u8,
}

impl VSlot {
    #[inline]
    fn o(self) -> O {
        O::R(self.vr, self.off)
    }

    #[inline]
    fn at(self, comp: u8) -> O {
        O::R(self.vr, self.off + comp)
    }
}

/// Per-`RayQuery` slot VGPR state held across `Initialize`, `Proceed`, and `Get`.
#[derive(Clone)]
pub(crate) struct RayQueryRegs {
    /// When `Some`, packed 11-VGPR contiguous `IMAGE_BVH8_INTERSECT_RAY` `VADDR` block
    /// holding `[cur_bvh_base(2), t_max, cull_mask, cur_orig(3), cur_dir(3), node_ptr]`.
    bvh_vaddr: Option<VR>,
    /// Per-lane 64-bit active BVH base address shifted right by 3 bits (`va >> 3`, 2 VGPRs).
    cur_bvh_base: VSlot,
    /// Per-lane 64-bit TLAS base VA saved on `RayQueryInitialize` (`Class::V, 2`).
    tlas_va: VR,
    /// Current 32-bit BVH8 node pointer.
    node_ptr: VSlot,
    /// Per-lane LDS traversal stack byte base (`tid * stack_step_bytes + slot_lds_base`).
    stack_base_v: VR,
    /// Step in bytes added/subtracted on each push/pop (`4` AoS, `wg_threads * 4` SoA).
    stack_step_bytes: u32,
    /// Stack depth in dwords per lane (`16` in Wave 24 SoA `>=64` threads, else `32`).
    stack_depth: u32,
    /// When `true`, LDS traversal stack uses SoA addressing (`tid * 4`, step `wg_threads * 4`).
    stack_soa: bool,
    /// When `Some`, direct byte-pointer end bound (`stack_base_v + stack_depth * stack_step_bytes`).
    stack_limit_v: Option<VR>,
    /// Per-lane LDS traversal stack depth (`0..32`) or direct LDS byte pointer when `stack_limit_v.is_some()`.
    stack_sp: VR,
    /// Saved TLAS stack depth / byte pointer when descending into a BLAS instance.
    tlas_sp: VR,
    /// Optional per-lane scratch spill base byte offset for deep BVHs.
    spill_base_bytes: Option<u32>,
    /// Per-lane count of node pointers spilled beyond LDS depth (`0..=BVH_SPILL_DEPTH`).
    spill_sp: Option<VR>,
    /// Saved `spill_sp` on TLAS->BLAS descent.
    tlas_spill_sp: Option<VR>,
    /// Non-zero while traversing inside a BLAS instance.
    in_blas: VR,
    /// Active instance flags (`0..15` while inside a BLAS, `0` otherwise).
    cur_inst_flags: VR,
    /// `ray_flags` (`u32`) and `cull_mask` (`u32`).
    flags: VR,
    cull_mask: VSlot,
    t_min: VR,
    t_max: VSlot,
    world_orig: [VR; 3],
    world_dir: [VR; 3],
    cur_orig: [VSlot; 3],
    cur_dir: [VSlot; 3],
    /// Temporary active instance metadata during BLAS traversal (`None` when pruned).
    cur_inst_id: Option<VR>,
    cur_inst_custom: Option<VR>,
    cur_sbt_off: Option<VR>,
    cur_inst_off: Option<VR>,
    /// Candidate intersection state (`cand_t` always allocated for `ray_query_proceed`).
    cand_type: Option<VR>,
    cand_t: VR,
    cand_u: Option<VR>,
    cand_v: Option<VR>,
    cand_prim_id: Option<VR>,
    cand_geom_id: Option<VR>,
    cand_inst_id: Option<VR>,
    cand_inst_custom: Option<VR>,
    cand_sbt_off: Option<VR>,
    cand_inst_off: Option<VR>,
    cand_obj_orig: Option<[VR; 3]>,
    cand_obj_dir: Option<[VR; 3]>,
    cand_front_face: Option<VR>,
    cand_opaque: Option<VR>,
    /// Committed intersection state (`None` when pruned).
    comm_type: Option<VR>,
    comm_t: Option<VR>,
    comm_u: Option<VR>,
    comm_v: Option<VR>,
    comm_prim_id: Option<VR>,
    comm_geom_id: Option<VR>,
    comm_inst_id: Option<VR>,
    comm_inst_custom: Option<VR>,
    comm_sbt_off: Option<VR>,
    comm_inst_off: Option<VR>,
    comm_obj_orig: Option<[VR; 3]>,
    comm_obj_dir: Option<[VR; 3]>,
    comm_front_face: Option<VR>,
}

#[derive(Clone, Copy, Default)]
struct RqUsedFields {
    cur_inst_id: bool,
    cur_inst_custom: bool,
    cur_sbt_off: bool,
    cur_inst_off: bool,
    cand_type: bool,
    cand_uv: bool,
    cand_prim_id: bool,
    cand_geom_id: bool,
    cand_inst_id: bool,
    cand_inst_custom: bool,
    cand_sbt_off: bool,
    cand_inst_off: bool,
    cand_obj_orig: bool,
    cand_obj_dir: bool,
    cand_front_face: bool,
    cand_opaque: bool,
    comm_type: bool,
    comm_t: bool,
    comm_uv: bool,
    comm_prim_id: bool,
    comm_geom_id: bool,
    comm_inst_id: bool,
    comm_inst_custom: bool,
    comm_sbt_off: bool,
    comm_inst_off: bool,
    comm_obj_orig: bool,
    comm_obj_dir: bool,
    comm_front_face: bool,
    has_confirm: bool,
}

impl RqUsedFields {
    fn all() -> Self {
        Self {
            cur_inst_id: true,
            cur_inst_custom: true,
            cur_sbt_off: true,
            cur_inst_off: true,
            cand_type: true,
            cand_uv: true,
            cand_prim_id: true,
            cand_geom_id: true,
            cand_inst_id: true,
            cand_inst_custom: true,
            cand_sbt_off: true,
            cand_inst_off: true,
            cand_obj_orig: true,
            cand_obj_dir: true,
            cand_front_face: true,
            cand_opaque: true,
            comm_type: true,
            comm_t: true,
            comm_uv: true,
            comm_prim_id: true,
            comm_geom_id: true,
            comm_inst_id: true,
            comm_inst_custom: true,
            comm_sbt_off: true,
            comm_inst_off: true,
            comm_obj_orig: true,
            comm_obj_dir: true,
            comm_front_face: true,
            has_confirm: true,
        }
    }
}

fn scan_const_bools(r: &[Node], out: &mut HashMap<ValueId, bool>) {
    for n in r {
        match n {
            Node::Inst(inst) => {
                if let (Some(res), Op::Const(v)) = (inst.result, &inst.op) {
                    out.insert(res, *v != 0);
                }
            }
            Node::If { then, els, .. } => {
                scan_const_bools(then, out);
                scan_const_bools(els, out);
            }
            Node::Loop { body, .. } => {
                scan_const_bools(body, out);
            }
        }
    }
}

fn scan_rq_uses(r: &[Node], rq_id: u32, const_bools: &HashMap<ValueId, bool>, used: &mut RqUsedFields) {
    for n in r {
        match n {
            Node::Inst(inst) => match &inst.op {
                Op::RayQueryGet { rq, field, committed, .. } if *rq == rq_id => {
                    let (want_comm, want_cand) = match committed {
                        None => (true, false),
                        Some(cid) => match const_bools.get(cid).copied() {
                            Some(true) => (true, false),
                            Some(false) => (false, true),
                            None => (true, true),
                        },
                    };
                    match field {
                        RayQueryField::IntersectionType => {
                            if want_comm { used.comm_type = true; }
                            if want_cand { used.cand_type = true; }
                        }
                        RayQueryField::T => {
                            if want_comm { used.comm_t = true; }
                        }
                        RayQueryField::InstanceCustomIndex => {
                            if want_comm { used.comm_inst_custom = true; }
                            if want_cand { used.cand_inst_custom = true; }
                        }
                        RayQueryField::InstanceId => {
                            if want_comm { used.comm_inst_id = true; }
                            if want_cand { used.cand_inst_id = true; }
                        }
                        RayQueryField::InstanceSbtOffset => {
                            if want_comm { used.comm_sbt_off = true; }
                            if want_cand { used.cand_sbt_off = true; }
                        }
                        RayQueryField::GeometryIndex => {
                            if want_comm { used.comm_geom_id = true; }
                            if want_cand { used.cand_geom_id = true; }
                        }
                        RayQueryField::PrimitiveIndex => {
                            if want_comm { used.comm_prim_id = true; }
                            if want_cand { used.cand_prim_id = true; }
                        }
                        RayQueryField::Barycentrics => {
                            if want_comm { used.comm_uv = true; }
                            if want_cand { used.cand_uv = true; }
                        }
                        RayQueryField::FrontFace => {
                            if want_comm { used.comm_front_face = true; }
                            if want_cand { used.cand_front_face = true; }
                        }
                        RayQueryField::CandidateAabbOpaque => {
                            used.cand_opaque = true;
                        }
                        RayQueryField::ObjectToWorldCol(_) | RayQueryField::WorldToObjectCol(_) => {
                            if want_comm { used.comm_inst_off = true; }
                            if want_cand { used.cand_inst_off = true; }
                        }
                        RayQueryField::ObjectRayOrigin => {
                            if want_comm { used.comm_obj_orig = true; }
                            if want_cand { used.cand_obj_orig = true; }
                        }
                        RayQueryField::ObjectRayDirection => {
                            if want_comm { used.comm_obj_dir = true; }
                            if want_cand { used.cand_obj_dir = true; }
                        }
                        RayQueryField::WorldRayOrigin
                        | RayQueryField::WorldRayDirection
                        | RayQueryField::RayTMin
                        | RayQueryField::RayFlags => {}
                    }
                }
                Op::RayQueryGenerateIntersection { rq, .. } if *rq == rq_id => {
                    used.cand_type = true;
                    used.has_confirm = true;
                }
                Op::RayQueryConfirmIntersection { rq, .. } if *rq == rq_id => {
                    used.has_confirm = true;
                }
                _ => {}
            },
            Node::If { then, els, .. } => {
                scan_rq_uses(then, rq_id, const_bools, used);
                scan_rq_uses(els, rq_id, const_bools, used);
            }
            Node::Loop { body, .. } => {
                scan_rq_uses(body, rq_id, const_bools, used);
            }
        }
    }
}

fn compute_rq_used_fields(f: &Function, rq_id: u32, rt_wave23_opt: bool) -> RqUsedFields {
    if !rt_wave23_opt || !f.ray_query_arrays.is_empty() {
        return RqUsedFields::all();
    }
    let mut const_bools = HashMap::new();
    scan_const_bools(&f.body, &mut const_bools);
    let mut used = RqUsedFields::default();
    scan_rq_uses(&f.body, rq_id, &const_bools, &mut used);
    if used.has_confirm {
        used.comm_type = true;
        if used.comm_type { used.cand_type = true; }
        if used.comm_uv { used.cand_uv = true; }
        if used.comm_prim_id { used.cand_prim_id = true; }
        if used.comm_geom_id { used.cand_geom_id = true; }
        if used.comm_inst_id { used.cand_inst_id = true; }
        if used.comm_inst_custom { used.cand_inst_custom = true; }
        if used.comm_sbt_off { used.cand_sbt_off = true; }
        if used.comm_inst_off { used.cand_inst_off = true; }
        if used.comm_obj_orig { used.cand_obj_orig = true; }
        if used.comm_obj_dir { used.cand_obj_dir = true; }
        if used.comm_front_face { used.cand_front_face = true; }
    }
    used.cur_inst_id = used.comm_inst_id || used.cand_inst_id;
    used.cur_inst_custom = used.comm_inst_custom || used.cand_inst_custom;
    used.cur_sbt_off = used.comm_sbt_off || used.cand_sbt_off;
    used.cur_inst_off = used.comm_inst_off || used.cand_inst_off;
    used
}

/// Per-element state dwords stored in lane scratch for indexed `rayQueryEXT[]` arrays.
const RQ_STATE_DWORDS: usize = 64;
/// Total scratch dwords per `rayQueryEXT[]` element (64 state dwords + 32 LDS stack dwords).
const RQ_ARRAY_ELEM_DWORDS: u32 = RQ_STATE_DWORDS as u32 + BVH_STACK_DEPTH;
/// Total scratch bytes per `rayQueryEXT[]` element (384 bytes).
const RQ_ARRAY_ELEM_BYTES: u32 = RQ_ARRAY_ELEM_DWORDS * 4;

fn rq_state_operands(rq: &RayQueryRegs) -> [O; RQ_STATE_DWORDS] {
    let cand_oo = rq.cand_obj_orig.expect("all fields live for rayQueryEXT[]");
    let cand_od = rq.cand_obj_dir.expect("all fields live for rayQueryEXT[]");
    let comm_oo = rq.comm_obj_orig.expect("all fields live for rayQueryEXT[]");
    let comm_od = rq.comm_obj_dir.expect("all fields live for rayQueryEXT[]");
    [
        O::R(rq.tlas_va, 0),
        O::R(rq.tlas_va, 1),
        rq.cur_bvh_base.at(0),
        rq.cur_bvh_base.at(1),
        rq.node_ptr.o(),
        O::R(rq.stack_sp, 0),
        O::R(rq.tlas_sp, 0),
        O::R(rq.in_blas, 0),
        O::R(rq.cur_inst_flags, 0),
        O::R(rq.flags, 0),
        rq.cull_mask.o(),
        O::R(rq.t_min, 0),
        rq.t_max.o(),
        O::R(rq.world_orig[0], 0),
        O::R(rq.world_orig[1], 0),
        O::R(rq.world_orig[2], 0),
        O::R(rq.world_dir[0], 0),
        O::R(rq.world_dir[1], 0),
        O::R(rq.world_dir[2], 0),
        rq.cur_orig[0].o(),
        rq.cur_orig[1].o(),
        rq.cur_orig[2].o(),
        rq.cur_dir[0].o(),
        rq.cur_dir[1].o(),
        rq.cur_dir[2].o(),
        O::R(rq.cur_inst_id.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cur_inst_custom.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cur_sbt_off.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cur_inst_off.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_type.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_t, 0),
        O::R(rq.cand_u.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_v.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_prim_id.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_geom_id.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_inst_id.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_inst_custom.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_sbt_off.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_inst_off.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(cand_oo[0], 0),
        O::R(cand_oo[1], 0),
        O::R(cand_oo[2], 0),
        O::R(cand_od[0], 0),
        O::R(cand_od[1], 0),
        O::R(cand_od[2], 0),
        O::R(rq.cand_front_face.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.cand_opaque.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_type.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_t.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_u.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_v.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_prim_id.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_geom_id.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_inst_id.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_inst_custom.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_sbt_off.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(rq.comm_inst_off.expect("all fields live for rayQueryEXT[]"), 0),
        O::R(comm_oo[0], 0),
        O::R(comm_oo[1], 0),
        O::R(comm_oo[2], 0),
        O::R(comm_od[0], 0),
        O::R(comm_od[1], 0),
        O::R(comm_od[2], 0),
        O::R(rq.comm_front_face.expect("all fields live for rayQueryEXT[]"), 0),
    ]
}

fn record_rq_interval(
    rq_id: u32,
    p: usize,
    first_pos: &mut HashMap<u32, usize>,
    last_pos: &mut HashMap<u32, usize>,
    touched: &mut Vec<u32>,
) {
    first_pos
        .entry(rq_id)
        .and_modify(|e| *e = (*e).min(p))
        .or_insert(p);
    last_pos
        .entry(rq_id)
        .and_modify(|e| *e = (*e).max(p))
        .or_insert(p);
    if !touched.contains(&rq_id) {
        touched.push(rq_id);
    }
}

fn scan_rq_stack_intervals(
    r: &[Node],
    pos: &mut usize,
    first_pos: &mut HashMap<u32, usize>,
    last_pos: &mut HashMap<u32, usize>,
) -> Vec<u32> {
    let mut touched = Vec::new();
    for n in r {
        match n {
            Node::Inst(inst) => {
                let p = *pos;
                *pos += 1;
                match &inst.op {
                    Op::RayQueryInitialize { rq, .. }
                    | Op::RayQueryProceed { rq, .. }
                    | Op::RayQueryTerminate { rq, .. } => {
                        record_rq_interval(*rq, p, first_pos, last_pos, &mut touched);
                    }
                    _ => {}
                }
            }
            Node::If { then, els, .. } => {
                for rq in scan_rq_stack_intervals(then, pos, first_pos, last_pos) {
                    if !touched.contains(&rq) {
                        touched.push(rq);
                    }
                }
                for rq in scan_rq_stack_intervals(els, pos, first_pos, last_pos) {
                    if !touched.contains(&rq) {
                        touched.push(rq);
                    }
                }
            }
            Node::Loop { body, .. } => {
                let loop_start = *pos;
                *pos += 1;
                let inner = scan_rq_stack_intervals(body, pos, first_pos, last_pos);
                let loop_end = *pos;
                *pos += 1;
                for rq in inner {
                    record_rq_interval(rq, loop_start, first_pos, last_pos, &mut touched);
                    record_rq_interval(rq, loop_end, first_pos, last_pos, &mut touched);
                }
            }
        }
    }
    touched
}

/// Assigns LDS stack slot indices to each `rq_id` via greedy interval coloring.
/// Any `rq_id` touched inside a loop has its stack-live interval extended across
/// `[loop_start, loop_end]`.
fn assign_rq_lds_slots(f: &Function, rq_ids: &[u32]) -> HashMap<u32, u32> {
    let mut pos = 0usize;
    let mut first_pos = HashMap::new();
    let mut last_pos = HashMap::new();
    let _ = scan_rq_stack_intervals(&f.body, &mut pos, &mut first_pos, &mut last_pos);

    let mut intervals: Vec<(usize, usize, u32)> = rq_ids
        .iter()
        .filter_map(|&rq_id| {
            let s = first_pos.get(&rq_id).copied()?;
            let e = last_pos.get(&rq_id).copied()?;
            Some((s, e, rq_id))
        })
        .collect();
    intervals.sort_by_key(|&(s, e, rq_id)| (s, e, rq_id));

    let mut slot_end: Vec<usize> = Vec::new();
    let mut slots = HashMap::new();
    for (s, e, rq_id) in intervals {
        if let Some((slot_idx, end_pos)) = slot_end
            .iter_mut()
            .enumerate()
            .find(|(_, end_p)| **end_p < s)
        {
            *end_pos = e;
            slots.insert(rq_id, slot_idx as u32);
        } else {
            let slot_idx = slot_end.len() as u32;
            slot_end.push(e);
            slots.insert(rq_id, slot_idx);
        }
    }
    for &rq_id in rq_ids {
        slots.entry(rq_id).or_insert_with(|| {
            let slot_idx = slot_end.len() as u32;
            slot_end.push(usize::MAX);
            slot_idx
        });
    }
    slots
}

impl<'a> Isel<'a> {
    fn alloc_rq_regs(
        &mut self,
        used: RqUsedFields,
        stack_step_bytes: u32,
        stack_depth: u32,
        stack_soa: bool,
        spill_base_bytes: Option<u32>,
    ) -> RayQueryRegs {
        let tlas_va = self.vreg(Class::V, 2);
        let (bvh_vaddr, cur_bvh_base, t_max, cull_mask, cur_orig, cur_dir, node_ptr, stack_limit_v) =
            if self.rt_fast_traversal {
                let bv = self.vreg(Class::V, 11);
                let vs = |off| VSlot { vr: bv, off };
                (
                    Some(bv),
                    vs(0),
                    vs(2),
                    vs(3),
                    [vs(4), vs(5), vs(6)],
                    [vs(7), vs(8), vs(9)],
                    vs(10),
                    Some(self.vreg(Class::V, 1)),
                )
            } else {
                let s1 = |me: &mut Self| VSlot {
                    vr: me.vreg(Class::V, 1),
                    off: 0,
                };
                (
                    None,
                    VSlot {
                        vr: self.vreg(Class::V, 2),
                        off: 0,
                    },
                    s1(self),
                    s1(self),
                    [s1(self), s1(self), s1(self)],
                    [s1(self), s1(self), s1(self)],
                    s1(self),
                    None,
                )
            };
        let stack_base_v = self.vreg(Class::V, 1);
        let stack_sp = self.vreg(Class::V, 1);
        let tlas_sp = self.vreg(Class::V, 1);
        let spill_sp = spill_base_bytes.map(|_| self.vreg(Class::V, 1));
        let tlas_spill_sp = spill_base_bytes.map(|_| self.vreg(Class::V, 1));
        let in_blas = self.vreg(Class::V, 1);
        let cur_inst_flags = self.vreg(Class::V, 1);
        let flags = self.vreg(Class::V, 1);
        let t_min = self.vreg(Class::V, 1);
        let world_orig = [
            self.vreg(Class::V, 1),
            self.vreg(Class::V, 1),
            self.vreg(Class::V, 1),
        ];
        let world_dir = [
            self.vreg(Class::V, 1),
            self.vreg(Class::V, 1),
            self.vreg(Class::V, 1),
        ];
        let cand_t = self.vreg(Class::V, 1);
        let cand_obj_orig = used.cand_obj_orig.then(|| {
            [self.vreg(Class::V, 1), self.vreg(Class::V, 1), self.vreg(Class::V, 1)]
        });
        let cand_obj_dir = used.cand_obj_dir.then(|| {
            [self.vreg(Class::V, 1), self.vreg(Class::V, 1), self.vreg(Class::V, 1)]
        });
        let comm_obj_orig = used.comm_obj_orig.then(|| {
            [self.vreg(Class::V, 1), self.vreg(Class::V, 1), self.vreg(Class::V, 1)]
        });
        let comm_obj_dir = used.comm_obj_dir.then(|| {
            [self.vreg(Class::V, 1), self.vreg(Class::V, 1), self.vreg(Class::V, 1)]
        });
        let mut opt_reg1 = |need: bool| -> Option<VR> {
            if need { Some(self.vreg(Class::V, 1)) } else { None }
        };
        RayQueryRegs {
            bvh_vaddr,
            cur_bvh_base,
            tlas_va,
            node_ptr,
            stack_base_v,
            stack_step_bytes,
            stack_depth,
            stack_soa,
            stack_limit_v,
            stack_sp,
            tlas_sp,
            spill_base_bytes,
            spill_sp,
            tlas_spill_sp,
            in_blas,
            cur_inst_flags,
            flags,
            cull_mask,
            t_min,
            t_max,
            world_orig,
            world_dir,
            cur_orig,
            cur_dir,
            cur_inst_id: opt_reg1(used.cur_inst_id),
            cur_inst_custom: opt_reg1(used.cur_inst_custom),
            cur_sbt_off: opt_reg1(used.cur_sbt_off),
            cur_inst_off: opt_reg1(used.cur_inst_off),
            cand_type: opt_reg1(used.cand_type),
            cand_t,
            cand_u: opt_reg1(used.cand_uv),
            cand_v: opt_reg1(used.cand_uv),
            cand_prim_id: opt_reg1(used.cand_prim_id),
            cand_geom_id: opt_reg1(used.cand_geom_id),
            cand_inst_id: opt_reg1(used.cand_inst_id),
            cand_inst_custom: opt_reg1(used.cand_inst_custom),
            cand_sbt_off: opt_reg1(used.cand_sbt_off),
            cand_inst_off: opt_reg1(used.cand_inst_off),
            cand_obj_orig,
            cand_obj_dir,
            cand_front_face: opt_reg1(used.cand_front_face),
            cand_opaque: opt_reg1(used.cand_opaque),
            comm_type: opt_reg1(used.comm_type),
            comm_t: opt_reg1(used.comm_t),
            comm_u: opt_reg1(used.comm_uv),
            comm_v: opt_reg1(used.comm_uv),
            comm_prim_id: opt_reg1(used.comm_prim_id),
            comm_geom_id: opt_reg1(used.comm_geom_id),
            comm_inst_id: opt_reg1(used.comm_inst_id),
            comm_inst_custom: opt_reg1(used.comm_inst_custom),
            comm_sbt_off: opt_reg1(used.comm_sbt_off),
            comm_inst_off: opt_reg1(used.comm_inst_off),
            comm_obj_orig,
            comm_obj_dir,
            comm_front_face: opt_reg1(used.comm_front_face),
        }
    }

    fn copy_vr(&mut self, dst: VR, src: O) {
        self.valu("V_MOV_B32", O::R(dst, 0), vec![src], 0);
    }

    fn copy_slot(&mut self, dst: VSlot, src: O) {
        self.valu("V_MOV_B32", dst.o(), vec![src], 0);
    }

    fn zero_rq_regs(&mut self, rq: &RayQueryRegs) {
        for v in [
            rq.stack_base_v,
            rq.stack_sp,
            rq.tlas_sp,
            rq.in_blas,
            rq.cur_inst_flags,
            rq.flags,
            rq.t_min,
        ] {
            self.copy_vr(v, O::Imm(0));
        }
        for v in [rq.spill_sp, rq.tlas_spill_sp].into_iter().flatten() {
            self.copy_vr(v, O::Imm(0));
        }
        for v in [
            rq.cur_inst_id,
            rq.cur_inst_custom,
            rq.cur_sbt_off,
            rq.cur_inst_off,
            rq.cand_type,
            rq.cand_u,
            rq.cand_v,
            rq.cand_prim_id,
            rq.cand_geom_id,
            rq.cand_inst_id,
            rq.cand_inst_custom,
            rq.cand_sbt_off,
            rq.cand_inst_off,
            rq.cand_front_face,
            rq.cand_opaque,
            rq.comm_type,
            rq.comm_t,
            rq.comm_u,
            rq.comm_v,
            rq.comm_prim_id,
            rq.comm_geom_id,
            rq.comm_inst_id,
            rq.comm_inst_custom,
            rq.comm_sbt_off,
            rq.comm_inst_off,
            rq.comm_front_face,
        ]
        .into_iter()
        .flatten()
        {
            self.copy_vr(v, O::Imm(0));
        }
        for arr in [rq.cand_obj_orig, rq.cand_obj_dir, rq.comm_obj_orig, rq.comm_obj_dir]
            .into_iter()
            .flatten()
        {
            for v in arr {
                self.copy_vr(v, O::Imm(0));
            }
        }
        self.copy_vr(rq.cand_t, O::Imm(0));
        if let Some(lim) = rq.stack_limit_v {
            self.copy_vr(lim, O::Imm(0));
        }
        self.copy_slot(rq.cull_mask, O::Imm(0));
        self.copy_slot(rq.t_max, O::Imm(0));
        self.copy_slot(rq.node_ptr, O::Imm(INVALID_NODE));
        for k in 0..3 {
            self.copy_vr(rq.world_orig[k], O::Imm(0));
            self.copy_vr(rq.world_dir[k], O::Imm(0));
            self.copy_slot(rq.cur_orig[k], O::Imm(0));
            self.copy_slot(rq.cur_dir[k], O::Imm(0));
        }
        for c in 0..2u8 {
            self.valu("V_MOV_B32", rq.cur_bvh_base.at(c), vec![O::Imm(0)], 0);
            self.valu("V_MOV_B32", O::R(rq.tlas_va, c), vec![O::Imm(0)], 0);
        }
    }

    /// Recover the 64-bit BVH base VA (`Class::S, 2`) from a 4-SGPR `SQ_IMG_RSRC`.
    fn bvh_base_va_sgpr(&mut self, rsrc: O) -> VR {
        let base = self.vreg(Class::S, 2);
        let O::R(rs, off) = rsrc else {
            unreachable!("accel_rsrc returns O::R")
        };
        let w0 = O::R(rs, off);
        let w1 = O::R(rs, off + 1);
        let hi0 = O::R(self.vreg(Class::S, 1), 0);
        let hi1 = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_LSHL_B32", O::R(base, 0), vec![w0, O::Imm(8)]);
        self.salu("S_LSHR_B32", hi0, vec![w0, O::Imm(24)]);
        self.salu("S_LSHL_B32", hi1, vec![w1, O::Imm(8)]);
        self.salu("S_OR_B32", O::R(base, 1), vec![hi0, hi1]);
        base
    }

    /// Store `(va_s >> 3)` into a 2-VGPR `cur_bvh_base`.
    fn set_bvh_base_from_sgpr(&mut self, dst: VSlot, va_s: VR) {
        let lo_s = O::R(self.vreg(Class::S, 1), 0);
        let hi_s = O::R(self.vreg(Class::S, 1), 0);
        let hi_sh = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_LSHR_B32", lo_s, vec![O::R(va_s, 0), O::Imm(3)]);
        self.salu("S_LSHL_B32", hi_sh, vec![O::R(va_s, 1), O::Imm(29)]);
        self.salu("S_OR_B32", lo_s, vec![lo_s, hi_sh]);
        self.salu("S_LSHR_B32", hi_s, vec![O::R(va_s, 1), O::Imm(3)]);
        self.valu("V_MOV_B32", dst.at(0), vec![lo_s], 0);
        self.valu("V_MOV_B32", dst.at(1), vec![hi_s], 0);
    }

    /// Store `(va_v >> 3)` into a 2-VGPR `cur_bvh_base`.
    fn set_bvh_base_from_vgpr(&mut self, dst: VSlot, va_v: VR) {
        let lo_v = O::R(self.vreg(Class::V, 1), 0);
        let hi_sh = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_LSHRREV_B32", lo_v, vec![O::Imm(3), O::R(va_v, 0)], 0);
        self.valu("V_LSHLREV_B32", hi_sh, vec![O::Imm(29), O::R(va_v, 1)], 0);
        self.valu("V_OR_B32", dst.at(0), vec![lo_v, hi_sh], 0);
        self.valu("V_LSHRREV_B32", dst.at(1), vec![O::Imm(3), O::R(va_v, 1)], 0);
    }

    /// Cold scratch overflow push helper shared by `push_bvh_stack_ex` and `push_bvh_stack_masked`.
    fn push_bvh_spill_cold(&mut self, rq: &RayQueryRegs, node_v: O, overflow_mask: O) {
        let (Some(spill_base), Some(spill_sp)) = (rq.spill_base_bytes, rq.spill_sp) else {
            return;
        };
        let l_skip = self.label();
        let l_restore = self.label();
        self.sopc("S_CMP_EQ_U32", [overflow_mask, O::Imm(0)]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip });
        let save = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_AND_SAVEEXEC_B32", save, vec![overflow_mask]);
        let has_spill_room = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_LT_U32", has_spill_room, vec![O::R(spill_sp, 0), O::Imm(BVH_SPILL_DEPTH)], 0);
        self.salu("S_AND_B32", O::Exec, vec![O::Exec, has_spill_room]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_restore });
        let off = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_LSHLREV_B32", off, vec![O::Imm(2), O::R(spill_sp, 0)], 0);
        let ioff = if spill_base <= 0x7f_ffff {
            spill_base as i32
        } else {
            self.valu("V_ADD_NC_U32", off, vec![off, O::Imm(spill_base)], 0);
            0
        };
        self.mi.push(MI::Scratch {
            name: "SCRATCH_STORE_B32",
            vdst: None,
            vaddr: Some(off),
            data: Some(node_v),
            ioff,
        });
        self.valu("V_ADD_NC_U32", O::R(spill_sp, 0), vec![O::R(spill_sp, 0), O::Imm(1)], 0);
        self.mi.push(MI::Label(l_restore));
        self.salu("S_MOV_B32", O::Exec, vec![save]);
        self.mi.push(MI::Label(l_skip));
    }

    /// Push one BVH node pointer onto the bounded per-lane LDS stack, spilling deeper entries to scratch.
    fn push_bvh_stack_ex(&mut self, rq: &RayQueryRegs, node_v: O, check_not_inv: bool) {
        if let Some(limit_v) = rq.stack_limit_v {
            let has_room = O::R(self.vreg(Class::S, 1), 0);
            self.valu(
                "V_CMP_LT_U32",
                has_room,
                vec![O::R(rq.stack_sp, 0), O::R(limit_v, 0)],
                0,
            );
            let push_mask = if check_not_inv {
                let not_inv = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_NE_U32", not_inv, vec![node_v, O::Imm(INVALID_NODE)], 0);
                not_inv
            } else {
                O::Exec
            };
            let do_lds = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_AND_B32", do_lds, vec![push_mask, has_room]);
            let spill_push = if rq.spill_base_bytes.is_some() {
                let sp_mask = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_AND_NOT1_B32", sp_mask, vec![push_mask, has_room]);
                Some(sp_mask)
            } else {
                None
            };
            let save = O::R(self.vreg(Class::S, 1), 0);
            let l_skip = self.label();
            self.sopc("S_CMP_EQ_U32", [do_lds, O::Imm(0)]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip });
            self.salu("S_AND_SAVEEXEC_B32", save, vec![do_lds]);
            self.mi.push(MI::Ds {
                name: "DS_STORE_B32",
                vdst: None,
                addr: O::R(rq.stack_sp, 0),
                data: Some(node_v),
                data1: None,
                off: 0,
            });
            self.valu("V_ADD_NC_U32", O::R(rq.stack_sp, 0), vec![O::R(rq.stack_sp, 0), O::Imm(rq.stack_step_bytes)], 0);
            self.salu("S_MOV_B32", O::Exec, vec![save]);
            self.mi.push(MI::Label(l_skip));
            if let Some(sp_mask) = spill_push {
                self.push_bvh_spill_cold(rq, node_v, sp_mask);
            }
            return;
        }
        let not_inv = O::R(self.vreg(Class::S, 1), 0);
        let has_room = O::R(self.vreg(Class::S, 1), 0);
        let do_push = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_NE_U32", not_inv, vec![node_v, O::Imm(INVALID_NODE)], 0);
        self.valu("V_CMP_LT_U32", has_room, vec![O::R(rq.stack_sp, 0), O::Imm(BVH_STACK_DEPTH)], 0);
        self.salu("S_AND_B32", do_push, vec![not_inv, has_room]);
        let spill_push = if rq.spill_base_bytes.is_some() {
            let sp_mask = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_AND_NOT1_B32", sp_mask, vec![not_inv, has_room]);
            Some(sp_mask)
        } else {
            None
        };
        let save = O::R(self.vreg(Class::S, 1), 0);
        let l_skip = self.label();
        self.salu("S_AND_SAVEEXEC_B32", save, vec![do_push]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_skip });
        let off = O::R(self.vreg(Class::V, 1), 0);
        let addr = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_LSHLREV_B32", off, vec![O::Imm(2), O::R(rq.stack_sp, 0)], 0);
        self.valu("V_ADD_NC_U32", addr, vec![O::R(rq.stack_base_v, 0), off], 0);
        self.mi.push(MI::Ds {
            name: "DS_STORE_B32",
            vdst: None,
            addr,
            data: Some(node_v),
            data1: None,
            off: 0,
        });
        self.valu("V_ADD_NC_U32", O::R(rq.stack_sp, 0), vec![O::R(rq.stack_sp, 0), O::Imm(1)], 0);
        self.mi.push(MI::Label(l_skip));
        self.salu("S_MOV_B32", O::Exec, vec![save]);
        if let Some(sp_mask) = spill_push {
            self.push_bvh_spill_cold(rq, node_v, sp_mask);
        }
    }

    /// Push one BVH node pointer using a precomputed `node_v != INVALID_NODE` lane mask.
    fn push_bvh_stack_masked(&mut self, rq: &RayQueryRegs, node_v: O, not_inv_mask: O) {
        let Some(limit_v) = rq.stack_limit_v else {
            self.push_bvh_stack_ex(rq, node_v, true);
            return;
        };
        let save = O::R(self.vreg(Class::S, 1), 0);
        let l_restore = self.label();
        let l_skip = self.label();
        self.sopc("S_CMP_EQ_U32", [not_inv_mask, O::Imm(0)]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip });
        self.salu("S_AND_SAVEEXEC_B32", save, vec![not_inv_mask]);
        let has_room = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_LT_U32", has_room, vec![O::R(rq.stack_sp, 0), O::R(limit_v, 0)], 0);
        let spill_push = if rq.spill_base_bytes.is_some() {
            let sp_mask = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_AND_NOT1_B32", sp_mask, vec![O::Exec, has_room]);
            Some(sp_mask)
        } else {
            None
        };
        self.salu("S_AND_B32", O::Exec, vec![O::Exec, has_room]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_restore });
        self.mi.push(MI::Ds {
            name: "DS_STORE_B32",
            vdst: None,
            addr: O::R(rq.stack_sp, 0),
            data: Some(node_v),
            data1: None,
            off: 0,
        });
        self.valu(
            "V_ADD_NC_U32",
            O::R(rq.stack_sp, 0),
            vec![O::R(rq.stack_sp, 0), O::Imm(rq.stack_step_bytes)],
            0,
        );
        self.mi.push(MI::Label(l_restore));
        self.salu("S_MOV_B32", O::Exec, vec![save]);
        if let Some(sp_mask) = spill_push {
            self.push_bvh_spill_cold(rq, node_v, sp_mask);
        }
        self.mi.push(MI::Label(l_skip));
    }

    /// Pop one BVH node pointer from scratch overflow (if any) or the bounded per-lane LDS stack,
    /// returning `INVALID_NODE` when both are at their floor.
    fn pop_bvh_stack(&mut self, rq: &RayQueryRegs, dst_node_ptr: VSlot) {
        let in_b = O::R(self.vreg(Class::S, 1), 0);
        let min_sp = O::R(self.vreg(Class::V, 1), 0);
        let floor = if rq.stack_limit_v.is_some() {
            O::R(rq.stack_base_v, 0)
        } else {
            O::Imm(0)
        };
        self.valu("V_CMP_NE_U32", in_b, vec![O::R(rq.in_blas, 0), O::Imm(0)], 0);
        self.valu("V_CNDMASK_B32", min_sp, vec![floor, O::R(rq.tlas_sp, 0), in_b], 0);
        let can_pop = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_GT_U32", can_pop, vec![O::R(rq.stack_sp, 0), min_sp], 0);
        self.copy_slot(dst_node_ptr, O::Imm(INVALID_NODE));

        if let (Some(spill_base), Some(spill_sp), Some(tlas_spill_sp)) =
            (rq.spill_base_bytes, rq.spill_sp, rq.tlas_spill_sp)
        {
            let min_spill = O::R(self.vreg(Class::V, 1), 0);
            let can_pop_spill = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CNDMASK_B32", min_spill, vec![O::Imm(0), O::R(tlas_spill_sp, 0), in_b], 0);
            self.valu("V_CMP_GT_U32", can_pop_spill, vec![O::R(spill_sp, 0), min_spill], 0);
            self.salu("S_AND_NOT1_B32", can_pop, vec![can_pop, can_pop_spill]);

            let l_pop_lds = self.label();
            self.sopc("S_CMP_EQ_U32", [can_pop_spill, O::Imm(0)]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_pop_lds });
            let save_spill = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_AND_SAVEEXEC_B32", save_spill, vec![can_pop_spill]);
            self.valu("V_SUB_NC_U32", O::R(spill_sp, 0), vec![O::R(spill_sp, 0), O::Imm(1)], 0);
            let off = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_LSHLREV_B32", off, vec![O::Imm(2), O::R(spill_sp, 0)], 0);
            let ioff = if spill_base <= 0x7f_ffff {
                spill_base as i32
            } else {
                self.valu("V_ADD_NC_U32", off, vec![off, O::Imm(spill_base)], 0);
                0
            };
            self.mi.push(MI::Scratch {
                name: "SCRATCH_LOAD_B32",
                vdst: Some(dst_node_ptr.o()),
                vaddr: Some(off),
                data: None,
                ioff,
            });
            self.salu("S_MOV_B32", O::Exec, vec![save_spill]);
            self.mi.push(MI::Label(l_pop_lds));
        }

        let save = O::R(self.vreg(Class::S, 1), 0);
        let l_skip = self.label();
        self.salu("S_AND_SAVEEXEC_B32", save, vec![can_pop]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_skip });
        if rq.stack_limit_v.is_some() {
            self.valu("V_SUB_NC_U32", O::R(rq.stack_sp, 0), vec![O::R(rq.stack_sp, 0), O::Imm(rq.stack_step_bytes)], 0);
            self.mi.push(MI::Ds {
                name: "DS_LOAD_B32",
                vdst: Some(dst_node_ptr.o()),
                addr: O::R(rq.stack_sp, 0),
                data: None,
                data1: None,
                off: 0,
            });
        } else {
            self.valu("V_SUB_NC_U32", O::R(rq.stack_sp, 0), vec![O::R(rq.stack_sp, 0), O::Imm(1)], 0);
            let off = O::R(self.vreg(Class::V, 1), 0);
            let addr = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_LSHLREV_B32", off, vec![O::Imm(2), O::R(rq.stack_sp, 0)], 0);
            self.valu("V_ADD_NC_U32", addr, vec![O::R(rq.stack_base_v, 0), off], 0);
            self.mi.push(MI::Ds {
                name: "DS_LOAD_B32",
                vdst: Some(dst_node_ptr.o()),
                addr,
                data: None,
                data1: None,
                off: 0,
            });
        }
        self.mi.push(MI::Label(l_skip));
        self.salu("S_MOV_B32", O::Exec, vec![save]);
    }

    /// Reserve LDS stack space for `num_rqs` ray queries and allocate their VGPR state at entry.
    pub(crate) fn preallocate_ray_queries(&mut self, rq_accels: &[(u32, Option<(u32, u32)>)]) -> Result<(), Error> {
        for &(rq_id, count) in &self.f.ray_query_arrays {
            let base_bytes = self
                .extra_scratch_dwords
                .checked_mul(4)
                .ok_or_else(|| Error::Unsupported("rayQuery array scratch offset overflow".into()))?;
            let need_dw = count
                .checked_mul(RQ_ARRAY_ELEM_DWORDS)
                .ok_or_else(|| Error::Unsupported("rayQuery array scratch size overflow".into()))?;
            self.extra_scratch_dwords = self
                .extra_scratch_dwords
                .checked_add(need_dw)
                .ok_or_else(|| Error::Unsupported("total rayQuery scratch dwords overflow".into()))?;
            self.rq_array_scratch.insert(rq_id, (base_bytes, count));
        }
        if rq_accels.is_empty() {
            return Ok(());
        }
        let mut lds = self.lds_bytes.max(self.f.workgroup_bytes).next_multiple_of(16);
        let wg_threads = match self.f.stage {
            Stage::Vertex | Stage::Fragment => 32u32,
            _ => (self.f.local_size[0].max(1))
                .saturating_mul(self.f.local_size[1].max(1))
                .saturating_mul(self.f.local_size[2].max(1))
                .max(1),
        };
        let tid = self.linear_thread_id();
        let stack_soa = self.rt_wave23_opt && self.rq_array_scratch.is_empty();
        let stack_depth = if self.rt_wave24_opt && self.rq_array_scratch.is_empty() && wg_threads >= 64 {
            BVH_STACK_DEPTH_W24
        } else {
            BVH_STACK_DEPTH
        };
        let stack_step_bytes = if stack_soa {
            wg_threads.saturating_mul(4)
        } else {
            4
        };
        let single_stack_bytes = wg_threads.saturating_mul(stack_depth * 4);
        let mut unique_rq_ids = Vec::new();
        for &(rq_id, _) in rq_accels {
            if !self.ray_queries.contains_key(&rq_id) && !unique_rq_ids.contains(&rq_id) {
                unique_rq_ids.push(rq_id);
            }
        }
        let alias_slots = if self.rt_wave27_opt
            && self.rq_array_scratch.is_empty()
            && unique_rq_ids.len() > 1
        {
            Some(assign_rq_lds_slots(self.f, &unique_rq_ids))
        } else {
            None
        };
        let spill_base_all = if self.rt_wave31_bvh_spill && self.rq_array_scratch.is_empty() {
            Some(
                self.extra_scratch_dwords
                    .checked_mul(4)
                    .ok_or_else(|| Error::Unsupported("BVH spill scratch offset overflow".into()))?,
            )
        } else {
            None
        };
        let mut next_spill_slot = 0u32;
        let mut max_spill_slots = 0u32;
        for &(rq_id, opt_accel) in rq_accels {
            if let Some(accel) = opt_accel {
                let _ = self.accel_rsrc(accel)?;
            }
            if self.ray_queries.contains_key(&rq_id) {
                continue;
            }
            let slot_idx = match alias_slots.as_ref().and_then(|m| m.get(&rq_id).copied()) {
                Some(slot) => slot,
                None => {
                    let s = next_spill_slot;
                    next_spill_slot += 1;
                    s
                }
            };
            max_spill_slots = max_spill_slots.max(slot_idx + 1);
            let slot_lds = if alias_slots.is_some() {
                lds.saturating_add(slot_idx.saturating_mul(single_stack_bytes))
            } else {
                lds
            };
            let spill_base_bytes = spill_base_all.map(|base| {
                base.saturating_add(slot_idx.saturating_mul(BVH_SPILL_DEPTH * 4))
            });
            let used = compute_rq_used_fields(self.f, rq_id, self.rt_wave23_opt);
            let regs = self.alloc_rq_regs(used, stack_step_bytes, stack_depth, stack_soa, spill_base_bytes);
            self.zero_rq_regs(&regs);
            let stack_off = O::R(self.vreg(Class::V, 1), 0);
            if stack_soa {
                self.valu("V_LSHLREV_B32", stack_off, vec![O::Imm(2), tid], 0);
            } else {
                self.valu("V_MUL_LO_U32", stack_off, vec![tid, O::Imm(BVH_STACK_STRIDE_BYTES)], 0);
            }
            self.valu("V_ADD_NC_U32", O::R(regs.stack_base_v, 0), vec![stack_off, O::Imm(slot_lds)], 0);
            if let Some(lim) = regs.stack_limit_v {
                self.copy_vr(regs.stack_sp, O::R(regs.stack_base_v, 0));
                self.copy_vr(regs.tlas_sp, O::R(regs.stack_base_v, 0));
                let total_bytes = stack_depth.saturating_mul(stack_step_bytes);
                self.valu("V_ADD_NC_U32", O::R(lim, 0), vec![O::R(regs.stack_base_v, 0), O::Imm(total_bytes)], 0);
            }
            self.rq_stack_base.insert(rq_id, slot_lds);
            if alias_slots.is_none() {
                lds = lds.saturating_add(single_stack_bytes);
            }
            self.ray_queries.insert(rq_id, regs);
        }
        if spill_base_all.is_some() && max_spill_slots > 0 {
            let spill_dw = max_spill_slots
                .checked_mul(BVH_SPILL_DEPTH)
                .ok_or_else(|| Error::Unsupported("BVH spill scratch size overflow".into()))?;
            self.extra_scratch_dwords = self
                .extra_scratch_dwords
                .checked_add(spill_dw)
                .ok_or_else(|| Error::Unsupported("total BVH spill scratch overflow".into()))?;
        }
        if let Some(m) = alias_slots {
            let num_slots = m.values().copied().max().map_or(0, |x| x + 1);
            lds = lds.saturating_add(num_slots.saturating_mul(single_stack_bytes));
        }
        self.lds_bytes = lds;
        Ok(())
    }

    /// Compute clamped per-lane scratch byte address `v_base` for `rayQueries[idx]`.
    pub(crate) fn rq_array_elem_addr(&mut self, rq_id: u32, idx: ValueId) -> Result<O, Error> {
        let &(base_bytes, count) = self.rq_array_scratch.get(&rq_id).ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} has no backing scratch array"))
        })?;
        let idx_v = self.src(idx, 0)?;
        let clamped = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MIN_U32", clamped, vec![idx_v, O::Imm(count.saturating_sub(1))], 0);
        let byte_off = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MUL_LO_U32", byte_off, vec![clamped, O::Imm(RQ_ARRAY_ELEM_BYTES)], 0);
        if base_bytes != 0 {
            self.valu("V_ADD_NC_U32", byte_off, vec![byte_off, O::Imm(base_bytes)], 0);
        }
        Ok(byte_off)
    }

    /// Load a scratch-backed `RayQueryRegs` state (and optionally its active LDS stack) from `v_base`.
    pub(crate) fn scratch_load_rq_state(&mut self, rq_id: u32, v_base: O, load_stack: bool) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        for (i, reg) in rq_state_operands(&rq).into_iter().enumerate() {
            self.mi.push(MI::Scratch {
                name: "SCRATCH_LOAD_B32",
                vdst: Some(reg),
                vaddr: Some(v_base),
                data: None,
                ioff: (i * 4) as i32,
            });
        }
        if !load_stack {
            return Ok(());
        }
        let depth_v = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MIN_U32", depth_v, vec![O::R(rq.stack_sp, 0), O::Imm(BVH_STACK_DEPTH)], 0);
        let k = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MOV_B32", k, vec![O::Imm(0)], 0);
        let save_exec = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_MOV_B32", save_exec, vec![O::Exec]);
        let l_loop = self.label();
        let l_done = self.label();
        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(l_loop));
        let cond = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_LT_U32", cond, vec![k, depth_v], 0);
        self.salu("S_AND_B32", O::Exec, vec![O::Exec, cond]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_done });
        let off_v = O::R(self.vreg(Class::V, 1), 0);
        let s_addr = O::R(self.vreg(Class::V, 1), 0);
        let lds_addr = O::R(self.vreg(Class::V, 1), 0);
        let tmp = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_LSHLREV_B32", off_v, vec![O::Imm(2), k], 0);
        self.valu("V_ADD_NC_U32", s_addr, vec![v_base, off_v], 0);
        self.valu("V_ADD_NC_U32", lds_addr, vec![O::R(rq.stack_base_v, 0), off_v], 0);
        self.mi.push(MI::Scratch {
            name: "SCRATCH_LOAD_B32",
            vdst: Some(tmp),
            vaddr: Some(s_addr),
            data: None,
            ioff: (RQ_STATE_DWORDS * 4) as i32,
        });
        self.mi.push(MI::Ds {
            name: "DS_STORE_B32",
            vdst: None,
            addr: lds_addr,
            data: Some(tmp),
            data1: None,
            off: 0,
        });
        self.valu("V_ADD_NC_U32", k, vec![k, O::Imm(1)], 0);
        self.mi.push(MI::Branch { name: "S_BRANCH", target: l_loop });
        self.mi.push(MI::LoopEnd);
        self.mi.push(MI::Label(l_done));
        self.salu("S_MOV_B32", O::Exec, vec![save_exec]);
        Ok(())
    }

    /// Store a working `RayQueryRegs` state (and optionally its active LDS stack) to scratch at `v_base`.
    pub(crate) fn scratch_store_rq_state(&mut self, rq_id: u32, v_base: O, store_stack: bool) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        for (i, reg) in rq_state_operands(&rq).into_iter().enumerate() {
            self.mi.push(MI::Scratch {
                name: "SCRATCH_STORE_B32",
                vdst: None,
                vaddr: Some(v_base),
                data: Some(reg),
                ioff: (i * 4) as i32,
            });
        }
        if !store_stack {
            return Ok(());
        }
        let depth_v = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MIN_U32", depth_v, vec![O::R(rq.stack_sp, 0), O::Imm(BVH_STACK_DEPTH)], 0);
        let k = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MOV_B32", k, vec![O::Imm(0)], 0);
        let save_exec = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_MOV_B32", save_exec, vec![O::Exec]);
        let l_loop = self.label();
        let l_done = self.label();
        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(l_loop));
        let cond = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_LT_U32", cond, vec![k, depth_v], 0);
        self.salu("S_AND_B32", O::Exec, vec![O::Exec, cond]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_done });
        let off_v = O::R(self.vreg(Class::V, 1), 0);
        let s_addr = O::R(self.vreg(Class::V, 1), 0);
        let lds_addr = O::R(self.vreg(Class::V, 1), 0);
        let tmp = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_LSHLREV_B32", off_v, vec![O::Imm(2), k], 0);
        self.valu("V_ADD_NC_U32", s_addr, vec![v_base, off_v], 0);
        self.valu("V_ADD_NC_U32", lds_addr, vec![O::R(rq.stack_base_v, 0), off_v], 0);
        self.mi.push(MI::Ds {
            name: "DS_LOAD_B32",
            vdst: Some(tmp),
            addr: lds_addr,
            data: None,
            data1: None,
            off: 0,
        });
        self.mi.push(MI::Scratch {
            name: "SCRATCH_STORE_B32",
            vdst: None,
            vaddr: Some(s_addr),
            data: Some(tmp),
            ioff: (RQ_STATE_DWORDS * 4) as i32,
        });
        self.valu("V_ADD_NC_U32", k, vec![k, O::Imm(1)], 0);
        self.mi.push(MI::Branch { name: "S_BRANCH", target: l_loop });
        self.mi.push(MI::LoopEnd);
        self.mi.push(MI::Label(l_done));
        self.salu("S_MOV_B32", O::Exec, vec![save_exec]);
        Ok(())
    }

    fn linear_thread_id(&mut self) -> O {
        if matches!(self.f.stage, Stage::Vertex | Stage::Fragment) {
            return self.lane_id();
        }
        let ls = self.f.local_size;
        let t = O::R(self.vreg(Class::V, 1), 0);
        let d = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_BFE_U32", t, vec![O::PV(0), O::Imm(20), O::Imm(10)], 0);
        self.valu("V_BFE_U32", d, vec![O::PV(0), O::Imm(10), O::Imm(10)], 0);
        self.valu("V_MAD_U32_U24", t, vec![t, O::Imm(ls[1]), d], 0);
        self.valu("V_BFE_U32", d, vec![O::PV(0), O::Imm(0), O::Imm(10)], 0);
        self.valu("V_MAD_U32_U24", d, vec![t, O::Imm(ls[0]), d], 0);
        d
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ray_query_init(
        &mut self,
        rq_id: u32,
        accel: AccelTarget,
        ray_flags: ValueId,
        cull_mask: ValueId,
        origin: ValueId,
        t_min: ValueId,
        direction: ValueId,
        t_max: ValueId,
    ) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        // Reset stack pointers to this lane's base and clear candidate/committed hit state.
        let tid = self.linear_thread_id();
        let stack_base = self.rq_stack_base[&rq_id];
        let stack_off = O::R(self.vreg(Class::V, 1), 0);
        if rq.stack_soa {
            self.valu("V_LSHLREV_B32", stack_off, vec![O::Imm(2), tid], 0);
        } else {
            self.valu("V_MUL_LO_U32", stack_off, vec![tid, O::Imm(BVH_STACK_STRIDE_BYTES)], 0);
        }
        self.valu("V_ADD_NC_U32", O::R(rq.stack_base_v, 0), vec![stack_off, O::Imm(stack_base)], 0);
        if let Some(lim) = rq.stack_limit_v {
            self.copy_vr(rq.stack_sp, O::R(rq.stack_base_v, 0));
            self.copy_vr(rq.tlas_sp, O::R(rq.stack_base_v, 0));
            let total_bytes = rq.stack_depth.saturating_mul(rq.stack_step_bytes);
            self.valu(
                "V_ADD_NC_U32",
                O::R(lim, 0),
                vec![O::R(rq.stack_base_v, 0), O::Imm(total_bytes)],
                0,
            );
        } else {
            self.copy_vr(rq.stack_sp, O::Imm(0));
            self.copy_vr(rq.tlas_sp, O::Imm(0));
        }
        for v in [rq.spill_sp, rq.tlas_spill_sp].into_iter().flatten() {
            self.copy_vr(v, O::Imm(0));
        }

        let rf = self.src(ray_flags, 0)?;
        let cm = self.src(cull_mask, 0)?;
        let t0 = self.src(t_min, 0)?;
        let t1 = self.src(t_max, 0)?;
        self.copy_vr(rq.flags, rf);
        if rq.bvh_vaddr.is_some() {
            self.valu("V_AND_B32", rq.cull_mask.o(), vec![cm, O::Imm(0xff)], 0);
        } else {
            self.copy_slot(rq.cull_mask, cm);
        }
        self.copy_vr(rq.t_min, t0);
        self.copy_slot(rq.t_max, t1);
        for k in 0..3 {
            let o = self.src(origin, k as u8)?;
            let d = self.src(direction, k as u8)?;
            self.copy_vr(rq.world_orig[k], o);
            self.copy_slot(rq.cur_orig[k], o);
            if let Some(co) = rq.cand_obj_orig { self.copy_vr(co[k], o); }
            if let Some(co) = rq.comm_obj_orig { self.copy_vr(co[k], o); }
            self.copy_vr(rq.world_dir[k], d);
            self.copy_slot(rq.cur_dir[k], d);
            if let Some(cd) = rq.cand_obj_dir { self.copy_vr(cd[k], d); }
            if let Some(cd) = rq.comm_obj_dir { self.copy_vr(cd[k], d); }
        }

        // Load root_node_ptr from AccelStructHeader dword 2 (offset 8): 0x15 or INVALID_NODE,
        // save tlas_va for later BLAS->TLAS returns / re-init, and initialize cur_bvh_base = tlas_va >> 3.
        match accel {
            AccelTarget::Binding(s, b) => {
                let rsrc_s = self.accel_rsrc((s, b))?;
                let base_va = self.bvh_base_va_sgpr(rsrc_s);
                self.valu("V_MOV_B32", O::R(rq.tlas_va, 0), vec![O::R(base_va, 0)], 0);
                self.valu("V_MOV_B32", O::R(rq.tlas_va, 1), vec![O::R(base_va, 1)], 0);
                self.set_bvh_base_from_sgpr(rq.cur_bvh_base, base_va);
                let root_s = self.vreg(Class::S, 1);
                self.mi.push(MI::Smem {
                    name: "S_LOAD_B32",
                    sdst: O::R(root_s, 0),
                    sbase: O::R(base_va, 0),
                    soff: None,
                    ioff: ACCEL_ROOT_NODE_OFFSET,
                });
                let root_v = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_MOV_B32", root_v, vec![O::R(root_s, 0)], 0);
                // Guard against uninitialized zero header in dry tests: 0 maps to DEFAULT_ROOT_NODE_PTR.
                let is_zero = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_EQ_U32", is_zero, vec![root_v, O::Imm(0)], 0);
                self.valu(
                    "V_CNDMASK_B32",
                    rq.node_ptr.o(),
                    vec![root_v, O::Imm(DEFAULT_ROOT_NODE_PTR), is_zero],
                    0,
                );
            }
            AccelTarget::DynamicVa(va_val) => {
                let va_lo = self.src(va_val, 0)?;
                let va_hi = self.src(va_val, 1)?;
                self.valu("V_MOV_B32", O::R(rq.tlas_va, 0), vec![va_lo], 0);
                self.valu("V_MOV_B32", O::R(rq.tlas_va, 1), vec![va_hi], 0);
                self.set_bvh_base_from_vgpr(rq.cur_bvh_base, rq.tlas_va);

                let root_v = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_MOV_B32", root_v, vec![O::Imm(INVALID_NODE)], 0);
                let va_or = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_OR_B32", va_or, vec![O::R(rq.tlas_va, 0), O::R(rq.tlas_va, 1)], 0);
                let nz_mask = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_NE_U32", nz_mask, vec![va_or, O::Imm(0)], 0);
                let save_nz = O::R(self.vreg(Class::S, 1), 0);
                let l_root_done = self.label();
                self.salu("S_AND_SAVEEXEC_B32", save_nz, vec![nz_mask]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_root_done });
                let l_wf = self.label();
                self.mi.push(MI::LoopBegin);
                self.mi.push(MI::Label(l_wf));
                let s_va = self.vreg(Class::S, 2);
                self.mi.push(MI::Valu {
                    name: "V_READFIRSTLANE_B32",
                    dst: O::R(s_va, 0),
                    sdst: None,
                    src: vec![O::R(rq.tlas_va, 0)],
                    neg: 0,
                });
                self.mi.push(MI::Valu {
                    name: "V_READFIRSTLANE_B32",
                    dst: O::R(s_va, 1),
                    sdst: None,
                    src: vec![O::R(rq.tlas_va, 1)],
                    neg: 0,
                });
                let eq_lo = O::R(self.vreg(Class::S, 1), 0);
                let eq_hi = O::R(self.vreg(Class::S, 1), 0);
                let eq_va = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_EQ_U32", eq_lo, vec![O::R(rq.tlas_va, 0), O::R(s_va, 0)], 0);
                self.valu("V_CMP_EQ_U32", eq_hi, vec![O::R(rq.tlas_va, 1), O::R(s_va, 1)], 0);
                self.salu("S_AND_B32", eq_va, vec![eq_lo, eq_hi]);
                let iter_save = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_AND_SAVEEXEC_B32", iter_save, vec![eq_va]);
                let root_s = self.vreg(Class::S, 1);
                self.mi.push(MI::Smem {
                    name: "S_LOAD_B32",
                    sdst: O::R(root_s, 0),
                    sbase: O::R(s_va, 0),
                    soff: None,
                    ioff: ACCEL_ROOT_NODE_OFFSET,
                });
                let tmp_v = O::R(self.vreg(Class::V, 1), 0);
                let is_zero = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_MOV_B32", tmp_v, vec![O::R(root_s, 0)], 0);
                self.valu("V_CMP_EQ_U32", is_zero, vec![tmp_v, O::Imm(0)], 0);
                self.valu("V_CNDMASK_B32", root_v, vec![tmp_v, O::Imm(DEFAULT_ROOT_NODE_PTR), is_zero], 0);
                self.salu("S_AND_NOT1_B32", O::Exec, vec![iter_save, eq_va]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: l_wf });
                self.mi.push(MI::LoopEnd);
                self.mi.push(MI::Label(l_root_done));
                self.salu("S_MOV_B32", O::Exec, vec![save_nz]);
                self.copy_slot(rq.node_ptr, root_v);
            }
        }

        self.copy_vr(rq.in_blas, O::Imm(0));
        self.copy_vr(rq.cur_inst_flags, O::Imm(0));
        if let Some(v) = rq.cur_inst_off { self.copy_vr(v, O::Imm(0)); }
        if let Some(v) = rq.cand_inst_off { self.copy_vr(v, O::Imm(0)); }
        if let Some(v) = rq.comm_inst_off { self.copy_vr(v, O::Imm(0)); }
        if let Some(v) = rq.cand_type { self.copy_vr(v, O::Imm(0)); }
        if let Some(v) = rq.comm_type { self.copy_vr(v, O::Imm(0)); }
        self.copy_vr(rq.cand_t, O::Imm(0));
        if let Some(v) = rq.comm_t { self.copy_vr(v, O::Imm(0)); }
        Ok(())
    }

    pub(crate) fn ray_query_terminate(&mut self, rq_id: u32) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        self.copy_slot(rq.node_ptr, O::Imm(INVALID_NODE));
        self.copy_vr(rq.in_blas, O::Imm(0));
        Ok(())
    }

    pub(crate) fn ray_query_generate_intersection(&mut self, rq_id: u32, hit_t: ValueId) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        let ht = self.src(hit_t, 0)?;
        let c_aabb = O::R(self.vreg(Class::S, 1), 0);
        let c_ge = O::R(self.vreg(Class::S, 1), 0);
        let c_le = O::R(self.vreg(Class::S, 1), 0);
        let ok = O::R(self.vreg(Class::S, 1), 0);
        let cand_type_v = rq.cand_type.expect("cand_type live for GenerateIntersection");
        self.valu("V_CMP_EQ_U32", c_aabb, vec![O::R(cand_type_v, 0), O::Imm(2)], 0);
        self.valu("V_CMP_GE_F32", c_ge, vec![ht, O::R(rq.t_min, 0)], 0);
        self.valu("V_CMP_LE_F32", c_le, vec![ht, rq.t_max.o()], 0);
        self.salu("S_AND_B32", ok, vec![c_aabb, c_ge]);
        self.salu("S_AND_B32", ok, vec![ok, c_le]);

        let save_ok = O::R(self.vreg(Class::S, 1), 0);
        let l_skip_gen = self.label();
        self.sopc("S_CMP_EQ_U32", [ok, O::Imm(0)]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip_gen });
        self.salu("S_AND_SAVEEXEC_B32", save_ok, vec![ok]);
        self.copy_vr(rq.cand_t, ht);
        self.copy_slot(rq.t_max, ht);
        if let Some(cu) = rq.cand_u { self.copy_vr(cu, O::Imm(0)); }
        if let Some(cv) = rq.cand_v { self.copy_vr(cv, O::Imm(0)); }
        if let Some(v) = rq.comm_type { self.copy_vr(v, O::Imm(2)); }
        if let Some(v) = rq.comm_t { self.copy_vr(v, ht); }
        if let Some(v) = rq.comm_u { self.copy_vr(v, O::Imm(0)); }
        if let Some(v) = rq.comm_v { self.copy_vr(v, O::Imm(0)); }
        if let Some(v) = rq.comm_front_face { self.copy_vr(v, O::Imm(0)); }
        if let (Some(dst), Some(src)) = (rq.comm_prim_id, rq.cand_prim_id) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_geom_id, rq.cand_geom_id) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_inst_id, rq.cand_inst_id) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_inst_custom, rq.cand_inst_custom) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_sbt_off, rq.cand_sbt_off) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_inst_off, rq.cand_inst_off) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_obj_orig, rq.cand_obj_orig) {
            for k in 0..3 { self.copy_vr(dst[k], O::R(src[k], 0)); }
        }
        if let (Some(dst), Some(src)) = (rq.comm_obj_dir, rq.cand_obj_dir) {
            for k in 0..3 { self.copy_vr(dst[k], O::R(src[k], 0)); }
        }
        let term_f = O::R(self.vreg(Class::V, 1), 0);
        let term_s = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_AND_B32", term_f, vec![O::R(rq.flags, 0), O::Imm(RAY_FLAG_TERMINATE_ON_FIRST_HIT)], 0);
        self.valu("V_CMP_NE_U32", term_s, vec![term_f, O::Imm(0)], 0);
        self.valu("V_CNDMASK_B32", rq.node_ptr.o(), vec![rq.node_ptr.o(), O::Imm(INVALID_NODE), term_s], 0);
        self.valu("V_CNDMASK_B32", O::R(rq.in_blas, 0), vec![O::R(rq.in_blas, 0), O::Imm(0), term_s], 0);
        self.salu("S_MOV_B32", O::Exec, vec![save_ok]);
        self.mi.push(MI::Label(l_skip_gen));
        Ok(())
    }

    pub(crate) fn ray_query_confirm_intersection(&mut self, rq_id: u32) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        if let Some(v) = rq.comm_type {
            if let Some(ct) = rq.cand_type {
                let is_aabb = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_EQ_U32", is_aabb, vec![O::R(ct, 0), O::Imm(2)], 0);
                self.valu("V_CNDMASK_B32", O::R(v, 0), vec![O::Imm(1), O::Imm(2), is_aabb], 0);
            } else {
                self.copy_vr(v, O::Imm(1));
            }
        }
        if let Some(v) = rq.comm_t { self.copy_vr(v, O::R(rq.cand_t, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_u, rq.cand_u) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_v, rq.cand_v) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_prim_id, rq.cand_prim_id) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_geom_id, rq.cand_geom_id) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_inst_id, rq.cand_inst_id) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_inst_custom, rq.cand_inst_custom) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_sbt_off, rq.cand_sbt_off) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_inst_off, rq.cand_inst_off) { self.copy_vr(dst, O::R(src, 0)); }
        if let (Some(dst), Some(src)) = (rq.comm_obj_orig, rq.cand_obj_orig) {
            for k in 0..3 { self.copy_vr(dst[k], O::R(src[k], 0)); }
        }
        if let (Some(dst), Some(src)) = (rq.comm_obj_dir, rq.cand_obj_dir) {
            for k in 0..3 { self.copy_vr(dst[k], O::R(src[k], 0)); }
        }
        if let (Some(dst), Some(src)) = (rq.comm_front_face, rq.cand_front_face) { self.copy_vr(dst, O::R(src, 0)); }
        self.copy_slot(rq.t_max, O::R(rq.cand_t, 0));
        Ok(())
    }

    pub(crate) fn ray_query_get(
        &mut self,
        rq_id: u32,
        field: RayQueryField,
        committed: Option<ValueId>,
        res: ValueId,
    ) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        enum Pick {
            Static(bool),
            Dynamic(O),
        }
        let pick = match committed {
            None => Pick::Static(true),
            Some(c) => match self.consts.get(&c).copied() {
                Some(v) => Pick::Static(v != 0),
                None => Pick::Dynamic(self.src(c, 0)?),
            },
        };
        let select_rq_vr = |me: &mut Self, cand: Option<VR>, comm: Option<VR>| -> O {
            let co = cand.map_or(O::Imm(0), |v| O::R(v, 0));
            let cm = comm.map_or(O::Imm(0), |v| O::R(v, 0));
            match &pick {
                Pick::Static(true) => cm,
                Pick::Static(false) => co,
                Pick::Dynamic(mask) => {
                    let t = O::R(me.vreg(Class::V, 1), 0);
                    me.valu("V_CNDMASK_B32", t, vec![co, cm, *mask], 0);
                    t
                }
            }
        };
        match field {
            RayQueryField::IntersectionType => match &pick {
                Pick::Static(true) => {
                    let d = O::R(self.def_v(res), 0);
                    let ct = rq.comm_type.map_or(O::Imm(0), |v| O::R(v, 0));
                    self.valu("V_MOV_B32", d, vec![ct], 0);
                }
                Pick::Static(false) => {
                    let is_aabb = O::R(self.vreg(Class::S, 1), 0);
                    let ct = rq.cand_type.map_or(O::Imm(0), |v| O::R(v, 0));
                    self.valu(
                        "V_CMP_EQ_U32",
                        is_aabb,
                        vec![ct, O::Imm(2)],
                        0,
                    );
                    let d = O::R(self.def_v(res), 0);
                    self.valu("V_CNDMASK_B32", d, vec![O::Imm(0), O::Imm(1), is_aabb], 0);
                }
                Pick::Dynamic(mask) => {
                    let is_aabb = O::R(self.vreg(Class::S, 1), 0);
                    let cand_t_v = rq.cand_type.map_or(O::Imm(0), |v| O::R(v, 0));
                    let comm_t_v = rq.comm_type.map_or(O::Imm(0), |v| O::R(v, 0));
                    self.valu(
                        "V_CMP_EQ_U32",
                        is_aabb,
                        vec![cand_t_v, O::Imm(2)],
                        0,
                    );
                    let cand_spv = O::R(self.vreg(Class::V, 1), 0);
                    self.valu(
                        "V_CNDMASK_B32",
                        cand_spv,
                        vec![O::Imm(0), O::Imm(1), is_aabb],
                        0,
                    );
                    let d = O::R(self.def_v(res), 0);
                    self.valu(
                        "V_CNDMASK_B32",
                        d,
                        vec![cand_spv, comm_t_v, *mask],
                        0,
                    );
                }
            },
            RayQueryField::T => {
                let v = select_rq_vr(self, Some(rq.cand_t), rq.comm_t);
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![v], 0);
            }
            RayQueryField::InstanceCustomIndex => {
                let v = select_rq_vr(self, rq.cand_inst_custom, rq.comm_inst_custom);
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![v], 0);
            }
            RayQueryField::InstanceId => {
                let v = select_rq_vr(self, rq.cand_inst_id, rq.comm_inst_id);
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![v], 0);
            }
            RayQueryField::InstanceSbtOffset => {
                let v = select_rq_vr(self, rq.cand_sbt_off, rq.comm_sbt_off);
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![v], 0);
            }
            RayQueryField::GeometryIndex => {
                let v = select_rq_vr(self, rq.cand_geom_id, rq.comm_geom_id);
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![v], 0);
            }
            RayQueryField::PrimitiveIndex => {
                let v = select_rq_vr(self, rq.cand_prim_id, rq.comm_prim_id);
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![v], 0);
            }
            RayQueryField::Barycentrics => {
                let u = select_rq_vr(self, rq.cand_u, rq.comm_u);
                let v = select_rq_vr(self, rq.cand_v, rq.comm_v);
                let d = self.def_v(res);
                self.valu("V_MOV_B32", O::R(d, 0), vec![u], 0);
                self.valu("V_MOV_B32", O::R(d, 1), vec![v], 0);
            }
            RayQueryField::FrontFace => {
                let v = select_rq_vr(self, rq.cand_front_face, rq.comm_front_face);
                let d = O::R(self.def_s(res), 0);
                self.valu("V_CMP_NE_U32", d, vec![v, O::Imm(0)], 0);
            }
            RayQueryField::CandidateAabbOpaque => {
                let d = O::R(self.def_s(res), 0);
                let co = rq.cand_opaque.map_or(O::Imm(0), |v| O::R(v, 0));
                self.valu("V_CMP_NE_U32", d, vec![co, O::Imm(0)], 0);
            }
            RayQueryField::WorldRayOrigin => {
                let d = self.def_v(res);
                for k in 0..3 {
                    self.valu("V_MOV_B32", O::R(d, k as u8), vec![O::R(rq.world_orig[k], 0)], 0);
                }
            }
            RayQueryField::WorldRayDirection => {
                let d = self.def_v(res);
                for k in 0..3 {
                    self.valu("V_MOV_B32", O::R(d, k as u8), vec![O::R(rq.world_dir[k], 0)], 0);
                }
            }
            RayQueryField::RayTMin => {
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![O::R(rq.t_min, 0)], 0);
            }
            RayQueryField::RayFlags => {
                let d = O::R(self.def_v(res), 0);
                self.valu("V_MOV_B32", d, vec![O::R(rq.flags, 0)], 0);
            }
            RayQueryField::ObjectRayOrigin => {
                let d = self.def_v(res);
                for k in 0..3 {
                    let v = match &pick {
                        Pick::Static(true) => rq.comm_obj_orig.map_or(rq.cur_orig[k].o(), |a| O::R(a[k], 0)),
                        Pick::Static(false) => rq.cand_obj_orig.map_or(rq.cur_orig[k].o(), |a| O::R(a[k], 0)),
                        Pick::Dynamic(mask) => {
                            let co = rq.cand_obj_orig.map_or(rq.cur_orig[k].o(), |a| O::R(a[k], 0));
                            let cm = rq.comm_obj_orig.map_or(rq.cur_orig[k].o(), |a| O::R(a[k], 0));
                            let t = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_CNDMASK_B32", t, vec![co, cm, *mask], 0);
                            t
                        }
                    };
                    self.valu("V_MOV_B32", O::R(d, k as u8), vec![v], 0);
                }
            }
            RayQueryField::ObjectRayDirection => {
                let d = self.def_v(res);
                for k in 0..3 {
                    let v = match &pick {
                        Pick::Static(true) => rq.comm_obj_dir.map_or(rq.cur_dir[k].o(), |a| O::R(a[k], 0)),
                        Pick::Static(false) => rq.cand_obj_dir.map_or(rq.cur_dir[k].o(), |a| O::R(a[k], 0)),
                        Pick::Dynamic(mask) => {
                            let co = rq.cand_obj_dir.map_or(rq.cur_dir[k].o(), |a| O::R(a[k], 0));
                            let cm = rq.comm_obj_dir.map_or(rq.cur_dir[k].o(), |a| O::R(a[k], 0));
                            let t = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_CNDMASK_B32", t, vec![co, cm, *mask], 0);
                            t
                        }
                    };
                    self.valu("V_MOV_B32", O::R(d, k as u8), vec![v], 0);
                }
            }
            RayQueryField::ObjectToWorldCol(col) | RayQueryField::WorldToObjectCol(col) => {
                let base_off = if matches!(field, RayQueryField::ObjectToWorldCol(_)) {
                    0x40i32
                } else {
                    0x00i32
                };
                let inst_off = select_rq_vr(self, rq.cand_inst_off, rq.comm_inst_off);
                let inst_v = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_MOV_B32", inst_v, vec![inst_off], 0);
                let d = self.def_v(res);
                for row in 0..3u8 {
                    let id_bits = if row == col { 0x3f80_0000u32 } else { 0u32 };
                    self.valu("V_MOV_B32", O::R(d, row), vec![O::Imm(id_bits)], 0);
                }
                let has_inst = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_NE_U32", has_inst, vec![inst_v, O::Imm(0)], 0);
                let save_inst = O::R(self.vreg(Class::S, 1), 0);
                let l_done_mat = self.label();
                self.sopc("S_CMP_EQ_U32", [has_inst, O::Imm(0)]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_done_mat });
                self.salu("S_AND_SAVEEXEC_B32", save_inst, vec![has_inst]);

                let wf_save = self.vreg(Class::S, 1);
                self.salu("S_MOV_B32", O::R(wf_save, 0), vec![O::Exec]);
                let l_wf = self.label();
                self.mi.push(MI::LoopBegin);
                self.mi.push(MI::Label(l_wf));
                let tlas_va = self.vreg(Class::S, 2);
                self.mi.push(MI::Valu {
                    name: "V_READFIRSTLANE_B32",
                    dst: O::R(tlas_va, 0),
                    sdst: None,
                    src: vec![O::R(rq.tlas_va, 0)],
                    neg: 0,
                });
                self.mi.push(MI::Valu {
                    name: "V_READFIRSTLANE_B32",
                    dst: O::R(tlas_va, 1),
                    sdst: None,
                    src: vec![O::R(rq.tlas_va, 1)],
                    neg: 0,
                });
                let eq_lo = O::R(self.vreg(Class::S, 1), 0);
                let eq_hi = O::R(self.vreg(Class::S, 1), 0);
                let eq_va = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_EQ_U32", eq_lo, vec![O::R(rq.tlas_va, 0), O::R(tlas_va, 0)], 0);
                self.valu("V_CMP_EQ_U32", eq_hi, vec![O::R(rq.tlas_va, 1), O::R(tlas_va, 1)], 0);
                self.salu("S_AND_B32", eq_va, vec![eq_lo, eq_hi]);
                let iter_save = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_AND_SAVEEXEC_B32", iter_save, vec![eq_va]);
                for row in 0..3u8 {
                    self.mi.push(MI::Global {
                        name: "GLOBAL_LOAD_B32",
                        vdst: Some(O::R(d, row)),
                        vaddr: inst_v,
                        saddr: O::R(tlas_va, 0),
                        data: None,
                        ioff: base_off + (row as i32) * 16 + (col as i32) * 4,
                        th: 0,
                        scope: 0,
                    });
                }
                self.salu("S_AND_NOT1_B32", O::Exec, vec![iter_save, eq_va]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: l_wf });
                self.mi.push(MI::LoopEnd);
                self.salu("S_MOV_B32", O::Exec, vec![O::R(wf_save, 0)]);

                self.salu("S_MOV_B32", O::Exec, vec![save_inst]);
                self.mi.push(MI::Label(l_done_mat));
            }
        }
        Ok(())
    }

    pub(crate) fn ray_query_proceed(&mut self, rq_id: u32, res: ValueId) -> Result<(), Error> {
        let rq = self.ray_queries.get(&rq_id).cloned().ok_or_else(|| {
            Error::Internal(format!("ray query {rq_id} was not preallocated"))
        })?;
        let fast_tr = self.rt_fast_traversal;
        let proceed_mask = self.def_s(res);
        self.salu("S_MOV_B32", O::R(proceed_mask, 0), vec![O::Imm(0)]);

        let outer_exec = self.vreg(Class::S, 1);
        self.salu("S_MOV_B32", O::R(outer_exec, 0), vec![O::Exec]);
        let l_done = self.label();
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_done });

        let global_bvh_rsrc = self.vreg(Class::S, 4);
        for (c, &word) in GFX12_GLOBAL_BVH_RSRC.iter().enumerate() {
            self.salu("S_MOV_B32", O::R(global_bvh_rsrc, c as u8), vec![O::Imm(word)]);
        }

        let step_budget = if fast_tr {
            let s = self.vreg(Class::S, 1);
            self.salu("S_MOV_B32", O::R(s, 0), vec![O::Imm(BVH_STEP_BUDGET)]);
            s
        } else {
            let v = self.vreg(Class::V, 1);
            self.copy_vr(v, O::Imm(BVH_STEP_BUDGET));
            v
        };

        // Precompute loop-invariant ray-flag masks over active lanes once before the traversal loop.
        let f_tmp = O::R(self.vreg(Class::V, 1), 0);
        let mut hoist_flag = |bit: u32, tmp: O| -> O {
            let s = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_AND_B32", tmp, vec![O::R(rq.flags, 0), O::Imm(bit)], 0);
            self.valu("V_CMP_NE_U32", s, vec![tmp, O::Imm(0)], 0);
            s
        };
        let force_opq = hoist_flag(RAY_FLAG_OPAQUE, f_tmp);
        let no_opq = hoist_flag(RAY_FLAG_NO_OPAQUE, f_tmp);
        let term_flag = hoist_flag(RAY_FLAG_TERMINATE_ON_FIRST_HIT, f_tmp);
        let cull_back = hoist_flag(RAY_FLAG_CULL_BACK_FACING, f_tmp);
        let cull_front = hoist_flag(RAY_FLAG_CULL_FRONT_FACING, f_tmp);
        let cull_opq = hoist_flag(RAY_FLAG_CULL_OPAQUE, f_tmp);
        let cull_no_opq = hoist_flag(RAY_FLAG_CULL_NO_OPAQUE, f_tmp);

        let l_top = self.label();
        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(l_top));

        // 0) Guard against GPU hang: drop / break when traversal step budget reaches 0.
        if fast_tr {
            self.sopc("S_CMP_EQ_U32", [O::R(step_budget, 0), O::Imm(0)]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_done });
            self.salu(
                "S_SUB_CO_U32",
                O::R(step_budget, 0),
                vec![O::R(step_budget, 0), O::Imm(1)],
            );
        } else {
            let has_budget = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_NE_U32", has_budget, vec![O::R(step_budget, 0), O::Imm(0)], 0);
            self.salu("S_AND_B32", O::Exec, vec![O::Exec, has_budget]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_done });
            self.valu("V_SUB_NC_U32", O::R(step_budget, 0), vec![O::R(step_budget, 0), O::Imm(1)], 0);
        }

        // 1-2) Handle INVALID_NODE (BLAS->TLAS return & finished lanes).
        if fast_tr {
            let is_inv = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_EQ_U32", is_inv, vec![rq.node_ptr.o(), O::Imm(INVALID_NODE)], 0);
            let l_not_inv = self.label();
            self.sopc("S_CMP_EQ_U32", [is_inv, O::Imm(0)]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_not_inv });
            {
                let is_blas = O::R(self.vreg(Class::S, 1), 0);
                let blas_ret = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_NE_U32", is_blas, vec![O::R(rq.in_blas, 0), O::Imm(0)], 0);
                self.salu("S_AND_B32", blas_ret, vec![is_inv, is_blas]);
                let save_blas = O::R(self.vreg(Class::S, 1), 0);
                let l_skip_blas_ret = self.label();
                self.salu("S_AND_SAVEEXEC_B32", save_blas, vec![blas_ret]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_skip_blas_ret });
                self.copy_vr(rq.in_blas, O::Imm(0));
                if let Some(cio) = rq.cur_inst_off { self.copy_vr(cio, O::Imm(0)); }
                for k in 0..3 {
                    self.copy_slot(rq.cur_orig[k], O::R(rq.world_orig[k], 0));
                    self.copy_slot(rq.cur_dir[k], O::R(rq.world_dir[k], 0));
                }
                self.set_bvh_base_from_vgpr(rq.cur_bvh_base, rq.tlas_va);
                self.pop_bvh_stack(&rq, rq.node_ptr);
                self.mi.push(MI::Label(l_skip_blas_ret));
                self.salu("S_MOV_B32", O::Exec, vec![save_blas]);

                let still_inv = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_EQ_U32", still_inv, vec![rq.node_ptr.o(), O::Imm(INVALID_NODE)], 0);
                self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, still_inv]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_done });
            }
            self.mi.push(MI::Label(l_not_inv));
        } else {
            let is_inv = O::R(self.vreg(Class::S, 1), 0);
            let is_blas = O::R(self.vreg(Class::S, 1), 0);
            let blas_ret = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_EQ_U32", is_inv, vec![rq.node_ptr.o(), O::Imm(INVALID_NODE)], 0);
            self.valu("V_CMP_NE_U32", is_blas, vec![O::R(rq.in_blas, 0), O::Imm(0)], 0);
            self.salu("S_AND_B32", blas_ret, vec![is_inv, is_blas]);
            let save_blas = O::R(self.vreg(Class::S, 1), 0);
            let l_skip_blas_ret = self.label();
            self.salu("S_AND_SAVEEXEC_B32", save_blas, vec![blas_ret]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_skip_blas_ret });
            self.copy_vr(rq.in_blas, O::Imm(0));
            if let Some(cio) = rq.cur_inst_off { self.copy_vr(cio, O::Imm(0)); }
            for k in 0..3 {
                self.copy_slot(rq.cur_orig[k], O::R(rq.world_orig[k], 0));
                self.copy_slot(rq.cur_dir[k], O::R(rq.world_dir[k], 0));
            }
            self.set_bvh_base_from_vgpr(rq.cur_bvh_base, rq.tlas_va);
            self.pop_bvh_stack(&rq, rq.node_ptr);
            self.mi.push(MI::Label(l_skip_blas_ret));
            self.salu("S_MOV_B32", O::Exec, vec![save_blas]);

            let still_inv = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_EQ_U32", still_inv, vec![rq.node_ptr.o(), O::Imm(INVALID_NODE)], 0);
            self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, still_inv]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_done });
        }

        let node_type = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_AND_B32", node_type, vec![rq.node_ptr.o(), O::Imm(0xf)], 0);

        let is_bvh = O::R(self.vreg(Class::S, 1), 0);
        let save_bvh = O::R(self.vreg(Class::S, 1), 0);
        let l_bvh_body = self.label();
        let l_after_bvh = self.label();
        if self.rt_wave24_opt {
            self.valu("V_CMP_LE_U32", is_bvh, vec![node_type, O::Imm(5)], 0);
            self.salu("S_MOV_B32", save_bvh, vec![O::Exec]);
            self.sopc("S_CMP_EQ_U32", [is_bvh, O::Exec]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_bvh_body });
        }

        // 3) Case Instance node (node_type == 6): load HwInstanceNode and enter BLAS.
        let is_inst = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_EQ_U32", is_inst, vec![node_type, O::Imm(6)], 0);
        let save_inst = O::R(self.vreg(Class::S, 1), 0);
        let l_after_inst = self.label();
        if fast_tr {
            self.sopc("S_CMP_EQ_U32", [is_inst, O::Imm(0)]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_inst });
            self.salu("S_AND_SAVEEXEC_B32", save_inst, vec![is_inst]);
        } else {
            self.salu("S_AND_SAVEEXEC_B32", save_inst, vec![is_inst]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_inst });
        }
        {
            let wf_save = self.vreg(Class::S, 1);
            self.salu("S_MOV_B32", O::R(wf_save, 0), vec![O::Exec]);
            let l_wf = self.label();
            self.mi.push(MI::LoopBegin);
            self.mi.push(MI::Label(l_wf));
            let tlas_va = self.vreg(Class::S, 2);
            self.mi.push(MI::Valu {
                name: "V_READFIRSTLANE_B32",
                dst: O::R(tlas_va, 0),
                sdst: None,
                src: vec![O::R(rq.tlas_va, 0)],
                neg: 0,
            });
            self.mi.push(MI::Valu {
                name: "V_READFIRSTLANE_B32",
                dst: O::R(tlas_va, 1),
                sdst: None,
                src: vec![O::R(rq.tlas_va, 1)],
                neg: 0,
            });
            let eq_lo = O::R(self.vreg(Class::S, 1), 0);
            let eq_hi = O::R(self.vreg(Class::S, 1), 0);
            let eq_va = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_EQ_U32", eq_lo, vec![O::R(rq.tlas_va, 0), O::R(tlas_va, 0)], 0);
            self.valu("V_CMP_EQ_U32", eq_hi, vec![O::R(rq.tlas_va, 1), O::R(tlas_va, 1)], 0);
            self.salu("S_AND_B32", eq_va, vec![eq_lo, eq_hi]);
            let iter_save = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_AND_SAVEEXEC_B32", iter_save, vec![eq_va]);

            let inst_off = O::R(self.vreg(Class::V, 1), 0);
            let shifted = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_AND_B32", shifted, vec![rq.node_ptr.o(), O::Imm(!0xfu32)], 0);
            self.valu("V_LSHLREV_B32", inst_off, vec![O::Imm(3), shifted], 0);
            let w38 = O::R(self.vreg(Class::V, 1), 0);
            self.mi.push(MI::Global {
                name: "GLOBAL_LOAD_B32",
                vdst: Some(w38),
                vaddr: inst_off,
                saddr: O::R(tlas_va, 0),
                data: None,
                ioff: 0x38,
                th: 0,
                scope: 0,
            });
            let inst_mask = O::R(self.vreg(Class::V, 1), 0);
            let mask_and = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_LSHRREV_B32", inst_mask, vec![O::Imm(24), w38], 0);
            self.valu("V_AND_B32", mask_and, vec![inst_mask, rq.cull_mask.o()], 0);
            let keep = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_NE_U32", keep, vec![mask_and, O::Imm(0)], 0);

            // Culled instances just pop next TLAS node.
            let culled = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_AND_NOT1_B32", culled, vec![O::Exec, keep]);
            let save_cull = O::R(self.vreg(Class::S, 1), 0);
            let l_not_culled = self.label();
            self.salu("S_AND_SAVEEXEC_B32", save_cull, vec![culled]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_not_culled });
            self.pop_bvh_stack(&rq, rq.node_ptr);
            self.mi.push(MI::Label(l_not_culled));
            self.salu("S_MOV_B32", O::Exec, vec![save_cull]);

            // Active non-culled instance: descend into BLAS.
            let save_enter = O::R(self.vreg(Class::S, 1), 0);
            let l_done_enter = self.label();
            self.salu("S_AND_SAVEEXEC_B32", save_enter, vec![keep]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_done_enter });
            if let Some(cic) = rq.cur_inst_custom {
                self.valu("V_AND_B32", O::R(cic, 0), vec![w38, O::Imm(0x00ff_ffff)], 0);
            }
            {
                let w3c = O::R(self.vreg(Class::V, 1), 0);
                self.mi.push(MI::Global {
                    name: "GLOBAL_LOAD_B32",
                    vdst: Some(w3c),
                    vaddr: inst_off,
                    saddr: O::R(tlas_va, 0),
                    data: None,
                    ioff: 0x3c,
                    th: 0,
                    scope: 0,
                });
                self.valu("V_LSHRREV_B32", O::R(rq.cur_inst_flags, 0), vec![O::Imm(24), w3c], 0);
                if let Some(cso) = rq.cur_sbt_off {
                    self.valu("V_AND_B32", O::R(cso, 0), vec![w3c, O::Imm(0x00ff_ffff)], 0);
                }
            }
            if let Some(cio) = rq.cur_inst_off {
                self.copy_vr(cio, inst_off);
            }
            if let Some(cii) = rq.cur_inst_id {
                self.mi.push(MI::Global {
                    name: "GLOBAL_LOAD_B32",
                    vdst: Some(O::R(cii, 0)),
                    vaddr: inst_off,
                    saddr: O::R(tlas_va, 0),
                    data: None,
                    ioff: 0x70,
                    th: 0,
                    scope: 0,
                });
            }
            self.mi.push(MI::Global {
                name: "GLOBAL_LOAD_B32",
                vdst: Some(rq.node_ptr.o()),
                vaddr: inst_off,
                saddr: O::R(tlas_va, 0),
                data: None,
                ioff: 0x74,
                th: 0,
                scope: 0,
            });
            let blas_va = self.vreg(Class::V, 2);
            self.mi.push(MI::Global {
                name: "GLOBAL_LOAD_B64",
                vdst: Some(O::R(blas_va, 0)),
                vaddr: inst_off,
                saddr: O::R(tlas_va, 0),
                data: None,
                ioff: 0x30,
                th: 0,
                scope: 0,
            });
            self.copy_vr(rq.tlas_sp, O::R(rq.stack_sp, 0));
            if let (Some(tsp), Some(sp)) = (rq.tlas_spill_sp, rq.spill_sp) {
                self.copy_vr(tsp, O::R(sp, 0));
            }
            self.set_bvh_base_from_vgpr(rq.cur_bvh_base, blas_va);

            // Transform world ray to object ray via world_to_object (3x4 rows at 0x00, 0x10, 0x20).
            for row in 0..3usize {
                let r = self.vreg(Class::V, 4);
                self.mi.push(MI::Global {
                    name: "GLOBAL_LOAD_B128",
                    vdst: Some(O::R(r, 0)),
                    vaddr: inst_off,
                    saddr: O::R(tlas_va, 0),
                    data: None,
                    ioff: (row * 16) as i32,
                    th: 0,
                    scope: 0,
                });
                let ox = rq.cur_orig[row].o();
                let dx = rq.cur_dir[row].o();
                self.valu("V_MOV_B32", ox, vec![O::R(r, 3)], 0);
                self.valu("V_MOV_B32", dx, vec![O::Imm(0)], 0);
                for k in 0..3 {
                    self.valu("V_FMA_F32", ox, vec![O::R(r, k as u8), O::R(rq.world_orig[k], 0), ox], 0);
                    self.valu("V_FMA_F32", dx, vec![O::R(r, k as u8), O::R(rq.world_dir[k], 0), dx], 0);
                }
            }
            self.copy_vr(rq.in_blas, O::Imm(1));
            self.mi.push(MI::Label(l_done_enter));
            self.salu("S_MOV_B32", O::Exec, vec![save_enter]);

            self.salu("S_AND_NOT1_B32", O::Exec, vec![iter_save, eq_va]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: l_wf });
            self.mi.push(MI::LoopEnd);
            self.salu("S_MOV_B32", O::Exec, vec![O::R(wf_save, 0)]);
        }
        if fast_tr {
            self.salu("S_MOV_B32", O::Exec, vec![save_inst]);
            self.mi.push(MI::Label(l_after_inst));
        } else {
            self.mi.push(MI::Label(l_after_inst));
            self.salu("S_MOV_B32", O::Exec, vec![save_inst]);
        }

        // 4) Case Procedural AABB leaf (node_type == 7): emit candidate and break to caller.
        let is_proc = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_EQ_U32", is_proc, vec![node_type, O::Imm(7)], 0);
        let save_proc = O::R(self.vreg(Class::S, 1), 0);
        let l_after_proc = self.label();
        if fast_tr {
            self.sopc("S_CMP_EQ_U32", [is_proc, O::Imm(0)]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_proc });
            self.salu("S_AND_SAVEEXEC_B32", save_proc, vec![is_proc]);
        } else {
            self.salu("S_AND_SAVEEXEC_B32", save_proc, vec![is_proc]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_proc });
        }
        {
            let skip_aabb_v = O::R(self.vreg(Class::V, 1), 0);
            let keep_aabb = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_AND_B32", skip_aabb_v, vec![O::R(rq.flags, 0), O::Imm(RAY_FLAG_SKIP_AABBS)], 0);
            self.valu("V_CMP_EQ_U32", keep_aabb, vec![skip_aabb_v, O::Imm(0)], 0);
            let save_keep_aabb = O::R(self.vreg(Class::S, 1), 0);
            let l_skip_aabb_cand = self.label();
            self.salu("S_AND_SAVEEXEC_B32", save_keep_aabb, vec![keep_aabb]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_skip_aabb_cand });
            {
                let aabb_raw_opq = rq.cand_opaque.unwrap_or_else(|| self.vreg(Class::V, 1));
                // Reconstruct active BVH base VA (`cur_bvh_base << 3`) and leaf byte offset
                // (`(node_ptr & !0xf) << 3`), then load `[prim_id, geom_id, opaque]` via waterfall.
                let bvh_lo_hi = self.vreg(Class::V, 2);
                let top3 = O::R(self.vreg(Class::V, 1), 0);
                let hi_sh = O::R(self.vreg(Class::V, 1), 0);
                self.valu(
                    "V_LSHLREV_B32",
                    O::R(bvh_lo_hi, 0),
                    vec![O::Imm(3), rq.cur_bvh_base.at(0)],
                    0,
                );
                self.valu("V_LSHRREV_B32", top3, vec![O::Imm(29), rq.cur_bvh_base.at(0)], 0);
                self.valu("V_LSHLREV_B32", hi_sh, vec![O::Imm(3), rq.cur_bvh_base.at(1)], 0);
                self.valu("V_OR_B32", O::R(bvh_lo_hi, 1), vec![hi_sh, top3], 0);
                let shifted = O::R(self.vreg(Class::V, 1), 0);
                let leaf_off = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", shifted, vec![rq.node_ptr.o(), O::Imm(!0xfu32)], 0);
                self.valu("V_LSHLREV_B32", leaf_off, vec![O::Imm(3), shifted], 0);

                let wf_save = self.vreg(Class::S, 1);
                self.salu("S_MOV_B32", O::R(wf_save, 0), vec![O::Exec]);
                let l_wf = self.label();
                self.mi.push(MI::LoopBegin);
                self.mi.push(MI::Label(l_wf));
                let bvh_s = self.vreg(Class::S, 2);
                self.mi.push(MI::Valu {
                    name: "V_READFIRSTLANE_B32",
                    dst: O::R(bvh_s, 0),
                    sdst: None,
                    src: vec![O::R(bvh_lo_hi, 0)],
                    neg: 0,
                });
                self.mi.push(MI::Valu {
                    name: "V_READFIRSTLANE_B32",
                    dst: O::R(bvh_s, 1),
                    sdst: None,
                    src: vec![O::R(bvh_lo_hi, 1)],
                    neg: 0,
                });
                let eq_lo = O::R(self.vreg(Class::S, 1), 0);
                let eq_hi = O::R(self.vreg(Class::S, 1), 0);
                let eq_va = O::R(self.vreg(Class::S, 1), 0);
                self.valu(
                    "V_CMP_EQ_U32",
                    eq_lo,
                    vec![O::R(bvh_lo_hi, 0), O::R(bvh_s, 0)],
                    0,
                );
                self.valu(
                    "V_CMP_EQ_U32",
                    eq_hi,
                    vec![O::R(bvh_lo_hi, 1), O::R(bvh_s, 1)],
                    0,
                );
                self.salu("S_AND_B32", eq_va, vec![eq_lo, eq_hi]);
                let iter_save = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_AND_SAVEEXEC_B32", iter_save, vec![eq_va]);
                if let Some(cp) = rq.cand_prim_id {
                    self.mi.push(MI::Global {
                        name: "GLOBAL_LOAD_B32",
                        vdst: Some(O::R(cp, 0)),
                        vaddr: leaf_off,
                        saddr: O::R(bvh_s, 0),
                        data: None,
                        ioff: 0,
                        th: 0,
                        scope: 0,
                    });
                }
                if let Some(cg) = rq.cand_geom_id {
                    self.mi.push(MI::Global {
                        name: "GLOBAL_LOAD_B32",
                        vdst: Some(O::R(cg, 0)),
                        vaddr: leaf_off,
                        saddr: O::R(bvh_s, 0),
                        data: None,
                        ioff: 4,
                        th: 0,
                        scope: 0,
                    });
                }
                self.mi.push(MI::Global {
                    name: "GLOBAL_LOAD_B32",
                    vdst: Some(O::R(aabb_raw_opq, 0)),
                    vaddr: leaf_off,
                    saddr: O::R(bvh_s, 0),
                    data: None,
                    ioff: 8,
                    th: 0,
                    scope: 0,
                });
                self.salu("S_AND_NOT1_B32", O::Exec, vec![iter_save, eq_va]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: l_wf });
                self.mi.push(MI::LoopEnd);
                self.salu("S_MOV_B32", O::Exec, vec![O::R(wf_save, 0)]);

                let raw_opq_s = O::R(self.vreg(Class::S, 1), 0);
                let tmp_f = O::R(self.vreg(Class::V, 1), 0);
                let inst_fo = O::R(self.vreg(Class::S, 1), 0);
                let inst_fno = O::R(self.vreg(Class::S, 1), 0);
                let eff_opq = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_CMP_NE_U32", raw_opq_s, vec![O::R(aabb_raw_opq, 0), O::Imm(0)], 0);
                self.valu("V_AND_B32", tmp_f, vec![O::R(rq.cur_inst_flags, 0), O::Imm(INST_FLAG_FORCE_OPAQUE)], 0);
                self.valu("V_CMP_NE_U32", inst_fo, vec![tmp_f, O::Imm(0)], 0);
                self.valu("V_AND_B32", tmp_f, vec![O::R(rq.cur_inst_flags, 0), O::Imm(INST_FLAG_FORCE_NO_OPAQUE)], 0);
                self.valu("V_CMP_NE_U32", inst_fno, vec![tmp_f, O::Imm(0)], 0);
                self.salu("S_OR_B32", eff_opq, vec![raw_opq_s, inst_fo]);
                self.salu("S_AND_NOT1_B32", eff_opq, vec![eff_opq, inst_fno]);
                self.salu("S_OR_B32", eff_opq, vec![eff_opq, force_opq]);
                self.salu("S_AND_NOT1_B32", eff_opq, vec![eff_opq, no_opq]);
                if let Some(co) = rq.cand_opaque {
                    self.valu("V_CNDMASK_B32", O::R(co, 0), vec![O::Imm(0), O::Imm(1), eff_opq], 0);
                }

                let c_o = O::R(self.vreg(Class::S, 1), 0);
                let c_no = O::R(self.vreg(Class::S, 1), 0);
                let culled_aabb = O::R(self.vreg(Class::S, 1), 0);
                let keep_aabb_hit = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_AND_B32", c_o, vec![cull_opq, eff_opq]);
                self.salu("S_AND_NOT1_B32", c_no, vec![cull_no_opq, eff_opq]);
                self.salu("S_OR_B32", culled_aabb, vec![c_o, c_no]);
                self.salu("S_AND_NOT1_B32", keep_aabb_hit, vec![O::Exec, culled_aabb]);
                let save_cull_aabb = O::R(self.vreg(Class::S, 1), 0);
                let l_skip_culled_aabb = self.label();
                self.salu("S_AND_SAVEEXEC_B32", save_cull_aabb, vec![keep_aabb_hit]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_skip_culled_aabb });
                if let Some(ct) = rq.cand_type {
                    self.copy_vr(ct, O::Imm(2));
                }

                if let (Some(d), Some(s)) = (rq.cand_inst_id, rq.cur_inst_id) {
                    self.copy_vr(d, O::R(s, 0));
                }
                if let (Some(d), Some(s)) = (rq.cand_inst_custom, rq.cur_inst_custom) {
                    self.copy_vr(d, O::R(s, 0));
                }
                if let (Some(d), Some(s)) = (rq.cand_sbt_off, rq.cur_sbt_off) {
                    self.copy_vr(d, O::R(s, 0));
                }
                if let (Some(d), Some(s)) = (rq.cand_inst_off, rq.cur_inst_off) {
                    self.copy_vr(d, O::R(s, 0));
                }
                if let Some(d) = rq.cand_obj_orig {
                    for k in 0..3 { self.copy_vr(d[k], rq.cur_orig[k].o()); }
                }
                if let Some(d) = rq.cand_obj_dir {
                    for k in 0..3 { self.copy_vr(d[k], rq.cur_dir[k].o()); }
                }
                self.salu("S_OR_B32", O::R(proceed_mask, 0), vec![O::R(proceed_mask, 0), O::Exec]);
                self.mi.push(MI::Label(l_skip_culled_aabb));
                self.salu("S_MOV_B32", O::Exec, vec![save_cull_aabb]);
            }
            self.mi.push(MI::Label(l_skip_aabb_cand));
            self.salu("S_MOV_B32", O::Exec, vec![save_keep_aabb]);
            // Advance BVH traversal stack even on lanes that skipped procedural AABBs.
            self.pop_bvh_stack(&rq, rq.node_ptr);
        }
        if fast_tr {
            self.salu("S_MOV_B32", O::Exec, vec![save_proc]);
            // Drop lanes that yielded a procedural candidate for this Proceed() call.
            self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(proceed_mask, 0)]);
            self.mi.push(MI::Label(l_after_proc));
        } else {
            self.mi.push(MI::Label(l_after_proc));
            self.salu("S_MOV_B32", O::Exec, vec![save_proc]);
            // Drop lanes that yielded a procedural candidate for this Proceed() call.
            self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(proceed_mask, 0)]);
        }

        // 5) Case BVH8 Box / Triangle (node_type <= 5): IMAGE_BVH8_INTERSECT_RAY!
        if self.rt_wave24_opt {
            self.salu("S_AND_SAVEEXEC_B32", save_bvh, vec![is_bvh]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_bvh });
            self.mi.push(MI::Label(l_bvh_body));
        } else {
            self.valu("V_CMP_LE_U32", is_bvh, vec![node_type, O::Imm(5)], 0);
            self.salu("S_AND_SAVEEXEC_B32", save_bvh, vec![is_bvh]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_bvh });
        }
        {
            let vaddr = if let Some(bv) = rq.bvh_vaddr {
                bv
            } else {
                // Pack 11 contiguous VGPRs for GFX12 VADDR0..4 ([0, 2, 4, 7, 10]).
                let va = self.vreg(Class::V, 11);
                self.valu("V_MOV_B32", O::R(va, 0), vec![rq.cur_bvh_base.at(0)], 0);
                self.valu("V_MOV_B32", O::R(va, 1), vec![rq.cur_bvh_base.at(1)], 0);
                self.valu("V_MOV_B32", O::R(va, 2), vec![rq.t_max.o()], 0);
                self.valu("V_AND_B32", O::R(va, 3), vec![rq.cull_mask.o(), O::Imm(0xff)], 0);
                for k in 0..3 {
                    self.valu("V_MOV_B32", O::R(va, 4 + k as u8), vec![rq.cur_orig[k].o()], 0);
                    self.valu("V_MOV_B32", O::R(va, 7 + k as u8), vec![rq.cur_dir[k].o()], 0);
                }
                self.valu("V_MOV_B32", O::R(va, 10), vec![rq.node_ptr.o()], 0);
                va
            };
            let bvh_out = self.vreg(Class::V, 10);
            if !fast_tr {
                for c in 0..10u8 {
                    self.valu("V_MOV_B32", O::R(bvh_out, c), vec![O::Imm(0)], 0);
                }
            }

            self.mi.push(MI::Image {
                name: "IMAGE_BVH8_INTERSECT_RAY",
                vdst: Some(O::R(bvh_out, 0)),
                vaddr: O::R(vaddr, 0),
                rsrc: O::R(global_bvh_rsrc, 0),
                data: None,
                dim: 0,
                dmask: 0xf,
                th: 0,
                scope: 0,
                r128: true,
                addr_count: 11,
            });

            // Box node (node_type == 5): push bvh_out[7..=1], take bvh_out[0] or pop.
            let is_box = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_EQ_U32", is_box, vec![node_type, O::Imm(5)], 0);
            let save_box = O::R(self.vreg(Class::S, 1), 0);
            let l_after_box = self.label();
            if fast_tr {
                self.sopc("S_CMP_EQ_U32", [is_box, O::Imm(0)]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_box });
                self.salu("S_AND_SAVEEXEC_B32", save_box, vec![is_box]);
            } else {
                self.salu("S_AND_SAVEEXEC_B32", save_box, vec![is_box]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_box });
            }
            {
                if fast_tr {
                    // Any slot in `1..=7` is valid iff the bitwise AND of its lanes differs from INVALID_NODE (0xffff_ffff).
                    let and_12 = O::R(self.vreg(Class::V, 1), 0);
                    let and_lo = O::R(self.vreg(Class::V, 1), 0);
                    let and_45 = O::R(self.vreg(Class::V, 1), 0);
                    let and_67 = O::R(self.vreg(Class::V, 1), 0);
                    let and_hi = O::R(self.vreg(Class::V, 1), 0);
                    let and_all = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_AND_B32", and_12, vec![O::R(bvh_out, 1), O::R(bvh_out, 2)], 0);
                    self.valu("V_AND_B32", and_lo, vec![and_12, O::R(bvh_out, 3)], 0);
                    self.valu("V_AND_B32", and_45, vec![O::R(bvh_out, 4), O::R(bvh_out, 5)], 0);
                    self.valu("V_AND_B32", and_67, vec![O::R(bvh_out, 6), O::R(bvh_out, 7)], 0);
                    self.valu("V_AND_B32", and_hi, vec![and_45, and_67], 0);
                    self.valu("V_AND_B32", and_all, vec![and_lo, and_hi], 0);

                    let any_1_7 = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_NE_U32", any_1_7, vec![and_all, O::Imm(INVALID_NODE)], 0);
                    let l_after_push = self.label();
                    self.sopc("S_CMP_EQ_U32", [any_1_7, O::Imm(0)]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_push });
                    {
                        let save_p = O::R(self.vreg(Class::S, 1), 0);
                        self.salu("S_AND_SAVEEXEC_B32", save_p, vec![any_1_7]);

                        let any_hi = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_CMP_NE_U32", any_hi, vec![and_hi, O::Imm(INVALID_NODE)], 0);
                        let l_skip_hi = self.label();
                        self.sopc("S_CMP_EQ_U32", [any_hi, O::Imm(0)]);
                        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip_hi });
                        {
                            let save_hi = O::R(self.vreg(Class::S, 1), 0);
                            self.salu("S_AND_SAVEEXEC_B32", save_hi, vec![any_hi]);
                            if self.rt_wave24_opt {
                                let m7 = O::R(self.vreg(Class::S, 1), 0);
                                let m6 = O::R(self.vreg(Class::S, 1), 0);
                                let m5 = O::R(self.vreg(Class::S, 1), 0);
                                let m4 = O::R(self.vreg(Class::S, 1), 0);
                                self.valu("V_CMP_NE_U32", m7, vec![O::R(bvh_out, 7), O::Imm(INVALID_NODE)], 0);
                                self.valu("V_CMP_NE_U32", m6, vec![O::R(bvh_out, 6), O::Imm(INVALID_NODE)], 0);
                                self.valu("V_CMP_NE_U32", m5, vec![O::R(bvh_out, 5), O::Imm(INVALID_NODE)], 0);
                                self.valu("V_CMP_NE_U32", m4, vec![O::R(bvh_out, 4), O::Imm(INVALID_NODE)], 0);
                                for (idx, mask) in [(7u8, m7), (6, m6), (5, m5), (4, m4)] {
                                    self.push_bvh_stack_masked(&rq, O::R(bvh_out, idx), mask);
                                }
                            } else {
                                for idx in [7u8, 6, 5, 4] {
                                    self.push_bvh_stack_ex(&rq, O::R(bvh_out, idx), true);
                                }
                            }
                            self.salu("S_MOV_B32", O::Exec, vec![save_hi]);
                        }
                        self.mi.push(MI::Label(l_skip_hi));

                        let any_lo = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_CMP_NE_U32", any_lo, vec![and_lo, O::Imm(INVALID_NODE)], 0);
                        let l_skip_lo = self.label();
                        self.sopc("S_CMP_EQ_U32", [any_lo, O::Imm(0)]);
                        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip_lo });
                        {
                            let save_lo = O::R(self.vreg(Class::S, 1), 0);
                            self.salu("S_AND_SAVEEXEC_B32", save_lo, vec![any_lo]);
                            if self.rt_wave24_opt {
                                let m3 = O::R(self.vreg(Class::S, 1), 0);
                                let m2 = O::R(self.vreg(Class::S, 1), 0);
                                let m1 = O::R(self.vreg(Class::S, 1), 0);
                                self.valu("V_CMP_NE_U32", m3, vec![O::R(bvh_out, 3), O::Imm(INVALID_NODE)], 0);
                                self.valu("V_CMP_NE_U32", m2, vec![O::R(bvh_out, 2), O::Imm(INVALID_NODE)], 0);
                                self.valu("V_CMP_NE_U32", m1, vec![O::R(bvh_out, 1), O::Imm(INVALID_NODE)], 0);
                                for (idx, mask) in [(3u8, m3), (2, m2), (1, m1)] {
                                    self.push_bvh_stack_masked(&rq, O::R(bvh_out, idx), mask);
                                }
                            } else {
                                for idx in [3u8, 2, 1] {
                                    self.push_bvh_stack_ex(&rq, O::R(bvh_out, idx), true);
                                }
                            }
                            self.salu("S_MOV_B32", O::Exec, vec![save_lo]);
                        }
                        self.mi.push(MI::Label(l_skip_lo));

                        self.salu("S_MOV_B32", O::Exec, vec![save_p]);
                    }
                    self.mi.push(MI::Label(l_after_push));

                    let miss0 = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_EQ_U32", miss0, vec![O::R(bvh_out, 0), O::Imm(INVALID_NODE)], 0);
                    self.copy_slot(rq.node_ptr, O::R(bvh_out, 0));
                    let l_after_pop0 = self.label();
                    self.sopc("S_CMP_EQ_U32", [miss0, O::Imm(0)]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_pop0 });
                    {
                        let pop_save = O::R(self.vreg(Class::S, 1), 0);
                        self.salu("S_AND_SAVEEXEC_B32", pop_save, vec![miss0]);
                        self.pop_bvh_stack(&rq, rq.node_ptr);
                        self.salu("S_MOV_B32", O::Exec, vec![pop_save]);
                    }
                    self.mi.push(MI::Label(l_after_pop0));
                } else {
                    for idx in (1..=7u8).rev() {
                        self.push_bvh_stack_ex(&rq, O::R(bvh_out, idx), true);
                    }
                    let has0 = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_NE_U32", has0, vec![O::R(bvh_out, 0), O::Imm(INVALID_NODE)], 0);

                    let take0_save = O::R(self.vreg(Class::S, 1), 0);
                    let l_after_take0 = self.label();
                    self.salu("S_AND_SAVEEXEC_B32", take0_save, vec![has0]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_take0 });
                    self.copy_slot(rq.node_ptr, O::R(bvh_out, 0));
                    self.mi.push(MI::Label(l_after_take0));
                    self.salu("S_MOV_B32", O::Exec, vec![take0_save]);

                    let pop_mask = O::R(self.vreg(Class::S, 1), 0);
                    let pop_save = O::R(self.vreg(Class::S, 1), 0);
                    let l_after_pop0 = self.label();
                    self.salu("S_AND_NOT1_B32", pop_mask, vec![O::Exec, has0]);
                    self.salu("S_AND_SAVEEXEC_B32", pop_save, vec![pop_mask]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_pop0 });
                    self.pop_bvh_stack(&rq, rq.node_ptr);
                    self.mi.push(MI::Label(l_after_pop0));
                    self.salu("S_MOV_B32", O::Exec, vec![pop_save]);
                }
            }
            if fast_tr {
                self.salu("S_MOV_B32", O::Exec, vec![save_box]);
                self.mi.push(MI::Label(l_after_box));
            } else {
                self.mi.push(MI::Label(l_after_box));
                self.salu("S_MOV_B32", O::Exec, vec![save_box]);
            }

            // Triangle pair leaf (node_type <= 3): test BOTH Triangle 0 and Triangle 1.
            let l_after_tri = self.label();
            if self.rt_wave23_opt {
                self.sopc("S_CMP_EQ_U32", [is_box, O::Exec]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_tri });
            }
            let is_tri = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_LE_U32", is_tri, vec![node_type, O::Imm(3)], 0);
            let save_tri = O::R(self.vreg(Class::S, 1), 0);
            if fast_tr {
                self.sopc("S_CMP_EQ_U32", [is_tri, O::Imm(0)]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_tri });
                self.salu("S_AND_SAVEEXEC_B32", save_tri, vec![is_tri]);
            } else {
                self.salu("S_AND_SAVEEXEC_B32", save_tri, vec![is_tri]);
                self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_after_tri });
            }
            {
                let f_tmp_if = O::R(self.vreg(Class::V, 1), 0);
                let mut hoist_inst_flag = |bit: u32| -> O {
                    let s = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_AND_B32", f_tmp_if, vec![O::R(rq.cur_inst_flags, 0), O::Imm(bit)], 0);
                    self.valu("V_CMP_NE_U32", s, vec![f_tmp_if, O::Imm(0)], 0);
                    s
                };
                let inst_force_opq = hoist_inst_flag(INST_FLAG_FORCE_OPAQUE);
                let inst_force_no_opq = hoist_inst_flag(INST_FLAG_FORCE_NO_OPAQUE);
                let inst_cull_dis = hoist_inst_flag(INST_FLAG_CULL_DISABLE);
                let inst_flip_bit = O::R(self.vreg(Class::V, 1), 0);
                let inst_flip_tmp = O::R(self.vreg(Class::V, 1), 0);
                self.valu(
                    "V_LSHRREV_B32",
                    inst_flip_tmp,
                    vec![O::Imm(INST_FLAG_FLIP_FACING.trailing_zeros()), O::R(rq.cur_inst_flags, 0)],
                    0,
                );
                self.valu("V_AND_B32", inst_flip_bit, vec![inst_flip_tmp, O::Imm(1)], 0);

                // Shared triangle opacity + face + cull evaluation helper for fast_tr and fallback.
                let compute_tri_ff_and_masks = |me: &mut Self, d2_i: u8, d3_i: u8, base_mask: O| -> (O, O, O) {
                    let opq_hi = O::R(me.vreg(Class::V, 1), 0);
                    let geom_opq = O::R(me.vreg(Class::S, 1), 0);
                    let is_opq = O::R(me.vreg(Class::S, 1), 0);
                    me.valu("V_AND_B32", opq_hi, vec![O::R(bvh_out, d2_i), O::Imm(0x8000_0000)], 0);
                    me.valu("V_CMP_EQ_U32", geom_opq, vec![opq_hi, O::Imm(0)], 0);
                    me.salu("S_OR_B32", is_opq, vec![geom_opq, inst_force_opq]);
                    me.salu("S_AND_NOT1_B32", is_opq, vec![is_opq, inst_force_no_opq]);
                    me.salu("S_OR_B32", is_opq, vec![is_opq, force_opq]);
                    me.salu("S_AND_NOT1_B32", is_opq, vec![is_opq, no_opq]);

                    let d3_lo = O::R(me.vreg(Class::V, 1), 0);
                    let raw_ff = O::R(me.vreg(Class::V, 1), 0);
                    let ff_val = O::R(me.vreg(Class::V, 1), 0);
                    me.valu("V_AND_B32", d3_lo, vec![O::R(bvh_out, d3_i), O::Imm(1)], 0);
                    me.valu("V_XOR_B32", raw_ff, vec![d3_lo, O::Imm(1)], 0);
                    me.valu("V_XOR_B32", ff_val, vec![raw_ff, inst_flip_bit], 0);

                    let is_front = O::R(me.vreg(Class::S, 1), 0);
                    me.valu("V_CMP_NE_U32", is_front, vec![ff_val, O::Imm(0)], 0);
                    let cf = O::R(me.vreg(Class::S, 1), 0);
                    let cb = O::R(me.vreg(Class::S, 1), 0);
                    let cull_face = O::R(me.vreg(Class::S, 1), 0);
                    me.salu("S_AND_B32", cf, vec![cull_front, is_front]);
                    me.salu("S_AND_NOT1_B32", cb, vec![cull_back, is_front]);
                    me.salu("S_OR_B32", cull_face, vec![cf, cb]);
                    me.salu("S_AND_NOT1_B32", cull_face, vec![cull_face, inst_cull_dis]);

                    let co = O::R(me.vreg(Class::S, 1), 0);
                    let cno = O::R(me.vreg(Class::S, 1), 0);
                    let culled = O::R(me.vreg(Class::S, 1), 0);
                    me.salu("S_AND_B32", co, vec![cull_opq, is_opq]);
                    me.salu("S_AND_NOT1_B32", cno, vec![cull_no_opq, is_opq]);
                    me.salu("S_OR_B32", culled, vec![co, cno]);
                    me.salu("S_OR_B32", culled, vec![culled, cull_face]);

                    let keep_hit = O::R(me.vreg(Class::S, 1), 0);
                    let commit_mask = O::R(me.vreg(Class::S, 1), 0);
                    let cand_mask = O::R(me.vreg(Class::S, 1), 0);
                    me.salu("S_AND_NOT1_B32", keep_hit, vec![base_mask, culled]);
                    me.salu("S_AND_B32", commit_mask, vec![keep_hit, is_opq]);
                    me.salu("S_AND_NOT1_B32", cand_mask, vec![keep_hit, is_opq]);
                    (ff_val, commit_mask, cand_mask)
                };

                let skip_tri_v = O::R(self.vreg(Class::V, 1), 0);
                let keep_tri = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_AND_B32", skip_tri_v, vec![O::R(rq.flags, 0), O::Imm(RAY_FLAG_SKIP_TRIANGLES)], 0);
                self.valu("V_CMP_EQ_U32", keep_tri, vec![skip_tri_v, O::Imm(0)], 0);

                let any_commit = O::R(self.vreg(Class::S, 1), 0);
                let any_cand = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_MOV_B32", any_commit, vec![O::Imm(0)]);
                self.salu("S_MOV_B32", any_cand, vec![O::Imm(0)]);

                let need_uv = rq.comm_u.is_some()
                    || rq.comm_v.is_some()
                    || rq.cand_u.is_some()
                    || rq.cand_v.is_some();
                let need_ff = rq.comm_front_face.is_some() || rq.cand_front_face.is_some();
                let need_prim = rq.comm_prim_id.is_some() || rq.cand_prim_id.is_some();
                let need_geom = rq.comm_geom_id.is_some() || rq.cand_geom_id.is_some();
                let need_cand_copy = rq.cand_type.is_some()
                    || rq.cand_u.is_some()
                    || rq.cand_v.is_some()
                    || rq.cand_prim_id.is_some()
                    || rq.cand_geom_id.is_some()
                    || rq.cand_inst_id.is_some()
                    || rq.cand_inst_custom.is_some()
                    || rq.cand_sbt_off.is_some()
                    || rq.cand_inst_off.is_some()
                    || rq.cand_obj_orig.is_some()
                    || rq.cand_obj_dir.is_some()
                    || rq.cand_front_face.is_some();

                let update_v = |me: &mut Self, dst: VR, val: O, m: O| {
                    me.valu("V_CNDMASK_B32", O::R(dst, 0), vec![O::R(dst, 0), val, m], 0);
                };

                if fast_tr {
                    for &(t_i, d1_i, d2_i, d3_i, g_i) in &[(0u8, 1u8, 2u8, 3u8, 8u8), (4u8, 5u8, 6u8, 7u8, 9u8)] {
                        let hit_t = O::R(bvh_out, t_i);
                        let c_min = O::R(self.vreg(Class::S, 1), 0);
                        let c_max = O::R(self.vreg(Class::S, 1), 0);
                        let valid = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_CMP_GE_F32", c_min, vec![hit_t, O::R(rq.t_min, 0)], 0);
                        self.valu("V_CMP_LT_F32", c_max, vec![hit_t, rq.t_max.o()], 0);
                        self.salu("S_AND_B32", valid, vec![c_min, c_max]);
                        self.salu("S_AND_B32", valid, vec![valid, keep_tri]);

                        let save_valid = O::R(self.vreg(Class::S, 1), 0);
                        let l_next_tri = self.label();
                        self.sopc("S_CMP_EQ_U32", [valid, O::Imm(0)]);
                        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_next_tri });
                        self.salu("S_AND_SAVEEXEC_B32", save_valid, vec![valid]);
                        {
                            let (hit_u, hit_v) = if need_uv {
                                let hu = O::R(self.vreg(Class::V, 1), 0);
                                let hv = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_AND_B32", hu, vec![O::R(bvh_out, d1_i), O::Imm(0x7fff_ffff)], 0);
                                self.valu("V_AND_B32", hv, vec![O::R(bvh_out, d2_i), O::Imm(0x7fff_ffff)], 0);
                                (Some(hu), Some(hv))
                            } else {
                                (None, None)
                            };

                            let (ff_raw, commit_mask, cand_mask) =
                                compute_tri_ff_and_masks(self, d2_i, d3_i, O::Exec);
                            let ff_val = need_ff.then_some(ff_raw);
                            let prim_id = if need_prim {
                                let p = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHRREV_B32", p, vec![O::Imm(1), O::R(bvh_out, d3_i)], 0);
                                Some(p)
                            } else {
                                None
                            };
                            let geom_id = if need_geom {
                                let g = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHRREV_B32", g, vec![O::Imm(2), O::R(bvh_out, g_i)], 0);
                                Some(g)
                            } else {
                                None
                            };

                            let save_comm = O::R(self.vreg(Class::S, 1), 0);
                            let l_after_comm = self.label();
                            self.sopc("S_CMP_EQ_U32", [commit_mask, O::Imm(0)]);
                            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_comm });
                            self.salu("S_AND_SAVEEXEC_B32", save_comm, vec![commit_mask]);
                            if let Some(v) = rq.comm_type { self.copy_vr(v, O::Imm(1)); }
                            if let Some(v) = rq.comm_t { self.copy_vr(v, hit_t); }
                            if let (Some(v), Some(hu)) = (rq.comm_u, hit_u) { self.copy_vr(v, hu); }
                            if let (Some(v), Some(hv)) = (rq.comm_v, hit_v) { self.copy_vr(v, hv); }
                            if let (Some(v), Some(p)) = (rq.comm_prim_id, prim_id) { self.copy_vr(v, p); }
                            if let (Some(v), Some(g)) = (rq.comm_geom_id, geom_id) { self.copy_vr(v, g); }
                            if let (Some(v), Some(s)) = (rq.comm_inst_id, rq.cur_inst_id) { self.copy_vr(v, O::R(s, 0)); }
                            if let (Some(v), Some(s)) = (rq.comm_inst_custom, rq.cur_inst_custom) { self.copy_vr(v, O::R(s, 0)); }
                            if let (Some(v), Some(s)) = (rq.comm_sbt_off, rq.cur_sbt_off) { self.copy_vr(v, O::R(s, 0)); }
                            if let (Some(v), Some(s)) = (rq.comm_inst_off, rq.cur_inst_off) { self.copy_vr(v, O::R(s, 0)); }
                            if let Some(v) = rq.comm_obj_orig {
                                for k in 0..3 { self.copy_vr(v[k], rq.cur_orig[k].o()); }
                            }
                            if let Some(v) = rq.comm_obj_dir {
                                for k in 0..3 { self.copy_vr(v[k], rq.cur_dir[k].o()); }
                            }
                            if let (Some(v), Some(ff)) = (rq.comm_front_face, ff_val) { self.copy_vr(v, ff); }
                            self.copy_slot(rq.t_max, hit_t);
                            self.salu("S_MOV_B32", O::Exec, vec![save_comm]);
                            self.mi.push(MI::Label(l_after_comm));

                            if need_cand_copy {
                                let save_cand = O::R(self.vreg(Class::S, 1), 0);
                                let l_after_cand = self.label();
                                self.sopc("S_CMP_EQ_U32", [cand_mask, O::Imm(0)]);
                                self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_after_cand });
                                self.salu("S_AND_SAVEEXEC_B32", save_cand, vec![cand_mask]);
                                if let Some(v) = rq.cand_type { self.copy_vr(v, O::Imm(1)); }
                                self.copy_vr(rq.cand_t, hit_t);
                                if let (Some(v), Some(hu)) = (rq.cand_u, hit_u) { self.copy_vr(v, hu); }
                                if let (Some(v), Some(hv)) = (rq.cand_v, hit_v) { self.copy_vr(v, hv); }
                                if let (Some(v), Some(p)) = (rq.cand_prim_id, prim_id) { self.copy_vr(v, p); }
                                if let (Some(v), Some(g)) = (rq.cand_geom_id, geom_id) { self.copy_vr(v, g); }
                                if let (Some(v), Some(s)) = (rq.cand_inst_id, rq.cur_inst_id) { self.copy_vr(v, O::R(s, 0)); }
                                if let (Some(v), Some(s)) = (rq.cand_inst_custom, rq.cur_inst_custom) { self.copy_vr(v, O::R(s, 0)); }
                                if let (Some(v), Some(s)) = (rq.cand_sbt_off, rq.cur_sbt_off) { self.copy_vr(v, O::R(s, 0)); }
                                if let (Some(v), Some(s)) = (rq.cand_inst_off, rq.cur_inst_off) { self.copy_vr(v, O::R(s, 0)); }
                                if let Some(v) = rq.cand_obj_orig {
                                    for k in 0..3 { self.copy_vr(v[k], rq.cur_orig[k].o()); }
                                }
                                if let Some(v) = rq.cand_obj_dir {
                                    for k in 0..3 { self.copy_vr(v[k], rq.cur_dir[k].o()); }
                                }
                                if let (Some(v), Some(ff)) = (rq.cand_front_face, ff_val) { self.copy_vr(v, ff); }
                                self.salu("S_MOV_B32", O::Exec, vec![save_cand]);
                                self.mi.push(MI::Label(l_after_cand));
                            } else {
                                self.valu("V_CNDMASK_B32", O::R(rq.cand_t, 0), vec![O::R(rq.cand_t, 0), hit_t, cand_mask], 0);
                            }

                            self.salu("S_OR_B32", any_commit, vec![any_commit, commit_mask]);
                            self.salu("S_OR_B32", any_cand, vec![any_cand, cand_mask]);
                        }
                        self.salu("S_MOV_B32", O::Exec, vec![save_valid]);
                        self.mi.push(MI::Label(l_next_tri));
                    }

                    // Pop next node for surviving triangle lanes; terminate early if TerminateOnFirstHit.
                    self.pop_bvh_stack(&rq, rq.node_ptr);
                    let term_hit = O::R(self.vreg(Class::S, 1), 0);
                    self.salu("S_AND_B32", term_hit, vec![any_commit, term_flag]);
                    let l_skip_term = self.label();
                    self.sopc("S_CMP_EQ_U32", [term_hit, O::Imm(0)]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip_term });
                    let save_term = O::R(self.vreg(Class::S, 1), 0);
                    self.salu("S_AND_SAVEEXEC_B32", save_term, vec![term_hit]);
                    self.copy_slot(rq.node_ptr, O::Imm(INVALID_NODE));
                    self.copy_vr(rq.in_blas, O::Imm(0));
                    self.salu("S_MOV_B32", O::Exec, vec![save_term]);
                    self.mi.push(MI::Label(l_skip_term));

                    let l_skip_cand_check = self.label();
                    self.sopc("S_CMP_EQ_U32", [any_cand, O::Imm(0)]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip_cand_check });
                    let cand_closer = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_LT_F32", cand_closer, vec![O::R(rq.cand_t, 0), rq.t_max.o()], 0);
                    self.salu("S_AND_B32", any_cand, vec![any_cand, cand_closer]);
                    self.salu("S_AND_B32", any_cand, vec![any_cand, O::Exec]);
                    self.salu("S_OR_B32", O::R(proceed_mask, 0), vec![O::R(proceed_mask, 0), any_cand]);
                    self.mi.push(MI::Label(l_skip_cand_check));
                } else {
                    for &(t_i, d1_i, d2_i, d3_i, g_i) in &[(0u8, 1u8, 2u8, 3u8, 8u8), (4u8, 5u8, 6u8, 7u8, 9u8)] {
                        let hit_t = O::R(bvh_out, t_i);
                        let c_min = O::R(self.vreg(Class::S, 1), 0);
                        let c_max = O::R(self.vreg(Class::S, 1), 0);
                        let valid = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_CMP_GE_F32", c_min, vec![hit_t, O::R(rq.t_min, 0)], 0);
                        self.valu("V_CMP_LT_F32", c_max, vec![hit_t, rq.t_max.o()], 0);
                        self.salu("S_AND_B32", valid, vec![c_min, c_max]);
                        self.salu("S_AND_B32", valid, vec![valid, keep_tri]);

                        let hit_u = O::R(self.vreg(Class::V, 1), 0);
                        let hit_v = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_AND_B32", hit_u, vec![O::R(bvh_out, d1_i), O::Imm(0x7fff_ffff)], 0);
                        self.valu("V_AND_B32", hit_v, vec![O::R(bvh_out, d2_i), O::Imm(0x7fff_ffff)], 0);

                        let (ff_val, commit_mask, cand_mask) =
                            compute_tri_ff_and_masks(self, d2_i, d3_i, valid);

                        let prim_id = O::R(self.vreg(Class::V, 1), 0);
                        let geom_id = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_LSHRREV_B32", prim_id, vec![O::Imm(1), O::R(bvh_out, d3_i)], 0);
                        self.valu("V_LSHRREV_B32", geom_id, vec![O::Imm(2), O::R(bvh_out, g_i)], 0);

                        update_v(self, rq.comm_type.expect("all fields"), O::Imm(1), commit_mask);
                        update_v(self, rq.comm_t.expect("all fields"), hit_t, commit_mask);
                        update_v(self, rq.comm_u.expect("all fields"), hit_u, commit_mask);
                        update_v(self, rq.comm_v.expect("all fields"), hit_v, commit_mask);
                        update_v(self, rq.comm_prim_id.expect("all fields"), prim_id, commit_mask);
                        update_v(self, rq.comm_geom_id.expect("all fields"), geom_id, commit_mask);
                        update_v(self, rq.comm_inst_id.expect("all fields"), O::R(rq.cur_inst_id.expect("all fields"), 0), commit_mask);
                        update_v(self, rq.comm_inst_custom.expect("all fields"), O::R(rq.cur_inst_custom.expect("all fields"), 0), commit_mask);
                        update_v(self, rq.comm_sbt_off.expect("all fields"), O::R(rq.cur_sbt_off.expect("all fields"), 0), commit_mask);
                        update_v(self, rq.comm_inst_off.expect("all fields"), O::R(rq.cur_inst_off.expect("all fields"), 0), commit_mask);
                        for k in 0..3 {
                            update_v(self, rq.comm_obj_orig.expect("all fields")[k], rq.cur_orig[k].o(), commit_mask);
                            update_v(self, rq.comm_obj_dir.expect("all fields")[k], rq.cur_dir[k].o(), commit_mask);
                        }
                        update_v(self, rq.comm_front_face.expect("all fields"), ff_val, commit_mask);
                        self.valu("V_CNDMASK_B32", rq.t_max.o(), vec![rq.t_max.o(), hit_t, commit_mask], 0);

                        update_v(self, rq.cand_type.expect("all fields"), O::Imm(1), cand_mask);
                        update_v(self, rq.cand_t, hit_t, cand_mask);
                        update_v(self, rq.cand_u.expect("all fields"), hit_u, cand_mask);
                        update_v(self, rq.cand_v.expect("all fields"), hit_v, cand_mask);
                        update_v(self, rq.cand_prim_id.expect("all fields"), prim_id, cand_mask);
                        update_v(self, rq.cand_geom_id.expect("all fields"), geom_id, cand_mask);
                        update_v(self, rq.cand_inst_id.expect("all fields"), O::R(rq.cur_inst_id.expect("all fields"), 0), cand_mask);
                        update_v(self, rq.cand_inst_custom.expect("all fields"), O::R(rq.cur_inst_custom.expect("all fields"), 0), cand_mask);
                        update_v(self, rq.cand_sbt_off.expect("all fields"), O::R(rq.cur_sbt_off.expect("all fields"), 0), cand_mask);
                        update_v(self, rq.cand_inst_off.expect("all fields"), O::R(rq.cur_inst_off.expect("all fields"), 0), cand_mask);
                        for k in 0..3 {
                            update_v(self, rq.cand_obj_orig.expect("all fields")[k], rq.cur_orig[k].o(), cand_mask);
                            update_v(self, rq.cand_obj_dir.expect("all fields")[k], rq.cur_dir[k].o(), cand_mask);
                        }
                        update_v(self, rq.cand_front_face.expect("all fields"), ff_val, cand_mask);

                        self.salu("S_OR_B32", any_commit, vec![any_commit, commit_mask]);
                        self.salu("S_OR_B32", any_cand, vec![any_cand, cand_mask]);
                    }

                    // Pop next node for surviving triangle lanes; terminate early if TerminateOnFirstHit.
                    self.pop_bvh_stack(&rq, rq.node_ptr);
                    let term_hit = O::R(self.vreg(Class::S, 1), 0);
                    self.salu("S_AND_B32", term_hit, vec![any_commit, term_flag]);
                    self.valu("V_CNDMASK_B32", rq.node_ptr.o(), vec![rq.node_ptr.o(), O::Imm(INVALID_NODE), term_hit], 0);
                    update_v(self, rq.in_blas, O::Imm(0), term_hit);

                    // Lanes that produced a surviving non-opaque candidate break out of Proceed() with true!
                    let cand_closer = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_LT_F32", cand_closer, vec![O::R(rq.cand_t, 0), rq.t_max.o()], 0);
                    self.salu("S_AND_B32", any_cand, vec![any_cand, cand_closer]);
                    self.salu("S_AND_B32", any_cand, vec![any_cand, O::Exec]);
                    self.salu("S_OR_B32", O::R(proceed_mask, 0), vec![O::R(proceed_mask, 0), any_cand]);
                }
            }
            if fast_tr {
                self.salu("S_MOV_B32", O::Exec, vec![save_tri]);
                self.mi.push(MI::Label(l_after_tri));
            } else {
                self.mi.push(MI::Label(l_after_tri));
                self.salu("S_MOV_B32", O::Exec, vec![save_tri]);
            }
        }
        self.mi.push(MI::Label(l_after_bvh));
        self.salu("S_MOV_B32", O::Exec, vec![save_bvh]);

        // Remove lanes that yielded a candidate from the outer loop; continue remaining lanes.
        self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(proceed_mask, 0)]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: l_top });
        self.mi.push(MI::LoopEnd);

        self.mi.push(MI::Label(l_done));
        self.salu("S_MOV_B32", O::Exec, vec![O::R(outer_exec, 0)]);
        Ok(())
    }
}

/// Closest-hit / Any-hit / Intersection shader triple forming one SBT hit group.
#[derive(Debug, Clone)]
pub struct RtHitGroup<'a> {
    /// Optional closest-hit stage function (`Stage::ClosestHit`).
    pub closest_hit: Option<&'a Function>,
    /// Optional any-hit stage function (`Stage::AnyHit`).
    pub any_hit: Option<&'a Function>,
    /// Optional procedural intersection stage function (`Stage::Intersection`).
    pub intersection: Option<&'a Function>,
}

/// Shader Binding Table (SBT) layout configuration for [`compile_rt_uber_kernel`].
#[derive(Debug, Clone, Default)]
pub struct RtSbtConfig {
    /// Optional SBT buffer `(set, binding)` storing `u32` shader-group indices
    /// at the configured offsets/strides. When `None`, ray `miss_index`, hit record
    /// `(ray_sbt_offset + instance_sbt_offset + geom_index * sbt_stride)`, and callable
    /// `sbt_index` select directly from `miss`, `hit_groups`, and `callables`.
    pub sbt_buffer: Option<(u32, u32)>,
    /// Byte offset to the start of the miss table in `sbt_buffer`.
    pub miss_offset: u32,
    /// Byte stride between miss shader records in `sbt_buffer`.
    pub miss_stride: u32,
    /// Byte offset to the start of the hit-group table in `sbt_buffer`.
    pub hit_offset: u32,
    /// Byte stride between hit-group records in `sbt_buffer`.
    pub hit_stride: u32,
    /// Byte offset to the start of the callable table in `sbt_buffer`.
    pub callable_offset: u32,
    /// Byte stride between callable records in `sbt_buffer`.
    pub callable_stride: u32,
    /// Byte size of the leading opaque shader group handle inside each SBT
    /// record (`0` in synthetic unit tests; `32` for Vulkan SBT buffers).
    pub handle_size: u32,
    /// Pipeline-level `VkPipelineCreateFlags` mapped to SPIR-V ray flags
    /// (`RAY_FLAG_SKIP_TRIANGLES` = `0x100`, `RAY_FLAG_SKIP_AABBS` = `0x200`),
    /// ORed into every `TraceRay` `ray_flags` in the pipeline.
    pub pipeline_ray_flags: u32,
    /// Optional `VkRayTracingPipelineCreateInfoKHR::maxPipelineRayRecursionDepth`.
    /// When `Some(max_d)` and static inline depth reaches `max_d`, further `TraceRay`
    /// sites inside `chit`/`miss` act as static leaf cutoffs rather than failing.
    pub max_ray_recursion_depth: Option<u32>,
}

/// Complete ray-tracing pipeline inputs for [`compile_rt_uber_kernel`].
#[derive(Debug, Clone)]
pub struct RtPipelineDesc<'a> {
    /// Ray generation shader (`Stage::RayGeneration`).
    pub raygen: &'a Function,
    /// Miss shaders (`Stage::Miss`), indexed by SBT miss record.
    pub miss: &'a [&'a Function],
    /// Hit shader groups (`Stage::ClosestHit` + optional `AnyHit` / `Intersection`).
    pub hit_groups: &'a [RtHitGroup<'a>],
    /// Optional callable shaders (`Stage::Callable`).
    pub callables: &'a [&'a Function],
    /// SBT layout and optional runtime buffer lookup.
    pub sbt: RtSbtConfig,
}

struct RtEnv {
    ray_flags: ValueId,
    cull_mask: ValueId,
    sbt_offset: ValueId,
    sbt_stride: ValueId,
    origin: ValueId,
    t_min: ValueId,
    direction: ValueId,
    t_max: ValueId,
    rq: Option<u32>,
    hit_attr_private: Option<u32>,
    sbt_record_offset: Option<ValueId>,
    ignore_flag: Option<u32>,
    term_flag: Option<u32>,
    report_flag: Option<u32>,
    is_candidate: bool,
    override_ray_tmax: Option<ValueId>,
    override_hit_kind: Option<ValueId>,
    committed_hit_kind: Option<u32>,
    hit_group_any_hit: Option<usize>,
    payload_priv: Option<u32>,
}

struct LinkState<'p, 'r> {
    out: Function,
    pipeline: &'p RtPipelineDesc<'p>,
    sbt_buf: Option<(u32, u32)>,
    sbt_buffer_bytes: Option<u32>,
    depth: usize,
    active_callables: Vec<usize>,
    next_rq: u32,
    consts: HashMap<ValueId, u32>,
    _marker: std::marker::PhantomData<&'r ()>,
}

fn max_sbt_index(offset: u32, stride: u32, buf_bytes: Option<u32>, elem_bytes: u32) -> Option<u32> {
    let limit = match buf_bytes {
        Some(b) => b.min(i32::MAX as u32),
        None => i32::MAX as u32,
    };
    let last_valid_base = limit.checked_sub(elem_bytes)?;
    let avail = last_valid_base.checked_sub(offset)?;
    if stride == 0 {
        Some(u32::MAX)
    } else {
        Some(avail / stride)
    }
}

impl<'p, 'r> LinkState<'p, 'r> {
    fn emit(&mut self, r: &mut Region, ty: Ty, op: Op) -> ValueId {
        let id = self.out.new_value(ty);
        if let Op::Const(bits) = op {
            self.consts.insert(id, bits);
        }
        r.push(Node::Inst(Inst { result: Some(id), op }));
        id
    }

    fn emit_void(&mut self, r: &mut Region, op: Op) {
        r.push(Node::Inst(Inst { result: None, op }));
    }

    fn alloc_rq(&mut self) -> u32 {
        let q = self.next_rq;
        self.next_rq += 1;
        q
    }

    fn zero_of_ty(&mut self, out: &mut Region, ty: Ty) -> ValueId {
        match ty {
            Ty::V(s, n) => {
                let op = if s == Scalar::I64 { Op::ConstI64(0) } else { Op::Const(0) };
                let z = self.emit(out, Ty::S(s), op);
                self.emit(out, ty, Op::Construct(vec![z; n as usize]))
            }
            Ty::S(Scalar::I64) => self.emit(out, ty, Op::ConstI64(0)),
            _ => self.emit(out, ty, Op::Const(0)),
        }
    }

    fn checked_u32_mul(&mut self, out: &mut Region, a: ValueId, b: ValueId) -> (ValueId, ValueId) {
        let prod = self.emit(out, Ty::I32, Op::Bin(BinOp::IMul, a, b));
        let z = self.emit(out, Ty::I32, Op::Const(0));
        let one = self.emit(out, Ty::I32, Op::Const(1));
        let b_zero = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, b, z));
        let b_nz = self.emit(out, Ty::I32, Op::Select(b_zero, one, b));
        let div = self.emit(out, Ty::I32, Op::Bin(BinOp::UDiv, prod, b_nz));
        let div_ok = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, div, a));
        let ok = self.emit(out, Ty::BOOL, Op::Bin(BinOp::Or, b_zero, div_ok));
        (prod, ok)
    }

    fn checked_u32_add(&mut self, out: &mut Region, a: ValueId, b: ValueId) -> (ValueId, ValueId) {
        let sum = self.emit(out, Ty::I32, Op::Bin(BinOp::IAdd, a, b));
        let wrapped = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::ULt, sum, a));
        let ok = self.emit(out, Ty::BOOL, Op::Un(UnOp::Not, wrapped));
        (sum, ok)
    }

    fn compute_sbt_record_lookup(
        &mut self,
        out: &mut Region,
        idx: ValueId,
        offset: u32,
        stride: u32,
        table_len: usize,
    ) -> (ValueId, Option<ValueId>, ValueId) {
        let Some(sbt_buf) = self.sbt_buf else {
            let n_c = self.emit(out, Ty::I32, Op::Const(table_len as u32));
            let ok = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::ULt, idx, n_c));
            return (idx, None, ok);
        };
        let Some(max_idx) = max_sbt_index(offset, stride, self.sbt_buffer_bytes, 4) else {
            let z = self.emit(out, Ty::I32, Op::Const(0));
            let f = self.emit(out, Ty::BOOL, Op::Const(0));
            return (z, Some(z), f);
        };
        let max_c = self.emit(out, Ty::I32, Op::Const(max_idx));
        let in_buf = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::ULe, idx, max_c));
        let st = self.emit(out, Ty::I32, Op::Const(stride));
        let mul = self.emit(out, Ty::I32, Op::Bin(BinOp::IMul, idx, st));
        let base = self.emit(out, Ty::I32, Op::Const(offset));
        let rec_off = self.emit(out, Ty::I32, Op::Bin(BinOp::IAdd, base, mul));

        let mut then = vec![];
        let loaded = self.emit(
            &mut then,
            Ty::I32,
            Op::Load(Space::Buffer { set: sbt_buf.0, binding: sbt_buf.1 }, rec_off),
        );
        self.emit_void(&mut then, Op::Yield(vec![loaded]));

        let mut els = vec![];
        let invalid = self.emit(&mut els, Ty::I32, Op::Const(u32::MAX));
        self.emit_void(&mut els, Op::Yield(vec![invalid]));

        let shader_id = self.out.new_value(Ty::I32);
        out.push(Node::If {
            cond: in_buf,
            then,
            els,
            results: vec![shader_id],
        });
        let n_c = self.emit(out, Ty::I32, Op::Const(table_len as u32));
        let id_ok = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::ULt, shader_id, n_c));
        let valid = self.emit(out, Ty::BOOL, Op::Bin(BinOp::And, in_buf, id_ok));
        (shader_id, Some(rec_off), valid)
    }

    fn build_stage_rt_maps(
        &mut self,
        src: &Function,
        incoming_payload: Option<u32>,
        incoming_callable: Option<u32>,
    ) -> Result<(HashMap<u32, u32>, HashMap<u32, u32>), Error> {
        let mut payload_slots = vec![];
        let mut outgoing_payloads = vec![];
        let mut callable_slots = vec![];
        let mut outgoing_callables = vec![];
        collect_rt_slots_detailed(
            &src.body,
            &mut payload_slots,
            &mut outgoing_payloads,
            &mut callable_slots,
            &mut outgoing_callables,
        );
        let mut payload_map = HashMap::new();
        let mut callable_map = HashMap::new();
        if src.has_explicit_rt_storage_classes {
            for s in payload_slots {
                if Some(s) == src.incoming_ray_payload {
                    if let Some(inc) = incoming_payload {
                        payload_map.insert(s, inc);
                        continue;
                    }
                }
                payload_map.insert(s, self.alloc_private(64));
            }
            for c in callable_slots {
                if Some(c) == src.incoming_callable_data {
                    if let Some(inc) = incoming_callable {
                        callable_map.insert(c, inc);
                        continue;
                    }
                }
                callable_map.insert(c, self.alloc_private(64));
            }
            return Ok((payload_map, callable_map));
        }

        let mut used_incoming_payload = false;
        for s in payload_slots {
            if outgoing_payloads.contains(&s) {
                payload_map.insert(s, self.alloc_private(64));
            } else if let Some(inc) = incoming_payload {
                if used_incoming_payload {
                    return Err(Error::Unsupported(
                        "multiple incoming RayPayload slots in one RT stage".into(),
                    ));
                }
                used_incoming_payload = true;
                payload_map.insert(s, inc);
            } else {
                payload_map.insert(s, self.alloc_private(64));
            }
        }
        let mut used_incoming_callable = false;
        for c in callable_slots {
            if outgoing_callables.contains(&c) {
                callable_map.insert(c, self.alloc_private(64));
            } else if let Some(inc) = incoming_callable {
                if used_incoming_callable {
                    return Err(Error::Unsupported(
                        "multiple incoming CallableData slots in one RT stage".into(),
                    ));
                }
                used_incoming_callable = true;
                callable_map.insert(c, inc);
            } else {
                callable_map.insert(c, self.alloc_private(64));
            }
        }
        Ok((payload_map, callable_map))
    }

    fn ensure_buffer(&mut self, b: (u32, u32)) {
        if !self.out.buffers.contains(&b) {
            self.out.buffers.push(b);
            self.out.buffers.sort();
        }
    }

    fn alloc_private(&mut self, bytes: u32) -> u32 {
        let idx = self.out.privates.len() as u32;
        self.out.privates.push(bytes.max(4));
        idx
    }

    fn node_has_report_intersection(node: &Node) -> bool {
        match node {
            Node::Inst(i) => matches!(i.op, Op::ReportIntersection { .. }),
            Node::If { then, els, .. } => {
                then.iter().any(Self::node_has_report_intersection)
                    || els.iter().any(Self::node_has_report_intersection)
            }
            Node::Loop { body, .. } => body.iter().any(Self::node_has_report_intersection),
        }
    }

    fn link_function(
        &mut self,
        src: &Function,
        out_reg: &mut Region,
        env: Option<&RtEnv>,
        priv_map: &HashMap<u32, u32>,
        payload_map: &HashMap<u32, u32>,
        callable_map: &HashMap<u32, u32>,
    ) -> Result<(), Error> {
        for b in &src.buffers {
            self.ensure_buffer(*b);
        }
        for da in &src.descriptor_arrays {
            if !self.out.descriptor_arrays.contains(da) {
                self.out.descriptor_arrays.push(da.clone());
            }
        }
        self.out.workgroup_bytes = self.out.workgroup_bytes.max(src.workgroup_bytes);
        self.out.push_bytes = self.out.push_bytes.max(src.push_bytes);
        let mut val_map: HashMap<ValueId, ValueId> = HashMap::new();
        let mut rq_map: HashMap<u32, u32> = HashMap::new();
        for &(old_rq, count) in &src.ray_query_arrays {
            let new_rq = *rq_map.entry(old_rq).or_insert_with(|| self.alloc_rq());
            self.out.ray_query_arrays.push((new_rq, count));
        }
        self.lower_region(
            &src.body,
            src,
            out_reg,
            &mut val_map,
            env,
            priv_map,
            payload_map,
            callable_map,
            &mut rq_map,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_region(
        &mut self,
        region: &[Node],
        src: &Function,
        out: &mut Region,
        val_map: &mut HashMap<ValueId, ValueId>,
        env: Option<&RtEnv>,
        priv_map: &HashMap<u32, u32>,
        payload_map: &HashMap<u32, u32>,
        callable_map: &HashMap<u32, u32>,
        rq_map: &mut HashMap<u32, u32>,
    ) -> Result<(), Error> {
        let map_val = |m: &HashMap<ValueId, ValueId>, v: ValueId| -> ValueId {
            m.get(&v).copied().unwrap_or(v)
        };
        let remap_space = |sp: Space| -> Result<Space, Error> {
            match sp {
                Space::Private(p) => priv_map.get(&p).copied().map(Space::Private).ok_or_else(|| {
                    Error::Internal(format!("unmapped Private({p}) in RT stage {}", src.name))
                }),
                Space::RayPayload(s) => payload_map.get(&s).copied().map(Space::Private).ok_or_else(|| {
                    Error::Internal(format!("unmapped RayPayload({s}) in RT stage {}", src.name))
                }),
                Space::HitAttribute(_) => env
                    .and_then(|e| e.hit_attr_private)
                    .map(Space::Private)
                    .ok_or_else(|| Error::Internal("HitAttribute used outside Hit stage".into())),
                Space::CallableData(c) => callable_map.get(&c).copied().map(Space::Private).ok_or_else(|| {
                    Error::Internal(format!("unmapped CallableData({c}) in RT stage {}", src.name))
                }),
                other => Ok(other),
            }
        };

        let isect_term = env.and_then(|e| if e.report_flag.is_some() { e.term_flag } else { None });
        for (idx, node) in region.iter().enumerate() {
            match node {
                Node::Inst(inst) => {
                    if env.is_some() && matches!(inst.op, Op::Return) {
                        // Inlined RT stage returns to caller; continue outer control flow.
                        continue;
                    }
                    match &inst.op {
                        Op::IgnoreIntersection => {
                            if let Some(flag_p) = env.and_then(|e| e.ignore_flag) {
                                let z = self.emit(out, Ty::I32, Op::Const(0));
                                let one = self.emit(out, Ty::I32, Op::Const(1));
                                self.emit_void(out, Op::Store(Space::Private(flag_p), z, one));
                            }
                        }
                        Op::TerminateRay => {
                            if let Some(flag_p) = env.and_then(|e| e.term_flag) {
                                let z = self.emit(out, Ty::I32, Op::Const(0));
                                let one = self.emit(out, Ty::I32, Op::Const(1));
                                self.emit_void(out, Op::Store(Space::Private(flag_p), z, one));
                            }
                        }
                        Op::ReportIntersection { hit_t, hit_kind } => {
                            let e = env.ok_or_else(|| {
                                Error::Internal("ReportIntersection outside Intersection shader".into())
                            })?;
                            let rq = e.rq.ok_or_else(|| {
                                Error::Internal("ReportIntersection outside Intersection shader".into())
                            })?;
                            let (
                                e_ray_flags,
                                e_cull_mask,
                                e_sbt_offset,
                                e_sbt_stride,
                                e_origin,
                                e_t_min,
                                e_direction,
                                e_t_max,
                                e_ha,
                                e_sro,
                                e_outer_tm,
                                e_rep,
                                e_chk,
                                e_ah,
                                e_pp,
                            ) = (
                                e.ray_flags,
                                e.cull_mask,
                                e.sbt_offset,
                                e.sbt_stride,
                                e.origin,
                                e.t_min,
                                e.direction,
                                e.t_max,
                                e.hit_attr_private,
                                e.sbt_record_offset,
                                e.term_flag,
                                e.report_flag,
                                e.committed_hit_kind,
                                e.hit_group_any_hit,
                                e.payload_priv,
                            );
                            let ht = map_val(val_map, *hit_t);
                            let hk = map_val(val_map, *hit_kind);
                            let c_true = self.emit(out, Ty::BOOL, Op::Const(1));
                            let comm_type = self.emit(
                                out,
                                Ty::I32,
                                Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::IntersectionType, committed: Some(c_true) },
                            );
                            let comm_t = self.emit(
                                out,
                                Ty::F32,
                                Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::T, committed: Some(c_true) },
                            );
                            let z_i = self.emit(out, Ty::I32, Op::Const(0));
                            let no_commit = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, comm_type, z_i));
                            let eff_tmax = self.emit(out, Ty::F32, Op::Select(no_commit, e_t_max, comm_t));
                            let ge_min = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::FOLe, e_t_min, ht));
                            let le_max = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::FOLe, ht, eff_tmax));
                            let accepted = self.emit(out, Ty::BOOL, Op::Bin(BinOp::And, ge_min, le_max));
                            let mut rep_then = vec![];
                            if let (Some(ah_idx), Some(payload_priv)) = (e_ah, e_pp) {
                                let ig = self.alloc_private(4);
                                let tm = self.alloc_private(4);
                                self.emit_void(&mut rep_then, Op::Store(Space::Private(ig), z_i, z_i));
                                self.emit_void(&mut rep_then, Op::Store(Space::Private(tm), z_i, z_i));
                                let cand_op = self.emit(
                                    &mut rep_then,
                                    Ty::BOOL,
                                    Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::CandidateAabbOpaque, committed: None },
                                );
                                let f1 = self.emit(&mut rep_then, Ty::I32, Op::Const(1));
                                let f2 = self.emit(&mut rep_then, Ty::I32, Op::Const(2));
                                let rf1 = self.emit(&mut rep_then, Ty::I32, Op::Bin(BinOp::And, e_ray_flags, f1));
                                let force_op = self.emit(&mut rep_then, Ty::BOOL, Op::Cmp(CmpOp::INe, rf1, z_i));
                                let rf2 = self.emit(&mut rep_then, Ty::I32, Op::Bin(BinOp::And, e_ray_flags, f2));
                                let no_op = self.emit(&mut rep_then, Ty::BOOL, Op::Cmp(CmpOp::INe, rf2, z_i));
                                let not_no_op = self.emit(&mut rep_then, Ty::BOOL, Op::Un(UnOp::Not, no_op));
                                let cand_no_override = self.emit(&mut rep_then, Ty::BOOL, Op::Bin(BinOp::And, cand_op, not_no_op));
                                let eff_op = self.emit(&mut rep_then, Ty::BOOL, Op::Bin(BinOp::Or, force_op, cand_no_override));
                                let run_ah = self.emit(&mut rep_then, Ty::BOOL, Op::Un(UnOp::Not, eff_op));

                                let mut ah_then = vec![];
                                let ah = self.pipeline.hit_groups[ah_idx]
                                    .any_hit
                                    .ok_or_else(|| Error::Internal("hit group AnyHit missing during ReportIntersection".into()))?;
                                let ah_env = RtEnv {
                                    ray_flags: e_ray_flags,
                                    cull_mask: e_cull_mask,
                                    sbt_offset: e_sbt_offset,
                                    sbt_stride: e_sbt_stride,
                                    origin: e_origin,
                                    t_min: e_t_min,
                                    direction: e_direction,
                                    t_max: e_t_max,
                                    rq: Some(rq),
                                    hit_attr_private: e_ha,
                                    sbt_record_offset: e_sro,
                                    ignore_flag: Some(ig),
                                    term_flag: Some(tm),
                                    report_flag: None,
                                    is_candidate: true,
                                    override_ray_tmax: Some(ht),
                                    override_hit_kind: Some(hk),
                                    committed_hit_kind: None,
                                    hit_group_any_hit: None,
                                    payload_priv: None,
                                };
                                let ah_privs: HashMap<u32, u32> = (0..ah.privates.len() as u32)
                                    .map(|p| (p, self.alloc_private(ah.privates[p as usize])))
                                    .collect();
                                let (pmap, cmap) = self.build_stage_rt_maps(ah, Some(payload_priv), None)?;
                                self.depth += 1;
                                let ah_res = self.link_function(ah, &mut ah_then, Some(&ah_env), &ah_privs, &pmap, &cmap);
                                self.depth -= 1;
                                ah_res?;
                                rep_then.push(Node::If { cond: run_ah, then: ah_then, els: vec![], results: vec![] });

                                let ig_v = self.emit(&mut rep_then, Ty::I32, Op::Load(Space::Private(ig), z_i));
                                let keep = self.emit(&mut rep_then, Ty::BOOL, Op::Cmp(CmpOp::IEq, ig_v, z_i));
                                let mut keep_then = vec![];
                                self.emit_void(&mut keep_then, Op::RayQueryGenerateIntersection { rq, rq_index: None, hit_t: ht });
                                if let Some(chk) = e_chk {
                                    self.emit_void(&mut keep_then, Op::Store(Space::Private(chk), z_i, hk));
                                }
                                let tm_v = self.emit(&mut keep_then, Ty::I32, Op::Load(Space::Private(tm), z_i));
                                let do_term = self.emit(&mut keep_then, Ty::BOOL, Op::Cmp(CmpOp::INe, tm_v, z_i));
                                let mut t_then = vec![];
                                self.emit_void(&mut t_then, Op::RayQueryTerminate { rq, rq_index: None });
                                if let Some(outer_tm) = e_outer_tm {
                                    let one = self.emit(&mut t_then, Ty::I32, Op::Const(1));
                                    self.emit_void(&mut t_then, Op::Store(Space::Private(outer_tm), z_i, one));
                                }
                                keep_then.push(Node::If { cond: do_term, then: t_then, els: vec![], results: vec![] });
                                rep_then.push(Node::If { cond: keep, then: keep_then, els: vec![], results: vec![] });
                                if let Some(rf_p) = e_rep {
                                    let mut rf_then = vec![];
                                    let rone = self.emit(&mut rf_then, Ty::I32, Op::Const(1));
                                    self.emit_void(&mut rf_then, Op::Store(Space::Private(rf_p), z_i, rone));
                                    rep_then.push(Node::If { cond: keep, then: rf_then, els: vec![], results: vec![] });
                                }
                                self.emit_void(&mut rep_then, Op::Yield(vec![keep]));

                                let mut rep_els = vec![];
                                let c_false = self.emit(&mut rep_els, Ty::BOOL, Op::Const(0));
                                self.emit_void(&mut rep_els, Op::Yield(vec![c_false]));

                                let final_acc = self.out.new_value(Ty::BOOL);
                                out.push(Node::If { cond: accepted, then: rep_then, els: rep_els, results: vec![final_acc] });
                                if let Some(res) = inst.result {
                                    val_map.insert(res, final_acc);
                                }
                            } else {
                                self.emit_void(&mut rep_then, Op::RayQueryGenerateIntersection { rq, rq_index: None, hit_t: ht });
                                if let Some(chk) = e_chk {
                                    self.emit_void(&mut rep_then, Op::Store(Space::Private(chk), z_i, hk));
                                }
                                if let Some(rf_p) = e_rep {
                                    let rz = self.emit(&mut rep_then, Ty::I32, Op::Const(0));
                                    let rone = self.emit(&mut rep_then, Ty::I32, Op::Const(1));
                                    self.emit_void(&mut rep_then, Op::Store(Space::Private(rf_p), rz, rone));
                                }
                                out.push(Node::If { cond: accepted, then: rep_then, els: vec![], results: vec![] });
                                if let Some(res) = inst.result {
                                    val_map.insert(res, accepted);
                                }
                            }
                        }
                        Op::Load(Space::ShaderRecordBuffer, off) => {
                            let ty = src.ty(inst.result.unwrap());
                            let off_v = map_val(val_map, *off);
                            if let (Some(sbt_buf), Some(rec_off)) = (self.sbt_buf, env.and_then(|e| e.sbt_record_offset)) {
                                let limit = self.sbt_buffer_bytes.unwrap_or(i32::MAX as u32).min(i32::MAX as u32);
                                let need_bytes = ty.bytes();
                                let handle_sz = self.pipeline.sbt.handle_size;
                                if let Some(max_start) = limit.checked_sub(need_bytes).and_then(|v| v.checked_sub(handle_sz)) {
                                    let max_c = self.emit(out, Ty::I32, Op::Const(max_start));
                                    let rec_ok = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::ULe, rec_off, max_c));
                                    let z = self.emit(out, Ty::I32, Op::Const(0));
                                    let avail_raw = self.emit(out, Ty::I32, Op::Bin(BinOp::ISub, max_c, rec_off));
                                    let avail = self.emit(out, Ty::I32, Op::Select(rec_ok, avail_raw, z));
                                    let off_ok = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::ULe, off_v, avail));
                                    let in_bounds = self.emit(out, Ty::BOOL, Op::Bin(BinOp::And, rec_ok, off_ok));

                                    let mut then = vec![];
                                    let rec_data = if handle_sz != 0 {
                                        let h_c = self.emit(&mut then, Ty::I32, Op::Const(handle_sz));
                                        self.emit(&mut then, Ty::I32, Op::Bin(BinOp::IAdd, rec_off, h_c))
                                    } else {
                                        rec_off
                                    };
                                    let ea = self.emit(&mut then, Ty::I32, Op::Bin(BinOp::IAdd, rec_data, off_v));
                                    let loaded = self.emit(&mut then, ty, Op::Load(Space::Buffer { set: sbt_buf.0, binding: sbt_buf.1 }, ea));
                                    self.emit_void(&mut then, Op::Yield(vec![loaded]));

                                    let mut els = vec![];
                                    let fallback = self.zero_of_ty(&mut els, ty);
                                    self.emit_void(&mut els, Op::Yield(vec![fallback]));

                                    let r = self.out.new_value(ty);
                                    out.push(Node::If { cond: in_bounds, then, els, results: vec![r] });
                                    val_map.insert(inst.result.unwrap(), r);
                                } else {
                                    let z = self.zero_of_ty(out, ty);
                                    val_map.insert(inst.result.unwrap(), z);
                                }
                            } else {
                                let z = self.zero_of_ty(out, ty);
                                val_map.insert(inst.result.unwrap(), z);
                            }
                        }
                        Op::Builtin(b) => {
                            let ty = src.ty(inst.result.unwrap());
                            let r = self.lower_rt_builtin(*b, ty, out, env)?;
                            val_map.insert(inst.result.unwrap(), r);
                        }
                        Op::TraceRay {
                            accel,
                            ray_flags,
                            cull_mask,
                            sbt_offset,
                            sbt_stride,
                            miss_index,
                            origin,
                            t_min,
                            direction,
                            t_max,
                            payload,
                        } => {
                            if let Some(max_d) = self.pipeline.sbt.max_ray_recursion_depth {
                                if self.depth >= max_d as usize {
                                    // Static unroll reached `maxPipelineRayRecursionDepth`;
                                    // Vulkan forbids dynamic entry beyond this depth.
                                    continue;
                                }
                            } else if self.depth >= MAX_RT_INLINE_DEPTH {
                                return Err(Error::Unsupported(format!(
                                    "TraceRay recursion depth exceeds {MAX_RT_INLINE_DEPTH}"
                                )));
                            }
                            let payload_priv = *payload_map.get(payload).ok_or_else(|| {
                                Error::Internal(format!("TraceRay payload slot {payload} missing"))
                            })?;
                            let mapped_accel = match *accel {
                                AccelTarget::Binding(s, b) => AccelTarget::Binding(s, b),
                                AccelTarget::DynamicVa(va) => AccelTarget::DynamicVa(map_val(val_map, va)),
                            };
                            self.lower_trace_ray(
                                out,
                                mapped_accel,
                                map_val(val_map, *ray_flags),
                                map_val(val_map, *cull_mask),
                                map_val(val_map, *sbt_offset),
                                map_val(val_map, *sbt_stride),
                                map_val(val_map, *miss_index),
                                map_val(val_map, *origin),
                                map_val(val_map, *t_min),
                                map_val(val_map, *direction),
                                map_val(val_map, *t_max),
                                payload_priv,
                            )?;
                        }
                        Op::ExecuteCallable { sbt_index, callable_data } => {
                            let c_priv = *callable_map.get(callable_data).ok_or_else(|| {
                                Error::Internal(format!("CallableData slot {callable_data} missing"))
                            })?;
                            self.lower_execute_callable(out, map_val(val_map, *sbt_index), c_priv, env)?;
                        }
                        _ => {
                            let mut new_op = inst.op.clone();
                            for op_val in new_op.operands_mut() {
                                *op_val = map_val(val_map, *op_val);
                            }
                            match &mut new_op {
                                Op::Load(sp, _)
                                | Op::Store(sp, _, _)
                                | Op::Atomic(_, sp, _, _)
                                | Op::AtomicCompareExchange(sp, _, _, _) => {
                                    *sp = remap_space(*sp)?;
                                }
                                Op::RayQueryInitialize { rq, .. }
                                | Op::RayQueryProceed { rq, .. }
                                | Op::RayQueryTerminate { rq, .. }
                                | Op::RayQueryGenerateIntersection { rq, .. }
                                | Op::RayQueryConfirmIntersection { rq, .. }
                                | Op::RayQueryGet { rq, .. } => {
                                    let mapped = *rq_map.entry(*rq).or_insert_with(|| self.alloc_rq());
                                    *rq = mapped;
                                }
                                _ => {}
                            }
                            let new_res = inst.result.map(|old| {
                                let nid = self.out.new_value(src.ty(old));
                                val_map.insert(old, nid);
                                if let Op::Const(bits) = new_op {
                                    self.consts.insert(nid, bits);
                                }
                                nid
                            });
                            out.push(Node::Inst(Inst { result: new_res, op: new_op }));
                        }
                    }
                }
                Node::If { cond, then, els, results } => {
                    let ncond = map_val(val_map, *cond);
                    let mut nthen = vec![];
                    let mut nels = vec![];
                    self.lower_region(then, src, &mut nthen, val_map, env, priv_map, payload_map, callable_map, rq_map)?;
                    self.lower_region(els, src, &mut nels, val_map, env, priv_map, payload_map, callable_map, rq_map)?;
                    let nres: Vec<ValueId> = results
                        .iter()
                        .map(|old| {
                            let nid = self.out.new_value(src.ty(*old));
                            val_map.insert(*old, nid);
                            nid
                        })
                        .collect();
                    out.push(Node::If { cond: ncond, then: nthen, els: nels, results: nres });
                }
                Node::Loop { inits, params, body, results } => {
                    let ninits: Vec<ValueId> = inits.iter().map(|v| map_val(val_map, *v)).collect();
                    let nparams: Vec<ValueId> = params
                        .iter()
                        .map(|old| {
                            let nid = self.out.new_value(src.ty(*old));
                            val_map.insert(*old, nid);
                            nid
                        })
                        .collect();
                    let mut nbody = vec![];
                    self.lower_region(body, src, &mut nbody, val_map, env, priv_map, payload_map, callable_map, rq_map)?;
                    let nres: Vec<ValueId> = results
                        .iter()
                        .map(|old| {
                            let nid = self.out.new_value(src.ty(*old));
                            val_map.insert(*old, nid);
                            nid
                        })
                        .collect();
                    out.push(Node::Loop { inits: ninits, params: nparams, body: nbody, results: nres });
                }
            }
            if let Some(tm_p) = isect_term {
                if Self::node_has_report_intersection(node) && idx + 1 < region.len() {
                    let z = self.emit(out, Ty::I32, Op::Const(0));
                    let tv = self.emit(out, Ty::I32, Op::Load(Space::Private(tm_p), z));
                    let not_term = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, tv, z));
                    let mut rest = vec![];
                    self.lower_region(
                        &region[idx + 1..],
                        src,
                        &mut rest,
                        val_map,
                        env,
                        priv_map,
                        payload_map,
                        callable_map,
                        rq_map,
                    )?;
                    out.push(Node::If { cond: not_term, then: rest, els: vec![], results: vec![] });
                    break;
                }
            }
        }
        Ok(())
    }

    fn lower_rt_builtin(
        &mut self,
        b: Builtin,
        ty: Ty,
        out: &mut Region,
        env: Option<&RtEnv>,
    ) -> Result<ValueId, Error> {
        match b {
            Builtin::LaunchId => Ok(self.emit(out, ty, Op::Builtin(Builtin::GlobalId))),
            Builtin::LaunchSize => {
                let nw = self.emit(out, Ty::V(Scalar::I32, 3), Op::Builtin(Builtin::NumWorkgroups));
                let mut comps = vec![];
                for c in 0..3u8 {
                    let nw_c = self.emit(out, Ty::I32, Op::Extract(nw, c));
                    let ls_c = self.emit(out, Ty::I32, Op::Const(self.out.local_size[c as usize]));
                    let m = self.emit(out, Ty::I32, Op::Bin(BinOp::IMul, nw_c, ls_c));
                    comps.push(m);
                }
                Ok(self.emit(out, Ty::V(Scalar::I32, 3), Op::Construct(comps)))
            }
            Builtin::WorldRayOrigin => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::WorldRayOrigin, committed: None }));
                    }
                    return Ok(e.origin);
                }
                Ok(self.emit(out, ty, Op::Builtin(b)))
            }
            Builtin::WorldRayDirection => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::WorldRayDirection, committed: None }));
                    }
                    return Ok(e.direction);
                }
                Ok(self.emit(out, ty, Op::Builtin(b)))
            }
            Builtin::ObjectRayOrigin => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::ObjectRayOrigin, committed: Some(c) }));
                    }
                    return Ok(e.origin);
                }
                Ok(self.emit(out, ty, Op::Builtin(b)))
            }
            Builtin::ObjectRayDirection => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::ObjectRayDirection, committed: Some(c) }));
                    }
                    return Ok(e.direction);
                }
                Ok(self.emit(out, ty, Op::Builtin(b)))
            }
            Builtin::ObjectToWorldCol(col) | Builtin::WorldToObjectCol(col) => {
                let is_obj_to_world = matches!(b, Builtin::ObjectToWorldCol(_));
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        let field = if is_obj_to_world {
                            RayQueryField::ObjectToWorldCol(col)
                        } else {
                            RayQueryField::WorldToObjectCol(col)
                        };
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field, committed: Some(c) }));
                    }
                }
                let c0 = self.emit(out, Ty::F32, Op::Const(0.0f32.to_bits()));
                let c1 = self.emit(out, Ty::F32, Op::Const(1.0f32.to_bits()));
                let comps = (0..3u8).map(|r| if r == col { c1 } else { c0 }).collect();
                Ok(self.emit(out, ty, Op::Construct(comps)))
            }
            Builtin::RayTmin => {
                if let Some(e) = env {
                    return Ok(e.t_min);
                }
                Ok(self.emit(out, ty, Op::Builtin(b)))
            }
            Builtin::RayTmax => {
                if let Some(e) = env {
                    if let Some(t) = e.override_ray_tmax {
                        return Ok(t);
                    }
                    if let Some(rq) = e.rq {
                        if e.report_flag.is_some() || e.hit_group_any_hit.is_some() {
                            let t_bool = self.emit(out, Ty::BOOL, Op::Const(1));
                            let comm_type = self.emit(out, Ty::I32, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::IntersectionType, committed: Some(t_bool) });
                            let comm_t = self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::T, committed: Some(t_bool) });
                            let z = self.emit(out, Ty::I32, Op::Const(0));
                            let no_commit = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, comm_type, z));
                            return Ok(self.emit(out, ty, Op::Select(no_commit, e.t_max, comm_t)));
                        }
                        let t_bool = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::T, committed: Some(t_bool) }));
                    }
                    return Ok(e.t_max);
                }
                Ok(self.emit(out, ty, Op::Builtin(b)))
            }
            Builtin::InstanceCustomIndex => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::InstanceCustomIndex, committed: Some(c) }));
                    }
                }
                Ok(self.emit(out, ty, Op::Const(0)))
            }
            Builtin::InstanceId => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::InstanceId, committed: Some(c) }));
                    }
                }
                Ok(self.emit(out, ty, Op::Const(0)))
            }
            Builtin::RayGeometryIndex => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::GeometryIndex, committed: Some(c) }));
                    }
                }
                Ok(self.emit(out, ty, Op::Const(0)))
            }
            Builtin::PrimitiveId => {
                if let Some(e) = env {
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        return Ok(self.emit(out, ty, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::PrimitiveIndex, committed: Some(c) }));
                    }
                }
                Ok(self.emit(out, ty, Op::Const(0)))
            }
            Builtin::HitKind => {
                if let Some(e) = env {
                    if let Some(hk) = e.override_hit_kind {
                        return Ok(hk);
                    }
                    if let Some(rq) = e.rq {
                        let c = self.emit(out, Ty::BOOL, Op::Const(u32::from(!e.is_candidate)));
                        let ff = self.emit(out, Ty::BOOL, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::FrontFace, committed: Some(c) });
                        let k_front = self.emit(out, Ty::I32, Op::Const(0xfe));
                        let k_back = self.emit(out, Ty::I32, Op::Const(0xff));
                        let tri_hk = self.emit(out, Ty::I32, Op::Select(ff, k_front, k_back));
                        if let Some(chk) = e.committed_hit_kind {
                            let itype = self.emit(out, Ty::I32, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::IntersectionType, committed: Some(c) });
                            let k_aabb_type = self.emit(out, Ty::I32, Op::Const(2));
                            let is_aabb = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, itype, k_aabb_type));
                            let z = self.emit(out, Ty::I32, Op::Const(0));
                            let aabb_hk = self.emit(out, Ty::I32, Op::Load(Space::Private(chk), z));
                            return Ok(self.emit(out, Ty::I32, Op::Select(is_aabb, aabb_hk, tri_hk)));
                        }
                        return Ok(tri_hk);
                    }
                }
                Ok(self.emit(out, ty, Op::Const(0xfe)))
            }
            Builtin::IncomingRayFlags => {
                if let Some(e) = env {
                    return Ok(e.ray_flags);
                }
                Ok(self.emit(out, ty, Op::Const(0)))
            }
            Builtin::CullMask => {
                if let Some(e) = env {
                    return Ok(e.cull_mask);
                }
                Ok(self.emit(out, ty, Op::Const(0)))
            }
            _ => Ok(self.emit(out, ty, Op::Builtin(b))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_hit_record(
        &mut self,
        out: &mut Region,
        rq: u32,
        committed: bool,
        sbt_offset: ValueId,
        sbt_stride: ValueId,
    ) -> (ValueId, Option<ValueId>, ValueId) {
        let c_flag = self.emit(out, Ty::BOOL, Op::Const(u32::from(committed)));
        let inst_sbt = self.emit(
            out,
            Ty::I32,
            Op::RayQueryGet {
                rq,
                rq_index: None,
                field: RayQueryField::InstanceSbtOffset,
                committed: Some(c_flag),
            },
        );
        let geom_idx = self.emit(
            out,
            Ty::I32,
            Op::RayQueryGet {
                rq,
                rq_index: None,
                field: RayQueryField::GeometryIndex,
                committed: Some(c_flag),
            },
        );
        let (g_mul, mul_ok) = self.checked_u32_mul(out, geom_idx, sbt_stride);
        let (s1, add1_ok) = self.checked_u32_add(out, sbt_offset, inst_sbt);
        let (rec_idx, add2_ok) = self.checked_u32_add(out, s1, g_mul);
        let idx_no_overflow = self.emit(out, Ty::BOOL, Op::Bin(BinOp::And, mul_ok, add1_ok));
        let idx_no_overflow = self.emit(out, Ty::BOOL, Op::Bin(BinOp::And, idx_no_overflow, add2_ok));
        let (hit_id, hit_rec_off, sbt_ok) = self.compute_sbt_record_lookup(
            out,
            rec_idx,
            self.pipeline.sbt.hit_offset,
            self.pipeline.sbt.hit_stride,
            self.pipeline.hit_groups.len(),
        );
        let valid = self.emit(out, Ty::BOOL, Op::Bin(BinOp::And, idx_no_overflow, sbt_ok));
        (hit_id, hit_rec_off, valid)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_any_hit_and_confirm(
        &mut self,
        out: &mut Region,
        ah: &Function,
        rq: u32,
        ray_flags: ValueId,
        cull_mask: ValueId,
        sbt_offset: ValueId,
        sbt_stride: ValueId,
        origin: ValueId,
        t_min: ValueId,
        direction: ValueId,
        t_max: ValueId,
        payload_priv: u32,
        hit_attr_priv: Option<u32>,
        sbt_record_offset: Option<ValueId>,
    ) -> Result<(), Error> {
        let z = self.emit(out, Ty::I32, Op::Const(0));
        let ig = self.alloc_private(4);
        let tm = self.alloc_private(4);
        self.emit_void(out, Op::Store(Space::Private(ig), z, z));
        self.emit_void(out, Op::Store(Space::Private(tm), z, z));
        let ah_env = RtEnv {
            ray_flags,
            cull_mask,
            sbt_offset,
            sbt_stride,
            origin,
            t_min,
            direction,
            t_max,
            rq: Some(rq),
            hit_attr_private: hit_attr_priv,
            sbt_record_offset,
            ignore_flag: Some(ig),
            term_flag: Some(tm),
            report_flag: None,
            is_candidate: true,
            override_ray_tmax: None,
            override_hit_kind: None,
            committed_hit_kind: None,
            hit_group_any_hit: None,
            payload_priv: None,
        };
        let ah_privs: HashMap<u32, u32> = (0..ah.privates.len() as u32)
            .map(|p| (p, self.alloc_private(ah.privates[p as usize])))
            .collect();
        let (pmap, cmap) = self.build_stage_rt_maps(ah, Some(payload_priv), None)?;
        self.depth += 1;
        let res = self.link_function(ah, out, Some(&ah_env), &ah_privs, &pmap, &cmap);
        self.depth -= 1;
        res?;
        let ig_v = self.emit(out, Ty::I32, Op::Load(Space::Private(ig), z));
        let keep = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, ig_v, z));
        let mut c_then = vec![];
        self.emit_void(&mut c_then, Op::RayQueryConfirmIntersection { rq, rq_index: None });
        let tm_v = self.emit(&mut c_then, Ty::I32, Op::Load(Space::Private(tm), z));
        let do_term = self.emit(&mut c_then, Ty::BOOL, Op::Cmp(CmpOp::INe, tm_v, z));
        let mut t_then = vec![];
        self.emit_void(&mut t_then, Op::RayQueryTerminate { rq, rq_index: None });
        c_then.push(Node::If { cond: do_term, then: t_then, els: vec![], results: vec![] });
        out.push(Node::If { cond: keep, then: c_then, els: vec![], results: vec![] });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_trace_ray(
        &mut self,
        out: &mut Region,
        accel: AccelTarget,
        ray_flags: ValueId,
        cull_mask: ValueId,
        sbt_offset: ValueId,
        sbt_stride: ValueId,
        miss_index: ValueId,
        origin: ValueId,
        t_min: ValueId,
        direction: ValueId,
        t_max: ValueId,
        payload_priv: u32,
    ) -> Result<(), Error> {
        let traversal_ray_flags = if self.pipeline.sbt.pipeline_ray_flags != 0 {
            let pf = self.emit(out, Ty::I32, Op::Const(self.pipeline.sbt.pipeline_ray_flags));
            let combined = self.emit(out, Ty::I32, Op::Bin(BinOp::Or, ray_flags, pf));
            if let Some(&c) = self.consts.get(&ray_flags) {
                self.consts.insert(combined, c | self.pipeline.sbt.pipeline_ray_flags);
            }
            combined
        } else {
            ray_flags
        };
        let m4 = self.emit(out, Ty::I32, Op::Const(0xF));
        let sbt_offset = self.emit(out, Ty::I32, Op::Bin(BinOp::And, sbt_offset, m4));
        let sbt_stride = self.emit(out, Ty::I32, Op::Bin(BinOp::And, sbt_stride, m4));
        let m8 = self.emit(out, Ty::I32, Op::Const(0xFF));
        let cull_mask = self.emit(out, Ty::I32, Op::Bin(BinOp::And, cull_mask, m8));
        let m16 = self.emit(out, Ty::I32, Op::Const(0xFFFF));
        let miss_index = self.emit(out, Ty::I32, Op::Bin(BinOp::And, miss_index, m16));
        let rq = self.alloc_rq();
        let uses_hit_attr = self.pipeline.hit_groups.iter().any(|g| {
            g.closest_hit.is_some_and(|f| region_uses_hit_attr(&f.body))
                || g.any_hit.is_some_and(|f| region_uses_hit_attr(&f.body))
                || g.intersection
                    .is_some_and(|f| region_uses_hit_attr(&f.body))
        });
        let hit_attr_priv = uses_hit_attr.then(|| self.alloc_private(32));
        let committed_hit_kind = self.pipeline.hit_groups.iter().any(|g| g.intersection.is_some()).then(|| {
            let slot = self.alloc_private(4);
            let z = self.emit(out, Ty::I32, Op::Const(0));
            let k_front = self.emit(out, Ty::I32, Op::Const(0xfe));
            self.emit_void(out, Op::Store(Space::Private(slot), z, k_front));
            slot
        });
        self.emit_void(
            out,
            Op::RayQueryInitialize {
                rq,
                rq_index: None,
                accel,
                ray_flags: traversal_ray_flags,
                cull_mask,
                origin,
                t_min,
                direction,
                t_max,
            },
        );

        let has_any_or_int = self
            .pipeline
            .hit_groups
            .iter()
            .any(|g| g.any_hit.is_some() || g.intersection.is_some());
        let mut loop_body = vec![];
        let cont = self.emit(&mut loop_body, Ty::BOOL, Op::RayQueryProceed { rq, rq_index: None });
        let mut if_then = vec![];
        if has_any_or_int && !self.pipeline.hit_groups.is_empty() {
            let f_false = self.emit(&mut if_then, Ty::BOOL, Op::Const(0));
            let ctype = self.emit(&mut if_then, Ty::I32, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::IntersectionType, committed: Some(f_false) });
            let zero = self.emit(&mut if_then, Ty::I32, Op::Const(0));
            let is_tri = self.emit(&mut if_then, Ty::BOOL, Op::Cmp(CmpOp::IEq, ctype, zero));
            let (cand_hit_id, cand_rec_off, cand_valid) =
                self.compute_hit_record(&mut if_then, rq, false, sbt_offset, sbt_stride);

            // Triangle candidate: write barycentrics (if used) and dispatch AnyHit for the candidate's hit group.
            let mut tri_then = vec![];
            if let Some(ha_priv) = hit_attr_priv {
                let bary = self.emit(&mut tri_then, Ty::V(Scalar::F32, 2), Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::Barycentrics, committed: Some(f_false) });
                let z = self.emit(&mut tri_then, Ty::I32, Op::Const(0));
                self.emit_void(&mut tri_then, Op::Store(Space::Private(ha_priv), z, bary));
            }
            let mut tri_dispatch = vec![];
            let hg_len = self.pipeline.hit_groups.len();
            if hg_len == 1 {
                if let Some(ah) = self.pipeline.hit_groups[0].any_hit {
                    self.run_any_hit_and_confirm(
                        &mut tri_dispatch,
                        ah,
                        rq,
                        ray_flags,
                        cull_mask,
                        sbt_offset,
                        sbt_stride,
                        origin,
                        t_min,
                        direction,
                        t_max,
                        payload_priv,
                        hit_attr_priv,
                        cand_rec_off,
                    )?;
                } else {
                    self.emit_void(&mut tri_dispatch, Op::RayQueryConfirmIntersection { rq, rq_index: None });
                }
            } else {
                self.emit_switch(&mut tri_dispatch, cand_hit_id, hg_len, |me, idx, branch| {
                    if let Some(ah) = me.pipeline.hit_groups[idx].any_hit {
                        me.run_any_hit_and_confirm(
                            branch,
                            ah,
                            rq,
                            ray_flags,
                            cull_mask,
                            sbt_offset,
                            sbt_stride,
                            origin,
                            t_min,
                            direction,
                            t_max,
                            payload_priv,
                            hit_attr_priv,
                            cand_rec_off,
                        )
                    } else {
                        me.emit_void(branch, Op::RayQueryConfirmIntersection { rq, rq_index: None });
                        Ok(())
                    }
                })?;
            }
            tri_then.push(Node::If { cond: cand_valid, then: tri_dispatch, els: vec![], results: vec![] });

            // Procedural AABB candidate: dispatch Intersection for the candidate's hit group,
            // gating AnyHit / RayQueryConfirmIntersection on ReportIntersection returning true.
            let mut aabb_els = vec![];
            let mut aabb_dispatch = vec![];
            let run_isect_group = |me: &mut Self, idx: usize, branch: &mut Region| -> Result<(), Error> {
                let g = &me.pipeline.hit_groups[idx];
                let Some(isect) = g.intersection else {
                    return Ok(());
                };
                let gz = me.emit(branch, Ty::I32, Op::Const(0));
                let rep = me.alloc_private(4);
                let is_tm = me.alloc_private(4);
                me.emit_void(branch, Op::Store(Space::Private(rep), gz, gz));
                me.emit_void(branch, Op::Store(Space::Private(is_tm), gz, gz));
                let is_env = RtEnv {
                    ray_flags,
                    cull_mask,
                    sbt_offset,
                    sbt_stride,
                    origin,
                    t_min,
                    direction,
                    t_max,
                    rq: Some(rq),
                    hit_attr_private: hit_attr_priv,
                    sbt_record_offset: cand_rec_off,
                    ignore_flag: None,
                    term_flag: Some(is_tm),
                    report_flag: Some(rep),
                    is_candidate: true,
                    override_ray_tmax: None,
                    override_hit_kind: None,
                    committed_hit_kind,
                    hit_group_any_hit: g.any_hit.map(|_| idx),
                    payload_priv: Some(payload_priv),
                };
                let is_privs: HashMap<u32, u32> = (0..isect.privates.len() as u32)
                    .map(|p| (p, me.alloc_private(isect.privates[p as usize])))
                    .collect();
                let (pmap, cmap) = me.build_stage_rt_maps(isect, Some(payload_priv), None)?;
                me.depth += 1;
                let res = me.link_function(isect, branch, Some(&is_env), &is_privs, &pmap, &cmap);
                me.depth -= 1;
                res?;
                if g.any_hit.is_none() {
                    let rep_v = me.emit(branch, Ty::I32, Op::Load(Space::Private(rep), gz));
                    let did_report = me.emit(branch, Ty::BOOL, Op::Cmp(CmpOp::INe, rep_v, gz));
                    let mut rep_then = vec![];
                    me.emit_void(&mut rep_then, Op::RayQueryConfirmIntersection { rq, rq_index: None });
                    branch.push(Node::If { cond: did_report, then: rep_then, els: vec![], results: vec![] });
                }
                Ok(())
            };
            if hg_len == 1 {
                run_isect_group(self, 0, &mut aabb_dispatch)?;
            } else {
                self.emit_switch(&mut aabb_dispatch, cand_hit_id, hg_len, run_isect_group)?;
            }
            aabb_els.push(Node::If { cond: cand_valid, then: aabb_dispatch, els: vec![], results: vec![] });
            if_then.push(Node::If { cond: is_tri, then: tri_then, els: aabb_els, results: vec![] });
        } else {
            self.emit_void(&mut if_then, Op::RayQueryConfirmIntersection { rq, rq_index: None });
        }
        let mut if_els = vec![];
        if_els.push(Node::Inst(Inst { result: None, op: Op::Break(vec![]) }));
        loop_body.push(Node::If { cond: cont, then: if_then, els: if_els, results: vec![] });
        loop_body.push(Node::Inst(Inst { result: None, op: Op::Continue(vec![]) }));
        out.push(Node::Loop { inits: vec![], params: vec![], body: loop_body, results: vec![] });

        // Committed hit vs Miss dispatch using SBT buffer lookup when configured.
        let c_true = self.emit(out, Ty::BOOL, Op::Const(1));
        let comm_type = self.emit(out, Ty::I32, Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::IntersectionType, committed: Some(c_true) });
        let zero = self.emit(out, Ty::I32, Op::Const(0));
        let is_miss = self.emit(out, Ty::BOOL, Op::Cmp(CmpOp::IEq, comm_type, zero));

        let mut miss_then = vec![];
        if !self.pipeline.miss.is_empty() {
            let (miss_id, miss_rec_off, miss_valid) = self.compute_sbt_record_lookup(
                &mut miss_then,
                miss_index,
                self.pipeline.sbt.miss_offset,
                self.pipeline.sbt.miss_stride,
                self.pipeline.miss.len(),
            );
            let mut miss_dispatch = vec![];
            self.dispatch_miss(&mut miss_dispatch, miss_id, miss_rec_off, rq, ray_flags, cull_mask, sbt_offset, sbt_stride, origin, t_min, direction, t_max, payload_priv)?;
            miss_then.push(Node::If { cond: miss_valid, then: miss_dispatch, els: vec![], results: vec![] });
        }

        let mut hit_els = vec![];
        let static_skip_closest_hit = self
            .consts
            .get(&ray_flags)
            .is_some_and(|f| (f & RAY_FLAG_SKIP_CLOSEST_HIT_SHADER) != 0);
        if !static_skip_closest_hit && !self.pipeline.hit_groups.is_empty() {
            let one = self.emit(&mut hit_els, Ty::I32, Op::Const(1));
            if let Some(ha_priv) = hit_attr_priv {
                let is_tri_hit = self.emit(&mut hit_els, Ty::BOOL, Op::Cmp(CmpOp::IEq, comm_type, one));
                let mut bary_then = vec![];
                let bary = self.emit(&mut bary_then, Ty::V(Scalar::F32, 2), Op::RayQueryGet { rq, rq_index: None, field: RayQueryField::Barycentrics, committed: Some(c_true) });
                self.emit_void(&mut bary_then, Op::Store(Space::Private(ha_priv), zero, bary));
                hit_els.push(Node::If { cond: is_tri_hit, then: bary_then, els: vec![], results: vec![] });
            } else {
                let _ = one;
            }
            let (hit_id, hit_rec_off, hit_valid) =
                self.compute_hit_record(&mut hit_els, rq, true, sbt_offset, sbt_stride);
            let mut hit_dispatch = vec![];
            self.dispatch_hit_groups(&mut hit_dispatch, hit_id, hit_rec_off, rq, ray_flags, cull_mask, sbt_offset, sbt_stride, origin, t_min, direction, t_max, payload_priv, hit_attr_priv, committed_hit_kind)?;
            let skip_bit = self.emit(&mut hit_els, Ty::I32, Op::Const(RAY_FLAG_SKIP_CLOSEST_HIT_SHADER));
            let masked = self.emit(&mut hit_els, Ty::I32, Op::Bin(BinOp::And, ray_flags, skip_bit));
            let run_ch = self.emit(&mut hit_els, Ty::BOOL, Op::Cmp(CmpOp::IEq, masked, zero));
            let run_hit = self.emit(&mut hit_els, Ty::BOOL, Op::Bin(BinOp::And, hit_valid, run_ch));
            hit_els.push(Node::If { cond: run_hit, then: hit_dispatch, els: vec![], results: vec![] });
        }

        out.push(Node::If { cond: is_miss, then: miss_then, els: hit_els, results: vec![] });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_miss(
        &mut self,
        out: &mut Region,
        miss_id: ValueId,
        sbt_record_offset: Option<ValueId>,
        rq: u32,
        ray_flags: ValueId,
        cull_mask: ValueId,
        sbt_offset: ValueId,
        sbt_stride: ValueId,
        origin: ValueId,
        t_min: ValueId,
        direction: ValueId,
        t_max: ValueId,
        payload_priv: u32,
    ) -> Result<(), Error> {
        let env = RtEnv {
            ray_flags,
            cull_mask,
            sbt_offset,
            sbt_stride,
            origin,
            t_min,
            direction,
            t_max,
            rq: Some(rq),
            hit_attr_private: None,
            sbt_record_offset,
            ignore_flag: None,
            term_flag: None,
            report_flag: None,
            is_candidate: false,
            override_ray_tmax: Some(t_max),
            override_hit_kind: None,
            committed_hit_kind: None,
            hit_group_any_hit: None,
            payload_priv: None,
        };
        let run_miss = |me: &mut Self, idx: usize, branch: &mut Region| -> Result<(), Error> {
            let m = me.pipeline.miss[idx];
            let mpriv: HashMap<u32, u32> = (0..m.privates.len() as u32)
                .map(|p| (p, me.alloc_private(m.privates[p as usize])))
                .collect();
            let (pmap, cmap) = me.build_stage_rt_maps(m, Some(payload_priv), None)?;
            me.depth += 1;
            let res = me.link_function(m, branch, Some(&env), &mpriv, &pmap, &cmap);
            me.depth -= 1;
            res
        };
        if self.pipeline.miss.len() == 1 {
            run_miss(self, 0, out)
        } else {
            self.emit_switch(out, miss_id, self.pipeline.miss.len(), run_miss)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_hit_groups(
        &mut self,
        out: &mut Region,
        hit_id: ValueId,
        sbt_record_offset: Option<ValueId>,
        rq: u32,
        ray_flags: ValueId,
        cull_mask: ValueId,
        sbt_offset: ValueId,
        sbt_stride: ValueId,
        origin: ValueId,
        t_min: ValueId,
        direction: ValueId,
        t_max: ValueId,
        payload_priv: u32,
        hit_attr_priv: Option<u32>,
        committed_hit_kind: Option<u32>,
    ) -> Result<(), Error> {
        let env = RtEnv {
            ray_flags,
            cull_mask,
            sbt_offset,
            sbt_stride,
            origin,
            t_min,
            direction,
            t_max,
            rq: Some(rq),
            hit_attr_private: hit_attr_priv,
            sbt_record_offset,
            ignore_flag: None,
            term_flag: None,
            report_flag: None,
            is_candidate: false,
            override_ray_tmax: None,
            override_hit_kind: None,
            committed_hit_kind,
            hit_group_any_hit: None,
            payload_priv: None,
        };
        let run_ch = |me: &mut Self, idx: usize, branch: &mut Region| -> Result<(), Error> {
            let Some(ch) = me.pipeline.hit_groups[idx].closest_hit else {
                return Ok(());
            };
            let hpriv: HashMap<u32, u32> = (0..ch.privates.len() as u32)
                .map(|p| (p, me.alloc_private(ch.privates[p as usize])))
                .collect();
            let (pmap, cmap) = me.build_stage_rt_maps(ch, Some(payload_priv), None)?;
            me.depth += 1;
            let res = me.link_function(ch, branch, Some(&env), &hpriv, &pmap, &cmap);
            me.depth -= 1;
            res
        };
        if self.pipeline.hit_groups.len() == 1 {
            run_ch(self, 0, out)
        } else {
            self.emit_switch(out, hit_id, self.pipeline.hit_groups.len(), run_ch)
        }
    }

    fn lower_execute_callable(
        &mut self,
        out: &mut Region,
        sbt_index: ValueId,
        callable_priv: u32,
        parent_env: Option<&RtEnv>,
    ) -> Result<(), Error> {
        if self.pipeline.callables.is_empty() {
            return Ok(());
        }
        if self.depth >= MAX_RT_INLINE_DEPTH {
            return Err(Error::Unsupported(format!(
                "ExecuteCallable recursion depth exceeds {MAX_RT_INLINE_DEPTH}"
            )));
        }
        let n = self.pipeline.callables.len();
        let eligible: Vec<usize> = (0..n)
            .filter(|i| !self.active_callables.contains(i))
            .collect();
        if eligible.is_empty() {
            return Err(Error::Unsupported(
                "ExecuteCallable recursion cycle exceeds acyclic depth".into(),
            ));
        }
        let (call_id, rec_off, call_valid) = self.compute_sbt_record_lookup(
            out,
            sbt_index,
            self.pipeline.sbt.callable_offset,
            self.pipeline.sbt.callable_stride,
            n,
        );
        let z = self.emit(out, Ty::I32, Op::Const(0));
        let zf = self.emit(out, Ty::V(Scalar::F32, 3), Op::Construct(vec![z, z, z]));
        let cenv = RtEnv {
            ray_flags: parent_env.map_or(z, |e| e.ray_flags),
            cull_mask: parent_env.map_or(z, |e| e.cull_mask),
            sbt_offset: parent_env.map_or(z, |e| e.sbt_offset),
            sbt_stride: parent_env.map_or(z, |e| e.sbt_stride),
            origin: parent_env.map_or(zf, |e| e.origin),
            t_min: parent_env.map_or(z, |e| e.t_min),
            direction: parent_env.map_or(zf, |e| e.direction),
            t_max: parent_env.map_or(z, |e| e.t_max),
            rq: None,
            hit_attr_private: None,
            sbt_record_offset: rec_off,
            ignore_flag: None,
            term_flag: None,
            report_flag: None,
            is_candidate: false,
            override_ray_tmax: None,
            override_hit_kind: None,
            committed_hit_kind: None,
            hit_group_any_hit: None,
            payload_priv: None,
        };
        let mut call_dispatch = vec![];
        let mut target = &mut call_dispatch;
        for &idx in &eligible {
            let k = self.emit(target, Ty::I32, Op::Const(idx as u32));
            let eq = self.emit(target, Ty::BOOL, Op::Cmp(CmpOp::IEq, call_id, k));
            let mut then = vec![];
            let cfn = self.pipeline.callables[idx];
            let cpriv: HashMap<u32, u32> = (0..cfn.privates.len() as u32)
                .map(|p| (p, self.alloc_private(cfn.privates[p as usize])))
                .collect();
            let (pmap, cmap) = self.build_stage_rt_maps(cfn, None, Some(callable_priv))?;
            self.active_callables.push(idx);
            self.depth += 1;
            let res = self.link_function(cfn, &mut then, Some(&cenv), &cpriv, &pmap, &cmap);
            self.depth -= 1;
            self.active_callables.pop();
            res?;
            target.push(Node::If { cond: eq, then, els: vec![], results: vec![] });
            let Some(Node::If { els, .. }) = target.last_mut() else { unreachable!() };
            target = els;
        }
        out.push(Node::If { cond: call_valid, then: call_dispatch, els: vec![], results: vec![] });
        Ok(())
    }

    fn emit_switch<F>(&mut self, out: &mut Region, selector: ValueId, count: usize, mut f: F) -> Result<(), Error>
    where
        F: FnMut(&mut Self, usize, &mut Region) -> Result<(), Error>,
    {
        if count == 0 {
            return Ok(());
        }
        let mut idx = 0;
        let mut target = out;
        while idx + 1 < count {
            let k = self.emit(target, Ty::I32, Op::Const(idx as u32));
            let eq = self.emit(target, Ty::BOOL, Op::Cmp(CmpOp::IEq, selector, k));
            let mut then = vec![];
            f(self, idx, &mut then)?;
            target.push(Node::If { cond: eq, then, els: vec![], results: vec![] });
            let Some(Node::If { els, .. }) = target.last_mut() else { unreachable!() };
            target = els;
            idx += 1;
        }
        f(self, idx, target)
    }
}

/// Return true when a region loads, stores, or atomically accesses `Space::HitAttribute`.
fn region_uses_hit_attr(r: &Region) -> bool {
    for n in r {
        match n {
            Node::Inst(i) => {
                if matches!(
                    i.op,
                    Op::Load(Space::HitAttribute(_), _)
                        | Op::Store(Space::HitAttribute(_), _, _)
                        | Op::Atomic(_, Space::HitAttribute(_), _, _)
                        | Op::AtomicCompareExchange(Space::HitAttribute(_), _, _, _)
                ) {
                    return true;
                }
            }
            Node::If { then, els, .. } => {
                if region_uses_hit_attr(then) || region_uses_hit_attr(els) {
                    return true;
                }
            }
            Node::Loop { body, .. } => {
                if region_uses_hit_attr(body) {
                    return true;
                }
            }
        }
    }
    false
}

/// Link RayGen + Miss + ClosestHit (+ optional AnyHit/Intersection/Callable) GIR functions
/// into a single `Stage::Compute` GIR function using hardware ray-query BVH8 traversal and SBT lookup.
pub fn link_rt_uber_gir(desc: &RtPipelineDesc<'_>) -> Result<Function, Error> {
    link_rt_uber_gir_with_local_size(desc, None, None)
}

/// [`link_rt_uber_gir`] with an optional validated `sbt_buffer` byte size
/// for runtime SBT bounds checking.
pub fn link_rt_uber_gir_with_bounds(
    desc: &RtPipelineDesc<'_>,
    sbt_buffer_bytes: Option<u32>,
) -> Result<Function, Error> {
    link_rt_uber_gir_with_local_size(desc, sbt_buffer_bytes, None)
}

/// [`link_rt_uber_gir_with_bounds`] with an optional dispatch workgroup
/// `local_size` override (e.g. `[8, 8, 1]` instead of `[1, 1, 1]`).
pub fn link_rt_uber_gir_with_local_size(
    desc: &RtPipelineDesc<'_>,
    sbt_buffer_bytes: Option<u32>,
    local_size: Option<[u32; 3]>,
) -> Result<Function, Error> {
    if let Some(max_d) = desc.sbt.max_ray_recursion_depth {
        if max_d as usize > MAX_RT_INLINE_DEPTH {
            return Err(Error::Unsupported(format!(
                "maxPipelineRayRecursionDepth {max_d} exceeds {MAX_RT_INLINE_DEPTH}"
            )));
        }
    }
    if desc.raygen.stage != Stage::RayGeneration {
        return Err(Error::Unsupported(format!(
            "compile_rt_uber_kernel expected RayGeneration raygen stage, got {:?}",
            desc.raygen.stage
        )));
    }
    for m in desc.miss {
        if m.stage != Stage::Miss {
            return Err(Error::Unsupported(format!("expected Miss shader, got {:?}", m.stage)));
        }
    }
    for hg in desc.hit_groups {
        if let Some(ch) = hg.closest_hit {
            if ch.stage != Stage::ClosestHit {
                return Err(Error::Unsupported(format!("expected ClosestHit shader, got {:?}", ch.stage)));
            }
        }
        if let Some(ah) = hg.any_hit {
            if ah.stage != Stage::AnyHit {
                return Err(Error::Unsupported(format!("expected AnyHit shader, got {:?}", ah.stage)));
            }
        }
        if let Some(is) = hg.intersection {
            if is.stage != Stage::Intersection {
                return Err(Error::Unsupported(format!("expected Intersection shader, got {:?}", is.stage)));
            }
        }
    }
    for c in desc.callables {
        if c.stage != Stage::Callable {
            return Err(Error::Unsupported(format!("expected Callable shader, got {:?}", c.stage)));
        }
    }

    let ls = local_size.unwrap_or(desc.raygen.local_size);
    let mut out = Function {
        name: format!("{}_rt_uber", desc.raygen.name),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [ls[0].max(1), ls[1].max(1), ls[2].max(1)],
        types: vec![],
        privates: vec![],
        workgroup_bytes: desc.raygen.workgroup_bytes,
        buffers: desc.raygen.buffers.clone(),
        push_bytes: desc.raygen.push_bytes,
        descriptor_arrays: desc.raygen.descriptor_arrays.clone(),
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    if let Some(sbt_b) = desc.sbt.sbt_buffer {
        if !out.buffers.contains(&sbt_b) {
            out.buffers.push(sbt_b);
            out.buffers.sort();
        }
    }

    let mut state = LinkState {
        out,
        pipeline: desc,
        sbt_buf: desc.sbt.sbt_buffer,
        sbt_buffer_bytes,
        depth: 0,
        active_callables: Vec::new(),
        next_rq: 0,
        consts: HashMap::new(),
        _marker: std::marker::PhantomData,
    };

    let rg_privs: HashMap<u32, u32> = (0..desc.raygen.privates.len() as u32)
        .map(|p| (p, state.alloc_private(desc.raygen.privates[p as usize])))
        .collect();
    let (payload_map, callable_map) = state.build_stage_rt_maps(desc.raygen, None, None)?;

    let mut body = vec![];
    state.link_function(desc.raygen, &mut body, None, &rg_privs, &payload_map, &callable_map)?;
    state.out.body = body;
    atrium_gir::passes::optimize(&mut state.out);
    Ok(state.out)
}

fn collect_rt_slots_detailed(
    r: &Region,
    payloads: &mut Vec<u32>,
    outgoing_payloads: &mut Vec<u32>,
    callables: &mut Vec<u32>,
    outgoing_callables: &mut Vec<u32>,
) {
    for n in r {
        match n {
            Node::Inst(i) => match &i.op {
                Op::TraceRay { payload, .. } => {
                    if !payloads.contains(payload) {
                        payloads.push(*payload);
                    }
                    if !outgoing_payloads.contains(payload) {
                        outgoing_payloads.push(*payload);
                    }
                }
                Op::ExecuteCallable { callable_data, .. } => {
                    if !callables.contains(callable_data) {
                        callables.push(*callable_data);
                    }
                    if !outgoing_callables.contains(callable_data) {
                        outgoing_callables.push(*callable_data);
                    }
                }
                Op::Load(Space::RayPayload(s), _) | Op::Store(Space::RayPayload(s), _, _) => {
                    if !payloads.contains(s) {
                        payloads.push(*s);
                    }
                }
                Op::Load(Space::CallableData(s), _) | Op::Store(Space::CallableData(s), _, _) => {
                    if !callables.contains(s) {
                        callables.push(*s);
                    }
                }
                _ => {}
            },
            Node::If { then, els, .. } => {
                collect_rt_slots_detailed(then, payloads, outgoing_payloads, callables, outgoing_callables);
                collect_rt_slots_detailed(els, payloads, outgoing_payloads, callables, outgoing_callables);
            }
            Node::Loop { body, .. } => {
                collect_rt_slots_detailed(body, payloads, outgoing_payloads, callables, outgoing_callables);
            }
        }
    }
}

/// Link and compile a Ray Tracing pipeline (`RayGeneration` + `Miss` + `ClosestHit` groups
/// + optional `AnyHit`/`Intersection`/`Callable`) into a single RDNA4 hardware compute [`Binary`]
/// using `IMAGE_BVH8_INTERSECT_RAY` and SBT dispatch.
pub fn compile_rt_uber_kernel(desc: &RtPipelineDesc<'_>, options: &Options) -> Result<Binary, Error> {
    compile_rt_uber_kernel_with_local_size(desc, options, None, None)
}

/// [`compile_rt_uber_kernel`] with an optional validated `sbt_buffer` byte size
/// for runtime SBT bounds checking.
pub fn compile_rt_uber_kernel_with_bounds(
    desc: &RtPipelineDesc<'_>,
    options: &Options,
    sbt_buffer_bytes: Option<u32>,
) -> Result<Binary, Error> {
    compile_rt_uber_kernel_with_local_size(desc, options, sbt_buffer_bytes, None)
}

/// [`compile_rt_uber_kernel_with_bounds`] with an optional dispatch workgroup
/// `local_size` override (e.g. `[8, 8, 1]`).
pub fn compile_rt_uber_kernel_with_local_size(
    desc: &RtPipelineDesc<'_>,
    options: &Options,
    sbt_buffer_bytes: Option<u32>,
    local_size: Option<[u32; 3]>,
) -> Result<Binary, Error> {
    let mut linked = link_rt_uber_gir_with_local_size(desc, sbt_buffer_bytes, local_size)?;
    atrium_gir::passes::optimize(&mut linked);
    compile_with(&linked, options)
}
