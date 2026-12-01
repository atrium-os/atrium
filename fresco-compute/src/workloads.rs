//! Phase 3C general-compute workloads, deterministic CPU references, guarded
//! SSBO packing/verification, and SPIR-V kernel builders.
//!
//! Workloads:
//! - [`build_vadd_spv`] / [`cpu_vadd_u32`]: multi-workgroup vector addition
//! - [`build_reduce_spv`] / [`cpu_reduce`]: shared-memory + barrier tree
//!   reduction + storage atomics (`sum`, `min`, `max`)
//! - [`build_matmul_tiled_spv`] / [`cpu_matmul_f32`]: shared-memory tiled
//!   `C = A * B` (`f32`) with double barriers and partial/tail tile guards
//!
//! Additional Phase 3C ISA / IR coverage kernels:
//! - [`build_atomics_cas_spv`]: workgroup + storage `AtomicIAdd`, `AtomicSMin`,
//!   `AtomicSMax`, `AtomicExchange`, and `AtomicCompareExchange`
//! - [`build_subgroup_ops_spv`]: `GroupNonUniform` vote / ballot / broadcast /
//!   arithmetic reduction / shuffle-xor ops
//! - [`build_num_workgroups_spv`]: `NumWorkgroups`, `WorkgroupId`,
//!   `LocalInvocationId`, `GlobalInvocationId`

use rspirv::binary::Assemble;
use rspirv::dr::Builder;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, GroupOperation, LoopControl, MemoryModel, MemorySemantics, Scope,
    SelectionControl, StorageClass, Word,
};

/// Guard words placed immediately before and after every SSBO payload.
pub const GUARD_WORDS: usize = 8;

/// Bit pattern written into guard words; any out-of-bounds write corrupts it.
pub const GUARD_SENTINEL: u32 = 0xCAFE_F00D;

/// Expected result of [`cpu_reduce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReduceResult {
    pub sum: i32,
    pub min: i32,
    pub max: i32,
}

fn words_to_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

/// Convert little-endian bytes to `u32` words.
pub fn bytes_to_words(bytes: &[u8]) -> Vec<u32> {
    assert_eq!(bytes.len() % 4, 0, "byte slice length must be multiple of 4");
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Pack `[guard; GUARD_WORDS] || payload || [guard; GUARD_WORDS]` as LE bytes.
pub fn pack_guarded_words(payload: &[u32], guard_words: usize) -> Vec<u8> {
    let mut words = Vec::with_capacity(guard_words * 2 + payload.len());
    words.resize(guard_words, GUARD_SENTINEL);
    words.extend_from_slice(payload);
    words.resize(guard_words * 2 + payload.len(), GUARD_SENTINEL);
    words_to_bytes(&words)
}

/// Pack `[guard; guard_words] || f32_bits(payload) || [guard; guard_words]`.
pub fn pack_guarded_f32(payload: &[f32], guard_words: usize) -> Vec<u8> {
    let words: Vec<u32> = payload.iter().map(|f| f.to_bits()).collect();
    pack_guarded_words(&words, guard_words)
}

/// Verify every element of `expected` AND all pre/post `guard_words` sentinels.
pub fn verify_guarded_u32(bytes: &[u8], expected: &[u32], guard_words: usize, label: &str) {
    let total_words = guard_words * 2 + expected.len();
    assert!(
        bytes.len() >= total_words * 4,
        "{label}: buffer too short ({} bytes, expected >= {})",
        bytes.len(),
        total_words * 4
    );
    let words = bytes_to_words(&bytes[..total_words * 4]);
    for i in 0..guard_words {
        assert_eq!(
            words[i], GUARD_SENTINEL,
            "{label}: pre-guard[{i}] corrupted: 0x{:08x}",
            words[i]
        );
    }
    for (i, &want) in expected.iter().enumerate() {
        let got = words[guard_words + i];
        assert_eq!(got, want, "{label}: element[{i}] mismatch: got {got}, expected {want}");
    }
    for i in 0..guard_words {
        let got = words[guard_words + expected.len() + i];
        assert_eq!(
            got, GUARD_SENTINEL,
            "{label}: post-guard[{i}] corrupted: 0x{:08x}",
            got
        );
    }
}

/// Verify every `i32` element of `expected` AND all pre/post `guard_words`.
pub fn verify_guarded_i32(bytes: &[u8], expected: &[i32], guard_words: usize, label: &str) {
    let u: Vec<u32> = expected.iter().map(|&v| v as u32).collect();
    verify_guarded_u32(bytes, &u, guard_words, label);
}

/// Verify every `f32` element of `expected` within `tol` AND all pre/post guards.
pub fn verify_guarded_f32(bytes: &[u8], expected: &[f32], tol: f32, guard_words: usize, label: &str) {
    let total_words = guard_words * 2 + expected.len();
    assert!(
        bytes.len() >= total_words * 4,
        "{label}: buffer too short ({} bytes, expected >= {})",
        bytes.len(),
        total_words * 4
    );
    let words = bytes_to_words(&bytes[..total_words * 4]);
    for i in 0..guard_words {
        assert_eq!(
            words[i], GUARD_SENTINEL,
            "{label}: pre-guard[{i}] corrupted: 0x{:08x}",
            words[i]
        );
    }
    for (i, &want) in expected.iter().enumerate() {
        let got = f32::from_bits(words[guard_words + i]);
        assert!(
            (got - want).abs() <= tol,
            "{label}: element[{i}] mismatch: got {got}, expected {want}"
        );
    }
    for i in 0..guard_words {
        let got = words[guard_words + expected.len() + i];
        assert_eq!(
            got, GUARD_SENTINEL,
            "{label}: post-guard[{i}] corrupted: 0x{:08x}",
            got
        );
    }
}

fn next_rng(state: &mut u32) -> u32 {
    *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
    *state
}

/// Deterministic inputs `(a, b)` for `vadd`.
pub fn make_vadd_inputs(len: usize, seed: u32) -> (Vec<u32>, Vec<u32>) {
    let mut s = seed ^ 0x9E37_79B9;
    let mut a = Vec::with_capacity(len);
    let mut b = Vec::with_capacity(len);
    for i in 0..len {
        let va = (next_rng(&mut s) & 0x0FFF_FFFF).wrapping_add(i as u32);
        let vb = (next_rng(&mut s) & 0x0FFF_FFFF).wrapping_mul(3);
        a.push(va);
        b.push(vb);
    }
    (a, b)
}

/// Deterministic CPU reference for `vadd`: `a[i] + b[i]`.
pub fn cpu_vadd_u32(a: &[u32], b: &[u32]) -> Vec<u32> {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(x, y)| x.wrapping_add(*y)).collect()
}

/// Deterministic signed inputs for `reduce` (mix of negative, zero, positive).
pub fn make_reduce_inputs(len: usize, seed: u32) -> Vec<i32> {
    let mut s = seed ^ 0x85EB_CA6B;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        let raw = (next_rng(&mut s) >> 16) as i32;
        out.push(raw - 32768);
    }
    out
}

/// Deterministic CPU reference for `reduce` (`sum`, `min`, `max`).
pub fn cpu_reduce(vals: &[i32]) -> ReduceResult {
    let mut sum = 0i32;
    let mut min = i32::MAX;
    let mut max = i32::MIN;
    for &v in vals {
        sum = sum.wrapping_add(v);
        min = min.min(v);
        max = max.max(v);
    }
    ReduceResult { sum, min, max }
}

/// Deterministic `f32` inputs for `matmul` (`A[M x K]`, `B[K x N]`), exact in
/// 32-bit float (small quarter-integer values so sums up to `K` are bit-exact).
pub fn make_matmul_inputs(m: u32, n: u32, k: u32, seed: u32) -> (Vec<f32>, Vec<f32>) {
    let mut s = seed ^ 0xC2B2_AE35;
    let mut a = Vec::with_capacity((m * k) as usize);
    let mut b = Vec::with_capacity((k * n) as usize);
    for _ in 0..(m * k) {
        let v = ((next_rng(&mut s) % 17) as i32 - 8) as f32 * 0.25;
        a.push(v);
    }
    for _ in 0..(k * n) {
        let v = ((next_rng(&mut s) % 17) as i32 - 8) as f32 * 0.25;
        b.push(v);
    }
    (a, b)
}

