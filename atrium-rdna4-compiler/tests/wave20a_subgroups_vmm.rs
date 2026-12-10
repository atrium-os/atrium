//! Wave 20A: RDNA4 ISA decode tests for:
//! - VulkanMemoryModel (`OpMemoryBarrier` -> `GLOBAL_WBINV` + waitcnt)
//! - `shaderSubgroupExtendedTypes` (i8, i16, f16, i64 subgroup ops)
//! - `subgroupBroadcastDynamicId` (dynamic VGPR id -> `DS_BPERMUTE_B32`)

use atrium_rdna4_compiler::{compile, listing};
use atrium_rdna4_isa::decode;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, GroupOperation, MemoryModel, MemorySemantics, Scope, StorageClass,
};

fn assemble(b: rspirv::dr::Builder) -> Vec<u8> {
    b.module()
        .assemble()
        .into_iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

fn compile_spv_and_decode(spv: &[u8]) -> (Vec<atrium_rdna4_isa::Decoded>, String) {
    let m = atrium_spv_frontend::translate_with_options(
        spv,
        &atrium_spv_frontend::Options {
            native_subgroups: true,
            ..Default::default()
        },
    )
    .expect("frontend");
    let mut gir = atrium_gir::build::build(&m, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).expect("gir verify");
    let bin = compile(&gir).expect("rdna4 compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    let decoded = text
        .lines()
        .map(|line| {
            let pc: usize = line.split_once(':').unwrap().0.trim().parse().unwrap();
            decode(&bin.code[pc..]).unwrap()
        })
        .collect();
    (decoded, text)
}

#[test]
fn rdna4_vmm_memory_barrier_emits_global_wbinv_and_decodes() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::VulkanMemoryModel);
    b.capability(Capability::VulkanMemoryModelDeviceScope);
    b.memory_model(AddressingModel::Logical, MemoryModel::Vulkan);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let rarr = b.type_runtime_array(u32_ty);
    b.decorate(rarr, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c_dev = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, MemorySemantics::ACQUIRE_RELEASE.bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let ptr = b.access_chain(p_u32, None, ssbo, vec![c0, idx]).unwrap();
    let x = b.load(u32_ty, None, ptr, None, vec![]).unwrap();
    b.memory_barrier(c_dev, c_sem).unwrap();
    b.store(ptr, x, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [32u32, 1, 1]);

    let (decoded, _) = compile_spv_and_decode(&assemble(b));
    let wbinv_count = decoded.iter().filter(|d| d.inst == "GLOBAL_WBINV").count();
    assert!(
        wbinv_count >= 1,
        "expected GLOBAL_WBINV in VMM compute shader, got {:?}",
        decoded.iter().map(|d| d.inst).collect::<Vec<_>>()
    );
}

#[test]
fn rdna4_subgroup_extended_types_and_dynamic_broadcast_decode() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::Int8);
    b.capability(Capability::Int16);
    b.capability(Capability::Int64);
    b.capability(Capability::Float16);
    b.capability(Capability::StorageBuffer8BitAccess);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformVote);
    b.capability(Capability::GroupNonUniformArithmetic);
    b.capability(Capability::GroupNonUniformBallot);
    b.capability(Capability::GroupNonUniformShuffle);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let i8_ty = b.type_int(8, 1);
    let i16_ty = b.type_int(16, 1);
    let u32_ty = b.type_int(32, 0);
    let i64_ty = b.type_int(64, 1);
    let f16_ty = b.type_float(16, None);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let ssbo_struct = b.type_struct(vec![i64_ty, f16_ty, i16_ty, i8_ty]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.member_decorate(ssbo_struct, 1, Decoration::Offset, vec![Operand::LiteralBit32(8)]);
    b.member_decorate(ssbo_struct, 2, Decoration::Offset, vec![Operand::LiteralBit32(10)]);
    b.member_decorate(ssbo_struct, 3, Decoration::Offset, vec![Operand::LiteralBit32(12)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let p_i64 = b.type_pointer(None, StorageClass::StorageBuffer, i64_ty);
    let p_f16 = b.type_pointer(None, StorageClass::StorageBuffer, f16_ty);
    let p_i16 = b.type_pointer(None, StorageClass::StorageBuffer, i16_ty);
    let p_i8 = b.type_pointer(None, StorageClass::StorageBuffer, i8_ty);
    let ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c3 = b.constant_bit32(u32_ty, 3);
    let c_sg = b.constant_bit32(u32_ty, Scope::Subgroup as u32);
    let c_mask = b.constant_bit32(u32_ty, 0x1f);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let lane = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let dyn_id = b.bitwise_and(u32_ty, None, lane, c_mask).unwrap();

    let pi64 = b.access_chain(p_i64, None, ssbo, vec![c0]).unwrap();
    let v64 = b.load(i64_ty, None, pi64, None, vec![]).unwrap();
    let b64 = b.group_non_uniform_broadcast(i64_ty, None, c_sg, v64, dyn_id).unwrap();
    let s64 = b
        .group_non_uniform_i_add(i64_ty, None, c_sg, GroupOperation::InclusiveScan, b64, None)
        .unwrap();
    let eq64 = b.group_non_uniform_all_equal(bool_ty, None, c_sg, s64).unwrap();
    let r64 = b
        .group_non_uniform_s_min(i64_ty, None, c_sg, GroupOperation::ExclusiveScan, s64, None)
        .unwrap();
    let r64_final = b.select(i64_ty, None, eq64, s64, r64).unwrap();
    b.store(pi64, r64_final, None, vec![]).unwrap();

    let pf16 = b.access_chain(p_f16, None, ssbo, vec![c1]).unwrap();
    let vf16 = b.load(f16_ty, None, pf16, None, vec![]).unwrap();
    let af16 = b
        .group_non_uniform_f_add(f16_ty, None, c_sg, GroupOperation::Reduce, vf16, None)
        .unwrap();
    let bf16 = b.group_non_uniform_broadcast(f16_ty, None, c_sg, af16, dyn_id).unwrap();
    b.store(pf16, bf16, None, vec![]).unwrap();

    let pi16 = b.access_chain(p_i16, None, ssbo, vec![c2]).unwrap();
    let vi16 = b.load(i16_ty, None, pi16, None, vec![]).unwrap();
    let si16 = b
        .group_non_uniform_s_min(i16_ty, None, c_sg, GroupOperation::ExclusiveScan, vi16, None)
        .unwrap();
    b.store(pi16, si16, None, vec![]).unwrap();

    let pi8 = b.access_chain(p_i8, None, ssbo, vec![c3]).unwrap();
    let vi8 = b.load(i8_ty, None, pi8, None, vec![]).unwrap();
    let si8 = b
        .group_non_uniform_s_max(i8_ty, None, c_sg, GroupOperation::Reduce, vi8, None)
        .unwrap();
    b.store(pi8, si8, None, vec![]).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [32u32, 1, 1]);

    let (decoded, bin_text) = compile_spv_and_decode(&assemble(b));
    assert!(
        decoded.iter().any(|d| d.inst == "DS_BPERMUTE_B32"),
        "expected DS_BPERMUTE_B32 for dynamic Broadcast ID in:\n{bin_text}"
    );
}

#[test]
fn rdna4_f16_subword_private_load_store_and_broadcast_compiles() {
    use atrium_gir as g;

    let mut f = g::Function {
        name: "main".into(),
        stage: g::Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [4, 1, 1],
        types: vec![],
        privates: vec![4],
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
    let c0 = f.new_value(g::Ty::I32);
    let c2 = f.new_value(g::Ty::I32);
    let c_h0 = f.new_value(g::Ty::F16);
    let c_h1 = f.new_value(g::Ty::F16);
    let loaded = f.new_value(g::Ty::F16);
    let l16 = f.new_value(g::Ty::I16);
    let l32 = f.new_value(g::Ty::I32);
    let b32 = f.new_value(g::Ty::I32);
    let b16 = f.new_value(g::Ty::I16);
    let bcast = f.new_value(g::Ty::F16);
    f.body = vec![
        g::Node::Inst(g::Inst { result: Some(c0), op: g::Op::Const(0) }),
        g::Node::Inst(g::Inst { result: Some(c2), op: g::Op::Const(2) }),
        g::Node::Inst(g::Inst { result: Some(c_h0), op: g::Op::Const(0x3c00) }),
        g::Node::Inst(g::Inst { result: Some(c_h1), op: g::Op::Const(0x4000) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Private(0), c0, c_h0) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Private(0), c2, c_h1) }),
        g::Node::Inst(g::Inst { result: Some(loaded), op: g::Op::Load(g::Space::Private(0), c2) }),
        g::Node::Inst(g::Inst { result: Some(l16), op: g::Op::Bitcast(loaded) }),
        g::Node::Inst(g::Inst { result: Some(l32), op: g::Op::Conv(g::ConvOp::ZExt, l16) }),
        g::Node::Inst(g::Inst {
            result: Some(b32),
            op: g::Op::Subgroup(g::SubgroupOp::Broadcast, vec![l32, c0]),
        }),
        g::Node::Inst(g::Inst { result: Some(b16), op: g::Op::Conv(g::ConvOp::Trunc, b32) }),
        g::Node::Inst(g::Inst { result: Some(bcast), op: g::Op::Bitcast(b16) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Buffer { set: 0, binding: 0 }, c0, bcast) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Return }),
    ];
    let bin = compile(&f).expect("unaligned f16 private load/store must compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    assert!(!bin.code.is_empty());
}

