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