/// Deterministic CPU reference for row-major `C[M x N] = A[M x K] * B[K x N]`.
pub fn cpu_matmul_f32(a: &[f32], b: &[f32], m: u32, n: u32, k: u32) -> Vec<f32> {
    assert_eq!(a.len(), (m * k) as usize);
    assert_eq!(b.len(), (k * n) as usize);
    let mut c = vec![0.0f32; (m * n) as usize];
    for r in 0..m as usize {
        for col in 0..n as usize {
            let mut acc = 0.0f32;
            for kk in 0..k as usize {
                acc += a[r * k as usize + kk] * b[kk * n as usize + col];
            }
            c[r * n as usize + col] = acc;
        }
    }
    c
}

fn declare_ssbo_params(b: &mut Builder, field_tys: &[Word], binding: u32) -> (Word, Word) {
    let s = b.type_struct(field_tys.to_vec());
    b.decorate(s, Decoration::Block, vec![]);
    for (idx, _) in field_tys.iter().enumerate() {
        b.member_decorate(
            s,
            idx as u32,
            Decoration::Offset,
            vec![rspirv::dr::Operand::LiteralBit32((idx as u32) * 4)],
        );
    }
    let ptr = b.type_pointer(None, StorageClass::StorageBuffer, s);
    let var = b.variable(ptr, None, StorageClass::StorageBuffer, None);
    b.decorate(var, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(var, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(binding)]);
    (s, var)
}

fn declare_ssbo_array(b: &mut Builder, elem_ty: Word, binding: u32) -> (Word, Word) {
    let rt = b.type_runtime_array(elem_ty);
    b.decorate(rt, Decoration::ArrayStride, vec![rspirv::dr::Operand::LiteralBit32(4)]);
    let s = b.type_struct(vec![rt]);
    b.decorate(s, Decoration::Block, vec![]);
    b.member_decorate(s, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let ptr = b.type_pointer(None, StorageClass::StorageBuffer, s);
    let var = b.variable(ptr, None, StorageClass::StorageBuffer, None);
    b.decorate(var, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(var, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(binding)]);
    (s, var)
}

fn declare_builtin_vec3_u32(b: &mut Builder, u32_ty: Word, builtin: BuiltIn) -> (Word, Word) {
    let v3u = b.type_vector(u32_ty, 3);
    let p_in = b.type_pointer(None, StorageClass::Input, v3u);
    let var = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(var, Decoration::BuiltIn, vec![rspirv::dr::Operand::BuiltIn(builtin)]);
    (v3u, var)
}

fn emit_spirv_bytes(b: Builder) -> Vec<u8> {
    words_to_bytes(&b.module().assemble())
}

/// Vector add SPIR-V (`local_size = [local_size_x, 1, 1]`):
/// - binding 0: `Params { len: u32, guard_words: u32 }`
/// - binding 1: `A[]` (`u32`, guarded)
/// - binding 2: `B[]` (`u32`, guarded)
/// - binding 3: `Out[]` (`u32`, guarded)
pub fn build_vadd_spv(local_size_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);

    let (_ps, params) = declare_ssbo_params(&mut b, &[u32_ty, u32_ty], 0);
    let (_sa, buf_a) = declare_ssbo_array(&mut b, u32_ty, 1);
    let (_sb, buf_b) = declare_ssbo_array(&mut b, u32_ty, 2);
    let (_so, buf_o) = declare_ssbo_array(&mut b, u32_ty, 3);

    let (v3, gid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::GlobalInvocationId);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    let entry = b.begin_block(None).unwrap();
    let _ = entry;
    let gid_vec = b.load(v3, None, gid_var, None, vec![]).unwrap();
    let gid = b.composite_extract(u32_ty, None, gid_vec, vec![0]).unwrap();
    let len_ptr = b.access_chain(p_ssbo_u32, None, params, vec![c0]).unwrap();
    let len = b.load(u32_ty, None, len_ptr, None, vec![]).unwrap();
    let guard_ptr = b.access_chain(p_ssbo_u32, None, params, vec![c1]).unwrap();
    let guard = b.load(u32_ty, None, guard_ptr, None, vec![]).unwrap();

    let in_bounds = b.u_less_than(bool_ty, None, gid, len).unwrap();
    let then_blk = b.id();
    let merge_blk = b.id();
    b.selection_merge(merge_blk, SelectionControl::NONE).unwrap();
    b.branch_conditional(in_bounds, then_blk, merge_blk, vec![]).unwrap();

    b.begin_block(Some(then_blk)).unwrap();
    let idx = b.i_add(u32_ty, None, gid, guard).unwrap();
    let pa = b.access_chain(p_ssbo_u32, None, buf_a, vec![c0, idx]).unwrap();
    let pb = b.access_chain(p_ssbo_u32, None, buf_b, vec![c0, idx]).unwrap();
    let po = b.access_chain(p_ssbo_u32, None, buf_o, vec![c0, idx]).unwrap();
    let va = b.load(u32_ty, None, pa, None, vec![]).unwrap();
    let vb = b.load(u32_ty, None, pb, None, vec![]).unwrap();
    let sum = b.i_add(u32_ty, None, va, vb).unwrap();
    b.store(po, sum, None, vec![]).unwrap();
    b.branch(merge_blk).unwrap();

    b.begin_block(Some(merge_blk)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![gid_var, params, buf_a, buf_b, buf_o],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_size_x, 1, 1]);
    emit_spirv_bytes(b)
}

