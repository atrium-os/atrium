//! End-to-end SPIR-V -> GIR -> RDNA4 ISA decode and spill tests for:
//! - Int64 arithmetic, shifts, comparisons, conversions, select, SSBO/PushConstant load/store
//! - 64-bit SSBO atomics (return-value TH=1 vs fire-and-forget TH=0, CMPSWAP_B64)
//! - Float16 SSBO load/add/store (GLOBAL_LOAD_U16, V_CVT_F32_F16, V_CVT_F16_F32, GLOBAL_STORE_B16)
//! - MSAA OpImageFetch (IMAGE_LOAD with DIM == 6 and 3 coordinates VADDR0..2)
//! - 2-VGPR I64 spilling under forced low VGPR limit

use atrium_gir::*;
use atrium_rdna4_compiler::{compile, compile_with, listing, Options};
use atrium_rdna4_isa::decode;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, ImageOperands, MemoryModel, MemorySemantics, Scope, StorageClass,
};

fn assemble_bytes(b: rspirv::dr::Builder) -> Vec<u8> {
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn compile_spirv(spv: &[u8]) -> atrium_rdna4_compiler::Binary {
    let m = atrium_spv_frontend::translate(spv).expect("frontend");
    let mut gir = atrium_gir::build::build(&m, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).expect("gir verify");
    compile(&gir).expect("rdna4 compile")
}

fn decode_all(code: &[u32]) -> Vec<atrium_rdna4_isa::Decoded> {
    let text = listing(code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    text.lines()
        .map(|line| {
            let pc: usize = line.split_once(':').unwrap().0.trim().parse().unwrap();
            decode(&code[pc..]).unwrap()
        })
        .collect()
}

fn field(d: &atrium_rdna4_isa::Decoded, key: &str) -> u64 {
    d.fields
        .iter()
        .find(|(k, _)| *k == key)
        .unwrap_or_else(|| panic!("missing field {key} in {} ({:?})", d.inst, d.fields))
        .1
}

#[test]
fn rdna4_i64_arith_shifts_cmp_conv_and_load_store() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let u64_ty = b.type_int(64, 0);
    let i64_ty = b.type_int(64, 1);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let rarr_u64 = b.type_runtime_array(u64_ty);
    b.decorate(rarr_u64, Decoration::ArrayStride, vec![Operand::LiteralBit32(8)]);
    let ssbo_struct = b.type_struct(vec![rarr_u64]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c_off64 = b.constant_bit64(u64_ty, 0x0000_0001_0000_0003);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let p_in = b.access_chain(ptr_u64, None, ssbo, vec![c0, gx]).unwrap();
    let a = b.load(u64_ty, None, p_in, None, vec![]).unwrap();
    let gx1 = b.i_add(u32_ty, None, gx, c1).unwrap();
    let p_in2 = b.access_chain(ptr_u64, None, ssbo, vec![c0, gx1]).unwrap();
    let bval = b.load(u64_ty, None, p_in2, None, vec![]).unwrap();

    let sum = b.i_add(u64_ty, None, a, bval).unwrap();
    let diff = b.i_sub(u64_ty, None, sum, c_off64).unwrap();
    let shl = b.shift_left_logical(u64_ty, None, diff, c2).unwrap();
    let lshr = b.shift_right_logical(u64_ty, None, shl, c1).unwrap();
    let lshr_i = b.bitcast(i64_ty, None, lshr).unwrap();
    let ashr = b.shift_right_arithmetic(i64_ty, None, lshr_i, c1).unwrap();
    let ashr_u = b.bitcast(u64_ty, None, ashr).unwrap();

    let eq = b.i_equal(bool_ty, None, a, bval).unwrap();
    let ult = b.u_less_than(bool_ty, None, a, bval).unwrap();
    let gx_s = b.bitcast(i32_ty, None, gx).unwrap();
    let gx_i64 = b.s_convert(i64_ty, None, gx_s).unwrap();
    let slt = b.s_less_than(bool_ty, None, ashr, gx_i64).unwrap();

    let sel1 = b.select(u64_ty, None, ult, ashr_u, diff).unwrap();
    let sel2 = b.select(u64_ty, None, eq, sel1, shl).unwrap();
    let sel3 = b.select(u64_ty, None, slt, sel2, sum).unwrap();
    let p_out = b.access_chain(ptr_u64, None, ssbo, vec![c0, gx1]).unwrap();
    b.store(p_out, sel3, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid_var, ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [4u32, 1, 1]);

    let bin = compile_spirv(&assemble_bytes(b));
    let dec = decode_all(&bin.code);
    let names: Vec<&str> = dec.iter().map(|d| d.inst).collect();

    assert!(names.contains(&"GLOBAL_LOAD_B64"), "missing GLOBAL_LOAD_B64: {names:?}");
    assert!(names.contains(&"GLOBAL_STORE_B64"), "missing GLOBAL_STORE_B64: {names:?}");
    assert!(names.contains(&"V_ADD_CO_U32") && names.contains(&"V_ADD_CO_CI_U32"), "missing 64-bit add: {names:?}");
    assert!(names.contains(&"V_SUB_CO_U32") && names.contains(&"V_SUB_CO_CI_U32"), "missing 64-bit sub: {names:?}");
    assert!(names.contains(&"V_LSHLREV_B64"), "missing V_LSHLREV_B64: {names:?}");
    assert!(names.contains(&"V_LSHRREV_B64"), "missing V_LSHRREV_B64: {names:?}");
    assert!(names.contains(&"V_ASHRREV_I64"), "missing V_ASHRREV_I64: {names:?}");
    assert!(names.contains(&"V_CMP_EQ_U64"), "missing V_CMP_EQ_U64: {names:?}");
    assert!(names.contains(&"V_CMP_LT_U64"), "missing V_CMP_LT_U64: {names:?}");
    assert!(names.contains(&"V_CMP_LT_I64"), "missing V_CMP_LT_I64: {names:?}");

    // Verify 2-VGPR register pairs are even-aligned.
    for d in &dec {
        if d.inst == "GLOBAL_LOAD_B64" || matches!(d.inst, "V_LSHLREV_B64" | "V_LSHRREV_B64" | "V_ASHRREV_I64") {
            let vdst = field(d, "VDST");
            assert_eq!(vdst % 2, 0, "{} VDST v{vdst} must be even-aligned", d.inst);
        }
    }
}

#[test]
fn rdna4_i64_atomics_and_cmpswap_th_bits() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.capability(Capability::Int64Atomics);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let u64_ty = b.type_int(64, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let rarr_u64 = b.type_runtime_array(u64_ty);
    b.decorate(rarr_u64, Decoration::ArrayStride, vec![Operand::LiteralBit32(8)]);
    let ssbo_struct = b.type_struct(vec![rarr_u64]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c4 = b.constant_bit32(u32_ty, 4);
    let c_val = b.constant_bit64(u64_ty, 7);
    let c_exp = b.constant_bit64(u64_ty, 42);
    let c_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();

    // Used atomic results -> TH = 1 (return value requested)
    let p0 = b.access_chain(ptr_u64, None, ssbo, vec![c0, gx]).unwrap();
    let r_add = b.atomic_i_add(u64_ty, None, p0, c_scope, c_sem, c_val).unwrap();
    let p1 = b.access_chain(ptr_u64, None, ssbo, vec![c0, c1]).unwrap();
    let r_max = b.atomic_u_max(u64_ty, None, p1, c_scope, c_sem, r_add).unwrap();
    let p2 = b.access_chain(ptr_u64, None, ssbo, vec![c0, c2]).unwrap();
    let r_cas = b.atomic_compare_exchange(u64_ty, None, p2, c_scope, c_sem, c_sem, r_max, c_exp).unwrap();
    let p3 = b.access_chain(ptr_u64, None, ssbo, vec![c0, c3]).unwrap();
    b.store(p3, r_cas, None, vec![]).unwrap();

    // Unused atomic result -> fire-and-forget TH = 0
    let p4 = b.access_chain(ptr_u64, None, ssbo, vec![c0, c4]).unwrap();
    let _dead_min = b.atomic_u_min(u64_ty, None, p4, c_scope, c_sem, c_val).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid_var, ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [4u32, 1, 1]);

    let bin = compile_spirv(&assemble_bytes(b));
    let dec = decode_all(&bin.code);

    let add = dec.iter().find(|d| d.inst == "GLOBAL_ATOMIC_ADD_U64").expect("GLOBAL_ATOMIC_ADD_U64");
    let max = dec.iter().find(|d| d.inst == "GLOBAL_ATOMIC_MAX_U64").expect("GLOBAL_ATOMIC_MAX_U64");
    let cas = dec.iter().find(|d| d.inst == "GLOBAL_ATOMIC_CMPSWAP_B64").expect("GLOBAL_ATOMIC_CMPSWAP_B64");
    let min = dec.iter().find(|d| d.inst == "GLOBAL_ATOMIC_MIN_U64").expect("GLOBAL_ATOMIC_MIN_U64");

    assert_eq!(field(add, "TH"), 1, "used GLOBAL_ATOMIC_ADD_U64 must set TH=1");
    assert_eq!(field(max, "TH"), 1, "used GLOBAL_ATOMIC_MAX_U64 must set TH=1");
    assert_eq!(field(cas, "TH"), 1, "used GLOBAL_ATOMIC_CMPSWAP_B64 must set TH=1");
    assert_eq!(field(min, "TH"), 0, "unused GLOBAL_ATOMIC_MIN_U64 must keep TH=0");
    assert_eq!(field(add, "VDST") % 2, 0);
    assert_eq!(field(cas, "VDST") % 2, 0);
    assert_eq!(field(cas, "VSRC") % 2, 0);
}

#[test]
fn rdna4_f16_ssbo_load_add_store() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let f16_ty = b.type_float(16, None);
    let f32_ty = b.type_float(32, None);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let rarr_f16 = b.type_runtime_array(f16_ty);
    b.decorate(rarr_f16, Decoration::ArrayStride, vec![Operand::LiteralBit32(2)]);
    let ssbo_struct = b.type_struct(vec![rarr_f16]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_f16 = b.type_pointer(None, StorageClass::StorageBuffer, f16_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_half = b.constant_bit32(f16_ty, 0x3800);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let p_in = b.access_chain(ptr_f16, None, ssbo, vec![c0, gx]).unwrap();
    let h0 = b.load(f16_ty, None, p_in, None, vec![]).unwrap();
    let f0 = b.f_convert(f32_ty, None, h0).unwrap();
    let ch = b.f_convert(f32_ty, None, c_half).unwrap();
    let sum = b.f_add(f32_ty, None, f0, ch).unwrap();
    let res_h = b.f_convert(f16_ty, None, sum).unwrap();
    let gx1 = b.i_add(u32_ty, None, gx, c1).unwrap();
    let p_out = b.access_chain(ptr_f16, None, ssbo, vec![c0, gx1]).unwrap();
    b.store(p_out, res_h, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid_var, ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [4u32, 1, 1]);

    let bin = compile_spirv(&assemble_bytes(b));
    let dec = decode_all(&bin.code);
    let names: Vec<&str> = dec.iter().map(|d| d.inst).collect();

    assert!(names.contains(&"GLOBAL_LOAD_U16"), "missing GLOBAL_LOAD_U16: {names:?}");
    assert!(names.contains(&"V_CVT_F32_F16"), "missing V_CVT_F32_F16: {names:?}");
    assert!(names.contains(&"V_ADD_F32"), "missing V_ADD_F32: {names:?}");
    assert!(names.contains(&"V_CVT_F16_F32"), "missing V_CVT_F16_F32: {names:?}");
    assert!(names.contains(&"GLOBAL_STORE_B16"), "missing GLOBAL_STORE_B16: {names:?}");
}

#[test]
fn rdna4_msaa_image_load_2d_ms_dim6_three_coords() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let ivec2 = b.type_vector(i32_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let msaa_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 1, 1, ImageFormat::Unknown, None);
    let ptr_img = b.type_pointer(None, StorageClass::UniformConstant, msaa_img_ty);
    let img_var = b.variable(ptr_img, None, StorageClass::UniformConstant, None);
    b.decorate(img_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(img_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ssbo_struct = b.type_struct(vec![vec4]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_vec4 = b.type_pointer(None, StorageClass::StorageBuffer, vec4);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0_u = b.constant_bit32(u32_ty, 0);
    let c7_i = b.constant_bit32(i32_ty, 7);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let gy = b.composite_extract(u32_ty, None, gid, vec![1]).unwrap();
    let sample_idx = b.composite_extract(u32_ty, None, gid, vec![2]).unwrap();
    let coord = b.composite_construct(ivec2, None, vec![gx, gy]).unwrap();
    let _ = c7_i;
    let img = b.load(msaa_img_ty, None, img_var, None, vec![]).unwrap();
    let tex = b
        .image_fetch(
            vec4,
            None,
            img,
            coord,
            Some(ImageOperands::SAMPLE),
            vec![Operand::IdRef(sample_idx)],
        )
        .unwrap();
    let dst = b.access_chain(ptr_vec4, None, ssbo, vec![c0_u]).unwrap();
    b.store(dst, tex, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid_var, img_var, ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [4u32, 1, 1]);

    let bin = compile_spirv(&assemble_bytes(b));
    let dec = decode_all(&bin.code);
    let img_load = dec.iter().find(|d| d.inst == "IMAGE_LOAD").expect("missing IMAGE_LOAD");
    assert_eq!(field(img_load, "DIM"), 6, "2D_MSAA must encode DIM=6");
    assert_ne!(field(img_load, "VADDR2"), 0, "3rd coordinate (sample_idx) must occupy VADDR2");
}

#[test]
fn rdna4_i64_two_vgpr_spilling_under_low_vgpr_limit() {
    let mut f = Function {
        name: "i64_spill".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [4, 1, 1],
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

    let lid3 = f.new_value(Ty::V(Scalar::I32, 3));
    let lid = f.new_value(Ty::I32);
    let c8 = f.new_value(Ty::I32);
    let c1 = f.new_value(Ty::I32);
    let base_off = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(lid3), op: Op::Builtin(Builtin::LocalId) }));
    f.body.push(Node::Inst(Inst { result: Some(lid), op: Op::Extract(lid3, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(c8), op: Op::Const(8) }));
    f.body.push(Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }));
    f.body.push(Node::Inst(Inst { result: Some(base_off), op: Op::Bin(BinOp::IMul, lid, c8) }));

    // Create 6 simultaneously live 64-bit values across shifts, adds, and comparisons.
    let mut vals = Vec::new();
    for i in 0..6u32 {
        let k_off = f.new_value(Ty::I32);
        let addr = f.new_value(Ty::I32);
        let ld = f.new_value(Ty::I64);
        let sh = f.new_value(Ty::I64);
        f.body.push(Node::Inst(Inst { result: Some(k_off), op: Op::Const(i * 64) }));
        f.body.push(Node::Inst(Inst { result: Some(addr), op: Op::Bin(BinOp::IAdd, base_off, k_off) }));
        f.body.push(Node::Inst(Inst { result: Some(ld), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, addr) }));
        f.body.push(Node::Inst(Inst { result: Some(sh), op: Op::Bin(BinOp::Shl, ld, c1) }));
        vals.push(sh);
    }

    let mut acc = vals[0];
    for &v in &vals[1..] {
        let sum = f.new_value(Ty::I64);
        let eq = f.new_value(Ty::BOOL);
        let picked = f.new_value(Ty::I64);
        f.body.push(Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::IAdd, acc, v) }));
        f.body.push(Node::Inst(Inst { result: Some(eq), op: Op::Cmp(CmpOp::IEq, acc, v) }));
        f.body.push(Node::Inst(Inst { result: Some(picked), op: Op::Select(eq, v, sum) }));
        acc = picked;
    }

    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, base_off, acc) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    verify::verify(&f).unwrap();
    let bin = compile_with(&f, &Options { max_vgprs: 8, max_sgprs: 106, ..Default::default() })
        .expect("should spill 2-VGPR I64 values cleanly under 8-VGPR cap");
    let dec = decode_all(&bin.code);
    let names: Vec<&str> = dec.iter().map(|d| d.inst).collect();

    assert!(bin.scratch_dwords > 0, "expected scratch allocation under 8-VGPR cap");
    assert!(
        names.iter().any(|n| n.starts_with("SCRATCH_STORE_")),
        "expected SCRATCH_STORE_* in spilled binary: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.starts_with("SCRATCH_LOAD_")),
        "expected SCRATCH_LOAD_* in spilled binary: {names:?}"
    );
    assert!(bin.vgprs <= 8, "assigned VGPRs {} exceeded max_vgprs=8", bin.vgprs);
}