#[test]
fn rdna4_dynamic_f16_private_array_load_and_broadcast_compiles() {
    use atrium_gir as g;

    let mut f = g::Function {
        name: "main".into(),
        stage: g::Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [4, 1, 1],
        types: vec![],
        privates: vec![256], // 128 F16 elements (matches subgroupbroadcast_float16_t ops[128])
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
    let c0 = f.new_value(g::Ty::I32);
    let c2 = f.new_value(g::Ty::I32);
    let c4 = f.new_value(g::Ty::I32);
    let c_h0 = f.new_value(g::Ty::F16);
    let c_h1 = f.new_value(g::Ty::F16);
    let c_h2 = f.new_value(g::Ty::F16);
    let dyn_off = f.new_value(g::Ty::I32);
    let loaded = f.new_value(g::Ty::F16);
    let l16 = f.new_value(g::Ty::I16);
    let l32 = f.new_value(g::Ty::I32);
    let b32 = f.new_value(g::Ty::I32);
    let b16 = f.new_value(g::Ty::I16);
    let bcast = f.new_value(g::Ty::F16);
    f.body = vec![
        g::Node::Inst(g::Inst { result: Some(c0), op: g::Op::Const(0) }),
        g::Node::Inst(g::Inst { result: Some(c2), op: g::Op::Const(2) }),
        g::Node::Inst(g::Inst { result: Some(c4), op: g::Op::Const(4) }),
        g::Node::Inst(g::Inst { result: Some(c_h0), op: g::Op::Const(0x3c00) }),
        g::Node::Inst(g::Inst { result: Some(c_h1), op: g::Op::Const(0x4000) }),
        g::Node::Inst(g::Inst { result: Some(c_h2), op: g::Op::Const(0x4200) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Private(0), c0, c_h0) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Private(0), c2, c_h1) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Private(0), c4, c_h2) }),
        g::Node::Inst(g::Inst {
            result: Some(dyn_off),
            op: g::Op::Load(g::Space::Buffer { set: 0, binding: 0 }, c0),
        }),
        g::Node::Inst(g::Inst { result: Some(loaded), op: g::Op::Load(g::Space::Private(0), dyn_off) }),
        g::Node::Inst(g::Inst { result: Some(l16), op: g::Op::Bitcast(loaded) }),
        g::Node::Inst(g::Inst { result: Some(l32), op: g::Op::Conv(g::ConvOp::ZExt, l16) }),
        g::Node::Inst(g::Inst {
            result: Some(b32),
            op: g::Op::Subgroup(g::SubgroupOp::Broadcast, vec![l32, dyn_off]),
        }),
        g::Node::Inst(g::Inst { result: Some(b16), op: g::Op::Conv(g::ConvOp::Trunc, b32) }),
        g::Node::Inst(g::Inst { result: Some(bcast), op: g::Op::Bitcast(b16) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Buffer { set: 0, binding: 0 }, c0, bcast) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Return }),
    ];
    let bin = compile(&f).expect("dynamic 128x F16 private array load + broadcast must compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    assert!(text.contains("V_CNDMASK_B32"), "expected mux in:\n{text}");
    assert!(text.contains("DS_BPERMUTE_B32"), "expected DS_BPERMUTE_B32 in:\n{text}");
}