/// Multi-workgroup parallel reduction (`local_size = [local_size_x, 1, 1]`,
/// `local_size_x` power of 2):
/// - binding 0: `Params { len: u32, guard_words: u32 }`
/// - binding 1: `In[]` (`i32`, guarded)
/// - binding 2: `Out[]` (`i32`, 3 elements `[sum, min, max]`, pre-initialized
///   to `[0, i32::MAX, i32::MIN]`, wrapped in guards)
///
/// Uses `Workgroup` shared memory tree reduction + `OpControlBarrier` inside
/// a structured loop, then lane 0 reduces across workgroups with storage
/// `OpAtomicIAdd`, `OpAtomicSMin`, `OpAtomicSMax`.
pub fn build_reduce_spv(local_size_x: u32) -> Vec<u8> {
    assert!(local_size_x.is_power_of_two() && local_size_x >= 2);
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let v3u = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let p_ssbo_i32 = b.type_pointer(None, StorageClass::StorageBuffer, i32_ty);
    let p_wg_i32 = b.type_pointer(None, StorageClass::Workgroup, i32_ty);

    let (_ps, params) = declare_ssbo_params(&mut b, &[u32_ty, u32_ty], 0);
    let (_si, buf_in) = declare_ssbo_array(&mut b, i32_ty, 1);
    let (_so, buf_out) = declare_ssbo_array(&mut b, i32_ty, 2);

    let c_wg_len = b.constant_bit32(u32_ty, local_size_x);
    let arr_ty = b.type_array(i32_ty, c_wg_len);
    let p_wg_arr = b.type_pointer(None, StorageClass::Workgroup, arr_ty);
    let s_sum = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);
    let s_min = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);
    let s_max = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);

    let (_, gid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::GlobalInvocationId);
    let (_, lid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::LocalInvocationId);

    let c0_u = b.constant_bit32(u32_ty, 0);
    let c1_u = b.constant_bit32(u32_ty, 1);
    let c2_u = b.constant_bit32(u32_ty, 2);
    let c0_i = b.constant_bit32(i32_ty, 0);
    let cmax_i = b.constant_bit32(i32_ty, i32::MAX as u32);
    let cmin_i = b.constant_bit32(i32_ty, i32::MIN as u32);
    let c_init_stride = b.constant_bit32(u32_ty, local_size_x / 2);
    let c_wg_scope = b.constant_bit32(u32_ty, Scope::Workgroup as u32);
    let c_dev_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_wg_sem = b.constant_bit32(
        u32_ty,
        (MemorySemantics::ACQUIRE_RELEASE | MemorySemantics::WORKGROUP_MEMORY).bits(),
    );
    let c_atom_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    let entry = b.begin_block(None).unwrap();

    let gid_vec = b.load(v3u, None, gid_var, None, vec![]).unwrap();
    let gid = b.composite_extract(u32_ty, None, gid_vec, vec![0]).unwrap();
    let lid_vec = b.load(v3u, None, lid_var, None, vec![]).unwrap();
    let lid = b.composite_extract(u32_ty, None, lid_vec, vec![0]).unwrap();

    let p_len = b.access_chain(p_ssbo_u32, None, params, vec![c0_u]).unwrap();
    let len = b.load(u32_ty, None, p_len, None, vec![]).unwrap();
    let p_guard = b.access_chain(p_ssbo_u32, None, params, vec![c1_u]).unwrap();
    let guard = b.load(u32_ty, None, p_guard, None, vec![]).unwrap();

    // Load input or identity outside bounds.
    let in_bounds = b.u_less_than(bool_ty, None, gid, len).unwrap();
    let b_then = b.id();
    let b_else = b.id();
    let b_after_load = b.id();
    b.selection_merge(b_after_load, SelectionControl::NONE).unwrap();
    b.branch_conditional(in_bounds, b_then, b_else, vec![]).unwrap();

    b.begin_block(Some(b_then)).unwrap();
    let in_idx = b.i_add(u32_ty, None, gid, guard).unwrap();
    let p_in = b.access_chain(p_ssbo_i32, None, buf_in, vec![c0_u, in_idx]).unwrap();
    let v_in = b.load(i32_ty, None, p_in, None, vec![]).unwrap();
    b.branch(b_after_load).unwrap();

    b.begin_block(Some(b_else)).unwrap();
    b.branch(b_after_load).unwrap();

    b.begin_block(Some(b_after_load)).unwrap();
    let init_sum = b.phi(i32_ty, None, vec![(v_in, b_then), (c0_i, b_else)]).unwrap();
    let init_min = b.phi(i32_ty, None, vec![(v_in, b_then), (cmax_i, b_else)]).unwrap();
    let init_max = b.phi(i32_ty, None, vec![(v_in, b_then), (cmin_i, b_else)]).unwrap();

    let p_s_sum = b.access_chain(p_wg_i32, None, s_sum, vec![lid]).unwrap();
    let p_s_min = b.access_chain(p_wg_i32, None, s_min, vec![lid]).unwrap();
    let p_s_max = b.access_chain(p_wg_i32, None, s_max, vec![lid]).unwrap();
    b.store(p_s_sum, init_sum, None, vec![]).unwrap();
    b.store(p_s_min, init_min, None, vec![]).unwrap();
    b.store(p_s_max, init_max, None, vec![]).unwrap();
    b.control_barrier(c_wg_scope, c_wg_scope, c_wg_sem).unwrap();

    // Tree reduction loop: stride = local_size_x / 2; while (stride > 0) { ... stride >>= 1; }
    let l_head = b.id();
    let l_body = b.id();
    let l_if_then = b.id();
    let l_if_merge = b.id();
    let l_cont = b.id();
    let l_merge = b.id();
    b.branch(l_head).unwrap();

    b.begin_block(Some(l_head)).unwrap();
    let next_stride = b.id();
    let stride = b.phi(u32_ty, None, vec![(c_init_stride, b_after_load), (next_stride, l_cont)]).unwrap();
    let cond_loop = b.u_greater_than(bool_ty, None, stride, c0_u).unwrap();
    b.loop_merge(l_merge, l_cont, LoopControl::NONE, vec![]).unwrap();
    b.branch_conditional(cond_loop, l_body, l_merge, vec![]).unwrap();

    b.begin_block(Some(l_body)).unwrap();
    let active = b.u_less_than(bool_ty, None, lid, stride).unwrap();
    b.selection_merge(l_if_merge, SelectionControl::NONE).unwrap();
    b.branch_conditional(active, l_if_then, l_if_merge, vec![]).unwrap();

    b.begin_block(Some(l_if_then)).unwrap();
    let partner = b.i_add(u32_ty, None, lid, stride).unwrap();
    let pa_sum = b.access_chain(p_wg_i32, None, s_sum, vec![partner]).unwrap();
    let va_sum = b.load(i32_ty, None, pa_sum, None, vec![]).unwrap();
    let cur_sum = b.load(i32_ty, None, p_s_sum, None, vec![]).unwrap();
    let new_sum = b.i_add(i32_ty, None, cur_sum, va_sum).unwrap();
    b.store(p_s_sum, new_sum, None, vec![]).unwrap();

    let pa_min = b.access_chain(p_wg_i32, None, s_min, vec![partner]).unwrap();
    let va_min = b.load(i32_ty, None, pa_min, None, vec![]).unwrap();
    let cur_min = b.load(i32_ty, None, p_s_min, None, vec![]).unwrap();
    let lt_min = b.s_less_than(bool_ty, None, va_min, cur_min).unwrap();
    let new_min = b.select(i32_ty, None, lt_min, va_min, cur_min).unwrap();
    b.store(p_s_min, new_min, None, vec![]).unwrap();

    let pa_max = b.access_chain(p_wg_i32, None, s_max, vec![partner]).unwrap();
    let va_max = b.load(i32_ty, None, pa_max, None, vec![]).unwrap();
    let cur_max = b.load(i32_ty, None, p_s_max, None, vec![]).unwrap();
    let gt_max = b.s_greater_than(bool_ty, None, va_max, cur_max).unwrap();
    let new_max = b.select(i32_ty, None, gt_max, va_max, cur_max).unwrap();
    b.store(p_s_max, new_max, None, vec![]).unwrap();
    b.branch(l_if_merge).unwrap();

    b.begin_block(Some(l_if_merge)).unwrap();
    // Uniform barrier after every tree stage before reading updated slot 0..stride/2.
    b.control_barrier(c_wg_scope, c_wg_scope, c_wg_sem).unwrap();
    b.branch(l_cont).unwrap();

    b.begin_block(Some(l_cont)).unwrap();
    b.shift_right_logical(u32_ty, Some(next_stride), stride, c1_u).unwrap();
    b.branch(l_head).unwrap();

    b.begin_block(Some(l_merge)).unwrap();
    let is_zero = b.i_equal(bool_ty, None, lid, c0_u).unwrap();
    let wg_emit = b.id();
    let wg_done = b.id();
    b.selection_merge(wg_done, SelectionControl::NONE).unwrap();
    b.branch_conditional(is_zero, wg_emit, wg_done, vec![]).unwrap();

    b.begin_block(Some(wg_emit)).unwrap();
    let wg_sum = b.load(i32_ty, None, p_s_sum, None, vec![]).unwrap();
    let wg_min = b.load(i32_ty, None, p_s_min, None, vec![]).unwrap();
    let wg_max = b.load(i32_ty, None, p_s_max, None, vec![]).unwrap();
    let o0 = b.i_add(u32_ty, None, guard, c0_u).unwrap();
    let o1 = b.i_add(u32_ty, None, guard, c1_u).unwrap();
    let o2 = b.i_add(u32_ty, None, guard, c2_u).unwrap();
    let p_out_sum = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, o0]).unwrap();
    let p_out_min = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, o1]).unwrap();
    let p_out_max = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, o2]).unwrap();
    let _ = b.atomic_i_add(i32_ty, None, p_out_sum, c_dev_scope, c_atom_sem, wg_sum).unwrap();
    let _ = b.atomic_s_min(i32_ty, None, p_out_min, c_dev_scope, c_atom_sem, wg_min).unwrap();
    let _ = b.atomic_s_max(i32_ty, None, p_out_max, c_dev_scope, c_atom_sem, wg_max).unwrap();
    b.branch(wg_done).unwrap();

    b.begin_block(Some(wg_done)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    let _ = entry;
    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![gid_var, lid_var, params, buf_in, buf_out],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_size_x, 1, 1]);
    emit_spirv_bytes(b)
}