#[test]
fn wave42_capability_matrix_f16_matmul_transpose_and_sqrt() {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::Matrix);
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.extension("SPV_KHR_16bit_storage");
    let glsl = b.ext_inst_import("GLSL.std.450");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void_t = b.type_void();
    let fn_t = b.type_function(void_t, vec![]);
    let u32_t = b.type_int(32, 0);
    let f16_t = b.type_float(16, None);
    let f16v4 = b.type_vector(f16_t, 4);
    let f16v3 = b.type_vector(f16_t, 3);
    let f16m3x4 = b.type_matrix(f16v4, 3);
    let f16m3x3 = b.type_matrix(f16v3, 3);
    let f16m4x4 = b.type_matrix(f16v4, 4);

    // Output SSBO of f16[8] to hold scalar sqrt, matrix multiply cell, and transpose cell.
    let c8 = b.constant_bit32(u32_t, 8);
    let arr_t = b.type_array(f16_t, c8);
    b.decorate(arr_t, Decoration::ArrayStride, [Operand::LiteralBit32(2)]);
    let st_t = b.type_struct(vec![arr_t]);
    b.decorate(st_t, Decoration::Block, []);
    b.member_decorate(st_t, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st_t);
    let p_f16 = b.type_pointer(None, StorageClass::StorageBuffer, f16_t);
    let out_var = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(out_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(out_var, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let uvec3 = b.type_vector(u32_t, 3);
    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let f16_1 = b.constant_bit32(f16_t, 0x3c00); // 1.0
    let f16_2 = b.constant_bit32(f16_t, 0x4000); // 2.0
    let f16_3 = b.constant_bit32(f16_t, 0x4200); // 3.0
    let f16_9 = b.constant_bit32(f16_t, 0x4880); // 9.0
    let c0_u = b.constant_bit32(u32_t, 0);
    let c1_u = b.constant_bit32(u32_t, 1);
    let c2_u = b.constant_bit32(u32_t, 2);

    let main = b.begin_function(void_t, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    // f16 sqrt(9.0) = 3.0
    let sq = b.ext_inst(f16_t, None, glsl, 31, [Operand::IdRef(f16_9)]).unwrap();
    // f16 mat3x4 (cols of 1,2,3) * mat3x3 (identity*2)
    let va0 = b.composite_construct(f16v4, None, [f16_1, f16_1, f16_1, f16_1]).unwrap();
    let va1 = b.composite_construct(f16v4, None, [f16_2, f16_2, f16_2, f16_2]).unwrap();
    let va2 = b.composite_construct(f16v4, None, [f16_3, f16_3, f16_3, f16_3]).unwrap();
    let ma = b.composite_construct(f16m3x4, None, [va0, va1, va2]).unwrap();
    let vb0 = b.composite_construct(f16v3, None, [f16_2, f16_1, f16_1]).unwrap();
    let mb = b.composite_construct(f16m3x3, None, [vb0, vb0, vb0]).unwrap();
    let prod = b.matrix_times_matrix(f16m3x4, None, ma, mb).unwrap();
    let prod_00 = b.composite_extract(f16_t, None, prod, [0, 0]).unwrap();

    // f16 transpose 4x4: col0 = [1, 2, 3, 9], after transpose row2col0 -> col2[0] = 3.0
    let vc0 = b.composite_construct(f16v4, None, [f16_1, f16_2, f16_3, f16_9]).unwrap();
    let m4 = b.composite_construct(f16m4x4, None, [vc0, vc0, vc0, vc0]).unwrap();
    let tr = b.transpose(f16m4x4, None, m4).unwrap();
    let tr_20 = b.composite_extract(f16_t, None, tr, [2, 0]).unwrap();

    let p0 = b.access_chain(p_f16, None, out_var, [c0_u, c0_u]).unwrap();
    b.store(p0, sq, None, []).unwrap();
    let p1 = b.access_chain(p_f16, None, out_var, [c0_u, c1_u]).unwrap();
    b.store(p1, prod_00, None, []).unwrap();
    let p2 = b.access_chain(p_f16, None, out_var, [c0_u, c2_u]).unwrap();
    b.store(p2, tr_20, None, []).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [gid]);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, [1, 1, 1]);

    let spv_bytes: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let spv_mod = atrium_spv_frontend::translate(&spv_bytes).expect("translate f16 matrix module");
    let mut func = atrium_gir::build::build(&spv_mod, 0).expect("lower f16 matrix module to GIR");
    atrium_gir::passes::optimize(&mut func);
    atrium_gir::verify::verify(&func).expect("GIR verify");

    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 0), vec![0u8; 16]);
    atrium_gir::interp::run_with_resources(&func, [1, 1, 1], &mut res).expect("GIR interp");
    let out = &res.buffers[&(0, 0)];
    let got0 = u16::from_le_bytes([out[0], out[1]]);
    let got1 = u16::from_le_bytes([out[2], out[3]]);
    let got2 = u16::from_le_bytes([out[4], out[5]]);
    assert_eq!(got0, 0x4200, "f16 sqrt(9.0) == 3.0");
    assert_eq!(got1, 0x4700, "f16 mat3x4*mat3x3 [0][0] == 1*2 + 2*1 + 3*1 == 7.0");
    assert_eq!(got2, 0x4200, "f16 transpose(m4)[2][0] == 3.0");

    let bin = compile(&func).expect("RDNA4 compile f16 matrix module");
    decode_all(&bin.code);
}

