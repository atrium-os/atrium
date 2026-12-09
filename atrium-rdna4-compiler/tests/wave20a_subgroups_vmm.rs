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