/// Shared-memory tiled matrix multiply (`C[M x N] = A[M x K] * B[K x N]`,
/// `local_size = [tile, tile, 1]`):
/// - binding 0: `Params { m: u32, n: u32, k: u32, guard_words: u32 }`
/// - binding 1: `A[]` (`f32`, guarded)
/// - binding 2: `B[]` (`f32`, guarded)
/// - binding 3: `C[]` (`f32`, guarded)
pub fn build_matmul_tiled_spv(tile: u32) -> Vec<u8> {
    assert!(tile >= 2);
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let v3u = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let p_ssbo_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_ty);
    let p_wg_f32 = b.type_pointer(None, StorageClass::Workgroup, f32_ty);

    let (_ps, params) = declare_ssbo_params(&mut b, &[u32_ty, u32_ty, u32_ty, u32_ty], 0);
    let (_sa, buf_a) = declare_ssbo_array(&mut b, f32_ty, 1);
    let (_sb, buf_b) = declare_ssbo_array(&mut b, f32_ty, 2);
    let (_sc, buf_c) = declare_ssbo_array(&mut b, f32_ty, 3);

    let tile_sq = b.constant_bit32(u32_ty, tile * tile);
    let wg_arr_ty = b.type_array(f32_ty, tile_sq);
    let p_wg_arr = b.type_pointer(None, StorageClass::Workgroup, wg_arr_ty);
    let tile_a = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);
    let tile_b = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);

    let (_, gid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::GlobalInvocationId);
    let (_, lid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::LocalInvocationId);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c_tile = b.constant_bit32(u32_ty, tile);
    let c_tile_m1 = b.constant_bit32(u32_ty, tile - 1);
    let f0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let c_wg_scope = b.constant_bit32(u32_ty, Scope::Workgroup as u32);
    let c_wg_sem = b.constant_bit32(
        u32_ty,
        (MemorySemantics::ACQUIRE_RELEASE | MemorySemantics::WORKGROUP_MEMORY).bits(),
    );

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    let entry = b.begin_block(None).unwrap();

    let gid_v = b.load(v3u, None, gid_var, None, vec![]).unwrap();
    let col = b.composite_extract(u32_ty, None, gid_v, vec![0]).unwrap();
    let row = b.composite_extract(u32_ty, None, gid_v, vec![1]).unwrap();
    let lid_v = b.load(v3u, None, lid_var, None, vec![]).unwrap();
    let lx = b.composite_extract(u32_ty, None, lid_v, vec![0]).unwrap();
    let ly = b.composite_extract(u32_ty, None, lid_v, vec![1]).unwrap();

    let p_m = b.access_chain(p_ssbo_u32, None, params, vec![c0]).unwrap();
    let m = b.load(u32_ty, None, p_m, None, vec![]).unwrap();
    let p_n = b.access_chain(p_ssbo_u32, None, params, vec![c1]).unwrap();
    let n = b.load(u32_ty, None, p_n, None, vec![]).unwrap();
    let p_k = b.access_chain(p_ssbo_u32, None, params, vec![c2]).unwrap();
    let k = b.load(u32_ty, None, p_k, None, vec![]).unwrap();
    let p_g = b.access_chain(p_ssbo_u32, None, params, vec![c3]).unwrap();
    let guard = b.load(u32_ty, None, p_g, None, vec![]).unwrap();

    let k_plus = b.i_add(u32_ty, None, k, c_tile_m1).unwrap();
    let num_tiles = b.u_div(u32_ty, None, k_plus, c_tile).unwrap();
    let row_ok = b.u_less_than(bool_ty, None, row, m).unwrap();
    let col_ok = b.u_less_than(bool_ty, None, col, n).unwrap();

    // Shared indices for storing tile[ly * tile + lx]
    let ly_tile = b.i_mul(u32_ty, None, ly, c_tile).unwrap();
    let l_idx = b.i_add(u32_ty, None, ly_tile, lx).unwrap();
    let p_ta_write = b.access_chain(p_wg_f32, None, tile_a, vec![l_idx]).unwrap();
    let p_tb_write = b.access_chain(p_wg_f32, None, tile_b, vec![l_idx]).unwrap();

    // Outer K-tile loop
    let t_head = b.id();
    let t_body = b.id();
    let t_cont = b.id();
    let t_merge = b.id();
    b.branch(t_head).unwrap();

    b.begin_block(Some(t_head)).unwrap();
    let next_t = b.id();
    let next_acc = b.id();
    let t_phi = b.phi(u32_ty, None, vec![(c0, entry), (next_t, t_cont)]).unwrap();
    let acc_phi = b.phi(f32_ty, None, vec![(f0, entry), (next_acc, t_cont)]).unwrap();
    let t_cond = b.u_less_than(bool_ty, None, t_phi, num_tiles).unwrap();
    b.loop_merge(t_merge, t_cont, LoopControl::NONE, vec![]).unwrap();
    b.branch_conditional(t_cond, t_body, t_merge, vec![]).unwrap();

    b.begin_block(Some(t_body)).unwrap();
    let t_base = b.i_mul(u32_ty, None, t_phi, c_tile).unwrap();

    // Load A[row, t_base + lx]
    let a_col = b.i_add(u32_ty, None, t_base, lx).unwrap();
    let acol_ok = b.u_less_than(bool_ty, None, a_col, k).unwrap();
    let a_in = b.logical_and(bool_ty, None, row_ok, acol_ok).unwrap();
    let a_then = b.id();
    let a_else = b.id();
    let a_done = b.id();
    b.selection_merge(a_done, SelectionControl::NONE).unwrap();
    b.branch_conditional(a_in, a_then, a_else, vec![]).unwrap();

    b.begin_block(Some(a_then)).unwrap();
    let rk = b.i_mul(u32_ty, None, row, k).unwrap();
    let ra_off = b.i_add(u32_ty, None, rk, a_col).unwrap();
    let a_idx = b.i_add(u32_ty, None, ra_off, guard).unwrap();
    let pa = b.access_chain(p_ssbo_f32, None, buf_a, vec![c0, a_idx]).unwrap();
    let va = b.load(f32_ty, None, pa, None, vec![]).unwrap();
    b.branch(a_done).unwrap();

    b.begin_block(Some(a_else)).unwrap();
    b.branch(a_done).unwrap();

    b.begin_block(Some(a_done)).unwrap();
    let a_val = b.phi(f32_ty, None, vec![(va, a_then), (f0, a_else)]).unwrap();
    b.store(p_ta_write, a_val, None, vec![]).unwrap();

    // Load B[t_base + ly, col]
    let b_row = b.i_add(u32_ty, None, t_base, ly).unwrap();
    let brow_ok = b.u_less_than(bool_ty, None, b_row, k).unwrap();
    let b_in = b.logical_and(bool_ty, None, brow_ok, col_ok).unwrap();
    let b_then = b.id();
    let b_else = b.id();
    let b_done = b.id();
    b.selection_merge(b_done, SelectionControl::NONE).unwrap();
    b.branch_conditional(b_in, b_then, b_else, vec![]).unwrap();

    b.begin_block(Some(b_then)).unwrap();
    let brn = b.i_mul(u32_ty, None, b_row, n).unwrap();
    let rb_off = b.i_add(u32_ty, None, brn, col).unwrap();
    let b_idx = b.i_add(u32_ty, None, rb_off, guard).unwrap();
    let pb = b.access_chain(p_ssbo_f32, None, buf_b, vec![c0, b_idx]).unwrap();
    let vb = b.load(f32_ty, None, pb, None, vec![]).unwrap();
    b.branch(b_done).unwrap();

    b.begin_block(Some(b_else)).unwrap();
    b.branch(b_done).unwrap();

    b.begin_block(Some(b_done)).unwrap();
    let b_val = b.phi(f32_ty, None, vec![(vb, b_then), (f0, b_else)]).unwrap();
    b.store(p_tb_write, b_val, None, vec![]).unwrap();
    b.control_barrier(c_wg_scope, c_wg_scope, c_wg_sem).unwrap();

    // Inner loop kk = 0..tile
    let k_head = b.id();
    let k_body = b.id();
    let k_cont = b.id();
    let k_merge = b.id();
    b.branch(k_head).unwrap();

    b.begin_block(Some(k_head)).unwrap();
    let next_kk = b.id();
    let inner_next_acc = b.id();
    let kk_phi = b.phi(u32_ty, None, vec![(c0, b_done), (next_kk, k_cont)]).unwrap();
    let k_acc = b.phi(f32_ty, None, vec![(acc_phi, b_done), (inner_next_acc, k_cont)]).unwrap();
    let k_cond = b.u_less_than(bool_ty, None, kk_phi, c_tile).unwrap();
    b.loop_merge(k_merge, k_cont, LoopControl::NONE, vec![]).unwrap();
    b.branch_conditional(k_cond, k_body, k_merge, vec![]).unwrap();

    b.begin_block(Some(k_body)).unwrap();
    let ta_idx = b.i_add(u32_ty, None, ly_tile, kk_phi).unwrap();
    let p_ta = b.access_chain(p_wg_f32, None, tile_a, vec![ta_idx]).unwrap();
    let ta_v = b.load(f32_ty, None, p_ta, None, vec![]).unwrap();
    let kk_tile = b.i_mul(u32_ty, None, kk_phi, c_tile).unwrap();
    let tb_idx = b.i_add(u32_ty, None, kk_tile, lx).unwrap();
    let p_tb = b.access_chain(p_wg_f32, None, tile_b, vec![tb_idx]).unwrap();
    let tb_v = b.load(f32_ty, None, p_tb, None, vec![]).unwrap();
    let prod = b.f_mul(f32_ty, None, ta_v, tb_v).unwrap();
    b.f_add(f32_ty, Some(inner_next_acc), k_acc, prod).unwrap();
    b.branch(k_cont).unwrap();

    b.begin_block(Some(k_cont)).unwrap();
    b.i_add(u32_ty, Some(next_kk), kk_phi, c1).unwrap();
    b.branch(k_head).unwrap();

    b.begin_block(Some(k_merge)).unwrap();
    b.control_barrier(c_wg_scope, c_wg_scope, c_wg_sem).unwrap();
    b.f_add(f32_ty, Some(next_acc), k_acc, f0).unwrap();
    b.branch(t_cont).unwrap();

    b.begin_block(Some(t_cont)).unwrap();
    b.i_add(u32_ty, Some(next_t), t_phi, c1).unwrap();
    b.branch(t_head).unwrap();

    // Write output if in bounds.
    b.begin_block(Some(t_merge)).unwrap();
    let out_ok = b.logical_and(bool_ty, None, row_ok, col_ok).unwrap();
    let w_then = b.id();
    let w_done = b.id();
    b.selection_merge(w_done, SelectionControl::NONE).unwrap();
    b.branch_conditional(out_ok, w_then, w_done, vec![]).unwrap();

    b.begin_block(Some(w_then)).unwrap();
    let rn = b.i_mul(u32_ty, None, row, n).unwrap();
    let c_off = b.i_add(u32_ty, None, rn, col).unwrap();
    let c_idx = b.i_add(u32_ty, None, c_off, guard).unwrap();
    let pc = b.access_chain(p_ssbo_f32, None, buf_c, vec![c0, c_idx]).unwrap();
    b.store(pc, acc_phi, None, vec![]).unwrap();
    b.branch(w_done).unwrap();

    b.begin_block(Some(w_done)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![gid_var, lid_var, params, buf_a, buf_b, buf_c],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [tile, tile, 1]);
    emit_spirv_bytes(b)
}