#[test]
fn wave42_physical_storage_buffer_scalar_f16_array() {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryAccess, MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::Int64);
    b.capability(Capability::PhysicalStorageBufferAddresses);
    b.extension("SPV_KHR_physical_storage_buffer");
    b.memory_model(AddressingModel::PhysicalStorageBuffer64, MemoryModel::GLSL450);

    let void_t = b.type_void();
    let fn_t = b.type_function(void_t, vec![]);
    let u32_t = b.type_int(32, 0);
    let u64_t = b.type_int(64, 0);
    let f16_t = b.type_float(16, None);

    // PhysicalStorageBuffer pointer to runtime/sized f16 array struct (scalar layout).
    let arr_t = b.type_runtime_array(f16_t);
    b.decorate(arr_t, Decoration::ArrayStride, [Operand::LiteralBit32(2)]);
    let phys_st = b.type_struct(vec![arr_t]);
    b.decorate(phys_st, Decoration::Block, []);
    b.member_decorate(phys_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_phys_st = b.type_pointer(None, StorageClass::PhysicalStorageBuffer, phys_st);
    let p_phys_f16 = b.type_pointer(None, StorageClass::PhysicalStorageBuffer, f16_t);

    // SSBO holding `{ uint64_t src_addr; uint64_t dst_addr; }`
    let meta_st = b.type_struct(vec![u64_t, u64_t]);
    b.decorate(meta_st, Decoration::Block, []);
    b.member_decorate(meta_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(meta_st, 1, Decoration::Offset, [Operand::LiteralBit32(8)]);
    let p_ssbo_st = b.type_pointer(None, StorageClass::StorageBuffer, meta_st);
    let p_ssbo_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_t);
    let meta_var = b.variable(p_ssbo_st, None, StorageClass::StorageBuffer, None);
    b.decorate(meta_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(meta_var, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let uvec3 = b.type_vector(u32_t, 3);
    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_t);

    let c0_u = b.constant_bit32(u32_t, 0);
    let c1_u = b.constant_bit32(u32_t, 1);

    let main = b.begin_function(void_t, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let idx_p = b.access_chain(p_in_u32, None, gid, [c0_u]).unwrap();
    let idx = b.load(u32_t, None, idx_p, None, []).unwrap();
    let src_addr_p = b.access_chain(p_ssbo_u64, None, meta_var, [c0_u]).unwrap();
    let src_addr = b.load(u64_t, None, src_addr_p, None, []).unwrap();
    let dst_addr_p = b.access_chain(p_ssbo_u64, None, meta_var, [c1_u]).unwrap();
    let dst_addr = b.load(u64_t, None, dst_addr_p, None, []).unwrap();

    let src_ptr = b.convert_u_to_ptr(p_phys_st, None, src_addr).unwrap();
    let dst_ptr = b.convert_u_to_ptr(p_phys_st, None, dst_addr).unwrap();
    let src_elem = b.access_chain(p_phys_f16, None, src_ptr, [c0_u, idx]).unwrap();
    let dst_elem = b.access_chain(p_phys_f16, None, dst_ptr, [c0_u, idx]).unwrap();
    let v = b.load(f16_t, None, src_elem, Some(MemoryAccess::ALIGNED), [Operand::LiteralBit32(2)]).unwrap();
    b.store(dst_elem, v, Some(MemoryAccess::ALIGNED), [Operand::LiteralBit32(2)]).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [gid]);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, [1, 1, 1]);

    let spv_bytes: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let spv_mod = atrium_spv_frontend::translate(&spv_bytes).expect("translate BDA f16 module");
    let mut func = atrium_gir::build::build(&spv_mod, 0).expect("lower BDA f16 module to GIR");
    atrium_gir::passes::optimize(&mut func);
    atrium_gir::verify::verify(&func).expect("GIR verify");

    let bin = compile(&func).expect("RDNA4 compile BDA f16 module");
    let dec = decode_all(&bin.code);
    let names: Vec<&str> = dec.iter().map(|d| d.inst).collect();
    assert!(names.contains(&"GLOBAL_LOAD_U16"), "expected GLOBAL_LOAD_U16: {names:?}");
    assert!(names.contains(&"GLOBAL_STORE_B16"), "expected GLOBAL_STORE_B16: {names:?}");
}

