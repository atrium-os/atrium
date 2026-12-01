//! Regression tests for SPIR-V `OpSMod` (floored, sign of divisor) and
//! `OpSRem` (truncated, sign of dividend), plus negative-operand 32-bit
//! integer constant/division/comparison semantics in the interpreter oracle.

use atrium_spv_tests::harness::{InterpreterRunner, ShaderRunner};
use atrium_spv_tests::interpreter::{Interpreter, ShaderInputs};

/// Build a fragment shader reading `(i32 a, i32 b)` from PushConstants and
/// writing `[smod(a, b), srem(a, b), sdiv(a, b), umod(a, b)]` bitcast to
/// `vec4<f32>` output.
fn build_frag_push_mod_shader() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand::LiteralBit32;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, []);

    let pc_st = b.type_struct([i32_ty, i32_ty]);
    b.decorate(pc_st, Decoration::Block, []);
    b.member_decorate(pc_st, 0, Decoration::Offset, [LiteralBit32(0)]);
    b.member_decorate(pc_st, 1, Decoration::Offset, [LiteralBit32(4)]);
    let ptr_pc = b.type_pointer(None, StorageClass::PushConstant, pc_st);
    let ptr_pc_i32 = b.type_pointer(None, StorageClass::PushConstant, i32_ty);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4_f32);

    let pc_var = b.variable(ptr_pc, None, StorageClass::PushConstant, None);
    let out_var = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out_var, Decoration::Location, [LiteralBit32(0)]);

    let c0 = b.constant_bit32(i32_ty, 0);
    let c1 = b.constant_bit32(i32_ty, 1);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let pa = b.access_chain(ptr_pc_i32, None, pc_var, [c0]).unwrap();
    let pb = b.access_chain(ptr_pc_i32, None, pc_var, [c1]).unwrap();
    let va = b.load(i32_ty, None, pa, None, []).unwrap();
    let vb = b.load(i32_ty, None, pb, None, []).unwrap();

    let smod = b.s_mod(i32_ty, None, va, vb).unwrap();
    let srem = b.s_rem(i32_ty, None, va, vb).unwrap();
    let sdiv = b.s_div(i32_ty, None, va, vb).unwrap();
    let umod = b.u_mod(i32_ty, None, va, vb).unwrap();

    let f0 = b.bitcast(f32_ty, None, smod).unwrap();
    let f1 = b.bitcast(f32_ty, None, srem).unwrap();
    let f2 = b.bitcast(f32_ty, None, sdiv).unwrap();
    let f3 = b.bitcast(f32_ty, None, umod).unwrap();

    let color = b.composite_construct(vec4_f32, None, [f0, f1, f2, f3]).unwrap();
    b.store(out_var, color, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", [out_var]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

/// Build a fragment shader using `OpConstant` negative literals and
/// `OpConvertSToF` + `OpSLessThan` / `OpIEqual` to exercise constant decoding
/// alongside `OpSMod` and `OpSRem`.
fn build_frag_const_neg_shader(a: i32, c: i32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand::LiteralBit32;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let bool_ty = b.type_bool();
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, []);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4_f32);
    let out_var = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out_var, Decoration::Location, [LiteralBit32(0)]);

    let ca = b.constant_bit32(i32_ty, a as u32);
    let cb = b.constant_bit32(i32_ty, c as u32);
    let c0 = b.constant_bit32(i32_ty, 0);
    let f_one = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let f_zero = b.constant_bit32(f32_ty, 0.0f32.to_bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let smod = b.s_mod(i32_ty, None, ca, cb).unwrap();
    let srem = b.s_rem(i32_ty, None, ca, cb).unwrap();
    let is_neg = b.s_less_than(bool_ty, None, smod, c0).unwrap();
    let neg_f = b.select(f32_ty, None, is_neg, f_one, f_zero).unwrap();
    let eq_self = b.i_equal(bool_ty, None, ca, ca).unwrap();
    let eq_f = b.select(f32_ty, None, eq_self, f_one, f_zero).unwrap();

    let smod_f = b.convert_s_to_f(f32_ty, None, smod).unwrap();
    let srem_f = b.convert_s_to_f(f32_ty, None, srem).unwrap();
    let color = b.composite_construct(vec4_f32, None, [smod_f, srem_f, neg_f, eq_f]).unwrap();
    b.store(out_var, color, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", [out_var]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

/// Build a compute shader reading pairs `(a, b)` from SSBO binding 0 and
/// writing `[smod, srem, sdiv, udiv, umod]` per pair into SSBO binding 1.
fn build_compute_mod_shader(pair_count: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand::LiteralBit32;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let void_fn = b.type_function(void, []);

    let rt_i32 = b.type_runtime_array(i32_ty);
    b.decorate(rt_i32, Decoration::ArrayStride, [LiteralBit32(4)]);
    let ssbo_st = b.type_struct([rt_i32]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_i32 = b.type_pointer(None, StorageClass::StorageBuffer, i32_ty);

    let in_buf = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(in_buf, Decoration::DescriptorSet, [LiteralBit32(0)]);
    b.decorate(in_buf, Decoration::Binding, [LiteralBit32(0)]);

    let out_buf = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(out_buf, Decoration::DescriptorSet, [LiteralBit32(0)]);
    b.decorate(out_buf, Decoration::Binding, [LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    for k in 0..pair_count {
        let ia = b.constant_bit32(u32_ty, k * 2);
        let ib = b.constant_bit32(u32_ty, k * 2 + 1);
        let pa = b.access_chain(ptr_ssbo_i32, None, in_buf, [c0, ia]).unwrap();
        let pb = b.access_chain(ptr_ssbo_i32, None, in_buf, [c0, ib]).unwrap();
        let va = b.load(i32_ty, None, pa, None, []).unwrap();
        let vb = b.load(i32_ty, None, pb, None, []).unwrap();

        let smod = b.s_mod(i32_ty, None, va, vb).unwrap();
        let srem = b.s_rem(i32_ty, None, va, vb).unwrap();
        let sdiv = b.s_div(i32_ty, None, va, vb).unwrap();
        let udiv = b.u_div(i32_ty, None, va, vb).unwrap();
        let umod = b.u_mod(i32_ty, None, va, vb).unwrap();

        for (slot, val) in [smod, srem, sdiv, udiv, umod].into_iter().enumerate() {
            let oi = b.constant_bit32(u32_ty, k * 5 + slot as u32);
            let dst = b.access_chain(ptr_ssbo_i32, None, out_buf, [c0, oi]).unwrap();
            b.store(dst, val, None, []).unwrap();
        }
    }

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", [in_buf, out_buf]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1, 1, 1]);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn expected_smod(a: i32, b: i32) -> i32 {
    let r = a.wrapping_rem(b);
    if r != 0 && ((r < 0) != (b < 0)) { r.wrapping_add(b) } else { r }
}

const CASES: &[(i32, i32)] = &[
    (7, 3),
    (-7, 3),
    (7, -3),
    (-7, -3),
    (6, 3),
    (-6, 3),
    (6, -3),
    (-6, -3),
    (0, 5),
    (0, -5),
    (i32::MIN, 3),
    (i32::MIN, -3),
    (i32::MIN, -1),
    (i32::MAX, -2),
    (1, i32::MIN),
    (-1, i32::MIN),
    (-100, 7),
    (-1, 33),
];

#[test]
fn interpreter_smod_and_srem_negative_operands_fragment() {
    let spv = build_frag_push_mod_shader();
    let runner = InterpreterRunner::default();
    for &(a, b) in CASES {
        let mut inp = ShaderInputs::default();
        inp.push_constants[0..4].copy_from_slice(&a.to_le_bytes());
        inp.push_constants[4..8].copy_from_slice(&b.to_le_bytes());
        let out = runner.run(&spv, &inp).expect("interpreter fragment run");
        let got = out.pixels[0].map(|f| f.to_bits() as i32);
        let exp_smod = expected_smod(a, b);
        let exp_srem = a.wrapping_rem(b);
        let exp_sdiv = a.wrapping_div(b);
        let exp_umod = ((a as u32) % (b as u32)) as i32;
        assert_eq!(
            got,
            [exp_smod, exp_srem, exp_sdiv, exp_umod],
            "fragment (a={a}, b={b}): got {got:?}"
        );
    }
}

#[test]
fn interpreter_smod_and_srem_negative_op_constants() {
    for &(a, b, exp_smod, exp_srem, neg_flag) in &[
        (7, 3, 1, 1, 0.0f32),
        (-7, 3, 2, -1, 0.0f32),
        (7, -3, -2, 1, 1.0f32),
        (-7, -3, -1, -1, 1.0f32),
        (-6, 3, 0, 0, 0.0f32),
        (-6, -3, 0, 0, 0.0f32),
    ] {
        let spv = build_frag_const_neg_shader(a, b);
        let runner = InterpreterRunner::default();
        let out = runner.run(&spv, &ShaderInputs::default()).expect("run const shader");
        assert_eq!(
            out.pixels[0],
            [exp_smod as f32, exp_srem as f32, neg_flag, 1.0],
            "const shader ({a}, {b})"
        );
    }
}

#[test]
fn interpreter_smod_and_srem_negative_operands_compute() {
    let spv = build_compute_mod_shader(CASES.len() as u32);
    let interp = Interpreter::new(&spv).expect("parse compute spv");
    let mut in_bytes = Vec::with_capacity(CASES.len() * 8);
    for &(a, b) in CASES {
        in_bytes.extend_from_slice(&a.to_le_bytes());
        in_bytes.extend_from_slice(&b.to_le_bytes());
    }
    let out_bytes = vec![0u8; CASES.len() * 5 * 4];
    let mut ssbos = vec![in_bytes, out_bytes];
    interp.run_compute([1, 1, 1], &mut ssbos).expect("run_compute");

    let words: Vec<i32> = ssbos[1]
        .chunks_exact(4)
        .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    for (k, &(a, b)) in CASES.iter().enumerate() {
        let base = k * 5;
        assert_eq!(words[base], expected_smod(a, b), "smod({a}, {b})");
        assert_eq!(words[base + 1], a.wrapping_rem(b), "srem({a}, {b})");
        assert_eq!(words[base + 2], a.wrapping_div(b), "sdiv({a}, {b})");
        assert_eq!(words[base + 3] as u32, (a as u32) / (b as u32), "udiv({a}, {b})");
        assert_eq!(words[base + 4] as u32, (a as u32) % (b as u32), "umod({a}, {b})");
    }
}