/// Exercises storage AND workgroup atomics: `AtomicIAdd`, `AtomicSMin`,
/// `AtomicSMax`, `AtomicExchange`, and `AtomicCompareExchange` across multiple
/// invocations and workgroups (`local_size = [local_size_x, 1, 1]`).
///
/// Binding 0 (`Out[]`, `i32`, 16 words, caller initializes slots 0..7):
/// - slot 0: storage `AtomicIAdd` (+1 per invocation -> initial + N)
/// - slot 1: storage `AtomicSMin` (with `-(gid + 10)`)
/// - slot 2: storage `AtomicSMax` (with `gid + 100`)
/// - slot 3: storage `AtomicExchange` (if `gid == N - 1` -> `777`, else leaves or swaps conditionally; only `gid == 0` exchanges `0 -> 555` -> old = 0 recorded at slot 6)
/// - slot 4: storage `AtomicCompareExchange` (`expected = 10` -> `desired = 200 + gid`, winner's old stored to slot 7? actually slot 4 becomes `200 + winner`, and winner writes `1` into slot 7 via `if old == 10`)
/// - slot 5: workgroup `AtomicCompareExchange` + `AtomicIAdd` + `AtomicSMin` + `AtomicSMax` + `AtomicExchange` aggregated back to slot 5 (on `wg == 0 && lid == 0`)
pub fn build_atomics_cas_spv(local_size_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let v3u = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);
    let p_ssbo_i32 = b.type_pointer(None, StorageClass::StorageBuffer, i32_ty);
    let p_wg_i32 = b.type_pointer(None, StorageClass::Workgroup, i32_ty);

    let (_so, buf_out) = declare_ssbo_array(&mut b, i32_ty, 0);
    let c_wg_len = b.constant_bit32(u32_ty, 4);
    let wg_arr_ty = b.type_array(i32_ty, c_wg_len);
    let p_wg_arr = b.type_pointer(None, StorageClass::Workgroup, wg_arr_ty);
    let s_arr = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);

    let (_, gid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::GlobalInvocationId);
    let (_, lid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::LocalInvocationId);
    let (_, wid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::WorkgroupId);

    let c0_u = b.constant_bit32(u32_ty, 0);
    let c1_u = b.constant_bit32(u32_ty, 1);
    let c2_u = b.constant_bit32(u32_ty, 2);
    let c3_u = b.constant_bit32(u32_ty, 3);
    let c4_u = b.constant_bit32(u32_ty, 4);
    let c5_u = b.constant_bit32(u32_ty, 5);
    let c6_u = b.constant_bit32(u32_ty, 6);
    let c7_u = b.constant_bit32(u32_ty, 7);
    let c8_u = b.constant_bit32(u32_ty, 8);
    let c0_i = b.constant_bit32(i32_ty, 0);
    let c1_i = b.constant_bit32(i32_ty, 1);
    let c10_i = b.constant_bit32(i32_ty, 10);
    let c100_i = b.constant_bit32(i32_ty, 100);
    let c200_i = b.constant_bit32(i32_ty, 200);
    let c555_i = b.constant_bit32(i32_ty, 555);
    let c999_i = b.constant_bit32(i32_ty, 999);
    let c_wg_scope = b.constant_bit32(u32_ty, Scope::Workgroup as u32);
    let c_dev_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_wg_sem = b.constant_bit32(
        u32_ty,
        (MemorySemantics::ACQUIRE_RELEASE | MemorySemantics::WORKGROUP_MEMORY).bits(),
    );
    let c_none_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let gid_v = b.load(v3u, None, gid_var, None, vec![]).unwrap();
    let gid_u = b.composite_extract(u32_ty, None, gid_v, vec![0]).unwrap();
    let gid_i = b.bitcast(i32_ty, None, gid_u).unwrap();
    let lid_v = b.load(v3u, None, lid_var, None, vec![]).unwrap();
    let lid_u = b.composite_extract(u32_ty, None, lid_v, vec![0]).unwrap();
    let lid_i = b.bitcast(i32_ty, None, lid_u).unwrap();
    let wid_v = b.load(v3u, None, wid_var, None, vec![]).unwrap();
    let wid_u = b.composite_extract(u32_ty, None, wid_v, vec![0]).unwrap();

    // Storage AtomicIAdd/SMin/SMax on slots 0..2
    let p0 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c0_u]).unwrap();
    let _ = b.atomic_i_add(i32_ty, None, p0, c_dev_scope, c_none_sem, c1_i).unwrap();

    let t_p10 = b.i_add(i32_ty, None, gid_i, c10_i).unwrap();
    let neg_v = b.s_negate(i32_ty, None, t_p10).unwrap();
    let p1 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c1_u]).unwrap();
    let _ = b.atomic_s_min(i32_ty, None, p1, c_dev_scope, c_none_sem, neg_v).unwrap();

    let pos_v = b.i_add(i32_ty, None, gid_i, c100_i).unwrap();
    let p2 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c2_u]).unwrap();
    let _ = b.atomic_s_max(i32_ty, None, p2, c_dev_scope, c_none_sem, pos_v).unwrap();

    // Slot 4: storage AtomicCompareExchange(expected=10, desired=200). Count winners in slot 7.
    let p4 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c4_u]).unwrap();
    let g_cas_old = b
        .atomic_compare_exchange(i32_ty, None, p4, c_dev_scope, c_none_sem, c_none_sem, c200_i, c10_i)
        .unwrap();
    let won_g_cas = b.i_equal(bool_ty, None, g_cas_old, c10_i).unwrap();
    let b_gc_then = b.id();
    let b_gc_done = b.id();
    b.selection_merge(b_gc_done, SelectionControl::NONE).unwrap();
    b.branch_conditional(won_g_cas, b_gc_then, b_gc_done, vec![]).unwrap();
    b.begin_block(Some(b_gc_then)).unwrap();
    let p7 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c7_u]).unwrap();
    let _ = b.atomic_i_add(i32_ty, None, p7, c_dev_scope, c_none_sem, c1_i).unwrap();
    b.branch(b_gc_done).unwrap();
    b.begin_block(Some(b_gc_done)).unwrap();

    // Lid == 0 initializes workgroup s_arr[0..4] = [0, 1000, -1000, 10].
    let is_lid0 = b.i_equal(bool_ty, None, lid_u, c0_u).unwrap();
    let b_init = b.id();
    let b_after_init = b.id();
    b.selection_merge(b_after_init, SelectionControl::NONE).unwrap();
    b.branch_conditional(is_lid0, b_init, b_after_init, vec![]).unwrap();
    b.begin_block(Some(b_init)).unwrap();
    let sw0 = b.access_chain(p_wg_i32, None, s_arr, vec![c0_u]).unwrap();
    let sw1 = b.access_chain(p_wg_i32, None, s_arr, vec![c1_u]).unwrap();
    let sw2 = b.access_chain(p_wg_i32, None, s_arr, vec![c2_u]).unwrap();
    let sw3 = b.access_chain(p_wg_i32, None, s_arr, vec![c3_u]).unwrap();
    b.store(sw0, c0_i, None, vec![]).unwrap();
    b.store(sw1, c999_i, None, vec![]).unwrap();
    let neg999 = b.s_negate(i32_ty, None, c999_i).unwrap();
    b.store(sw2, neg999, None, vec![]).unwrap();
    b.store(sw3, c10_i, None, vec![]).unwrap();
    b.branch(b_after_init).unwrap();
    b.begin_block(Some(b_after_init)).unwrap();
    b.control_barrier(c_wg_scope, c_wg_scope, c_wg_sem).unwrap();

    // Workgroup atomics: add(1), smin(lid), smax(lid), cas(10 -> 77).
    let sw0_b = b.access_chain(p_wg_i32, None, s_arr, vec![c0_u]).unwrap();
    let sw1_b = b.access_chain(p_wg_i32, None, s_arr, vec![c1_u]).unwrap();
    let sw2_b = b.access_chain(p_wg_i32, None, s_arr, vec![c2_u]).unwrap();
    let sw3_b = b.access_chain(p_wg_i32, None, s_arr, vec![c3_u]).unwrap();
    let _ = b.atomic_i_add(i32_ty, None, sw0_b, c_wg_scope, c_none_sem, c1_i).unwrap();
    let _ = b.atomic_s_min(i32_ty, None, sw1_b, c_wg_scope, c_none_sem, lid_i).unwrap();
    let _ = b.atomic_s_max(i32_ty, None, sw2_b, c_wg_scope, c_none_sem, lid_i).unwrap();
    let wg_cas_old = b
        .atomic_compare_exchange(i32_ty, None, sw3_b, c_wg_scope, c_none_sem, c_none_sem, c100_i, c10_i)
        .unwrap();
    let won_wg = b.i_equal(bool_ty, None, wg_cas_old, c10_i).unwrap();
    let b_wc_then = b.id();
    let b_wc_done = b.id();
    b.selection_merge(b_wc_done, SelectionControl::NONE).unwrap();
    b.branch_conditional(won_wg, b_wc_then, b_wc_done, vec![]).unwrap();
    b.begin_block(Some(b_wc_then)).unwrap();
    let _ = b.atomic_i_add(i32_ty, None, sw0_b, c_wg_scope, c_none_sem, c10_i).unwrap();
    b.branch(b_wc_done).unwrap();
    b.begin_block(Some(b_wc_done)).unwrap();
    b.control_barrier(c_wg_scope, c_wg_scope, c_wg_sem).unwrap();

    // Group 0 lane 0 also tests storage AtomicExchange (slot 3: 42 -> 555, stores old into slot 6)
    // and copies workgroup sum + cas + exchange result into slots 5 and 8.
    let is_wg0 = b.i_equal(bool_ty, None, wid_u, c0_u).unwrap();
    let is_g0 = b.logical_and(bool_ty, None, is_wg0, is_lid0).unwrap();
    let b_ex = b.id();
    let b_end = b.id();
    b.selection_merge(b_end, SelectionControl::NONE).unwrap();
    b.branch_conditional(is_g0, b_ex, b_end, vec![]).unwrap();

    b.begin_block(Some(b_ex)).unwrap();
    let p3 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c3_u]).unwrap();
    let old_ex = b.atomic_exchange(i32_ty, None, p3, c_dev_scope, c_none_sem, c555_i).unwrap();
    let p6 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c6_u]).unwrap();
    b.store(p6, old_ex, None, vec![]).unwrap();

    // Test workgroup AtomicExchange on s_arr[3] (100 -> 333)
    let wg_ex_old = b.atomic_exchange(i32_ty, None, sw3_b, c_wg_scope, c_none_sem, c200_i).unwrap();
    let v0 = b.load(i32_ty, None, sw0_b, None, vec![]).unwrap();
    let v1 = b.load(i32_ty, None, sw1_b, None, vec![]).unwrap();
    let v2 = b.load(i32_ty, None, sw2_b, None, vec![]).unwrap();
    let v3 = b.load(i32_ty, None, sw3_b, None, vec![]).unwrap();
    let s12 = b.i_add(i32_ty, None, v0, v1).unwrap();
    let s34 = b.i_add(i32_ty, None, v2, v3).unwrap();
    let wg_comb = b.i_add(i32_ty, None, s12, s34).unwrap();
    let p5 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c5_u]).unwrap();
    b.store(p5, wg_comb, None, vec![]).unwrap();
    let p8 = b.access_chain(p_ssbo_i32, None, buf_out, vec![c0_u, c8_u]).unwrap();
    b.store(p8, wg_ex_old, None, vec![]).unwrap();
    b.branch(b_end).unwrap();

    b.begin_block(Some(b_end)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![gid_var, lid_var, wid_var, buf_out],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_size_x, 1, 1]);
    emit_spirv_bytes(b)
}