#[test]
fn wave44_f32_global_and_lds_atomics_compile() {
    use atrium_gir as g;

    let mut f = g::Function {
        name: "main".into(),
        stage: g::Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 4,
        buffers: vec![(0, 0)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = f.new_value(g::Ty::I32);
    let f1 = f.new_value(g::Ty::F32);
    let g_add = f.new_value(g::Ty::F32);
    let g_min = f.new_value(g::Ty::F32);
    let g_max = f.new_value(g::Ty::F32);
    let d_add = f.new_value(g::Ty::F32);
    let d_min = f.new_value(g::Ty::F32);
    let d_max = f.new_value(g::Ty::F32);
    let s1 = f.new_value(g::Ty::F32);
    let s2 = f.new_value(g::Ty::F32);
    let s3 = f.new_value(g::Ty::F32);
    f.body = vec![
        g::Node::Inst(g::Inst { result: Some(c0), op: g::Op::Const(0) }),
        g::Node::Inst(g::Inst { result: Some(f1), op: g::Op::Const(1.0f32.to_bits()) }),
        g::Node::Inst(g::Inst { result: Some(g_add), op: g::Op::Atomic(g::AtomicOp::FAdd, g::Space::Buffer { set: 0, binding: 0 }, c0, f1) }),
        g::Node::Inst(g::Inst { result: Some(g_min), op: g::Op::Atomic(g::AtomicOp::FMin, g::Space::Buffer { set: 0, binding: 0 }, c0, f1) }),
        g::Node::Inst(g::Inst { result: Some(g_max), op: g::Op::Atomic(g::AtomicOp::FMax, g::Space::Buffer { set: 0, binding: 0 }, c0, f1) }),
        g::Node::Inst(g::Inst { result: Some(d_add), op: g::Op::Atomic(g::AtomicOp::FAdd, g::Space::Workgroup, c0, f1) }),
        g::Node::Inst(g::Inst { result: Some(d_min), op: g::Op::Atomic(g::AtomicOp::FMin, g::Space::Workgroup, c0, f1) }),
        g::Node::Inst(g::Inst { result: Some(d_max), op: g::Op::Atomic(g::AtomicOp::FMax, g::Space::Workgroup, c0, f1) }),
        g::Node::Inst(g::Inst { result: Some(s1), op: g::Op::Bin(g::BinOp::FAdd, g_add, g_min) }),
        g::Node::Inst(g::Inst { result: Some(s2), op: g::Op::Bin(g::BinOp::FAdd, g_max, d_add) }),
        g::Node::Inst(g::Inst { result: Some(s3), op: g::Op::Bin(g::BinOp::FAdd, d_min, d_max) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Buffer { set: 0, binding: 0 }, c0, s1) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Buffer { set: 0, binding: 0 }, c0, s2) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Buffer { set: 0, binding: 0 }, c0, s3) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Return }),
    ];
    let bin = compile(&f).expect("Wave 44 f32 atomics must compile");
    let names: Vec<&str> = decode_all(&bin.code).into_iter().map(|d| d.inst).collect();
    for expected in [
        "GLOBAL_ATOMIC_ADD_F32",
        "GLOBAL_ATOMIC_MIN_NUM_F32",
        "GLOBAL_ATOMIC_MAX_NUM_F32",
        "DS_ADD_RTN_F32",
        "DS_MIN_NUM_RTN_F32",
        "DS_MAX_NUM_RTN_F32",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
}