#[test]
fn wave37_subgroup_broadcast_f16vec2_128_decodes_cleanly() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformBallot);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let i32_t = b.type_int(32, 1);
    let f16_t = b.type_float(16, None);
    let v2f16 = b.type_vector(f16_t, 2);
    let v4u = b.type_vector(u32_t, 4);
    let bvec2 = b.type_vector(bool_t, 2);
    let fn_t = b.type_function(void, []);

    let c128 = b.constant_bit32(u32_t, 128);
    let arr128 = b.type_array(v2f16, c128);
    let p_fn_arr = b.type_pointer(None, StorageClass::Function, arr128);
    let p_fn_v2 = b.type_pointer(None, StorageClass::Function, v2f16);
    let p_fn_i32 = b.type_pointer(None, StorageClass::Function, i32_t);
    let p_fn_u32 = b.type_pointer(None, StorageClass::Function, u32_t);

    let r_v2 = b.type_runtime_array(v2f16);
    b.decorate(r_v2, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st_data = b.type_struct([r_v2]);
    b.decorate(st_data, Decoration::Block, []);
    b.member_decorate(st_data, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo_data = b.type_pointer(None, StorageClass::StorageBuffer, st_data);
    let p_ssbo_v2 = b.type_pointer(None, StorageClass::StorageBuffer, v2f16);
    let v_data = b.variable(p_ssbo_data, None, StorageClass::StorageBuffer, None);
    b.decorate(v_data, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_data, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let r_u32 = b.type_runtime_array(u32_t);
    b.decorate(r_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st_res = b.type_struct([r_u32]);
    b.decorate(st_res, Decoration::Block, []);
    b.member_decorate(st_res, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo_res = b.type_pointer(None, StorageClass::StorageBuffer, st_res);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let v_res = b.variable(p_ssbo_res, None, StorageClass::StorageBuffer, None);
    b.decorate(v_res, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_res, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_t);
    let v_sg_sz = b.variable(p_in_u32, None, StorageClass::Input, None);
    b.decorate(v_sg_sz, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::SubgroupSize)]);
    let v_sg_id = b.variable(p_in_u32, None, StorageClass::Input, None);
    b.decorate(v_sg_id, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::SubgroupLocalInvocationId)]);

    let uvec3 = b.type_vector(u32_t, 3);
    let p_in_v3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let v_gid = b.variable(p_in_v3, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0_u = b.constant_bit32(u32_t, 0);
    let c3_u = b.constant_bit32(u32_t, 3);
    let c3_pass = b.constant_bit32(u32_t, 3);
    let c0_i = b.constant_bit32(i32_t, 0);
    let c1_i = b.constant_bit32(i32_t, 1);
    let c_true = b.constant_true(bool_t);

    let k_u: Vec<_> = (0u32..128).map(|k| b.constant_bit32(u32_t, k)).collect();
    let k_i: Vec<_> = (0i32..128).map(|k| b.constant_bit32(i32_t, k as u32)).collect();

    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    let entry_lbl = b.begin_block(None).unwrap();
    let v_ops = b.variable(p_fn_arr, None, StorageClass::Function, None);
    let v_tmp = b.variable(p_fn_u32, None, StorageClass::Function, None);
    let v_idx = b.variable(p_fn_i32, None, StorageClass::Function, None);
    b.store(v_tmp, c3_pass, None, []).unwrap();

    let mask = b.group_non_uniform_ballot(v4u, None, c3_u, c_true).unwrap();
    let sg_id = b.load(u32_t, None, v_sg_id, None, []).unwrap();
    let p_d = b.access_chain(p_ssbo_v2, None, v_data, [c0_i, sg_id]).unwrap();
    let d_val = b.load(v2f16, None, p_d, None, []).unwrap();
    for k in 0..128 {
        let br = b.group_non_uniform_broadcast(v2f16, None, c3_u, d_val, k_u[k]).unwrap();
        let p_slot = b.access_chain(p_fn_v2, None, v_ops, [k_i[k]]).unwrap();
        b.store(p_slot, br, None, []).unwrap();
    }
    b.store(v_idx, c0_i, None, []).unwrap();
    let hdr = b.id();
    let body = b.id();
    let cont = b.id();
    let merge = b.id();
    b.branch(hdr).unwrap();
    b.begin_block(Some(hdr)).unwrap();
    let cur_i = b.load(i32_t, None, v_idx, None, []).unwrap();
    let cur_u = b.bitcast(u32_t, None, cur_i).unwrap();
    let sz = b.load(u32_t, None, v_sg_sz, None, []).unwrap();
    let cond = b.u_less_than(bool_t, None, cur_u, sz).unwrap();
    b.loop_merge(merge, cont, rspirv::spirv::LoopControl::NONE, []).unwrap();
    b.branch_conditional(cond, body, merge, []).unwrap();
    b.begin_block(Some(body)).unwrap();
    let active = b.group_non_uniform_ballot_bit_extract(bool_t, None, c3_u, mask, cur_u).unwrap();
    let p_op = b.access_chain(p_fn_v2, None, v_ops, [cur_i]).unwrap();
    let op_v = b.load(v2f16, None, p_op, None, []).unwrap();
    let p_dat = b.access_chain(p_ssbo_v2, None, v_data, [c0_i, cur_i]).unwrap();
    let dat_v = b.load(v2f16, None, p_dat, None, []).unwrap();
    let neq_v = b.f_unord_not_equal(bvec2, None, op_v, dat_v).unwrap();
    let any_neq = b.any(bool_t, None, neq_v).unwrap();
    let bad = b.logical_and(bool_t, None, active, any_neq).unwrap();
    let t_fail = b.id();
    let t_merge = b.id();
    b.selection_merge(t_merge, rspirv::spirv::SelectionControl::NONE).unwrap();
    b.branch_conditional(bad, t_fail, t_merge, []).unwrap();
    b.begin_block(Some(t_fail)).unwrap();
    b.store(v_tmp, c0_u, None, []).unwrap();
    b.branch(t_merge).unwrap();
    b.begin_block(Some(t_merge)).unwrap();
    b.branch(cont).unwrap();
    b.begin_block(Some(cont)).unwrap();
    let next_i = b.i_add(i32_t, None, cur_i, c1_i).unwrap();
    b.store(v_idx, next_i, None, []).unwrap();
    b.branch(hdr).unwrap();
    b.begin_block(Some(merge)).unwrap();
    let gid = b.load(uvec3, None, v_gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let out_v = b.load(u32_t, None, v_tmp, None, []).unwrap();
    let p_out = b.access_chain(p_ssbo_u32, None, v_res, [c0_i, gx]).unwrap();
    b.store(p_out, out_v, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    let _ = entry_lbl;

    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_data, v_res, v_sg_sz, v_sg_id, v_gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [1, 1, 1]);

    let spv = assemble(b);
    let m_ir = atrium_spv_frontend::translate_with_options(
        &spv,
        &atrium_spv_frontend::Options {
            native_subgroups: true,
            ..Default::default()
        },
    )
    .expect("frontend");
    let mut gir = atrium_gir::build::build(&m_ir, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).expect("gir verify");
    let bin = compile(&gir).expect("compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    let bad_readlanes: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("V_READLANE_B32") && (l.contains("lit=") || l.contains("(\"SRC1\", 255)")))
        .collect();
    assert!(
        bad_readlanes.is_empty(),
        "V_READLANE_B32 must never emit SRC1=255 / literal:\n{}",
        bad_readlanes.join("\n")
    );
}

#[test]
fn wave37_subgroup_broadcast_f16vec2_exact_cts_interp_and_isa() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformBallot);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let i32_t = b.type_int(32, 1);
    let f16_t = b.type_float(16, None);
    let v2f16 = b.type_vector(f16_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v4u = b.type_vector(u32_t, 4);
    let bvec2 = b.type_vector(bool_t, 2);
    let fn_t = b.type_function(void, []);

    let sc_x = b.spec_constant_bit32(u32_t, 1);
    let sc_y = b.spec_constant_bit32(u32_t, 1);
    let sc_z = b.spec_constant_bit32(u32_t, 1);
    b.decorate(sc_x, Decoration::SpecId, [Operand::LiteralBit32(0)]);
    b.decorate(sc_y, Decoration::SpecId, [Operand::LiteralBit32(1)]);
    b.decorate(sc_z, Decoration::SpecId, [Operand::LiteralBit32(2)]);
    let wg_sz = b.spec_constant_composite(v3u, [sc_x, sc_y, sc_z]);
    b.decorate(wg_sz, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorkgroupSize)]);

    let c128 = b.constant_bit32(u32_t, 128);
    let arr128 = b.type_array(v2f16, c128);
    let p_fn_arr = b.type_pointer(None, StorageClass::Function, arr128);
    let p_fn_v2 = b.type_pointer(None, StorageClass::Function, v2f16);
    let p_fn_i32 = b.type_pointer(None, StorageClass::Function, i32_t);
    let p_fn_u32 = b.type_pointer(None, StorageClass::Function, u32_t);

    let r_v2 = b.type_runtime_array(v2f16);
    b.decorate(r_v2, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st_data = b.type_struct([r_v2]);
    b.decorate(st_data, Decoration::Block, []);
    b.member_decorate(st_data, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo_data = b.type_pointer(None, StorageClass::StorageBuffer, st_data);
    let p_ssbo_v2 = b.type_pointer(None, StorageClass::StorageBuffer, v2f16);
    let v_data = b.variable(p_ssbo_data, None, StorageClass::StorageBuffer, None);
    b.decorate(v_data, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_data, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let r_u32 = b.type_runtime_array(u32_t);
    b.decorate(r_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st_res = b.type_struct([r_u32]);
    b.decorate(st_res, Decoration::Block, []);
    b.member_decorate(st_res, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo_res = b.type_pointer(None, StorageClass::StorageBuffer, st_res);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let v_res = b.variable(p_ssbo_res, None, StorageClass::StorageBuffer, None);
    b.decorate(v_res, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_res, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_t);
    let v_sg_sz = b.variable(p_in_u32, None, StorageClass::Input, None);
    b.decorate(v_sg_sz, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::SubgroupSize)]);
    let v_sg_id = b.variable(p_in_u32, None, StorageClass::Input, None);
    b.decorate(v_sg_id, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::SubgroupLocalInvocationId)]);

    let p_in_v3 = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_in_v3, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0_u = b.constant_bit32(u32_t, 0);
    let c3_u = b.constant_bit32(u32_t, 3);
    let c3_pass = b.constant_bit32(u32_t, 3);
    let c0_i = b.constant_bit32(i32_t, 0);
    let c1_i = b.constant_bit32(i32_t, 1);
    let c_true = b.constant_true(bool_t);

    let k_u: Vec<_> = (0u32..128).map(|k| b.constant_bit32(u32_t, k)).collect();
    let k_i: Vec<_> = (0i32..128).map(|k| b.constant_bit32(i32_t, k as u32)).collect();

    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let v_ops = b.variable(p_fn_arr, None, StorageClass::Function, None);
    let v_tmp = b.variable(p_fn_u32, None, StorageClass::Function, None);
    let v_idx = b.variable(p_fn_i32, None, StorageClass::Function, None);
    b.store(v_tmp, c3_pass, None, []).unwrap();

    let mask = b.group_non_uniform_ballot(v4u, None, c3_u, c_true).unwrap();
    let sg_id = b.load(u32_t, None, v_sg_id, None, []).unwrap();
    let p_d = b.access_chain(p_ssbo_v2, None, v_data, [c0_i, sg_id]).unwrap();
    let d_val = b.load(v2f16, None, p_d, None, []).unwrap();
    for k in 0..128 {
        let br = b.group_non_uniform_broadcast(v2f16, None, c3_u, d_val, k_u[k]).unwrap();
        let p_slot = b.access_chain(p_fn_v2, None, v_ops, [k_i[k]]).unwrap();
        b.store(p_slot, br, None, []).unwrap();
    }
    b.store(v_idx, c0_i, None, []).unwrap();
    let hdr = b.id();
    let body = b.id();
    let sc_rhs = b.id();
    let sc_merge = b.id();
    let t_fail = b.id();
    let t_merge = b.id();
    let cont = b.id();
    let merge = b.id();
    b.branch(hdr).unwrap();
    b.begin_block(Some(hdr)).unwrap();
    let cur_i = b.load(i32_t, None, v_idx, None, []).unwrap();
    let cur_u = b.bitcast(u32_t, None, cur_i).unwrap();
    let sz = b.load(u32_t, None, v_sg_sz, None, []).unwrap();
    let cond = b.u_less_than(bool_t, None, cur_u, sz).unwrap();
    b.loop_merge(merge, cont, rspirv::spirv::LoopControl::NONE, []).unwrap();
    b.branch_conditional(cond, body, merge, []).unwrap();

    let body_lbl = body;
    b.begin_block(Some(body)).unwrap();
    let active = b.group_non_uniform_ballot_bit_extract(bool_t, None, c3_u, mask, cur_u).unwrap();
    b.selection_merge(sc_merge, rspirv::spirv::SelectionControl::NONE).unwrap();
    b.branch_conditional(active, sc_rhs, sc_merge, []).unwrap();

    b.begin_block(Some(sc_rhs)).unwrap();
    let p_op = b.access_chain(p_fn_v2, None, v_ops, [cur_i]).unwrap();
    let op_v = b.load(v2f16, None, p_op, None, []).unwrap();
    let p_dat = b.access_chain(p_ssbo_v2, None, v_data, [c0_i, cur_i]).unwrap();
    let dat_v = b.load(v2f16, None, p_dat, None, []).unwrap();
    let neq_v = b.f_unord_not_equal(bvec2, None, op_v, dat_v).unwrap();
    let any_neq = b.any(bool_t, None, neq_v).unwrap();
    b.branch(sc_merge).unwrap();

    b.begin_block(Some(sc_merge)).unwrap();
    let phi = b.phi(bool_t, None, [(active, body_lbl), (any_neq, sc_rhs)]).unwrap();
    b.selection_merge(t_merge, rspirv::spirv::SelectionControl::NONE).unwrap();
    b.branch_conditional(phi, t_fail, t_merge, []).unwrap();
    b.begin_block(Some(t_fail)).unwrap();
    b.store(v_tmp, c0_u, None, []).unwrap();
    b.branch(t_merge).unwrap();
    b.begin_block(Some(t_merge)).unwrap();
    b.branch(cont).unwrap();
    b.begin_block(Some(cont)).unwrap();
    let next_i = b.i_add(i32_t, None, cur_i, c1_i).unwrap();
    b.store(v_idx, next_i, None, []).unwrap();
    b.branch(hdr).unwrap();
    b.begin_block(Some(merge)).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let out_v = b.load(u32_t, None, v_tmp, None, []).unwrap();
    let p_out = b.access_chain(p_ssbo_u32, None, v_res, [c0_i, gx]).unwrap();
    b.store(p_out, out_v, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_data, v_res, v_sg_sz, v_sg_id, v_gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [1, 1, 1]);

    let spv = assemble(b);
    let mut opts = atrium_spv_frontend::Options {
        native_subgroups: true,
        builtin_blocks: true,
        ..Default::default()
    };
    opts.spec_overrides.insert(0, 64);
    let m_ir = atrium_spv_frontend::translate_with_options(&spv, &opts).expect("frontend");
    let mut gir = atrium_gir::build::build(&m_ir, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).expect("gir verify");

    // 1. Check GIR interpreter with 64 lanes.
    let mut data_bytes = Vec::with_capacity(64 * 4);
    for i in 0u16..64 {
        let f0: u16 = 0x3c00 + i; // finite positive f16s around 1.0
        let f1: u16 = 0x4000 + i; // finite positive f16s around 2.0
        data_bytes.extend_from_slice(&f0.to_le_bytes());
        data_bytes.extend_from_slice(&f1.to_le_bytes());
    }
    let mut bufs = atrium_gir::interp::Buffers::new();
    bufs.insert((0, 1), data_bytes);
    bufs.insert((0, 0), vec![0u8; 64 * 4]);
    atrium_gir::interp::run(&gir, [1, 1, 1], &mut bufs).expect("gir interp");
    let res_bytes = &bufs[&(0, 0)];
    let got: Vec<u32> = res_bytes.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    assert!(
        got.iter().all(|&x| x == 3),
        "GIR interpreter failed exact CTS pattern: {got:?}\nGIR:\n{gir}"
    );
    let bin = compile(&gir).expect("compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    let mut cndmask_count = 0usize;
    let mut readlane_count = 0usize;
    let mut cvt_f16_count = 0usize;
    for line in text.lines() {
        if line.contains("V_CNDMASK_B32") {
            cndmask_count += 1;
            let s2 = line
                .split("(\"SRC2\", ")
                .nth(1)
                .and_then(|s| s.split(')').next())
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or_else(|| panic!("V_CNDMASK_B32 without SRC2 on line: {line}"));
            assert!(
                s2 < 255,
                "V_CNDMASK_B32 SRC2 must be SGPR/const (< 255), got {s2} on line: {line}"
            );
        }
        if line.contains("V_READLANE_B32") {
            readlane_count += 1;
            let s1 = line
                .split("(\"SRC1\", ")
                .nth(1)
                .and_then(|s| s.split(')').next())
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or_else(|| panic!("V_READLANE_B32 without SRC1 on line: {line}"));
            assert!(
                s1 < 255,
                "V_READLANE_B32 lane selector SRC1 must be SGPR/inline const (< 255), got {s1} on line: {line}"
            );
        }
        if line.contains("V_CVT_F32_F16") {
            cvt_f16_count += 1;
            assert!(
                line.contains("\"OPSEL\""),
                "V_CVT_F32_F16 must stay in VOP3 (not True16 VOP1): {line}"
            );
        }
    }
    assert!(
        cndmask_count > 0 && readlane_count > 0 && cvt_f16_count > 0,
        "expected V_CNDMASK_B32, V_READLANE_B32, and V_CVT_F32_F16 in ISA"
    );
}

#[test]
fn wave44_subgroup_rotate_and_clustered_rotate_compile() {
    use atrium_gir as g;

    let mut f = g::Function {
        name: "main".into(),
        stage: g::Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [32, 1, 1],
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
    let c0 = f.new_value(g::Ty::I32);
    let c1 = f.new_value(g::Ty::I32);
    let c8 = f.new_value(g::Ty::I32);
    let lid = f.new_value(g::Ty::I32);
    let r_full = f.new_value(g::Ty::I32);
    let r_cl = f.new_value(g::Ty::I32);
    let sum = f.new_value(g::Ty::I32);
    f.body = vec![
        g::Node::Inst(g::Inst { result: Some(c0), op: g::Op::Const(0) }),
        g::Node::Inst(g::Inst { result: Some(c1), op: g::Op::Const(1) }),
        g::Node::Inst(g::Inst { result: Some(c8), op: g::Op::Const(8) }),
        g::Node::Inst(g::Inst { result: Some(lid), op: g::Op::Builtin(g::Builtin::LocalIndex) }),
        g::Node::Inst(g::Inst { result: Some(r_full), op: g::Op::Subgroup(g::SubgroupOp::Rotate, vec![lid, c1]) }),
        g::Node::Inst(g::Inst { result: Some(r_cl), op: g::Op::Subgroup(g::SubgroupOp::Rotate, vec![lid, c1, c8]) }),
        g::Node::Inst(g::Inst { result: Some(sum), op: g::Op::Bin(g::BinOp::IAdd, r_full, r_cl) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Buffer { set: 0, binding: 0 }, c0, sum) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Return }),
    ];
    let bin = compile(&f).expect("SubgroupOp::Rotate must compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    assert!(text.contains("DS_BPERMUTE_B32"), "expected DS_BPERMUTE_B32:\n{text}");
}

#[test]
fn rdna4_wave45_read_clock_emits_sendmsg_rtn_and_wait_kmcnt() {
    use atrium_gir as g;

    let mut f = g::Function {
        name: "clock".into(),
        stage: g::Stage::Compute,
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
    let c0 = f.new_value(g::Ty::I32);
    let clk = f.new_value(g::Ty::I64);
    f.body = vec![
        g::Node::Inst(g::Inst { result: Some(c0), op: g::Op::Const(0) }),
        g::Node::Inst(g::Inst { result: Some(clk), op: g::Op::ReadClock { device_scope: true } }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Store(g::Space::Buffer { set: 0, binding: 0 }, c0, clk) }),
        g::Node::Inst(g::Inst { result: None, op: g::Op::Return }),
    ];
    let bin = compile(&f).expect("Op::ReadClock must compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    assert!(text.contains("S_SENDMSG_RTN_B64"), "expected S_SENDMSG_RTN_B64:\n{text}");
    assert!(text.contains("S_WAIT_KMCNT"), "expected S_WAIT_KMCNT:\n{text}");
}