/// Exercises `GroupNonUniform` subgroup operations (`Elect`, `All`, `Any`,
/// `AllEqual`, `Ballot`, `BroadcastFirst`, `IAdd` reduce, `ShuffleXor`) and writes
/// one summary struct (`8` words per invocation) to SSBO binding 0.
pub fn build_subgroup_ops_spv(local_size_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformVote);
    b.capability(Capability::GroupNonUniformArithmetic);
    b.capability(Capability::GroupNonUniformBallot);
    b.capability(Capability::GroupNonUniformShuffle);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let v3u = b.type_vector(u32_ty, 3);
    let v4u = b.type_vector(u32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);

    let (_so, buf_out) = declare_ssbo_array(&mut b, u32_ty, 0);
    let (_, gid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::GlobalInvocationId);

    let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
    let sg_lid_var = b.variable(p_in_u32, None, StorageClass::Input, None);
    b.decorate(
        sg_lid_var,
        Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::SubgroupLocalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c4 = b.constant_bit32(u32_ty, 4);
    let c5 = b.constant_bit32(u32_ty, 5);
    let c6 = b.constant_bit32(u32_ty, 6);
    let c7 = b.constant_bit32(u32_ty, 7);
    let c8 = b.constant_bit32(u32_ty, 8);
    let c42 = b.constant_bit32(u32_ty, 42);
    let c_true = b.constant_true(bool_ty);
    let c_sg_scope = b.constant_bit32(u32_ty, Scope::Subgroup as u32);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let gid_v = b.load(v3u, None, gid_var, None, vec![]).unwrap();
    let gid = b.composite_extract(u32_ty, None, gid_v, vec![0]).unwrap();
    let sg_lid = b.load(u32_ty, None, sg_lid_var, None, vec![]).unwrap();
    let base = b.i_mul(u32_ty, None, gid, c8).unwrap();

    let elect = b.group_non_uniform_elect(bool_ty, None, c_sg_scope).unwrap();
    let v_elect = b.select(u32_ty, None, elect, c1, c0).unwrap();
    let v_all = b.group_non_uniform_all(bool_ty, None, c_sg_scope, c_true).unwrap();
    let w_all = b.select(u32_ty, None, v_all, c1, c0).unwrap();
    let v_any = b.group_non_uniform_any(bool_ty, None, c_sg_scope, elect).unwrap();
    let w_any = b.select(u32_ty, None, v_any, c1, c0).unwrap();
    let v_eq = b.group_non_uniform_all_equal(bool_ty, None, c_sg_scope, c42).unwrap();
    let w_eq = b.select(u32_ty, None, v_eq, c1, c0).unwrap();

    let bal = b.group_non_uniform_ballot(v4u, None, c_sg_scope, c_true).unwrap();
    let bal0 = b.composite_extract(u32_ty, None, bal, vec![0]).unwrap();

    let val = b.i_add(u32_ty, None, sg_lid, c1).unwrap();
    let bfirst = b.group_non_uniform_broadcast_first(u32_ty, None, c_sg_scope, val).unwrap();
    let red_sum = b
        .group_non_uniform_i_add(u32_ty, None, c_sg_scope, GroupOperation::Reduce, val, None)
        .unwrap();
    let sxor = b.group_non_uniform_shuffle_xor(u32_ty, None, c_sg_scope, val, c0).unwrap();

    for (off, v) in [
        (c0, v_elect),
        (c1, w_all),
        (c2, w_any),
        (c3, w_eq),
        (c4, bal0),
        (c5, bfirst),
        (c6, red_sum),
        (c7, sxor),
    ] {
        let idx = b.i_add(u32_ty, None, base, off).unwrap();
        let ptr = b.access_chain(p_ssbo_u32, None, buf_out, vec![c0, idx]).unwrap();
        b.store(ptr, v, None, vec![]).unwrap();
    }

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![gid_var, sg_lid_var, buf_out],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_size_x, 1, 1]);
    emit_spirv_bytes(b)
}

