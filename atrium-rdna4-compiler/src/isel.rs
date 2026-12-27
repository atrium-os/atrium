//! Instruction selection: GIR → machine IR.
//!
//! G3 scope: every data value lives in VGPRs; lane masks (`bool`) and buffer
//! addresses live in SGPRs. Control flow follows the region tree with EXEC
//! masking:
//!
//! * `if`: `s_and_saveexec` narrows to the then-lanes, the else arm runs on
//!   `save & !cond`, and the merge restores `save` minus lanes that left.
//! * loops: a break mask and a continue mask per loop; lanes that continue
//!   (or fall off the end) rejoin at the bottom and the loop repeats while
//!   any lane is active; after the loop EXEC is the break mask.
//! * `return`: lanes move to a function-wide return mask and EXEC drops them.
//!
//! Regions whose mask is empty are skipped with `s_cbranch_execz`.

use crate::mir::*;
use crate::{Abi, Error};
use atrium_gir::passes::uniformity::Uniformity;
use atrium_gir::*;
use std::collections::{HashMap, HashSet};

struct LoopRegs {
    brk: VR,
    cont: VR,
    params: Vec<ValueId>,
    results: Vec<ValueId>,
}

/// Term inside a deferred FP32 expression fused directly into `MI::FmaMixF16`.
#[derive(Clone, Copy)]
enum FmaMixTerm {
    Val(ValueId),
    Zero,
    One,
}

#[derive(Clone, Copy)]
enum VertexCompKind {
    Unorm,
    Snorm,
    Uint,
    Sint,
    Sfloat,
}

impl VertexCompKind {
    fn from_format(fmt: crate::vertex_fetch::VertexFormat) -> Self {
        use crate::vertex_fetch::VertexFormat as F;
        match fmt {
            F::R8Unorm | F::R8G8Unorm | F::R8G8B8A8Unorm | F::B8G8R8A8Unorm
            | F::R16Unorm | F::R16G16Unorm | F::R16G16B16Unorm | F::R16G16B16A16Unorm => Self::Unorm,
            F::R8Snorm | F::R8G8Snorm | F::R8G8B8A8Snorm
            | F::R16Snorm | F::R16G16Snorm | F::R16G16B16Snorm | F::R16G16B16A16Snorm => Self::Snorm,
            F::R8Uint | F::R8G8Uint | F::R8G8B8A8Uint
            | F::R16Uint | F::R16G16Uint | F::R16G16B16Uint | F::R16G16B16A16Uint => Self::Uint,
            F::R8Sint | F::R8G8Sint | F::R8G8B8A8Sint
            | F::R16Sint | F::R16G16Sint | F::R16G16B16Sint | F::R16G16B16A16Sint => Self::Sint,
            F::R16Sfloat | F::R16G16Sfloat | F::R16G16B16Sfloat | F::R16G16B16A16Sfloat => Self::Sfloat,
            _ => unreachable!("non-packed vertex format passed to VertexCompKind::from_format"),
        }
    }
}

pub(crate) struct Isel<'a> {
    pub(crate) f: &'a Function,
    #[allow(dead_code)]
    u: &'a Uniformity,
    pub(crate) abi: &'a Abi,
    pub mi: Vec<MI>,
    pub vregs: Vec<VRegInfo>,
    map: HashMap<ValueId, (VR, u8)>,
    pub(crate) consts: HashMap<ValueId, u32>,
    pub(crate) consts64: HashMap<ValueId, u64>,
    uses: HashMap<ValueId, usize>,
    /// `IAdd(x, k)` values used only as memory offsets: folded into the
    /// instruction's immediate offset, never computed.
    addr_only: HashSet<ValueId>,
    /// Components of each vector builtin that something extracts (builtins
    /// used only through extracts compute nothing else).
    builtin_comps: HashMap<ValueId, u8>,
    labels: u32,
    ret: VR,
    loops: Vec<LoopRegs>,
    yields: Vec<Vec<ValueId>>,
    /// EXEC is known to be non-empty here (every region that can run with
    /// no lanes is skipped or follows one that might): SMEM loads, which
    /// ignore EXEC, are only issued where some lane would load the same
    /// address.
    exec_live: bool,
    /// Types of the temporaries `parallel_copy` introduces.
    tmp_ty: HashMap<ValueId, Ty>,
    /// Values naming (part of) another value's registers (bitcasts,
    /// extracts), by the value that owns the registers.
    aliases: HashMap<ValueId, Vec<ValueId>>,
    /// Where the node being selected sits (for `live_after`).
    ctx: Vec<Ctx<'a>>,
    alias_root: HashMap<ValueId, ValueId>,
    /// Spaces stored to or atomically updated somewhere in the kernel. The
    /// scalar cache is not coherent with vector writes, so loads from them
    /// stay on the vector path.
    written: HashSet<Space>,
    /// Fragment: `SPI_PS_INPUT_ENA` for the inputs the shader reads.
    pub ps_input_ena: u32,
    /// Fragment: reads `BuiltIn::PrimitiveId` via per-primitive attribute.
    pub ps_primitive_id: bool,
    /// Fragment: VGPR holding loaded `PrimitiveId` (when `ps_primitive_id`).
    prim_id_reg: Option<VR>,
    /// Graphics: (target, component mask) of each export at the end.
    pub exports: Vec<(u8, u8)>,
    /// Fragment: bitmask of physical MRTs (`EXPORT MRTk`) to pack as 2×f16 for
    /// `SPI_SHADER_FP16_ABGR`.
    fp16_export_mask: u8,
    /// Fragment MRT output remapping: `mrt_remap[logical_loc]` gives the physical
    /// `EXPORT MRTk` slot (`0..3`), or `0xff` when that attachment slot is unused.
    mrt_remap: [u8; 4],
    /// Graphics: the registers holding each output's last exported value.
    exp_regs: Vec<VR>,
    /// Fragment: each input's interpolated components, set at entry.
    in_regs: Vec<VR>,
    /// Buffer VA SGPR pairs loaded from descriptor table at entry when `abi.descriptor_table` is true.
    buf_va_regs: HashMap<usize, VR>,
    /// Buffer `u32` byte sizes loaded from descriptor table at entry when `abi.buffer_sizes` is true.
    buf_size_regs: HashMap<usize, VR>,
    /// Image 8-SGPR descriptors loaded from descriptor table at entry.
    img_rsrc_regs: HashMap<usize, VR>,
    /// Sampler 4-SGPR descriptors loaded from descriptor table at entry.
    samp_rsrc_regs: HashMap<usize, VR>,
    /// Acceleration structure 4-SGPR BVH8 descriptors loaded from descriptor table at entry.
    accel_rsrc_regs: HashMap<usize, VR>,
    /// Even-aligned SGPR pair copies for odd pre-assigned user SGPR pairs (e.g. Vertex with `draw_index`).
    aligned_pairs: HashMap<u8, O>,
    /// Fragment: initial coverage mask (before WQM) and killed/demoted lane mask.
    coverage: VR,
    killed: VR,
    has_demote: bool,
    needs_wqm: bool,
    has_mem_barrier: bool,
    pub(crate) robust_buffer_access: bool,
    /// RDNA2 (GFX10.3) target: the workgroup id is in the three SGPRs
    /// after the user SGPRs, not GFX12's architected TTMP registers.
    pub(crate) gfx10: bool,
    /// Total workgroup LDS bytes needed (including ray query BVH traversal stack).
    pub lds_bytes: u32,
    pub(crate) ray_queries: HashMap<u32, crate::rt::RayQueryRegs>,
    pub(crate) rq_stack_base: HashMap<u32, u32>,
    /// Per-lane VGPR scratch bytes reserved for `rayQueryEXT[]` arrays: `rq_slot -> (base_bytes, count)`.
    pub(crate) rq_array_scratch: HashMap<u32, (u32, u32)>,
    /// Extra per-lane scratch dwords reserved before regalloc spill slots.
    pub(crate) extra_scratch_dwords: u32,
    /// Per-lane VGPR slots backing `Private`, `RayPayload`, `HitAttribute`, `CallableData`.
    priv_slots: HashMap<(u8, u32), Vec<VR>>,
    /// Per-lane scratch backing for large `Space::Private` slots: `(base_byte_off, size_bytes)`.
    priv_scratch: HashMap<(u8, u32), (u32, u32)>,
    /// Single-use region-local `FMul` deferred to fuse into a following `FAdd`/`FSub`.
    fused_mul: HashMap<ValueId, (ValueId, ValueId)>,
    /// 32-bit uniform `Op::Load` already resident in an SGPR before its VGPR copy.
    smem_sgpr: HashMap<ValueId, O>,
    /// Multi-component uniform `Op::Load` resident in contiguous SGPRs.
    smem_vec_sgpr: HashMap<ValueId, VR>,
    /// Nesting depth of uniform-exit scalar loops.
    scalar_loop_depth: usize,
    /// Pre-loop hoisted non-inline F32 constants (`bits -> V_MOV_B32 dst`).
    hoisted_consts: HashMap<u32, O>,
    /// `Op::Cmp` condition fused directly into `MI::Sopc` + `S_CBRANCH_SCC*`.
    skip_cmp_values: HashSet<ValueId>,
    /// True when fragment body is straight-line with no side effects or early returns.
    simple_ps_return: bool,
    /// True when compiling a fragment shader for Wave64 execution (`S_WQM_B64`).
    ps_wave64: bool,
    /// Map from `f.inputs` index to `f.outputs` index for fused `V_FMA_MIX{LO,HI}_F16` DPP16 export.
    fused_ps_export_inputs: HashMap<usize, usize>,
    /// Output indices fused by `fused_ps_export_inputs`.
    fused_ps_outputs: HashSet<usize>,
    /// GIR `Op::Load(Space::Input(_))` values fused by `fused_ps_export_inputs`.
    fused_ps_loads: HashSet<ValueId>,
    /// Packed `(rg, ba)` VGPR pairs written during `ps_inputs` for each fused output index.
    fused_fp16_exports: HashMap<usize, (VR, VR)>,
    /// Straight-line FP16 `Op::Construct` results fused directly into `Op::Export` (`vec4 -> parts`).
    constructs: HashMap<ValueId, Vec<ValueId>>,
    /// Single-use `Op::Construct` results skipped cleanly in `Op::Construct` because `Op::Export` reads `constructs`.
    skipped_constructs: HashSet<ValueId>,
    /// Single-use FP32 expressions (`Fma`/`FAdd`/`FMul`) fused directly into `V_FMA_MIX{LO,HI}_F16` exports.
    fused_fp16_exprs: HashMap<ValueId, (FmaMixTerm, FmaMixTerm, FmaMixTerm)>,
    /// GIR value ids whose producer ops are skipped because `fused_fp16_exprs` emits them at `Op::Export`.
    skipped_fma_mix_vals: HashSet<ValueId>,
    /// Enable low-VGPR, coalesced-push `ray_query_proceed` traversal codegen.
    pub(crate) rt_fast_traversal: bool,
    /// Enable Wave 23 SoA LDS BVH stack, dead `RayQuery` VGPR pruning, and box-only skips.
    pub(crate) rt_wave23_opt: bool,
    /// Enable Wave 24 2x-occupancy LDS depth, fast `is_bvh` dispatch, and batched child pushes.
    pub(crate) rt_wave24_opt: bool,
    /// Enable Wave 27 multi-bounce RT LDS stack aliasing for non-overlapping `RayQuery` lifetimes.
    pub(crate) rt_wave27_opt: bool,
    /// Enable Wave 31 hybrid LDS + per-lane scratch BVH stack overflow for deep BVHs.
    pub(crate) rt_wave31_bvh_spill: bool,
    /// Disjoint streaming compute SSBOs `(set, binding)` eligible for `TH_NT = 1`.
    pub(crate) stream_nt_buffers: HashSet<(u32, u32)>,
}

fn compute_stream_nt_buffers(f: &Function) -> HashSet<(u32, u32)> {
    if f.stage != Stage::Compute || f.workgroup_bytes != 0 || !f.ray_query_arrays.is_empty() {
        return HashSet::new();
    }
    let mut loads: HashMap<(u32, u32), usize> = HashMap::new();
    let mut stores: HashMap<(u32, u32), usize> = HashMap::new();
    for node in &f.body {
        let Node::Inst(inst) = node else {
            return HashSet::new();
        };
        match &inst.op {
            Op::Barrier
            | Op::MemoryBarrier
            | Op::ReadClock { .. }
            | Op::Atomic(..)
            | Op::AtomicCompareExchange(..)
            | Op::AtomicIndexed { .. }
            | Op::AtomicCompareExchangeIndexed { .. }
            | Op::RayQueryInitialize { .. }
            | Op::RayQueryProceed { .. }
            | Op::RayQueryTerminate { .. }
            | Op::RayQueryGenerateIntersection { .. }
            | Op::RayQueryConfirmIntersection { .. }
            | Op::RayQueryGet { .. }
            | Op::TraceRay { .. }
            | Op::ImageSample { .. }
            | Op::ImageSampleBias { .. }
            | Op::ImageSampleLod { .. }
            | Op::ImageGather { .. }
            | Op::ImageSampleDref { .. }
            | Op::ImageSampleIndexed { .. }
            | Op::ImageLoad { .. }
            | Op::ImageLoadIndexed { .. }
            | Op::ImageStore { .. }
            | Op::ImageStoreIndexed { .. }
            | Op::ImageAtomic { .. }
            | Op::ImageAtomicCompareExchange { .. }
            | Op::ImageAtomicIndexed { .. }
            | Op::ImageAtomicCompareExchangeIndexed { .. }
            | Op::ImageQuerySize { .. }
            | Op::ImageQuerySizeIndexed { .. }
            | Op::ImageQueryLevels { .. }
            | Op::ImageQueryLevelsIndexed { .. } => return HashSet::new(),
            Op::Load(Space::Buffer { set, binding }, _) => {
                *loads.entry((*set, *binding)).or_default() += 1;
            }
            Op::Store(Space::Buffer { set, binding }, _, _) => {
                *stores.entry((*set, *binding)).or_default() += 1;
            }
            Op::LoadIndexed { .. }
            | Op::StoreIndexed { .. }
            | Op::LoadAccelStructVa { .. } => return HashSet::new(),
            _ => {}
        }
    }
    let mut accessed: HashSet<(u32, u32)> = loads.keys().copied().collect();
    accessed.extend(stores.keys().copied());
    let ro: HashSet<(u32, u32)> = accessed
        .iter()
        .copied()
        .filter(|b| loads.get(b).copied().unwrap_or(0) == 1 && !stores.contains_key(b))
        .collect();
    let wo: HashSet<(u32, u32)> = accessed
        .iter()
        .copied()
        .filter(|b| stores.get(b).copied().unwrap_or(0) == 1 && !loads.contains_key(b))
        .collect();
    if ro.is_empty() || wo.is_empty() || ro.len() + wo.len() != accessed.len() {
        return HashSet::new();
    }
    ro.union(&wo).copied().collect()
}

/// True when `f` is a straight-line fragment shader with no control flow,
/// discard/demote, barriers, or memory stores/atomics, and at most one trailing
/// `Op::Return`. Safe to omit `s_ret` and helper-coverage save/restore.
pub(crate) fn fragment_is_straight_line_pure(f: &Function) -> bool {
    if f.stage != Stage::Fragment {
        return false;
    }
    let last = f.body.len();
    for (idx, n) in f.body.iter().enumerate() {
        match n {
            Node::If { .. } | Node::Loop { .. } => return false,
            Node::Inst(inst) => match &inst.op {
                Op::Return if idx + 1 == last => {}
                Op::Return
                | Op::Discard
                | Op::Demote
                | Op::Barrier
                | Op::MemoryBarrier
                | Op::ReadClock { .. }
                | Op::Cmp(..)
                | Op::Select(..)
                | Op::Atomic(..)
                | Op::AtomicCompareExchange(..)
                | Op::ImageStore { .. }
                | Op::ImageStoreIndexed { .. }
                | Op::ImageAtomic { .. }
                | Op::ImageAtomicCompareExchange { .. }
                | Op::ImageAtomicIndexed { .. }
                | Op::ImageAtomicCompareExchangeIndexed { .. }
                | Op::AtomicIndexed { .. }
                | Op::AtomicCompareExchangeIndexed { .. }
                | Op::StoreIndexed { .. } => return false,
                Op::Store(sp, ..) if !matches!(sp, Space::Private(_)) => return false,
                _ => {}
            },
        }
    }
    true
}

/// `s_sendmsg` id of GS_ALLOC_REQ (GFX11+).
const MSG_GS_ALLOC_REQ: u16 = 9;
/// `m0`.
const M0: u8 = 125;
/// Export targets.
const TGT_MRTZ: u8 = 8;
/// GFX10.3's NULL target: no data, only `DONE` and the valid mask.
const TGT_NULL: u8 = 9;
const TGT_POS0: u8 = 12;
const TGT_PRIM: u8 = 20;
/// GFX10.3 parameter exports (`PARAM0..31`).
const TGT_PARAM0: u8 = 32;
/// `VSRC` of `v_interp_mov_f32` selecting P0 (the provoking vertex).
const VINTRP_P0: u32 = 2;

fn unsup<T>(s: impl Into<String>) -> Result<T, Error> {
    Err(Error::Unsupported(s.into()))
}

fn count_uses(r: &[Node], uses: &mut HashMap<ValueId, usize>) {
    for n in r {
        match n {
            Node::Inst(i) => {
                for o in i.op.operands() {
                    *uses.entry(o).or_default() += 1;
                }
            }
            Node::If { cond, then, els, .. } => {
                *uses.entry(*cond).or_default() += 1;
                count_uses(then, uses);
                count_uses(els, uses);
            }
            Node::Loop { inits, body, .. } => {
                for v in inits {
                    *uses.entry(*v).or_default() += 1;
                }
                count_uses(body, uses);
            }
        }
    }
}

/// Per value: uses as a Load/Store/Atomic offset, and extracts of
/// component k (bit mask).
fn scan_special(r: &Region, off_uses: &mut HashMap<ValueId, usize>, extracts: &mut HashMap<ValueId, (usize, u8)>) {
    for n in r {
        match n {
            Node::Inst(i) => match &i.op {
                Op::Load(Space::Buffer { .. } | Space::Push | Space::Workgroup, o)
                | Op::Store(Space::Buffer { .. } | Space::Workgroup, o, _)
                | Op::Atomic(_, Space::Buffer { .. } | Space::Workgroup, o, _)
                | Op::AtomicCompareExchange(Space::Buffer { .. } | Space::Workgroup, o, _, _)
                | Op::LoadIndexed { offset: o, .. }
                | Op::StoreIndexed { offset: o, .. }
                | Op::AtomicIndexed { offset: o, .. }
                | Op::AtomicCompareExchangeIndexed { offset: o, .. } => {
                    *off_uses.entry(*o).or_default() += 1
                }
                Op::Extract(a, k) => {
                    let e = extracts.entry(*a).or_default();
                    e.0 += 1;
                    e.1 |= 1 << k;
                }
                _ => {}
            },
            Node::If { then, els, .. } => {
                scan_special(then, off_uses, extracts);
                scan_special(els, off_uses, extracts);
            }
            Node::Loop { body, .. } => scan_special(body, off_uses, extracts),
        }
    }
}

fn collect_defs<'r>(r: &'r Region, out: &mut Vec<&'r Inst>) {
    for n in r {
        match n {
            Node::Inst(i) => out.push(i),
            Node::If { then, els, .. } => {
                collect_defs(then, out);
                collect_defs(els, out);
            }
            Node::Loop { body, .. } => collect_defs(body, out),
        }
    }
}

/// True if `r` contains a `return`, or a `break`/`continue` of the loop it
/// sits in (not of a nested loop).
fn leaves(r: &[Node]) -> bool {
    r.iter().any(|n| match n {
        Node::Inst(i) => matches!(i.op, Op::Return | Op::Break(_) | Op::Continue(_)),
        Node::If { then, els, .. } => leaves(then) || leaves(els),
        Node::Loop { body, .. } => contains_return(body),
    })
}

fn contains_return(r: &[Node]) -> bool {
    r.iter().any(|n| match n {
        Node::Inst(i) => matches!(i.op, Op::Return),
        Node::If { then, els, .. } => contains_return(then) || contains_return(els),
        Node::Loop { body, .. } => contains_return(body),
    })
}

fn region_any(r: &[Node], f: &dyn Fn(&Op) -> bool) -> bool {
    r.iter().any(|n| match n {
        Node::Inst(i) => f(&i.op),
        Node::If { then, els, .. } => region_any(then, f) || region_any(els, f),
        Node::Loop { body, .. } => region_any(body, f),
    })
}

fn region_visit(r: &Region, f: &mut dyn FnMut(&Inst)) {
    for n in r {
        match n {
            Node::Inst(i) => f(i),
            Node::If { then, els, .. } => {
                region_visit(then, f);
                region_visit(els, f);
            }
            Node::Loop { body, .. } => region_visit(body, f),
        }
    }
}

/// Position of the node being selected: the nodes after it in an enclosing
/// region, or an enclosing loop's body with the values defined in it.
enum Ctx<'a> {
    Rest(&'a [Node]),
    Loop { body: &'a Region, defined: HashSet<ValueId> },
}

/// Values defined anywhere in `r` (instruction results, `if` results,
/// loop parameters and results).
fn defs_in(r: &[Node], out: &mut HashSet<ValueId>) {
    for n in r {
        match n {
            Node::Inst(i) => out.extend(i.result),
            Node::If { then, els, results, .. } => {
                out.extend(results.iter().copied());
                defs_in(then, out);
                defs_in(els, out);
            }
            Node::Loop { params, body, results, .. } => {
                out.extend(params.iter().copied());
                out.extend(results.iter().copied());
                defs_in(body, out);
            }
        }
    }
}

/// The value lists of the `break`s that leave the loop whose body is `r`
/// (not those of nested loops).
fn breaks<'r>(r: &'r [Node], out: &mut Vec<&'r Vec<ValueId>>) {
    for n in r {
        match n {
            Node::Inst(Inst { op: Op::Break(v), .. }) => out.push(v),
            Node::Inst(_) | Node::Loop { .. } => {}
            Node::If { then, els, .. } => {
                breaks(then, out);
                breaks(els, out);
            }
        }
    }
}

/// The `k`-th value a region's final `yield` passes, if it ends in one.
fn yielded(r: &Region, k: usize) -> Option<ValueId> {
    match r.last() {
        Some(Node::Inst(Inst { op: Op::Yield(vals), .. })) => vals.get(k).copied(),
        _ => None,
    }
}

/// Convert raw IEEE-754 `f32` bits to `f16` using round-toward-zero (matching `V_CVT_PK_RTZ_F16_F32`).
fn f32_to_f16_rtz(bits: u32) -> u16 {
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x7f_ffff;
    if exp == 0xff {
        return if frac != 0 { sign | 0x7e00 } else { sign | 0x7c00 };
    }
    let exp16 = exp - 127 + 15;
    if exp16 >= 31 {
        return sign | 0x7bff;
    }
    if exp16 <= 0 {
        if exp16 < -10 {
            return sign;
        }
        let mant = (frac | 0x80_0000) >> (14 - exp16);
        return sign | (mant as u16);
    }
    sign | ((exp16 as u16) << 10) | ((frac >> 13) as u16)
}

/// Inline constant or not.
fn inline(bits: u32) -> bool {
    crate::asm::inline_const(bits).is_some()
}

impl<'a> Isel<'a> {
    #[allow(dead_code)]
    pub fn new(f: &'a Function, u: &'a Uniformity, abi: &'a Abi, fp16_export_mask: u8) -> Self {
        Self::new_with_options(f, u, abi, fp16_export_mask, false, false)
    }

    pub fn enable_stream_nt_buffers(&mut self) {
        self.stream_nt_buffers = compute_stream_nt_buffers(self.f);
    }

    pub fn new_with_options(
        f: &'a Function,
        u: &'a Uniformity,
        abi: &'a Abi,
        fp16_export_mask: u8,
        ps_wave64: bool,
        ps_fma_mix: bool,
    ) -> Self {
        Self::new_with_options_and_mrt(f, u, abi, fp16_export_mask, ps_wave64, ps_fma_mix, [0, 1, 2, 3])
    }

    pub fn new_with_options_and_mrt(
        f: &'a Function,
        u: &'a Uniformity,
        abi: &'a Abi,
        fp16_export_mask: u8,
        ps_wave64: bool,
        ps_fma_mix: bool,
        mrt_remap: [u8; 4],
    ) -> Self {
        let mut uses = HashMap::new();
        count_uses(&f.body, &mut uses);
        let (mut off_uses, mut extracts) = (HashMap::new(), HashMap::new());
        scan_special(&f.body, &mut off_uses, &mut extracts);
        let mut consts = HashSet::new();
        let mut defs = vec![];
        collect_defs(&f.body, &mut defs);
        for i in &defs {
            if let (Op::Const(_), Some(r)) = (&i.op, i.result) {
                consts.insert(r);
            }
        }
        let written = defs
            .iter()
            .filter_map(|i| match &i.op {
                Op::Store(sp, ..) | Op::Atomic(_, sp, ..) | Op::AtomicCompareExchange(sp, ..) => Some(*sp),
                _ => None,
            })
            .collect();
        let mut addr_only = HashSet::new();
        let mut builtin_comps = HashMap::new();
        for i in &defs {
            let Some(r) = i.result else { continue };
            let n = uses.get(&r).copied().unwrap_or(0);
            match &i.op {
                Op::Bin(BinOp::IAdd, a, b) if n > 0 && off_uses.get(&r) == Some(&n) => {
                    let fits = |c: &ValueId| {
                        defs.iter().any(|d| d.result == Some(*c) && matches!(d.op, Op::Const(k) if (k as i32).abs() < (1 << 23)))
                    };
                    if (fits(b) && !consts.contains(a)) || (fits(a) && !consts.contains(b)) {
                        addr_only.insert(r);
                    }
                }
                Op::Builtin(_) => {
                    if let Some((k, mask)) = extracts.get(&r) {
                        if *k == n {
                            builtin_comps.insert(r, *mask);
                        }
                    }
                }
                _ => {}
            }
        }
        // Fragment input VGPRs: perspective centre barycentrics always (the
        // hardware wants one interpolation mode on), then what is read.
        let mut ps_input_ena = 0;
        if f.stage == Stage::Fragment {
            ps_input_ena = crate::ps_input::PERSP_CENTER;
            if f.inputs.iter().any(|i| i.interp == Interp::NoPerspective) {
                ps_input_ena |= crate::ps_input::LINEAR_CENTER;
            }
            for i in &defs {
                match (&i.op, i.result) {
                    (Op::Builtin(Builtin::FragCoord), Some(r)) => {
                        let m = builtin_comps.get(&r).copied().unwrap_or(15) as u32;
                        ps_input_ena |= (m & 15) << 8;
                    }
                    (Op::ImageLoad { dim, .. }, _) if dim.is_subpass() => {
                        ps_input_ena |= crate::ps_input::POS_X_FLOAT | crate::ps_input::POS_Y_FLOAT;
                    }
                    (Op::Builtin(Builtin::FrontFacing), _) => ps_input_ena |= crate::ps_input::FRONT_FACE,
                    _ => {}
                }
            }
        }
        let has_demote = region_any(&f.body, &|op| matches!(op, Op::Discard | Op::Demote));
        let has_mem_barrier = region_any(&f.body, &|op| matches!(op, Op::MemoryBarrier));
        let needs_wqm = f.stage == Stage::Fragment
            && region_any(&f.body, &|op| {
                matches!(
                    op,
                    Op::Deriv(..)
                        | Op::ImageSample { .. }
                        | Op::ImageSampleBias { .. }
                        | Op::ImageSampleIndexed { lod: None, dref: None, .. }
                        | Op::ImageSampleIndexed { bias: Some(_), .. }
                )
            });
        let ps_primitive_id = f.stage == Stage::Fragment
            && region_any(&f.body, &|op| matches!(op, Op::Builtin(Builtin::PrimitiveId)));
        let simple_ps_return = fragment_is_straight_line_pure(f);
        let mut fused_ps_export_inputs: HashMap<usize, usize> = HashMap::new();
        let mut fused_ps_outputs: HashSet<usize> = HashSet::new();
        let mut fused_ps_loads: HashSet<ValueId> = HashSet::new();
        let mut constructs: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
        let mut skipped_constructs: HashSet<ValueId> = HashSet::new();
        let mut fused_fp16_exprs: HashMap<ValueId, (FmaMixTerm, FmaMixTerm, FmaMixTerm)> = HashMap::new();
        let mut skipped_fma_mix_vals: HashSet<ValueId> = HashSet::new();
        if simple_ps_return && f.stage == Stage::Fragment && fp16_export_mask != 0 {
            let mut input_load_counts: HashMap<u32, usize> = HashMap::new();
            let mut input_load_defs: HashMap<ValueId, (u32, ValueId)> = HashMap::new();
            let mut construct_defs: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
            let mut export_nodes: Vec<&Vec<ValueId>> = vec![];
            for node in &f.body {
                if let Node::Inst(inst) = node {
                    match &inst.op {
                        Op::Load(Space::Input(k), off) => {
                            *input_load_counts.entry(*k).or_default() += 1;
                            if let Some(r) = inst.result {
                                input_load_defs.insert(r, (*k, *off));
                            }
                        }
                        Op::Construct(parts) if inst.result.is_some() => {
                            let r = inst.result.unwrap();
                            if f.ty(r).scalar() == Scalar::F32
                                && parts.iter().all(|p| f.ty(*p).comps() == 1)
                            {
                                construct_defs.insert(r, parts.clone());
                            }
                        }
                        Op::Export(vals) => export_nodes.push(vals),
                        _ => {}
                    }
                }
            }
            let zero_consts: HashSet<ValueId> = defs
                .iter()
                .filter_map(|i| match (i.op.clone(), i.result) {
                    (Op::Const(0), Some(r)) => Some(r),
                    _ => None,
                })
                .collect();
            if export_nodes.len() == 1 && export_nodes[0].len() == f.outputs.len() {
                for (out_idx, &val_id) in export_nodes[0].iter().enumerate() {
                    let out = f.outputs[out_idx];
                    let OutputKind::Location(loc) = out.kind else { continue };
                    let Some(phys) = phys_export_slot(mrt_remap, loc) else { continue };
                    if (fp16_export_mask & (1u8 << phys)) == 0
                        || out.ty.scalar() != Scalar::F32
                    {
                        continue;
                    }
                    if ps_fma_mix && !ps_primitive_id && out.ty == Ty::V(Scalar::F32, 4) {
                        if let Some(&(inp_k, off)) = input_load_defs.get(&val_id) {
                            if zero_consts.contains(&off)
                                && uses.get(&val_id) == Some(&1)
                                && input_load_counts.get(&inp_k) == Some(&1)
                            {
                                let inp_idx = inp_k as usize;
                                if let Some(inp) = f.inputs.get(inp_idx) {
                                    if inp.ty == Ty::V(Scalar::F32, 4)
                                        && inp.interp != Interp::Flat
                                        && !fused_ps_export_inputs.contains_key(&inp_idx)
                                    {
                                        fused_ps_export_inputs.insert(inp_idx, out_idx);
                                        fused_ps_outputs.insert(out_idx);
                                        fused_ps_loads.insert(val_id);
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    if uses.get(&val_id) == Some(&1) {
                        if let Some(parts) = construct_defs.get(&val_id) {
                            constructs.insert(val_id, parts.clone());
                            skipped_constructs.insert(val_id);
                        }
                    }
                }
            }
            if ps_fma_mix && !constructs.is_empty() {
                let defs_by_res: HashMap<ValueId, &Inst> =
                    defs.iter().filter_map(|i| i.result.map(|r| (r, *i))).collect();
                for parts in constructs.values() {
                    for &p in parts {
                        if uses.get(&p) != Some(&1)
                            || f.ty(p) != Ty::F32
                            || skipped_fma_mix_vals.contains(&p)
                        {
                            continue;
                        }
                        let Some(inst) = defs_by_res.get(&p) else { continue };
                        match &inst.op {
                            Op::Fma(a, b, c)
                                if f.ty(*a) == Ty::F32
                                    && f.ty(*b) == Ty::F32
                                    && f.ty(*c) == Ty::F32 =>
                            {
                                fused_fp16_exprs.insert(
                                    p,
                                    (FmaMixTerm::Val(*a), FmaMixTerm::Val(*b), FmaMixTerm::Val(*c)),
                                );
                                skipped_fma_mix_vals.insert(p);
                            }
                            Op::Bin(BinOp::FAdd, x, y)
                                if f.ty(*x) == Ty::F32 && f.ty(*y) == Ty::F32 =>
                            {
                                let match_mul = |m_id: ValueId, other: ValueId| -> Option<(ValueId, ValueId, ValueId)> {
                                    if uses.get(&m_id) == Some(&1)
                                        && !skipped_fma_mix_vals.contains(&m_id)
                                        && f.ty(m_id) == Ty::F32
                                    {
                                        if let Some(m_inst) = defs_by_res.get(&m_id) {
                                            if let Op::Bin(BinOp::FMul, a, b) = &m_inst.op {
                                                if f.ty(*a) == Ty::F32 && f.ty(*b) == Ty::F32 {
                                                    return Some((*a, *b, other));
                                                }
                                            }
                                        }
                                    }
                                    None
                                };
                                if let Some((a, b, c)) = match_mul(*x, *y) {
                                    fused_fp16_exprs.insert(
                                        p,
                                        (FmaMixTerm::Val(a), FmaMixTerm::Val(b), FmaMixTerm::Val(c)),
                                    );
                                    skipped_fma_mix_vals.insert(p);
                                    skipped_fma_mix_vals.insert(*x);
                                } else if let Some((a, b, c)) = match_mul(*y, *x) {
                                    fused_fp16_exprs.insert(
                                        p,
                                        (FmaMixTerm::Val(a), FmaMixTerm::Val(b), FmaMixTerm::Val(c)),
                                    );
                                    skipped_fma_mix_vals.insert(p);
                                    skipped_fma_mix_vals.insert(*y);
                                } else {
                                    fused_fp16_exprs.insert(
                                        p,
                                        (FmaMixTerm::Val(*x), FmaMixTerm::One, FmaMixTerm::Val(*y)),
                                    );
                                    skipped_fma_mix_vals.insert(p);
                                }
                            }
                            Op::Bin(BinOp::FMul, a, b)
                                if f.ty(*a) == Ty::F32 && f.ty(*b) == Ty::F32 =>
                            {
                                fused_fp16_exprs.insert(
                                    p,
                                    (FmaMixTerm::Val(*a), FmaMixTerm::Val(*b), FmaMixTerm::Zero),
                                );
                                skipped_fma_mix_vals.insert(p);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        Isel {
            ps_input_ena,
            ps_primitive_id,
            prim_id_reg: None,
            exports: vec![],
            fp16_export_mask,
            mrt_remap,
            exp_regs: vec![],
            in_regs: vec![],
            buf_va_regs: HashMap::new(),
            buf_size_regs: HashMap::new(),
            img_rsrc_regs: HashMap::new(),
            samp_rsrc_regs: HashMap::new(),
            accel_rsrc_regs: HashMap::new(),
            aligned_pairs: HashMap::new(),
            coverage: 0,
            killed: 0,
            has_demote,
            needs_wqm,
            has_mem_barrier,
            robust_buffer_access: false,
            gfx10: false,
            lds_bytes: f.workgroup_bytes,
            ray_queries: HashMap::new(),
            rq_stack_base: HashMap::new(),
            rq_array_scratch: HashMap::new(),
            extra_scratch_dwords: 0,
            priv_slots: HashMap::new(),
            priv_scratch: HashMap::new(),
            fused_mul: HashMap::new(),
            smem_sgpr: HashMap::new(),
            smem_vec_sgpr: HashMap::new(),
            scalar_loop_depth: 0,
            hoisted_consts: HashMap::new(),
            skip_cmp_values: HashSet::new(),
            simple_ps_return,
            ps_wave64,
            fused_ps_export_inputs,
            fused_ps_outputs,
            fused_ps_loads,
            fused_fp16_exports: HashMap::new(),
            constructs,
            skipped_constructs,
            fused_fp16_exprs,
            skipped_fma_mix_vals,
            rt_fast_traversal: true,
            rt_wave23_opt: true,
            rt_wave24_opt: true,
            rt_wave27_opt: true,
            rt_wave31_bvh_spill: true,
            stream_nt_buffers: HashSet::new(),
            addr_only,
            builtin_comps,
            f,
            u,
            abi,
            mi: vec![],
            vregs: vec![],
            map: HashMap::new(),
            consts: HashMap::new(),
            consts64: HashMap::new(),
            uses,
            labels: 0,
            ret: 0,
            loops: vec![],
            yields: vec![],
            exec_live: true,
            tmp_ty: HashMap::new(),
            aliases: HashMap::new(),
            ctx: vec![],
            alias_root: HashMap::new(),
            written,
        }
    }

    pub(crate) fn vreg(&mut self, class: Class, size: u8) -> VR {
        self.vregs.push(VRegInfo { class, size });
        self.vregs.len() as VR - 1
    }

    pub(crate) fn label(&mut self) -> u32 {
        self.labels += 1;
        self.labels
    }

    pub(crate) fn salu(&mut self, name: &'static str, dst: O, src: Vec<O>) {
        // ENC_SOP1/SOP2 accepts at most one distinct 32-bit literal word.
        let mut lit: Option<u32> = None;
        let mut src2 = Vec::with_capacity(src.len());
        for s in src {
            match s {
                O::Imm(b) if !inline(b) => match lit {
                    None => {
                        lit = Some(b);
                        src2.push(s);
                    }
                    Some(l) if l == b => src2.push(s),
                    Some(_) => {
                        let t = self.vreg(Class::S, 1);
                        self.mi.push(MI::Salu { name: "S_MOV_B32", dst: O::R(t, 0), src: vec![s] });
                        src2.push(O::R(t, 0));
                    }
                },
                _ => src2.push(s),
            }
        }
        self.mi.push(MI::Salu { name, dst, src: src2 });
    }

    pub(crate) fn sopc(&mut self, name: &'static str, src: [O; 2]) {
        let mut s0 = src[0];
        let mut s1 = src[1];
        if let (O::Imm(b0), O::Imm(b1)) = (s0, s1) {
            if !inline(b0) && !inline(b1) && b0 != b1 {
                let t = self.vreg(Class::S, 1);
                self.mi.push(MI::Salu { name: "S_MOV_B32", dst: O::R(t, 0), src: vec![s1] });
                s1 = O::R(t, 0);
            }
        }
        let _ = &mut s0;
        self.mi.push(MI::Sopc { name, src: [s0, s1] });
    }

    fn is_scalar_bus_op(&self, o: &O) -> bool {
        match o {
            O::Imm(b) => !inline(*b),
            O::PS(_) | O::Exec | O::Vcc => true,
            O::R(vr, _) => self.vregs[*vr as usize].class == Class::S,
            O::PV(_) => false,
        }
    }

    fn is_vgpr_operand(&self, o: &O) -> bool {
        match o {
            O::PV(_) => true,
            O::R(vr, _) => self.vregs[*vr as usize].class == Class::V,
            _ => false,
        }
    }

    fn is_nonlit_sgpr(&self, o: &O) -> bool {
        match o {
            O::PS(_) => true,
            O::R(vr, _) => self.vregs[*vr as usize].class == Class::S,
            _ => false,
        }
    }

    fn fma_literal_pair_legal(&self, name: &str, sdst: Option<O>, src: &[O], neg: u8) -> bool {
        if name != "V_FMA_F32" || sdst.is_some() || neg != 0 || src.len() != 3 {
            return false;
        }
        let is_lit = |o: &O| matches!(o, O::Imm(b) if !inline(*b));
        let fmaak = is_lit(&src[2])
            && ((self.is_vgpr_operand(&src[0]) && self.is_nonlit_sgpr(&src[1]))
                || (self.is_vgpr_operand(&src[1]) && self.is_nonlit_sgpr(&src[0])));
        let fmamk = self.is_vgpr_operand(&src[2])
            && ((is_lit(&src[0]) && self.is_nonlit_sgpr(&src[1]))
                || (is_lit(&src[1]) && self.is_nonlit_sgpr(&src[0])));
        fmaak || fmamk
    }

    fn is_scalar_operand(&self, v: ValueId) -> bool {
        if self.consts.contains_key(&v) || self.smem_sgpr.contains_key(&v) {
            return true;
        }
        matches!(self.map.get(&v), Some((vr, _)) if self.vregs[*vr as usize].class == Class::S)
    }

    /// VALU op; materialises extra distinct literals (VOP3 takes one scalar constant bus entry).
    pub(crate) fn valu(&mut self, name: &'static str, dst: O, src: Vec<O>, neg: u8) {
        self.valu_sdst(name, dst, None, src, neg);
    }

    fn emit_pack_fp16_pair(&mut self, dst: O, a: O, b: O) {
        if let (O::Imm(ab), O::Imm(bb)) = (a, b) {
            let packed = u32::from(f32_to_f16_rtz(ab)) | (u32::from(f32_to_f16_rtz(bb)) << 16);
            self.valu("V_MOV_B32", dst, vec![O::Imm(packed)], 0);
        } else {
            self.valu("V_CVT_PK_RTZ_F16_F32", dst, vec![a, b], 0);
        }
    }

    fn emit_fma_mix_f16(&mut self, hi: bool, dst: O, src0: O, src1: O, src2: O) {
        let mut bus_used: Option<O> = None;
        let mut legal = [O::Imm(0); 3];
        for (idx, s) in [src0, src1, src2].into_iter().enumerate() {
            if self.is_scalar_bus_op(&s) {
                match bus_used {
                    None => {
                        bus_used = Some(s);
                        legal[idx] = s;
                    }
                    Some(prev) if prev == s => legal[idx] = s,
                    Some(_) => {
                        let t = self.vreg(Class::V, 1);
                        self.mi.push(MI::Valu {
                            name: "V_MOV_B32",
                            dst: O::R(t, 0),
                            sdst: None,
                            src: vec![s],
                            neg: 0,
                        });
                        legal[idx] = O::R(t, 0);
                    }
                }
            } else {
                legal[idx] = s;
            }
        }
        self.mi.push(MI::FmaMixF16 {
            hi,
            vdst: dst,
            src0: legal[0],
            src1: legal[1],
            src2: legal[2],
        });
    }

    fn resolve_fma_mix_term(&mut self, term: FmaMixTerm) -> Result<O, Error> {
        match term {
            FmaMixTerm::Val(v) => self.src(v, 0),
            FmaMixTerm::Zero => Ok(O::Imm(0)),
            FmaMixTerm::One => Ok(O::Imm(1.0f32.to_bits())),
        }
    }

    fn emit_pack_fp16_pair_vals(
        &mut self,
        dst: O,
        lo: Option<ValueId>,
        lo_default: u32,
        hi: Option<ValueId>,
        hi_default: u32,
    ) -> Result<(), Error> {
        let lo_expr = lo.and_then(|v| self.fused_fp16_exprs.get(&v).copied());
        let hi_expr = hi.and_then(|v| self.fused_fp16_exprs.get(&v).copied());
        if lo_expr.is_none() && hi_expr.is_none() {
            let s_lo = match lo {
                Some(v) => self.src(v, 0)?,
                None => O::Imm(lo_default),
            };
            let s_hi = match hi {
                Some(v) => self.src(v, 0)?,
                None => O::Imm(hi_default),
            };
            self.emit_pack_fp16_pair(dst, s_lo, s_hi);
            return Ok(());
        }
        if let Some((t0, t1, t2)) = lo_expr {
            let s0 = self.resolve_fma_mix_term(t0)?;
            let s1 = self.resolve_fma_mix_term(t1)?;
            let s2 = self.resolve_fma_mix_term(t2)?;
            self.emit_fma_mix_f16(false, dst, s0, s1, s2);
        } else {
            let s_lo = match lo {
                Some(v) => self.src(v, 0)?,
                None => O::Imm(lo_default),
            };
            if let O::Imm(lb) = s_lo {
                self.valu("V_MOV_B32", dst, vec![O::Imm(u32::from(f32_to_f16_rtz(lb)))], 0);
            } else {
                self.emit_fma_mix_f16(false, dst, s_lo, O::Imm(1.0f32.to_bits()), O::Imm(0));
            }
        }
        if let Some((t0, t1, t2)) = hi_expr {
            let s0 = self.resolve_fma_mix_term(t0)?;
            let s1 = self.resolve_fma_mix_term(t1)?;
            let s2 = self.resolve_fma_mix_term(t2)?;
            self.emit_fma_mix_f16(true, dst, s0, s1, s2);
        } else {
            let s_hi = match hi {
                Some(v) => self.src(v, 0)?,
                None => O::Imm(hi_default),
            };
            self.emit_fma_mix_f16(true, dst, s_hi, O::Imm(1.0f32.to_bits()), O::Imm(0));
        }
        Ok(())
    }

    /// VALU op with optional scalar destination (`VOP3_SDST_ENC`), materialising extra scalars/literals.
    pub(crate) fn valu_sdst(&mut self, name: &'static str, dst: O, sdst: Option<O>, src: Vec<O>, neg: u8) {
        if self.fma_literal_pair_legal(name, sdst, &src, neg) {
            self.mi.push(MI::Valu { name, dst, sdst, src, neg });
            return;
        }
        let reserve_last = matches!(
            name,
            "V_CNDMASK_B32" | "V_ADD_CO_CI_U32" | "V_SUB_CO_CI_U32"
        ) && src.len() >= 3 && self.is_scalar_bus_op(&src[src.len() - 1]);
        let mut bus_used: Option<O> = if reserve_last { Some(src[src.len() - 1]) } else { None };
        let mut src2 = Vec::with_capacity(src.len());
        let last_idx = src.len().saturating_sub(1);
        for (idx, s) in src.into_iter().enumerate() {
            if reserve_last && idx == last_idx {
                src2.push(s);
                continue;
            }
            if self.is_scalar_bus_op(&s) {
                match bus_used {
                    None => {
                        bus_used = Some(s);
                        src2.push(s);
                    }
                    Some(prev) if prev == s => src2.push(s),
                    Some(_) => {
                        let t = self.vreg(Class::V, 1);
                        self.mi.push(MI::Valu { name: "V_MOV_B32", dst: O::R(t, 0), sdst: None, src: vec![s], neg: 0 });
                        src2.push(O::R(t, 0));
                    }
                }
            } else {
                src2.push(s);
            }
        }
        self.mi.push(MI::Valu { name, dst, sdst, src: src2, neg });
    }

    /// Number of 32-bit VGPR/dword slots occupied by `ty`.
    pub(crate) fn dwords(ty: Ty) -> u8 {
        if ty.scalar() == Scalar::I64 {
            2 * ty.comps() as u8
        } else {
            ty.comps() as u8
        }
    }

    pub(crate) fn ty(&self, v: ValueId) -> Ty {
        match self.tmp_ty.get(&v) {
            Some(t) => *t,
            None => self.f.ty(v),
        }
    }

    /// Operand for component `c` of value `v`.
    pub(crate) fn src(&self, v: ValueId, c: u8) -> Result<O, Error> {
        if let Some(b) = self.consts64.get(&v) {
            return Ok(O::Imm(if c == 0 { *b as u32 } else { (*b >> 32) as u32 }));
        }
        if let Some(b) = self.consts.get(&v) {
            if c == 0 && self.scalar_loop_depth > 0 && self.ty(v) == Ty::F32 {
                if let Some(&hoisted) = self.hoisted_consts.get(b) {
                    return Ok(hoisted);
                }
            }
            return Ok(O::Imm(if self.ty(v) == Ty::BOOL { if *b != 0 { u32::MAX } else { 0 } } else { *b }));
        }
        match self.map.get(&v) {
            Some((r, o)) => Ok(O::R(*r, o + c)),
            None => Err(Error::Internal(format!("{v} has no register"))),
        }
    }

    /// A VGPR group holding all of `v` contiguously (copying if needed).
    fn vgroup(&mut self, v: ValueId) -> Result<O, Error> {
        if self.ty(v).scalar() == Scalar::Bool {
            return unsup("bool vector data");
        }
        if let (Some((r, o)), None, None) = (self.map.get(&v).copied(), self.consts.get(&v), self.consts64.get(&v)) {
            if self.vregs[r as usize].class == Class::V {
                return Ok(O::R(r, o));
            }
        }
        let n = Self::dwords(self.ty(v));
        let g = self.vreg(Class::V, n);
        for c in 0..n {
            let s = self.src(v, c)?;
            self.valu("V_MOV_B32", O::R(g, c), vec![s], 0);
        }
        Ok(O::R(g, 0))
    }

    pub(crate) fn def_v(&mut self, v: ValueId) -> VR {
        let n = Self::dwords(self.ty(v));
        let r = self.vreg(Class::V, n);
        self.map.insert(v, (r, 0));
        r
    }

    pub(crate) fn def_s(&mut self, v: ValueId) -> VR {
        let r = self.vreg(Class::S, 1);
        self.map.insert(v, (r, 0));
        r
    }

    pub(crate) fn def_s_n(&mut self, v: ValueId) -> VR {
        let n = Self::dwords(self.ty(v));
        let r = self.vreg(Class::S, n);
        self.map.insert(v, (r, 0));
        r
    }

    /// Allocate the register for a value written in several places (if
    /// results, loop parameters and results).
    fn def_slot(&mut self, v: ValueId) {
        if self.ty(v).scalar() == Scalar::Bool {
            self.def_s_n(v);
        } else {
            self.def_v(v);
        }
    }

    fn alias(&mut self, base: ValueId, a: ValueId) {
        let root = self.alias_root.get(&base).copied().unwrap_or(base);
        self.alias_root.insert(a, root);
        self.aliases.entry(root).or_default().push(a);
    }

    /// `q`'s registers can be reused by a slot: its own VGPR group (not a
    /// constant, a component of something else, or aliased by another
    /// value), and every use of it is counted in `inside`.
    fn shareable(&self, q: ValueId) -> bool {
        if self.consts.contains_key(&q)
            || self.consts64.contains_key(&q)
            || self.ty(q).scalar() == Scalar::Bool
            || self.alias_root.contains_key(&q)
        {
            return false;
        }
        let Some(&(r, 0)) = self.map.get(&q) else { return false };
        let info = self.vregs[r as usize];
        if info.class != Class::V || info.size != Self::dwords(self.ty(q)) {
            return false;
        }
        true
    }

    /// Whether `q` (or an alias of it) may be read after the current node by
    /// the lanes running it: in the rest of each enclosing region, or (for a
    /// value from outside an enclosing loop) anywhere in that loop's body,
    /// which runs again. Sibling `if` arms run on other lanes and don't
    /// count. `also` is one more region to search (a loop's own body).
    fn live_after(&self, q: ValueId, also: Option<&Region>) -> bool {
        let group: Vec<ValueId> = std::iter::once(q).chain(self.aliases.get(&q).cloned().unwrap_or_default()).collect();
        let used = |r: &[Node]| {
            let mut u = HashMap::new();
            count_uses(r, &mut u);
            group.iter().any(|v| u.contains_key(v))
        };
        if also.map_or(false, |b| used(b)) {
            return true;
        }
        self.ctx.iter().any(|c| match c {
            Ctx::Rest(r) => used(r),
            Ctx::Loop { body, defined } => !defined.contains(&q) && used(body),
        })
    }

    /// Copy `src` into `dst` for each pair, as one parallel copy: a source
    /// whose registers an earlier copy of the batch overwrites is saved to
    /// a temporary first; copies onto the same register are dropped.
    fn parallel_copy(&mut self, pairs: &[(ValueId, ValueId)]) -> Result<(), Error> {
        let regs_of = |s: &Self, v: ValueId| -> Vec<(VR, u8)> {
            match (s.consts.get(&v).is_some() || s.consts64.contains_key(&v), s.map.get(&v)) {
                (false, Some(&(r, o))) => (0..Self::dwords(s.ty(v))).map(|c| (r, o + c)).collect(),
                _ => vec![],
            }
        };
        let mut srcs: Vec<ValueId> = pairs.iter().map(|p| p.1).collect();
        for (k, (_, src)) in pairs.iter().enumerate() {
            let sr = regs_of(self, *src);
            let clobbered = pairs[..k].iter().any(|(d, s2)| {
                *s2 != *src && regs_of(self, *d).iter().any(|x| sr.contains(x))
            });
            if clobbered {
                let n = Self::dwords(self.ty(*src));
                let dst_vr = self.map[&pairs[k].0].0;
                let dst_class = self.vregs[dst_vr as usize].class;
                if self.ty(*src).scalar() == Scalar::Bool {
                    let t = self.vreg(Class::S, n);
                    for c in 0..n {
                        let s = self.src(*src, c)?;
                        self.salu("S_MOV_B32", O::R(t, c), vec![s]);
                    }
                    let tv = ValueId(u32::MAX - k as u32);
                    self.map.insert(tv, (t, 0));
                    self.tmp_ty.insert(tv, self.ty(*src));
                    srcs[k] = tv;
                } else if dst_class == Class::S && n == 1 {
                    let t = self.vreg(Class::S, 1);
                    let s = self.in_sgpr(*src)?;
                    self.salu("S_MOV_B32", O::R(t, 0), vec![s]);
                    let tv = ValueId(u32::MAX - k as u32);
                    self.map.insert(tv, (t, 0));
                    self.tmp_ty.insert(tv, self.ty(*src));
                    srcs[k] = tv;
                } else {
                    let t = self.vreg(Class::V, n);
                    for c in 0..n {
                        let s = self.src(*src, c)?;
                        self.valu("V_MOV_B32", O::R(t, c), vec![s], 0);
                    }
                    // A fresh value standing for the saved copy.
                    let tv = ValueId(u32::MAX - k as u32);
                    self.map.insert(tv, (t, 0));
                    self.tmp_ty.insert(tv, self.ty(*src));
                    srcs[k] = tv;
                }
            }
        }
        for ((dst, _), src) in pairs.iter().zip(srcs) {
            self.copy_into(*dst, src)?;
        }
        Ok(())
    }

    /// Write `src` into `dst`'s register(s) for the active lanes only.
    fn copy_into(&mut self, dst: ValueId, src: ValueId) -> Result<(), Error> {
        let (d, o) = self.map[&dst];
        if self.ty(dst).scalar() == Scalar::Bool {
            // SALU writes ignore EXEC: d = (d & !exec) | (s & exec).
            for c in 0..Self::dwords(self.ty(dst)) {
                let s = self.src(src, c)?;
                let dc = O::R(d, o + c);
                self.salu("S_AND_NOT1_B32", dc, vec![dc, O::Exec]);
                match s {
                    O::Imm(0) => {}
                    O::Imm(_) => self.salu("S_OR_B32", dc, vec![dc, O::Exec]),
                    _ => {
                        let t = self.vreg(Class::S, 1);
                        self.salu("S_AND_B32", O::R(t, 0), vec![s, O::Exec]);
                        self.salu("S_OR_B32", dc, vec![dc, O::R(t, 0)]);
                    }
                }
            }
            return Ok(());
        }
        if self.vregs[d as usize].class == Class::S {
            let s = self.in_sgpr(src)?;
            if s != O::R(d, 0) {
                self.salu("S_MOV_B32", O::R(d, 0), vec![s]);
            }
            return Ok(());
        }
        for c in 0..Self::dwords(self.ty(dst)) {
            let s = self.src(src, c)?;
            if s != O::R(d, o + c) {
                self.valu("V_MOV_B32", O::R(d, o + c), vec![s], 0);
            }
        }
        Ok(())
    }

    /// The immediate offset range of global (and scratch) accesses:
    /// 24-bit signed on GFX12, 12-bit signed on GFX10.3.
    fn global_ioff_fits(&self, k: i32) -> bool {
        if self.gfx10 {
            (-2048..=2047).contains(&k)
        } else {
            (-(1 << 23)..(1 << 23)).contains(&k)
        }
    }

    /// Buffer address: (vaddr, immediate offset). An offset past the
    /// target's immediate range is added in a VGPR instead.
    fn address(&mut self, off: ValueId) -> Result<(O, i32), Error> {
        let fits = |me: &Self, k: i32| me.global_ioff_fits(k);
        self.address_within(off, fits)
    }

    /// [`Self::address`] with the immediate range `fits` decides.
    fn address_within(&mut self, off: ValueId, fits: impl Fn(&Self, i32) -> bool) -> Result<(O, i32), Error> {
        if let Some(k) = self.consts.get(&off).copied() {
            if (k as i32) < (1 << 23) && (k as i32) >= -(1 << 23) {
                let z = self.vreg(Class::V, 1);
                if fits(self, k as i32) {
                    self.valu("V_MOV_B32", O::R(z, 0), vec![O::Imm(0)], 0);
                    return Ok((O::R(z, 0), k as i32));
                }
                self.valu("V_MOV_B32", O::R(z, 0), vec![O::Imm(k)], 0);
                return Ok((O::R(z, 0), 0));
            }
        }
        if let Some(Op::Bin(BinOp::IAdd, a, b)) = self.def_of(off) {
            for (x, y) in [(a, b), (b, a)] {
                if let (Some(k), false) = (self.consts.get(&y).copied(), self.consts.contains_key(&x)) {
                    if (k as i32).abs() < (1 << 23) {
                        let vx = self.in_vgpr(x)?;
                        if fits(self, k as i32) {
                            return Ok((vx, k as i32));
                        }
                        // `off` may be address-only (never materialised).
                        // A 32-bit add is exact here: `vx` is the 32-bit
                        // offset into a binding whose 64-bit base is SADDR
                        // (PhysicalGlobal addresses never come through
                        // address()), so it wraps as GIR's own 32-bit offset
                        // arithmetic does; only offset + k >= 4 GiB, past
                        // any binding, differs from the immediate form.
                        let t = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_ADD_NC_U32", t, vec![vx, O::Imm(k)], 0);
                        return Ok((t, 0));
                    }
                }
            }
        }
        Ok((self.in_vgpr(off)?, 0))
    }

    /// LDS address: (address VGPR, 16-bit immediate offset).
    fn ds_address(&mut self, off: ValueId) -> Result<(O, u16), Error> {
        let (a, k) = self.address_within(off, |_, k| (0..1 << 16).contains(&k))?;
        if (0..1 << 16).contains(&k) {
            return Ok((a, k as u16));
        }
        let t = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_ADD_NC_U32", t, vec![a, O::Imm(k as u32)], 0);
        Ok((t, 0))
    }

    fn def_of(&self, v: ValueId) -> Option<Op> {
        fn find(r: &Region, v: ValueId) -> Option<Op> {
            for n in r {
                match n {
                    Node::Inst(i) if i.result == Some(v) => return Some(i.op.clone()),
                    Node::Inst(_) => {}
                    Node::If { then, els, .. } => {
                        if let Some(o) = find(then, v).or_else(|| find(els, v)) {
                            return Some(o);
                        }
                    }
                    Node::Loop { body, .. } => {
                        if let Some(o) = find(body, v) {
                            return Some(o);
                        }
                    }
                }
            }
            None
        }
        find(&self.f.body, v)
    }

    fn saddr(&self, s: Space) -> Result<O, Error> {
        let user_pair = |base: u8| self.aligned_pairs.get(&base).copied().unwrap_or(O::PS(base));
        match s {
            Space::Buffer { set, binding } => {
                let idx = self
                    .abi
                    .buffers
                    .iter()
                    .position(|b| *b == (set, binding))
                    .ok_or_else(|| Error::Internal(format!("buffer ({set}, {binding}) not in the ABI")))?;
                if self.abi.descriptor_table {
                    self.buf_va_regs
                        .get(&idx)
                        .map(|&vr| O::R(vr, 0))
                        .ok_or_else(|| Error::Internal(format!("buffer ({set}, {binding}) descriptor not preloaded")))
                } else {
                    Ok(user_pair(self.abi.buffer_sgpr(idx)))
                }
            }
            Space::Push => self
                .abi
                .push_sgpr()
                .map(user_pair)
                .ok_or_else(|| Error::Internal("push load without a push block".into())),
            Space::Input(_) => unsup("stage inputs (vertex attributes, varyings) come with stage 7c-2"),
            other => unsup(format!("{other:?} memory in G3")),
        }
    }

    fn aligned_user_pair(&mut self, base_sgpr: u8) -> O {
        if base_sgpr % 2 == 0 {
            return O::PS(base_sgpr);
        }
        if let Some(&o) = self.aligned_pairs.get(&base_sgpr) {
            return o;
        }
        let vr = self.vreg(Class::S, 2);
        self.salu("S_MOV_B32", O::R(vr, 0), vec![O::PS(base_sgpr)]);
        self.salu("S_MOV_B32", O::R(vr, 1), vec![O::PS(base_sgpr + 1)]);
        let o = O::R(vr, 0);
        self.aligned_pairs.insert(base_sgpr, o);
        o
    }

    fn load_descriptor_table(&mut self) {
        if !self.abi.descriptor_table {
            for i in 0..self.abi.buffers.len() {
                let sg = self.abi.buffer_sgpr(i);
                self.aligned_user_pair(sg);
            }
        }
        if self.abi.inline_push_dwords == 0 {
            if let Some(p) = self.abi.push_sgpr() {
                self.aligned_user_pair(p);
            }
        }
        if let Some(vb) = self.abi.vertex_buffer_sgpr() {
            self.aligned_user_pair(vb);
        }
        if let Some(vt) = self.abi.vertex_table_sgpr() {
            self.aligned_user_pair(vt);
        }
        let Some(desc_sgpr) = self.abi.desc_table_sgpr() else { return; };
        let desc_base = self.aligned_user_pair(desc_sgpr);
        for i in 0..self.abi.buffers.len() {
            let vr = self.vreg(Class::S, 2);
            self.mi.push(MI::Smem {
                name: "S_LOAD_B64",
                sdst: O::R(vr, 0),
                sbase: desc_base,
                soff: None,
                ioff: self.abi.desc_buffer_offset(i) as i32,
            });
            self.buf_va_regs.insert(i, vr);
        }
        for i in 0..self.abi.images.len() {
            let vr = self.vreg(Class::S, 8);
            self.mi.push(MI::Smem {
                name: "S_LOAD_B256",
                sdst: O::R(vr, 0),
                sbase: desc_base,
                soff: None,
                ioff: self.abi.desc_image_offset(i) as i32,
            });
            self.img_rsrc_regs.insert(i, vr);
        }
        for i in 0..self.abi.samplers.len() {
            let vr = self.vreg(Class::S, 4);
            self.mi.push(MI::Smem {
                name: "S_LOAD_B128",
                sdst: O::R(vr, 0),
                sbase: desc_base,
                soff: None,
                ioff: self.abi.desc_sampler_offset(i) as i32,
            });
            self.samp_rsrc_regs.insert(i, vr);
        }
        for i in 0..self.abi.accel_structs.len() {
            let vr = self.vreg(Class::S, 4);
            self.mi.push(MI::Smem {
                name: "S_LOAD_B128",
                sdst: O::R(vr, 0),
                sbase: desc_base,
                soff: None,
                ioff: self.abi.desc_accel_offset(i) as i32,
            });
            self.accel_rsrc_regs.insert(i, vr);
        }
        if self.abi.buffer_sizes {
            for i in 0..self.abi.buffers.len() {
                let vr = self.vreg(Class::S, 1);
                self.mi.push(MI::Smem {
                    name: "S_LOAD_B32",
                    sdst: O::R(vr, 0),
                    sbase: desc_base,
                    soff: None,
                    ioff: self.abi.desc_buffer_size_offset(i) as i32,
                });
                self.buf_size_regs.insert(i, vr);
            }
        }
    }

    fn image_rsrc(&self, image: (u32, u32)) -> Result<O, Error> {
        let idx = self
            .abi
            .images
            .iter()
            .position(|b| *b == image)
            .ok_or_else(|| Error::Internal(format!("image {image:?} not in ABI")))?;
        self.img_rsrc_regs
            .get(&idx)
            .map(|&vr| O::R(vr, 0))
            .ok_or_else(|| Error::Internal(format!("image {image:?} descriptor not preloaded")))
    }

    fn sampler_rsrc(&self, sampler: (u32, u32)) -> Result<O, Error> {
        let idx = self
            .abi
            .samplers
            .iter()
            .position(|b| *b == sampler)
            .ok_or_else(|| Error::Internal(format!("sampler {sampler:?} not in ABI")))?;
        self.samp_rsrc_regs
            .get(&idx)
            .map(|&vr| O::R(vr, 0))
            .ok_or_else(|| Error::Internal(format!("sampler {sampler:?} descriptor not preloaded")))
    }

    fn emit_array_length(
        &mut self,
        set: u32,
        binding: u32,
        member_offset: u32,
        array_stride: u32,
        res: ValueId,
    ) -> Result<(), Error> {
        if array_stride == 0 {
            return Err(Error::Internal("ArrayLength stride must be non-zero".into()));
        }
        let idx = self
            .abi
            .buffers
            .iter()
            .position(|b| *b == (set, binding))
            .ok_or_else(|| Error::Internal(format!("buffer ({set}, {binding}) not in ABI")))?;
        let size_vr = self
            .buf_size_regs
            .get(&idx)
            .copied()
            .ok_or_else(|| Error::Internal(format!("buffer ({set}, {binding}) size not preloaded")))?;
        let size_s = O::R(size_vr, 0);
        let rem_s = if member_offset == 0 {
            size_s
        } else {
            let clamped = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_MAX_U32", clamped, vec![size_s, O::Imm(member_offset)]);
            let rem = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_SUB_CO_U32", rem, vec![clamped, O::Imm(member_offset)]);
            rem
        };
        if array_stride == 1 {
            let d = O::R(self.def_s(res), 0);
            self.salu("S_MOV_B32", d, vec![rem_s]);
        } else if array_stride.is_power_of_two() {
            let d = O::R(self.def_s(res), 0);
            self.salu("S_LSHR_B32", d, vec![rem_s, O::Imm(array_stride.trailing_zeros())]);
        } else {
            let d = O::R(self.def_v(res), 0);
            let rem_v = O::R(self.vreg(Class::V, 1), 0);
            let stride_v = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_MOV_B32", rem_v, vec![rem_s], 0);
            self.valu("V_MOV_B32", stride_v, vec![O::Imm(array_stride)], 0);
            self.idiv(BinOp::UDiv, d, rem_v, stride_v);
        }
        Ok(())
    }

    fn pack_vaddr(&mut self, args: &[O]) -> O {
        let va = self.vreg(Class::V, args.len() as u8);
        for (i, &arg) in args.iter().enumerate() {
            self.valu("V_MOV_B32", O::R(va, i as u8), vec![arg], 0);
        }
        O::R(va, 0)
    }

    fn sample_coord_dim(&mut self, coord: ValueId, dim: ImageDim) -> Result<(Vec<O>, u8), Error> {
        let needed = match dim {
            ImageDim::Dim1D => 1,
            ImageDim::Dim1DArray | ImageDim::Dim2D => 2,
            ImageDim::Dim3D | ImageDim::Dim2DArray | ImageDim::Cube => 3,
            ImageDim::CubeArray => 4,
            ImageDim::SubpassData | ImageDim::SubpassDataMs => {
                return unsup("SubpassData cannot be sampled");
            }
        };
        let coord_ty = self.ty(coord);
        if coord_ty.scalar() != atrium_gir::Scalar::F32 || coord_ty.comps() < needed {
            return Err(Error::Internal(format!(
                "sample coordinate {coord} has type {coord_ty} (< {needed} f32 components for {dim:?})"
            )));
        }
        match dim {
            ImageDim::Dim1D => Ok((vec![self.src(coord, 0)?], 0)),
            ImageDim::Dim1DArray => Ok((vec![self.src(coord, 0)?, self.src(coord, 1)?], 4)),
            ImageDim::Dim2D => Ok((vec![self.src(coord, 0)?, self.src(coord, 1)?], 1)),
            ImageDim::Dim3D => Ok((vec![self.src(coord, 0)?, self.src(coord, 1)?, self.src(coord, 2)?], 2)),
            ImageDim::Dim2DArray => Ok((vec![self.src(coord, 0)?, self.src(coord, 1)?, self.src(coord, 2)?], 5)),
            ImageDim::Cube | ImageDim::CubeArray => {
                // Move x/y/z into VGPRs so V_CUBE* never hits the VOP3 constant-bus limit.
                let mut xyz = [O::Imm(0); 3];
                for (i, slot) in xyz.iter_mut().enumerate() {
                    let s = self.src(coord, i as u8)?;
                    let vr = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_MOV_B32", vr, vec![s], 0);
                    *slot = vr;
                }
                let [rx, ry, rz] = xyz;
                let sc = O::R(self.vreg(Class::V, 1), 0);
                let tc = O::R(self.vreg(Class::V, 1), 0);
                let ma = O::R(self.vreg(Class::V, 1), 0);
                let face = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_CUBESC_F32", sc, vec![rx, ry, rz], 0);
                self.valu("V_CUBETC_F32", tc, vec![rx, ry, rz], 0);
                self.valu("V_CUBEMA_F32", ma, vec![rx, ry, rz], 0);
                self.valu("V_CUBEID_F32", face, vec![rx, ry, rz], 0);

                let abs_ma = O::R(self.vreg(Class::V, 1), 0);
                let rcp_ma = O::R(self.vreg(Class::V, 1), 0);
                let c15 = O::R(self.vreg(Class::V, 1), 0);
                let u = O::R(self.vreg(Class::V, 1), 0);
                let v = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", abs_ma, vec![O::Imm(0x7fff_ffff), ma], 0);
                self.valu("V_RCP_F32", rcp_ma, vec![abs_ma], 0);
                // GFX12 DIM=3 (SQ_RSRC_IMG_CUBE) maps [1.0, 2.0] face coords via sc/|2*ma| + 1.5.
                self.valu("V_MOV_B32", c15, vec![O::Imm(1.5f32.to_bits())], 0);
                self.valu("V_FMA_F32", u, vec![sc, rcp_ma, c15], 0);
                self.valu("V_FMA_F32", v, vec![tc, rcp_ma, c15], 0);
                let face_or_slice = if dim == ImageDim::CubeArray {
                    let layer_src = self.src(coord, 3)?;
                    let layer_vr = O::R(self.vreg(Class::V, 1), 0);
                    let layer_clamped = O::R(self.vreg(Class::V, 1), 0);
                    let layer_rnd = O::R(self.vreg(Class::V, 1), 0);
                    let c8 = O::R(self.vreg(Class::V, 1), 0);
                    let slice = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_MOV_B32", layer_vr, vec![layer_src], 0);
                    self.valu("V_MAX_NUM_F32", layer_clamped, vec![O::Imm(0), layer_vr], 0);
                    self.valu("V_RNDNE_F32", layer_rnd, vec![layer_clamped], 0);
                    // GFX12 DIM=3 (SQ_RSRC_IMG_CUBE) packs cube face into bits [2:0] (stride 8 slices per cube).
                    self.valu("V_MOV_B32", c8, vec![O::Imm(8.0f32.to_bits())], 0);
                    self.valu("V_FMA_F32", slice, vec![layer_rnd, c8, face], 0);
                    slice
                } else {
                    face
                };
                Ok((vec![u, v, face_or_slice], 3))
            }
            ImageDim::SubpassData | ImageDim::SubpassDataMs => {
                unsup("SubpassData cannot be sampled")
            }
        }
    }

    pub(crate) fn accel_rsrc(&self, accel: (u32, u32)) -> Result<O, Error> {
        let idx = self
            .abi
            .accel_structs
            .iter()
            .position(|b| *b == accel)
            .ok_or_else(|| Error::Internal(format!("accel {accel:?} not in ABI")))?;
        self.accel_rsrc_regs
            .get(&idx)
            .map(|&vr| O::R(vr, 0))
            .ok_or_else(|| Error::Internal(format!("accel {accel:?} descriptor not preloaded")))
    }

    fn mask_fragment_side_effect_start(&mut self) -> Option<VR> {
        if self.f.stage == Stage::Fragment && (self.has_demote || self.needs_wqm) {
            let save = self.vreg(Class::S, 1);
            self.salu("S_MOV_B32", O::R(save, 0), vec![O::Exec]);
            if self.needs_wqm {
                let cov = self.coverage;
                self.salu("S_AND_B32", O::Exec, vec![O::Exec, O::R(cov, 0)]);
            }
            if self.has_demote {
                let kil = self.killed;
                self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(kil, 0)]);
            }
            Some(save)
        } else {
            None
        }
    }

    fn mask_fragment_side_effect_end(&mut self, save: Option<VR>) {
        if let Some(s) = save {
            self.salu("S_MOV_B32", O::Exec, vec![O::R(s, 0)]);
        }
    }

    fn emit_buffer_bounds_mask(
        &mut self,
        set: u32,
        binding: u32,
        vaddr: O,
        ioff: i32,
        access_bytes: u32,
    ) -> Option<O> {
        let idx = self.abi.buffers.iter().position(|&(s, b)| s == set && b == binding)?;
        let sz_vr = *self.buf_size_regs.get(&idx)?;
        let eff_off = if ioff == 0 {
            vaddr
        } else {
            let t = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_ADD_NC_U32", t, vec![vaddr, O::Imm(ioff as u32)], 0);
            t
        };
        let end = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_ADD_NC_U32", end, vec![eff_off, O::Imm(access_bytes)], 0);
        let m1 = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_LT_U32", m1, vec![eff_off, end], 0);
        let m2 = O::R(self.vreg(Class::S, 1), 0);
        self.valu("V_CMP_GE_U32", m2, vec![O::R(sz_vr, 0), end], 0);
        let mask = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_AND_B32", mask, vec![m1, m2]);
        Some(mask)
    }

    fn inst(&mut self, i: &Inst) -> Result<(), Error> {
        let res = i.result;
        if res.map_or(false, |r| {
            self.addr_only.contains(&r)
                || self.skip_cmp_values.remove(&r)
                || self.skipped_fma_mix_vals.contains(&r)
        }) {
            return Ok(());
        }
        let rty = res.map(|r| self.ty(r));
        match &i.op {
            Op::Const(b) => {
                let norm = match rty {
                    Some(Ty::I8) => *b & 0xff,
                    Some(Ty::I16) => *b & 0xffff,
                    _ => *b,
                };
                self.consts.insert(res.unwrap(), norm);
            }
            Op::ConstI64(b) => {
                self.consts64.insert(res.unwrap(), *b);
            }
            Op::Un(o, a) if rty == Some(Ty::BOOL) => {
                debug_assert_eq!(*o, UnOp::Not);
                let s = self.src(*a, 0)?;
                let d = self.def_s(res.unwrap());
                self.salu("S_NOT_B32", O::R(d, 0), vec![s]);
            }
            Op::Un(o, a) if rty == Some(Ty::I64) => {
                let x0 = self.src(*a, 0)?;
                let x1 = self.src(*a, 1)?;
                let d = self.def_v(res.unwrap());
                match o {
                    UnOp::Not => {
                        self.valu("V_NOT_B32", O::R(d, 0), vec![x0], 0);
                        self.valu("V_NOT_B32", O::R(d, 1), vec![x1], 0);
                    }
                    UnOp::INeg => {
                        let c0 = O::R(self.vreg(Class::S, 1), 0);
                        let c1 = O::R(self.vreg(Class::S, 1), 0);
                        self.valu_sdst("V_SUB_CO_U32", O::R(d, 0), Some(c0), vec![O::Imm(0), x0], 0);
                        self.valu_sdst("V_SUB_CO_CI_U32", O::R(d, 1), Some(c1), vec![O::Imm(0), x1, c0], 0);
                    }
                    _ => return unsup(format!("64-bit unary {o:?}")),
                }
            }
            Op::Un(o, a) if matches!(rty, Some(Ty::I8) | Some(Ty::I16)) => {
                let ty = rty.unwrap();
                let s = self.src(*a, 0)?;
                let d = O::R(self.def_v(res.unwrap()), 0);
                match o {
                    UnOp::INeg => {
                        self.valu("V_SUB_NC_U32", d, vec![O::Imm(0), s], 0);
                        self.mask_sub32(d, ty);
                    }
                    UnOp::Not => {
                        self.valu("V_NOT_B32", d, vec![s], 0);
                        self.mask_sub32(d, ty);
                    }
                    _ => return unsup(format!("sub-32-bit unary {o:?}")),
                }
            }
            Op::Un(o, a) => {
                let s = self.src(*a, 0)?;
                let d = O::R(self.def_v(res.unwrap()), 0);
                match o {
                    UnOp::INeg => self.valu("V_SUB_NC_U32", d, vec![O::Imm(0), s], 0),
                    UnOp::Not => self.valu("V_NOT_B32", d, vec![s], 0),
                    UnOp::FNeg => self.valu("V_XOR_B32", d, vec![s, O::Imm(0x8000_0000)], 0),
                    UnOp::FAbs => self.valu("V_AND_B32", d, vec![s, O::Imm(0x7fff_ffff)], 0),
                    UnOp::FSqrt => self.fsqrt(d, s),
                    UnOp::FFloor => self.valu("V_FLOOR_F32", d, vec![s], 0),
                    UnOp::FCeil => self.valu("V_CEIL_F32", d, vec![s], 0),
                    UnOp::FTrunc => self.valu("V_TRUNC_F32", d, vec![s], 0),
                    UnOp::BitReverse => self.valu("V_BFREV_B32", d, vec![s], 0),
                    UnOp::Clz => {
                        // v_clz gives -1 for 0; GIR's clz(0) is 32.
                        self.valu("V_CLZ_I32_U32", d, vec![s], 0);
                        self.valu("V_MIN_U32", d, vec![d, O::Imm(32)], 0);
                    }
                }
            }
            Op::Bin(o, a, b) if rty == Some(Ty::BOOL) => {
                let (x, y) = (self.src(*a, 0)?, self.src(*b, 0)?);
                let d = self.def_s(res.unwrap());
                let name = match o {
                    BinOp::And => "S_AND_B32",
                    BinOp::Or => "S_OR_B32",
                    BinOp::Xor => "S_XOR_B32",
                    _ => return Err(Error::Internal(format!("{o:?} on bool"))),
                };
                self.salu(name, O::R(d, 0), vec![x, y]);
            }
            Op::Bin(o, a, b) if rty == Some(Ty::I64) => {
                let d = self.def_v(res.unwrap());
                match o {
                    BinOp::IAdd | BinOp::ISub => {
                        let (x0, x1) = (self.src(*a, 0)?, self.src(*a, 1)?);
                        let (y0, y1) = (self.src(*b, 0)?, self.src(*b, 1)?);
                        let c0 = O::R(self.vreg(Class::S, 1), 0);
                        let c1 = O::R(self.vreg(Class::S, 1), 0);
                        let (lo_op, hi_op) = if *o == BinOp::IAdd {
                            ("V_ADD_CO_U32", "V_ADD_CO_CI_U32")
                        } else {
                            ("V_SUB_CO_U32", "V_SUB_CO_CI_U32")
                        };
                        self.valu_sdst(lo_op, O::R(d, 0), Some(c0), vec![x0, y0], 0);
                        self.valu_sdst(hi_op, O::R(d, 1), Some(c1), vec![x1, y1, c0], 0);
                    }
                    BinOp::IMul => {
                        let (x0, x1) = (self.src(*a, 0)?, self.src(*a, 1)?);
                        let (y0, y1) = (self.src(*b, 0)?, self.src(*b, 1)?);
                        let hi0 = O::R(self.vreg(Class::V, 1), 0);
                        let p1 = O::R(self.vreg(Class::V, 1), 0);
                        let p2 = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_MUL_LO_U32", O::R(d, 0), vec![x0, y0], 0);
                        self.valu("V_MUL_HI_U32", hi0, vec![x0, y0], 0);
                        self.valu("V_MUL_LO_U32", p1, vec![x0, y1], 0);
                        self.valu("V_MUL_LO_U32", p2, vec![x1, y0], 0);
                        self.valu("V_ADD_NC_U32", O::R(d, 1), vec![hi0, p1], 0);
                        self.valu("V_ADD_NC_U32", O::R(d, 1), vec![O::R(d, 1), p2], 0);
                    }
                    BinOp::And | BinOp::Or | BinOp::Xor => {
                        let name = match o {
                            BinOp::And => "V_AND_B32",
                            BinOp::Or => "V_OR_B32",
                            _ => "V_XOR_B32",
                        };
                        let (x0, x1) = (self.src(*a, 0)?, self.src(*a, 1)?);
                        let (y0, y1) = (self.src(*b, 0)?, self.src(*b, 1)?);
                        self.valu(name, O::R(d, 0), vec![x0, y0], 0);
                        self.valu(name, O::R(d, 1), vec![x1, y1], 0);
                    }
                    BinOp::Shl | BinOp::LShr | BinOp::AShr => {
                        let name = match o {
                            BinOp::Shl => "V_LSHLREV_B64",
                            BinOp::LShr => "V_LSHRREV_B64",
                            _ => "V_ASHRREV_I64",
                        };
                        let shift = self.src(*b, 0)?;
                        let val = self.vgroup(*a)?;
                        self.valu(name, O::R(d, 0), vec![shift, val], 0);
                    }
                    _ => return unsup(format!("64-bit binary {o:?}")),
                }
            }
            Op::Bin(o, a, b) if matches!(rty, Some(Ty::I8) | Some(Ty::I16)) => {
                let ty = rty.unwrap();
                let (x, y) = (self.src(*a, 0)?, self.src(*b, 0)?);
                let d = O::R(self.def_v(res.unwrap()), 0);
                match o {
                    BinOp::IAdd => {
                        self.valu("V_ADD_NC_U32", d, vec![x, y], 0);
                        self.mask_sub32(d, ty);
                    }
                    BinOp::ISub => {
                        self.valu("V_SUB_NC_U32", d, vec![x, y], 0);
                        self.mask_sub32(d, ty);
                    }
                    BinOp::IMul => {
                        if let Some(k) = self.consts.get(b).copied().filter(|k| k.is_power_of_two()) {
                            if k == 1 {
                                self.valu("V_MOV_B32", d, vec![x], 0);
                            } else {
                                self.valu("V_LSHLREV_B32", d, vec![O::Imm(k.trailing_zeros()), x], 0);
                            }
                        } else if let Some(k) = self.consts.get(a).copied().filter(|k| k.is_power_of_two()) {
                            if k == 1 {
                                self.valu("V_MOV_B32", d, vec![y], 0);
                            } else {
                                self.valu("V_LSHLREV_B32", d, vec![O::Imm(k.trailing_zeros()), y], 0);
                            }
                        } else {
                            self.valu("V_MUL_LO_U32", d, vec![x, y], 0);
                        }
                        self.mask_sub32(d, ty);
                    }
                    BinOp::And => self.valu("V_AND_B32", d, vec![x, y], 0),
                    BinOp::Or => self.valu("V_OR_B32", d, vec![x, y], 0),
                    BinOp::Xor => self.valu("V_XOR_B32", d, vec![x, y], 0),
                    BinOp::Shl => {
                        let sh = self.shift_amt(y, ty);
                        self.valu("V_LSHLREV_B32", d, vec![sh, x], 0);
                        self.mask_sub32(d, ty);
                    }
                    BinOp::LShr => {
                        let sh = self.shift_amt(y, ty);
                        self.valu("V_LSHRREV_B32", d, vec![sh, x], 0);
                    }
                    BinOp::AShr => {
                        let sx = self.sext_sub32(x, ty);
                        let sh = self.shift_amt(y, ty);
                        self.valu("V_ASHRREV_I32", d, vec![sh, sx], 0);
                        self.mask_sub32(d, ty);
                    }
                    BinOp::UDiv | BinOp::UMod => {
                        self.idiv(*o, d, x, y);
                    }
                    BinOp::SDiv | BinOp::SRem => {
                        let sx = self.sext_sub32(x, ty);
                        let sy = self.sext_sub32(y, ty);
                        self.idiv(*o, d, sx, sy);
                        self.mask_sub32(d, ty);
                    }
                    _ => return unsup(format!("sub-32-bit binary {o:?}")),
                }
            }
            Op::Bin(BinOp::FMul, a, b) if rty == Some(Ty::F32) => {
                let r = res.unwrap();
                let mut fuse = false;
                if self.uses.get(&r).copied() == Some(1) {
                    if let Some(Ctx::Rest(rest)) = self.ctx.last() {
                        for n in *rest {
                            let Node::Inst(next) = n else { break };
                            match &next.op {
                                Op::Bin(BinOp::FAdd | BinOp::FSub, x, y) if (*x == r || *y == r) => {
                                    let other = if *x == r { *y } else { *x };
                                    if !self.fused_mul.contains_key(&other) && next.result.map_or(false, |nr| self.ty(nr) == Ty::F32) {
                                        fuse = true;
                                    }
                                    break;
                                }
                                _ if next.op.operands().contains(&r) => break,
                                _ => {}
                            }
                        }
                    }
                }
                if fuse {
                    self.fused_mul.insert(r, (*a, *b));
                    return Ok(());
                }
                let (x, y) = (self.src(*a, 0)?, self.src(*b, 0)?);
                let d = O::R(self.def_v(r), 0);
                self.valu("V_MUL_F32", d, vec![x, y], 0);
            }
            Op::Bin(BinOp::FAdd, x, y) if rty == Some(Ty::F32) => {
                let r = res.unwrap();
                if let Some((m0, m1)) = self.fused_mul.remove(x) {
                    let s = vec![self.src(m0, 0)?, self.src(m1, 0)?, self.src(*y, 0)?];
                    let d = O::R(self.def_v(r), 0);
                    self.valu("V_FMA_F32", d, s, 0);
                    return Ok(());
                }
                if let Some((m0, m1)) = self.fused_mul.remove(y) {
                    let s = vec![self.src(m0, 0)?, self.src(m1, 0)?, self.src(*x, 0)?];
                    let d = O::R(self.def_v(r), 0);
                    self.valu("V_FMA_F32", d, s, 0);
                    return Ok(());
                }
                let (sx, sy) = (self.src(*x, 0)?, self.src(*y, 0)?);
                let d = O::R(self.def_v(r), 0);
                self.valu("V_ADD_F32", d, vec![sx, sy], 0);
            }
            Op::Bin(BinOp::FSub, x, y) if rty == Some(Ty::F32) => {
                let r = res.unwrap();
                if let Some((m0, m1)) = self.fused_mul.remove(x) {
                    let s = vec![self.src(m0, 0)?, self.src(m1, 0)?, self.src(*y, 0)?];
                    let d = O::R(self.def_v(r), 0);
                    self.valu("V_FMA_F32", d, s, 0b100);
                    return Ok(());
                }
                if let Some((m0, m1)) = self.fused_mul.remove(y) {
                    let s = vec![self.src(m0, 0)?, self.src(m1, 0)?, self.src(*x, 0)?];
                    let d = O::R(self.def_v(r), 0);
                    self.valu("V_FMA_F32", d, s, 0b001);
                    return Ok(());
                }
                let (sx, sy) = (self.src(*x, 0)?, self.src(*y, 0)?);
                let d = O::R(self.def_v(r), 0);
                self.valu("V_SUB_F32", d, vec![sx, sy], 0);
            }
            Op::Bin(o, a, b) => {
                let r = res.unwrap();
                if rty == Some(Ty::I32)
                    && self.ty(*a) == Ty::I32
                    && self.ty(*b) == Ty::I32
                    && self.u.is_uniform(r)
                    && self.is_scalar_operand(*a)
                    && self.is_scalar_operand(*b)
                {
                    if *o == BinOp::IMul {
                        if let Some(k) = self.consts.get(b).copied().filter(|k| k.is_power_of_two()) {
                            let sx = self.in_sgpr(*a)?;
                            let d = O::R(self.def_s(r), 0);
                            if k == 1 {
                                self.salu("S_MOV_B32", d, vec![sx]);
                            } else {
                                self.salu("S_LSHL_B32", d, vec![sx, O::Imm(k.trailing_zeros())]);
                            }
                            return Ok(());
                        } else if let Some(k) = self.consts.get(a).copied().filter(|k| k.is_power_of_two()) {
                            let sy = self.in_sgpr(*b)?;
                            let d = O::R(self.def_s(r), 0);
                            if k == 1 {
                                self.salu("S_MOV_B32", d, vec![sy]);
                            } else {
                                self.salu("S_LSHL_B32", d, vec![sy, O::Imm(k.trailing_zeros())]);
                            }
                            return Ok(());
                        }
                    }
                    if let Some(sname) = match o {
                        BinOp::IAdd => Some("S_ADD_CO_U32"),
                        BinOp::ISub => Some("S_SUB_CO_U32"),
                        BinOp::IMul => Some("S_MUL_I32"),
                        BinOp::And => Some("S_AND_B32"),
                        BinOp::Or => Some("S_OR_B32"),
                        BinOp::Xor => Some("S_XOR_B32"),
                        BinOp::Shl => Some("S_LSHL_B32"),
                        BinOp::LShr => Some("S_LSHR_B32"),
                        BinOp::AShr => Some("S_ASHR_I32"),
                        _ => None,
                    } {
                        let sx = self.in_sgpr(*a)?;
                        let sy = self.in_sgpr(*b)?;
                        let d = O::R(self.def_s(r), 0);
                        self.salu(sname, d, vec![sx, sy]);
                        return Ok(());
                    }
                }
                let (x, y) = (self.src(*a, 0)?, self.src(*b, 0)?);
                let d = O::R(self.def_v(r), 0);
                if *o == BinOp::IMul {
                    if let Some(k) = self.consts.get(b).copied().filter(|k| k.is_power_of_two()) {
                        if k == 1 {
                            self.valu("V_MOV_B32", d, vec![x], 0);
                        } else {
                            self.valu("V_LSHLREV_B32", d, vec![O::Imm(k.trailing_zeros()), x], 0);
                        }
                        return Ok(());
                    }
                    if let Some(k) = self.consts.get(a).copied().filter(|k| k.is_power_of_two()) {
                        if k == 1 {
                            self.valu("V_MOV_B32", d, vec![y], 0);
                        } else {
                            self.valu("V_LSHLREV_B32", d, vec![O::Imm(k.trailing_zeros()), y], 0);
                        }
                        return Ok(());
                    }
                }
                let (name, swap) = match o {
                    BinOp::IAdd => ("V_ADD_NC_U32", false),
                    BinOp::ISub => ("V_SUB_NC_U32", false),
                    BinOp::IMul => ("V_MUL_LO_U32", false),
                    BinOp::And => ("V_AND_B32", false),
                    BinOp::Or => ("V_OR_B32", false),
                    BinOp::Xor => ("V_XOR_B32", false),
                    BinOp::Shl => ("V_LSHLREV_B32", true),
                    BinOp::LShr => ("V_LSHRREV_B32", true),
                    BinOp::AShr => ("V_ASHRREV_I32", true),
                    BinOp::FAdd => ("V_ADD_F32", false),
                    BinOp::FSub => ("V_SUB_F32", false),
                    BinOp::FMul => ("V_MUL_F32", false),
                    BinOp::FMin => ("V_MIN_NUM_F32", false),
                    BinOp::FMax => ("V_MAX_NUM_F32", false),
                    BinOp::FDiv => {
                        self.fdiv(d, x, y);
                        return Ok(());
                    }
                    BinOp::UDiv | BinOp::UMod | BinOp::SDiv | BinOp::SRem => {
                        self.idiv(*o, d, x, y);
                        return Ok(());
                    }
                };
                self.valu(name, d, if swap { vec![y, x] } else { vec![x, y] }, 0);
            }
            Op::IntDot { kind, a, b, acc, packed } => {
                self.emit_int_dot(res.unwrap(), *kind, *a, *b, *acc, *packed)?;
            }
            Op::Fma(a, b, c) => {
                let s = vec![self.src(*a, 0)?, self.src(*b, 0)?, self.src(*c, 0)?];
                let d = O::R(self.def_v(res.unwrap()), 0);
                self.valu("V_FMA_F32", d, s, 0);
            }
            Op::Cmp(o, a, b) => {
                if self.ty(*a) == Ty::I64 {
                    let x = self.vgroup(*a)?;
                    let y = self.vgroup(*b)?;
                    let d = O::R(self.def_s(res.unwrap()), 0);
                    let name = match o {
                        CmpOp::IEq => "V_CMP_EQ_U64",
                        CmpOp::INe => "V_CMP_NE_U64",
                        CmpOp::ULt => "V_CMP_LT_U64",
                        CmpOp::ULe => "V_CMP_LE_U64",
                        CmpOp::SLt => "V_CMP_LT_I64",
                        CmpOp::SLe => "V_CMP_LE_I64",
                        _ => return Err(Error::Internal(format!("float cmp {o:?} on i64"))),
                    };
                    self.valu(name, d, vec![x, y], 0);
                    return Ok(());
                }
                let r = res.unwrap();
                if self.u.is_uniform(r)
                    && self.ty(*a) == Ty::I32
                    && self.ty(*b) == Ty::I32
                    && self.is_scalar_operand(*a)
                    && self.is_scalar_operand(*b)
                {
                    if let Some(sopc_name) = match o {
                        CmpOp::IEq => Some("S_CMP_EQ_U32"),
                        CmpOp::INe => Some("S_CMP_LG_U32"),
                        CmpOp::ULt => Some("S_CMP_LT_U32"),
                        CmpOp::ULe => Some("S_CMP_LE_U32"),
                        CmpOp::SLt => Some("S_CMP_LT_I32"),
                        CmpOp::SLe => Some("S_CMP_LE_I32"),
                        _ => None,
                    } {
                        let sx = self.in_sgpr(*a)?;
                        let sy = self.in_sgpr(*b)?;
                        let d = O::R(self.def_s(r), 0);
                        self.sopc(sopc_name, [sx, sy]);
                        self.salu("S_CSELECT_B32", d, vec![O::Imm(u32::MAX), O::Imm(0)]);
                        return Ok(());
                    }
                }
                let (x, y) = (self.src(*a, 0)?, self.src(*b, 0)?);
                let d = O::R(self.def_s(res.unwrap()), 0);
                if self.ty(*a) == Ty::BOOL {
                    let name = if *o == CmpOp::IEq { "S_XNOR_B32" } else { "S_XOR_B32" };
                    self.salu(name, d, vec![x, y]);
                    return Ok(());
                }
                let aty = self.ty(*a);
                if matches!(aty, Ty::I8 | Ty::I16) {
                    if matches!(o, CmpOp::SLt | CmpOp::SLe) {
                        let sx = self.sext_sub32(x, aty);
                        let sy = self.sext_sub32(y, aty);
                        let name = if *o == CmpOp::SLt { "V_CMP_LT_I32" } else { "V_CMP_LE_I32" };
                        self.valu(name, d, vec![sx, sy], 0);
                    } else {
                        let name = match o {
                            CmpOp::IEq => "V_CMP_EQ_U32",
                            CmpOp::INe => "V_CMP_NE_U32",
                            CmpOp::ULt => "V_CMP_LT_U32",
                            CmpOp::ULe => "V_CMP_LE_U32",
                            _ => return Err(Error::Internal(format!("float cmp {o:?} on {aty}"))),
                        };
                        self.valu(name, d, vec![x, y], 0);
                    }
                    return Ok(());
                }
                let name = match o {
                    CmpOp::IEq => "V_CMP_EQ_U32",
                    CmpOp::INe => "V_CMP_NE_U32",
                    CmpOp::ULt => "V_CMP_LT_U32",
                    CmpOp::ULe => "V_CMP_LE_U32",
                    CmpOp::SLt => "V_CMP_LT_I32",
                    CmpOp::SLe => "V_CMP_LE_I32",
                    CmpOp::FOEq => "V_CMP_EQ_F32",
                    CmpOp::FONe => "V_CMP_LG_F32",
                    CmpOp::FOLt => "V_CMP_LT_F32",
                    CmpOp::FOLe => "V_CMP_LE_F32",
                    CmpOp::FUEq => "V_CMP_NLG_F32",
                    CmpOp::FUNe => "V_CMP_NEQ_F32",
                    CmpOp::FULt => "V_CMP_NGE_F32",
                    CmpOp::FULe => "V_CMP_NGT_F32",
                };
                self.valu(name, d, vec![x, y], 0);
            }
            Op::Select(c, t, e) => {
                let m = self.src(*c, 0)?;
                let r = res.unwrap();
                if let O::Imm(b) = m {
                    // Constant condition (folding normally removes these).
                    let pick = if b != 0 { *t } else { *e };
                    self.def_slot(r);
                    return self.copy_into(r, pick);
                }
                if self.ty(r).scalar() == Scalar::Bool {
                    let n = Self::dwords(self.ty(r));
                    let d = self.def_s_n(r);
                    for k in 0..n {
                        let (x, y) = (self.src(*t, k)?, self.src(*e, k)?);
                        let tmp = self.vreg(Class::S, 1);
                        self.salu("S_AND_B32", O::R(d, k), vec![m, x]);
                        self.salu("S_AND_NOT1_B32", O::R(tmp, 0), vec![y, m]);
                        self.salu("S_OR_B32", O::R(d, k), vec![O::R(d, k), O::R(tmp, 0)]);
                    }
                    return Ok(());
                }
                if self.ty(r) == Ty::I32
                    && self.u.is_uniform(r)
                    && self.u.is_uniform(*c)
                    && !self.is_vgpr_operand(&m)
                    && self.is_scalar_operand(*t)
                    && self.is_scalar_operand(*e)
                {
                    let st = self.in_sgpr(*t)?;
                    let se = self.in_sgpr(*e)?;
                    let d = O::R(self.def_s(r), 0);
                    self.sopc("S_CMP_LG_U32", [m, O::Imm(0)]);
                    self.salu("S_CSELECT_B32", d, vec![st, se]);
                    return Ok(());
                }
                let n = Self::dwords(self.ty(r));
                let d = self.def_v(r);
                for k in 0..n {
                    let (x, y) = (self.src(*t, k)?, self.src(*e, k)?);
                    self.valu("V_CNDMASK_B32", O::R(d, k), vec![y, x, m], 0);
                }
            }
            Op::Conv(o, a) => {
                let s = self.src(*a, 0)?;
                let d_vr = self.def_v(res.unwrap());
                let d = O::R(d_vr, 0);
                match o {
                    ConvOp::SToF => self.valu("V_CVT_F32_I32", d, vec![s], 0),
                    ConvOp::UToF => self.valu("V_CVT_F32_U32", d, vec![s], 0),
                    ConvOp::FToS => self.valu("V_CVT_I32_F32", d, vec![s], 0),
                    ConvOp::FToU => self.valu("V_CVT_U32_F32", d, vec![s], 0),
                    ConvOp::BoolToI => self.valu("V_CNDMASK_B32", d, vec![O::Imm(0), O::Imm(1), s], 0),
                    ConvOp::I32ToI64U => {
                        self.valu("V_MOV_B32", O::R(d_vr, 0), vec![s], 0);
                        self.valu("V_MOV_B32", O::R(d_vr, 1), vec![O::Imm(0)], 0);
                    }
                    ConvOp::I32ToI64S => {
                        self.valu("V_MOV_B32", O::R(d_vr, 0), vec![s], 0);
                        self.valu("V_ASHRREV_I32", O::R(d_vr, 1), vec![O::Imm(31), O::R(d_vr, 0)], 0);
                    }
                    ConvOp::I64ToI32 => {
                        self.valu("V_MOV_B32", d, vec![s], 0);
                    }
                    ConvOp::F16ToF32 => self.valu("V_CVT_F32_F16", d, vec![s], 0),
                    ConvOp::F32ToF16 => self.valu("V_CVT_F16_F32", d, vec![s], 0),
                    ConvOp::SExt => {
                        let src_ty = self.ty(*a);
                        let dst_ty = rty.unwrap();
                        let width = match src_ty {
                            Ty::I8 => 8u32,
                            Ty::I16 => 16,
                            Ty::I32 => 32,
                            _ => return Err(Error::Internal(format!("SExt from {src_ty}"))),
                        };
                        if dst_ty == Ty::I64 {
                            if width < 32 {
                                self.valu("V_BFE_I32", O::R(d_vr, 0), vec![s, O::Imm(0), O::Imm(width)], 0);
                            } else {
                                self.valu("V_MOV_B32", O::R(d_vr, 0), vec![s], 0);
                            }
                            self.valu("V_ASHRREV_I32", O::R(d_vr, 1), vec![O::Imm(31), O::R(d_vr, 0)], 0);
                        } else {
                            self.valu("V_BFE_I32", d, vec![s, O::Imm(0), O::Imm(width)], 0);
                            self.mask_sub32(d, dst_ty);
                        }
                    }
                    ConvOp::ZExt => {
                        let dst_ty = rty.unwrap();
                        if dst_ty == Ty::I64 {
                            self.valu("V_MOV_B32", O::R(d_vr, 0), vec![s], 0);
                            self.valu("V_MOV_B32", O::R(d_vr, 1), vec![O::Imm(0)], 0);
                        } else {
                            self.valu("V_MOV_B32", d, vec![s], 0);
                            self.mask_sub32(d, dst_ty);
                        }
                    }
                    ConvOp::Trunc => {
                        let dst_ty = rty.unwrap();
                        self.valu("V_MOV_B32", d, vec![s], 0);
                        self.mask_sub32(d, dst_ty);
                    }
                }
            }
            Op::Bitcast(a)
                if self.ty(*a).scalar() == Scalar::Bool
                    || rty.is_some_and(|d| d.scalar() == Scalar::Bool) =>
            {
                return unsup("bitcast with bool");
            }
            Op::Bitcast(a)
                if self.consts64.contains_key(a)
                    && self.ty(*a).comps() == rty.unwrap().comps()
                    && self.ty(*a).scalar().bytes() == rty.unwrap().scalar().bytes() =>
            {
                let k64 = self.consts64[a];
                if rty == Some(Ty::I64) {
                    self.consts64.insert(res.unwrap(), k64);
                } else {
                    let d = self.def_v(res.unwrap());
                    self.valu("V_MOV_B32", O::R(d, 0), vec![O::Imm(k64 as u32)], 0);
                    if Self::dwords(self.ty(res.unwrap())) > 1 {
                        self.valu("V_MOV_B32", O::R(d, 1), vec![O::Imm((k64 >> 32) as u32)], 0);
                    }
                }
            }
            Op::Bitcast(a)
                if self.consts.contains_key(a)
                    && self.ty(*a).comps() == rty.unwrap().comps()
                    && self.ty(*a).scalar().bytes() == rty.unwrap().scalar().bytes() =>
            {
                self.consts.insert(res.unwrap(), self.consts[a]);
            }
            Op::Extract(a, _) if self.consts.contains_key(a) => {
                return unsup("extract from a constant vector");
            }
            Op::Bitcast(a) => {
                let src_ty = self.ty(*a);
                let dst_ty = rty.unwrap();
                if src_ty.comps() == dst_ty.comps() && src_ty.scalar().bytes() == dst_ty.scalar().bytes() {
                    let m = self.map[a];
                    self.alias(*a, res.unwrap());
                    self.map.insert(res.unwrap(), m);
                } else {
                    self.emit_bitcast_repack(*a, res.unwrap(), src_ty, dst_ty)?;
                }
            }
            Op::Extract(a, k) => {
                let (r, o) = self.map[a];
                let elem_dw = if self.ty(*a).scalar() == Scalar::I64 { 2u8 } else { 1u8 };
                self.alias(*a, res.unwrap());
                self.map.insert(res.unwrap(), (r, o + k * elem_dw));
                if let Some(&sd) = self.smem_vec_sgpr.get(a) {
                    if rty == Some(Ty::I32) {
                        self.smem_sgpr.insert(res.unwrap(), O::R(sd, *k));
                    }
                }
            }
            Op::Construct(_) if self.skipped_constructs.contains(&res.unwrap()) => {}
            Op::Construct(parts) => {
                let r = res.unwrap();
                if self.ty(r).scalar() == Scalar::Bool {
                    // Bool vectors hold one 32-bit wave mask per component in SGPRs so
                    // later `Op::Extract` + `BoolToI`/`Select` keep valid `OPR_SREG` masks.
                    let d = self.def_s_n(r);
                    for (k, p) in parts.iter().enumerate() {
                        let s = self.src(*p, 0)?;
                        self.salu("S_MOV_B32", O::R(d, k as u8), vec![s]);
                    }
                } else {
                    let elem_dw = if self.ty(r).scalar() == Scalar::I64 { 2u8 } else { 1u8 };
                    let d = self.def_v(r);
                    for (k, p) in parts.iter().enumerate() {
                        let base = (k as u8) * elem_dw;
                        for j in 0..elem_dw {
                            let s = self.src(*p, j)?;
                            self.valu("V_MOV_B32", O::R(d, base + j), vec![s], 0);
                        }
                    }
                }
            }
            Op::Builtin(b) => self.builtin(*b, res.unwrap())?,
            Op::Load(Space::Input(_), _) if self.fused_ps_loads.contains(&res.unwrap()) => {}
            Op::Load(Space::Input(k), off) => {
                let Some(&o) = self.consts.get(off) else {
                    return unsup("a stage input read at a dynamic offset");
                };
                let ty = self.ty(res.unwrap());
                let input = self.f.inputs.get(*k as usize).ok_or_else(|| Error::Unsupported("missing stage input".into()))?;
                if self.f.stage == Stage::Vertex {
                    if self.abi.vertex_attributes().is_empty() {
                        return unsup("vertex input requires a checked fetch layout");
                    }
                    if !matches!(ty.scalar(), Scalar::F32 | Scalar::I32)
                        || ty.scalar() != input.ty.scalar()
                        || o % 4 != 0
                        || u64::from(o) + 4 * ty.comps() as u64 > 4 * input.ty.comps() as u64
                    {
                        return unsup("vertex input read outside its attribute");
                    }
                } else if !matches!(ty.scalar(), Scalar::F32 | Scalar::I32)
                    || !matches!(input.ty.scalar(), Scalar::F32 | Scalar::I32)
                    || o % 4 != 0
                    || u64::from(o) + 4 * ty.comps() as u64 > 4 * input.ty.comps() as u64
                {
                    return unsup("fragment input must be 32-bit aligned and within its varying");
                }
                let r = *self.in_regs.get(*k as usize).ok_or_else(|| Error::Unsupported("missing stage input".into()))?;
                self.map.insert(res.unwrap(), (r, (o / 4) as u8));
            }
            Op::Load(Space::Workgroup, off) => {
                let r = res.unwrap();
                let ty = self.ty(r);
                if ty == Ty::BOOL {
                    return unsup("bool load");
                }
                let (addr, o) = self.ds_address(*off)?;
                let d = self.def_v(r);
                if matches!(ty.scalar(), Scalar::I8 | Scalar::I16 | Scalar::F16) && ty.comps() > 1 {
                    let elem = ty.scalar().bytes() as usize;
                    let name = if elem == 1 { "DS_LOAD_U8" } else { "DS_LOAD_U16" };
                    for k in 0..ty.comps() {
                        let (ak, ok) = self.ds_address_plus(addr, o, (k * elem) as u32);
                        self.mi.push(MI::Ds {
                            name,
                            vdst: Some(O::R(d, k as u8)),
                            addr: ak,
                            data: None,
                            data1: None,
                            off: ok,
                        });
                    }
                } else if matches!(ty, Ty::I8 | Ty::I16 | Ty::F16) {
                    let name = if ty == Ty::I8 { "DS_LOAD_U8" } else { "DS_LOAD_U16" };
                    self.mi.push(MI::Ds { name, vdst: Some(O::R(d, 0)), addr, data: None, data1: None, off: o });
                } else {
                    let total_dw = Self::dwords(ty);
                    let const_base = self.consts.get(off).copied().map(|v| v as u32);
                    let mut done = 0u8;
                    while done < total_dw {
                        let max_chunk = (total_dw - done).min(4);
                        let chunk = if let Some(base) = const_base {
                            let byte_addr = base.wrapping_add(u32::from(done) * 4);
                            let mut chosen = 1u8;
                            for cand in (2..=max_chunk).rev() {
                                let req = if cand >= 3 { 16 } else { 8 };
                                if byte_addr % req == 0 {
                                    chosen = cand;
                                    break;
                                }
                            }
                            chosen
                        } else {
                            // Dynamic LDS address in scalarBlockLayout only guarantees 4B alignment.
                            1
                        };
                        let name = ["DS_LOAD_B32", "DS_LOAD_B64", "DS_LOAD_B96", "DS_LOAD_B128"][(chunk - 1) as usize];
                        let (ak, ok) = if done == 0 {
                            (addr, o)
                        } else {
                            self.ds_address_plus(addr, o, u32::from(done) * 4)
                        };
                        self.mi.push(MI::Ds { name, vdst: Some(O::R(d, done)), addr: ak, data: None, data1: None, off: ok });
                        done += chunk;
                    }
                }
            }
            Op::Store(Space::Workgroup, off, v) => {
                let ty = self.ty(*v);
                if ty == Ty::BOOL {
                    return unsup("bool store");
                }
                let (addr, o) = self.ds_address(*off)?;
                if matches!(ty.scalar(), Scalar::I8 | Scalar::I16 | Scalar::F16) && ty.comps() > 1 {
                    let elem = ty.scalar().bytes() as usize;
                    let name = if elem == 1 { "DS_STORE_B8" } else { "DS_STORE_B16" };
                    for k in 0..ty.comps() {
                        let (ak, ok) = self.ds_address_plus(addr, o, (k * elem) as u32);
                        let s = self.src(*v, k as u8)?;
                        let vk = match s {
                            O::R(vr, c) if self.vregs[vr as usize].class == Class::V => O::R(vr, c),
                            _ => {
                                let t = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_MOV_B32", t, vec![s], 0);
                                t
                            }
                        };
                        self.mi.push(MI::Ds { name, vdst: None, addr: ak, data: Some(vk), data1: None, off: ok });
                    }
                } else if matches!(ty, Ty::I8 | Ty::I16 | Ty::F16) {
                    let name = if ty == Ty::I8 { "DS_STORE_B8" } else { "DS_STORE_B16" };
                    let data = self.vgroup(*v)?;
                    self.mi.push(MI::Ds { name, vdst: None, addr, data: Some(data), data1: None, off: o });
                } else {
                    let total_dw = Self::dwords(ty);
                    let const_base = self.consts.get(off).copied().map(|v| v as u32);
                    let O::R(vr, base_c) = self.vgroup(*v)? else { unreachable!() };
                    let mut done = 0u8;
                    while done < total_dw {
                        let max_chunk = (total_dw - done).min(4);
                        let chunk = if let Some(base) = const_base {
                            let byte_addr = base.wrapping_add(u32::from(done) * 4);
                            let mut chosen = 1u8;
                            for cand in (2..=max_chunk).rev() {
                                let req = if cand >= 3 { 16 } else { 8 };
                                if byte_addr % req == 0 {
                                    chosen = cand;
                                    break;
                                }
                            }
                            chosen
                        } else {
                            // Dynamic LDS address in scalarBlockLayout only guarantees 4B alignment.
                            1
                        };
                        let name = ["DS_STORE_B32", "DS_STORE_B64", "DS_STORE_B96", "DS_STORE_B128"][(chunk - 1) as usize];
                        let (ak, ok) = if done == 0 {
                            (addr, o)
                        } else {
                            self.ds_address_plus(addr, o, u32::from(done) * 4)
                        };
                        self.mi.push(MI::Ds { name, vdst: None, addr: ak, data: Some(O::R(vr, base_c + done)), data1: None, off: ok });
                        done += chunk;
                    }
                }
            }
            Op::Atomic(o, Space::Workgroup, off, v) => {
                let r = res.unwrap();
                let used = self.uses.get(&r).copied().unwrap_or(0) > 0;
                let is_64 = self.ty(*v) == Ty::I64;
                let name = if is_64 {
                    match (o, used) {
                        (AtomicOp::Add, true) => "DS_ADD_RTN_U64",
                        (AtomicOp::Add, false) => "DS_ADD_U64",
                        (AtomicOp::And, _) => "DS_AND_RTN_B64",
                        (AtomicOp::Or, _) => "DS_OR_RTN_B64",
                        (AtomicOp::Xor, _) => "DS_XOR_RTN_B64",
                        (AtomicOp::SMin, _) => "DS_MIN_RTN_I64",
                        (AtomicOp::SMax, _) => "DS_MAX_RTN_I64",
                        (AtomicOp::UMin, _) => "DS_MIN_RTN_U64",
                        (AtomicOp::UMax, _) => "DS_MAX_RTN_U64",
                        (AtomicOp::Exchange, _) => "DS_STOREXCHG_RTN_B64",
                        (AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax, _) => {
                            return Err(Error::Internal("64-bit float LDS atomics are not supported".into()));
                        }
                    }
                } else {
                    match (o, used) {
                        (AtomicOp::Add, true) => "DS_ADD_RTN_U32",
                        (AtomicOp::Add, false) => "DS_ADD_U32",
                        (AtomicOp::FAdd, true) => "DS_ADD_RTN_F32",
                        (AtomicOp::FAdd, false) => "DS_ADD_F32",
                        (AtomicOp::And, _) => "DS_AND_RTN_B32",
                        (AtomicOp::Or, _) => "DS_OR_RTN_B32",
                        (AtomicOp::Xor, _) => "DS_XOR_RTN_B32",
                        (AtomicOp::SMin, _) => "DS_MIN_RTN_I32",
                        (AtomicOp::SMax, _) => "DS_MAX_RTN_I32",
                        (AtomicOp::FMin, true) => "DS_MIN_NUM_RTN_F32",
                        (AtomicOp::FMin, false) => "DS_MIN_NUM_F32",
                        (AtomicOp::FMax, true) => "DS_MAX_NUM_RTN_F32",
                        (AtomicOp::FMax, false) => "DS_MAX_NUM_F32",
                        (AtomicOp::UMin, _) => "DS_MIN_RTN_U32",
                        (AtomicOp::UMax, _) => "DS_MAX_RTN_U32",
                        (AtomicOp::Exchange, _) => "DS_STOREXCHG_RTN_B32",
                    }
                };
                let (addr, off) = self.ds_address(*off)?;
                let data = self.vgroup(*v)?;
                // The RTN forms always write vdst; give it a register.
                let vdst = if name.contains("RTN") { Some(O::R(self.def_v(r), 0)) } else { None };
                self.mi.push(MI::Ds { name, vdst, addr, data: Some(data), data1: None, off });
            }
            Op::AtomicCompareExchange(Space::Workgroup, off, exp, des) => {
                let r = res.unwrap();
                let used = self.uses.get(&r).copied().unwrap_or(0) > 0;
                let is_64 = self.ty(*des) == Ty::I64;
                let name = match (is_64, used) {
                    (true, true) => "DS_CMPSTORE_RTN_B64",
                    (true, false) => "DS_CMPSTORE_B64",
                    (false, true) => "DS_CMPSTORE_RTN_B32",
                    (false, false) => "DS_CMPSTORE_B32",
                };
                let (addr, off) = self.ds_address(*off)?;
                // RDNA4 DS_CMPSTORE: DATA0 = cmp (expected), DATA1 = src (desired).
                let cmp = self.vgroup(*exp)?;
                let src = self.vgroup(*des)?;
                let vdst = if used { Some(O::R(self.def_v(r), 0)) } else { None };
                self.mi.push(MI::Ds { name, vdst, addr, data: Some(cmp), data1: Some(src), off });
            }
            Op::Load(space @ (Space::Private(idx) | Space::RayPayload(idx) | Space::HitAttribute(idx) | Space::CallableData(idx)), off) => {
                let r = res.unwrap();
                let ty = self.ty(r);
                let n = Self::dwords(ty);
                let key = Self::priv_key(*space, *idx);
                if let Some(&(base_bytes, size_bytes)) = self.priv_scratch.get(&key) {
                    self.emit_priv_scratch_load(*space, r, *off, ty, base_bytes, size_bytes)?;
                } else {
                    let slots = self.priv_slots.get(&key).cloned().ok_or_else(|| {
                        Error::Internal(format!("private slot {space:?} not preallocated"))
                    })?;
                    if let Some(byte_off) = self.consts.get(off).copied() {
                        let elem_bytes = ty.scalar().bytes();
                        if elem_bytes < 4 {
                            if byte_off % elem_bytes != 0 {
                                return unsup("unaligned private load");
                            }
                            let mask = (1u32 << (elem_bytes * 8)) - 1;
                            let d = self.def_v(r);
                            for c in 0..ty.comps() {
                                let elem_off = byte_off + (c as u32) * elem_bytes;
                                let word = (elem_off / 4) as usize;
                                let shift = (elem_off % 4) * 8;
                                let s = slots.get(word).copied().ok_or_else(|| {
                                    Error::Unsupported(format!(
                                        "constant offset {elem_off} out of range for {space:?} slot ({} dwords)",
                                        slots.len()
                                    ))
                                })?;
                                if shift > 0 {
                                    let shifted = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_LSHRREV_B32", shifted, vec![O::Imm(shift), O::R(s, 0)], 0);
                                    self.valu("V_AND_B32", O::R(d, c as u8), vec![O::Imm(mask), shifted], 0);
                                } else {
                                    self.valu("V_AND_B32", O::R(d, c as u8), vec![O::Imm(mask), O::R(s, 0)], 0);
                                }
                            }
                        } else if ty.scalar() == Scalar::Bool {
                            if byte_off % 4 != 0 {
                                return unsup("unaligned private bool load");
                            }
                            let base = (byte_off / 4) as usize;
                            let d = self.def_s_n(r);
                            for c in 0..n as usize {
                                let s = slots.get(base + c).copied().ok_or_else(|| {
                                    Error::Unsupported(format!(
                                        "constant offset {byte_off} out of range for {space:?} slot ({} dwords)",
                                        slots.len()
                                    ))
                                })?;
                                self.valu("V_CMP_NE_U32", O::R(d, c as u8), vec![O::R(s, 0), O::Imm(0)], 0);
                            }
                        } else {
                            if byte_off % 4 != 0 {
                                return unsup("unaligned private load");
                            }
                            let d = self.def_v(r);
                            let base = (byte_off / 4) as usize;
                            for c in 0..n as usize {
                                let s = slots.get(base + c).copied().ok_or_else(|| {
                                    Error::Unsupported(format!(
                                        "constant offset {byte_off} out of range for {space:?} slot ({} dwords)",
                                        slots.len()
                                    ))
                                })?;
                                self.valu("V_MOV_B32", O::R(d, c as u8), vec![O::R(s, 0)], 0);
                            }
                        }
                    } else {
                        let elem_bytes = ty.scalar().bytes();
                        let off_v = self.src(*off, 0)?;
                        if elem_bytes < 4 {
                            let d = self.def_v(r);
                            let mask = (1u32 << (elem_bytes * 8)) - 1;
                            for c in 0..ty.comps() {
                                let elem_off = if c == 0 {
                                    off_v
                                } else {
                                    let eo = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_ADD_NC_U32", eo, vec![O::Imm((c as u32) * elem_bytes), off_v], 0);
                                    eo
                                };
                                let word_idx = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHRREV_B32", word_idx, vec![O::Imm(2), elem_off], 0);
                                let byte_lane = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_AND_B32", byte_lane, vec![O::Imm(3), elem_off], 0);
                                let bit_shift = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHLREV_B32", bit_shift, vec![O::Imm(3), byte_lane], 0);
                                let w = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_MOV_B32", w, vec![O::Imm(0)], 0);
                                for (k, &vr) in slots.iter().enumerate() {
                                    let eq = O::R(self.vreg(Class::S, 1), 0);
                                    self.valu("V_CMP_EQ_U32", eq, vec![word_idx, O::Imm(k as u32)], 0);
                                    self.valu("V_CNDMASK_B32", w, vec![w, O::R(vr, 0), eq], 0);
                                }
                                let shifted = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHRREV_B32", shifted, vec![bit_shift, w], 0);
                                self.valu("V_AND_B32", O::R(d, c as u8), vec![O::Imm(mask), shifted], 0);
                            }
                        } else if ty.scalar() == Scalar::Bool {
                            let word_idx = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_LSHRREV_B32", word_idx, vec![O::Imm(2), off_v], 0);
                            let d = self.def_s_n(r);
                            for c in 0..n as usize {
                                let raw_v = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_MOV_B32", raw_v, vec![O::Imm(0)], 0);
                                for (k, &vr) in slots.iter().enumerate() {
                                    if k < c {
                                        continue;
                                    }
                                    let eq = O::R(self.vreg(Class::S, 1), 0);
                                    self.valu("V_CMP_EQ_U32", eq, vec![word_idx, O::Imm((k - c) as u32)], 0);
                                    self.valu("V_CNDMASK_B32", raw_v, vec![raw_v, O::R(vr, 0), eq], 0);
                                }
                                self.valu("V_CMP_NE_U32", O::R(d, c as u8), vec![raw_v, O::Imm(0)], 0);
                            }
                        } else {
                            let d = self.def_v(r);
                            let word_idx = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_LSHRREV_B32", word_idx, vec![O::Imm(2), off_v], 0);
                            for c in 0..n as usize {
                                self.valu("V_MOV_B32", O::R(d, c as u8), vec![O::Imm(0)], 0);
                                for (k, &vr) in slots.iter().enumerate() {
                                    if k < c {
                                        continue;
                                    }
                                    let eq = O::R(self.vreg(Class::S, 1), 0);
                                    self.valu("V_CMP_EQ_U32", eq, vec![word_idx, O::Imm((k - c) as u32)], 0);
                                    self.valu("V_CNDMASK_B32", O::R(d, c as u8), vec![O::R(d, c as u8), O::R(vr, 0), eq], 0);
                                }
                            }
                        }
                    }
                }
            }
            Op::Store(space @ (Space::Private(idx) | Space::RayPayload(idx) | Space::HitAttribute(idx) | Space::CallableData(idx)), off, v) => {
                let ty = self.ty(*v);
                let n = Self::dwords(ty);
                let key = Self::priv_key(*space, *idx);
                if let Some(&(base_bytes, size_bytes)) = self.priv_scratch.get(&key) {
                    self.emit_priv_scratch_store(*space, *off, *v, ty, base_bytes, size_bytes)?;
                } else {
                    let slots = self.priv_slots.get(&key).cloned().ok_or_else(|| {
                        Error::Internal(format!("private slot {space:?} not preallocated"))
                    })?;
                    if let Some(byte_off) = self.consts.get(off).copied() {
                        let elem_bytes = ty.scalar().bytes();
                        if elem_bytes < 4 {
                            if byte_off % elem_bytes != 0 {
                                return unsup("unaligned private store");
                            }
                            let mask = (1u32 << (elem_bytes * 8)) - 1;
                            for c in 0..ty.comps() {
                                let elem_off = byte_off + (c as u32) * elem_bytes;
                                let word = (elem_off / 4) as usize;
                                let shift = (elem_off % 4) * 8;
                                let dst = *slots.get(word).ok_or_else(|| {
                                    Error::Unsupported(format!(
                                        "constant offset {elem_off} out of range for {space:?} slot ({} dwords)",
                                        slots.len()
                                    ))
                                })?;
                                let src = self.src(*v, c as u8)?;
                                let masked = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_AND_B32", masked, vec![O::Imm(mask), src], 0);
                                let shifted = if shift > 0 {
                                    let sh = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_LSHLREV_B32", sh, vec![O::Imm(shift), masked], 0);
                                    sh
                                } else {
                                    masked
                                };
                                let cleared = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_AND_B32", cleared, vec![O::Imm(!(mask << shift)), O::R(dst, 0)], 0);
                                self.valu("V_OR_B32", O::R(dst, 0), vec![cleared, shifted], 0);
                            }
                        } else {
                            if byte_off % 4 != 0 {
                                return unsup("unaligned private store");
                            }
                            let base = (byte_off / 4) as usize;
                            for c in 0..n as usize {
                                let s = if ty.scalar() == Scalar::Bool {
                                    match self.src(*v, c as u8)? {
                                        O::Imm(b) => O::Imm(u32::from(b != 0)),
                                        m => {
                                            let vg = O::R(self.vreg(Class::V, 1), 0);
                                            self.valu("V_CNDMASK_B32", vg, vec![O::Imm(0), O::Imm(1), m], 0);
                                            vg
                                        }
                                    }
                                } else {
                                    self.src(*v, c as u8)?
                                };
                                let dst = *slots.get(base + c).ok_or_else(|| {
                                    Error::Unsupported(format!(
                                        "constant offset {byte_off} out of range for {space:?} slot ({} dwords)",
                                        slots.len()
                                    ))
                                })?;
                                self.valu("V_MOV_B32", O::R(dst, 0), vec![s], 0);
                            }
                        }
                    } else {
                        let elem_bytes = ty.scalar().bytes();
                        let off_v = self.src(*off, 0)?;
                        if elem_bytes < 4 {
                            let mask = (1u32 << (elem_bytes * 8)) - 1;
                            let mask_v = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_MOV_B32", mask_v, vec![O::Imm(mask)], 0);
                            for c in 0..ty.comps() {
                                let elem_off = if c == 0 {
                                    off_v
                                } else {
                                    let eo = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_ADD_NC_U32", eo, vec![O::Imm((c as u32) * elem_bytes), off_v], 0);
                                    eo
                                };
                                let word_idx = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHRREV_B32", word_idx, vec![O::Imm(2), elem_off], 0);
                                let byte_lane = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_AND_B32", byte_lane, vec![O::Imm(3), elem_off], 0);
                                let bit_shift = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHLREV_B32", bit_shift, vec![O::Imm(3), byte_lane], 0);

                                let src = self.src(*v, c as u8)?;
                                let masked = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_AND_B32", masked, vec![mask_v, src], 0);
                                let shifted = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHLREV_B32", shifted, vec![bit_shift, masked], 0);
                                let field_mask = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_LSHLREV_B32", field_mask, vec![bit_shift, mask_v], 0);
                                let clear_mask = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_NOT_B32", clear_mask, vec![field_mask], 0);

                                for (k, &dst) in slots.iter().enumerate() {
                                    let eq = O::R(self.vreg(Class::S, 1), 0);
                                    self.valu("V_CMP_EQ_U32", eq, vec![word_idx, O::Imm(k as u32)], 0);
                                    let cleared = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_AND_B32", cleared, vec![clear_mask, O::R(dst, 0)], 0);
                                    let updated = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_OR_B32", updated, vec![cleared, shifted], 0);
                                    self.valu("V_CNDMASK_B32", O::R(dst, 0), vec![O::R(dst, 0), updated, eq], 0);
                                }
                            }
                        } else {
                            let word_idx = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_LSHRREV_B32", word_idx, vec![O::Imm(2), off_v], 0);
                            for c in 0..n as usize {
                                let s = if ty.scalar() == Scalar::Bool {
                                    match self.src(*v, c as u8)? {
                                        O::Imm(b) => O::Imm(u32::from(b != 0)),
                                        m => {
                                            let vg = O::R(self.vreg(Class::V, 1), 0);
                                            self.valu("V_CNDMASK_B32", vg, vec![O::Imm(0), O::Imm(1), m], 0);
                                            vg
                                        }
                                    }
                                } else {
                                    self.src(*v, c as u8)?
                                };
                                for (k, &dst) in slots.iter().enumerate() {
                                    if k < c {
                                        continue;
                                    }
                                    let eq = O::R(self.vreg(Class::S, 1), 0);
                                    self.valu("V_CMP_EQ_U32", eq, vec![word_idx, O::Imm((k - c) as u32)], 0);
                                    self.valu("V_CNDMASK_B32", O::R(dst, 0), vec![O::R(dst, 0), s, eq], 0);
                                }
                            }
                        }
                    }
                }
            }
            Op::Load(Space::Push, off) if self.abi.inline_push_dwords > 0 => {
                let base_sgpr = self
                    .abi
                    .push_sgpr()
                    .ok_or_else(|| Error::Internal("inline push load without push_sgpr".into()))?;
                let byte_off = self
                    .consts
                    .get(off)
                    .copied()
                    .ok_or_else(|| Error::Internal("inline push load requires constant offset".into()))?;
                let r = res.unwrap();
                let ty = self.ty(r);
                if (byte_off % 4) != 0
                    || !matches!(ty.scalar(), atrium_gir::Scalar::F32 | atrium_gir::Scalar::I32)
                {
                    return Err(Error::Internal("inline push load alignment or scalar mismatch".into()));
                }
                let word_off = byte_off / 4;
                let n = Self::dwords(ty);
                if word_off + u32::from(n) > u32::from(self.abi.inline_push_dwords) {
                    return Err(Error::Internal("inline push load out of bounds".into()));
                }
                let first_sgpr = base_sgpr + (word_off as u8);
                if n == 1 && ty == Ty::I32 {
                    self.smem_sgpr.insert(r, O::PS(first_sgpr));
                }
                let d = self.def_v(r);
                for k in 0..n {
                    self.valu("V_MOV_B32", O::R(d, k), vec![O::PS(first_sgpr + k)], 0);
                }
            }
            Op::Load(space, off) if self.smem_ok(*space, *off, res.unwrap()) => {
                let sbase = self.saddr(*space)?;
                let r = res.unwrap();
                let n = Self::dwords(self.ty(r));
                let name = ["S_LOAD_B32", "S_LOAD_B64", "S_LOAD_B96", "S_LOAD_B128"][n as usize - 1];
                let (soff, ioff) = match self.consts.get(off).copied() {
                    Some(k) => (None, k as i32),
                    None => {
                        let (a, k) = self.address(*off)?;
                        let t = self.vreg(Class::S, 1);
                        self.mi.push(MI::Valu { name: "V_READFIRSTLANE_B32", dst: O::R(t, 0), sdst: None, src: vec![a], neg: 0 });
                        (Some(O::R(t, 0)), k)
                    }
                };
                let sd = self.vreg(Class::S, n);
                self.mi.push(MI::Smem { name, sdst: O::R(sd, 0), sbase, soff, ioff });
                self.smem_vec_sgpr.insert(r, sd);
                if n == 1 && self.ty(r) == Ty::I32 {
                    self.smem_sgpr.insert(r, O::R(sd, 0));
                }
                let d = self.def_v(r);
                for k in 0..n {
                    self.valu("V_MOV_B32", O::R(d, k), vec![O::R(sd, k)], 0);
                }
            }
            Op::Load(space, off) => {
                let is_phys_global = *space == Space::PhysicalGlobal;
                let saddr = if is_phys_global {
                    O::Imm(u32::from(crate::asm::NULL))
                } else {
                    self.saddr(*space)?
                };
                let (vaddr, ioff) = if is_phys_global {
                    (self.vgroup(*off)?, 0i32)
                } else {
                    self.address(*off)?
                };
                let r = res.unwrap();
                let ty = self.ty(r);
                if ty == Ty::BOOL {
                    return unsup("bool load");
                }
                let d = self.def_v(r);
                let th = match *space {
                    Space::Buffer { set, binding } if self.stream_nt_buffers.contains(&(set, binding)) => 1,
                    _ => 0,
                };
                let mem_scope = if self.has_mem_barrier { 2 } else { 0 };
                let robust_buf = match *space {
                    Space::Buffer { set, binding } if self.robust_buffer_access => Some((set, binding)),
                    _ => None,
                };
                if matches!(ty.scalar(), Scalar::I8 | Scalar::I16 | Scalar::F16) && ty.comps() > 1 {
                    let elem = ty.scalar().bytes() as usize;
                    let name = if elem == 1 { "GLOBAL_LOAD_U8" } else { "GLOBAL_LOAD_U16" };
                    if robust_buf.is_some() {
                        for k in 0..ty.comps() {
                            self.valu("V_MOV_B32", O::R(d, k as u8), vec![O::Imm(0)], 0);
                        }
                    }
                    for k in 0..ty.comps() {
                        let (vk, ik) = if is_phys_global {
                            (vaddr, ioff + (k * elem) as i32)
                        } else {
                            self.global_address_plus(vaddr, ioff, (k * elem) as i32)
                        };
                        let rb_save = robust_buf.and_then(|(set, binding)| {
                            let mask = self.emit_buffer_bounds_mask(set, binding, vk, ik, elem as u32)?;
                            let s = self.vreg(Class::S, 1);
                            self.salu("S_AND_SAVEEXEC_B32", O::R(s, 0), vec![mask]);
                            Some(s)
                        });
                        self.mi.push(MI::Global {
                            name,
                            vdst: Some(O::R(d, k as u8)),
                            vaddr: vk,
                            saddr,
                            data: None,
                            ioff: ik,
                            th,
                            scope: mem_scope,
                        });
                        if let Some(s) = rb_save {
                            self.salu("S_MOV_B32", O::Exec, vec![O::R(s, 0)]);
                        }
                    }
                } else if matches!(ty, Ty::I8 | Ty::I16 | Ty::F16) {
                    let name = if ty == Ty::I8 { "GLOBAL_LOAD_U8" } else { "GLOBAL_LOAD_U16" };
                    let elem = ty.scalar().bytes() as u32;
                    let rb_save = robust_buf.and_then(|(set, binding)| {
                        self.valu("V_MOV_B32", O::R(d, 0), vec![O::Imm(0)], 0);
                        let mask = self.emit_buffer_bounds_mask(set, binding, vaddr, ioff, elem)?;
                        let s = self.vreg(Class::S, 1);
                        self.salu("S_AND_SAVEEXEC_B32", O::R(s, 0), vec![mask]);
                        Some(s)
                    });
                    self.mi.push(MI::Global { name, vdst: Some(O::R(d, 0)), vaddr, saddr, data: None, ioff, th, scope: mem_scope });
                    if let Some(s) = rb_save {
                        self.salu("S_MOV_B32", O::Exec, vec![O::R(s, 0)]);
                    }
                } else if let Some((set, binding)) = robust_buf {
                    let total_dw = Self::dwords(ty);
                    for k in 0..total_dw {
                        self.valu("V_MOV_B32", O::R(d, k), vec![O::Imm(0)], 0);
                    }
                    for dw in 0..total_dw {
                        let (vk, ik) = if dw == 0 {
                            (vaddr, ioff)
                        } else {
                            self.global_address_plus(vaddr, ioff, i32::from(dw) * 4)
                        };
                        if let Some(mask) = self.emit_buffer_bounds_mask(set, binding, vk, ik, 4) {
                            let s = self.vreg(Class::S, 1);
                            self.salu("S_AND_SAVEEXEC_B32", O::R(s, 0), vec![mask]);
                            self.mi.push(MI::Global { name: "GLOBAL_LOAD_B32", vdst: Some(O::R(d, dw)), vaddr: vk, saddr, data: None, ioff: ik, th, scope: mem_scope });
                            self.salu("S_MOV_B32", O::Exec, vec![O::R(s, 0)]);
                        } else {
                            self.mi.push(MI::Global { name: "GLOBAL_LOAD_B32", vdst: Some(O::R(d, dw)), vaddr: vk, saddr, data: None, ioff: ik, th, scope: mem_scope });
                        }
                    }
                } else {
                    let total_dw = Self::dwords(ty);
                    let mut done = 0u8;
                    while done < total_dw {
                        let chunk = (total_dw - done).min(4);
                        let name = ["GLOBAL_LOAD_B32", "GLOBAL_LOAD_B64", "GLOBAL_LOAD_B96", "GLOBAL_LOAD_B128"][(chunk - 1) as usize];
                        let (vk, ik) = if done == 0 {
                            (vaddr, ioff)
                        } else if is_phys_global {
                            (vaddr, ioff + i32::from(done) * 4)
                        } else {
                            self.global_address_plus(vaddr, ioff, i32::from(done) * 4)
                        };
                        self.mi.push(MI::Global { name, vdst: Some(O::R(d, done)), vaddr: vk, saddr, data: None, ioff: ik, th, scope: mem_scope });
                        done += chunk;
                    }
                }
            }
            Op::Store(space, off, v) => {
                let is_phys_global = *space == Space::PhysicalGlobal;
                let save = if matches!(space, Space::Buffer { .. } | Space::PhysicalGlobal) {
                    self.mask_fragment_side_effect_start()
                } else {
                    None
                };
                let saddr = if is_phys_global {
                    O::Imm(u32::from(crate::asm::NULL))
                } else {
                    self.saddr(*space)?
                };
                let (vaddr, ioff) = if is_phys_global {
                    (self.vgroup(*off)?, 0i32)
                } else {
                    self.address(*off)?
                };
                let ty = self.ty(*v);
                if ty == Ty::BOOL {
                    return unsup("bool store");
                }
                let th = match *space {
                    Space::Buffer { set, binding } if self.stream_nt_buffers.contains(&(set, binding)) => 1,
                    _ => 0,
                };
                let robust_buf = match *space {
                    Space::Buffer { set, binding } if self.robust_buffer_access => Some((set, binding)),
                    _ => None,
                };
                let rb_store_save = robust_buf.and_then(|(set, binding)| {
                    let store_bytes = u32::from(Self::dwords(ty)) * 4;
                    let access_bytes = if matches!(ty.scalar(), Scalar::I8 | Scalar::I16 | Scalar::F16) {
                        u32::from(ty.scalar().bytes() as u8) * (ty.comps() as u32)
                    } else {
                        store_bytes
                    };
                    let mask = self.emit_buffer_bounds_mask(set, binding, vaddr, ioff, access_bytes)?;
                    let s = self.vreg(Class::S, 1);
                    self.salu("S_AND_SAVEEXEC_B32", O::R(s, 0), vec![mask]);
                    Some(s)
                });
                if matches!(ty.scalar(), Scalar::I8 | Scalar::I16 | Scalar::F16) && ty.comps() > 1 {
                    let elem = ty.scalar().bytes() as usize;
                    let name = if elem == 1 { "GLOBAL_STORE_B8" } else { "GLOBAL_STORE_B16" };
                    for k in 0..ty.comps() {
                        let (vk, ik) = if is_phys_global {
                            (vaddr, ioff + (k * elem) as i32)
                        } else {
                            self.global_address_plus(vaddr, ioff, (k * elem) as i32)
                        };
                        let s = self.src(*v, k as u8)?;
                        let dk = match s {
                            O::R(vr, c) if self.vregs[vr as usize].class == Class::V => O::R(vr, c),
                            _ => {
                                let t = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_MOV_B32", t, vec![s], 0);
                                t
                            }
                        };
                        let mem_scope = if self.has_mem_barrier { 2 } else { 0 };
                        self.mi.push(MI::Global {
                            name,
                            vdst: None,
                            vaddr: vk,
                            saddr,
                            data: Some(dk),
                            ioff: ik,
                            th,
                            scope: mem_scope,
                        });
                    }
                } else if matches!(ty, Ty::I8 | Ty::I16 | Ty::F16) {
                    let mem_scope = if self.has_mem_barrier { 2 } else { 0 };
                    let name = if ty == Ty::I8 { "GLOBAL_STORE_B8" } else { "GLOBAL_STORE_B16" };
                    let data = self.vgroup(*v)?;
                    self.mi.push(MI::Global { name, vdst: None, vaddr, saddr, data: Some(data), ioff, th, scope: mem_scope });
                } else {
                    let mem_scope = if self.has_mem_barrier { 2 } else { 0 };
                    let total_dw = Self::dwords(ty);
                    let O::R(vr, base_c) = self.vgroup(*v)? else { unreachable!() };
                    let mut done = 0u8;
                    while done < total_dw {
                        let chunk = (total_dw - done).min(4);
                        let name = ["GLOBAL_STORE_B32", "GLOBAL_STORE_B64", "GLOBAL_STORE_B96", "GLOBAL_STORE_B128"][(chunk - 1) as usize];
                        let (vk, ik) = if done == 0 {
                            (vaddr, ioff)
                        } else if is_phys_global {
                            (vaddr, ioff + i32::from(done) * 4)
                        } else {
                            self.global_address_plus(vaddr, ioff, i32::from(done) * 4)
                        };
                        self.mi.push(MI::Global { name, vdst: None, vaddr: vk, saddr, data: Some(O::R(vr, base_c + done)), ioff: ik, th, scope: mem_scope });
                        done += chunk;
                    }
                }
                if let Some(s) = rb_store_save {
                    self.salu("S_MOV_B32", O::Exec, vec![O::R(s, 0)]);
                }
                self.mask_fragment_side_effect_end(save);
            }
            Op::Atomic(o, space, off, v) => {
                let is_phys_global = *space == Space::PhysicalGlobal;
                let save = if matches!(space, Space::Buffer { .. } | Space::PhysicalGlobal) {
                    self.mask_fragment_side_effect_start()
                } else {
                    None
                };
                let saddr = if is_phys_global {
                    O::Imm(u32::from(crate::asm::NULL))
                } else {
                    self.saddr(*space)?
                };
                let (vaddr, ioff) = if is_phys_global {
                    (self.vgroup(*off)?, 0i32)
                } else {
                    self.address(*off)?
                };
                let is_64 = self.ty(*v) == Ty::I64;
                let name = if is_64 {
                    match o {
                        AtomicOp::Add => "GLOBAL_ATOMIC_ADD_U64",
                        AtomicOp::And => "GLOBAL_ATOMIC_AND_B64",
                        AtomicOp::Or => "GLOBAL_ATOMIC_OR_B64",
                        AtomicOp::Xor => "GLOBAL_ATOMIC_XOR_B64",
                        AtomicOp::SMin => "GLOBAL_ATOMIC_MIN_I64",
                        AtomicOp::SMax => "GLOBAL_ATOMIC_MAX_I64",
                        AtomicOp::UMin => "GLOBAL_ATOMIC_MIN_U64",
                        AtomicOp::UMax => "GLOBAL_ATOMIC_MAX_U64",
                        AtomicOp::Exchange => "GLOBAL_ATOMIC_SWAP_B64",
                        AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => {
                            return Err(Error::Internal("64-bit float global atomics are not supported".into()));
                        }
                    }
                } else {
                    match o {
                        AtomicOp::Add => "GLOBAL_ATOMIC_ADD_U32",
                        AtomicOp::FAdd => "GLOBAL_ATOMIC_ADD_F32",
                        AtomicOp::And => "GLOBAL_ATOMIC_AND_B32",
                        AtomicOp::Or => "GLOBAL_ATOMIC_OR_B32",
                        AtomicOp::Xor => "GLOBAL_ATOMIC_XOR_B32",
                        AtomicOp::SMin => "GLOBAL_ATOMIC_MIN_I32",
                        AtomicOp::SMax => "GLOBAL_ATOMIC_MAX_I32",
                        AtomicOp::FMin => "GLOBAL_ATOMIC_MIN_NUM_F32",
                        AtomicOp::FMax => "GLOBAL_ATOMIC_MAX_NUM_F32",
                        AtomicOp::UMin => "GLOBAL_ATOMIC_MIN_U32",
                        AtomicOp::UMax => "GLOBAL_ATOMIC_MAX_U32",
                        AtomicOp::Exchange => "GLOBAL_ATOMIC_SWAP_B32",
                    }
                };
                let r = res.unwrap();
                let used = self.uses.get(&r).copied().unwrap_or(0) > 0;
                if !is_phys_global && !is_64 && *o == AtomicOp::Add && self.u.is_uniform(*off) && save.is_none() {
                    if self.u.is_uniform(*v) {
                        return self.wave_atomic_add(name, saddr, vaddr, ioff, *v, r, used);
                    }
                    return self.wave_atomic_add_scan(name, saddr, vaddr, ioff, *v, r, used);
                }
                let data = self.vgroup(*v)?;
                let vdst = if used { Some(O::R(self.def_v(r), 0)) } else { None };
                // Device scope: other workgroups see the result.
                self.mi.push(MI::Global { name, vdst, vaddr, saddr, data: Some(data), ioff, th: used as u8, scope: 2 });
                self.mask_fragment_side_effect_end(save);
            }
            Op::AtomicCompareExchange(space, off, exp, des) => {
                let is_phys_global = *space == Space::PhysicalGlobal;
                let save = self.mask_fragment_side_effect_start();
                let saddr = if is_phys_global {
                    O::Imm(u32::from(crate::asm::NULL))
                } else {
                    self.saddr(*space)?
                };
                let (vaddr, ioff) = if is_phys_global {
                    (self.vgroup(*off)?, 0i32)
                } else {
                    self.address(*off)?
                };
                let r = res.unwrap();
                let used = self.uses.get(&r).copied().unwrap_or(0) > 0;
                let is_64 = self.ty(*des) == Ty::I64;
                let (name, data) = if is_64 {
                    // RDNA4 GLOBAL_ATOMIC_CMPSWAP_B64: VSRC[63:0] = desired, VSRC[127:64] = expected.
                    let data = self.vreg(Class::V, 4);
                    for c in 0..2u8 {
                        let d = self.src(*des, c)?;
                        self.valu("V_MOV_B32", O::R(data, c), vec![d], 0);
                        let e = self.src(*exp, c)?;
                        self.valu("V_MOV_B32", O::R(data, 2 + c), vec![e], 0);
                    }
                    ("GLOBAL_ATOMIC_CMPSWAP_B64", data)
                } else {
                    // RDNA4 GLOBAL_ATOMIC_CMPSWAP_B32: VSRC[31:0] = desired (src), VSRC[63:32] = expected (cmp).
                    let data = self.vreg(Class::V, 2);
                    let des_val = self.src(*des, 0)?;
                    self.valu("V_MOV_B32", O::R(data, 0), vec![des_val], 0);
                    let exp_val = self.src(*exp, 0)?;
                    self.valu("V_MOV_B32", O::R(data, 1), vec![exp_val], 0);
                    ("GLOBAL_ATOMIC_CMPSWAP_B32", data)
                };
                let vdst = if used { Some(O::R(self.def_v(r), 0)) } else { None };
                self.mi.push(MI::Global {
                    name,
                    vdst,
                    vaddr,
                    saddr,
                    data: Some(O::R(data, 0)),
                    ioff,
                    th: used as u8,
                    scope: 2,
                });
                self.mask_fragment_side_effect_end(save);
            }
            Op::Barrier => self.mi.push(MI::Barrier),
            Op::MemoryBarrier => self.mi.push(MI::MemoryBarrier),
            Op::ReadClock { .. } => {
                let spair = self.vreg(Class::S, 2);
                self.mi.push(MI::SendMsgRtnB64 {
                    sdst: O::R(spair, 0),
                    msg: 0x83, // MSG_RTN_GET_REALTIME
                });
                let d = self.def_v(res.unwrap());
                self.valu("V_MOV_B32", O::R(d, 0), vec![O::R(spair, 0)], 0);
                self.valu("V_MOV_B32", O::R(d, 1), vec![O::R(spair, 1)], 0);
            }
            Op::Subgroup(o, args) => self.subgroup(*o, args, res.unwrap())?,
            Op::Yield(vals) => {
                let targets = self.yields.last().cloned().unwrap_or_default();
                let pairs: Vec<(ValueId, ValueId)> = targets.iter().copied().zip(vals.iter().copied()).collect();
                self.parallel_copy(&pairs)?;
            }
            Op::Continue(vals) | Op::Break(vals) => {
                self.exec_live = false;
                let is_break = matches!(i.op, Op::Break(_));
                let l = self.loops.last().ok_or_else(|| Error::Internal("break outside loop".into()))?;
                let (slots, mask) = if is_break { (l.results.clone(), l.brk) } else { (l.params.clone(), l.cont) };
                let pairs: Vec<(ValueId, ValueId)> = slots.iter().copied().zip(vals.iter().copied()).collect();
                self.parallel_copy(&pairs)?;
                self.salu("S_OR_B32", O::R(mask, 0), vec![O::R(mask, 0), O::Exec]);
                self.salu("S_MOV_B32", O::Exec, vec![O::Imm(0)]);
            }
            Op::Export(vals) => {
                for (k, v) in vals.iter().enumerate() {
                    if self.fused_ps_outputs.contains(&k) {
                        continue;
                    }
                    if self.f.stage == Stage::Fragment {
                        if let Some(OutputKind::Location(loc)) = self.f.outputs.get(k).map(|o| o.kind) {
                            let Some(phys) = phys_export_slot(self.mrt_remap, loc) else {
                                continue;
                            };
                            if self.simple_ps_return
                                && (self.fp16_export_mask & (1u8 << phys)) != 0
                                && self.f.outputs.get(k).is_some_and(|o| o.ty.scalar() == Scalar::F32)
                            {
                                let rg = self.vreg(Class::V, 1);
                                let ba = self.vreg(Class::V, 1);
                                if let Some(parts) = self.constructs.get(v).cloned() {
                                    self.emit_pack_fp16_pair_vals(
                                        O::R(rg, 0),
                                        parts.first().copied(),
                                        0,
                                        parts.get(1).copied(),
                                        0,
                                    )?;
                                    self.emit_pack_fp16_pair_vals(
                                        O::R(ba, 0),
                                        parts.get(2).copied(),
                                        0,
                                        parts.get(3).copied(),
                                        1.0f32.to_bits(),
                                    )?;
                                } else {
                                    let comps = self.ty(*v).comps() as u8;
                                    let s0 = if comps > 0 { self.src(*v, 0)? } else { O::Imm(0) };
                                    let s1 = if comps > 1 { self.src(*v, 1)? } else { O::Imm(0) };
                                    let s2 = if comps > 2 { self.src(*v, 2)? } else { O::Imm(0) };
                                    let s3 = if comps > 3 { self.src(*v, 3)? } else { O::Imm(1.0f32.to_bits()) };
                                    self.emit_pack_fp16_pair(O::R(rg, 0), s0, s1);
                                    self.emit_pack_fp16_pair(O::R(ba, 0), s2, s3);
                                }
                                self.fused_fp16_exports.insert(k, (rg, ba));
                                continue;
                            }
                        }
                    }
                    let n = self.ty(*v).comps() as u8;
                    for c in 0..n {
                        let s = self.src(*v, c)?;
                        self.valu("V_MOV_B32", O::R(self.exp_regs[k], c), vec![s], 0);
                    }
                }
            }
            Op::Return => {
                if !self.simple_ps_return {
                    self.exec_live = false;
                    let r = self.ret;
                    self.salu("S_OR_B32", O::R(r, 0), vec![O::R(r, 0), O::Exec]);
                    self.salu("S_MOV_B32", O::Exec, vec![O::Imm(0)]);
                }
            }
            Op::Discard => {
                self.exec_live = false;
                let k = self.killed;
                self.salu("S_OR_B32", O::R(k, 0), vec![O::R(k, 0), O::Exec]);
                self.salu("S_MOV_B32", O::Exec, vec![O::Imm(0)]);
            }
            Op::Demote => {
                let k = self.killed;
                self.salu("S_OR_B32", O::R(k, 0), vec![O::R(k, 0), O::Exec]);
            }
            Op::Deriv(op, a) => {
                let x = self.in_vgpr(*a)?;
                let d = O::R(self.def_v(res.unwrap()), 0);
                let deriv_axis = |me: &mut Self, ctrl_hi: u16, ctrl_lo: u16, dst: O| {
                    let hi = O::R(me.vreg(Class::V, 1), 0);
                    let lo = O::R(me.vreg(Class::V, 1), 0);
                    me.mi.push(MI::MovDpp { vdst: hi, src: x, ctrl: ctrl_hi });
                    me.mi.push(MI::MovDpp { vdst: lo, src: x, ctrl: ctrl_lo });
                    me.valu("V_SUB_F32", dst, vec![hi, lo], 0);
                };
                match op {
                    DerivOp::DPdx => deriv_axis(self, 0xf5, 0xa0, d),
                    DerivOp::DPdy => deriv_axis(self, 0xee, 0x44, d),
                    DerivOp::Fwidth => {
                        let dx = O::R(self.vreg(Class::V, 1), 0);
                        let dy = O::R(self.vreg(Class::V, 1), 0);
                        deriv_axis(self, 0xf5, 0xa0, dx);
                        deriv_axis(self, 0xee, 0x44, dy);
                        self.valu("V_AND_B32", dx, vec![dx, O::Imm(0x7fff_ffff)], 0);
                        self.valu("V_AND_B32", dy, vec![dy, O::Imm(0x7fff_ffff)], 0);
                        self.valu("V_ADD_F32", d, vec![dx, dy], 0);
                    }
                }
            }
            Op::ImageSample { image, sampler, coord, dim } => {
                let rsrc = self.image_rsrc(*image)?;
                let samp = self.sampler_rsrc(*sampler)?;
                let (coords, hw_dim) = self.sample_coord_dim(*coord, *dim)?;
                let vaddr = self.pack_vaddr(&coords);
                let vdst = O::R(self.def_v(res.unwrap()), 0);
                let name = if self.f.stage == Stage::Fragment { "IMAGE_SAMPLE" } else { "IMAGE_SAMPLE_LZ" };
                self.mi.push(MI::Sample {
                    name,
                    vdst,
                    vaddr,
                    rsrc,
                    samp,
                    dim: hw_dim,
                    dmask: 0xf,
                    unorm: false,
                    addr_count: coords.len() as u8,
                });
            }
            Op::ImageSampleBias { image, sampler, coord, bias, dim } => {
                let rsrc = self.image_rsrc(*image)?;
                let samp = self.sampler_rsrc(*sampler)?;
                let (coords, hw_dim) = self.sample_coord_dim(*coord, *dim)?;
                let b = self.src(*bias, 0)?;
                let (name, args) = if self.f.stage == Stage::Fragment {
                    let mut a = Vec::with_capacity(1 + coords.len());
                    a.push(b);
                    a.extend(coords);
                    ("IMAGE_SAMPLE_B", a)
                } else {
                    let mut a = coords;
                    a.push(b);
                    ("IMAGE_SAMPLE_L", a)
                };
                let vaddr = self.pack_vaddr(&args);
                let vdst = O::R(self.def_v(res.unwrap()), 0);
                self.mi.push(MI::Sample {
                    name,
                    vdst,
                    vaddr,
                    rsrc,
                    samp,
                    dim: hw_dim,
                    dmask: 0xf,
                    unorm: false,
                    addr_count: args.len() as u8,
                });
            }
            Op::ImageSampleLod { image, sampler, coord, lod, dim } => {
                let rsrc = self.image_rsrc(*image)?;
                let samp = self.sampler_rsrc(*sampler)?;
                let (coords, hw_dim) = self.sample_coord_dim(*coord, *dim)?;
                let ls = self.src(*lod, 0)?;
                let mut args = coords;
                args.push(ls);
                let vaddr = self.pack_vaddr(&args);
                let vdst = O::R(self.def_v(res.unwrap()), 0);
                self.mi.push(MI::Sample {
                    name: "IMAGE_SAMPLE_L",
                    vdst,
                    vaddr,
                    rsrc,
                    samp,
                    dim: hw_dim,
                    dmask: 0xf,
                    unorm: false,
                    addr_count: args.len() as u8,
                });
            }
            Op::ImageGather { image, sampler, coord, component, dim } => {
                let rsrc = self.image_rsrc(*image)?;
                let samp = self.sampler_rsrc(*sampler)?;
                let (coords, hw_dim) = self.sample_coord_dim(*coord, *dim)?;
                let vaddr = self.pack_vaddr(&coords);
                let vdst = O::R(self.def_v(res.unwrap()), 0);
                self.mi.push(MI::Sample {
                    name: "IMAGE_GATHER4_LZ",
                    vdst,
                    vaddr,
                    rsrc,
                    samp,
                    dim: hw_dim,
                    dmask: 1u8 << (*component & 3),
                    unorm: false,
                    addr_count: coords.len() as u8,
                });
            }
            Op::ImageSampleDref { image, sampler, coord, dref, lod, dim } => {
                let rsrc = self.image_rsrc(*image)?;
                let samp = self.sampler_rsrc(*sampler)?;
                let (coords, hw_dim) = self.sample_coord_dim(*coord, *dim)?;
                let d = self.src(*dref, 0)?;
                let mut args = Vec::with_capacity(2 + coords.len());
                args.push(d);
                args.extend(coords);
                let name = if let Some(l) = lod {
                    args.push(self.src(*l, 0)?);
                    "IMAGE_SAMPLE_C_L"
                } else {
                    "IMAGE_SAMPLE_C_LZ"
                };
                let vaddr = self.pack_vaddr(&args);
                let vdst = O::R(self.def_v(res.unwrap()), 0);
                self.mi.push(MI::Sample {
                    name,
                    vdst,
                    vaddr,
                    rsrc,
                    samp,
                    dim: hw_dim,
                    dmask: 0x1,
                    unorm: false,
                    addr_count: args.len() as u8,
                });
            }
            Op::ImageLoad { image, coord, lod, sample, dim } => {
                if dim.is_subpass() {
                    if self.f.stage != Stage::Fragment {
                        return unsup("SubpassData ImageLoad is only supported in Fragment stage");
                    }
                    if lod.is_some() {
                        return unsup("SubpassData ImageLoad does not support lod");
                    }
                    if *dim == ImageDim::SubpassData && sample.is_some() {
                        return unsup("SubpassData (MS=0) ImageLoad does not support sample");
                    }
                    if *dim == ImageDim::SubpassDataMs && sample.is_none() {
                        return unsup("SubpassDataMs (MS=1) ImageLoad requires sample");
                    }
                    if self.ty(*coord).comps() != 2 {
                        return unsup("SubpassData ImageLoad requires ivec2 offset");
                    }
                    let rsrc = self.image_rsrc(*image)?;
                    let va = self.vreg(Class::V, if sample.is_some() { 3 } else { 2 });
                    for (axis, bit) in [
                        (0u8, crate::ps_input::POS_X_FLOAT),
                        (1u8, crate::ps_input::POS_Y_FLOAT),
                    ] {
                        let fc = O::PV(self.ps_vgpr(bit));
                        let fl = self.vreg(Class::V, 1);
                        self.valu("V_FLOOR_F32", O::R(fl, 0), vec![fc], 0);
                        let ip = self.vreg(Class::V, 1);
                        self.valu("V_CVT_I32_F32", O::R(ip, 0), vec![O::R(fl, 0)], 0);
                        let off = self.src(*coord, axis)?;
                        self.valu("V_ADD_NC_U32", O::R(va, axis), vec![O::R(ip, 0), off], 0);
                    }
                    let (hw_dim, addr_count) = if let Some(s) = sample {
                        let ss = self.src(*s, 0)?;
                        self.valu("V_MOV_B32", O::R(va, 2), vec![ss], 0);
                        (6u8, 3u8)
                    } else {
                        (1u8, 2u8)
                    };
                    let vdst = O::R(self.def_v(res.unwrap()), 0);
                    let mem_scope = if self.has_mem_barrier { 2 } else { 0 };
                    self.mi.push(MI::Image {
                        name: "IMAGE_LOAD",
                        vdst: Some(vdst),
                        vaddr: O::R(va, 0),
                        rsrc,
                        data: None,
                        dim: hw_dim,
                        dmask: 0xf,
                        th: 0,
                        scope: mem_scope,
                        r128: false,
                        addr_count,
                    });
                } else {
                    let rsrc = self.image_rsrc(*image)?;
                    let (n, base_hw_dim) = Self::image_atomic_dim_comps(*dim)?;
                    let (hw_dim, name, vaddr, addr_count) = match (sample, lod) {
                        (Some(s), _) => {
                            let va = self.vreg(Class::V, n + 1);
                            for c in 0..n {
                                let sc = self.src(*coord, c)?;
                                self.valu("V_MOV_B32", O::R(va, c), vec![sc], 0);
                            }
                            let ss = self.src(*s, 0)?;
                            self.valu("V_MOV_B32", O::R(va, n), vec![ss], 0);
                            let ms_dim = if n == 2 { 6 } else { 7 };
                            (ms_dim, "IMAGE_LOAD", O::R(va, 0), n + 1)
                        }
                        (None, None) => {
                            (base_hw_dim, "IMAGE_LOAD", self.vgroup(*coord)?, n)
                        }
                        (None, Some(l)) => {
                            let va = self.vreg(Class::V, n + 1);
                            for c in 0..n {
                                let s = self.src(*coord, c)?;
                                self.valu("V_MOV_B32", O::R(va, c), vec![s], 0);
                            }
                            let ls = self.src(*l, 0)?;
                            self.valu("V_MOV_B32", O::R(va, n), vec![ls], 0);
                            (base_hw_dim, "IMAGE_LOAD_MIP", O::R(va, 0), n + 1)
                        }
                    };
                    let vdst = O::R(self.def_v(res.unwrap()), 0);
                    let mem_scope = if self.has_mem_barrier { 2 } else { 0 };
                    self.mi.push(MI::Image {
                        name,
                        vdst: Some(vdst),
                        vaddr,
                        rsrc,
                        data: None,
                        dim: hw_dim,
                        dmask: 0xf,
                        th: 0,
                        scope: mem_scope,
                        r128: false,
                        addr_count,
                    });
                }
            }
            Op::ImageStore { image, coord, texel, dim } => {
                let save = self.mask_fragment_side_effect_start();
                let rsrc = self.image_rsrc(*image)?;
                let (n, hw_dim) = Self::image_atomic_dim_comps(*dim)?;
                let vaddr = self.vgroup(*coord)?;
                let data = self.vgroup(*texel)?;
                self.mi.push(MI::Image {
                    name: "IMAGE_STORE",
                    vdst: None,
                    vaddr,
                    rsrc,
                    data: Some(data),
                    dim: hw_dim,
                    dmask: 0xf,
                    th: 0,
                    scope: 2,
                    r128: false,
                    addr_count: n,
                });
                self.mask_fragment_side_effect_end(save);
            }
            Op::ImageAtomic { op, image, coord, val, dim } => {
                let save = self.mask_fragment_side_effect_start();
                let (needed_comps, hw_dim) = Self::image_atomic_dim_comps(*dim)?;
                let rsrc = self.image_rsrc(*image)?;
                let mut coords = Vec::with_capacity(needed_comps as usize);
                for c in 0..needed_comps {
                    coords.push(self.src(*coord, c)?);
                }
                let vaddr = self.pack_vaddr(&coords);
                let name = match op {
                    AtomicOp::Add => "IMAGE_ATOMIC_ADD_UINT",
                    AtomicOp::And => "IMAGE_ATOMIC_AND",
                    AtomicOp::Or => "IMAGE_ATOMIC_OR",
                    AtomicOp::Xor => "IMAGE_ATOMIC_XOR",
                    AtomicOp::SMin => "IMAGE_ATOMIC_MIN_INT",
                    AtomicOp::SMax => "IMAGE_ATOMIC_MAX_INT",
                    AtomicOp::UMin => "IMAGE_ATOMIC_MIN_UINT",
                    AtomicOp::UMax => "IMAGE_ATOMIC_MAX_UINT",
                    AtomicOp::Exchange => "IMAGE_ATOMIC_SWAP",
                    AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => {
                        return unsup("floating-point image atomics are not supported");
                    }
                };
                let r = res.unwrap();
                let used = self.uses.get(&r).copied().unwrap_or(0) > 0;
                let val_op = self.src(*val, 0)?;
                let (vdst, data_reg) = if used {
                    let d = self.def_v(r);
                    self.valu("V_MOV_B32", O::R(d, 0), vec![val_op], 0);
                    (Some(O::R(d, 0)), O::R(d, 0))
                } else {
                    let t = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_MOV_B32", t, vec![val_op], 0);
                    (None, t)
                };
                self.mi.push(MI::Image {
                    name,
                    vdst,
                    vaddr,
                    rsrc,
                    data: Some(data_reg),
                    dim: hw_dim,
                    dmask: 0x1,
                    th: used as u8,
                    scope: 2,
                    r128: false,
                    addr_count: needed_comps,
                });
                self.mask_fragment_side_effect_end(save);
            }
            Op::ImageAtomicCompareExchange { image, coord, expected, desired, dim } => {
                let save = self.mask_fragment_side_effect_start();
                let (needed_comps, hw_dim) = Self::image_atomic_dim_comps(*dim)?;
                let rsrc = self.image_rsrc(*image)?;
                let mut coords = Vec::with_capacity(needed_comps as usize);
                for c in 0..needed_comps {
                    coords.push(self.src(*coord, c)?);
                }
                let vaddr = self.pack_vaddr(&coords);
                let r = res.unwrap();
                let used = self.uses.get(&r).copied().unwrap_or(0) > 0;
                let pair = self.vreg(Class::V, 2);
                let des_op = self.src(*desired, 0)?;
                self.valu("V_MOV_B32", O::R(pair, 0), vec![des_op], 0);
                let exp_op = self.src(*expected, 0)?;
                self.valu("V_MOV_B32", O::R(pair, 1), vec![exp_op], 0);
                self.mi.push(MI::Image {
                    name: "IMAGE_ATOMIC_CMPSWAP",
                    vdst: if used { Some(O::R(pair, 0)) } else { None },
                    vaddr,
                    rsrc,
                    data: Some(O::R(pair, 0)),
                    dim: hw_dim,
                    dmask: 0x3,
                    th: used as u8,
                    scope: 2,
                    r128: false,
                    addr_count: needed_comps,
                });
                if used {
                    let dst = O::R(self.def_v(r), 0);
                    self.valu("V_MOV_B32", dst, vec![O::R(pair, 0)], 0);
                }
                self.mask_fragment_side_effect_end(save);
            }
            Op::ImageQuerySize { image, lod } => {
                let O::R(rsrc_vr, _) = self.image_rsrc(*image)? else {
                    return Err(Error::Internal("image_rsrc did not return a register".into()));
                };
                let out_id = res.unwrap();
                let comps = self.ty(out_id).comps();
                let dst = self.def_v(out_id);
                self.emit_image_query_size(rsrc_vr, *lod, dst, comps)?;
            }
            Op::ImageQueryLevels { image } => {
                let O::R(rsrc_vr, _) = self.image_rsrc(*image)? else {
                    return Err(Error::Internal("image_rsrc did not return a register".into()));
                };
                let dst = self.def_v(res.unwrap());
                self.emit_image_query_levels(rsrc_vr, dst);
            }
            Op::RayQueryInitialize {
                rq,
                rq_index,
                accel,
                ray_flags,
                cull_mask,
                origin,
                t_min,
                direction,
                t_max,
            } => {
                let v_base = rq_index.map(|idx| self.rq_array_elem_addr(*rq, idx)).transpose()?;
                self.ray_query_init(*rq, *accel, *ray_flags, *cull_mask, *origin, *t_min, *direction, *t_max)?;
                if let Some(vb) = v_base {
                    self.scratch_store_rq_state(*rq, vb, false)?;
                }
            }
            Op::RayQueryProceed { rq, rq_index } => {
                let v_base = rq_index.map(|idx| self.rq_array_elem_addr(*rq, idx)).transpose()?;
                if let Some(vb) = v_base {
                    self.scratch_load_rq_state(*rq, vb, true)?;
                }
                self.ray_query_proceed(*rq, res.unwrap())?;
                if let Some(vb) = v_base {
                    self.scratch_store_rq_state(*rq, vb, true)?;
                }
            }
            Op::RayQueryTerminate { rq, rq_index } => {
                let v_base = rq_index.map(|idx| self.rq_array_elem_addr(*rq, idx)).transpose()?;
                if let Some(vb) = v_base {
                    self.scratch_load_rq_state(*rq, vb, true)?;
                }
                self.ray_query_terminate(*rq)?;
                if let Some(vb) = v_base {
                    self.scratch_store_rq_state(*rq, vb, true)?;
                }
            }
            Op::RayQueryGenerateIntersection { rq, rq_index, hit_t } => {
                let v_base = rq_index.map(|idx| self.rq_array_elem_addr(*rq, idx)).transpose()?;
                if let Some(vb) = v_base {
                    self.scratch_load_rq_state(*rq, vb, true)?;
                }
                self.ray_query_generate_intersection(*rq, *hit_t)?;
                if let Some(vb) = v_base {
                    self.scratch_store_rq_state(*rq, vb, true)?;
                }
            }
            Op::RayQueryConfirmIntersection { rq, rq_index } => {
                let v_base = rq_index.map(|idx| self.rq_array_elem_addr(*rq, idx)).transpose()?;
                if let Some(vb) = v_base {
                    self.scratch_load_rq_state(*rq, vb, true)?;
                }
                self.ray_query_confirm_intersection(*rq)?;
                if let Some(vb) = v_base {
                    self.scratch_store_rq_state(*rq, vb, true)?;
                }
            }
            Op::RayQueryGet { rq, rq_index, field, committed } => {
                let v_base = rq_index.map(|idx| self.rq_array_elem_addr(*rq, idx)).transpose()?;
                if let Some(vb) = v_base {
                    self.scratch_load_rq_state(*rq, vb, false)?;
                }
                self.ray_query_get(*rq, *field, *committed, res.unwrap())?;
            }
            Op::TraceRay { .. } | Op::ExecuteCallable { .. } => {
                return unsup("TraceRay/ExecuteCallable require compile_rt_uber_kernel")
            }
            Op::IgnoreIntersection | Op::TerminateRay | Op::ReportIntersection { .. } => {
                return unsup("IgnoreIntersection/TerminateRay/ReportIntersection require compile_rt_uber_kernel")
            }
            Op::LoadIndexed { set, binding, array_index, non_uniform, offset } => {
                self.emit_load_indexed(*set, *binding, *array_index, *non_uniform, *offset, res.unwrap())?;
            }
            Op::StoreIndexed { set, binding, array_index, non_uniform, offset, val } => {
                self.emit_store_indexed(*set, *binding, *array_index, *non_uniform, *offset, *val)?;
            }
            Op::AtomicIndexed { op, set, binding, array_index, non_uniform, offset, val } => {
                self.emit_atomic_indexed(*op, *set, *binding, *array_index, *non_uniform, *offset, *val, res.unwrap())?;
            }
            Op::AtomicCompareExchangeIndexed { set, binding, array_index, non_uniform, offset, expected, desired } => {
                self.emit_atomic_cmpxchg_indexed(*set, *binding, *array_index, *non_uniform, *offset, *expected, *desired, res.unwrap())?;
            }
            Op::ImageSampleIndexed { image, sampler, coord, bias, lod, dref, dim } => {
                self.emit_image_sample_indexed(*image, *sampler, *coord, *bias, *lod, *dref, *dim, res.unwrap())?;
            }
            Op::ImageLoadIndexed { set, binding, array_index, non_uniform, coord, lod, sample, dim } => {
                self.emit_image_load_indexed(*set, *binding, *array_index, *non_uniform, *coord, *lod, *sample, *dim, res.unwrap())?;
            }
            Op::ImageStoreIndexed { set, binding, array_index, non_uniform, coord, texel, dim } => {
                self.emit_image_store_indexed(*set, *binding, *array_index, *non_uniform, *coord, *texel, *dim)?;
            }
            Op::ImageQuerySizeIndexed { set, binding, array_index, non_uniform, lod } => {
                self.emit_image_query_size_indexed(*set, *binding, *array_index, *non_uniform, *lod, res.unwrap())?;
            }
            Op::ImageQueryLevelsIndexed { set, binding, array_index, non_uniform } => {
                self.emit_image_query_levels_indexed(*set, *binding, *array_index, *non_uniform, res.unwrap())?;
            }
            Op::ImageAtomicIndexed { op, set, binding, array_index, non_uniform, coord, val, dim } => {
                self.emit_image_atomic_indexed(*op, *set, *binding, *array_index, *non_uniform, *coord, *val, *dim, res.unwrap())?;
            }
            Op::ImageAtomicCompareExchangeIndexed { set, binding, array_index, non_uniform, coord, expected, desired, dim } => {
                self.emit_image_atomic_cmpxchg_indexed(*set, *binding, *array_index, *non_uniform, *coord, *expected, *desired, *dim, res.unwrap())?;
            }
            Op::ArrayLength { set, binding, member_offset, array_stride } => {
                self.emit_array_length(*set, *binding, *member_offset, *array_stride, res.unwrap())?;
            }
            Op::LoadAccelStructVa { set, binding, array_index, non_uniform } => {
                let d = self.def_v(res.unwrap());
                self.emit_indexed_with_bounds(
                    *array_index,
                    *non_uniform,
                    *set,
                    *binding,
                    DescriptorArrayKind::AccelerationStructure,
                    Some((d, 2)),
                    false,
                    |me, elem_va| {
                        let as_va = me.vreg(Class::S, 2);
                        me.mi.push(MI::Smem {
                            name: "S_LOAD_B64",
                            sdst: O::R(as_va, 0),
                            sbase: elem_va,
                            soff: None,
                            ioff: 0,
                        });
                        me.valu("V_MOV_B32", O::R(d, 0), vec![O::R(as_va, 0)], 0);
                        me.valu("V_MOV_B32", O::R(d, 1), vec![O::R(as_va, 1)], 0);
                        Ok(())
                    },
                )?;
            }
        }
        Ok(())
    }

    fn ensure_vgpr(&mut self, o: O) -> O {
        match o {
            O::PV(_) => o,
            O::R(vr, _) if self.vregs[vr as usize].class == Class::V => o,
            _ => {
                let t = self.vreg(Class::V, 1);
                self.valu("V_MOV_B32", O::R(t, 0), vec![o], 0);
                O::R(t, 0)
            }
        }
    }

    fn ensure_sgpr(&mut self, o: O) -> O {
        match o {
            O::Imm(_) | O::PS(_) => o,
            O::R(vr, _) if self.vregs[vr as usize].class == Class::S => o,
            _ => {
                let t = self.vreg(Class::S, 1);
                self.mi.push(MI::Valu {
                    name: "V_READFIRSTLANE_B32",
                    dst: O::R(t, 0),
                    sdst: None,
                    src: vec![o],
                    neg: 0,
                });
                O::R(t, 0)
            }
        }
    }

    fn emit_buffer_vgpr_addr(&mut self, off: ValueId) -> Result<(O, i32), Error> {
        let (vaddr, ioff) = self.address(off)?;
        Ok((self.ensure_vgpr(vaddr), ioff))
    }

    fn load_desc_array_header(
        &mut self,
        set: u32,
        binding: u32,
        kind: DescriptorArrayKind,
    ) -> Result<VR, Error> {
        let idx = self
            .abi
            .descriptor_arrays
            .iter()
            .position(|d| d.set == set && d.binding == binding && d.kind == kind)
            .ok_or_else(|| Error::Internal(format!("descriptor array ({set}, {binding}, {kind:?}) not in ABI")))?;
        let desc_sgpr = self
            .abi
            .desc_table_sgpr()
            .ok_or_else(|| Error::Internal("descriptor_table_sgpr missing".into()))?;
        let desc_base = self.aligned_user_pair(desc_sgpr);
        let hdr = self.vreg(Class::S, 4);
        self.mi.push(MI::Smem {
            name: "S_LOAD_B128",
            sdst: O::R(hdr, 0),
            sbase: desc_base,
            soff: None,
            ioff: self.abi.desc_array_offset(idx) as i32,
        });
        Ok(hdr)
    }

    /// Compute 64-bit element GPU VA `base_va + u64(idx_s) * u64(stride)` in a 2-SGPR pair.
    fn compute_elem_va(&mut self, hdr: VR, idx_s: O) -> VR {
        let elem_va = self.vreg(Class::S, 2);
        let off_lo = O::R(self.vreg(Class::S, 1), 0);
        let off_hi = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_MUL_I32", off_lo, vec![idx_s, O::R(hdr, 3)]);
        self.salu("S_MUL_HI_U32", off_hi, vec![idx_s, O::R(hdr, 3)]);
        self.salu("S_ADD_CO_U32", O::R(elem_va, 0), vec![O::R(hdr, 0), off_lo]);
        self.salu("S_ADD_CO_CI_U32", O::R(elem_va, 1), vec![O::R(hdr, 1), off_hi]);
        elem_va
    }

    fn emit_indexed_with_bounds<F>(
        &mut self,
        idx: ValueId,
        non_uniform: bool,
        set: u32,
        binding: u32,
        kind: DescriptorArrayKind,
        zero_dst: Option<(VR, u8)>,
        frag_mask: bool,
        emit_body: F,
    ) -> Result<(), Error>
    where
        F: FnOnce(&mut Self, O) -> Result<(), Error>,
    {
        if let Some((zdst, zcomps)) = zero_dst {
            for c in 0..zcomps {
                self.valu("V_MOV_B32", O::R(zdst, c), vec![O::Imm(0)], 0);
            }
        }
        let frag_save = if frag_mask {
            self.mask_fragment_side_effect_start()
        } else {
            None
        };
        let hdr = self.load_desc_array_header(set, binding, kind)?;
        let waterfall = non_uniform || !self.u.is_uniform(idx);
        let idx_raw = self.src(idx, 0)?;

        if !waterfall {
            let idx_o = self.ensure_sgpr(idx_raw);
            let skip = self.label();
            self.mi.push(MI::Sopc {
                name: "S_CMP_LT_U32",
                src: [idx_o, O::R(hdr, 2)],
            });
            self.mi.push(MI::Branch {
                name: "S_CBRANCH_SCC0",
                target: skip,
            });
            let elem_va = self.compute_elem_va(hdr, idx_o);
            emit_body(self, O::R(elem_va, 0))?;
            self.mi.push(MI::Label(skip));
        } else {
            let v_idx = self.ensure_vgpr(idx_raw);
            let save_exec = self.vreg(Class::S, 1);
            self.salu("S_MOV_B32", O::R(save_exec, 0), vec![O::Exec]);
            let in_bounds = self.vreg(Class::S, 1);
            self.valu("V_CMP_LT_U32", O::R(in_bounds, 0), vec![v_idx, O::R(hdr, 2)], 0);
            self.salu("S_AND_B32", O::Exec, vec![O::Exec, O::R(in_bounds, 0)]);
            let skip = self.label();
            let wf = self.label();
            self.mi.push(MI::Branch {
                name: "S_CBRANCH_EXECZ",
                target: skip,
            });
            self.mi.push(MI::LoopBegin);
            self.mi.push(MI::Label(wf));
            let s_first = O::R(self.vreg(Class::S, 1), 0);
            self.mi.push(MI::Valu {
                name: "V_READFIRSTLANE_B32",
                dst: s_first,
                sdst: None,
                src: vec![v_idx],
                neg: 0,
            });
            let s_eq = O::R(self.vreg(Class::S, 1), 0);
            self.valu("V_CMP_EQ_U32", s_eq, vec![s_first, v_idx], 0);
            let s_prev = O::R(self.vreg(Class::S, 1), 0);
            self.salu("S_AND_SAVEEXEC_B32", s_prev, vec![s_eq]);
            let elem_va = self.compute_elem_va(hdr, s_first);
            emit_body(self, O::R(elem_va, 0))?;
            self.salu("S_XOR_B32", O::Exec, vec![s_prev, O::Exec]);
            self.mi.push(MI::Branch {
                name: "S_CBRANCH_EXECNZ",
                target: wf,
            });
            self.mi.push(MI::LoopEnd);
            self.mi.push(MI::Label(skip));
            self.salu("S_MOV_B32", O::Exec, vec![O::R(save_exec, 0)]);
        }
        self.mask_fragment_side_effect_end(frag_save);
        Ok(())
    }

    fn emit_load_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        offset: ValueId,
        res: ValueId,
    ) -> Result<(), Error> {
        let ty = self.ty(res);
        if ty == Ty::BOOL {
            return unsup("bool load");
        }
        let comps = Self::dwords(ty);
        let (vaddr, ioff) = self.emit_buffer_vgpr_addr(offset)?;
        let d = self.def_v(res);
        if matches!(ty.scalar(), Scalar::I8 | Scalar::I16 | Scalar::F16) && ty.comps() > 1 {
            let elem = ty.scalar().bytes() as usize;
            let name = if elem == 1 { "GLOBAL_LOAD_U8" } else { "GLOBAL_LOAD_U16" };
            let addrs: Vec<(O, i32)> = (0..ty.comps())
                .map(|k| self.global_address_plus(vaddr, ioff, (k * elem) as i32))
                .collect();
            self.emit_indexed_with_bounds(
                array_index,
                non_uniform,
                set,
                binding,
                DescriptorArrayKind::Buffer,
                Some((d, comps)),
                false,
                |me, elem_va| {
                    let buf_va = me.vreg(Class::S, 2);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B64",
                        sdst: O::R(buf_va, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 0,
                    });
                    let mem_scope = if me.has_mem_barrier { 2 } else { 0 };
                    for (k, &(vk, ik)) in addrs.iter().enumerate() {
                        me.mi.push(MI::Global {
                            name,
                            vdst: Some(O::R(d, k as u8)),
                            vaddr: vk,
                            saddr: O::R(buf_va, 0),
                            data: None,
                            ioff: ik,
                            th: 0,
                            scope: mem_scope,
                        });
                    }
                    Ok(())
                },
            )
        } else if matches!(ty, Ty::I8 | Ty::I16 | Ty::F16) {
            let name = if ty == Ty::I8 { "GLOBAL_LOAD_U8" } else { "GLOBAL_LOAD_U16" };
            self.emit_indexed_with_bounds(
                array_index,
                non_uniform,
                set,
                binding,
                DescriptorArrayKind::Buffer,
                Some((d, comps)),
                false,
                |me, elem_va| {
                    let buf_va = me.vreg(Class::S, 2);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B64",
                        sdst: O::R(buf_va, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 0,
                    });
                    let mem_scope = if me.has_mem_barrier { 2 } else { 0 };
                    me.mi.push(MI::Global {
                        name,
                        vdst: Some(O::R(d, 0)),
                        vaddr,
                        saddr: O::R(buf_va, 0),
                        data: None,
                        ioff,
                        th: 0,
                        scope: mem_scope,
                    });
                    Ok(())
                },
            )
        } else {
            let mut chunks = Vec::new();
            let mut done = 0u8;
            while done < comps {
                let chunk = (comps - done).min(4);
                let name = ["GLOBAL_LOAD_B32", "GLOBAL_LOAD_B64", "GLOBAL_LOAD_B96", "GLOBAL_LOAD_B128"][(chunk - 1) as usize];
                let (vk, ik) = if done == 0 {
                    (vaddr, ioff)
                } else {
                    self.global_address_plus(vaddr, ioff, i32::from(done) * 4)
                };
                chunks.push((done, name, vk, ik));
                done += chunk;
            }
            self.emit_indexed_with_bounds(
                array_index,
                non_uniform,
                set,
                binding,
                DescriptorArrayKind::Buffer,
                Some((d, comps)),
                false,
                |me, elem_va| {
                    let buf_va = me.vreg(Class::S, 2);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B64",
                        sdst: O::R(buf_va, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 0,
                    });
                    let mem_scope = if me.has_mem_barrier { 2 } else { 0 };
                    for &(reg_off, name, vk, ik) in &chunks {
                        me.mi.push(MI::Global {
                            name,
                            vdst: Some(O::R(d, reg_off)),
                            vaddr: vk,
                            saddr: O::R(buf_va, 0),
                            data: None,
                            ioff: ik,
                            th: 0,
                            scope: mem_scope,
                        });
                    }
                    Ok(())
                },
            )
        }
    }

    fn emit_store_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        offset: ValueId,
        val: ValueId,
    ) -> Result<(), Error> {
        let ty = self.ty(val);
        if ty == Ty::BOOL {
            return unsup("bool store");
        }
        let (vaddr, ioff) = self.emit_buffer_vgpr_addr(offset)?;
        let data = self.vgroup(val)?;
        if matches!(ty.scalar(), Scalar::I8 | Scalar::I16 | Scalar::F16) && ty.comps() > 1 {
            let elem = ty.scalar().bytes() as usize;
            let name = if elem == 1 { "GLOBAL_STORE_B8" } else { "GLOBAL_STORE_B16" };
            let O::R(vr, base_c) = data else { unreachable!() };
            let addrs: Vec<(O, i32)> = (0..ty.comps())
                .map(|k| self.global_address_plus(vaddr, ioff, (k * elem) as i32))
                .collect();
            self.emit_indexed_with_bounds(
                array_index,
                non_uniform,
                set,
                binding,
                DescriptorArrayKind::Buffer,
                None,
                true,
                |me, elem_va| {
                    let buf_va = me.vreg(Class::S, 2);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B64",
                        sdst: O::R(buf_va, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 0,
                    });
                    let mem_scope = if me.has_mem_barrier { 2 } else { 0 };
                    for (k, &(vk, ik)) in addrs.iter().enumerate() {
                        me.mi.push(MI::Global {
                            name,
                            vdst: None,
                            vaddr: vk,
                            saddr: O::R(buf_va, 0),
                            data: Some(O::R(vr, base_c + k as u8)),
                            ioff: ik,
                            th: 0,
                            scope: mem_scope,
                        });
                    }
                    Ok(())
                },
            )
        } else if matches!(ty, Ty::I8 | Ty::I16 | Ty::F16) {
            let name = if ty == Ty::I8 { "GLOBAL_STORE_B8" } else { "GLOBAL_STORE_B16" };
            self.emit_indexed_with_bounds(
                array_index,
                non_uniform,
                set,
                binding,
                DescriptorArrayKind::Buffer,
                None,
                true,
                |me, elem_va| {
                    let buf_va = me.vreg(Class::S, 2);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B64",
                        sdst: O::R(buf_va, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 0,
                    });
                    let mem_scope = if me.has_mem_barrier { 2 } else { 0 };
                    me.mi.push(MI::Global {
                        name,
                        vdst: None,
                        vaddr,
                        saddr: O::R(buf_va, 0),
                        data: Some(data),
                        ioff,
                        th: 0,
                        scope: mem_scope,
                    });
                    Ok(())
                },
            )
        } else {
            let total_dw = Self::dwords(ty);
            let O::R(vr, base_c) = data else { unreachable!() };
            let mut chunks = Vec::new();
            let mut done = 0u8;
            while done < total_dw {
                let chunk = (total_dw - done).min(4);
                let name = ["GLOBAL_STORE_B32", "GLOBAL_STORE_B64", "GLOBAL_STORE_B96", "GLOBAL_STORE_B128"][(chunk - 1) as usize];
                let (vk, ik) = if done == 0 {
                    (vaddr, ioff)
                } else {
                    self.global_address_plus(vaddr, ioff, i32::from(done) * 4)
                };
                chunks.push((done, name, vk, ik));
                done += chunk;
            }
            self.emit_indexed_with_bounds(
                array_index,
                non_uniform,
                set,
                binding,
                DescriptorArrayKind::Buffer,
                None,
                true,
                |me, elem_va| {
                    let buf_va = me.vreg(Class::S, 2);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B64",
                        sdst: O::R(buf_va, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 0,
                    });
                    let mem_scope = if me.has_mem_barrier { 2 } else { 0 };
                    for &(reg_off, name, vk, ik) in &chunks {
                        me.mi.push(MI::Global {
                            name,
                            vdst: None,
                            vaddr: vk,
                            saddr: O::R(buf_va, 0),
                            data: Some(O::R(vr, base_c + reg_off)),
                            ioff: ik,
                            th: 0,
                            scope: mem_scope,
                        });
                    }
                    Ok(())
                },
            )
        }
    }

    fn emit_atomic_indexed(
        &mut self,
        o: AtomicOp,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        offset: ValueId,
        val: ValueId,
        res: ValueId,
    ) -> Result<(), Error> {
        let is_64 = self.ty(val) == Ty::I64;
        let name = if is_64 {
            match o {
                AtomicOp::Add => "GLOBAL_ATOMIC_ADD_U64",
                AtomicOp::And => "GLOBAL_ATOMIC_AND_B64",
                AtomicOp::Or => "GLOBAL_ATOMIC_OR_B64",
                AtomicOp::Xor => "GLOBAL_ATOMIC_XOR_B64",
                AtomicOp::SMin => "GLOBAL_ATOMIC_MIN_I64",
                AtomicOp::SMax => "GLOBAL_ATOMIC_MAX_I64",
                AtomicOp::UMin => "GLOBAL_ATOMIC_MIN_U64",
                AtomicOp::UMax => "GLOBAL_ATOMIC_MAX_U64",
                AtomicOp::Exchange => "GLOBAL_ATOMIC_SWAP_B64",
                AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => {
                    return Err(Error::Internal("64-bit float indexed atomics are not supported".into()));
                }
            }
        } else {
            match o {
                AtomicOp::Add => "GLOBAL_ATOMIC_ADD_U32",
                AtomicOp::FAdd => "GLOBAL_ATOMIC_ADD_F32",
                AtomicOp::And => "GLOBAL_ATOMIC_AND_B32",
                AtomicOp::Or => "GLOBAL_ATOMIC_OR_B32",
                AtomicOp::Xor => "GLOBAL_ATOMIC_XOR_B32",
                AtomicOp::SMin => "GLOBAL_ATOMIC_MIN_I32",
                AtomicOp::SMax => "GLOBAL_ATOMIC_MAX_I32",
                AtomicOp::FMin => "GLOBAL_ATOMIC_MIN_NUM_F32",
                AtomicOp::FMax => "GLOBAL_ATOMIC_MAX_NUM_F32",
                AtomicOp::UMin => "GLOBAL_ATOMIC_MIN_U32",
                AtomicOp::UMax => "GLOBAL_ATOMIC_MAX_U32",
                AtomicOp::Exchange => "GLOBAL_ATOMIC_SWAP_B32",
            }
        };
        let used = self.uses.get(&res).copied().unwrap_or(0) > 0;
        let (vaddr, ioff) = self.emit_buffer_vgpr_addr(offset)?;
        let data = self.vgroup(val)?;
        let d = if used { Some(self.def_v(res)) } else { None };
        let vdst = d.map(|vr| O::R(vr, 0));
        let dw = if is_64 { 2 } else { 1 };
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            DescriptorArrayKind::Buffer,
            d.map(|vr| (vr, dw)),
            true,
            |me, elem_va| {
                let buf_va = me.vreg(Class::S, 2);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B64",
                    sdst: O::R(buf_va, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                me.mi.push(MI::Global {
                    name,
                    vdst,
                    vaddr,
                    saddr: O::R(buf_va, 0),
                    data: Some(data),
                    ioff,
                    th: used as u8,
                    scope: 2,
                });
                Ok(())
            },
        )
    }

    fn emit_atomic_cmpxchg_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        offset: ValueId,
        expected: ValueId,
        desired: ValueId,
        res: ValueId,
    ) -> Result<(), Error> {
        let used = self.uses.get(&res).copied().unwrap_or(0) > 0;
        let (vaddr, ioff) = self.emit_buffer_vgpr_addr(offset)?;
        let is_64 = self.ty(desired) == Ty::I64;
        let (name, data, dw) = if is_64 {
            let data = self.vreg(Class::V, 4);
            for c in 0..2u8 {
                let d_val = self.src(desired, c)?;
                self.valu("V_MOV_B32", O::R(data, c), vec![d_val], 0);
                let e_val = self.src(expected, c)?;
                self.valu("V_MOV_B32", O::R(data, 2 + c), vec![e_val], 0);
            }
            ("GLOBAL_ATOMIC_CMPSWAP_B64", data, 2)
        } else {
            let data = self.vreg(Class::V, 2);
            let des_val = self.src(desired, 0)?;
            self.valu("V_MOV_B32", O::R(data, 0), vec![des_val], 0);
            let exp_val = self.src(expected, 0)?;
            self.valu("V_MOV_B32", O::R(data, 1), vec![exp_val], 0);
            ("GLOBAL_ATOMIC_CMPSWAP_B32", data, 1)
        };
        let d = if used { Some(self.def_v(res)) } else { None };
        let vdst = d.map(|vr| O::R(vr, 0));
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            DescriptorArrayKind::Buffer,
            d.map(|vr| (vr, dw)),
            true,
            |me, elem_va| {
                let buf_va = me.vreg(Class::S, 2);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B64",
                    sdst: O::R(buf_va, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                me.mi.push(MI::Global {
                    name,
                    vdst,
                    vaddr,
                    saddr: O::R(buf_va, 0),
                    data: Some(O::R(data, 0)),
                    ioff,
                    th: used as u8,
                    scope: 2,
                });
                Ok(())
            },
        )
    }

    fn emit_image_sample_indexed(
        &mut self,
        image: DescriptorSource,
        sampler: Option<DescriptorSource>,
        coord: ValueId,
        bias: Option<ValueId>,
        lod: Option<ValueId>,
        dref: Option<ValueId>,
        dim: ImageDim,
        res: ValueId,
    ) -> Result<(), Error> {
        let (coords, hw_dim) = self.sample_coord_dim(coord, dim)?;
        let (name, args, dmask, zcomps): (&'static str, Vec<O>, u8, u8) = if let Some(dr) = dref {
            let d = self.src(dr, 0)?;
            let mut a = Vec::with_capacity(2 + coords.len());
            a.push(d);
            a.extend(coords);
            let n = if let Some(l) = lod {
                a.push(self.src(l, 0)?);
                "IMAGE_SAMPLE_C_L"
            } else {
                "IMAGE_SAMPLE_C_LZ"
            };
            (n, a, 0x1, 1)
        } else if let Some(l) = lod {
            let ls = self.src(l, 0)?;
            let mut a = coords;
            a.push(ls);
            ("IMAGE_SAMPLE_L", a, 0xf, 4)
        } else if let Some(bv) = bias {
            let b = self.src(bv, 0)?;
            if self.f.stage == Stage::Fragment {
                let mut a = Vec::with_capacity(1 + coords.len());
                a.push(b);
                a.extend(coords);
                ("IMAGE_SAMPLE_B", a, 0xf, 4)
            } else {
                let mut a = coords;
                a.push(b);
                ("IMAGE_SAMPLE_L", a, 0xf, 4)
            }
        } else {
            let n = if self.f.stage == Stage::Fragment { "IMAGE_SAMPLE" } else { "IMAGE_SAMPLE_LZ" };
            (n, coords, 0xf, 4)
        };
        let addr_count = args.len() as u8;
        let vaddr = self.pack_vaddr(&args);
        let dst_vr = self.def_v(res);
        let vdst = O::R(dst_vr, 0);

        match (image, sampler) {
            (
                DescriptorSource::Array { set, binding, index, non_uniform },
                None,
            ) => self.emit_indexed_with_bounds(
                index,
                non_uniform,
                set,
                binding,
                DescriptorArrayKind::CombinedImageSampler,
                Some((dst_vr, zcomps)),
                false,
                |me, elem_va| {
                    let rsrc = me.vreg(Class::S, 8);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B256",
                        sdst: O::R(rsrc, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 0,
                    });
                    let samp = me.vreg(Class::S, 4);
                    me.mi.push(MI::Smem {
                        name: "S_LOAD_B128",
                        sdst: O::R(samp, 0),
                        sbase: elem_va,
                        soff: None,
                        ioff: 32,
                    });
                    me.mi.push(MI::Sample {
                        name,
                        vdst,
                        vaddr,
                        rsrc: O::R(rsrc, 0),
                        samp: O::R(samp, 0),
                        dim: hw_dim,
                        dmask,
                        unorm: false,
                        addr_count,
                    });
                    Ok(())
                },
            ),
            (
                DescriptorSource::Array { set, binding, index, non_uniform },
                Some(DescriptorSource::Scalar(ss, sb)),
            ) => {
                let samp = self.sampler_rsrc((ss, sb))?;
                self.emit_indexed_with_bounds(
                    index,
                    non_uniform,
                    set,
                    binding,
                    DescriptorArrayKind::SampledImage,
                    Some((dst_vr, zcomps)),
                    false,
                    |me, elem_va| {
                        let rsrc = me.vreg(Class::S, 8);
                        me.mi.push(MI::Smem {
                            name: "S_LOAD_B256",
                            sdst: O::R(rsrc, 0),
                            sbase: elem_va,
                            soff: None,
                            ioff: 0,
                        });
                        me.mi.push(MI::Sample {
                            name,
                            vdst,
                            vaddr,
                            rsrc: O::R(rsrc, 0),
                            samp,
                            dim: hw_dim,
                            dmask,
                            unorm: false,
                            addr_count,
                        });
                        Ok(())
                    },
                )
            }
            (
                DescriptorSource::Scalar(is, ib),
                Some(DescriptorSource::Array { set, binding, index, non_uniform }),
            ) => {
                let rsrc = self.image_rsrc((is, ib))?;
                self.emit_indexed_with_bounds(
                    index,
                    non_uniform,
                    set,
                    binding,
                    DescriptorArrayKind::Sampler,
                    Some((dst_vr, zcomps)),
                    false,
                    |me, elem_va| {
                        let samp = me.vreg(Class::S, 4);
                        me.mi.push(MI::Smem {
                            name: "S_LOAD_B128",
                            sdst: O::R(samp, 0),
                            sbase: elem_va,
                            soff: None,
                            ioff: 0,
                        });
                        me.mi.push(MI::Sample {
                            name,
                            vdst,
                            vaddr,
                            rsrc,
                            samp: O::R(samp, 0),
                            dim: hw_dim,
                            dmask,
                            unorm: false,
                            addr_count,
                        });
                        Ok(())
                    },
                )
            }
            (
                DescriptorSource::Array { set: is, binding: ib, index: idx_i, non_uniform: nu_i },
                Some(DescriptorSource::Array { set: ss, binding: sb, index: idx_s, non_uniform: nu_s }),
            ) => {
                for c in 0..zcomps {
                    self.valu("V_MOV_B32", O::R(dst_vr, c), vec![O::Imm(0)], 0);
                }
                let hdr_i = self.load_desc_array_header(is, ib, DescriptorArrayKind::SampledImage)?;
                let hdr_s = self.load_desc_array_header(ss, sb, DescriptorArrayKind::Sampler)?;
                let waterfall = nu_i || nu_s || !self.u.is_uniform(idx_i) || !self.u.is_uniform(idx_s);
                let ri = self.src(idx_i, 0)?;
                let rs = self.src(idx_s, 0)?;
                if !waterfall {
                    let oi = self.ensure_sgpr(ri);
                    let os = self.ensure_sgpr(rs);
                    let skip = self.label();
                    self.mi.push(MI::Sopc { name: "S_CMP_LT_U32", src: [oi, O::R(hdr_i, 2)] });
                    self.mi.push(MI::Branch { name: "S_CBRANCH_SCC0", target: skip });
                    self.mi.push(MI::Sopc { name: "S_CMP_LT_U32", src: [os, O::R(hdr_s, 2)] });
                    self.mi.push(MI::Branch { name: "S_CBRANCH_SCC0", target: skip });
                    let eva_i = self.compute_elem_va(hdr_i, oi);
                    let eva_s = self.compute_elem_va(hdr_s, os);
                    let rsrc = self.vreg(Class::S, 8);
                    self.mi.push(MI::Smem { name: "S_LOAD_B256", sdst: O::R(rsrc, 0), sbase: O::R(eva_i, 0), soff: None, ioff: 0 });
                    let samp = self.vreg(Class::S, 4);
                    self.mi.push(MI::Smem { name: "S_LOAD_B128", sdst: O::R(samp, 0), sbase: O::R(eva_s, 0), soff: None, ioff: 0 });
                    self.mi.push(MI::Sample {
                        name,
                        vdst,
                        vaddr,
                        rsrc: O::R(rsrc, 0),
                        samp: O::R(samp, 0),
                        dim: hw_dim,
                        dmask,
                        unorm: false,
                        addr_count,
                    });
                    self.mi.push(MI::Label(skip));
                } else {
                    let vi = self.ensure_vgpr(ri);
                    let vs = self.ensure_vgpr(rs);
                    let save_exec = self.vreg(Class::S, 1);
                    self.salu("S_MOV_B32", O::R(save_exec, 0), vec![O::Exec]);
                    let ib_i = O::R(self.vreg(Class::S, 1), 0);
                    let ib_s = O::R(self.vreg(Class::S, 1), 0);
                    let ib_both = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_LT_U32", ib_i, vec![vi, O::R(hdr_i, 2)], 0);
                    self.valu("V_CMP_LT_U32", ib_s, vec![vs, O::R(hdr_s, 2)], 0);
                    self.salu("S_AND_B32", ib_both, vec![ib_i, ib_s]);
                    self.salu("S_AND_B32", O::Exec, vec![O::Exec, ib_both]);
                    let skip = self.label();
                    let wf = self.label();
                    self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: skip });
                    self.mi.push(MI::LoopBegin);
                    self.mi.push(MI::Label(wf));
                    let fi = O::R(self.vreg(Class::S, 1), 0);
                    let fs = O::R(self.vreg(Class::S, 1), 0);
                    self.mi.push(MI::Valu { name: "V_READFIRSTLANE_B32", dst: fi, sdst: None, src: vec![vi], neg: 0 });
                    self.mi.push(MI::Valu { name: "V_READFIRSTLANE_B32", dst: fs, sdst: None, src: vec![vs], neg: 0 });
                    let eq_i = O::R(self.vreg(Class::S, 1), 0);
                    let eq_s = O::R(self.vreg(Class::S, 1), 0);
                    let eq_both = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_EQ_U32", eq_i, vec![fi, vi], 0);
                    self.valu("V_CMP_EQ_U32", eq_s, vec![fs, vs], 0);
                    self.salu("S_AND_B32", eq_both, vec![eq_i, eq_s]);
                    let s_prev = O::R(self.vreg(Class::S, 1), 0);
                    self.salu("S_AND_SAVEEXEC_B32", s_prev, vec![eq_both]);
                    let eva_i = self.compute_elem_va(hdr_i, fi);
                    let eva_s = self.compute_elem_va(hdr_s, fs);
                    let rsrc = self.vreg(Class::S, 8);
                    self.mi.push(MI::Smem { name: "S_LOAD_B256", sdst: O::R(rsrc, 0), sbase: O::R(eva_i, 0), soff: None, ioff: 0 });
                    let samp = self.vreg(Class::S, 4);
                    self.mi.push(MI::Smem { name: "S_LOAD_B128", sdst: O::R(samp, 0), sbase: O::R(eva_s, 0), soff: None, ioff: 0 });
                    self.mi.push(MI::Sample {
                        name,
                        vdst,
                        vaddr,
                        rsrc: O::R(rsrc, 0),
                        samp: O::R(samp, 0),
                        dim: hw_dim,
                        dmask,
                        unorm: false,
                        addr_count,
                    });
                    self.salu("S_XOR_B32", O::Exec, vec![s_prev, O::Exec]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: wf });
                    self.mi.push(MI::LoopEnd);
                    self.mi.push(MI::Label(skip));
                    self.salu("S_MOV_B32", O::Exec, vec![O::R(save_exec, 0)]);
                }
                Ok(())
            }
            (DescriptorSource::Scalar(is, ib), Some(DescriptorSource::Scalar(ss, sb))) => {
                let rsrc = self.image_rsrc((is, ib))?;
                let samp = self.sampler_rsrc((ss, sb))?;
                self.mi.push(MI::Sample {
                    name,
                    vdst,
                    vaddr,
                    rsrc,
                    samp,
                    dim: hw_dim,
                    dmask,
                    unorm: false,
                    addr_count,
                });
                Ok(())
            }
            (DescriptorSource::Scalar(..), None) => Err(Error::Internal("scalar ImageSampleIndexed".into())),
        }
    }

    fn image_array_kind_for(&self, set: u32, binding: u32) -> Result<DescriptorArrayKind, Error> {
        self.abi
            .descriptor_arrays
            .iter()
            .find(|d| {
                d.set == set
                    && d.binding == binding
                    && matches!(
                        d.kind,
                        DescriptorArrayKind::StorageImage
                            | DescriptorArrayKind::SampledImage
                            | DescriptorArrayKind::CombinedImageSampler
                    )
            })
            .map(|d| d.kind)
            .ok_or_else(|| Error::Internal(format!("image array ({set}, {binding}) not in ABI")))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_image_load_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        coord: ValueId,
        lod: Option<ValueId>,
        sample: Option<ValueId>,
        img_dim: ImageDim,
        res: ValueId,
    ) -> Result<(), Error> {
        let kind = self.image_array_kind_for(set, binding)?;
        let (n, base_hw_dim) = Self::image_atomic_dim_comps(img_dim)?;
        let (dim, name, vaddr, addr_count) = match (sample, lod) {
            (Some(s), _) => {
                let va = self.vreg(Class::V, n + 1);
                for c in 0..n {
                    let sc = self.src(coord, c)?;
                    self.valu("V_MOV_B32", O::R(va, c), vec![sc], 0);
                }
                let ss = self.src(s, 0)?;
                self.valu("V_MOV_B32", O::R(va, n), vec![ss], 0);
                let ms_dim = if n == 2 { 6 } else { 7 };
                (ms_dim, "IMAGE_LOAD", O::R(va, 0), n + 1)
            }
            (None, None) => {
                (base_hw_dim, "IMAGE_LOAD", self.vgroup(coord)?, n)
            }
            (None, Some(l)) => {
                let va = self.vreg(Class::V, n + 1);
                for c in 0..n {
                    let s = self.src(coord, c)?;
                    self.valu("V_MOV_B32", O::R(va, c), vec![s], 0);
                }
                let ls = self.src(l, 0)?;
                self.valu("V_MOV_B32", O::R(va, n), vec![ls], 0);
                (base_hw_dim, "IMAGE_LOAD_MIP", O::R(va, 0), n + 1)
            }
        };
        let dst_vr = self.def_v(res);
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            kind,
            Some((dst_vr, 4)),
            false,
            |me, elem_va| {
                let rsrc = me.vreg(Class::S, 8);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B256",
                    sdst: O::R(rsrc, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                let mem_scope = if me.has_mem_barrier { 2 } else { 0 };
                me.mi.push(MI::Image {
                    name,
                    vdst: Some(O::R(dst_vr, 0)),
                    vaddr,
                    rsrc: O::R(rsrc, 0),
                    data: None,
                    dim,
                    dmask: 0xf,
                    th: 0,
                    scope: mem_scope,
                    r128: false,
                    addr_count,
                });
                Ok(())
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_image_store_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        coord: ValueId,
        texel: ValueId,
        img_dim: ImageDim,
    ) -> Result<(), Error> {
        let (n, dim) = Self::image_atomic_dim_comps(img_dim)?;
        let vaddr = self.vgroup(coord)?;
        let data = self.vgroup(texel)?;
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            DescriptorArrayKind::StorageImage,
            None,
            true,
            |me, elem_va| {
                let rsrc = me.vreg(Class::S, 8);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B256",
                    sdst: O::R(rsrc, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                me.mi.push(MI::Image {
                    name: "IMAGE_STORE",
                    vdst: None,
                    vaddr,
                    rsrc: O::R(rsrc, 0),
                    data: Some(data),
                    dim,
                    dmask: 0xf,
                    th: 0,
                    scope: 2,
                    r128: false,
                    addr_count: n,
                });
                Ok(())
            },
        )
    }

    fn emit_image_query_size_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        lod: Option<ValueId>,
        res: ValueId,
    ) -> Result<(), Error> {
        let kind = self.image_array_kind_for(set, binding)?;
        let comps = self.ty(res).comps();
        let dst = self.def_v(res);
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            kind,
            Some((dst, comps as u8)),
            false,
            |me, elem_va| {
                let rsrc = me.vreg(Class::S, 8);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B256",
                    sdst: O::R(rsrc, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                me.emit_image_query_size(rsrc, lod, dst, comps)
            },
        )
    }

    fn emit_image_query_size(
        &mut self,
        rsrc_vr: VR,
        lod: Option<ValueId>,
        dst: VR,
        comps: usize,
    ) -> Result<(), Error> {
        let word1 = O::R(rsrc_vr, 1);
        let word2 = O::R(rsrc_vr, 2);
        // SQ_IMG_RSRC (GFX12 and GFX10.3 alike):
        // - WIDTH-1 = WORD1[31:30] | (WORD2[13:0] << 2)
        // - HEIGHT-1 = WORD2[29:14]
        // - WORD3[31:28] = TYPE (10 = 3D, 13 = 2D_ARRAY)
        // BASE_LEVEL and DEPTH-1 sit where `rsrc_fields` says for the target.
        let f = rsrc_fields(self.gfx10);
        let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let (base_level, w_lo, w_hi, w_m1, w_base) = (s(self), s(self), s(self), s(self), s(self));
        self.salu("S_BFE_U32", base_level, vec![O::R(rsrc_vr, f.base_level.0), O::Imm(f.base_level.1)]);
        self.salu("S_BFE_U32", w_lo, vec![word1, O::Imm(0x2_001e)]);
        self.salu("S_BFE_U32", w_hi, vec![word2, O::Imm(0xe_0000)]);
        self.salu("S_LSHL_B32", w_hi, vec![w_hi, O::Imm(2)]);
        self.salu("S_OR_B32", w_m1, vec![w_hi, w_lo]);
        self.salu("S_ADD_CO_U32", w_base, vec![w_m1, O::Imm(1)]);

        let (h_m1, h_base) = (s(self), s(self));
        self.salu("S_BFE_U32", h_m1, vec![word2, O::Imm(0x10_000e)]);
        self.salu("S_ADD_CO_U32", h_base, vec![h_m1, O::Imm(1)]);

        if let Some(l) = lod {
            let lod_in = self.in_vgpr(l)?;
            let lod_clamped = O::R(self.vreg(Class::V, 1), 0);
            let lod_sum = O::R(self.vreg(Class::V, 1), 0);
            let lod_v = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_MIN_U32", lod_clamped, vec![O::Imm(31), lod_in], 0);
            self.valu("V_ADD_NC_U32", lod_sum, vec![lod_clamped, base_level], 0);
            self.valu("V_MIN_U32", lod_v, vec![O::Imm(31), lod_sum], 0);
            for (idx, base_s) in [(0usize, w_base), (1usize, h_base)] {
                if idx < comps {
                    let sh = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_LSHRREV_B32", sh, vec![lod_v, base_s], 0);
                    self.valu("V_MAX_U32", O::R(dst, idx as u8), vec![O::Imm(1), sh], 0);
                }
            }
            if comps >= 3 {
                let word3 = O::R(rsrc_vr, 3);
                let word4 = O::R(rsrc_vr, 4);
                let (depth_m1, depth_base, rsrc_type, tmp, is_3d_mask) =
                    (s(self), s(self), s(self), s(self), s(self));
                self.salu("S_BFE_U32", depth_m1, vec![word4, O::Imm(f.depth_m1.1)]);
                self.salu("S_ADD_CO_U32", depth_base, vec![depth_m1, O::Imm(1)]);
                self.salu("S_BFE_U32", rsrc_type, vec![word3, O::Imm(0x4_001c)]);
                self.salu("S_XOR_B32", tmp, vec![rsrc_type, O::Imm(10)]);
                self.salu("S_CSELECT_B32", is_3d_mask, vec![O::Imm(0), O::Imm(u32::MAX)]);
                let sh_d = O::R(self.vreg(Class::V, 1), 0);
                let max_d = O::R(self.vreg(Class::V, 1), 0);
                let depth_v = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_LSHRREV_B32", sh_d, vec![lod_v, depth_base], 0);
                self.valu("V_MAX_U32", max_d, vec![O::Imm(1), sh_d], 0);
                self.valu("V_MOV_B32", depth_v, vec![depth_base], 0);
                self.valu("V_CNDMASK_B32", O::R(dst, 2), vec![depth_v, max_d, is_3d_mask], 0);
            }
        } else {
            for (idx, base_s) in [(0usize, w_base), (1usize, h_base)] {
                if idx < comps {
                    let (sh, clamped) = (s(self), s(self));
                    self.salu("S_LSHR_B32", sh, vec![base_s, base_level]);
                    self.salu("S_MAX_U32", clamped, vec![O::Imm(1), sh]);
                    self.valu("V_MOV_B32", O::R(dst, idx as u8), vec![clamped], 0);
                }
            }
            if comps >= 3 {
                let word3 = O::R(rsrc_vr, 3);
                let word4 = O::R(rsrc_vr, 4);
                let (depth_m1, depth_base, rsrc_type, d_sh, d_clamped, tmp, d_out) =
                    (s(self), s(self), s(self), s(self), s(self), s(self), s(self));
                self.salu("S_BFE_U32", depth_m1, vec![word4, O::Imm(f.depth_m1.1)]);
                self.salu("S_ADD_CO_U32", depth_base, vec![depth_m1, O::Imm(1)]);
                self.salu("S_BFE_U32", rsrc_type, vec![word3, O::Imm(0x4_001c)]);
                self.salu("S_LSHR_B32", d_sh, vec![depth_base, base_level]);
                self.salu("S_MAX_U32", d_clamped, vec![O::Imm(1), d_sh]);
                self.salu("S_XOR_B32", tmp, vec![rsrc_type, O::Imm(10)]);
                self.salu("S_CSELECT_B32", d_out, vec![depth_base, d_clamped]);
                self.valu("V_MOV_B32", O::R(dst, 2), vec![d_out], 0);
            }
        }
        for idx in 3..comps {
            self.valu("V_MOV_B32", O::R(dst, idx as u8), vec![O::Imm(1)], 0);
        }
        Ok(())
    }

    fn emit_image_query_levels(&mut self, rsrc_vr: VR, dst: VR) {
        let f = rsrc_fields(self.gfx10);
        let base_level = O::R(self.vreg(Class::S, 1), 0);
        let last_level = O::R(self.vreg(Class::S, 1), 0);
        let diff = O::R(self.vreg(Class::S, 1), 0);
        let levels = O::R(self.vreg(Class::S, 1), 0);
        self.salu("S_BFE_U32", base_level, vec![O::R(rsrc_vr, f.base_level.0), O::Imm(f.base_level.1)]);
        self.salu("S_BFE_U32", last_level, vec![O::R(rsrc_vr, f.last_level.0), O::Imm(f.last_level.1)]);
        self.salu("S_SUB_CO_U32", diff, vec![last_level, base_level]);
        self.salu("S_ADD_CO_U32", levels, vec![diff, O::Imm(1)]);
        self.valu("V_MOV_B32", O::R(dst, 0), vec![levels], 0);
    }

    fn emit_image_query_levels_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        res: ValueId,
    ) -> Result<(), Error> {
        let kind = self.image_array_kind_for(set, binding)?;
        let dst = self.def_v(res);
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            kind,
            Some((dst, 1)),
            false,
            |me, elem_va| {
                let rsrc = me.vreg(Class::S, 8);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B256",
                    sdst: O::R(rsrc, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                me.emit_image_query_levels(rsrc, dst);
                Ok(())
            },
        )
    }

    fn image_atomic_dim_comps(dim: ImageDim) -> Result<(u8, u8), Error> {
        match dim {
            ImageDim::Dim1D => Ok((1, 0)),
            ImageDim::Dim1DArray => Ok((2, 4)),
            ImageDim::Dim2D => Ok((2, 1)),
            ImageDim::Dim3D => Ok((3, 2)),
            ImageDim::Dim2DArray | ImageDim::Cube | ImageDim::CubeArray => Ok((3, 5)),
            ImageDim::SubpassData | ImageDim::SubpassDataMs => {
                unsup("SubpassData image atomics are not supported")
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_image_atomic_indexed(
        &mut self,
        op: AtomicOp,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        coord: ValueId,
        val: ValueId,
        dim: ImageDim,
        res: ValueId,
    ) -> Result<(), Error> {
        let (needed_comps, hw_dim) = Self::image_atomic_dim_comps(dim)?;
        let mut coords = Vec::with_capacity(needed_comps as usize);
        for c in 0..needed_comps {
            coords.push(self.src(coord, c)?);
        }
        let vaddr = self.pack_vaddr(&coords);
        let name = match op {
            AtomicOp::Add => "IMAGE_ATOMIC_ADD_UINT",
            AtomicOp::And => "IMAGE_ATOMIC_AND",
            AtomicOp::Or => "IMAGE_ATOMIC_OR",
            AtomicOp::Xor => "IMAGE_ATOMIC_XOR",
            AtomicOp::SMin => "IMAGE_ATOMIC_MIN_INT",
            AtomicOp::SMax => "IMAGE_ATOMIC_MAX_INT",
            AtomicOp::UMin => "IMAGE_ATOMIC_MIN_UINT",
            AtomicOp::UMax => "IMAGE_ATOMIC_MAX_UINT",
            AtomicOp::Exchange => "IMAGE_ATOMIC_SWAP",
            AtomicOp::FAdd | AtomicOp::FMin | AtomicOp::FMax => {
                return unsup("floating-point indexed image atomics are not supported");
            }
        };
        let used = self.uses.get(&res).copied().unwrap_or(0) > 0;
        let val_op = self.src(val, 0)?;
        let d = if used { Some(self.def_v(res)) } else { None };
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            DescriptorArrayKind::StorageImage,
            d.map(|vr| (vr, 1)),
            true,
            |me, elem_va| {
                let rsrc = me.vreg(Class::S, 8);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B256",
                    sdst: O::R(rsrc, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                let data = O::R(me.vreg(Class::V, 1), 0);
                me.valu("V_MOV_B32", data, vec![val_op], 0);
                me.mi.push(MI::Image {
                    name,
                    vdst: if used { Some(data) } else { None },
                    vaddr,
                    rsrc: O::R(rsrc, 0),
                    data: Some(data),
                    dim: hw_dim,
                    dmask: 0x1,
                    th: used as u8,
                    scope: 2,
                    r128: false,
                    addr_count: needed_comps,
                });
                if let Some(dst_vr) = d {
                    me.valu("V_MOV_B32", O::R(dst_vr, 0), vec![data], 0);
                }
                Ok(())
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_image_atomic_cmpxchg_indexed(
        &mut self,
        set: u32,
        binding: u32,
        array_index: ValueId,
        non_uniform: bool,
        coord: ValueId,
        expected: ValueId,
        desired: ValueId,
        dim: ImageDim,
        res: ValueId,
    ) -> Result<(), Error> {
        let (needed_comps, hw_dim) = Self::image_atomic_dim_comps(dim)?;
        let mut coords = Vec::with_capacity(needed_comps as usize);
        for c in 0..needed_comps {
            coords.push(self.src(coord, c)?);
        }
        let vaddr = self.pack_vaddr(&coords);
        let used = self.uses.get(&res).copied().unwrap_or(0) > 0;
        let des_op = self.src(desired, 0)?;
        let exp_op = self.src(expected, 0)?;
        let d = if used { Some(self.def_v(res)) } else { None };
        self.emit_indexed_with_bounds(
            array_index,
            non_uniform,
            set,
            binding,
            DescriptorArrayKind::StorageImage,
            d.map(|vr| (vr, 1)),
            true,
            |me, elem_va| {
                let rsrc = me.vreg(Class::S, 8);
                me.mi.push(MI::Smem {
                    name: "S_LOAD_B256",
                    sdst: O::R(rsrc, 0),
                    sbase: elem_va,
                    soff: None,
                    ioff: 0,
                });
                let pair = me.vreg(Class::V, 2);
                me.valu("V_MOV_B32", O::R(pair, 0), vec![des_op], 0);
                me.valu("V_MOV_B32", O::R(pair, 1), vec![exp_op], 0);
                me.mi.push(MI::Image {
                    name: "IMAGE_ATOMIC_CMPSWAP",
                    vdst: if used { Some(O::R(pair, 0)) } else { None },
                    vaddr,
                    rsrc: O::R(rsrc, 0),
                    data: Some(O::R(pair, 0)),
                    dim: hw_dim,
                    dmask: 0x3,
                    th: used as u8,
                    scope: 2,
                    r128: false,
                    addr_count: needed_comps,
                });
                if let Some(dst_vr) = d {
                    me.valu("V_MOV_B32", O::R(dst_vr, 0), vec![O::R(pair, 0)], 0);
                }
                Ok(())
            },
        )
    }

    /// Correctly rounded f32 division (the standard RDNA sequence; exact
    /// with f32 denormals enabled).
    fn fdiv(&mut self, d: O, a: O, b: O) {
        let t = |s: &mut Self| O::R(s.vreg(Class::V, 1), 0);
        let (den, num, r, e, q, e2, q2, e3, q3) = (t(self), t(self), t(self), t(self), t(self), t(self), t(self), t(self), t(self));
        let push = |s: &mut Self, name: &'static str, dst: O, sdst: Option<O>, src: Vec<O>, neg: u8| {
            s.mi.push(MI::Valu { name, dst, sdst, src, neg });
        };
        // Literal operands go to registers first: the sequence reuses them.
        let a = if let O::Imm(x) = a { if inline(x) { a } else { let r = t(self); self.valu("V_MOV_B32", r, vec![a], 0); r } } else { a };
        let b = if let O::Imm(x) = b { if inline(x) { b } else { let r = t(self); self.valu("V_MOV_B32", r, vec![b], 0); r } } else { b };
        push(self, "V_DIV_SCALE_F32", den, Some(O::Vcc), vec![b, b, a], 0);
        push(self, "V_DIV_SCALE_F32", num, Some(O::Vcc), vec![a, b, a], 0);
        push(self, "V_RCP_F32", r, None, vec![den], 0);
        push(self, "V_FMA_F32", e, None, vec![den, r, O::Imm(1.0f32.to_bits())], 1);
        push(self, "V_FMA_F32", r, None, vec![e, r, r], 0);
        push(self, "V_MUL_F32", q, None, vec![num, r], 0);
        push(self, "V_FMA_F32", e2, None, vec![den, q, num], 1);
        push(self, "V_FMA_F32", q2, None, vec![e2, r, q], 0);
        push(self, "V_FMA_F32", e3, None, vec![den, q2, num], 1);
        push(self, "V_DIV_FMAS_F32", q3, None, vec![e3, r, q2], 0);
        push(self, "V_DIV_FIXUP_F32", d, None, vec![q3, b, a], 0);
    }

    /// Correctly rounded f32 square root (the LLVM AMDGPU sequence): scale
    /// tiny inputs up by 2^32, take `v_sqrt_f32` (1 ulp), step one ulp down
    /// or up when the residual says so, scale back by 2^-16, and pass ±0
    /// and +inf through.
    fn fsqrt(&mut self, d: O, x: O) {
        let v = |me: &mut Self| O::R(me.vreg(Class::V, 1), 0);
        let m = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let x = if let O::Imm(b) = x { let t = v(self); self.valu("V_MOV_B32", t, vec![O::Imm(b)], 0); t } else { x };
        let (small, xs, r, rm, em, rp, ep, t) = (m(self), v(self), v(self), v(self), v(self), v(self), v(self), v(self));
        self.valu("V_CMP_GT_F32", small, vec![O::Imm(0x0f80_0000), x], 0); // x < 2^-96
        self.valu("V_MUL_F32", t, vec![x, O::Imm(0x4f80_0000)], 0); // x * 2^32
        self.valu("V_CNDMASK_B32", xs, vec![x, t, small], 0);
        self.mi.push(MI::Valu { name: "V_SQRT_F32", dst: r, sdst: None, src: vec![xs], neg: 0 });
        self.valu("V_ADD_NC_U32", rm, vec![r, O::Imm(u32::MAX)], 0); // one ulp down
        self.mi.push(MI::Valu { name: "V_FMA_F32", dst: em, sdst: None, src: vec![rm, r, xs], neg: 1 });
        self.valu("V_ADD_NC_U32", rp, vec![r, O::Imm(1)], 0); // one ulp up
        self.mi.push(MI::Valu { name: "V_FMA_F32", dst: ep, sdst: None, src: vec![rp, r, xs], neg: 1 });
        let (c1, c2, c3) = (m(self), m(self), m(self));
        self.valu("V_CMP_LE_F32", c1, vec![em, O::Imm(0)], 0);
        self.valu("V_CNDMASK_B32", r, vec![r, rm, c1], 0);
        self.valu("V_CMP_GT_F32", c2, vec![ep, O::Imm(0)], 0);
        self.valu("V_CNDMASK_B32", r, vec![r, rp, c2], 0);
        self.valu("V_MUL_F32", t, vec![r, O::Imm(0x3780_0000)], 0); // * 2^-16
        self.valu("V_CNDMASK_B32", r, vec![r, t, small], 0);
        // +0 (0x40), -0 (0x20), +inf (0x200) are their own square roots.
        self.valu("V_CMP_CLASS_F32", c3, vec![xs, O::Imm(0x260)], 0);
        self.valu("V_CNDMASK_B32", d, vec![r, xs, c3], 0);
    }

    /// 32-bit integer division and remainder (the LLVM AMDGPU expansion):
    /// an f32 reciprocal estimate of the divisor, one Newton step in
    /// integers, then two corrections. Signed forms divide magnitudes and
    /// fix the sign (quotient: sign of x ^ y; remainder: sign of x).
    /// Division by zero is undefined in SPIR-V.
    fn idiv(&mut self, o: BinOp, d: O, x: O, y: O) {
        let v = |me: &mut Self| O::R(me.vreg(Class::V, 1), 0);
        let m = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let signed = matches!(o, BinOp::SDiv | BinOp::SRem);
        let (x, y, sign) = if signed {
            let (sx, sy, ax, ay) = (v(self), v(self), v(self), v(self));
            self.valu("V_ASHRREV_I32", sx, vec![O::Imm(31), x], 0);
            self.valu("V_ASHRREV_I32", sy, vec![O::Imm(31), y], 0);
            self.valu("V_ADD_NC_U32", ax, vec![x, sx], 0);
            self.valu("V_XOR_B32", ax, vec![ax, sx], 0);
            self.valu("V_ADD_NC_U32", ay, vec![y, sy], 0);
            self.valu("V_XOR_B32", ay, vec![ay, sy], 0);
            let sign = if o == BinOp::SDiv {
                let s = v(self);
                self.valu("V_XOR_B32", s, vec![sx, sy], 0);
                s
            } else {
                sx
            };
            (ax, ay, Some(sign))
        } else {
            (x, y, None)
        };
        let (f, z, ny, t, q, r) = (v(self), v(self), v(self), v(self), v(self), v(self));
        self.valu("V_CVT_F32_U32", f, vec![y], 0);
        self.mi.push(MI::Valu { name: "V_RCP_IFLAG_F32", dst: f, sdst: None, src: vec![f], neg: 0 });
        self.valu("V_MUL_F32", f, vec![f, O::Imm(0x4f7f_fffe)], 0); // 2^32 - 512
        self.valu("V_CVT_U32_F32", z, vec![f], 0);
        self.valu("V_SUB_NC_U32", ny, vec![O::Imm(0), y], 0);
        self.valu("V_MUL_LO_U32", t, vec![ny, z], 0);
        self.valu("V_MUL_HI_U32", t, vec![z, t], 0);
        self.valu("V_ADD_NC_U32", z, vec![z, t], 0);
        self.valu("V_MUL_HI_U32", q, vec![x, z], 0);
        self.valu("V_MUL_LO_U32", t, vec![q, y], 0);
        self.valu("V_SUB_NC_U32", r, vec![x, t], 0);
        for _ in 0..2 {
            let c = m(self);
            self.valu("V_CMP_GE_U32", c, vec![r, y], 0);
            self.valu("V_ADD_NC_U32", t, vec![q, O::Imm(1)], 0);
            self.valu("V_CNDMASK_B32", q, vec![q, t, c], 0);
            self.valu("V_SUB_NC_U32", t, vec![r, y], 0);
            self.valu("V_CNDMASK_B32", r, vec![r, t, c], 0);
        }
        let res = if matches!(o, BinOp::UDiv | BinOp::SDiv) { q } else { r };
        match sign {
            Some(s) => {
                self.valu("V_XOR_B32", t, vec![res, s], 0);
                self.valu("V_SUB_NC_U32", d, vec![t, s], 0);
            }
            None => self.valu("V_MOV_B32", d, vec![res], 0),
        }
    }

    /// Workgroup id component `k`. GFX12 has architected workgroup-id
    /// registers (ISA guide 3.5.3.4, CS SGPR load): X in TTMP9, Y in
    /// TTMP7[15:0], Z in TTMP7[31:16]; nothing is loaded after the user SGPRs.
    ///
    /// GFX10.3 has no architected ids: with `TGID_X/Y/Z_EN` the SPI loads
    /// X, Y and Z into the three SGPRs after the user SGPRs.
    fn tgid(&mut self, k: u8) -> O {
        const TTMP7: u8 = 115;
        const TTMP9: u8 = 117;
        if self.gfx10 {
            return O::PS(self.abi.input_sgprs() + k);
        }
        if k == 0 {
            return O::PS(TTMP9);
        }
        let t = self.vreg(Class::V, 1);
        self.valu("V_BFE_U32", O::R(t, 0), vec![O::PS(TTMP7), O::Imm(16 * (k as u32 - 1)), O::Imm(16)], 0);
        O::R(t, 0)
    }

    /// Atomic add of a uniform value `v` to a uniform address: one atomic
    /// per wave instead of one per lane. The first active lane adds
    /// `v * popcount(exec)`; every lane's result is the old value plus `v`
    /// times the number of active lanes below it (what the lanes would
    /// have seen in lane order). Lanes contending on one counter is the
    /// common append pattern, and per-lane atomics serialise at the L2.
    #[allow(clippy::too_many_arguments)]
    fn wave_atomic_add(&mut self, name: &'static str, saddr: O, vaddr: O, ioff: i32, v: ValueId, r: ValueId, used: bool) -> Result<(), Error> {
        let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        // The per-lane addend as a scalar (constant, or read from lane 0 of
        // the active lanes: it is the same in all of them).
        let k = match self.src(v, 0)? {
            O::Imm(b) => O::Imm(b),
            x => {
                let t = s(self);
                self.valu("V_READFIRSTLANE_B32", t, vec![x], 0);
                t
            }
        };
        let n = s(self);
        self.salu("S_BCNT1_I32_B32", n, vec![O::Exec]);
        let total = if k == O::Imm(1) {
            n
        } else {
            let t = s(self);
            self.salu("S_MUL_I32", t, vec![n, k]);
            t
        };
        let data = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MOV_B32", data, vec![total], 0);
        let (first, one, save) = (s(self), s(self), s(self));
        self.salu("S_CTZ_I32_B32", first, vec![O::Exec]);
        self.salu("S_LSHL_B32", one, vec![O::Imm(1), first]);
        // exec &= that lane (empty if no lane is active).
        self.salu("S_AND_SAVEEXEC_B32", save, vec![one]);
        let old = if used { Some(O::R(self.vreg(Class::V, 1), 0)) } else { None };
        self.mi.push(MI::Global { name, vdst: old, vaddr, saddr, data: Some(data), ioff, th: used as u8, scope: 2 });
        self.salu("S_MOV_B32", O::Exec, vec![save]);
        if let Some(old) = old {
            let base = s(self);
            self.valu("V_READFIRSTLANE_B32", base, vec![old], 0);
            let d = O::R(self.def_v(r), 0);
            self.valu("V_MBCNT_LO_U32_B32", d, vec![O::Exec, O::Imm(0)], 0);
            match k {
                O::Imm(1) => self.valu("V_ADD_NC_U32", d, vec![base, d], 0),
                // Lane index < 32, so a 24-bit multiply is exact for small k.
                O::Imm(b) if b < 1 << 24 => self.valu("V_MAD_U32_U24", d, vec![d, k, base], 0),
                _ => {
                    self.valu("V_MUL_LO_U32", d, vec![d, k], 0);
                    self.valu("V_ADD_NC_U32", d, vec![base, d], 0);
                }
            }
        }
        Ok(())
    }

    /// Atomic add of a per-lane value to a uniform address, one atomic per
    /// wave: a scalar loop over the active lanes builds each lane's
    /// exclusive prefix sum (in lane order) and the total; the first active
    /// lane adds the total; each lane's result is old + its prefix.
    #[allow(clippy::too_many_arguments)]
    fn wave_atomic_add_scan(&mut self, name: &'static str, saddr: O, vaddr: O, ioff: i32, v: ValueId, r: ValueId, used: bool) -> Result<(), Error> {
        let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let val = self.src(v, 0)?;
        let val = if let O::Imm(_) = val {
            let t = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_MOV_B32", t, vec![val], 0);
            t
        } else {
            val
        };
        let (rem, sum, lane, x, bit) = (s(self), s(self), s(self), s(self), s(self));
        let pre = O::R(self.vreg(Class::V, 1), 0);
        let (top, end) = (self.label(), self.label());
        self.salu("S_MOV_B32", rem, vec![O::Exec]);
        self.salu("S_MOV_B32", sum, vec![O::Imm(0)]);
        self.valu("V_MOV_B32", pre, vec![O::Imm(0)], 0);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: end });
        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(top));
        self.salu("S_CTZ_I32_B32", lane, vec![rem]);
        self.mi.push(MI::Valu { name: "V_READLANE_B32", dst: x, sdst: None, src: vec![val, lane], neg: 0 });
        // writelane keeps the other lanes of `pre`; `pre` is live across the
        // whole loop (defined before it), so allocation keeps it intact.
        self.mi.push(MI::Valu { name: "V_WRITELANE_B32", dst: pre, sdst: None, src: vec![sum, lane], neg: 0 });
        self.salu("S_ADD_CO_U32", sum, vec![sum, x]);
        self.salu("S_LSHL_B32", bit, vec![O::Imm(1), lane]);
        // SCC = (rem != 0) after the and-not.
        self.salu("S_AND_NOT1_B32", rem, vec![rem, bit]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: top });
        self.mi.push(MI::LoopEnd);
        let data = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MOV_B32", data, vec![sum], 0);
        let (first, one, save) = (s(self), s(self), s(self));
        self.salu("S_CTZ_I32_B32", first, vec![O::Exec]);
        self.salu("S_LSHL_B32", one, vec![O::Imm(1), first]);
        self.salu("S_AND_SAVEEXEC_B32", save, vec![one]);
        let old = if used { Some(O::R(self.vreg(Class::V, 1), 0)) } else { None };
        self.mi.push(MI::Global { name, vdst: old, vaddr, saddr, data: Some(data), ioff, th: used as u8, scope: 2 });
        self.salu("S_MOV_B32", O::Exec, vec![save]);
        if let Some(old) = old {
            let base = s(self);
            self.valu("V_READFIRSTLANE_B32", base, vec![old], 0);
            let d = O::R(self.def_v(r), 0);
            self.valu("V_ADD_NC_U32", d, vec![base, pre], 0);
        }
        self.mi.push(MI::Label(end));
        Ok(())
    }

    /// `v` in a VGPR (a constant or SGPR is moved into one).
    fn in_vgpr(&mut self, v: ValueId) -> Result<O, Error> {
        match self.src(v, 0)? {
            x if self.is_vgpr_operand(&x) => Ok(x),
            x => {
                let t = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_MOV_B32", t, vec![x], 0);
                Ok(t)
            }
        }
    }

    /// `v` as a scalar: constants and existing SGPRs stay scalar, a VGPR is
    /// read from the first active lane (`v` must be uniform over active lanes).
    fn in_sgpr(&mut self, v: ValueId) -> Result<O, Error> {
        if let Some(&s) = self.smem_sgpr.get(&v) {
            return Ok(s);
        }
        match self.src(v, 0)? {
            O::Imm(b) => Ok(O::Imm(b)),
            x if !self.is_vgpr_operand(&x) => Ok(x),
            x => {
                let t = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_READFIRSTLANE_B32", t, vec![x], 0);
                Ok(t)
            }
        }
    }

    /// The lane's index in the wave.
    pub(crate) fn lane_id(&mut self) -> O {
        let t = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MBCNT_LO_U32_B32", t, vec![O::Imm(u32::MAX), O::Imm(0)], 0);
        t
    }

    fn emit_v_readlane(&mut self, dst: O, vsrc: O, lane: O) {
        let safe_lane = match lane {
            O::Imm(k) if !inline(k) => {
                let t = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_MOV_B32", t, vec![O::Imm(k)]);
                t
            }
            other => other,
        };
        self.mi.push(MI::Valu {
            name: "V_READLANE_B32",
            dst,
            sdst: None,
            src: vec![vsrc, safe_lane],
            neg: 0,
        });
    }

    /// Return the lane's value across the subgroup for `SubgroupOp`s.
    /// EXEC). Lane masks (`bool`) have garbage in inactive lanes, so votes
    /// and ballots mask with EXEC first.
    fn subgroup(&mut self, o: SubgroupOp, args: &[ValueId], r: ValueId) -> Result<(), Error> {
        let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let is_64 = args.first().is_some_and(|a0| self.ty(*a0) == Ty::I64);
        match o {
            SubgroupOp::Elect => {
                let lane = s(self);
                self.salu("S_CTZ_I32_B32", lane, vec![O::Exec]);
                let d = O::R(self.def_s(r), 0);
                self.salu("S_LSHL_B32", d, vec![O::Imm(1), lane]);
            }
            SubgroupOp::All | SubgroupOp::Any | SubgroupOp::AllEqual => {
                let p = if o == SubgroupOp::AllEqual && is_64 {
                    if self.consts64.contains_key(&args[0]) {
                        O::Imm(u32::MAX)
                    } else {
                        let (vg0, vg1) = self.vgroup_pair(args[0])?;
                        let (f0, f1) = (s(self), s(self));
                        self.valu("V_READFIRSTLANE_B32", f0, vec![vg0], 0);
                        self.valu("V_READFIRSTLANE_B32", f1, vec![vg1], 0);
                        let (m0, m1, m) = (s(self), s(self), s(self));
                        self.valu("V_CMP_EQ_U32", m0, vec![vg0, f0], 0);
                        self.valu("V_CMP_EQ_U32", m1, vec![vg1, f1], 0);
                        self.salu("S_AND_B32", m, vec![m0, m1]);
                        m
                    }
                } else if o == SubgroupOp::AllEqual {
                    let x = self.src(args[0], 0)?;
                    if let O::Imm(_) = x {
                        O::Imm(u32::MAX)
                    } else {
                        let f = self.in_sgpr(args[0])?;
                        let m = s(self);
                        self.valu("V_CMP_EQ_U32", m, vec![x, f], 0);
                        m
                    }
                } else {
                    self.src(args[0], 0)?
                };
                let t = s(self);
                let d = O::R(self.def_s(r), 0);
                if o == SubgroupOp::Any {
                    // SCC = some active lane true.
                    self.salu("S_AND_B32", t, vec![p, O::Exec]);
                    self.salu("S_CSELECT_B32", d, vec![O::Imm(u32::MAX), O::Imm(0)]);
                } else {
                    // SCC = some active lane false.
                    self.salu("S_AND_NOT1_B32", t, vec![O::Exec, p]);
                    self.salu("S_CSELECT_B32", d, vec![O::Imm(0), O::Imm(u32::MAX)]);
                }
            }
            SubgroupOp::Ballot => {
                let p = self.src(args[0], 0)?;
                let t = s(self);
                self.salu("S_AND_B32", t, vec![p, O::Exec]);
                let d = O::R(self.def_v(r), 0);
                self.valu("V_MOV_B32", d, vec![t], 0);
            }
            SubgroupOp::BroadcastFirst => {
                if is_64 {
                    let lo = self.src(args[0], 0)?;
                    let hi = self.src(args[0], 1)?;
                    let d = self.def_v(r);
                    for (c, sc) in [(0u8, lo), (1u8, hi)] {
                        let sv = if self.is_vgpr_operand(&sc) {
                            let t = s(self);
                            self.valu("V_READFIRSTLANE_B32", t, vec![sc], 0);
                            t
                        } else {
                            sc
                        };
                        self.valu("V_MOV_B32", O::R(d, c), vec![sv], 0);
                    }
                } else {
                    let x = self.src(args[0], 0)?;
                    let v = match x {
                        O::Imm(_) => x,
                        _ => self.in_sgpr(args[0])?,
                    };
                    let d = O::R(self.def_v(r), 0);
                    self.valu("V_MOV_B32", d, vec![v], 0);
                }
            }
            SubgroupOp::Broadcast | SubgroupOp::Shuffle | SubgroupOp::ShuffleXor | SubgroupOp::ShuffleUp | SubgroupOp::ShuffleDown | SubgroupOp::Rotate => {
                let raw_lane_op = self.src(args[1], 0)?;
                if o == SubgroupOp::Broadcast && !self.is_vgpr_operand(&raw_lane_op) {
                    let wave_mask = if self.ps_wave64 { 63 } else { 31 };
                    let lane_op = match raw_lane_op {
                        O::Imm(k) => O::Imm(k & wave_mask),
                        other => other,
                    };
                    if is_64 {
                        let (vg0, vg1) = self.vgroup_pair(args[0])?;
                        let d = self.def_v(r);
                        for (c, vg_c) in [(0u8, vg0), (1u8, vg1)] {
                            let t = s(self);
                            self.emit_v_readlane(t, vg_c, lane_op);
                            self.valu("V_MOV_B32", O::R(d, c), vec![t], 0);
                        }
                    } else {
                        let x = self.src(args[0], 0)?;
                        let v = if !self.is_vgpr_operand(&x) {
                            x
                        } else {
                            let t = s(self);
                            self.emit_v_readlane(t, x, lane_op);
                            t
                        };
                        let d = O::R(self.def_v(r), 0);
                        self.valu("V_MOV_B32", d, vec![v], 0);
                    }
                } else {
                    let lane_op = raw_lane_op;
                    let addr = O::R(self.vreg(Class::V, 1), 0);
                    match (o, lane_op) {
                        (SubgroupOp::Rotate, _) => {
                            let wave_mask = if self.ps_wave64 { 63u32 } else { 31u32 };
                            let lane = self.lane_id();
                            let sum = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_ADD_NC_U32", sum, vec![lane, lane_op], 0);
                            let src_lane = O::R(self.vreg(Class::V, 1), 0);
                            if args.len() == 3 {
                                let cs = self.src(args[2], 0)?;
                                let (mask, inv_mask) = if let O::Imm(k) = cs {
                                    let m = k.saturating_sub(1);
                                    let mv = if m <= 64 {
                                        O::Imm(m)
                                    } else {
                                        let r = O::R(self.vreg(Class::V, 1), 0);
                                        self.valu("V_MOV_B32", r, vec![O::Imm(m)], 0);
                                        r
                                    };
                                    let iv = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_MOV_B32", iv, vec![O::Imm(!m)], 0);
                                    (mv, iv)
                                } else {
                                    let cv = self.in_vgpr(args[2])?;
                                    let m = O::R(self.vreg(Class::V, 1), 0);
                                    let im = O::R(self.vreg(Class::V, 1), 0);
                                    self.valu("V_SUB_NC_U32", m, vec![cv, O::Imm(1)], 0);
                                    self.valu("V_NOT_B32", im, vec![m], 0);
                                    (m, im)
                                };
                                let base = O::R(self.vreg(Class::V, 1), 0);
                                let off = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_AND_B32", base, vec![lane, inv_mask], 0);
                                self.valu("V_AND_B32", off, vec![sum, mask], 0);
                                self.valu("V_OR_B32", src_lane, vec![base, off], 0);
                            } else {
                                self.valu("V_AND_B32", src_lane, vec![sum, O::Imm(wave_mask)], 0);
                            }
                            self.valu("V_LSHLREV_B32", addr, vec![O::Imm(2), src_lane], 0);
                        }
                        (SubgroupOp::Broadcast | SubgroupOp::Shuffle, O::Imm(b)) => {
                            self.valu("V_MOV_B32", addr, vec![O::Imm(b.wrapping_mul(4))], 0);
                        }
                        (SubgroupOp::Broadcast | SubgroupOp::Shuffle, _) => {
                            self.valu("V_LSHLREV_B32", addr, vec![O::Imm(2), lane_op], 0);
                        }
                        _ => {
                            let lane = self.lane_id();
                            let name = match o {
                                SubgroupOp::ShuffleXor => "V_XOR_B32",
                                SubgroupOp::ShuffleUp => "V_SUB_NC_U32",
                                _ => "V_ADD_NC_U32",
                            };
                            self.valu(name, lane, vec![lane, lane_op], 0);
                            self.valu("V_LSHLREV_B32", addr, vec![O::Imm(2), lane], 0);
                        }
                    }
                    if is_64 {
                        let (vg0, vg1) = self.vgroup_pair(args[0])?;
                        let d = self.def_v(r);
                        for (c, vg_c) in [(0u8, vg0), (1u8, vg1)] {
                            self.mi.push(MI::Ds {
                                name: "DS_BPERMUTE_B32",
                                vdst: Some(O::R(d, c)),
                                addr,
                                data: Some(vg_c),
                                data1: None,
                                off: 0,
                            });
                        }
                    } else {
                        let x = self.in_vgpr(args[0])?;
                        let d = O::R(self.def_v(r), 0);
                        self.mi.push(MI::Ds {
                            name: "DS_BPERMUTE_B32",
                            vdst: Some(d),
                            addr,
                            data: Some(x),
                            data1: None,
                            off: 0,
                        });
                    }
                }
            }
            SubgroupOp::Reduce(g) | SubgroupOp::InclusiveScan(g) | SubgroupOp::ExclusiveScan(g) => {
                if is_64 {
                    self.wave_scan_i64(o, g, args[0], r)?;
                } else {
                    self.wave_scan(o, g, args[0], r)?;
                }
            }
        }
        Ok(())
    }

    /// Return the low and high 32-bit VGPR operands of a contiguous 64-bit group.
    fn vgroup_pair(&mut self, v: ValueId) -> Result<(O, O), Error> {
        match self.vgroup(v)? {
            O::R(r, o) => Ok((O::R(r, o), O::R(r, o + 1))),
            other => Err(Error::Internal(format!("expected O::R from vgroup, got {other:?}"))),
        }
    }

    /// 64-bit integer reduction or scan over active lanes via scalar loop + `(acc_lo, acc_hi)`.
    fn wave_scan_i64(&mut self, o: SubgroupOp, g: GroupArith, v: ValueId, r: ValueId) -> Result<(), Error> {
        let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let id64: u64 = match g {
            GroupArith::IAdd | GroupArith::UMax | GroupArith::Or | GroupArith::Xor => 0,
            GroupArith::IMul => 1,
            GroupArith::SMin => i64::MAX as u64,
            GroupArith::UMin | GroupArith::And => u64::MAX,
            GroupArith::SMax => i64::MIN as u64,
            _ => return Err(Error::Internal(format!("float GroupArith {g:?} on i64"))),
        };
        let scan = !matches!(o, SubgroupOp::Reduce(_));
        let inclusive = matches!(o, SubgroupOp::InclusiveScan(_));
        let (val_lo, val_hi) = self.vgroup_pair(v)?;
        let (rem, acc_lo, acc_hi, lane, x_lo, x_hi, bit) =
            (s(self), s(self), s(self), s(self), s(self), s(self), s(self));
        let pre = if scan {
            let p = self.def_v(r);
            self.valu("V_MOV_B32", O::R(p, 0), vec![O::Imm(0)], 0);
            self.valu("V_MOV_B32", O::R(p, 1), vec![O::Imm(0)], 0);
            Some(p)
        } else {
            None
        };
        let (top, end) = (self.label(), self.label());
        self.salu("S_MOV_B32", rem, vec![O::Exec]);
        self.salu("S_MOV_B32", acc_lo, vec![O::Imm(id64 as u32)]);
        self.salu("S_MOV_B32", acc_hi, vec![O::Imm((id64 >> 32) as u32)]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: end });
        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(top));
        self.salu("S_CTZ_I32_B32", lane, vec![rem]);
        self.mi.push(MI::Valu { name: "V_READLANE_B32", dst: x_lo, sdst: None, src: vec![val_lo, lane], neg: 0 });
        self.mi.push(MI::Valu { name: "V_READLANE_B32", dst: x_hi, sdst: None, src: vec![val_hi, lane], neg: 0 });
        let write = |me: &mut Self| {
            if let Some(p) = pre {
                me.mi.push(MI::Valu { name: "V_WRITELANE_B32", dst: O::R(p, 0), sdst: None, src: vec![acc_lo, lane], neg: 0 });
                me.mi.push(MI::Valu { name: "V_WRITELANE_B32", dst: O::R(p, 1), sdst: None, src: vec![acc_hi, lane], neg: 0 });
            }
        };
        if !inclusive {
            write(self);
        }
        match g {
            GroupArith::IAdd => {
                self.salu("S_ADD_CO_U32", acc_lo, vec![acc_lo, x_lo]);
                self.salu("S_ADD_CO_CI_U32", acc_hi, vec![acc_hi, x_hi]);
            }
            GroupArith::IMul => {
                let (p_hi, c1, c2, h1) = (s(self), s(self), s(self), s(self));
                self.salu("S_MUL_HI_U32", p_hi, vec![acc_lo, x_lo]);
                self.salu("S_MUL_I32", c1, vec![acc_lo, x_hi]);
                self.salu("S_MUL_I32", c2, vec![acc_hi, x_lo]);
                self.salu("S_MUL_I32", acc_lo, vec![acc_lo, x_lo]);
                self.salu("S_ADD_CO_U32", h1, vec![p_hi, c1]);
                self.salu("S_ADD_CO_U32", acc_hi, vec![h1, c2]);
            }
            GroupArith::And => {
                self.salu("S_AND_B32", acc_lo, vec![acc_lo, x_lo]);
                self.salu("S_AND_B32", acc_hi, vec![acc_hi, x_hi]);
            }
            GroupArith::Or => {
                self.salu("S_OR_B32", acc_lo, vec![acc_lo, x_lo]);
                self.salu("S_OR_B32", acc_hi, vec![acc_hi, x_hi]);
            }
            GroupArith::Xor => {
                self.salu("S_XOR_B32", acc_lo, vec![acc_lo, x_lo]);
                self.salu("S_XOR_B32", acc_hi, vec![acc_hi, x_hi]);
            }
            GroupArith::SMin | GroupArith::UMin | GroupArith::SMax | GroupArith::UMax => {
                let signed = matches!(g, GroupArith::SMin | GroupArith::SMax);
                let is_min = matches!(g, GroupArith::SMin | GroupArith::UMin);
                let (win_hi, eq_hi, win_lo, eq_win_lo, take_x) =
                    (s(self), s(self), s(self), s(self), s(self));
                let cmp_hi = if signed { "S_CMP_LT_I32" } else { "S_CMP_LT_U32" };
                let (hi_l, hi_r, lo_l, lo_r) = if is_min {
                    (x_hi, acc_hi, x_lo, acc_lo)
                } else {
                    (acc_hi, x_hi, acc_lo, x_lo)
                };
                self.sopc(cmp_hi, [hi_l, hi_r]);
                self.salu("S_CSELECT_B32", win_hi, vec![O::Imm(1), O::Imm(0)]);
                self.sopc("S_CMP_EQ_U32", [x_hi, acc_hi]);
                self.salu("S_CSELECT_B32", eq_hi, vec![O::Imm(1), O::Imm(0)]);
                self.sopc("S_CMP_LT_U32", [lo_l, lo_r]);
                self.salu("S_CSELECT_B32", win_lo, vec![O::Imm(1), O::Imm(0)]);
                self.salu("S_AND_B32", eq_win_lo, vec![eq_hi, win_lo]);
                self.salu("S_OR_B32", take_x, vec![win_hi, eq_win_lo]);
                self.sopc("S_CMP_LG_U32", [take_x, O::Imm(0)]);
                self.salu("S_CSELECT_B32", acc_lo, vec![x_lo, acc_lo]);
                self.sopc("S_CMP_LG_U32", [take_x, O::Imm(0)]);
                self.salu("S_CSELECT_B32", acc_hi, vec![x_hi, acc_hi]);
            }
            _ => {}
        }
        if inclusive {
            write(self);
        }
        self.salu("S_LSHL_B32", bit, vec![O::Imm(1), lane]);
        self.salu("S_AND_NOT1_B32", rem, vec![rem, bit]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: top });
        self.mi.push(MI::LoopEnd);
        self.mi.push(MI::Label(end));
        if !scan {
            let d = self.def_v(r);
            self.valu("V_MOV_B32", O::R(d, 0), vec![acc_lo], 0);
            self.valu("V_MOV_B32", O::R(d, 1), vec![acc_hi], 0);
        }
        Ok(())
    }

    /// Reduction or scan over the active lanes: a scalar loop visits them
    /// in lane order, accumulating in an SGPR and (for scans) writing each
    /// lane's prefix into its lane of the result.
    fn wave_scan(&mut self, o: SubgroupOp, g: GroupArith, v: ValueId, r: ValueId) -> Result<(), Error> {
        let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let op = match g {
            GroupArith::IAdd => "S_ADD_CO_U32",
            GroupArith::FAdd => "S_ADD_F32",
            GroupArith::IMul => "S_MUL_I32",
            GroupArith::FMul => "S_MUL_F32",
            GroupArith::SMin => "S_MIN_I32",
            GroupArith::UMin => "S_MIN_U32",
            GroupArith::FMin => "S_MIN_NUM_F32",
            GroupArith::SMax => "S_MAX_I32",
            GroupArith::UMax => "S_MAX_U32",
            GroupArith::FMax => "S_MAX_NUM_F32",
            GroupArith::And => "S_AND_B32",
            GroupArith::Or => "S_OR_B32",
            GroupArith::Xor => "S_XOR_B32",
        };
        let scan = !matches!(o, SubgroupOp::Reduce(_));
        let inclusive = matches!(o, SubgroupOp::InclusiveScan(_));
        let val = self.in_vgpr(v)?;
        let (rem, acc, lane, x, bit) = (s(self), s(self), s(self), s(self), s(self));
        let pre = if scan {
            let p = O::R(self.def_v(r), 0);
            self.valu("V_MOV_B32", p, vec![O::Imm(0)], 0);
            Some(p)
        } else {
            None
        };
        let (top, end) = (self.label(), self.label());
        self.salu("S_MOV_B32", rem, vec![O::Exec]);
        self.salu("S_MOV_B32", acc, vec![O::Imm(g.identity())]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: end });
        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(top));
        self.salu("S_CTZ_I32_B32", lane, vec![rem]);
        self.mi.push(MI::Valu { name: "V_READLANE_B32", dst: x, sdst: None, src: vec![val, lane], neg: 0 });
        let write = |me: &mut Self| {
            if let Some(p) = pre {
                me.mi.push(MI::Valu { name: "V_WRITELANE_B32", dst: p, sdst: None, src: vec![acc, lane], neg: 0 });
            }
        };
        if !inclusive {
            write(self);
        }
        self.salu(op, acc, vec![acc, x]);
        if inclusive {
            write(self);
        }
        self.salu("S_LSHL_B32", bit, vec![O::Imm(1), lane]);
        // SCC = (rem != 0) after the and-not.
        self.salu("S_AND_NOT1_B32", rem, vec![rem, bit]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: top });
        self.mi.push(MI::LoopEnd);
        self.mi.push(MI::Label(end));
        if !scan {
            let d = O::R(self.def_v(r), 0);
            self.valu("V_MOV_B32", d, vec![acc], 0);
        }
        Ok(())
    }

    /// Physical VGPR of fragment input `bit` (an `SPI_PS_INPUT_ENA` bit):
    /// enabled inputs are packed in bit order.
    fn ps_vgpr(&self, bit: u32) -> u8 {
        let widths = [2u32, 2, 2, 3, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1];
        (0..bit.trailing_zeros()).filter(|i| self.ps_input_ena & (1 << i) != 0).map(|i| widths[i as usize]).sum::<u32>() as u8
    }

    /// Vertex shader: the VGPR the SPI loads the vertex id into (GFX10.3
    /// NGG v5, GFX12 v3).
    fn vs_vertex_vgpr(&self) -> u8 {
        if self.gfx10 { 5 } else { 3 }
    }

    /// Vertex shader: the instance id's VGPR (GFX10.3 NGG v8, GFX12 v4).
    fn vs_instance_vgpr(&self) -> u8 {
        if self.gfx10 { 8 } else { 4 }
    }

    /// Number of VGPRs the hardware fills before the shader starts.
    pub fn input_vgprs(&self) -> u8 {
        match self.f.stage {
            Stage::Compute
            | Stage::RayGeneration
            | Stage::ClosestHit
            | Stage::Miss
            | Stage::AnyHit
            | Stage::Intersection
            | Stage::Callable => 1,
            // GFX10.3 NGG: vtx offsets 0-1, prim id, invocation id, vtx
            // offset 2, then the vertex id (v5), two user VGPRs and the
            // instance id (v8). GFX12: v3 and v4.
            Stage::Vertex if self.gfx10 => 9,
            Stage::Vertex => 5,
            Stage::Fragment => self.ps_vgpr(1 << 16),
        }
    }

    fn graphics_builtin(&mut self, b: Builtin, r: ValueId) -> Result<(), Error> {
        let stage = self.f.stage;
        let need = |s: Stage| if stage == s { Ok(()) } else { unsup(format!("{b:?} in a {stage:?} shader")) };
        let base = self.abi.base_vertex_sgpr();
        match b {
            Builtin::VertexIndex | Builtin::InstanceIndex => {
                need(Stage::Vertex)?;
                let (v, s) = if b == Builtin::VertexIndex { (self.vs_vertex_vgpr(), base) } else { (self.vs_instance_vgpr(), base + 1) };
                let d = O::R(self.def_v(r), 0);
                self.valu("V_ADD_NC_U32", d, vec![O::PS(s), O::PV(v)], 0);
            }
            Builtin::BaseVertex | Builtin::BaseInstance => {
                need(Stage::Vertex)?;
                let s = if b == Builtin::BaseVertex { base } else { base + 1 };
                let d = O::R(self.def_v(r), 0);
                self.valu("V_MOV_B32", d, vec![O::PS(s)], 0);
            }
            Builtin::DrawIndex => {
                need(Stage::Vertex)?;
                let s = self
                    .abi
                    .draw_index_sgpr()
                    .ok_or_else(|| Error::Internal("DrawIndex SGPR missing from ABI".into()))?;
                let d = O::R(self.def_v(r), 0);
                self.valu("V_MOV_B32", d, vec![O::PS(s)], 0);
            }
            Builtin::ViewIndex => {
                if !matches!(stage, Stage::Vertex | Stage::Fragment) {
                    return unsup(format!("{b:?} in a {stage:?} shader"));
                }
                let s = self
                    .abi
                    .view_index_sgpr()
                    .ok_or_else(|| Error::Internal("ViewIndex SGPR missing from ABI".into()))?;
                let d = O::R(self.def_v(r), 0);
                self.valu("V_MOV_B32", d, vec![O::PS(s)], 0);
            }
            Builtin::FragCoord => {
                need(Stage::Fragment)?;
                let want = self.builtin_comps.get(&r).copied().unwrap_or(15);
                let d = self.def_v(r);
                for k in (0..4u8).filter(|k| want & (1 << k) != 0) {
                    let p = O::PV(self.ps_vgpr(crate::ps_input::POS_X_FLOAT << k));
                    // The hardware gives w; gl_FragCoord.w is 1/w.
                    let name = if k == 3 { "V_RCP_F32" } else { "V_MOV_B32" };
                    self.valu(name, O::R(d, k), vec![p], 0);
                }
            }
            Builtin::FrontFacing => {
                need(Stage::Fragment)?;
                // A bool FrontFacing is the compare's lane mask; the I32 one
                // the SPIR-V path makes (atrium-gir build.rs) is 0 or 1 per
                // lane, so the mask is turned into that.
                let p = O::PV(self.ps_vgpr(crate::ps_input::FRONT_FACE));
                if self.ty(r).scalar() == Scalar::Bool {
                    let d = O::R(self.def_s(r), 0);
                    self.valu("V_CMP_LT_F32", d, vec![O::Imm(0), p], 0);
                } else {
                    let m = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_LT_F32", m, vec![O::Imm(0), p], 0);
                    let d = O::R(self.def_v(r), 0);
                    self.valu("V_CNDMASK_B32", d, vec![O::Imm(0), O::Imm(1), m], 0);
                }
            }
            Builtin::PrimitiveId => {
                need(Stage::Fragment)?;
                let pr = self.prim_id_reg.ok_or_else(|| Error::Internal("PrimitiveId not loaded".into()))?;
                let d = O::R(self.def_v(r), 0);
                self.valu("V_MOV_B32", d, vec![O::R(pr, 0)], 0);
            }
            Builtin::HelperInvocation => {
                need(Stage::Fragment)?;
                let d = O::R(self.def_s(r), 0);
                if self.needs_wqm && self.has_demote {
                    let t = O::R(self.vreg(Class::S, 1), 0);
                    self.salu("S_AND_NOT1_B32", t, vec![O::Exec, O::R(self.coverage, 0)]);
                    self.salu("S_OR_B32", t, vec![t, O::R(self.killed, 0)]);
                    self.salu("S_AND_B32", d, vec![O::Exec, t]);
                } else if self.needs_wqm {
                    self.salu("S_AND_NOT1_B32", d, vec![O::Exec, O::R(self.coverage, 0)]);
                } else if self.has_demote {
                    self.salu("S_AND_B32", d, vec![O::Exec, O::R(self.killed, 0)]);
                } else {
                    self.salu("S_MOV_B32", d, vec![O::Imm(0)]);
                }
            }
            _ => return unsup(format!("{b:?}")),
        }
        Ok(())
    }

    fn builtin(&mut self, b: Builtin, r: ValueId) -> Result<(), Error> {
        let ls = self.f.local_size;
        let want = self.builtin_comps.get(&r).copied().unwrap_or(7);
        if self.f.stage != Stage::Compute
            && matches!(b, Builtin::LocalId | Builtin::GlobalId | Builtin::WorkgroupId | Builtin::NumWorkgroups | Builtin::LocalIndex | Builtin::SubgroupId | Builtin::NumSubgroups)
        {
            return unsup(format!("{b:?} in a {:?} shader", self.f.stage));
        }
        match b {
            Builtin::VertexIndex | Builtin::InstanceIndex | Builtin::BaseVertex | Builtin::BaseInstance
            | Builtin::DrawIndex | Builtin::ViewIndex | Builtin::FragCoord | Builtin::FrontFacing
            | Builtin::PrimitiveId | Builtin::HelperInvocation => {
                return self.graphics_builtin(b, r);
            }
            Builtin::LocalId | Builtin::GlobalId => {
                let d = self.def_v(r);
                for k in (0..3u8).filter(|k| want & (1 << k) != 0) {
                    if b == Builtin::GlobalId && ls[k as usize] == 1 {
                        let g = self.tgid(k);
                        self.valu("V_MOV_B32", O::R(d, k), vec![g], 0);
                    } else {
                        // Packed local id: x [9:0], y [19:10], z [29:20] in v0.
                        self.valu("V_BFE_U32", O::R(d, k), vec![O::PV(0), O::Imm(10 * k as u32), O::Imm(10)], 0);
                        if b == Builtin::GlobalId {
                            let g = self.tgid(k);
                            self.valu("V_MAD_U32_U24", O::R(d, k), vec![g, O::Imm(ls[k as usize]), O::R(d, k)], 0);
                        }
                    }
                }
            }
            Builtin::WorkgroupId => {
                let d = self.def_v(r);
                for k in (0..3u8).filter(|k| want & (1 << k) != 0) {
                    let g = self.tgid(k);
                    self.valu("V_MOV_B32", O::R(d, k), vec![g], 0);
                }
            }
            Builtin::NumWorkgroups => {
                let Some(base) = self.abi.num_workgroups_sgpr() else {
                    return Err(Error::Internal("NumWorkgroups SGPR missing from ABI".into()));
                };
                let d = self.def_v(r);
                for k in (0..3u8).filter(|k| want & (1 << k) != 0) {
                    self.valu("V_MOV_B32", O::R(d, k), vec![O::PS(base + k)], 0);
                }
            }
            Builtin::LocalIndex => {
                let d = O::R(self.def_v(r), 0);
                let t = self.vreg(Class::V, 1);
                // x + lx * (y + ly * z)
                self.valu("V_BFE_U32", O::R(t, 0), vec![O::PV(0), O::Imm(20), O::Imm(10)], 0);
                self.valu("V_BFE_U32", d, vec![O::PV(0), O::Imm(10), O::Imm(10)], 0);
                self.valu("V_MAD_U32_U24", O::R(t, 0), vec![O::R(t, 0), O::Imm(ls[1]), d], 0);
                self.valu("V_BFE_U32", d, vec![O::PV(0), O::Imm(0), O::Imm(10)], 0);
                self.valu("V_MAD_U32_U24", d, vec![O::R(t, 0), O::Imm(ls[0]), d], 0);
            }
            Builtin::SubgroupSize => {
                self.consts.insert(r, SUBGROUP_SIZE);
            }
            Builtin::NumSubgroups => {
                self.consts.insert(r, (ls[0] * ls[1] * ls[2]).div_ceil(SUBGROUP_SIZE));
            }
            Builtin::SubgroupLocalId => {
                let t = self.lane_id();
                self.map.insert(r, match t {
                    O::R(v, c) => (v, c),
                    _ => unreachable!(),
                });
            }
            Builtin::SubgroupId => {
                if ls[0] * ls[1] * ls[2] <= SUBGROUP_SIZE {
                    self.consts.insert(r, 0);
                } else {
                    // Waves are consecutive runs of 32 local indices.
                    let t = self.vreg(Class::V, 1);
                    let d = O::R(self.def_v(r), 0);
                    self.valu("V_BFE_U32", O::R(t, 0), vec![O::PV(0), O::Imm(20), O::Imm(10)], 0);
                    self.valu("V_BFE_U32", d, vec![O::PV(0), O::Imm(10), O::Imm(10)], 0);
                    self.valu("V_MAD_U32_U24", O::R(t, 0), vec![O::R(t, 0), O::Imm(ls[1]), d], 0);
                    self.valu("V_BFE_U32", d, vec![O::PV(0), O::Imm(0), O::Imm(10)], 0);
                    self.valu("V_MAD_U32_U24", d, vec![O::R(t, 0), O::Imm(ls[0]), d], 0);
                    self.valu("V_LSHRREV_B32", d, vec![O::Imm(5), d], 0);
                }
            }
            Builtin::LaunchId => {
                let d = self.def_v(r);
                for k in (0..3u8).filter(|k| want & (1 << k) != 0) {
                    self.valu("V_BFE_U32", O::R(d, k), vec![O::PV(0), O::Imm(10 * k as u32), O::Imm(10)], 0);
                    let g = self.tgid(k);
                    self.valu("V_MAD_U32_U24", O::R(d, k), vec![g, O::Imm(ls[k as usize]), O::R(d, k)], 0);
                }
            }
            Builtin::LaunchSize => {
                let d = self.def_v(r);
                if let Some(base) = self.abi.num_workgroups_sgpr() {
                    for k in (0..3u8).filter(|k| want & (1 << k) != 0) {
                        self.valu("V_MUL_LO_U32", O::R(d, k), vec![O::PS(base + k), O::Imm(ls[k as usize])], 0);
                    }
                } else {
                    for k in (0..3u8).filter(|k| want & (1 << k) != 0) {
                        self.valu("V_MOV_B32", O::R(d, k), vec![O::Imm(0)], 0);
                    }
                }
            }
            Builtin::WorldRayOrigin
            | Builtin::WorldRayDirection
            | Builtin::ObjectRayOrigin
            | Builtin::ObjectRayDirection
            | Builtin::RayTmin
            | Builtin::RayTmax
            | Builtin::InstanceCustomIndex
            | Builtin::InstanceId
            | Builtin::HitKind
            | Builtin::IncomingRayFlags
            | Builtin::CullMask
            | Builtin::RayGeometryIndex
            | Builtin::ObjectToWorldCol(_)
            | Builtin::WorldToObjectCol(_) => {
                let n = self.ty(r).comps() as u8;
                let d = self.def_v(r);
                for k in 0..n {
                    self.valu("V_MOV_B32", O::R(d, k), vec![O::Imm(0)], 0);
                }
            }
        }
        Ok(())
    }

    /// A buffer or push-constant load that can use SMEM: uniform offset,
    /// space never written by this kernel, EXEC known non-empty, 32-bit
    /// data, and a constant offset (if any) that is dword aligned and fits
    /// the 24-bit immediate.
    fn smem_ok(&self, space: Space, off: ValueId, r: ValueId) -> bool {
        if !self.exec_live
            || self.written.contains(&space)
            || (self.robust_buffer_access && matches!(space, Space::Buffer { .. }))
            || (matches!(space, Space::Buffer { .. }) && self.written.contains(&Space::PhysicalGlobal))
            || !self.u.is_uniform(off)
        {
            return false;
        }
        if !matches!(space, Space::Buffer { .. } | Space::Push)
            || matches!(self.ty(r).scalar(), Scalar::Bool | Scalar::F16 | Scalar::I8 | Scalar::I16)
            || Self::dwords(self.ty(r)) > 4
        {
            return false;
        }
        match self.consts.get(&off) {
            Some(k) => k % 4 == 0 && (*k as i32) >= 0 && (*k as i32) < (1 << 23),
            None => true,
        }
    }

    /// Restore EXEC after a region: `save` minus lanes that left.
    fn restore(&mut self, save: VR) {
        self.salu("S_MOV_B32", O::Exec, vec![O::R(save, 0)]);
        let r = self.ret;
        self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(r, 0)]);
        if let Some(l) = self.loops.last() {
            let (b, c) = (l.brk, l.cont);
            self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(b, 0)]);
            self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(c, 0)]);
        }
    }

    fn region(&mut self, r: &'a [Node]) -> Result<(), Error> {
        for (idx, n) in r.iter().enumerate() {
            self.ctx.push(Ctx::Rest(&r[idx + 1..]));
            let res = self.node(n);
            self.ctx.pop();
            res?;
        }
        Ok(())
    }

    fn node(&mut self, n: &'a Node) -> Result<(), Error> {
        {
            match n {
                Node::Inst(i) => self.inst(i)?,
                Node::If { cond, then, els, results } => {
                    let mut taken = HashSet::new();
                    for (k, v) in results.iter().enumerate() {
                        // Share the slot with a value one arm yields that
                        // nothing after the `if` reads (on these lanes).
                        let cand = [yielded(then, k), yielded(els, k)].into_iter().flatten().find(|q| {
                            !taken.contains(q) && self.ty(*q) == self.ty(*v) && self.shareable(*q) && !self.live_after(*q, None)
                        });
                        match cand {
                            Some(q) => {
                                taken.insert(q);
                                let m = self.map[&q];
                                self.map.insert(*v, m);
                            }
                            None => self.def_slot(*v),
                        }
                    }
                    let c = self.src(*cond, 0)?;
                    let save = self.vreg(Class::S, 1);
                    if then.is_empty() && results.is_empty() {
                        // Only an else arm: run it under exec & !cond.
                        let l_end = self.label();
                        self.salu("S_MOV_B32", O::R(save, 0), vec![O::Exec]);
                        self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, c]);
                        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_end });
                        let live = self.exec_live;
                        self.exec_live = true;
                        self.yields.push(vec![]);
                        self.region(els)?;
                        self.yields.pop();
                        self.mi.push(MI::Label(l_end));
                        self.exec_live = live && !leaves(els);
                        if leaves(els) {
                            self.restore(save);
                        } else {
                            self.salu("S_MOV_B32", O::Exec, vec![O::R(save, 0)]);
                        }
                        return Ok(());
                    }
                    let (l_else, l_end) = (self.label(), self.label());
                    self.salu("S_AND_SAVEEXEC_B32", O::R(save, 0), vec![c]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_else });
                    let live = self.exec_live;
                    self.exec_live = true;
                    self.yields.push(results.clone());
                    self.region(then)?;
                    self.mi.push(MI::Label(l_else));
                    if !els.is_empty() {
                        self.salu("S_AND_NOT1_B32", O::Exec, vec![O::R(save, 0), c]);
                        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_end });
                        self.exec_live = true;
                        self.region(els)?;
                    }
                    self.yields.pop();
                    self.mi.push(MI::Label(l_end));
                    self.exec_live = live && !(leaves(then) || leaves(els));
                    if leaves(then) || leaves(els) {
                        self.restore(save);
                    } else {
                        self.salu("S_MOV_B32", O::Exec, vec![O::R(save, 0)]);
                    }
                }
                Node::Loop { inits, params, body, results } => {
                    if let Some((pre_nodes, cond, cont_body, cont_vals, brk_vals, then_continues)) =
                        self.match_uniform_scalar_loop(body)
                    {
                        self.emit_uniform_scalar_loop(
                            inits,
                            params,
                            body,
                            pre_nodes,
                            cond,
                            cont_body,
                            cont_vals,
                            brk_vals,
                            then_continues,
                            results,
                        )?;
                        return Ok(());
                    }
                    let mut taken = HashSet::new();
                    for (p, i) in params.iter().zip(inits) {
                        // A parameter takes over an init that nothing reads
                        // later: not the loop body, not after the loop.
                        if self.ty(*p) == self.ty(*i)
                            && inits.iter().filter(|x| *x == i).count() == 1
                            && taken.insert(*i)
                            && self.shareable(*i)
                            && !self.live_after(*i, Some(body))
                        {
                            let m = self.map[i];
                            self.map.insert(*p, m);
                        } else {
                            self.def_slot(*p);
                        }
                    }
                    // A result takes over the parameter every break passes
                    // for it: after the loop the parameter is gone, and
                    // lanes still iterating write it only for themselves.
                    let mut brks = vec![];
                    breaks(body, &mut brks);
                    let mut used_params = HashSet::new();
                    for (k, v) in results.iter().enumerate() {
                        let same = brks.first().and_then(|b| b.get(k).copied()).filter(|q| {
                            params.contains(q)
                                && brks.iter().all(|b| b.get(k) == Some(q))
                                && self.ty(*q) == self.ty(*v)
                                && self.ty(*q).scalar() != Scalar::Bool
                                && !used_params.contains(q)
                        });
                        match same {
                            Some(q) => {
                                used_params.insert(q);
                                let m = self.map[&q];
                                self.map.insert(*v, m);
                            }
                            None => self.def_slot(*v),
                        }
                    }
                    let pairs: Vec<(ValueId, ValueId)> = params.iter().copied().zip(inits.iter().copied()).collect();
                    self.parallel_copy(&pairs)?;
                    let (brk, cont) = (self.vreg(Class::S, 1), self.vreg(Class::S, 1));
                    self.salu("S_MOV_B32", O::R(brk, 0), vec![O::Imm(0)]);
                    let top = self.label();
                    self.mi.push(MI::LoopBegin);
                    self.mi.push(MI::Label(top));
                    self.salu("S_MOV_B32", O::R(cont, 0), vec![O::Imm(0)]);
                    self.loops.push(LoopRegs { brk, cont, params: params.clone(), results: results.clone() });
                    // Later iterations start with live lanes (the back edge
                    // is taken only then); the first has the entry mask.
                    let live = self.exec_live;
                    let mut defined: HashSet<ValueId> = params.iter().copied().collect();
                    defs_in(body, &mut defined);
                    self.ctx.push(Ctx::Loop { body, defined });
                    let res = self.region(body);
                    self.ctx.pop();
                    res?;
                    self.exec_live = live && !contains_return(body);
                    self.loops.pop();
                    self.salu("S_OR_B32", O::Exec, vec![O::Exec, O::R(cont, 0)]);
                    self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: top });
                    self.mi.push(MI::LoopEnd);
                    self.salu("S_MOV_B32", O::Exec, vec![O::R(brk, 0)]);
                }
            }
        }
        Ok(())
    }

    fn has_side_exits(r: &[Node]) -> bool {
        leaves(r) || region_any(r, &|op| matches!(op, Op::Discard | Op::Demote))
    }

    #[allow(clippy::type_complexity)]
    fn match_uniform_scalar_loop<'r>(
        &self,
        body: &'r Region,
    ) -> Option<(&'r [Node], ValueId, &'r [Node], &'r [ValueId], &'r [ValueId], bool)> {
        let (if_node, pre_nodes) = body.split_last()?;
        let Node::If { cond, then, els, results: if_results } = if_node else {
            return None;
        };
        if !if_results.is_empty() || !self.u.is_uniform(*cond) || Self::has_side_exits(pre_nodes) {
            return None;
        }
        if let Some((Node::Inst(Inst { op: Op::Continue(cont_vals), .. }), then_prefix)) = then.split_last() {
            if let [Node::Inst(Inst { op: Op::Break(brk_vals), .. })] = els.as_slice() {
                if !Self::has_side_exits(then_prefix) {
                    return Some((pre_nodes, *cond, then_prefix, cont_vals, brk_vals, true));
                }
            }
        }
        if let Some((Node::Inst(Inst { op: Op::Continue(cont_vals), .. }), els_prefix)) = els.split_last() {
            if let [Node::Inst(Inst { op: Op::Break(brk_vals), .. })] = then.as_slice() {
                if !Self::has_side_exits(els_prefix) {
                    return Some((pre_nodes, *cond, els_prefix, cont_vals, brk_vals, false));
                }
            }
        }
        None
    }

    fn record_f32_lit(&self, v: ValueId, as_sgpr: bool, out: &mut Vec<(u32, bool)>) {
        if out.len() >= 8 {
            return;
        }
        if let Some(&bits) = self.consts.get(&v) {
            if self.ty(v) == Ty::F32 && !inline(bits) && bits != 0x8000_0000 {
                if let Some(entry) = out.iter_mut().find(|(b, _)| *b == bits) {
                    if !as_sgpr {
                        entry.1 = false;
                    }
                } else {
                    out.push((bits, as_sgpr));
                }
            }
        }
    }

    fn collect_loop_f32_literals(&self, r: &[Node], out: &mut Vec<(u32, bool)>) {
        if out.len() >= 8 {
            return;
        }
        // Track single-use F32 FMuls in this region: their paired FAdd addend can be
        // folded directly into `V_FMAAK_F32` without spending a VGPR to hoist it, and
        // pure FMA multiplicands paired with a VGPR can live in an SGPR (`SRC0`).
        let mut local_fmul: HashMap<ValueId, (ValueId, ValueId)> = HashMap::new();
        for n in r {
            match n {
                Node::Inst(i) => {
                    if let (Some(res), Op::Bin(BinOp::FMul, mx, my)) = (i.result, &i.op) {
                        if self.ty(res) == Ty::F32 && self.uses.get(&res).copied() == Some(1) {
                            local_fmul.insert(res, (*mx, *my));
                        }
                    }
                    match &i.op {
                        Op::Bin(BinOp::FAdd, x, y)
                            if i.result.is_some_and(|res| self.ty(res) == Ty::F32) =>
                        {
                            if let Some(&(mx, my)) = local_fmul.get(x).filter(|_| !local_fmul.contains_key(y)) {
                                let mx_const = self.consts.contains_key(&mx);
                                let my_const = self.consts.contains_key(&my);
                                self.record_f32_lit(mx, !my_const && !self.u.is_uniform(my), out);
                                self.record_f32_lit(my, !mx_const && !self.u.is_uniform(mx), out);
                            } else if let Some(&(mx, my)) = local_fmul.get(y).filter(|_| !local_fmul.contains_key(x)) {
                                let mx_const = self.consts.contains_key(&mx);
                                let my_const = self.consts.contains_key(&my);
                                self.record_f32_lit(mx, !my_const && !self.u.is_uniform(my), out);
                                self.record_f32_lit(my, !mx_const && !self.u.is_uniform(mx), out);
                            } else {
                                self.record_f32_lit(*x, false, out);
                                self.record_f32_lit(*y, false, out);
                            }
                        }
                        Op::Bin(BinOp::FMul, mx, my)
                            if i.result.is_some_and(|res| self.ty(res) == Ty::F32) =>
                        {
                            let mx_const = self.consts.contains_key(mx);
                            let my_const = self.consts.contains_key(my);
                            self.record_f32_lit(*mx, !my_const && !self.u.is_uniform(*my), out);
                            self.record_f32_lit(*my, !mx_const && !self.u.is_uniform(*mx), out);
                        }
                        Op::Fma(a, b, _) => {
                            let a_const = self.consts.contains_key(a);
                            let b_const = self.consts.contains_key(b);
                            self.record_f32_lit(*a, !b_const && !self.u.is_uniform(*b), out);
                            self.record_f32_lit(*b, !a_const && !self.u.is_uniform(*a), out);
                        }
                        _ => {
                            for v in i.op.operands() {
                                self.record_f32_lit(v, false, out);
                            }
                        }
                    }
                }
                Node::If { cond, then, els, .. } => {
                    self.record_f32_lit(*cond, false, out);
                    self.collect_loop_f32_literals(then, out);
                    self.collect_loop_f32_literals(els, out);
                }
                Node::Loop { inits, body, .. } => {
                    for v in inits {
                        self.record_f32_lit(*v, false, out);
                    }
                    self.collect_loop_f32_literals(body, out);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_uniform_scalar_loop(
        &mut self,
        inits: &[ValueId],
        params: &[ValueId],
        body: &'a Region,
        pre_nodes: &'a [Node],
        cond: ValueId,
        cont_body: &'a [Node],
        cont_vals: &'a [ValueId],
        brk_vals: &'a [ValueId],
        then_continues: bool,
        results: &[ValueId],
    ) -> Result<(), Error> {
        let l_skip = if !self.exec_live {
            let l = self.label();
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l });
            Some(l)
        } else {
            None
        };

        let mut taken = HashSet::new();
        for (p, i) in params.iter().zip(inits) {
            if self.u.is_uniform(*p) && self.ty(*p) == Ty::I32 {
                self.def_s(*p);
            } else if self.ty(*p) == self.ty(*i)
                && inits.iter().filter(|x| *x == i).count() == 1
                && taken.insert(*i)
                && self.shareable(*i)
                && !self.live_after(*i, Some(body))
            {
                let m = self.map[i];
                self.map.insert(*p, m);
            } else {
                self.def_slot(*p);
            }
        }

        let mut used_params = HashSet::new();
        for (k, v) in results.iter().enumerate() {
            let same = brk_vals.get(k).copied().filter(|q| {
                params.contains(q)
                    && self.ty(*q) == self.ty(*v)
                    && self.ty(*q).scalar() != Scalar::Bool
                    && self.map.get(q).map_or(false, |(vr, _)| self.vregs[*vr as usize].class == Class::V)
                    && !used_params.contains(q)
            });
            match same {
                Some(q) => {
                    used_params.insert(q);
                    let m = self.map[&q];
                    self.map.insert(*v, m);
                }
                None => self.def_slot(*v),
            }
        }

        let init_pairs: Vec<(ValueId, ValueId)> = params.iter().copied().zip(inits.iter().copied()).collect();
        self.parallel_copy(&init_pairs)?;

        let old_hoisted = self.hoisted_consts.clone();
        if self.scalar_loop_depth == 0 {
            let mut lits = vec![];
            self.collect_loop_f32_literals(body, &mut lits);
            for (bits, as_sgpr) in lits {
                if as_sgpr {
                    let sr = self.vreg(Class::S, 1);
                    self.salu("S_MOV_B32", O::R(sr, 0), vec![O::Imm(bits)]);
                    self.hoisted_consts.insert(bits, O::R(sr, 0));
                } else {
                    let vr = self.vreg(Class::V, 1);
                    self.valu("V_MOV_B32", O::R(vr, 0), vec![O::Imm(bits)], 0);
                    self.hoisted_consts.insert(bits, O::R(vr, 0));
                }
            }
        }

        let fused_cmp = if self.uses.get(&cond).copied() == Some(1) {
            pre_nodes.iter().find_map(|n| match n {
                Node::Inst(Inst {
                    result: Some(r),
                    op: Op::Cmp(op @ (CmpOp::IEq | CmpOp::INe | CmpOp::ULt | CmpOp::ULe | CmpOp::SLt | CmpOp::SLe), a, b),
                }) if *r == cond && self.ty(*a) == Ty::I32 => Some((*op, *a, *b)),
                _ => None,
            })
        } else {
            None
        };

        let top = self.label();
        let l_break = self.label();
        let rotated = match fused_cmp {
            Some((cmp_op, a, b)) if pre_nodes.len() == 1 => {
                let sopc_name = match cmp_op {
                    CmpOp::IEq => "S_CMP_EQ_U32",
                    CmpOp::INe => "S_CMP_LG_U32",
                    CmpOp::ULt => "S_CMP_LT_U32",
                    CmpOp::ULe => "S_CMP_LE_U32",
                    CmpOp::SLt => "S_CMP_LT_I32",
                    CmpOp::SLe => "S_CMP_LE_I32",
                    _ => unreachable!(),
                };
                let (sx0, sy0) = (self.in_sgpr(a)?, self.in_sgpr(b)?);
                self.sopc(sopc_name, [sx0, sy0]);
                let guard_br = if then_continues { "S_CBRANCH_SCC0" } else { "S_CBRANCH_SCC1" };
                self.mi.push(MI::Branch { name: guard_br, target: l_break });
                Some((sopc_name, a, b, sx0, sy0))
            }
            _ => None,
        };

        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(top));

        let mut defined: HashSet<ValueId> = params.iter().copied().collect();
        defs_in(body, &mut defined);
        self.ctx.push(Ctx::Loop { body, defined });
        self.scalar_loop_depth += 1;

        let exit_res = if let Some((sopc_name, a, b, sx0, sy0)) = rotated {
            (|| -> Result<(), Error> {
                self.region(cont_body)?;
                let cont_pairs: Vec<(ValueId, ValueId)> = params.iter().copied().zip(cont_vals.iter().copied()).collect();
                self.parallel_copy(&cont_pairs)?;
                let sx = if params.contains(&a) { self.in_sgpr(a)? } else { sx0 };
                let sy = if params.contains(&b) { self.in_sgpr(b)? } else { sy0 };
                self.sopc(sopc_name, [sx, sy]);
                let back_br = if then_continues { "S_CBRANCH_SCC1" } else { "S_CBRANCH_SCC0" };
                self.mi.push(MI::Branch { name: back_br, target: top });
                Ok(())
            })()
        } else {
            if fused_cmp.is_some() {
                self.skip_cmp_values.insert(cond);
            }
            let pre_res = self.region(pre_nodes);
            self.skip_cmp_values.remove(&cond);
            if let Err(e) = pre_res {
                self.scalar_loop_depth -= 1;
                self.hoisted_consts = old_hoisted;
                self.ctx.pop();
                return Err(e);
            }

            (|| -> Result<(), Error> {
                match fused_cmp {
                    Some((cmp_op, a, b)) => {
                        let (sx, sy) = (self.in_sgpr(a)?, self.in_sgpr(b)?);
                        let sopc_name = match cmp_op {
                            CmpOp::IEq => "S_CMP_EQ_U32",
                            CmpOp::INe => "S_CMP_LG_U32",
                            CmpOp::ULt => "S_CMP_LT_U32",
                            CmpOp::ULe => "S_CMP_LE_U32",
                            CmpOp::SLt => "S_CMP_LT_I32",
                            CmpOp::SLe => "S_CMP_LE_I32",
                            _ => unreachable!(),
                        };
                        self.sopc(sopc_name, [sx, sy]);
                        let br_name = if then_continues { "S_CBRANCH_SCC0" } else { "S_CBRANCH_SCC1" };
                        self.mi.push(MI::Branch { name: br_name, target: l_break });
                    }
                    None => {
                        let cs = self.in_sgpr(cond)?;
                        self.sopc("S_CMP_EQ_U32", [cs, O::Imm(0)]);
                        let br_name = if then_continues { "S_CBRANCH_SCC1" } else { "S_CBRANCH_SCC0" };
                        self.mi.push(MI::Branch { name: br_name, target: l_break });
                    }
                }
                self.region(cont_body)?;
                let cont_pairs: Vec<(ValueId, ValueId)> = params.iter().copied().zip(cont_vals.iter().copied()).collect();
                self.parallel_copy(&cont_pairs)?;
                self.mi.push(MI::Branch { name: "S_BRANCH", target: top });
                Ok(())
            })()
        };

        self.scalar_loop_depth -= 1;
        self.hoisted_consts = old_hoisted;
        self.ctx.pop();
        exit_res?;

        self.mi.push(MI::LoopEnd);
        self.mi.push(MI::Label(l_break));
        let brk_pairs: Vec<(ValueId, ValueId)> = results.iter().copied().zip(brk_vals.iter().copied()).collect();
        self.parallel_copy(&brk_pairs)?;
        if let Some(l) = l_skip {
            self.mi.push(MI::Label(l));
        }
        Ok(())
    }

    fn emit_priv_scratch_load(
        &mut self,
        space: Space,
        r: ValueId,
        off: ValueId,
        ty: Ty,
        base_bytes: u32,
        size_bytes: u32,
    ) -> Result<(), Error> {
        let n = Self::dwords(ty);
        if let Some(byte_off) = self.consts.get(&off).copied() {
            let elem_bytes = ty.scalar().bytes();
            if elem_bytes < 4 {
                if byte_off % elem_bytes != 0 {
                    return unsup("unaligned private load");
                }
                let mask = (1u32 << (elem_bytes * 8)) - 1;
                let d = self.def_v(r);
                for c in 0..ty.comps() {
                    let elem_off = byte_off
                        .checked_add((c as u32) * elem_bytes)
                        .ok_or_else(|| Error::Unsupported("private offset overflow".into()))?;
                    if elem_off + elem_bytes > size_bytes {
                        return Err(Error::Unsupported(format!(
                            "constant offset {elem_off} out of range for {space:?} scratch ({size_bytes} B)"
                        )));
                    }
                    let word_off = elem_off & !3u32;
                    let shift = (elem_off & 3) * 8;
                    let w = O::R(self.vreg(Class::V, 1), 0);
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_LOAD_B32",
                        vdst: Some(w),
                        vaddr: None,
                        data: None,
                        ioff: (base_bytes + word_off) as i32,
                    });
                    if shift > 0 {
                        let shifted = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_LSHRREV_B32", shifted, vec![O::Imm(shift), w], 0);
                        self.valu("V_AND_B32", O::R(d, c as u8), vec![O::Imm(mask), shifted], 0);
                    } else {
                        self.valu("V_AND_B32", O::R(d, c as u8), vec![O::Imm(mask), w], 0);
                    }
                }
            } else if ty.scalar() == Scalar::Bool {
                if byte_off % 4 != 0 || byte_off.checked_add((n as u32) * 4).is_none_or(|e| e > size_bytes) {
                    return Err(Error::Unsupported(format!(
                        "constant offset {byte_off} out of range for {space:?} scratch ({size_bytes} B)"
                    )));
                }
                let d = self.def_s_n(r);
                for c in 0..n as usize {
                    let w = O::R(self.vreg(Class::V, 1), 0);
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_LOAD_B32",
                        vdst: Some(w),
                        vaddr: None,
                        data: None,
                        ioff: (base_bytes + byte_off + (c as u32) * 4) as i32,
                    });
                    self.valu("V_CMP_NE_U32", O::R(d, c as u8), vec![w, O::Imm(0)], 0);
                }
            } else {
                if byte_off % 4 != 0 || byte_off.checked_add((n as u32) * 4).is_none_or(|e| e > size_bytes) {
                    return Err(Error::Unsupported(format!(
                        "constant offset {byte_off} out of range for {space:?} scratch ({size_bytes} B)"
                    )));
                }
                let d = self.def_v(r);
                for c in 0..n as usize {
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_LOAD_B32",
                        vdst: Some(O::R(d, c as u8)),
                        vaddr: None,
                        data: None,
                        ioff: (base_bytes + byte_off + (c as u32) * 4) as i32,
                    });
                }
            }
            return Ok(());
        }

        let elem_bytes = ty.scalar().bytes();
        let off_v = self.in_vgpr(off)?;
        if elem_bytes < 4 {
            let d = self.def_v(r);
            let mask = (1u32 << (elem_bytes * 8)) - 1;
            let max_off = size_bytes.saturating_sub(elem_bytes);
            for c in 0..ty.comps() {
                let raw_off = if c == 0 {
                    off_v
                } else {
                    let eo = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_ADD_NC_U32", eo, vec![O::Imm((c as u32) * elem_bytes), off_v], 0);
                    eo
                };
                let elem_off = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_MIN_U32", elem_off, vec![O::Imm(max_off), raw_off], 0);
                let word_off = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", word_off, vec![O::Imm(!3u32), elem_off], 0);
                let byte_lane = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", byte_lane, vec![O::Imm(3), elem_off], 0);
                let bit_shift = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_LSHLREV_B32", bit_shift, vec![O::Imm(3), byte_lane], 0);
                let w = O::R(self.vreg(Class::V, 1), 0);
                self.mi.push(MI::Scratch {
                    name: "SCRATCH_LOAD_B32",
                    vdst: Some(w),
                    vaddr: Some(word_off),
                    data: None,
                    ioff: base_bytes as i32,
                });
                let shifted = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_LSHRREV_B32", shifted, vec![bit_shift, w], 0);
                self.valu("V_AND_B32", O::R(d, c as u8), vec![O::Imm(mask), shifted], 0);
            }
        } else {
            let max_base = size_bytes.saturating_sub((n as u32) * 4);
            let clamped = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_MIN_U32", clamped, vec![O::Imm(max_base), off_v], 0);
            let aligned = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_AND_B32", aligned, vec![O::Imm(!3u32), clamped], 0);
            if ty.scalar() == Scalar::Bool {
                let d = self.def_s_n(r);
                for c in 0..n as usize {
                    let w = O::R(self.vreg(Class::V, 1), 0);
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_LOAD_B32",
                        vdst: Some(w),
                        vaddr: Some(aligned),
                        data: None,
                        ioff: (base_bytes + (c as u32) * 4) as i32,
                    });
                    self.valu("V_CMP_NE_U32", O::R(d, c as u8), vec![w, O::Imm(0)], 0);
                }
            } else {
                let d = self.def_v(r);
                for c in 0..n as usize {
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_LOAD_B32",
                        vdst: Some(O::R(d, c as u8)),
                        vaddr: Some(aligned),
                        data: None,
                        ioff: (base_bytes + (c as u32) * 4) as i32,
                    });
                }
            }
        }
        Ok(())
    }

    fn emit_priv_scratch_store(
        &mut self,
        space: Space,
        off: ValueId,
        v: ValueId,
        ty: Ty,
        base_bytes: u32,
        size_bytes: u32,
    ) -> Result<(), Error> {
        let n = Self::dwords(ty);
        if let Some(byte_off) = self.consts.get(&off).copied() {
            let elem_bytes = ty.scalar().bytes();
            if elem_bytes < 4 {
                if byte_off % elem_bytes != 0 {
                    return unsup("unaligned private store");
                }
                let mask = (1u32 << (elem_bytes * 8)) - 1;
                for c in 0..ty.comps() {
                    let elem_off = byte_off
                        .checked_add((c as u32) * elem_bytes)
                        .ok_or_else(|| Error::Unsupported("private offset overflow".into()))?;
                    if elem_off + elem_bytes > size_bytes {
                        return Err(Error::Unsupported(format!(
                            "constant offset {elem_off} out of range for {space:?} scratch ({size_bytes} B)"
                        )));
                    }
                    let word_off = elem_off & !3u32;
                    let shift = (elem_off & 3) * 8;
                    let cur = O::R(self.vreg(Class::V, 1), 0);
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_LOAD_B32",
                        vdst: Some(cur),
                        vaddr: None,
                        data: None,
                        ioff: (base_bytes + word_off) as i32,
                    });
                    let src = self.src(v, c as u8)?;
                    let masked = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_AND_B32", masked, vec![O::Imm(mask), src], 0);
                    let shifted = if shift > 0 {
                        let sh = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_LSHLREV_B32", sh, vec![O::Imm(shift), masked], 0);
                        sh
                    } else {
                        masked
                    };
                    let cleared = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_AND_B32", cleared, vec![O::Imm(!(mask << shift)), cur], 0);
                    let updated = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_OR_B32", updated, vec![cleared, shifted], 0);
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_STORE_B32",
                        vdst: None,
                        vaddr: None,
                        data: Some(updated),
                        ioff: (base_bytes + word_off) as i32,
                    });
                }
            } else {
                if byte_off % 4 != 0 || byte_off.checked_add((n as u32) * 4).is_none_or(|e| e > size_bytes) {
                    return Err(Error::Unsupported(format!(
                        "constant offset {byte_off} out of range for {space:?} scratch ({size_bytes} B)"
                    )));
                }
                for c in 0..n as usize {
                    let s = if ty.scalar() == Scalar::Bool {
                        let vg = O::R(self.vreg(Class::V, 1), 0);
                        match self.src(v, c as u8)? {
                            O::Imm(b) => self.valu("V_MOV_B32", vg, vec![O::Imm(u32::from(b != 0))], 0),
                            m => self.valu("V_CNDMASK_B32", vg, vec![O::Imm(0), O::Imm(1), m], 0),
                        }
                        vg
                    } else {
                        let sv = self.src(v, c as u8)?;
                        self.ensure_vgpr(sv)
                    };
                    self.mi.push(MI::Scratch {
                        name: "SCRATCH_STORE_B32",
                        vdst: None,
                        vaddr: None,
                        data: Some(s),
                        ioff: (base_bytes + byte_off + (c as u32) * 4) as i32,
                    });
                }
            }
            return Ok(());
        }

        let elem_bytes = ty.scalar().bytes();
        let off_v = self.in_vgpr(off)?;
        if elem_bytes < 4 {
            let mask = (1u32 << (elem_bytes * 8)) - 1;
            let mask_v = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_MOV_B32", mask_v, vec![O::Imm(mask)], 0);
            let max_off = size_bytes.saturating_sub(elem_bytes);
            for c in 0..ty.comps() {
                let raw_off = if c == 0 {
                    off_v
                } else {
                    let eo = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_ADD_NC_U32", eo, vec![O::Imm((c as u32) * elem_bytes), off_v], 0);
                    eo
                };
                let elem_off = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_MIN_U32", elem_off, vec![O::Imm(max_off), raw_off], 0);
                let word_off = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", word_off, vec![O::Imm(!3u32), elem_off], 0);
                let byte_lane = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", byte_lane, vec![O::Imm(3), elem_off], 0);
                let bit_shift = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_LSHLREV_B32", bit_shift, vec![O::Imm(3), byte_lane], 0);
                let cur = O::R(self.vreg(Class::V, 1), 0);
                self.mi.push(MI::Scratch {
                    name: "SCRATCH_LOAD_B32",
                    vdst: Some(cur),
                    vaddr: Some(word_off),
                    data: None,
                    ioff: base_bytes as i32,
                });
                let src = self.src(v, c as u8)?;
                let masked = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", masked, vec![mask_v, src], 0);
                let shifted = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_LSHLREV_B32", shifted, vec![bit_shift, masked], 0);
                let field_mask = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_LSHLREV_B32", field_mask, vec![bit_shift, mask_v], 0);
                let clear_mask = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_NOT_B32", clear_mask, vec![field_mask], 0);
                let cleared = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_AND_B32", cleared, vec![clear_mask, cur], 0);
                let updated = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_OR_B32", updated, vec![cleared, shifted], 0);
                self.mi.push(MI::Scratch {
                    name: "SCRATCH_STORE_B32",
                    vdst: None,
                    vaddr: Some(word_off),
                    data: Some(updated),
                    ioff: base_bytes as i32,
                });
            }
        } else {
            let max_base = size_bytes.saturating_sub((n as u32) * 4);
            let clamped = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_MIN_U32", clamped, vec![O::Imm(max_base), off_v], 0);
            let aligned = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_AND_B32", aligned, vec![O::Imm(!3u32), clamped], 0);
            for c in 0..n as usize {
                let s = if ty.scalar() == Scalar::Bool {
                    let vg = O::R(self.vreg(Class::V, 1), 0);
                    match self.src(v, c as u8)? {
                        O::Imm(b) => self.valu("V_MOV_B32", vg, vec![O::Imm(u32::from(b != 0))], 0),
                        m => self.valu("V_CNDMASK_B32", vg, vec![O::Imm(0), O::Imm(1), m], 0),
                    }
                    vg
                } else {
                    let sv = self.src(v, c as u8)?;
                    self.ensure_vgpr(sv)
                };
                self.mi.push(MI::Scratch {
                    name: "SCRATCH_STORE_B32",
                    vdst: None,
                    vaddr: Some(aligned),
                    data: Some(s),
                    ioff: (base_bytes + (c as u32) * 4) as i32,
                });
            }
        }
        Ok(())
    }

    fn priv_key(sp: Space, idx: u32) -> (u8, u32) {
        let tag = match sp {
            Space::Private(_) => 0,
            Space::RayPayload(_) => 1,
            Space::HitAttribute(_) => 2,
            Space::CallableData(_) => 3,
            _ => 4,
        };
        (tag, idx)
    }

    fn preallocate_entry_state(&mut self) -> Result<(), Error> {
        const MAX_ENTRY_STATE_SLOT_DWORDS: u32 = 8192;
        const MAX_ENTRY_STATE_TOTAL_DWORDS: u32 = 16384;
        const PRIV_VGPR_MAX_DWORDS: u32 = 64;

        let mut rq_accels: Vec<(u32, Option<(u32, u32)>)> = vec![];
        let mut priv_sizes: HashMap<(u8, u32), u32> = HashMap::new();
        let f = self.f;
        let mut consts_pre: HashMap<ValueId, u32> = HashMap::new();
        region_visit(&f.body, &mut |i| {
            if let (Op::Const(c), Some(r)) = (&i.op, i.result) {
                consts_pre.insert(r, *c);
            }
        });
        let mut scan_err: Option<Error> = None;
        region_visit(&f.body, &mut |i| {
            if scan_err.is_some() {
                return;
            }
            match &i.op {
                Op::RayQueryInitialize { rq, accel, .. } => {
                    let opt_b = match *accel {
                        AccelTarget::Binding(s, b) => Some((s, b)),
                        AccelTarget::DynamicVa(_) => None,
                    };
                    if !rq_accels.iter().any(|(q, b)| *q == *rq && *b == opt_b) {
                        rq_accels.push((*rq, opt_b));
                    }
                }
                Op::Load(sp @ (Space::Private(idx) | Space::RayPayload(idx) | Space::HitAttribute(idx) | Space::CallableData(idx)), off) => {
                    let key = Self::priv_key(*sp, *idx);
                    let comps = i.result.map_or(1, |r| Self::dwords(f.ty(r)) as u32);
                    let need = match consts_pre.get(off) {
                        Some(&o) => match o.checked_div(4).and_then(|w| w.checked_add(comps)) {
                            Some(n) => n,
                            None => {
                                scan_err = Some(Error::Unsupported("entry state offset overflow".into()));
                                return;
                            }
                        },
                        None => 16,
                    };
                    if need > MAX_ENTRY_STATE_SLOT_DWORDS {
                        scan_err = Some(Error::Unsupported(format!(
                            "entry state slot {sp:?} exceeds {MAX_ENTRY_STATE_SLOT_DWORDS} dwords ({need} requested)"
                        )));
                        return;
                    }
                    let e = priv_sizes.entry(key).or_insert(0);
                    *e = (*e).max(need);
                }
                Op::Store(sp @ (Space::Private(idx) | Space::RayPayload(idx) | Space::HitAttribute(idx) | Space::CallableData(idx)), off, v) => {
                    let key = Self::priv_key(*sp, *idx);
                    let comps = Self::dwords(f.ty(*v)) as u32;
                    let need = match consts_pre.get(off) {
                        Some(&o) => match o.checked_div(4).and_then(|w| w.checked_add(comps)) {
                            Some(n) => n,
                            None => {
                                scan_err = Some(Error::Unsupported("entry state offset overflow".into()));
                                return;
                            }
                        },
                        None => 16,
                    };
                    if need > MAX_ENTRY_STATE_SLOT_DWORDS {
                        scan_err = Some(Error::Unsupported(format!(
                            "entry state slot {sp:?} exceeds {MAX_ENTRY_STATE_SLOT_DWORDS} dwords ({need} requested)"
                        )));
                        return;
                    }
                    let e = priv_sizes.entry(key).or_insert(0);
                    *e = (*e).max(need);
                }
                _ => {}
            }
        });
        if let Some(e) = scan_err {
            return Err(e);
        }
        for (i, &bytes) in f.privates.iter().enumerate() {
            let dw = bytes.div_ceil(4).max(1);
            if dw > MAX_ENTRY_STATE_SLOT_DWORDS {
                return Err(Error::Unsupported(format!(
                    "private slot {i} exceeds {MAX_ENTRY_STATE_SLOT_DWORDS} dwords ({dw} requested)"
                )));
            }
            if let Some(sz) = priv_sizes.get_mut(&(0, i as u32)) {
                *sz = (*sz).max(dw);
            }
        }
        let mut keys: Vec<_> = priv_sizes.into_iter().collect();
        keys.sort_by_key(|(k, _)| *k);
        let mut total_dwords = 0u32;
        for &(_, dwords) in &keys {
            let alloc_dw = dwords.max(1);
            if alloc_dw > MAX_ENTRY_STATE_SLOT_DWORDS {
                return Err(Error::Unsupported(format!(
                    "entry state slot exceeds {MAX_ENTRY_STATE_SLOT_DWORDS} dwords ({alloc_dw} requested)"
                )));
            }
            total_dwords = total_dwords
                .checked_add(alloc_dw)
                .ok_or_else(|| Error::Unsupported("total entry state dwords overflow".into()))?;
            if total_dwords > MAX_ENTRY_STATE_TOTAL_DWORDS {
                return Err(Error::Unsupported(format!(
                    "total entry state exceeds {MAX_ENTRY_STATE_TOTAL_DWORDS} dwords ({total_dwords} requested)"
                )));
            }
        }
        for (key, dwords) in keys {
            let alloc_dw = dwords.max(1);
            if key.0 == 0 && alloc_dw > PRIV_VGPR_MAX_DWORDS {
                let base_bytes = self
                    .extra_scratch_dwords
                    .checked_mul(4)
                    .ok_or_else(|| Error::Unsupported("private scratch base offset overflow".into()))?;
                let size_bytes = alloc_dw
                    .checked_mul(4)
                    .ok_or_else(|| Error::Unsupported("private scratch size overflow".into()))?;
                let new_extra = self
                    .extra_scratch_dwords
                    .checked_add(alloc_dw)
                    .ok_or_else(|| Error::Unsupported("private scratch dwords overflow".into()))?;
                self.extra_scratch_dwords = new_extra;
                self.priv_scratch.insert(key, (base_bytes, size_bytes));
                let s_off = O::R(self.vreg(Class::S, 1), 0);
                let v_off = O::R(self.vreg(Class::V, 1), 0);
                let v_zero = O::R(self.vreg(Class::V, 1), 0);
                let top = self.label();
                self.salu("S_MOV_B32", s_off, vec![O::Imm(0)]);
                self.valu("V_MOV_B32", v_off, vec![O::Imm(0)], 0);
                self.valu("V_MOV_B32", v_zero, vec![O::Imm(0)], 0);
                self.mi.push(MI::LoopBegin);
                self.mi.push(MI::Label(top));
                self.mi.push(MI::Scratch {
                    name: "SCRATCH_STORE_B32",
                    vdst: None,
                    vaddr: Some(v_off),
                    data: Some(v_zero),
                    ioff: base_bytes as i32,
                });
                self.valu("V_ADD_NC_U32", v_off, vec![v_off, O::Imm(4)], 0);
                self.salu("S_ADD_CO_U32", s_off, vec![s_off, O::Imm(4)]);
                self.mi.push(MI::Sopc { name: "S_CMP_LT_U32", src: [s_off, O::Imm(size_bytes)] });
                self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: top });
                self.mi.push(MI::LoopEnd);
            } else {
                let mut regs = Vec::with_capacity(alloc_dw as usize);
                for _ in 0..alloc_dw {
                    let vr = self.vreg(Class::V, 1);
                    self.valu("V_MOV_B32", O::R(vr, 0), vec![O::Imm(0)], 0);
                    regs.push(vr);
                }
                self.priv_slots.insert(key, regs);
            }
        }
        self.preallocate_ray_queries(&rq_accels)
    }

    pub fn run(&mut self) -> Result<(), Error> {
        self.load_descriptor_table();
        self.preallocate_entry_state()?;
        if !self.simple_ps_return {
            self.ret = self.vreg(Class::S, 1);
            let r = self.ret;
            self.salu("S_MOV_B32", O::R(r, 0), vec![O::Imm(0)]);
        }
        let f = self.f;
        let is_graphics = matches!(f.stage, Stage::Vertex | Stage::Fragment);
        if !is_graphics {
            let r = self.ret;
            self.emit_lds_zero_init()?;
            self.region(&f.body)?;
            // Mask bookkeeping at the very end is dead: nothing runs after it.
            while let Some(MI::Salu { dst, .. }) = self.mi.last() {
                if *dst == O::Exec || *dst == O::R(r, 0) {
                    self.mi.pop();
                } else {
                    break;
                }
            }
            self.mi.push(MI::Endpgm);
            return Ok(());
        }
        return self.run_graphics();
    }

    /// Fragment inputs, all at entry (in whole-quad mode, before any
    /// control flow): `ds_param_load` per component, then interpolation
    /// at the pixel centre, or the provoking vertex's value for flat ones.
    fn ps_inputs(&mut self) -> Result<(), Error> {
        // Loads and quad shuffles need helper lanes even when the source pixel
        // is uncovered. Restore exact coverage before running the shader body
        // unless the body itself requires whole-quad mode.
        let local_coverage = if !self.needs_wqm {
            if self.simple_ps_return {
                let wqm = if self.ps_wave64 { "S_WQM_B64" } else { "S_WQM_B32" };
                self.salu(wqm, O::Exec, vec![O::Exec]);
                None
            } else {
                let cov = O::R(self.vreg(Class::S, 1), 0);
                self.salu("S_MOV_B32", cov, vec![O::Exec]);
                self.salu("S_WQM_B32", O::Exec, vec![cov]);
                Some(cov)
            }
        } else {
            None
        };
        let f = self.f;
        if f.inputs.len() > 16 {
            return Err(Error::Unsupported(format!(
                "more than 16 fragment inputs ({})",
                f.inputs.len()
            )));
        }
        let mask = O::PS(self.abi.user_base() + self.abi.user_sgprs());
        self.salu("S_MOV_B32", O::PS(M0), vec![mask]);
        if self.gfx10 {
            return self.ps_inputs_gfx10(local_coverage);
        }
        let mut raw = vec![];
        for (i, inp) in f.inputs.iter().enumerate() {
            let n = inp.ty.comps() as u8;
            let r = self.vreg(Class::V, n);
            self.in_regs.push(r);
            let mut ps = vec![];
            for c in 0..n {
                let p = O::R(self.vreg(Class::V, 1), 0);
                self.mi.push(MI::ParamLoad { vdst: p, attr: i as u8, chan: c });
                ps.push(p);
            }
            raw.push(ps);
        }
        let prim_raw = if self.ps_primitive_id {
            let p = O::R(self.vreg(Class::V, 1), 0);
            self.mi.push(MI::ParamLoad { vdst: p, attr: f.inputs.len() as u8, chan: 0 });
            Some(p)
        } else {
            None
        };
        enum PsInterpItem {
            Smooth { d: O, p: O, b: u8, t: O },
            FusedMix { out_idx: usize, comp: u8, p: O, b: u8, t: O },
            Flat { d: O, p: O },
        }
        let mut items = vec![];
        for (i, inp) in f.inputs.iter().enumerate() {
            let r = self.in_regs[i];
            let bary = match inp.interp {
                Interp::Smooth => Some(self.ps_vgpr(crate::ps_input::PERSP_CENTER)),
                Interp::NoPerspective => Some(self.ps_vgpr(crate::ps_input::LINEAR_CENTER)),
                Interp::Flat => None,
            };
            let fused_out = self.fused_ps_export_inputs.get(&i).copied();
            for (c, p) in raw[i].clone().into_iter().enumerate() {
                let d = O::R(r, c as u8);
                match (bary, fused_out) {
                    (Some(b), Some(out_idx)) => {
                        let t = O::R(self.vreg(Class::V, 1), 0);
                        items.push(PsInterpItem::FusedMix {
                            out_idx,
                            comp: c as u8,
                            p,
                            b,
                            t,
                        });
                    }
                    (Some(b), None) => {
                        let t = O::R(self.vreg(Class::V, 1), 0);
                        items.push(PsInterpItem::Smooth { d, p, b, t });
                    }
                    (None, _) => items.push(PsInterpItem::Flat { d, p }),
                }
            }
        }
        let all_smooth = !self.ps_primitive_id
            && items.iter().all(|it| matches!(it, PsInterpItem::Smooth { .. } | PsInterpItem::FusedMix { .. }));
        let pipeline_wait_exp = all_smooth && !items.is_empty() && items.len() <= 7;
        if !pipeline_wait_exp {
            self.mi.push(MI::Sopp { name: "S_WAIT_EXPCNT", imm: 0 });
        }
        // Issue all P10 instructions first to hide P10->P2 latency and group
        // P2 writes together for copy-coalescing.
        let p10_total = items.len();
        for (k, item) in items.iter().enumerate() {
            if let PsInterpItem::Smooth { p, b, t, .. } | PsInterpItem::FusedMix { p, b, t, .. } = item {
                let wait_exp = if pipeline_wait_exp { (p10_total - 1 - k) as u8 } else { 7 };
                self.mi.push(MI::Interp {
                    name: "V_INTERP_P10_F32",
                    vdst: *t,
                    src: [*p, O::PV(*b), *p],
                    wait_exp,
                });
            }
        }
        for item in items {
            match item {
                PsInterpItem::Smooth { d, p, b, t } => {
                    self.mi.push(MI::Interp {
                        name: "V_INTERP_P2_F32",
                        vdst: d,
                        src: [p, O::PV(b + 1), t],
                        wait_exp: 7,
                    });
                }
                PsInterpItem::FusedMix { out_idx, comp, p, b, t } => {
                    let (rg, ba) = if let Some(&pair) = self.fused_fp16_exports.get(&out_idx) {
                        pair
                    } else {
                        let pair = (self.vreg(Class::V, 1), self.vreg(Class::V, 1));
                        self.fused_fp16_exports.insert(out_idx, pair);
                        pair
                    };
                    let dst = if comp < 2 { rg } else { ba };
                    self.mi.push(MI::FmaMixF16Dpp {
                        hi: (comp & 1) != 0,
                        vdst: O::R(dst, 0),
                        p,
                        bary_j: O::PV(b + 1),
                        t,
                        ctrl: 0xAA,
                    });
                }
                // Lane 0 of each quad holds P0: the provoking vertex.
                PsInterpItem::Flat { d, p } => {
                    self.mi.push(MI::MovDpp { vdst: d, src: p, ctrl: 0 });
                }
            }
        }
        if let Some(p) = prim_raw {
            let pr = self.vreg(Class::V, 1);
            self.mi.push(MI::MovDpp { vdst: O::R(pr, 0), src: p, ctrl: 0 });
            self.prim_id_reg = Some(pr);
        }
        if let Some(cov) = local_coverage {
            self.salu("S_MOV_B32", O::Exec, vec![cov]);
        }
        Ok(())
    }

    /// GFX10.3 fragment inputs: `v_interp_p1_f32` / `v_interp_p2_f32`
    /// (VINTRP) read the attribute straight from LDS (`m0` = the primitive
    /// mask) with the barycentric I and J; a flat input is
    /// `v_interp_mov_f32` of P0, the provoking vertex.
    fn ps_inputs_gfx10(&mut self, local_coverage: Option<O>) -> Result<(), Error> {
        if self.ps_primitive_id {
            return unsup("PrimitiveId in a fragment shader on gfx1036");
        }
        let f = self.f;
        for (i, inp) in f.inputs.iter().enumerate() {
            let n = inp.ty.comps() as u8;
            let r = self.vreg(Class::V, n);
            self.in_regs.push(r);
            let bary = match inp.interp {
                Interp::Smooth => Some(self.ps_vgpr(crate::ps_input::PERSP_CENTER)),
                Interp::NoPerspective => Some(self.ps_vgpr(crate::ps_input::LINEAR_CENTER)),
                Interp::Flat => None,
            };
            for c in 0..n {
                let d = O::R(r, c);
                match bary {
                    Some(b) => {
                        self.mi.push(MI::Vintrp { name: "V_INTERP_P1_F32", vdst: d, vsrc: O::PV(b), attr: i as u8, chan: c });
                        self.mi.push(MI::Vintrp { name: "V_INTERP_P2_F32", vdst: d, vsrc: O::PV(b + 1), attr: i as u8, chan: c });
                    }
                    None => {
                        self.mi.push(MI::Vintrp { name: "V_INTERP_MOV_F32", vdst: d, vsrc: O::Imm(VINTRP_P0), attr: i as u8, chan: c });
                    }
                }
            }
        }
        if let Some(cov) = local_coverage {
            self.salu("S_MOV_B32", O::Exec, vec![cov]);
        }
        Ok(())
    }

    /// GFX10.3 vertex varyings: `EXP PARAMn` in location order (no done
    /// bit: that is on the last position export).
    fn param_exports(&mut self) {
        let f = self.f;
        let mut params: Vec<(u32, usize)> = f.outputs.iter().enumerate().filter_map(|(i, o)| match o.kind {
            OutputKind::Location(l) => Some((l, i)),
            _ => None,
        }).collect();
        params.sort();
        for (k, (_, i)) in params.into_iter().enumerate() {
            let r = self.exp_regs[i];
            let src = [Some(O::R(r, 0)), Some(O::R(r, 1)), Some(O::R(r, 2)), Some(O::R(r, 3))];
            let tgt = TGT_PARAM0 + k as u8;
            self.exports.push((tgt, 0xf));
            self.mi.push(MI::Export { tgt, src, done: false, compr: false });
        }
    }

    /// Vertex varyings to the attribute ring (GFX11+ has no parameter
    /// exports): one 16-byte store per parameter at index = the vertex's
    /// thread id in the group, offset by the wave's ring offset (`s5`).
    fn attr_ring_stores(&mut self, lane: O) {
        let f = self.f;
        let mut params: Vec<(u32, usize)> = f.outputs.iter().enumerate().filter_map(|(i, o)| match o.kind {
            OutputKind::Location(l) => Some((l, i)),
            _ => None,
        }).collect();
        if params.is_empty() {
            return;
        }
        params.sort();
        let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
        let (w, so) = (s(self), s(self));
        self.salu("S_BFE_U32", w, vec![O::PS(3), O::Imm(0x40018)]);
        self.salu("S_BFE_U32", so, vec![O::PS(5), O::Imm(0xf0000)]);
        self.salu("S_LSHL_B32", so, vec![so, O::Imm(9)]);
        let vi = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MAD_U32_U24", vi, vec![w, O::Imm(32), lane], 0);
        for (k, (_, i)) in params.into_iter().enumerate() {
            let data = O::R(self.exp_regs[i], 0);
            self.mi.push(MI::BufStore { data, vindex: vi, rsrc: self.abi.user_base(), soff: so, ioff: 16 * k as u32 });
        }
    }

    /// A vertex (NGG) or fragment shader: the stage prologue, the body,
    /// then the exports of every invocation that ran.
    fn run_graphics(&mut self) -> Result<(), Error> {
        let f = self.f;
        for o in &f.outputs {
            // Attribute-ring stores write whole vec4s.
            let n = if f.stage == Stage::Vertex && matches!(o.kind, OutputKind::Location(_)) { 4 } else { o.ty.comps() as u8 };
            let r = self.vreg(Class::V, n);
            self.exp_regs.push(r);
        }
        let l_end = self.label();
        if f.stage == Stage::Fragment {
            if self.has_demote {
                let k = self.vreg(Class::S, 1);
                self.killed = k;
                self.salu("S_MOV_B32", O::R(k, 0), vec![O::Imm(0)]);
            }
            if self.needs_wqm {
                if self.simple_ps_return {
                    let wqm = if self.ps_wave64 { "S_WQM_B64" } else { "S_WQM_B32" };
                    self.salu(wqm, O::Exec, vec![O::Exec]);
                } else {
                    let cov = self.vreg(Class::S, 1);
                    self.coverage = cov;
                    self.salu("S_MOV_B32", O::R(cov, 0), vec![O::Exec]);
                    self.salu("S_WQM_B32", O::Exec, vec![O::R(cov, 0)]);
                }
            }
            if !f.inputs.is_empty() || self.ps_primitive_id {
                self.ps_inputs()?;
            }
        }
        let mut lane_keep = None;
        if f.stage == Stage::Vertex {
            // NGG waves start with only some lanes in EXEC; ACO sets it all
            // for every NEXT_GEN_GEOMETRY shader. merged_wave_info (s3) then
            // says which lanes have a primitive ([15:8]) or a vertex ([7:0]).
            self.salu("S_MOV_B32", O::Exec, vec![O::Imm(u32::MAX)]);
            let lane = self.lane_id();
            lane_keep = Some(lane);
            let s = |me: &mut Self| O::R(me.vreg(Class::S, 1), 0);
            // Wave 0 of the group asks for export space: m0 = prims << 12 |
            // verts, from gs_tg_info (s2). S_BFE sets SCC when non-zero.
            let l_skip = self.label();
            let w = s(self);
            self.salu("S_BFE_U32", w, vec![O::PS(3), O::Imm(0x40018)]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_SCC1", target: l_skip });
            let (v, p) = (s(self), s(self));
            self.salu("S_BFE_U32", v, vec![O::PS(2), O::Imm(0x9000c)]);
            self.salu("S_BFE_U32", p, vec![O::PS(2), O::Imm(0x90016)]);
            self.salu("S_LSHL_B32", p, vec![p, O::Imm(12)]);
            self.salu("S_OR_B32", O::PS(M0), vec![v, p]);
            self.mi.push(MI::Sopp { name: "S_SENDMSG", imm: MSG_GS_ALLOC_REQ });
            self.mi.push(MI::Label(l_skip));
            // Primitive export (vertex-only NGG: the packed primitive in v0).
            let (np, c) = (s(self), s(self));
            self.salu("S_BFE_U32", np, vec![O::PS(3), O::Imm(0x80008)]);
            self.valu("V_CMP_GT_U32", c, vec![np, lane], 0);
            self.salu("S_MOV_B32", O::Exec, vec![c]);
            let l_np = self.label();
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_np });
            self.mi.push(MI::Export { tgt: TGT_PRIM, src: [Some(O::PV(0)), None, None, None], done: true, compr: false });
            if self.abi.gs_prim_export {
                // GFX12 GS_VGPR_COMP_CNT=1 delivers gs_prim_id in v1 for primitive lanes.
                let prim_data = self.vreg(Class::V, 4);
                self.valu("V_MOV_B32", O::R(prim_data, 0), vec![O::PV(1)], 0);
                for comp in 1..4u8 {
                    self.valu("V_MOV_B32", O::R(prim_data, comp), vec![O::Imm(0)], 0);
                }
                let (w, so) = (s(self), s(self));
                self.salu("S_BFE_U32", w, vec![O::PS(3), O::Imm(0x40018)]);
                self.salu("S_BFE_U32", so, vec![O::PS(5), O::Imm(0xf0000)]);
                self.salu("S_LSHL_B32", so, vec![so, O::Imm(9)]);
                let vi = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_MAD_U32_U24", vi, vec![w, O::Imm(32), lane], 0);
                self.mi.push(MI::BufStore {
                    data: O::R(prim_data, 0),
                    vindex: vi,
                    rsrc: self.abi.user_base(),
                    soff: so,
                    ioff: 16 * u32::from(self.abi.vs_params),
                });
            }
            self.mi.push(MI::Label(l_np));
            // The vertex lanes. EXEC back to every lane first: a v_cmp only
            // writes the active lanes of its mask.
            self.salu("S_MOV_B32", O::Exec, vec![O::Imm(u32::MAX)]);
            let (nv, c) = (s(self), s(self));
            self.salu("S_AND_B32", nv, vec![O::PS(3), O::Imm(0xff)]);
            self.valu("V_CMP_GT_U32", c, vec![nv, lane], 0);
            self.salu("S_MOV_B32", O::Exec, vec![c]);
            self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: l_end });
            let attrs = self.abi.vertex_attributes().to_vec();
            if !attrs.is_empty() {
                use crate::vertex_fetch::VertexFormat;
                // Fetch only in live vertex lanes, after the primitive export.
                let bindings = self.abi.vertex_bindings();
                let mut binding_va: HashMap<u32, O> = HashMap::new();
                let mut binding_sz: HashMap<u32, O> = HashMap::new();
                if let Some(saddr) = self.abi.vertex_buffer_sgpr() {
                    let p = self.aligned_user_pair(saddr);
                    binding_va.insert(bindings[0], p);
                } else if let Some(vtbl) = self.abi.vertex_table_sgpr() {
                    let vp = self.aligned_user_pair(vtbl);
                    let entry_bytes = if self.abi.vertex_buffer_sizes { 16 } else { 8 };
                    for (idx, b) in bindings.iter().enumerate() {
                        let va = self.vreg(Class::S, 2);
                        self.mi.push(MI::Smem {
                            name: "S_LOAD_B64",
                            sdst: O::R(va, 0),
                            sbase: vp,
                            soff: None,
                            ioff: (idx * entry_bytes) as i32,
                        });
                        binding_va.insert(*b, O::R(va, 0));
                        if self.abi.vertex_buffer_sizes {
                            let sz = self.vreg(Class::S, 1);
                            self.mi.push(MI::Smem {
                                name: "S_LOAD_B32",
                                sdst: O::R(sz, 0),
                                sbase: vp,
                                soff: None,
                                ioff: (idx * entry_bytes + 8) as i32,
                            });
                            binding_sz.insert(*b, O::R(sz, 0));
                        }
                    }
                }
                let base_sgpr = self.abi.base_vertex_sgpr();
                let mut vtx_idx: Option<O> = None;
                let mut inst_idx_by_div: HashMap<u32, O> = HashMap::new();
                let mut addr_cache: HashMap<(u32, u32, bool, u32), (O, Option<O>)> = HashMap::new();
                // Space::Input indexes the GIR input list, independent of its location order.
                for input in &f.inputs {
                    let Some(attr) = attrs.iter().find(|a| a.location == input.location).copied() else {
                        return unsup(format!("vertex input location {} missing from vertex attributes", input.location));
                    };
                    let Some(fmt) = VertexFormat::from_vk_format(attr.format) else {
                        return unsup(format!("unsupported vertex attribute format {}", attr.format));
                    };
                    let saddr = *binding_va
                        .get(&attr.binding)
                        .ok_or_else(|| Error::Internal(format!("vertex binding {} missing", attr.binding)))?;
                    let div = if attr.per_instance { attr.divisor } else { 1 };
                    let (addr, addr_hi) = if let Some(&cached) = addr_cache.get(&(attr.binding, attr.stride, attr.per_instance, div)) {
                        cached
                    } else {
                        let idx_v = if attr.per_instance {
                            if let Some(&v) = inst_idx_by_div.get(&div) {
                                v
                            } else {
                                let v = O::R(self.vreg(Class::V, 1), 0);
                                match div {
                                    0 => {
                                        self.valu("V_MOV_B32", v, vec![O::PS(base_sgpr + 1)], 0);
                                    }
                                    1 => {
                                        self.valu("V_ADD_NC_U32", v, vec![O::PS(base_sgpr + 1), O::PV(self.vs_instance_vgpr())], 0);
                                    }
                                    d if d.is_power_of_two() => {
                                        let q = O::R(self.vreg(Class::V, 1), 0);
                                        self.valu(
                                            "V_LSHRREV_B32",
                                            q,
                                            vec![O::Imm(d.trailing_zeros()), O::PV(self.vs_instance_vgpr())],
                                            0,
                                        );
                                        self.valu("V_ADD_NC_U32", v, vec![O::PS(base_sgpr + 1), q], 0);
                                    }
                                    d => {
                                        let dv = O::R(self.vreg(Class::V, 1), 0);
                                        let q = O::R(self.vreg(Class::V, 1), 0);
                                        self.valu("V_MOV_B32", dv, vec![O::Imm(d)], 0);
                                        self.idiv(BinOp::UDiv, q, O::PV(self.vs_instance_vgpr()), dv);
                                        self.valu("V_ADD_NC_U32", v, vec![O::PS(base_sgpr + 1), q], 0);
                                    }
                                }
                                inst_idx_by_div.insert(div, v);
                                v
                            }
                        } else if let Some(v) = vtx_idx {
                            v
                        } else {
                            let v = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_ADD_NC_U32", v, vec![O::PS(base_sgpr), O::PV(self.vs_vertex_vgpr())], 0);
                            vtx_idx = Some(v);
                            v
                        };
                        let a = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_MUL_LO_U32", a, vec![idx_v, O::Imm(attr.stride)], 0);
                        let hi = if self.abi.vertex_buffer_sizes {
                            let h = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_MUL_HI_U32", h, vec![idx_v, O::Imm(attr.stride)], 0);
                            Some(h)
                        } else {
                            None
                        };
                        addr_cache.insert((attr.binding, attr.stride, attr.per_instance, div), (a, hi));
                        (a, hi)
                    };
                    let out_comps = input.ty.comps() as u8;
                    let fmt_comps = fmt.components();
                    let dest = self.vreg(Class::V, out_comps);
                    let (vaddr, ioff, saved_exec) = if let (Some(&vb_sz), Some(hi)) =
                        (binding_sz.get(&attr.binding), addr_hi)
                    {
                        let (off, m_add1) = if attr.offset == 0 {
                            (addr, None)
                        } else {
                            let o = O::R(self.vreg(Class::V, 1), 0);
                            self.valu("V_ADD_NC_U32", o, vec![addr, O::Imm(attr.offset)], 0);
                            let m1 = O::R(self.vreg(Class::S, 1), 0);
                            self.valu("V_CMP_GE_U32", m1, vec![o, addr], 0);
                            (o, Some(m1))
                        };
                        let end = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_ADD_NC_U32", end, vec![off, O::Imm(fmt.byte_size())], 0);
                        let m_add2 = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_CMP_LT_U32", m_add2, vec![off, end], 0);
                        let m_mul = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_CMP_EQ_U32", m_mul, vec![hi, O::Imm(0)], 0);
                        let m_sz = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_CMP_GE_U32", m_sz, vec![vb_sz, end], 0);
                        let m_a = O::R(self.vreg(Class::S, 1), 0);
                        self.salu("S_AND_B32", m_a, vec![m_mul, m_add2]);
                        let m_b = if let Some(m1) = m_add1 {
                            let t = O::R(self.vreg(Class::S, 1), 0);
                            self.salu("S_AND_B32", t, vec![m_a, m1]);
                            t
                        } else {
                            m_a
                        };
                        let mask = O::R(self.vreg(Class::S, 1), 0);
                        self.salu("S_AND_B32", mask, vec![m_b, m_sz]);
                        for c in 0..out_comps.min(fmt_comps) {
                            self.valu("V_MOV_B32", O::R(dest, c), vec![O::Imm(0)], 0);
                        }
                        let saved = O::R(self.vreg(Class::S, 1), 0);
                        self.salu("S_AND_SAVEEXEC_B32", saved, vec![mask]);
                        (off, 0i32, Some(saved))
                    } else if attr.offset < (1 << 23) - 4 {
                        (addr, attr.offset as i32, None)
                    } else {
                        let a = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_ADD_NC_U32", a, vec![addr, O::Imm(attr.offset)], 0);
                        (a, 0, None)
                    };
                    match fmt {
                        VertexFormat::R32Sfloat
                        | VertexFormat::R32G32Sfloat
                        | VertexFormat::R32G32B32Sfloat
                        | VertexFormat::R32G32B32A32Sfloat
                        | VertexFormat::R32Sint
                        | VertexFormat::R32Uint
                        | VertexFormat::R32G32Sint
                        | VertexFormat::R32G32Uint
                        | VertexFormat::R32G32B32Sint
                        | VertexFormat::R32G32B32Uint
                        | VertexFormat::R32G32B32A32Sint
                        | VertexFormat::R32G32B32A32Uint => {
                            let (name, load_w) = match fmt {
                                VertexFormat::R32Sfloat
                                | VertexFormat::R32Sint
                                | VertexFormat::R32Uint => ("GLOBAL_LOAD_B32", 1),
                                VertexFormat::R32G32Sfloat
                                | VertexFormat::R32G32Sint
                                | VertexFormat::R32G32Uint => ("GLOBAL_LOAD_B64", 2),
                                VertexFormat::R32G32B32Sfloat
                                | VertexFormat::R32G32B32Sint
                                | VertexFormat::R32G32B32Uint => ("GLOBAL_LOAD_B96", 3),
                                VertexFormat::R32G32B32A32Sfloat
                                | VertexFormat::R32G32B32A32Sint
                                | VertexFormat::R32G32B32A32Uint => ("GLOBAL_LOAD_B128", 4),
                                _ => unreachable!(),
                            };
                            if out_comps == load_w {
                                self.mi.push(MI::Global {
                                    name,
                                    vdst: Some(O::R(dest, 0)),
                                    vaddr,
                                    saddr,
                                    data: None,
                                    ioff,
                                    th: 0,
                                    scope: 0,
                                });
                            } else {
                                let raw = self.vreg(Class::V, load_w);
                                self.mi.push(MI::Global {
                                    name,
                                    vdst: Some(O::R(raw, 0)),
                                    vaddr,
                                    saddr,
                                    data: None,
                                    ioff,
                                    th: 0,
                                    scope: 0,
                                });
                                for c in 0..out_comps.min(load_w) {
                                    self.valu("V_MOV_B32", O::R(dest, c), vec![O::R(raw, c)], 0);
                                }
                            }
                        }
                        VertexFormat::A2b10g10r10Unorm => {
                            let packed = O::R(self.vreg(Class::V, 1), 0);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_B32",
                                vdst: Some(packed),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let specs = [
                                (0u32, 10u32, (1.0f32 / 1023.0f32).to_bits()),
                                (10, 10, (1.0f32 / 1023.0f32).to_bits()),
                                (20, 10, (1.0f32 / 1023.0f32).to_bits()),
                                (30, 2, (1.0f32 / 3.0f32).to_bits()),
                            ];
                            for (c, (off, width, scale)) in specs.into_iter().take(out_comps.min(4) as usize).enumerate() {
                                let fld = O::R(self.vreg(Class::V, 1), 0);
                                self.valu("V_BFE_U32", fld, vec![packed, O::Imm(off), O::Imm(width)], 0);
                                self.valu("V_CVT_F32_U32", O::R(dest, c as u8), vec![fld], 0);
                                self.valu("V_MUL_F32", O::R(dest, c as u8), vec![O::R(dest, c as u8), O::Imm(scale)], 0);
                            }
                        }
                        VertexFormat::R8Unorm
                        | VertexFormat::R8Snorm
                        | VertexFormat::R8Uint
                        | VertexFormat::R8Sint => {
                            let packed = O::R(self.vreg(Class::V, 1), 0);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_U8",
                                vdst: Some(packed),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let kind = VertexCompKind::from_format(fmt);
                            self.decode_vertex_comp(O::R(dest, 0), packed, 0, 8, kind, true);
                        }
                        VertexFormat::R8G8Unorm
                        | VertexFormat::R8G8Snorm
                        | VertexFormat::R8G8Uint
                        | VertexFormat::R8G8Sint => {
                            let packed = O::R(self.vreg(Class::V, 1), 0);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_U16",
                                vdst: Some(packed),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let kind = VertexCompKind::from_format(fmt);
                            for c in 0..out_comps.min(2) {
                                self.decode_vertex_comp(
                                    O::R(dest, c),
                                    packed,
                                    u32::from(c) * 8,
                                    8,
                                    kind,
                                    false,
                                );
                            }
                        }
                        VertexFormat::R8G8B8A8Unorm
                        | VertexFormat::R8G8B8A8Snorm
                        | VertexFormat::R8G8B8A8Uint
                        | VertexFormat::R8G8B8A8Sint
                        | VertexFormat::B8G8R8A8Unorm => {
                            let packed = O::R(self.vreg(Class::V, 1), 0);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_B32",
                                vdst: Some(packed),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let kind = VertexCompKind::from_format(fmt);
                            let bgra = fmt == VertexFormat::B8G8R8A8Unorm;
                            for c in 0..out_comps.min(4) {
                                let byte_idx = if bgra { [2u32, 1, 0, 3][c as usize] } else { u32::from(c) };
                                self.decode_vertex_comp(
                                    O::R(dest, c),
                                    packed,
                                    byte_idx * 8,
                                    8,
                                    kind,
                                    false,
                                );
                            }
                        }
                        VertexFormat::R16Unorm
                        | VertexFormat::R16Snorm
                        | VertexFormat::R16Uint
                        | VertexFormat::R16Sint
                        | VertexFormat::R16Sfloat => {
                            let packed = O::R(self.vreg(Class::V, 1), 0);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_U16",
                                vdst: Some(packed),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let kind = VertexCompKind::from_format(fmt);
                            self.decode_vertex_comp(O::R(dest, 0), packed, 0, 16, kind, true);
                        }
                        VertexFormat::R16G16Unorm
                        | VertexFormat::R16G16Snorm
                        | VertexFormat::R16G16Uint
                        | VertexFormat::R16G16Sint
                        | VertexFormat::R16G16Sfloat => {
                            let packed = O::R(self.vreg(Class::V, 1), 0);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_B32",
                                vdst: Some(packed),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let kind = VertexCompKind::from_format(fmt);
                            for c in 0..out_comps.min(2) {
                                self.decode_vertex_comp(
                                    O::R(dest, c),
                                    packed,
                                    u32::from(c) * 16,
                                    16,
                                    kind,
                                    false,
                                );
                            }
                        }
                        VertexFormat::R16G16B16Unorm
                        | VertexFormat::R16G16B16Snorm
                        | VertexFormat::R16G16B16Uint
                        | VertexFormat::R16G16B16Sint
                        | VertexFormat::R16G16B16Sfloat => {
                            let lo = O::R(self.vreg(Class::V, 1), 0);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_B32",
                                vdst: Some(lo),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let hi = O::R(self.vreg(Class::V, 1), 0);
                            if out_comps >= 3 {
                                self.mi.push(MI::Global {
                                    name: "GLOBAL_LOAD_U16",
                                    vdst: Some(hi),
                                    vaddr,
                                    saddr,
                                    data: None,
                                    ioff: ioff + 4,
                                    th: 0,
                                    scope: 0,
                                });
                            }
                            let kind = VertexCompKind::from_format(fmt);
                            for c in 0..out_comps.min(3) {
                                let (word, off, zero_ext) = if c < 2 {
                                    (lo, u32::from(c) * 16, false)
                                } else {
                                    (hi, 0, true)
                                };
                                self.decode_vertex_comp(O::R(dest, c), word, off, 16, kind, zero_ext);
                            }
                        }
                        VertexFormat::R16G16B16A16Unorm
                        | VertexFormat::R16G16B16A16Snorm
                        | VertexFormat::R16G16B16A16Uint
                        | VertexFormat::R16G16B16A16Sint
                        | VertexFormat::R16G16B16A16Sfloat => {
                            let packed = self.vreg(Class::V, 2);
                            self.mi.push(MI::Global {
                                name: "GLOBAL_LOAD_B64",
                                vdst: Some(O::R(packed, 0)),
                                vaddr,
                                saddr,
                                data: None,
                                ioff,
                                th: 0,
                                scope: 0,
                            });
                            let kind = VertexCompKind::from_format(fmt);
                            for c in 0..out_comps.min(4) {
                                self.decode_vertex_comp(
                                    O::R(dest, c),
                                    O::R(packed, c / 2),
                                    u32::from(c % 2) * 16,
                                    16,
                                    kind,
                                    false,
                                );
                            }
                        }
                    }
                    if let Some(saved) = saved_exec {
                        self.salu("S_MOV_B32", O::Exec, vec![saved]);
                    }
                    for c in fmt_comps..out_comps {
                        let def_bits = if c == 3 {
                            if fmt.is_integer() { 1 } else { 1.0f32.to_bits() }
                        } else {
                            0
                        };
                        self.valu("V_MOV_B32", O::R(dest, c), vec![O::Imm(def_bits)], 0);
                    }
                    self.in_regs.push(dest);
                }
            }
        }
        self.exec_live = true;
        self.region(&f.body)?;
        if !self.simple_ps_return {
            let r = self.ret;
            self.salu("S_OR_B32", O::Exec, vec![O::Exec, O::R(r, 0)]);
            if f.stage == Stage::Fragment {
                if self.needs_wqm {
                    let cov = self.coverage;
                    self.salu("S_AND_B32", O::Exec, vec![O::Exec, O::R(cov, 0)]);
                }
                if self.has_demote {
                    let kil = self.killed;
                    self.salu("S_AND_NOT1_B32", O::Exec, vec![O::Exec, O::R(kil, 0)]);
                }
            }
        }
        // Exports: MRTZ (depth/sample_mask) first, then colours / position; the last is `done`.
        let mut ex: Vec<(u8, [Option<O>; 4], bool)> = vec![];
        if f.stage == Stage::Fragment {
            let depth_idx = f.outputs.iter().position(|o| matches!(o.kind, OutputKind::FragDepth));
            let mask_idx = f.outputs.iter().position(|o| matches!(o.kind, OutputKind::SampleMask));
            if depth_idx.is_some() || mask_idx.is_some() {
                let mut src = [None; 4];
                if let Some(di) = depth_idx {
                    src[0] = Some(O::R(self.exp_regs[di], 0));
                }
                if let Some(mi) = mask_idx {
                    src[2] = Some(O::R(self.exp_regs[mi], 0));
                }
                ex.push((TGT_MRTZ, src, false));
            }
        }
        for (i, o) in f.outputs.iter().enumerate() {
            let tgt = match (f.stage, o.kind) {
                (Stage::Vertex, OutputKind::Position) => TGT_POS0,
                (Stage::Vertex, OutputKind::Location(_)) => continue,
                (Stage::Fragment, OutputKind::Location(n)) if n < 8 => {
                    let Some(phys) = phys_export_slot(self.mrt_remap, n) else {
                        continue;
                    };
                    phys
                }
                (Stage::Fragment, OutputKind::FragDepth | OutputKind::SampleMask) => continue,
                (st, k) => return unsup(format!("{k:?} output in a {st:?} shader")),
            };
            let mut src = [None; 4];
            let compr = f.stage == Stage::Fragment
                && (self.fused_fp16_exports.contains_key(&i)
                    || matches!(o.kind, OutputKind::Location(n) if phys_export_slot(self.mrt_remap, n).is_some_and(|p| (self.fp16_export_mask & (1u8 << p)) != 0)));
            if let Some(&(rg, ba)) = self.fused_fp16_exports.get(&i) {
                src[0] = Some(O::R(rg, 0));
                src[1] = Some(O::R(ba, 0));
            } else if f.stage == Stage::Fragment
                && matches!(o.kind, OutputKind::Location(n) if phys_export_slot(self.mrt_remap, n).is_some_and(|p| (self.fp16_export_mask & (1u8 << p)) != 0))
            {
                if o.ty == Ty::V(Scalar::I32, 2) {
                    src[0] = Some(O::R(self.exp_regs[i], 0));
                    src[1] = Some(O::R(self.exp_regs[i], 1));
                } else {
                    if o.ty.scalar() != atrium_gir::Scalar::F32 {
                        return unsup(format!("fp16 export requires f32 output, got {:?}", o.ty));
                    }
                    let comps = o.ty.comps();
                    let r = O::R(self.exp_regs[i], 0);
                    let g = if comps > 1 { O::R(self.exp_regs[i], 1) } else { O::Imm(0) };
                    let b = if comps > 2 { O::R(self.exp_regs[i], 2) } else { O::Imm(0) };
                    let a = if comps > 3 { O::R(self.exp_regs[i], 3) } else { O::Imm(1.0f32.to_bits()) };
                    let rg = self.vreg(Class::V, 1);
                    let ba = self.vreg(Class::V, 1);
                    self.valu("V_CVT_PK_RTZ_F16_F32", O::R(rg, 0), vec![r, g], 0);
                    self.valu("V_CVT_PK_RTZ_F16_F32", O::R(ba, 0), vec![b, a], 0);
                    src[0] = Some(O::R(rg, 0));
                    src[1] = Some(O::R(ba, 0));
                }
            } else {
                for c in 0..o.ty.comps() {
                    src[c] = Some(O::R(self.exp_regs[i], c as u8));
                }
            }
            ex.push((tgt, src, compr));
        }
        if ex.is_empty() && f.stage == Stage::Fragment {
            // A pixel shader always exports; nothing enabled. Its valid mask
            // (EXEC) carries a discard, on GFX10.3 through NULL, as radv's.
            ex.push((if self.gfx10 { TGT_NULL } else { 0 }, [None; 4], false));
        }
        if f.stage == Stage::Vertex && !ex.iter().any(|e| e.0 == TGT_POS0) {
            return Err(Error::Internal("vertex shader without a position output".into()));
        }
        let n = ex.len();
        for (k, (tgt, src, compr)) in ex.into_iter().enumerate() {
            let mask = src.iter().enumerate().filter(|(_, x)| x.is_some()).fold(0u8, |m, (c, _)| m | 1 << c);
            self.exports.push((tgt, mask));
            self.mi.push(MI::Export { tgt, src, done: k + 1 == n, compr });
        }
        if let (Stage::Vertex, Some(lane)) = (f.stage, lane_keep) {
            if self.gfx10 {
                self.param_exports();
            } else {
                self.attr_ring_stores(lane);
            }
        }
        self.mi.push(MI::Label(l_end));
        self.mi.push(MI::Endpgm);
        Ok(())
    }

    fn mask_sub32(&mut self, dst: O, ty: Ty) {
        let mask = match ty {
            Ty::I8 => 0xffu32,
            Ty::I16 => 0xffffu32,
            _ => return,
        };
        self.valu("V_AND_B32", dst, vec![dst, O::Imm(mask)], 0);
    }

    fn decode_vertex_comp(
        &mut self,
        dst: O,
        word: O,
        bit_off: u32,
        width: u32,
        kind: VertexCompKind,
        already_zero_ext: bool,
    ) {
        match kind {
            VertexCompKind::Uint => {
                if already_zero_ext && bit_off == 0 {
                    self.valu("V_MOV_B32", dst, vec![word], 0);
                } else {
                    self.valu("V_BFE_U32", dst, vec![word, O::Imm(bit_off), O::Imm(width)], 0);
                }
            }
            VertexCompKind::Sint => {
                self.valu("V_BFE_I32", dst, vec![word, O::Imm(bit_off), O::Imm(width)], 0);
            }
            VertexCompKind::Unorm => {
                let u = if already_zero_ext && bit_off == 0 {
                    word
                } else {
                    let t = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_BFE_U32", t, vec![word, O::Imm(bit_off), O::Imm(width)], 0);
                    t
                };
                self.valu("V_CVT_F32_U32", dst, vec![u], 0);
                let scale = if width == 8 { 1.0f32 / 255.0 } else { 1.0f32 / 65535.0 };
                self.valu("V_MUL_F32", dst, vec![O::Imm(scale.to_bits()), dst], 0);
            }
            VertexCompKind::Snorm => {
                let s = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_BFE_I32", s, vec![word, O::Imm(bit_off), O::Imm(width)], 0);
                self.valu("V_CVT_F32_I32", dst, vec![s], 0);
                let scale = if width == 8 { 1.0f32 / 127.0 } else { 1.0f32 / 32767.0 };
                self.valu("V_MUL_F32", dst, vec![O::Imm(scale.to_bits()), dst], 0);
                self.valu("V_MAX_NUM_F32", dst, vec![O::Imm((-1.0f32).to_bits()), dst], 0);
            }
            VertexCompKind::Sfloat => {
                let h = if bit_off == 0 {
                    word
                } else {
                    let t = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_LSHRREV_B32", t, vec![O::Imm(bit_off), word], 0);
                    t
                };
                self.mi.push(MI::Valu {
                    name: "V_CVT_F32_F16",
                    dst,
                    sdst: None,
                    src: vec![h],
                    neg: 0,
                });
            }
        }
    }

    fn sext_sub32(&mut self, v: O, ty: Ty) -> O {
        let width = match ty {
            Ty::I8 => 8u32,
            Ty::I16 => 16,
            _ => return v,
        };
        let t = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_BFE_I32", t, vec![v, O::Imm(0), O::Imm(width)], 0);
        t
    }

    fn shift_amt(&mut self, v: O, ty: Ty) -> O {
        let mask = match ty {
            Ty::I8 => 7u32,
            Ty::I16 => 15,
            _ => return v,
        };
        let t = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_AND_B32", t, vec![v, O::Imm(mask)], 0);
        t
    }

    fn ds_address_plus(&mut self, addr: O, base_off: u16, delta: u32) -> (O, u16) {
        if delta == 0 {
            return (addr, base_off);
        }
        if let Some(sum) = crate::asm::checked_ds_offset(base_off, delta) {
            return (addr, sum);
        }
        let t = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_ADD_NC_U32", t, vec![addr, O::Imm(delta)], 0);
        (t, base_off)
    }

    fn global_address_plus(&mut self, vaddr: O, base_ioff: i32, delta: i32) -> (O, i32) {
        if delta == 0 {
            return (vaddr, base_ioff);
        }
        if let Some(sum) = base_ioff.checked_add(delta) {
            if self.global_ioff_fits(sum) {
                return (vaddr, sum);
            }
        }
        let t = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_ADD_NC_U32", t, vec![vaddr, O::Imm(delta as u32)], 0);
        (t, base_ioff)
    }

    /// Lower an `Op::Bitcast` whose component counts or element widths differ
    /// (for example `i32 <-> vec4<i8>`, `i32 <-> vec2<i16>`, `i64 <-> vec4<i16>`).
    fn emit_bitcast_repack(
        &mut self,
        src: ValueId,
        dst: ValueId,
        src_ty: Ty,
        dst_ty: Ty,
    ) -> Result<(), Error> {
        let sb = src_ty.scalar().bytes() as usize;
        let db = dst_ty.scalar().bytes() as usize;
        if sb * src_ty.comps() != db * dst_ty.comps()
            || src_ty.scalar() == Scalar::Bool
            || dst_ty.scalar() == Scalar::Bool
        {
            return unsup(format!("bitcast {src_ty} -> {dst_ty}"));
        }
        let sbits = (sb * 8) as u32;
        let dbits = (db * 8) as u32;
        let src_dw = Self::dwords(src_ty) as usize;
        let mut sregs = Vec::with_capacity(src_dw);
        if sb == 8 {
            for c in 0..src_ty.comps() {
                sregs.push(self.src(src, (2 * c) as u8)?);
                sregs.push(self.src(src, (2 * c + 1) as u8)?);
            }
        } else {
            for c in 0..src_ty.comps() {
                sregs.push(self.src(src, c as u8)?);
            }
        }
        let packed_dwords = (sb * src_ty.comps()).div_ceil(4);
        let mut dwords = Vec::with_capacity(packed_dwords);
        if sb == 8 {
            dwords.extend(sregs.iter().copied());
        } else if sb == 4 {
            dwords.extend(sregs.iter().copied());
        } else {
            let per_dw = 4 / sb;
            for dw in 0..packed_dwords {
                let mut acc = O::R(self.vreg(Class::V, 1), 0);
                let first = dw * per_dw;
                let end = ((dw + 1) * per_dw).min(sregs.len());
                self.valu("V_AND_B32", acc, vec![sregs[first], O::Imm((1u32 << sbits) - 1)], 0);
                for (lane, &s) in sregs[first + 1..end].iter().enumerate() {
                    let sh = ((lane + 1) * sbits as usize) as u32;
                    let masked = O::R(self.vreg(Class::V, 1), 0);
                    let shifted = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_AND_B32", masked, vec![s, O::Imm((1u32 << sbits) - 1)], 0);
                    self.valu("V_LSHLREV_B32", shifted, vec![O::Imm(sh), masked], 0);
                    let next = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_OR_B32", next, vec![acc, shifted], 0);
                    acc = next;
                }
                dwords.push(acc);
            }
        }
        let d = self.def_v(dst);
        if db == 8 {
            for c in 0..dst_ty.comps() {
                self.valu("V_MOV_B32", O::R(d, (2 * c) as u8), vec![dwords[2 * c]], 0);
                self.valu("V_MOV_B32", O::R(d, (2 * c + 1) as u8), vec![dwords[2 * c + 1]], 0);
            }
        } else if db == 4 {
            for c in 0..dst_ty.comps() {
                self.valu("V_MOV_B32", O::R(d, c as u8), vec![dwords[c]], 0);
            }
        } else {
            let per_dw = 4 / db;
            for c in 0..dst_ty.comps() {
                let dw = dwords[c / per_dw];
                let bit_off = ((c % per_dw) * dbits as usize) as u32;
                self.valu("V_BFE_U32", O::R(d, c as u8), vec![dw, O::Imm(bit_off), O::Imm(dbits)], 0);
            }
        }
        Ok(())
    }

    /// Lower `Op::IntDot` (`Op{S,U,SU}Dot[AccSat]`) to verified RDNA4 ALU ops.
    fn emit_int_dot(
        &mut self,
        dst: ValueId,
        kind: IntDotKind,
        a: ValueId,
        b: ValueId,
        acc: Option<ValueId>,
        packed: bool,
    ) -> Result<(), Error> {
        let a_ty = self.ty(a);
        let out_ty = self.ty(dst);
        let a_signed = kind != IntDotKind::Unsigned;
        let b_signed = kind == IntDotKind::Signed;
        let (elem_bits, lanes) = if packed {
            (8usize, 4usize)
        } else {
            (a_ty.scalar().bytes() as usize * 8, a_ty.comps())
        };
        let out_bits = out_ty.scalar().bytes() as usize * 8;
        let d = self.def_v(dst);

        if elem_bits == 8 {
            // Fast exact 32-bit accumulation: max sum is in [-130560, 260100], fitting in i24/u24 inputs -> i32/u32 exact.
            let mul_op = if kind == IntDotKind::Unsigned { "V_MUL_U32_U24" } else { "V_MUL_I32_I24" };
            let mad_op = if kind == IntDotKind::Unsigned { "V_MAD_U32_U24" } else { "V_MAD_I32_I24" };
            let mut sum = O::R(self.vreg(Class::V, 1), 0);
            for k in 0..lanes {
                let ax = if packed {
                    let pa = self.src(a, 0)?;
                    let t = O::R(self.vreg(Class::V, 1), 0);
                    let bfe = if a_signed { "V_BFE_I32" } else { "V_BFE_U32" };
                    self.valu(bfe, t, vec![pa, O::Imm((k * 8) as u32), O::Imm(8)], 0);
                    t
                } else {
                    let va = self.src(a, k as u8)?;
                    if a_signed { self.sext_sub32(va, Ty::I8) } else { va }
                };
                let bx = if packed {
                    let pb = self.src(b, 0)?;
                    let t = O::R(self.vreg(Class::V, 1), 0);
                    let bfe = if b_signed { "V_BFE_I32" } else { "V_BFE_U32" };
                    self.valu(bfe, t, vec![pb, O::Imm((k * 8) as u32), O::Imm(8)], 0);
                    t
                } else {
                    let vb = self.src(b, k as u8)?;
                    if b_signed { self.sext_sub32(vb, Ty::I8) } else { vb }
                };
                if k == 0 {
                    self.valu(mul_op, sum, vec![ax, bx], 0);
                } else {
                    let next = O::R(self.vreg(Class::V, 1), 0);
                    self.valu(mad_op, next, vec![ax, bx, sum], 0);
                    sum = next;
                }
            }
            if let Some(acc_v) = acc {
                if out_bits == 64 {
                    let dot_lo = sum;
                    let dot_hi = O::R(self.vreg(Class::V, 1), 0);
                    if a_signed {
                        self.valu("V_ASHRREV_I32", dot_hi, vec![O::Imm(31), dot_lo], 0);
                    } else {
                        self.valu("V_MOV_B32", dot_hi, vec![O::Imm(0)], 0);
                    }
                    let (acc_lo, acc_hi) = (self.src(acc_v, 0)?, self.src(acc_v, 1)?);
                    let sum_lo = O::R(self.vreg(Class::V, 1), 0);
                    let sum_hi = O::R(self.vreg(Class::V, 1), 0);
                    let c0 = O::R(self.vreg(Class::S, 1), 0);
                    let c1 = O::R(self.vreg(Class::S, 1), 0);
                    self.valu_sdst("V_ADD_CO_U32", sum_lo, Some(c0), vec![dot_lo, acc_lo], 0);
                    self.valu_sdst("V_ADD_CO_CI_U32", sum_hi, Some(c1), vec![dot_hi, acc_hi, c0], 0);
                    if !a_signed {
                        self.valu("V_CNDMASK_B32", O::R(d, 0), vec![sum_lo, O::Imm(u32::MAX), c1], 0);
                        self.valu("V_CNDMASK_B32", O::R(d, 1), vec![sum_hi, O::Imm(u32::MAX), c1], 0);
                    } else {
                        let t0 = O::R(self.vreg(Class::V, 1), 0);
                        let t1 = O::R(self.vreg(Class::V, 1), 0);
                        let ov = O::R(self.vreg(Class::V, 1), 0);
                        let cc = O::R(self.vreg(Class::S, 1), 0);
                        self.valu("V_XOR_B32", t0, vec![dot_hi, sum_hi], 0);
                        self.valu("V_XOR_B32", t1, vec![acc_hi, sum_hi], 0);
                        self.valu("V_AND_B32", ov, vec![t0, t1], 0);
                        self.valu("V_CMP_LT_I32", cc, vec![ov, O::Imm(0)], 0);
                        let sgn = O::R(self.vreg(Class::V, 1), 0);
                        let sat_lo = O::R(self.vreg(Class::V, 1), 0);
                        let sat_hi = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_ASHRREV_I32", sgn, vec![O::Imm(31), acc_hi], 0);
                        self.valu("V_XOR_B32", sat_lo, vec![sgn, O::Imm(0xffff_ffff)], 0);
                        self.valu("V_XOR_B32", sat_hi, vec![sgn, O::Imm(0x7fff_ffff)], 0);
                        self.valu("V_CNDMASK_B32", O::R(d, 0), vec![sum_lo, sat_lo, cc], 0);
                        self.valu("V_CNDMASK_B32", O::R(d, 1), vec![sum_hi, sat_hi, cc], 0);
                    }
                    return Ok(());
                }
                let acc0 = self.src(acc_v, 0)?;
                if out_bits < 32 {
                    if !a_signed {
                        let tot = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_ADD_NC_U32", tot, vec![sum, acc0], 0);
                        let max_u = if out_bits == 8 { 0xffu32 } else { 0xffffu32 };
                        self.valu("V_MIN_U32", O::R(d, 0), vec![tot, O::Imm(max_u)], 0);
                    } else {
                        let acc_se = self.sext_sub32(acc0, out_ty);
                        let tot = O::R(self.vreg(Class::V, 1), 0);
                        self.valu("V_ADD_NC_U32", tot, vec![sum, acc_se], 0);
                        let (min_i, max_i) = if out_bits == 8 {
                            (-128i32 as u32, 127u32)
                        } else {
                            (-32768i32 as u32, 32767u32)
                        };
                        self.valu("V_MAX_I32", tot, vec![tot, O::Imm(min_i)], 0);
                        self.valu("V_MIN_I32", O::R(d, 0), vec![tot, O::Imm(max_i)], 0);
                        self.mask_sub32(O::R(d, 0), out_ty);
                    }
                    return Ok(());
                }
                if !a_signed {
                    let s = O::R(self.vreg(Class::V, 1), 0);
                    let carry = O::R(self.vreg(Class::S, 1), 0);
                    self.valu_sdst("V_ADD_CO_U32", s, Some(carry), vec![sum, acc0], 0);
                    self.valu("V_CNDMASK_B32", O::R(d, 0), vec![s, O::Imm(u32::MAX), carry], 0);
                } else {
                    let s = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_ADD_NC_U32", s, vec![sum, acc0], 0);
                    let t0 = O::R(self.vreg(Class::V, 1), 0);
                    let t1 = O::R(self.vreg(Class::V, 1), 0);
                    let ov = O::R(self.vreg(Class::V, 1), 0);
                    let cc = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_XOR_B32", t0, vec![sum, s], 0);
                    self.valu("V_XOR_B32", t1, vec![acc0, s], 0);
                    self.valu("V_AND_B32", ov, vec![t0, t1], 0);
                    self.valu("V_CMP_LT_I32", cc, vec![ov, O::Imm(0)], 0);
                    let sgn = O::R(self.vreg(Class::V, 1), 0);
                    let sat = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_ASHRREV_I32", sgn, vec![O::Imm(31), acc0], 0);
                    self.valu("V_XOR_B32", sat, vec![sgn, O::Imm(0x7fff_ffff)], 0);
                    self.valu("V_CNDMASK_B32", O::R(d, 0), vec![s, sat, cc], 0);
                }
                return Ok(());
            }
            if out_bits == 64 {
                self.valu("V_MOV_B32", O::R(d, 0), vec![sum], 0);
                if a_signed {
                    self.valu("V_ASHRREV_I32", O::R(d, 1), vec![O::Imm(31), sum], 0);
                } else {
                    self.valu("V_MOV_B32", O::R(d, 1), vec![O::Imm(0)], 0);
                }
            } else {
                self.valu("V_MOV_B32", O::R(d, 0), vec![sum], 0);
                self.mask_sub32(O::R(d, 0), out_ty);
            }
            return Ok(());
        }

        // General 96-bit exact accumulation for 16-bit and 32-bit vector inputs.
        let elem_ty = a_ty.scalar();
        let sub_ty = match elem_ty {
            Scalar::I8 => Some(Ty::I8),
            Scalar::I16 => Some(Ty::I16),
            _ => None,
        };
        let mut acc_lo = O::R(self.vreg(Class::V, 1), 0);
        let mut acc_hi = O::R(self.vreg(Class::V, 1), 0);
        let mut acc_ex = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MOV_B32", acc_lo, vec![O::Imm(0)], 0);
        self.valu("V_MOV_B32", acc_hi, vec![O::Imm(0)], 0);
        self.valu("V_MOV_B32", acc_ex, vec![O::Imm(0)], 0);

        for k in 0..lanes {
            let va = self.src(a, k as u8)?;
            let vb = self.src(b, k as u8)?;
            let ax = match (a_signed, sub_ty) {
                (true, Some(t)) => self.sext_sub32(va, t),
                _ => va,
            };
            let bx = match (b_signed, sub_ty) {
                (true, Some(t)) => self.sext_sub32(vb, t),
                _ => vb,
            };
            let p_lo = O::R(self.vreg(Class::V, 1), 0);
            let p_hi = O::R(self.vreg(Class::V, 1), 0);
            let p_ex = O::R(self.vreg(Class::V, 1), 0);
            self.valu("V_MUL_LO_U32", p_lo, vec![ax, bx], 0);
            match kind {
                IntDotKind::Unsigned => {
                    self.valu("V_MUL_HI_U32", p_hi, vec![ax, bx], 0);
                    self.valu("V_MOV_B32", p_ex, vec![O::Imm(0)], 0);
                }
                IntDotKind::Signed => {
                    self.valu("V_MUL_HI_I32", p_hi, vec![ax, bx], 0);
                    self.valu("V_ASHRREV_I32", p_ex, vec![O::Imm(31), p_hi], 0);
                }
                IntDotKind::SignedUnsigned => {
                    // i32(ax) * u32(bx) = u32(ax)*u32(bx) - (ax < 0 ? (bx << 32) : 0).
                    let hi_u = O::R(self.vreg(Class::V, 1), 0);
                    let ax_neg = O::R(self.vreg(Class::S, 1), 0);
                    let corr = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_MUL_HI_U32", hi_u, vec![ax, bx], 0);
                    self.valu("V_CMP_LT_I32", ax_neg, vec![ax, O::Imm(0)], 0);
                    self.valu("V_CNDMASK_B32", corr, vec![O::Imm(0), bx, ax_neg], 0);
                    self.valu("V_SUB_NC_U32", p_hi, vec![hi_u, corr], 0);
                    self.valu("V_ASHRREV_I32", p_ex, vec![O::Imm(31), p_hi], 0);
                }
            }
            if k == 0 {
                acc_lo = p_lo;
                acc_hi = p_hi;
                acc_ex = p_ex;
            } else {
                let n_lo = O::R(self.vreg(Class::V, 1), 0);
                let n_hi = O::R(self.vreg(Class::V, 1), 0);
                let n_ex = O::R(self.vreg(Class::V, 1), 0);
                let c0 = O::R(self.vreg(Class::S, 1), 0);
                let c1 = O::R(self.vreg(Class::S, 1), 0);
                let c2 = O::R(self.vreg(Class::S, 1), 0);
                self.valu_sdst("V_ADD_CO_U32", n_lo, Some(c0), vec![acc_lo, p_lo], 0);
                self.valu_sdst("V_ADD_CO_CI_U32", n_hi, Some(c1), vec![acc_hi, p_hi, c0], 0);
                self.valu_sdst("V_ADD_CO_CI_U32", n_ex, Some(c2), vec![acc_ex, p_ex, c1], 0);
                acc_lo = n_lo;
                acc_hi = n_hi;
                acc_ex = n_ex;
            }
        }

        if let Some(acc_v) = acc {
            let v_lo = if out_bits < 32 && a_signed {
                let raw = self.src(acc_v, 0)?;
                self.sext_sub32(raw, out_ty)
            } else {
                self.src(acc_v, 0)?
            };
            let v_hi = if out_bits == 64 {
                self.src(acc_v, 1)?
            } else if a_signed {
                let t = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_ASHRREV_I32", t, vec![O::Imm(31), v_lo], 0);
                t
            } else {
                O::Imm(0)
            };
            let v_ex = if a_signed {
                let t = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_ASHRREV_I32", t, vec![O::Imm(31), v_hi], 0);
                t
            } else {
                O::Imm(0)
            };
            let s_lo = O::R(self.vreg(Class::V, 1), 0);
            let s_hi = O::R(self.vreg(Class::V, 1), 0);
            let s_ex = O::R(self.vreg(Class::V, 1), 0);
            let c0 = O::R(self.vreg(Class::S, 1), 0);
            let c1 = O::R(self.vreg(Class::S, 1), 0);
            let c2 = O::R(self.vreg(Class::S, 1), 0);
            self.valu_sdst("V_ADD_CO_U32", s_lo, Some(c0), vec![acc_lo, v_lo], 0);
            self.valu_sdst("V_ADD_CO_CI_U32", s_hi, Some(c1), vec![acc_hi, v_hi, c0], 0);
            self.valu_sdst("V_ADD_CO_CI_U32", s_ex, Some(c2), vec![acc_ex, v_ex, c1], 0);

            if !a_signed {
                if out_bits == 64 {
                    let ov = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_CMP_NE_U32", ov, vec![s_ex, O::Imm(0)], 0);
                    self.valu("V_CNDMASK_B32", O::R(d, 0), vec![s_lo, O::Imm(u32::MAX), ov], 0);
                    self.valu("V_CNDMASK_B32", O::R(d, 1), vec![s_hi, O::Imm(u32::MAX), ov], 0);
                } else {
                    let hi_any = O::R(self.vreg(Class::V, 1), 0);
                    let ov = O::R(self.vreg(Class::S, 1), 0);
                    self.valu("V_OR_B32", hi_any, vec![s_hi, s_ex], 0);
                    self.valu("V_CMP_NE_U32", ov, vec![hi_any, O::Imm(0)], 0);
                    let clamped = O::R(self.vreg(Class::V, 1), 0);
                    self.valu("V_CNDMASK_B32", clamped, vec![s_lo, O::Imm(u32::MAX), ov], 0);
                    if out_bits < 32 {
                        let max_u = if out_bits == 8 { 0xffu32 } else { 0xffffu32 };
                        self.valu("V_MIN_U32", O::R(d, 0), vec![clamped, O::Imm(max_u)], 0);
                    } else {
                        self.valu("V_MOV_B32", O::R(d, 0), vec![clamped], 0);
                    }
                }
            } else if out_bits == 64 {
                let sgn_hi = O::R(self.vreg(Class::V, 1), 0);
                let ov = O::R(self.vreg(Class::S, 1), 0);
                let is_neg = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_ASHRREV_I32", sgn_hi, vec![O::Imm(31), s_hi], 0);
                self.valu("V_CMP_NE_U32", ov, vec![s_ex, sgn_hi], 0);
                self.valu("V_CMP_LT_I32", is_neg, vec![s_ex, O::Imm(0)], 0);
                let sat_lo = O::R(self.vreg(Class::V, 1), 0);
                let sat_hi = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_CNDMASK_B32", sat_lo, vec![O::Imm(u32::MAX), O::Imm(0), is_neg], 0);
                self.valu("V_CNDMASK_B32", sat_hi, vec![O::Imm(0x7fff_ffff), O::Imm(0x8000_0000), is_neg], 0);
                self.valu("V_CNDMASK_B32", O::R(d, 0), vec![s_lo, sat_lo, ov], 0);
                self.valu("V_CNDMASK_B32", O::R(d, 1), vec![s_hi, sat_hi, ov], 0);
            } else {
                // Clamp 96-bit signed sum to [i32::MIN, i32::MAX], then narrow if out_bits < 32.
                let sgn_lo = O::R(self.vreg(Class::V, 1), 0);
                let m0 = O::R(self.vreg(Class::V, 1), 0);
                let m1 = O::R(self.vreg(Class::V, 1), 0);
                let diff = O::R(self.vreg(Class::V, 1), 0);
                let ov = O::R(self.vreg(Class::S, 1), 0);
                let is_neg = O::R(self.vreg(Class::S, 1), 0);
                self.valu("V_ASHRREV_I32", sgn_lo, vec![O::Imm(31), s_lo], 0);
                self.valu("V_XOR_B32", m0, vec![s_hi, sgn_lo], 0);
                self.valu("V_XOR_B32", m1, vec![s_ex, sgn_lo], 0);
                self.valu("V_OR_B32", diff, vec![m0, m1], 0);
                self.valu("V_CMP_NE_U32", ov, vec![diff, O::Imm(0)], 0);
                self.valu("V_CMP_LT_I32", is_neg, vec![s_ex, O::Imm(0)], 0);
                let sat = O::R(self.vreg(Class::V, 1), 0);
                let clamped = O::R(self.vreg(Class::V, 1), 0);
                self.valu("V_CNDMASK_B32", sat, vec![O::Imm(0x7fff_ffff), O::Imm(0x8000_0000), is_neg], 0);
                self.valu("V_CNDMASK_B32", clamped, vec![s_lo, sat, ov], 0);
                if out_bits < 32 {
                    let (min_i, max_i) = if out_bits == 8 {
                        (-128i32 as u32, 127u32)
                    } else {
                        (-32768i32 as u32, 32767u32)
                    };
                    self.valu("V_MAX_I32", clamped, vec![clamped, O::Imm(min_i)], 0);
                    self.valu("V_MIN_I32", O::R(d, 0), vec![clamped, O::Imm(max_i)], 0);
                    self.mask_sub32(O::R(d, 0), out_ty);
                } else {
                    self.valu("V_MOV_B32", O::R(d, 0), vec![clamped], 0);
                }
            }
        } else if out_bits == 64 {
            self.valu("V_MOV_B32", O::R(d, 0), vec![acc_lo], 0);
            self.valu("V_MOV_B32", O::R(d, 1), vec![acc_hi], 0);
        } else {
            self.valu("V_MOV_B32", O::R(d, 0), vec![acc_lo], 0);
            self.mask_sub32(O::R(d, 0), out_ty);
        }
        Ok(())
    }

    /// Cooperative workgroup LDS zero-initialization prelude for compute shaders.
    fn emit_lds_zero_init(&mut self) -> Result<(), Error> {
        // In Wave 24+, only shader-declared workgroup LDS (`self.f.workgroup_bytes`)
        // needs cooperative zero-init and a startup barrier; private per-lane
        // RayQuery BVH stack slices allocated after `workgroup_bytes` are always
        // written before read and omitting the clear avoids both startup overhead
        // and an unnecessary `uses_barrier = true` that blocks `WGP_MODE`.
        let clear_bytes = if self.rt_wave24_opt {
            self.f.workgroup_bytes
        } else {
            self.lds_bytes
        };
        if clear_bytes == 0 {
            return Ok(());
        }
        let aligned = clear_bytes.next_multiple_of(4);
        self.lds_bytes = self.lds_bytes.max(aligned);
        let ls = self.f.local_size;
        let lx = ls[0].max(1);
        let ly = ls[1].max(1);
        let lz = ls[2].max(1);
        let wg_threads = lx
            .checked_mul(ly)
            .and_then(|t| t.checked_mul(lz))
            .ok_or_else(|| Error::Unsupported("local_size thread count overflow".into()))?;
        let stride = wg_threads
            .checked_mul(4)
            .ok_or_else(|| Error::Unsupported("local_size LDS zero-init stride overflow".into()))?;

        let tid = O::R(self.vreg(Class::V, 1), 0);
        let tmp = O::R(self.vreg(Class::V, 1), 0);
        // Linear local_id = x + lx * (y + ly * z), leaving packed v0 untouched.
        self.valu("V_BFE_U32", tmp, vec![O::PV(0), O::Imm(20), O::Imm(10)], 0);
        self.valu("V_BFE_U32", tid, vec![O::PV(0), O::Imm(10), O::Imm(10)], 0);
        self.valu("V_MAD_U32_U24", tmp, vec![tmp, O::Imm(ly), tid], 0);
        self.valu("V_BFE_U32", tid, vec![O::PV(0), O::Imm(0), O::Imm(10)], 0);
        self.valu("V_MAD_U32_U24", tid, vec![tmp, O::Imm(lx), tid], 0);

        let off = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_LSHLREV_B32", off, vec![O::Imm(2), tid], 0);

        let save_exec = self.vreg(Class::S, 1);
        let cond = O::R(self.vreg(Class::S, 1), 0);
        let top = self.label();
        let done = self.label();
        self.salu("S_MOV_B32", O::R(save_exec, 0), vec![O::Exec]);
        self.valu("V_CMP_LT_U32", cond, vec![off, O::Imm(aligned)], 0);
        self.salu("S_AND_B32", O::Exec, vec![O::Exec, cond]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECZ", target: done });
        self.mi.push(MI::LoopBegin);
        self.mi.push(MI::Label(top));
        let zero = O::R(self.vreg(Class::V, 1), 0);
        self.valu("V_MOV_B32", zero, vec![O::Imm(0)], 0);
        self.mi.push(MI::Ds {
            name: "DS_STORE_B32",
            vdst: None,
            addr: off,
            data: Some(zero),
            data1: None,
            off: 0,
        });
        self.valu("V_ADD_NC_U32", off, vec![off, O::Imm(stride)], 0);
        self.valu("V_CMP_LT_U32", cond, vec![off, O::Imm(aligned)], 0);
        self.salu("S_AND_B32", O::Exec, vec![O::Exec, cond]);
        self.mi.push(MI::Branch { name: "S_CBRANCH_EXECNZ", target: top });
        self.mi.push(MI::LoopEnd);
        self.mi.push(MI::Label(done));
        self.salu("S_MOV_B32", O::Exec, vec![O::R(save_exec, 0)]);
        self.mi.push(MI::Barrier);
        Ok(())
    }
}

fn phys_export_slot(mrt_remap: [u8; 4], loc: u32) -> Option<u8> {
    if loc < 4 {
        let p = mrt_remap[loc as usize];
        (p != 0xff).then_some(p)
    } else if loc < 8 && mrt_remap == [0, 1, 2, 3] {
        Some(loc as u8)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_gir::{Function, Inst, Node, Op, Scalar, Stage, Ty};

    #[test]
    fn sample_coord_dim_rejects_short_coordinate_vector() {
        let mut f = Function {
            name: "short_coord".into(),
            stage: Stage::Compute,
            inputs: vec![],
            outputs: vec![],
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let c = f.new_value(Ty::F32);
        let uv = f.new_value(Ty::V(Scalar::F32, 2));
        f.body.push(Node::Inst(Inst { result: Some(c), op: Op::Const(0.5f32.to_bits()) }));
        f.body.push(Node::Inst(Inst { result: Some(uv), op: Op::Construct(vec![c, c]) }));
        f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        let u = atrium_gir::passes::uniformity::analyse(&f);
        let abi = Abi::for_function(&f);
        let mut isel = Isel::new(&f, &u, &abi, 0);

        assert!(isel.sample_coord_dim(c, ImageDim::Dim2D).is_err());
        assert!(isel.sample_coord_dim(uv, ImageDim::Dim2DArray).is_err());
        assert!(isel.sample_coord_dim(uv, ImageDim::Cube).is_err());
        assert!(isel.sample_coord_dim(uv, ImageDim::Dim3D).is_err());
    }

    #[test]
    fn bitcast_with_bool_rejected_by_isel() {
        for (src_ty, dst_ty) in [(Ty::I32, Ty::BOOL), (Ty::BOOL, Ty::I32)] {
            let mut f = Function {
                name: "bitcast_bool".into(),
                stage: Stage::Compute,
                inputs: vec![],
                outputs: vec![],
                local_size: [1, 1, 1],
                types: vec![],
                privates: vec![],
                workgroup_bytes: 0,
                buffers: vec![(0, 0)],
                push_bytes: 0,
                descriptor_arrays: vec![],
                ray_query_arrays: vec![],
                incoming_ray_payload: None,
                incoming_callable_data: None,
                has_explicit_rt_storage_classes: false,
                body: vec![],
            };
            let z = f.new_value(Ty::I32);
            let src = f.new_value(src_ty);
            let dst = f.new_value(dst_ty);
            f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
            if src_ty == Ty::BOOL {
                let b = f.new_value(Ty::I32);
                f.body.push(Node::Inst(Inst { result: Some(b), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z) }));
                f.body.push(Node::Inst(Inst { result: Some(src), op: Op::Cmp(CmpOp::INe, b, z) }));
            } else {
                f.body.push(Node::Inst(Inst { result: Some(src), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z) }));
            }
            f.body.push(Node::Inst(Inst { result: Some(dst), op: Op::Bitcast(src) }));
            f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

            let u = atrium_gir::passes::uniformity::analyse(&f);
            let abi = Abi::for_function(&f);
            let mut isel = Isel::new(&f, &u, &abi, 0);
            let err = isel.run().expect_err("bitcast with bool must fail in isel");
            assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
        }
    }

    #[test]
    fn emit_lds_zero_init_rejects_local_size_overflow() {
        let f = Function {
            name: "lds_overflow".into(),
            stage: Stage::Compute,
            inputs: vec![],
            outputs: vec![],
            local_size: [1 << 16, 1 << 14, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 16,
            buffers: vec![],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![Node::Inst(Inst { result: None, op: Op::Return })],
        };
        let u = atrium_gir::passes::uniformity::analyse(&f);
        let abi = Abi::for_function(&f);
        let mut isel = Isel::new(&f, &u, &abi, 0);
        let err = isel.emit_lds_zero_init().expect_err("wg_threads * 4 overflow must fail");
        assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
    }

    #[test]
    fn scalar_loop_uses_sgpr_cmp_and_fuses_fma() {
        let mut f = Function {
            name: "w2_fma_loop".into(),
            stage: Stage::Compute,
            inputs: vec![],
            outputs: vec![],
            local_size: [64, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![(0, 0), (0, 1)],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let lid = f.new_value(Ty::I32);
        let c4 = f.new_value(Ty::I32);
        let off = f.new_value(Ty::I32);
        let x0 = f.new_value(Ty::F32);
        let zero = f.new_value(Ty::I32);
        let one = f.new_value(Ty::I32);
        let limit = f.new_value(Ty::I32);
        let alpha = f.new_value(Ty::F32);
        let beta = f.new_value(Ty::F32);
        let p_i = f.new_value(Ty::I32);
        let p_acc = f.new_value(Ty::F32);
        let res_i = f.new_value(Ty::I32);
        let res_acc = f.new_value(Ty::F32);
        let cond = f.new_value(Ty::BOOL);
        let prod = f.new_value(Ty::F32);
        let next_acc = f.new_value(Ty::F32);
        let next_i = f.new_value(Ty::I32);

        f.body = vec![
            Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalIndex) }),
            Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
            Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IMul, lid, c4) }),
            Node::Inst(Inst { result: Some(x0), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, off) }),
            Node::Inst(Inst { result: Some(zero), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(one), op: Op::Const(1) }),
            Node::Inst(Inst { result: Some(limit), op: Op::Const(64) }),
            Node::Inst(Inst { result: Some(alpha), op: Op::Const(1.0001f32.to_bits()) }),
            Node::Inst(Inst { result: Some(beta), op: Op::Const(0.25f32.to_bits()) }),
            Node::Loop {
                inits: vec![zero, x0],
                params: vec![p_i, p_acc],
                body: vec![
                    Node::Inst(Inst { result: Some(cond), op: Op::Cmp(CmpOp::ULt, p_i, limit) }),
                    Node::If {
                        cond,
                        then: vec![
                            Node::Inst(Inst { result: Some(prod), op: Op::Bin(BinOp::FMul, p_acc, alpha) }),
                            Node::Inst(Inst { result: Some(next_acc), op: Op::Bin(BinOp::FAdd, prod, beta) }),
                            Node::Inst(Inst { result: Some(next_i), op: Op::Bin(BinOp::IAdd, p_i, one) }),
                            Node::Inst(Inst { result: None, op: Op::Continue(vec![next_i, next_acc]) }),
                        ],
                        els: vec![
                            Node::Inst(Inst { result: None, op: Op::Break(vec![p_i, p_acc]) }),
                        ],
                        results: vec![],
                    },
                ],
                results: vec![res_i, res_acc],
            },
            Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, off, res_acc) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];

        atrium_gir::passes::optimize(&mut f);
        let bin = crate::compile(&f).expect("compile W2 loop");
        let dis = crate::listing(&bin.code);
        assert!(dis.matches("V_FMAAK_F32").count() >= 8, "expected >= 8 compacted V_FMAAK_F32 in:\n{dis}");
        assert!(bin.vgprs <= 8, "expected <= 8 VGPRs (max occupancy), got {}:\n{dis}", bin.vgprs);
        assert!(!dis.contains("V_MUL_F32"), "unexpected unfused V_MUL_F32 in:\n{dis}");
        assert!(dis.contains("S_CMP_LT_U32"), "expected scalar loop compare in:\n{dis}");
        assert!(dis.contains("S_CBRANCH_SCC0"), "expected scalar guard branch in:\n{dis}");
        assert!(dis.contains("S_CBRANCH_SCC1"), "expected bottom-tested scalar loop backedge in:\n{dis}");
        assert!(dis.contains("S_ADD_CO_U32"), "expected scalar loop counter add in:\n{dis}");
        assert!(!dis.contains("V_CMP_"), "unexpected VALU loop compare in:\n{dis}");
    }

    #[test]
    fn fragment_interpolations_pipeline_p10_before_p2_with_no_wait_exp() {
        let mut f = Function {
            name: "ps_interp_pipeline".into(),
            stage: Stage::Fragment,
            inputs: vec![
                Input { location: 0, ty: Ty::V(Scalar::F32, 4), interp: Interp::Smooth },
            ],
            outputs: vec![
                Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) },
            ],
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let z = f.new_value(Ty::I32);
        let col = f.new_value(Ty::V(Scalar::F32, 4));
        f.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(col), op: Op::Load(Space::Input(0), z) }),
            Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];

        let bin = crate::compile(&f).expect("compile FS");
        let dis = crate::listing(&bin.code);
        let first_p2 = dis.find("V_INTERP_P2_F32").expect("P2 present");
        let last_p10 = dis.rfind("V_INTERP_P10_F32").expect("P10 present");
        assert!(last_p10 < first_p2, "expected all P10 before P2 in:\n{dis}");
        assert!(!dis.contains("S_WAIT_EXPCNT"), "expected pipelined WAIT_EXP with no S_WAIT_EXPCNT in:\n{dis}");
    }

    /// A pixel shader that discards and writes nothing (a cut-out's shadow)
    /// ends in one export that carries EXEC: NULL on gfx1036, MRT0 on GFX12.
    #[test]
    fn a_discard_with_no_output_exports_the_valid_mask() {
        let mut f = Function {
            name: "ps_cut".into(),
            stage: Stage::Fragment,
            inputs: vec![Input { location: 0, ty: Ty::F32, interp: Interp::Smooth }],
            outputs: vec![],
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let z = f.new_value(Ty::I32);
        let x = f.new_value(Ty::F32);
        let half = f.new_value(Ty::F32);
        let cut = f.new_value(Ty::BOOL);
        f.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(x), op: Op::Load(Space::Input(0), z) }),
            Node::Inst(Inst { result: Some(half), op: Op::Const(0.5f32.to_bits()) }),
            Node::Inst(Inst { result: Some(cut), op: Op::Cmp(CmpOp::FOLt, x, half) }),
            Node::If {
                cond: cut,
                then: vec![Node::Inst(Inst { result: None, op: Op::Discard })],
                els: vec![],
                results: vec![],
            },
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        for (target, tgt) in [(crate::Target::Gfx1036, 9), (crate::Target::Gfx12, 0)] {
            let bin = crate::compile_with(&f, &crate::Options { target, ..Default::default() }).expect("compile the cut-out");
            assert_eq!(bin.exports, vec![(tgt, 0)], "{target:?}");
        }
    }

    #[test]
    fn wave39_lds_scalar_block_unaligned_and_vertex_divisors() {
        // 1. Misaligned Workgroup vec4 at byte offset 4 must decompose into DS_LOAD_B32/DS_STORE_B32.
        let mut cs = Function {
            name: "lds_scalar".into(),
            stage: Stage::Compute,
            inputs: vec![],
            outputs: vec![],
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 24,
            buffers: vec![(0, 0)],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let off4 = cs.new_value(Ty::I32);
        let z = cs.new_value(Ty::I32);
        let loaded = cs.new_value(Ty::V(Scalar::F32, 4));
        cs.body = vec![
            Node::Inst(Inst { result: Some(off4), op: Op::Const(4) }),
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(loaded), op: Op::Load(Space::Workgroup, off4) }),
            Node::Inst(Inst { result: None, op: Op::Store(Space::Workgroup, off4, loaded) }),
            Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, loaded) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        let bin_lds = crate::compile(&cs).expect("compile unaligned lds");
        let dis_lds = crate::listing(&bin_lds.code);
        assert!(dis_lds.contains("DS_LOAD_B32"), "expected scalarized DS_LOAD_B32 in:\n{dis_lds}");
        assert!(dis_lds.contains("DS_STORE_B32"), "expected scalarized DS_STORE_B32 in:\n{dis_lds}");
        assert!(!dis_lds.contains("DS_LOAD_B128"), "must not emit unaligned DS_LOAD_B128:\n{dis_lds}");
        assert!(!dis_lds.contains("DS_STORE_B128"), "must not emit unaligned DS_STORE_B128:\n{dis_lds}");

        // 2. Per-instance divisors: 0 (no VGPR4 add), 4 (shift), 3 (idiv).
        for (div, expect_insn) in [(0u32, "V_MOV_B32"), (4u32, "V_LSHRREV_B32"), (3u32, "V_RCP_IFLAG_F32")] {
            let mut vs = Function {
                name: format!("vs_div_{div}"),
                stage: Stage::Vertex,
                inputs: vec![Input { location: 0, ty: Ty::V(Scalar::F32, 4), interp: Interp::Smooth }],
                outputs: vec![Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) }],
                local_size: [1, 1, 1],
                types: vec![],
                privates: vec![],
                workgroup_bytes: 0,
                buffers: vec![],
                push_bytes: 0,
                descriptor_arrays: vec![],
                ray_query_arrays: vec![],
                incoming_ray_payload: None,
                incoming_callable_data: None,
                has_explicit_rt_storage_classes: false,
                body: vec![],
            };
            let z = vs.new_value(Ty::I32);
            let pos = vs.new_value(Ty::V(Scalar::F32, 4));
            vs.body = vec![
                Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
                Node::Inst(Inst { result: Some(pos), op: Op::Load(Space::Input(0), z) }),
                Node::Inst(Inst { result: None, op: Op::Export(vec![pos]) }),
                Node::Inst(Inst { result: None, op: Op::Return }),
            ];
            let attrs = [crate::vertex_fetch::VertexAttribute {
                location: 0,
                binding: 0,
                format: crate::vertex_fetch::FORMAT_R32G32B32A32_SFLOAT,
                offset: 0,
                stride: 16,
                per_instance: true,
                divisor: div,
            }];
            let bin = crate::vertex_fetch::compile(&vs, &attrs).expect("compile divisor vs");
            let dis = crate::listing(&bin.code);
            assert!(dis.contains(expect_insn), "divisor {div} missing {expect_insn}:\n{dis}");
        }
    }

    #[test]
    fn large_private_array_uses_scratch_and_compacts_sparse_mrt_exports() {
        // 1. 768-dword Space::Private (u64vec3[128]) lowers to SCRATCH_STORE_B32 / SCRATCH_LOAD_B32
        // cleanly under 2000 dwords (no 16-bit branch range overflow).
        let mut cs = Function {
            name: "priv_scratch_u64vec3".into(),
            stage: Stage::Compute,
            inputs: vec![],
            outputs: vec![],
            local_size: [32, 1, 1],
            types: vec![],
            privates: vec![128 * 24],
            workgroup_bytes: 0,
            buffers: vec![(0, 0)],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let z = cs.new_value(Ty::I32);
        let c24 = cs.new_value(Ty::I32);
        let lid = cs.new_value(Ty::V(Scalar::I32, 3));
        let lx = cs.new_value(Ty::I32);
        let dyn_off = cs.new_value(Ty::I32);
        let vec3_64 = Ty::V(Scalar::I64, 3);
        let val = cs.new_value(vec3_64);
        let loaded = cs.new_value(vec3_64);
        cs.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(c24), op: Op::Const(24) }),
            Node::Inst(Inst { result: Some(val), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z) }),
            Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), z, val) }),
            Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalId) }),
            Node::Inst(Inst { result: Some(lx), op: Op::Extract(lid, 0) }),
            Node::Inst(Inst { result: Some(dyn_off), op: Op::Bin(BinOp::IMul, lx, c24) }),
            Node::Inst(Inst { result: Some(loaded), op: Op::Load(Space::Private(0), dyn_off) }),
            Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, loaded) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        let bin = crate::compile(&cs).expect("compile large private scratch compute");
        assert!(bin.scratch_dwords >= 768, "expected scratch_dwords >= 768, got {}", bin.scratch_dwords);
        assert!(bin.code.len() < 2000, "unexpected code bloat: {} dwords", bin.code.len());
        let dis = crate::listing(&bin.code);
        assert!(dis.contains("SCRATCH_STORE_B32"), "expected SCRATCH_STORE_B32 in:\n{dis}");
        assert!(dis.contains("SCRATCH_LOAD_B32"), "expected SCRATCH_LOAD_B32 in:\n{dis}");

        // 2. Fragment MRT remapping compacts sparse attachments and drops unused locations.
        let mut fs = Function {
            name: "sparse_mrt_fs".into(),
            stage: Stage::Fragment,
            inputs: vec![],
            outputs: (0..4)
                .map(|loc| Output { kind: OutputKind::Location(loc), ty: Ty::V(Scalar::F32, 4) })
                .collect(),
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let one = fs.new_value(Ty::F32);
        let vec_f = fs.new_value(Ty::V(Scalar::F32, 4));
        fs.body = vec![
            Node::Inst(Inst { result: Some(one), op: Op::Const(1.0f32.to_bits()) }),
            Node::Inst(Inst { result: Some(vec_f), op: Op::Construct(vec![one, one, one, one]) }),
            Node::Inst(Inst { result: None, op: Op::Export(vec![vec_f, vec_f, vec_f, vec_f]) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        for (remap, expected) in [
            ([0u8, 0xff, 1, 0xff], vec![(0u8, 0xfu8), (1, 0xf)]),
            ([0xff, 0, 0xff, 1], vec![(0u8, 0xfu8), (1, 0xf)]),
            ([0xff, 0xff, 0xff, 0xff], vec![(0u8, 0u8)]),
        ] {
            let opts = crate::Options { mrt_remap: remap, ..crate::Options::default() };
            let bin = crate::compile_with(&fs, &opts).expect("compile sparse mrt fs");
            assert_eq!(bin.exports, expected, "remap={remap:?}");
        }

        // 3. Wave 44: robust_buffer_access enables buffer_sizes, disables SMEM buffer loads,
        // and emits S_AND_SAVEEXEC_B32 + pre-zeroing around uniform/SSBO loads.
        let mut rfs = Function {
            name: "robust_buf_fs".into(),
            stage: Stage::Fragment,
            inputs: vec![],
            outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }],
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![(0, 0)],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let z_off = rfs.new_value(Ty::I32);
        let ld_v4 = rfs.new_value(Ty::V(Scalar::F32, 4));
        rfs.body = vec![
            Node::Inst(Inst { result: Some(z_off), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(ld_v4), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z_off) }),
            Node::Inst(Inst { result: None, op: Op::Export(vec![ld_v4]) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        let r_bin = crate::compile_with(
            &rfs,
            &crate::Options { robust_buffer_access: true, ..crate::Options::default() },
        )
        .expect("compile robust buffer access fs");
        assert!(r_bin.abi.buffer_sizes, "robust_buffer_access must enable abi.buffer_sizes");
        let r_dis = crate::listing(&r_bin.code);
        assert!(r_dis.contains("S_AND_SAVEEXEC_B32"), "expected S_AND_SAVEEXEC_B32 in:\n{r_dis}");
        assert!(r_dis.contains("GLOBAL_LOAD_B32"), "expected GLOBAL_LOAD_B32 in:\n{r_dis}");

        // 4. Wave 45: robust_buffer_access enables vertex_buffer_sizes on VS with attributes,
        // routes single-binding VS through vertex_table_sgpr, and guards GLOBAL_LOAD with S_AND_SAVEEXEC_B32.
        let mut rvs = Function {
            name: "robust_vtx_vs".into(),
            stage: Stage::Vertex,
            inputs: vec![Input { location: 0, ty: Ty::V(Scalar::F32, 4), interp: Interp::Flat }],
            outputs: vec![Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) }],
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let z0 = rvs.new_value(Ty::I32);
        let ld_v = rvs.new_value(Ty::V(Scalar::F32, 4));
        rvs.body = vec![
            Node::Inst(Inst { result: Some(z0), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(ld_v), op: Op::Load(Space::Input(0), z0) }),
            Node::Inst(Inst { result: None, op: Op::Export(vec![ld_v]) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        let v_attrs = [crate::vertex_fetch::VertexAttribute {
            location: 0,
            binding: 0,
            format: crate::vertex_fetch::FORMAT_R32G32_SFLOAT,
            offset: 0,
            stride: 8,
            per_instance: false,
            divisor: 1,
        }];
        let rv_bin = crate::vertex_fetch::compile_with(
            &rvs,
            &v_attrs,
            &crate::Options { robust_buffer_access: true, ..crate::Options::default() },
        )
        .expect("compile robust vertex fetch vs");
        assert!(rv_bin.abi.vertex_buffer_sizes, "expected vertex_buffer_sizes=true");
        assert!(rv_bin.abi.vertex_buffer_sgpr().is_none(), "robust VS must use table SGPR");
        assert!(rv_bin.abi.vertex_table_sgpr().is_some(), "expected vertex_table_sgpr");
        let rv_dis = crate::listing(&rv_bin.code);
        assert!(rv_dis.contains("S_LOAD_B32"), "expected S_LOAD_B32 vertex size load in:\n{rv_dis}");
        assert!(rv_dis.contains("S_AND_SAVEEXEC_B32"), "expected S_AND_SAVEEXEC_B32 in:\n{rv_dis}");
        assert!(rv_dis.contains("GLOBAL_LOAD_B64"), "expected GLOBAL_LOAD_B64 in:\n{rv_dis}");
    }
}

/// Where the image-query fields sit in an `SQ_IMG_RSRC` descriptor: each is
/// (dword, `S_BFE_U32` selector: width << 16 | offset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RsrcFields {
    pub base_level: (u8, u32),
    pub last_level: (u8, u32),
    /// DEPTH-1: the depth of a 3D image, the last layer of an array.
    pub depth_m1: (u8, u32),
}

/// GFX12: BASE_LEVEL WORD1[29:25], LAST_LEVEL WORD3[19:15], DEPTH WORD4[13:0].
/// GFX10.3 (gfx1036): BASE_LEVEL WORD3[15:12], LAST_LEVEL WORD3[19:16],
/// DEPTH WORD4[12:0] (WORD1[28:20] is the data format there).
pub const fn rsrc_fields(gfx10: bool) -> RsrcFields {
    if gfx10 {
        RsrcFields { base_level: (3, 0x4_000c), last_level: (3, 0x4_0010), depth_m1: (4, 0xd_0000) }
    } else {
        RsrcFields { base_level: (1, 0x5_0019), last_level: (3, 0x5_000f), depth_m1: (4, 0xe_0000) }
    }
}