/// Shader reading `BuiltIn::NumWorkgroups`, `WorkgroupId`, and `GlobalInvocationId`
/// to write `[num_wg.x, num_wg.y, num_wg.z, wg.x, wg.y]` per invocation to SSBO binding 0.
pub fn build_num_workgroups_spv(local_size_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let v3u = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);

    let (_so, buf_out) = declare_ssbo_array(&mut b, u32_ty, 0);
    let (_, gid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::GlobalInvocationId);
    let (_, wid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::WorkgroupId);
    let (_, nwg_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::NumWorkgroups);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c4 = b.constant_bit32(u32_ty, 4);
    let c5 = b.constant_bit32(u32_ty, 5);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let gid_v = b.load(v3u, None, gid_var, None, vec![]).unwrap();
    let gid = b.composite_extract(u32_ty, None, gid_v, vec![0]).unwrap();
    let wid_v = b.load(v3u, None, wid_var, None, vec![]).unwrap();
    let wx = b.composite_extract(u32_ty, None, wid_v, vec![0]).unwrap();
    let wy = b.composite_extract(u32_ty, None, wid_v, vec![1]).unwrap();
    let nwg_v = b.load(v3u, None, nwg_var, None, vec![]).unwrap();
    let nwx = b.composite_extract(u32_ty, None, nwg_v, vec![0]).unwrap();
    let nwy = b.composite_extract(u32_ty, None, nwg_v, vec![1]).unwrap();
    let nwz = b.composite_extract(u32_ty, None, nwg_v, vec![2]).unwrap();

    let base = b.i_mul(u32_ty, None, gid, c5).unwrap();
    for (off, val) in [(c0, nwx), (c1, nwy), (c2, nwz), (c3, wx), (c4, wy)] {
        let idx = b.i_add(u32_ty, None, base, off).unwrap();
        let ptr = b.access_chain(p_ssbo_u32, None, buf_out, vec![c0, idx]).unwrap();
        b.store(ptr, val, None, vec![]).unwrap();
    }

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![gid_var, wid_var, nwg_var, buf_out],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_size_x, 1, 1]);
    emit_spirv_bytes(b)
}

/// Vertex SPIR-V for the Phase 3G glyph-run instanced quad pipeline.
pub fn build_pipe_glyph_run_vert_spv() -> Vec<u8> {
    use rspirv::dr::Operand;
    use rspirv::spirv::Capability;

    let mut b = Builder::new();
    b.capability(Capability::DrawParameters);
    b.capability(Capability::Shader);
    b.extension("SPV_KHR_storage_buffer_storage_class");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let bool_t = b.type_bool();

    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_t);
    let inst_rec = b.type_struct([v4f, v4f, v4f]);
    b.member_decorate(inst_rec, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(inst_rec, 1, Decoration::Offset, [Operand::LiteralBit32(16)]);
    b.member_decorate(inst_rec, 2, Decoration::Offset, [Operand::LiteralBit32(32)]);
    let ptr_ssbo_rec = b.type_pointer(None, StorageClass::StorageBuffer, inst_rec);
    b.decorate(ptr_ssbo_rec, Decoration::ArrayStride, [Operand::LiteralBit32(48)]);
    let rt_rec = b.type_runtime_array(inst_rec);
    b.decorate(rt_rec, Decoration::ArrayStride, [Operand::LiteralBit32(48)]);
    let ssbo_st = b.type_struct([rt_rec]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo_st = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_v4 = b.type_pointer(None, StorageClass::StorageBuffer, v4f);

    let screen_st = b.type_struct([v2f]);
    b.decorate(screen_st, Decoration::Block, []);
    b.member_decorate(screen_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_uni_st = b.type_pointer(None, StorageClass::Uniform, screen_st);
    let ptr_uni_v2 = b.type_pointer(None, StorageClass::Uniform, v2f);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let ptr_out_v2 = b.type_pointer(None, StorageClass::Output, v2f);

    let c_i0 = b.constant_bit32(i32_t, 0);
    let c_u0 = b.constant_bit32(u32_t, 0);
    let c_u1 = b.constant_bit32(u32_t, 1);
    let c_u2 = b.constant_bit32(u32_t, 2);
    let c_f0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let c_f1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let c_f2 = b.constant_bit32(f32_t, 2.0f32.to_bits());
    let c_v2_1 = b.constant_composite(v2f, [c_f1, c_f1]);

    let gl_inst_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_inst_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::InstanceIndex)]);
    let gl_base_inst = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_inst, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseInstance)]);
    let gl_vert_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_vert_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let gl_base_vert = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_vert, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseVertex)]);

    let instances = b.variable(ptr_ssbo_st, None, StorageClass::StorageBuffer, None);
    b.decorate(instances, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(instances, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(instances, Decoration::NonWritable, []);

    let screen = b.variable(ptr_uni_st, None, StorageClass::Uniform, None);
    b.decorate(screen, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(screen, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let gl_pos = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(gl_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    let out_uv = b.variable(ptr_out_v2, None, StorageClass::Output, None);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let iid = b.load(i32_t, None, gl_inst_idx, None, []).unwrap();
    let biid = b.load(i32_t, None, gl_base_inst, None, []).unwrap();
    let irel = b.i_sub(i32_t, None, iid, biid).unwrap();
    let irel_u = b.bitcast(u32_t, None, irel).unwrap();
    let rec_ptr = b.access_chain(ptr_ssbo_rec, None, instances, [c_i0, irel_u]).unwrap();
    let p_dst = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u0]).unwrap();
    let p_src = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u1]).unwrap();
    let p_col = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u2]).unwrap();
    let dst_rect = b.load(v4f, None, p_dst, None, []).unwrap();
    let src_rect = b.load(v4f, None, p_src, None, []).unwrap();
    let col = b.load(v4f, None, p_col, None, []).unwrap();

    let vid = b.load(i32_t, None, gl_vert_idx, None, []).unwrap();
    let bvid = b.load(i32_t, None, gl_base_vert, None, []).unwrap();
    let vrel = b.i_sub(i32_t, None, vid, bvid).unwrap();
    let vrel_u = b.bitcast(u32_t, None, vrel).unwrap();
    let bit0 = b.bitwise_and(u32_t, None, vrel_u, c_u1).unwrap();
    let bit1 = b.bitwise_and(u32_t, None, vrel_u, c_u2).unwrap();
    let b0 = b.i_not_equal(bool_t, None, bit0, c_u0).unwrap();
    let b1 = b.i_not_equal(bool_t, None, bit1, c_u0).unwrap();
    let ux = b.select(f32_t, None, b0, c_f1, c_f0).unwrap();
    let uy = b.select(f32_t, None, b1, c_f1, c_f0).unwrap();
    let unit = b.composite_construct(v2f, None, [ux, uy]).unwrap();

    let dst_xy = b.vector_shuffle(v2f, None, dst_rect, dst_rect, [0, 1]).unwrap();
    let dst_wh = b.vector_shuffle(v2f, None, dst_rect, dst_rect, [2, 3]).unwrap();
    let off = b.f_mul(v2f, None, unit, dst_wh).unwrap();
    let pos = b.f_add(v2f, None, dst_xy, off).unwrap();

    let p_screen = b.access_chain(ptr_uni_v2, None, screen, [c_i0]).unwrap();
    let sz = b.load(v2f, None, p_screen, None, []).unwrap();
    let norm = b.f_div(v2f, None, pos, sz).unwrap();
    let scaled = b.vector_times_scalar(v2f, None, norm, c_f2).unwrap();
    let clip = b.f_sub(v2f, None, scaled, c_v2_1).unwrap();
    let cx = b.composite_extract(f32_t, None, clip, [0]).unwrap();
    let cy = b.composite_extract(f32_t, None, clip, [1]).unwrap();
    let out_pos = b.composite_construct(v4f, None, [cx, cy, c_f0, c_f1]).unwrap();

    let uv0 = b.vector_shuffle(v2f, None, src_rect, src_rect, [0, 1]).unwrap();
    let uv1 = b.vector_shuffle(v2f, None, src_rect, src_rect, [2, 3]).unwrap();
    let uv_span = b.f_sub(v2f, None, uv1, uv0).unwrap();
    let uv_off = b.f_mul(v2f, None, uv_span, unit).unwrap();
    let uv = b.f_add(v2f, None, uv0, uv_off).unwrap();

    b.store(gl_pos, out_pos, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Vertex,
        main_fn,
        "main",
        [instances, screen, gl_pos, out_uv, out_col, gl_vert_idx, gl_base_vert, gl_inst_idx, gl_base_inst],
    );
    emit_spirv_bytes(b)
}

/// Fragment SPIR-V for the Phase 3G glyph-run atlas-coverage pipeline.
pub fn build_pipe_glyph_run_frag_spv() -> Vec<u8> {
    use rspirv::dr::Operand;
    use rspirv::spirv::{Dim, ImageFormat};

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let ptr_in_v2 = b.type_pointer(None, StorageClass::Input, v2f);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_img_t = b.type_sampled_image(img_t);
    let ptr_uni_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_img_t);

    let in_uv = b.variable(ptr_in_v2, None, StorageClass::Input, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let in_col = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    let atlas = b.variable(ptr_uni_samp, None, StorageClass::UniformConstant, None);
    b.decorate(atlas, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(atlas, Decoration::Binding, [Operand::LiteralBit32(2)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    let samp = b.load(samp_img_t, None, atlas, None, []).unwrap();
    let sampled = b.image_sample_implicit_lod(v4f, None, samp, uv, None, []).unwrap();
    let cov = b.composite_extract(f32_t, None, sampled, [0]).unwrap();
    let r = b.composite_extract(f32_t, None, col, [0]).unwrap();
    let g = b.composite_extract(f32_t, None, col, [1]).unwrap();
    let bl = b.composite_extract(f32_t, None, col, [2]).unwrap();
    let a = b.composite_extract(f32_t, None, col, [3]).unwrap();
    let out_a = b.f_mul(f32_t, None, a, cov).unwrap();
    let fin = b.composite_construct(v4f, None, [r, g, bl, out_a]).unwrap();
    b.store(out_col, fin, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main_fn, "main", [atlas, out_col, in_uv, in_col]);
    b.execution_mode(main_fn, ExecutionMode::OriginUpperLeft, []);
    emit_spirv_bytes(b)
}

/// Shader reading `BuiltIn::NumWorkgroups`, `WorkgroupId`, and `GlobalInvocationId`
/// across a full 3D `[gx, gy, gz]` dispatch grid with `local_size`, writing
/// `[nwg.x, nwg.y, nwg.z, wg.x, wg.y, wg.z]` per linear global invocation id to SSBO binding 0.
pub fn build_num_workgroups_3d_spv(local_size: [u32; 3]) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let v3u = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);

    let (_so, buf_out) = declare_ssbo_array(&mut b, u32_ty, 0);
    let (_, gid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::GlobalInvocationId);
    let (_, wid_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::WorkgroupId);
    let (_, nwg_var) = declare_builtin_vec3_u32(&mut b, u32_ty, BuiltIn::NumWorkgroups);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c4 = b.constant_bit32(u32_ty, 4);
    let c5 = b.constant_bit32(u32_ty, 5);
    let c6 = b.constant_bit32(u32_ty, 6);
    let cls_x = b.constant_bit32(u32_ty, local_size[0]);
    let cls_y = b.constant_bit32(u32_ty, local_size[1]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let nwg_v = b.load(v3u, None, nwg_var, None, vec![]).unwrap();
    let nwx = b.composite_extract(u32_ty, None, nwg_v, vec![0]).unwrap();
    let nwy = b.composite_extract(u32_ty, None, nwg_v, vec![1]).unwrap();
    let nwz = b.composite_extract(u32_ty, None, nwg_v, vec![2]).unwrap();

    let gid_v = b.load(v3u, None, gid_var, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid_v, vec![0]).unwrap();
    let gy = b.composite_extract(u32_ty, None, gid_v, vec![1]).unwrap();
    let gz = b.composite_extract(u32_ty, None, gid_v, vec![2]).unwrap();

    let wid_v = b.load(v3u, None, wid_var, None, vec![]).unwrap();
    let wx = b.composite_extract(u32_ty, None, wid_v, vec![0]).unwrap();
    let wy = b.composite_extract(u32_ty, None, wid_v, vec![1]).unwrap();
    let wz = b.composite_extract(u32_ty, None, wid_v, vec![2]).unwrap();

    let dim_x = b.i_mul(u32_ty, None, nwx, cls_x).unwrap();
    let dim_y = b.i_mul(u32_ty, None, nwy, cls_y).unwrap();
    let row = b.i_mul(u32_ty, None, gz, dim_y).unwrap();
    let row_y = b.i_add(u32_ty, None, row, gy).unwrap();
    let plane = b.i_mul(u32_ty, None, row_y, dim_x).unwrap();
    let linear = b.i_add(u32_ty, None, plane, gx).unwrap();
    let base = b.i_mul(u32_ty, None, linear, c6).unwrap();

    for (off, val) in [(c0, nwx), (c1, nwy), (c2, nwz), (c3, wx), (c4, wy), (c5, wz)] {
        let idx = b.i_add(u32_ty, None, base, off).unwrap();
        let ptr = b.access_chain(p_ssbo_u32, None, buf_out, vec![c0, idx]).unwrap();
        b.store(ptr, val, None, vec![]).unwrap();
    }

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![gid_var, wid_var, nwg_var, buf_out],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, local_size);
    emit_spirv_bytes(b)
}
