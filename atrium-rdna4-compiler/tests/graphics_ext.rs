//! Graphics extension tests: 16 VS outputs / PS inputs (flat, smooth, noperspective),
//! MRT0..MRT3 + gl_FragDepth (MRTZ) + gl_FragCoord + gl_FrontFacing,
//! OpDPdx/OpDPdy/OpFwidth, OpKill/OpDemote, gl_VertexIndex/gl_InstanceIndex,
//! and VS/FS UBO/SSBO/push-constants/descriptor-table access.

use atrium_gir::*;
use atrium_rdna4_compiler::{
    compile, listing,
    vertex_fetch::{self, VertexAttribute},
};
use atrium_rdna4_isa::decode;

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

#[test]
fn sixteen_varyings_flat_smooth_noperspective() {
    // Vertex shader with 16 Location outputs (0..15) and VertexIndex + InstanceIndex.
    let mut vs = Function {
        name: "vs_16".into(),
        stage: Stage::Vertex,
        inputs: vec![Input { location: 0, ty: Ty::V(Scalar::F32, 3), interp: Interp::Smooth }],
        outputs: std::iter::once(Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) })
            .chain((0..16).map(|loc| Output { kind: OutputKind::Location(loc), ty: Ty::V(Scalar::F32, 4) }))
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
    let z = vs.new_value(Ty::I32);
    let one = vs.new_value(Ty::F32);
    let p = vs.new_value(Ty::V(Scalar::F32, 3));
    let vi = vs.new_value(Ty::I32);
    let ii = vs.new_value(Ty::I32);
    let vi_f = vs.new_value(Ty::F32);
    let ii_f = vs.new_value(Ty::F32);
    let px = vs.new_value(Ty::F32);
    let py = vs.new_value(Ty::F32);
    let pz = vs.new_value(Ty::F32);
    let pos = vs.new_value(Ty::V(Scalar::F32, 4));
    vs.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    vs.body.push(Node::Inst(Inst { result: Some(one), op: Op::Const(1.0f32.to_bits()) }));
    vs.body.push(Node::Inst(Inst { result: Some(p), op: Op::Load(Space::Input(0), z) }));
    vs.body.push(Node::Inst(Inst { result: Some(vi), op: Op::Builtin(Builtin::VertexIndex) }));
    vs.body.push(Node::Inst(Inst { result: Some(ii), op: Op::Builtin(Builtin::InstanceIndex) }));
    vs.body.push(Node::Inst(Inst { result: Some(vi_f), op: Op::Conv(ConvOp::SToF, vi) }));
    vs.body.push(Node::Inst(Inst { result: Some(ii_f), op: Op::Conv(ConvOp::SToF, ii) }));
    vs.body.push(Node::Inst(Inst { result: Some(px), op: Op::Extract(p, 0) }));
    vs.body.push(Node::Inst(Inst { result: Some(py), op: Op::Extract(p, 1) }));
    vs.body.push(Node::Inst(Inst { result: Some(pz), op: Op::Extract(p, 2) }));
    vs.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![px, py, pz, one]) }));
    let mut exports = vec![pos];
    for loc in 0..16u32 {
        let c = vs.new_value(Ty::F32);
        let v = vs.new_value(Ty::V(Scalar::F32, 4));
        vs.body.push(Node::Inst(Inst { result: Some(c), op: Op::Const((loc as f32).to_bits()) }));
        vs.body.push(Node::Inst(Inst { result: Some(v), op: Op::Construct(vec![vi_f, ii_f, c, one]) }));
        exports.push(v);
    }
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Export(exports) }));
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let vs_bin = vertex_fetch::compile(&vs, &[vertex_fetch::PACKED_POSITION]).unwrap();
    assert_eq!(vs_bin.vs_params.len(), 16);
    assert_eq!(vs_bin.abi.vs_params, 16);
    let vs_ops = decode_all(&vs_bin.code);
    assert_eq!(vs_ops.iter().filter(|o| o.inst == "BUFFER_STORE_B128").count(), 16);

    // Fragment shader consuming 16 inputs across Smooth, Flat, and NoPerspective modes.
    let ps_inputs: Vec<Input> = (0..16u32)
        .map(|loc| Input {
            location: loc,
            ty: Ty::V(Scalar::F32, 4),
            interp: match loc % 3 {
                0 => Interp::Smooth,
                1 => Interp::Flat,
                _ => Interp::NoPerspective,
            },
        })
        .collect();
    let mut ps = Function {
        name: "ps_16".into(),
        stage: Stage::Fragment,
        inputs: ps_inputs,
        outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }],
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
    let pz = ps.new_value(Ty::I32);
    ps.body.push(Node::Inst(Inst { result: Some(pz), op: Op::Const(0) }));
    let mut acc: Option<ValueId> = None;
    for idx in 0..16u32 {
        let v = ps.new_value(Ty::V(Scalar::F32, 4));
        let x = ps.new_value(Ty::F32);
        ps.body.push(Node::Inst(Inst { result: Some(v), op: Op::Load(Space::Input(idx), pz) }));
        ps.body.push(Node::Inst(Inst { result: Some(x), op: Op::Extract(v, 0) }));
        acc = Some(match acc {
            None => x,
            Some(prev) => {
                let s = ps.new_value(Ty::F32);
                ps.body.push(Node::Inst(Inst { result: Some(s), op: Op::Bin(BinOp::FAdd, prev, x) }));
                s
            }
        });
    }
    let a = acc.unwrap();
    let out_v = ps.new_value(Ty::V(Scalar::F32, 4));
    ps.body.push(Node::Inst(Inst { result: Some(out_v), op: Op::Construct(vec![a, a, a, a]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![out_v]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let ps_bin = compile(&ps).unwrap();
    assert_eq!(ps_bin.ps_inputs.len(), 16);
    assert_eq!(atrium_rdna4_compiler::ps_input::LINEAR_CENTER, 1 << 5);
    assert!(ps_bin.ps_input_ena & atrium_rdna4_compiler::ps_input::PERSP_CENTER != 0);
    assert!(ps_bin.ps_input_ena & atrium_rdna4_compiler::ps_input::LINEAR_CENTER != 0);
    let ps_ops = decode_all(&ps_bin.code);
    assert_eq!(ps_ops.iter().filter(|o| o.inst == "DS_PARAM_LOAD").count(), 64);
    assert!(ps_ops.iter().any(|o| o.inst == "V_INTERP_P10_F32"));

    // Exceeding 16 varyings must be rejected.
    ps.inputs.push(Input { location: 16, ty: Ty::F32, interp: Interp::Smooth });
    assert!(compile(&ps).is_err());
}

#[test]
fn mrt0_to_mrt3_fragdepth_fragcoord_frontfacing() {
    let mut ps = Function {
        name: "ps_mrt".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![
            Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) },
            Output { kind: OutputKind::Location(1), ty: Ty::V(Scalar::F32, 4) },
            Output { kind: OutputKind::Location(2), ty: Ty::V(Scalar::F32, 4) },
            Output { kind: OutputKind::Location(3), ty: Ty::V(Scalar::F32, 4) },
            Output { kind: OutputKind::FragDepth, ty: Ty::F32 },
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
    let fc = ps.new_value(Ty::V(Scalar::F32, 4));
    let ff = ps.new_value(Ty::BOOL);
    let fz = ps.new_value(Ty::F32);
    let fo = ps.new_value(Ty::F32);
    let ff_f = ps.new_value(Ty::F32);
    let c0 = ps.new_value(Ty::V(Scalar::F32, 4));
    let c1 = ps.new_value(Ty::V(Scalar::F32, 4));
    let c2 = ps.new_value(Ty::V(Scalar::F32, 4));
    let c3 = ps.new_value(Ty::V(Scalar::F32, 4));
    let z = ps.new_value(Ty::F32);
    let fw = ps.new_value(Ty::F32);

    ps.body.push(Node::Inst(Inst { result: Some(fc), op: Op::Builtin(Builtin::FragCoord) }));
    ps.body.push(Node::Inst(Inst { result: Some(ff), op: Op::Builtin(Builtin::FrontFacing) }));
    ps.body.push(Node::Inst(Inst { result: Some(fz), op: Op::Const(0.0f32.to_bits()) }));
    ps.body.push(Node::Inst(Inst { result: Some(fo), op: Op::Const(1.0f32.to_bits()) }));
    ps.body.push(Node::Inst(Inst { result: Some(ff_f), op: Op::Select(ff, fo, fz) }));
    ps.body.push(Node::Inst(Inst { result: Some(z), op: Op::Extract(fc, 2) }));
    ps.body.push(Node::Inst(Inst { result: Some(fw), op: Op::Extract(fc, 3) }));
    ps.body.push(Node::Inst(Inst { result: Some(c0), op: Op::Construct(vec![ff_f, fz, fz, fo]) }));
    ps.body.push(Node::Inst(Inst { result: Some(c1), op: Op::Construct(vec![fz, fw, fz, fo]) }));
    ps.body.push(Node::Inst(Inst { result: Some(c2), op: Op::Construct(vec![fz, fz, z, fo]) }));
    ps.body.push(Node::Inst(Inst { result: Some(c3), op: Op::Construct(vec![fo, fo, fo, fo]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![c0, c1, c2, c3, z]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&ps).unwrap();
    // Depth (MRTZ = target 8) must come first, followed by MRT0..3.
    assert_eq!(bin.exports, vec![(8, 0x1), (0, 0xf), (1, 0xf), (2, 0xf), (3, 0xf)]);
    assert!(bin.ps_input_ena & atrium_rdna4_compiler::ps_input::FRONT_FACE != 0);
    assert!(bin.ps_input_ena & atrium_rdna4_compiler::ps_input::POS_Z_FLOAT != 0);
    assert!(bin.ps_input_ena & atrium_rdna4_compiler::ps_input::POS_W_FLOAT != 0);
    let ops = decode_all(&bin.code);
    assert!(ops.iter().any(|o| o.inst == "V_RCP_F32"));
    let exp_tgts: Vec<u64> = ops
        .iter()
        .filter(|o| o.inst == "EXPORT")
        .map(|o| o.fields.iter().find(|(k, _)| *k == "TGT").unwrap().1)
        .collect();
    assert_eq!(exp_tgts, vec![8, 0, 1, 2, 3]);
}

#[test]
fn quad_derivatives_kill_demote_and_descriptor_table_in_vs_ps() {
    // Fragment shader using quad derivatives, Demote, Discard, push constants, and >6 buffers (descriptor table).
    let buffers: Vec<(u32, u32)> = (0..8).map(|b| (0, b)).collect();
    let mut ps = Function {
        name: "ps_deriv_demote".into(),
        stage: Stage::Fragment,
        inputs: vec![Input { location: 0, ty: Ty::F32, interp: Interp::Smooth }],
        outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: buffers.clone(),
        push_bytes: 16,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let z = ps.new_value(Ty::I32);
    let x = ps.new_value(Ty::F32);
    let p_off = ps.new_value(Ty::I32);
    let push_val = ps.new_value(Ty::F32);
    let ubo_val = ps.new_value(Ty::F32);
    let th = ps.new_value(Ty::F32);
    let cond_demote = ps.new_value(Ty::BOOL);
    let cond_kill = ps.new_value(Ty::BOOL);
    let dx = ps.new_value(Ty::F32);
    let dy = ps.new_value(Ty::F32);
    let fw = ps.new_value(Ty::F32);
    let sum = ps.new_value(Ty::F32);
    let out_v = ps.new_value(Ty::V(Scalar::F32, 4));

    ps.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    ps.body.push(Node::Inst(Inst { result: Some(p_off), op: Op::Const(0) }));
    ps.body.push(Node::Inst(Inst { result: Some(x), op: Op::Load(Space::Input(0), z) }));
    ps.body.push(Node::Inst(Inst { result: Some(push_val), op: Op::Load(Space::Push, p_off) }));
    ps.body.push(Node::Inst(Inst { result: Some(ubo_val), op: Op::Load(Space::Buffer { set: 0, binding: 6 }, p_off) }));
    ps.body.push(Node::Inst(Inst { result: Some(th), op: Op::Const(0.5f32.to_bits()) }));
    ps.body.push(Node::Inst(Inst { result: Some(cond_demote), op: Op::Cmp(CmpOp::FOLt, x, th) }));
    ps.body.push(Node::If {
        cond: cond_demote,
        then: vec![Node::Inst(Inst { result: None, op: Op::Demote })],
        els: vec![],
        results: vec![],
    });
    ps.body.push(Node::Inst(Inst { result: Some(dx), op: Op::Deriv(DerivOp::DPdx, x) }));
    ps.body.push(Node::Inst(Inst { result: Some(dy), op: Op::Deriv(DerivOp::DPdy, x) }));
    ps.body.push(Node::Inst(Inst { result: Some(fw), op: Op::Deriv(DerivOp::Fwidth, x) }));
    // Store derivative result to SSBO binding 0 (side effect must be masked to surviving non-helper lanes!).
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, p_off, fw) }));
    ps.body.push(Node::Inst(Inst { result: Some(cond_kill), op: Op::Cmp(CmpOp::FOLt, dx, th) }));
    ps.body.push(Node::If {
        cond: cond_kill,
        then: vec![Node::Inst(Inst { result: None, op: Op::Discard })],
        els: vec![],
        results: vec![],
    });
    ps.body.push(Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::FAdd, push_val, ubo_val) }));
    ps.body.push(Node::Inst(Inst { result: Some(out_v), op: Op::Construct(vec![dx, dy, fw, sum]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![out_v]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&ps).unwrap();
    assert!(bin.abi.descriptor_table);
    assert_eq!(bin.abi.desc_table_sgpr(), Some(0));
    assert_eq!(bin.abi.push_sgpr(), Some(2));
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("S_WQM_B32"), "expected whole-quad mode:\n{text}");
    assert!(text.contains("dpp=0x"), "expected DPP16 quad permutations:\n{text}");
    assert!(text.contains("GLOBAL_STORE_B32"), "\n{text}");

    // Also compile a VS using >6 buffers + push constants + vertex attribute.
    let mut vs = Function {
        name: "vs_desc".into(),
        stage: Stage::Vertex,
        inputs: vec![Input { location: 0, ty: Ty::V(Scalar::F32, 3), interp: Interp::Smooth }],
        outputs: vec![Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) }],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers,
        push_bytes: 16,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let vz = vs.new_value(Ty::I32);
    let vp = vs.new_value(Ty::V(Scalar::F32, 3));
    let vpush = vs.new_value(Ty::F32);
    let vbuf = vs.new_value(Ty::F32);
    let vx = vs.new_value(Ty::F32);
    let vy = vs.new_value(Ty::F32);
    let vsum = vs.new_value(Ty::F32);
    let vpos = vs.new_value(Ty::V(Scalar::F32, 4));
    vs.body.push(Node::Inst(Inst { result: Some(vz), op: Op::Const(0) }));
    vs.body.push(Node::Inst(Inst { result: Some(vp), op: Op::Load(Space::Input(0), vz) }));
    vs.body.push(Node::Inst(Inst { result: Some(vpush), op: Op::Load(Space::Push, vz) }));
    vs.body.push(Node::Inst(Inst { result: Some(vbuf), op: Op::Load(Space::Buffer { set: 0, binding: 6 }, vz) }));
    vs.body.push(Node::Inst(Inst { result: Some(vx), op: Op::Extract(vp, 0) }));
    vs.body.push(Node::Inst(Inst { result: Some(vy), op: Op::Extract(vp, 1) }));
    vs.body.push(Node::Inst(Inst { result: Some(vsum), op: Op::Bin(BinOp::FAdd, vpush, vbuf) }));
    vs.body.push(Node::Inst(Inst { result: Some(vpos), op: Op::Construct(vec![vx, vy, vsum, vsum]) }));
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![vpos]) }));
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let vs_bin = vertex_fetch::compile(&vs, &[VertexAttribute { location: 0, ..vertex_fetch::PACKED_POSITION }]).unwrap();
    assert!(vs_bin.abi.descriptor_table);
    assert_eq!(vs_bin.abi.desc_table_sgpr(), Some(10));
    assert_eq!(vs_bin.abi.push_sgpr(), Some(12));
    assert_eq!(vs_bin.abi.vertex_buffer_sgpr(), Some(14));
    decode_all(&vs_bin.code);
}

#[test]
fn g1_textured_ubo_vs_and_fs_codegen() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionModel, FunctionControl,
        ImageFormat, ImageOperands, MemoryModel, StorageClass,
    };

    let mut bv = rspirv::dr::Builder::new();
    bv.set_version(1, 3);
    bv.capability(Capability::Shader);
    bv.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = bv.type_void();
    let f32_t = bv.type_float(32, None);
    let u32_t = bv.type_int(32, 0);
    let v2 = bv.type_vector(f32_t, 2);
    let v3 = bv.type_vector(f32_t, 3);
    let v4 = bv.type_vector(f32_t, 4);
    let m4 = bv.type_matrix(v4, 4);
    let st_ubo = bv.type_struct([m4]);
    bv.decorate(st_ubo, Decoration::Block, []);
    bv.member_decorate(st_ubo, 0, Decoration::ColMajor, []);
    bv.member_decorate(st_ubo, 0, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(0)]);
    bv.member_decorate(st_ubo, 0, Decoration::MatrixStride, [rspirv::dr::Operand::LiteralBit32(16)]);
    let p_ubo = bv.type_pointer(None, StorageClass::Uniform, st_ubo);
    let p_ubo_m4 = bv.type_pointer(None, StorageClass::Uniform, m4);
    let v_ubo = bv.variable(p_ubo, None, StorageClass::Uniform, None);
    bv.decorate(v_ubo, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    bv.decorate(v_ubo, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);
    let p_in_v3 = bv.type_pointer(None, StorageClass::Input, v3);
    let p_in_v2 = bv.type_pointer(None, StorageClass::Input, v2);
    let p_in_v4 = bv.type_pointer(None, StorageClass::Input, v4);
    let in_pos = bv.variable(p_in_v3, None, StorageClass::Input, None);
    let in_uv = bv.variable(p_in_v2, None, StorageClass::Input, None);
    let in_col = bv.variable(p_in_v4, None, StorageClass::Input, None);
    bv.decorate(in_pos, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    bv.decorate(in_uv, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(1)]);
    bv.decorate(in_col, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(2)]);
    let p_out_v4 = bv.type_pointer(None, StorageClass::Output, v4);
    let p_out_v2 = bv.type_pointer(None, StorageClass::Output, v2);
    let out_pos = bv.variable(p_out_v4, None, StorageClass::Output, None);
    let out_uv = bv.variable(p_out_v2, None, StorageClass::Output, None);
    let out_col = bv.variable(p_out_v4, None, StorageClass::Output, None);
    bv.decorate(out_pos, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::Position)]);
    bv.decorate(out_uv, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    bv.decorate(out_col, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(1)]);
    let c0 = bv.constant_bit32(u32_t, 0);
    let cf1 = bv.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = bv.type_function(void, []);
    let mv = bv.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    bv.begin_block(None).unwrap();
    let pos3 = bv.load(v3, None, in_pos, None, []).unwrap();
    let px = bv.composite_extract(f32_t, None, pos3, [0]).unwrap();
    let py = bv.composite_extract(f32_t, None, pos3, [1]).unwrap();
    let pz = bv.composite_extract(f32_t, None, pos3, [2]).unwrap();
    let pos4 = bv.composite_construct(v4, None, [px, py, pz, cf1]).unwrap();
    let mp = bv.access_chain(p_ubo_m4, None, v_ubo, [c0]).unwrap();
    let mat = bv.load(m4, None, mp, None, []).unwrap();
    let clip = bv.matrix_times_vector(v4, None, mat, pos4).unwrap();
    let uv = bv.load(v2, None, in_uv, None, []).unwrap();
    let col = bv.load(v4, None, in_col, None, []).unwrap();
    bv.store(out_pos, clip, None, []).unwrap();
    bv.store(out_uv, uv, None, []).unwrap();
    bv.store(out_col, col, None, []).unwrap();
    bv.ret().unwrap();
    bv.end_function().unwrap();
    bv.entry_point(ExecutionModel::Vertex, mv, "main", [v_ubo, in_pos, in_uv, in_col, out_pos, out_uv, out_col]);

    let mut bf = rspirv::dr::Builder::new();
    bf.set_version(1, 3);
    bf.capability(Capability::Shader);
    bf.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let fvoid = bf.type_void();
    let ff32 = bf.type_float(32, None);
    let fv2 = bf.type_vector(ff32, 2);
    let fv4 = bf.type_vector(ff32, 4);
    let img_t = bf.type_image(ff32, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_t = bf.type_sampler();
    let si_t = bf.type_sampled_image(img_t);
    let p_img = bf.type_pointer(None, StorageClass::UniformConstant, img_t);
    let p_samp = bf.type_pointer(None, StorageClass::UniformConstant, samp_t);
    let v_img = bf.variable(p_img, None, StorageClass::UniformConstant, None);
    let v_samp = bf.variable(p_samp, None, StorageClass::UniformConstant, None);
    bf.decorate(v_img, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    bf.decorate(v_img, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(1)]);
    bf.decorate(v_samp, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    bf.decorate(v_samp, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(2)]);
    let fp_in_v2 = bf.type_pointer(None, StorageClass::Input, fv2);
    let fp_in_v4 = bf.type_pointer(None, StorageClass::Input, fv4);
    let fp_out_v4 = bf.type_pointer(None, StorageClass::Output, fv4);
    let fin_uv = bf.variable(fp_in_v2, None, StorageClass::Input, None);
    let fin_col = bf.variable(fp_in_v4, None, StorageClass::Input, None);
    let fout_col = bf.variable(fp_out_v4, None, StorageClass::Output, None);
    bf.decorate(fin_uv, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    bf.decorate(fin_col, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(1)]);
    bf.decorate(fout_col, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    let c0f = bf.constant_bit32(ff32, 0.0f32.to_bits());
    let ffn_t = bf.type_function(fvoid, []);
    let mf = bf.begin_function(fvoid, None, FunctionControl::NONE, ffn_t).unwrap();
    bf.begin_block(None).unwrap();
    let img = bf.load(img_t, None, v_img, None, []).unwrap();
    let samp = bf.load(samp_t, None, v_samp, None, []).unwrap();
    let si = bf.sampled_image(si_t, None, img, samp).unwrap();
    let fuv = bf.load(fv2, None, fin_uv, None, []).unwrap();
    let texel = bf.image_sample_explicit_lod(fv4, None, si, fuv, ImageOperands::LOD, [rspirv::dr::Operand::IdRef(c0f)]).unwrap();
    let fcol = bf.load(fv4, None, fin_col, None, []).unwrap();
    let tr = bf.composite_extract(ff32, None, texel, [0]).unwrap();
    let cr = bf.composite_extract(ff32, None, fcol, [0]).unwrap();
    let r = bf.f_mul(ff32, None, tr, cr).unwrap();
    let tg = bf.composite_extract(ff32, None, texel, [1]).unwrap();
    let cg = bf.composite_extract(ff32, None, fcol, [1]).unwrap();
    let g = bf.f_mul(ff32, None, tg, cg).unwrap();
    let tb = bf.composite_extract(ff32, None, texel, [2]).unwrap();
    let cb = bf.composite_extract(ff32, None, fcol, [2]).unwrap();
    let bl = bf.f_mul(ff32, None, tb, cb).unwrap();
    let a = bf.composite_extract(ff32, None, fcol, [3]).unwrap();
    let out = bf.composite_construct(fv4, None, [r, g, bl, a]).unwrap();
    bf.store(fout_col, out, None, []).unwrap();
    bf.ret().unwrap();
    bf.end_function().unwrap();
    bf.entry_point(ExecutionModel::Fragment, mf, "main", [v_img, v_samp, fin_uv, fin_col, fout_col]);

    let to_bytes = |w: Vec<u32>| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let opts = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let vs_m = atrium_spv_frontend::translate_with_options(&to_bytes(bv.module().assemble()), &opts).unwrap();
    let fs_m = atrium_spv_frontend::translate_with_options(&to_bytes(bf.module().assemble()), &opts).unwrap();
    let mut vs_g = atrium_gir::build::build(&vs_m, 0).unwrap();
    let mut fs_g = atrium_gir::build::build(&fs_m, 0).unwrap();
    passes::optimize(&mut vs_g);
    passes::optimize(&mut fs_g);

    let g1_attrs = [
        VertexAttribute { location: 0, binding: 0, format: vertex_fetch::FORMAT_R32G32B32_SFLOAT, offset: 0, stride: 36, per_instance: false, divisor: 1 },
        VertexAttribute { location: 1, binding: 0, format: vertex_fetch::FORMAT_R32G32_SFLOAT, offset: 12, stride: 36, per_instance: false, divisor: 1 },
        VertexAttribute { location: 2, binding: 0, format: vertex_fetch::FORMAT_R32G32B32A32_SFLOAT, offset: 20, stride: 36, per_instance: false, divisor: 1 },
    ];
    let vs_bin = vertex_fetch::compile(&vs_g, &g1_attrs).unwrap();
    let fs_bin = compile(&fs_g).unwrap();
    if std::env::var("RDNA4_LIST").is_ok() {
        eprintln!("=== G1 VS ABI {:?} ===\n{}", vs_bin.abi, listing(&vs_bin.code));
        eprintln!("=== G1 FS ABI {:?} ===\n{}", fs_bin.abi, listing(&fs_bin.code));
    }
    decode_all(&vs_bin.code);
    decode_all(&fs_bin.code);
}

#[test]
fn fragment_primitive_id_and_ngg_gs_prim_export() {
    use atrium_rdna4_compiler::Options;
    use rspirv::binary::Assemble;
    use rspirv::spirv::*;

    let mut bv = rspirv::dr::Builder::new();
    bv.set_version(1, 0);
    bv.capability(Capability::Shader);
    bv.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let vv = bv.type_void();
    let vf32 = bv.type_float(32, None);
    let vv2 = bv.type_vector(vf32, 2);
    let vv4 = bv.type_vector(vf32, 4);
    let vf = bv.type_function(vv, []);
    let vp_in = bv.type_pointer(None, StorageClass::Input, vv2);
    let vp_pos = bv.type_pointer(None, StorageClass::Output, vv4);
    let vin = bv.variable(vp_in, None, StorageClass::Input, None);
    bv.decorate(vin, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    let vpos = bv.variable(vp_pos, None, StorageClass::Output, None);
    bv.decorate(vpos, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::Position)]);
    let v0f = bv.constant_bit32(vf32, 0.0f32.to_bits());
    let v1f = bv.constant_bit32(vf32, 1.0f32.to_bits());
    let mv = bv.begin_function(vv, None, FunctionControl::NONE, vf).unwrap();
    bv.begin_block(None).unwrap();
    let xy = bv.load(vv2, None, vin, None, []).unwrap();
    let px = bv.composite_extract(vf32, None, xy, [0]).unwrap();
    let py = bv.composite_extract(vf32, None, xy, [1]).unwrap();
    let pos = bv.composite_construct(vv4, None, [px, py, v0f, v1f]).unwrap();
    bv.store(vpos, pos, None, []).unwrap();
    bv.ret().unwrap();
    bv.end_function().unwrap();
    bv.entry_point(ExecutionModel::Vertex, mv, "main", [vin, vpos]);

    let mut bf = rspirv::dr::Builder::new();
    bf.set_version(1, 0);
    bf.capability(Capability::Shader);
    bf.capability(Capability::Geometry);
    bf.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let fv = bf.type_void();
    let fi32 = bf.type_int(32, 1);
    let ff32 = bf.type_float(32, None);
    let fv4 = bf.type_vector(ff32, 4);
    let ff = bf.type_function(fv, []);
    let fp_prim = bf.type_pointer(None, StorageClass::Input, fi32);
    let fp_out = bf.type_pointer(None, StorageClass::Output, fv4);
    let fprim = bf.variable(fp_prim, None, StorageClass::Input, None);
    bf.decorate(fprim, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::PrimitiveId)]);
    let fout = bf.variable(fp_out, None, StorageClass::Output, None);
    bf.decorate(fout, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    let f0i = bf.constant_bit32(fi32, 0);
    let f0f = bf.constant_bit32(ff32, 0.0f32.to_bits());
    let f1f = bf.constant_bit32(ff32, 1.0f32.to_bits());
    let mf = bf.begin_function(fv, None, FunctionControl::NONE, ff).unwrap();
    bf.begin_block(None).unwrap();
    let pid = bf.load(fi32, None, fprim, None, []).unwrap();
    let fbool = bf.type_bool();
    let is_zero = bf.i_equal(fbool, None, pid, f0i).unwrap();
    let r = bf.select(ff32, None, is_zero, f1f, f0f).unwrap();
    let g = bf.select(ff32, None, is_zero, f0f, f1f).unwrap();
    let col = bf.composite_construct(fv4, None, [r, g, f0f, f1f]).unwrap();
    bf.store(fout, col, None, []).unwrap();
    bf.ret().unwrap();
    bf.end_function().unwrap();
    bf.entry_point(ExecutionModel::Fragment, mf, "main", [fprim, fout]);
    bf.execution_mode(mf, ExecutionMode::OriginUpperLeft, []);

    let to_bytes = |w: Vec<u32>| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let opts = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let vs_m = atrium_spv_frontend::translate_with_options(&to_bytes(bv.module().assemble()), &opts).unwrap();
    let fs_m = atrium_spv_frontend::translate_with_options(&to_bytes(bf.module().assemble()), &opts).unwrap();
    let mut vs_g = atrium_gir::build::build(&vs_m, 0).unwrap();
    let mut fs_g = atrium_gir::build::build(&fs_m, 0).unwrap();
    passes::optimize(&mut vs_g);
    passes::optimize(&mut fs_g);

    let fs_bin = compile(&fs_g).unwrap();
    assert!(fs_bin.ps_primitive_id);
    let fs_text = listing(&fs_bin.code);
    assert!(!fs_text.contains('<'), "FS decode error:\n{fs_text}");
    assert!(fs_text.contains("DS_PARAM_LOAD"), "\n{fs_text}");
    assert!(fs_text.contains("dpp="), "expected MOV_DPP for flat PrimitiveId:\n{fs_text}");

    let vs_bin = vertex_fetch::compile_with_prim_export(
        &vs_g,
        &[VertexAttribute {
            location: 0,
            binding: 0,
            format: vertex_fetch::FORMAT_R32G32_SFLOAT,
            offset: 0,
            stride: 8,
            per_instance: false,
            divisor: 1,
        }],
        fs_bin.ps_primitive_id,
        &Options::default(),
    )
    .unwrap();
    assert!(vs_bin.gs_prim_export);
    assert_eq!(vs_bin.abi.attr_ring_sgprs(), 4);
    let vs_text = listing(&vs_bin.code);
    assert!(!vs_text.contains('<'), "VS decode error:\n{vs_text}");
    assert!(vs_text.contains("BUFFER_STORE_B128"), "expected NGG prim export to attribute ring:\n{vs_text}");
    assert!(vs_text.contains("EXPORT"), "\n{vs_text}");
}

#[test]
fn bvec2_bvec3_bvec4_construct_select_and_store_compile() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionModel, FunctionControl, MemoryModel,
        StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let bvec2_t = b.type_vector(bool_t, 2);
    let bvec3_t = b.type_vector(bool_t, 3);
    let bvec4_t = b.type_vector(bool_t, 4);
    let uvec4_t = b.type_vector(u32_t, 4);
    let rt_arr = b.type_runtime_array(uvec4_t);
    b.decorate(rt_arr, Decoration::ArrayStride, [rspirv::dr::Operand::LiteralBit32(16)]);
    let buf_struct = b.type_struct([rt_arr]);
    b.decorate(buf_struct, Decoration::BufferBlock, []);
    b.member_decorate(buf_struct, 0, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(0)]);
    let p_buf = b.type_pointer(None, StorageClass::Uniform, buf_struct);
    let p_uvec4 = b.type_pointer(None, StorageClass::Uniform, uvec4_t);
    let ssbo = b.variable(p_buf, None, StorageClass::Uniform, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c_true = b.constant_true(bool_t);
    let c_false = b.constant_false(bool_t);
    let fn_t = b.type_function(void, []);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    let p0 = b.access_chain(p_uvec4, None, ssbo, [c0, c0]).unwrap();
    let loaded = b.load(uvec4_t, None, p0, None, []).unwrap();
    let lx = b.composite_extract(u32_t, None, loaded, [0]).unwrap();
    let cmp0 = b.i_equal(bool_t, None, lx, c0).unwrap();
    let cmp1 = b.i_equal(bool_t, None, lx, c1).unwrap();

    let bv2_a = b.composite_construct(bvec2_t, None, [cmp0, cmp1]).unwrap();
    let bv2_b = b.composite_construct(bvec2_t, None, [c_true, c_false]).unwrap();
    let bv2_sel = b.select(bvec2_t, None, bv2_a, bv2_a, bv2_b).unwrap();
    let s0 = b.composite_extract(bool_t, None, bv2_sel, [0]).unwrap();
    let s1 = b.composite_extract(bool_t, None, bv2_sel, [1]).unwrap();
    let bv3 = b.composite_construct(bvec3_t, None, [s0, s1, c_true]).unwrap();
    let s2 = b.composite_extract(bool_t, None, bv3, [2]).unwrap();
    let bv4 = b.composite_construct(bvec4_t, None, [s0, s1, s2, c_false]).unwrap();
    let b0 = b.composite_extract(bool_t, None, bv4, [0]).unwrap();
    let b1 = b.composite_extract(bool_t, None, bv4, [1]).unwrap();
    let b2 = b.composite_extract(bool_t, None, bv4, [2]).unwrap();
    let b3 = b.composite_extract(bool_t, None, bv4, [3]).unwrap();
    let w0 = b.select(u32_t, None, b0, c1, c0).unwrap();
    let w1 = b.select(u32_t, None, b1, c1, c0).unwrap();
    let w2 = b.select(u32_t, None, b2, c1, c0).unwrap();
    let w3 = b.select(u32_t, None, b3, c1, c0).unwrap();
    let out_v = b.composite_construct(uvec4_t, None, [w0, w1, w2, w3]).unwrap();
    let p1 = b.access_chain(p_uvec4, None, ssbo, [c0, c1]).unwrap();
    b.store(p1, out_v, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", []);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, [1, 1, 1]);

    let bytes: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let ir = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    atrium_gir::verify::verify(&gir).expect("GIR verification must accept bvec2/3/4 construct and select");
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn f16vec2_f16vec3_f16vec4_ssbo_convert_and_load_store_compile() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionModel, FunctionControl, MemoryModel,
        StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Float16);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.extension("SPV_KHR_16bit_storage");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f16_t = b.type_float(16, None);
    let f32_t = b.type_float(32, None);
    let f16v2 = b.type_vector(f16_t, 2);
    let f16v3 = b.type_vector(f16_t, 3);
    let f16v4 = b.type_vector(f16_t, 4);
    let f32v2 = b.type_vector(f32_t, 2);
    let f32v3 = b.type_vector(f32_t, 3);
    let f32v4 = b.type_vector(f32_t, 4);

    let buf_struct = b.type_struct([f16v2, f16v3, f16v4]);
    b.decorate(buf_struct, Decoration::Block, []);
    b.member_decorate(buf_struct, 0, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.member_decorate(buf_struct, 1, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(8)]);
    b.member_decorate(buf_struct, 2, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(16)]);
    let p_buf = b.type_pointer(None, StorageClass::StorageBuffer, buf_struct);
    let p_v2 = b.type_pointer(None, StorageClass::StorageBuffer, f16v2);
    let p_v3 = b.type_pointer(None, StorageClass::StorageBuffer, f16v3);
    let p_v4 = b.type_pointer(None, StorageClass::StorageBuffer, f16v4);
    let ssbo = b.variable(p_buf, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c2 = b.constant_bit32(u32_t, 2);
    let fn_t = b.type_function(void, []);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    let ptr2 = b.access_chain(p_v2, None, ssbo, [c0]).unwrap();
    let v2 = b.load(f16v2, None, ptr2, None, []).unwrap();
    let f2 = b.f_convert(f32v2, None, v2).unwrap();
    let f2_add = b.f_add(f32v2, None, f2, f2).unwrap();
    let h2_out = b.f_convert(f16v2, None, f2_add).unwrap();
    b.store(ptr2, h2_out, None, []).unwrap();

    let ptr3 = b.access_chain(p_v3, None, ssbo, [c1]).unwrap();
    let v3 = b.load(f16v3, None, ptr3, None, []).unwrap();
    let f3 = b.f_convert(f32v3, None, v3).unwrap();
    let f3_add = b.f_add(f32v3, None, f3, f3).unwrap();
    let h3_out = b.f_convert(f16v3, None, f3_add).unwrap();
    b.store(ptr3, h3_out, None, []).unwrap();

    let ptr4 = b.access_chain(p_v4, None, ssbo, [c2]).unwrap();
    let v4 = b.load(f16v4, None, ptr4, None, []).unwrap();
    let f4 = b.f_convert(f32v4, None, v4).unwrap();
    let f4_add = b.f_add(f32v4, None, f4, f4).unwrap();
    let h4_out = b.f_convert(f16v4, None, f4_add).unwrap();
    b.store(ptr4, h4_out, None, []).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", []);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, [1, 1, 1]);

    let bytes: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let ir = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    atrium_gir::verify::verify(&gir).expect("GIR verification must accept f16vec2/3/4 FConvert");
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("GLOBAL_LOAD_U16"), "\n{text}");
    assert!(text.contains("V_CVT_F32_F16"), "\n{text}");
    assert!(text.contains("V_CVT_F16_F32"), "\n{text}");
    assert!(text.contains("GLOBAL_STORE_B16"), "\n{text}");
}

#[test]
fn subgroup_ballot_bit_extract_vector_bitcount_and_spec_lds_compile() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, Scope, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformBallot);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_t, 3);
    let uvec4 = b.type_vector(u32_t, 4);

    let sc_x = b.spec_constant_bit32(u32_t, 1);
    let sc_y = b.spec_constant_bit32(u32_t, 1);
    let sc_z = b.spec_constant_bit32(u32_t, 1);
    b.decorate(sc_x, Decoration::SpecId, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(sc_y, Decoration::SpecId, [rspirv::dr::Operand::LiteralBit32(1)]);
    b.decorate(sc_z, Decoration::SpecId, [rspirv::dr::Operand::LiteralBit32(2)]);
    let wg_size = b.spec_constant_composite(uvec3, [sc_x, sc_y, sc_z]);
    b.decorate(wg_size, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::WorkgroupSize)]);
    let push_spec_op = |b: &mut rspirv::dr::Builder,
                        sub_op: rspirv::spirv::Op,
                        extra: Vec<rspirv::dr::Operand>|
     -> u32 {
        let id = b.spec_constant_op(u32_t, sub_op);
        let inst = b.module_mut().types_global_values.last_mut().unwrap();
        inst.operands.extend(extra);
        id
    };
    let wg_x = push_spec_op(&mut b, rspirv::spirv::Op::CompositeExtract, vec![rspirv::dr::Operand::IdRef(wg_size), rspirv::dr::Operand::LiteralBit32(0)]);
    let wg_y = push_spec_op(&mut b, rspirv::spirv::Op::CompositeExtract, vec![rspirv::dr::Operand::IdRef(wg_size), rspirv::dr::Operand::LiteralBit32(1)]);
    let wg_xy = push_spec_op(&mut b, rspirv::spirv::Op::IMul, vec![rspirv::dr::Operand::IdRef(wg_x), rspirv::dr::Operand::IdRef(wg_y)]);
    let wg_arr = b.type_array(u32_t, wg_xy);
    let p_wg = b.type_pointer(None, StorageClass::Workgroup, wg_arr);
    let p_wg_u32 = b.type_pointer(None, StorageClass::Workgroup, u32_t);
    let wg_var = b.variable(p_wg, None, StorageClass::Workgroup, None);

    let rt_arr = b.type_runtime_array(u32_t);
    b.decorate(rt_arr, Decoration::ArrayStride, [rspirv::dr::Operand::LiteralBit32(4)]);
    let buf_struct = b.type_struct([rt_arr]);
    b.decorate(buf_struct, Decoration::BufferBlock, []);
    b.member_decorate(buf_struct, 0, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(0)]);
    let p_buf = b.type_pointer(None, StorageClass::Uniform, buf_struct);
    let p_u32 = b.type_pointer(None, StorageClass::Uniform, u32_t);
    let ssbo = b.variable(p_buf, None, StorageClass::Uniform, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c_sub = b.constant_bit32(u32_t, Scope::Subgroup as u32);
    let c_true = b.constant_true(bool_t);
    let fn_t = b.type_function(void, []);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    let ballot = b.group_non_uniform_ballot(uvec4, None, c_sub, c_true).unwrap();
    let bit_ok = b.group_non_uniform_ballot_bit_extract(bool_t, None, c_sub, ballot, c0).unwrap();
    let bits = b.bit_count(uvec4, None, ballot).unwrap();
    let bx = b.composite_extract(u32_t, None, bits, [0]).unwrap();
    let flag = b.select(u32_t, None, bit_ok, c1, c0).unwrap();
    let sum = b.i_add(u32_t, None, bx, flag).unwrap();
    let pw = b.access_chain(p_wg_u32, None, wg_var, [c0]).unwrap();
    b.store(pw, sum, None, []).unwrap();
    let p0 = b.access_chain(p_u32, None, ssbo, [c0, c0]).unwrap();
    b.store(p0, sum, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", []);

    let bytes: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut opts = atrium_spv_frontend::Options { native_subgroups: true, ..Default::default() };
    opts.spec_overrides.insert(0, 4);
    opts.spec_overrides.insert(1, 2);
    opts.spec_overrides.insert(2, 1);
    let ir = atrium_spv_frontend::translate_with_options(&bytes, &opts).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    atrium_gir::verify::verify(&gir).expect("GIR verification must accept native ballot extract + bitCount");
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    assert!(bin.lds_bytes >= 32, "expected spec-sized LDS >= 32, got {}", bin.lds_bytes);
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn modf_frexp_interp_oracle_and_array_length_compile() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    // 1. ModfStruct (#36) & FrexpStruct (#52) numerical oracle + RDNA4 compile
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    let glsl = b.ext_inst_import("GLSL.std.450");
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_t, 3);
    let modf_s_ty = b.type_struct([f32_t, f32_t]);
    let frexp_s_ty = b.type_struct([f32_t, i32_t]);

    let rt_u32 = b.type_runtime_array(u32_t);
    b.decorate(rt_u32, Decoration::ArrayStride, [rspirv::dr::Operand::LiteralBit32(4)]);
    let buf_struct = b.type_struct([rt_u32]);
    b.decorate(buf_struct, Decoration::BufferBlock, []);
    b.member_decorate(buf_struct, 0, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(0)]);
    let p_buf = b.type_pointer(None, StorageClass::Uniform, buf_struct);
    let p_u32 = b.type_pointer(None, StorageClass::Uniform, u32_t);
    let p_f32 = b.type_pointer(None, StorageClass::Uniform, f32_t);
    let ssbo_in = b.variable(p_buf, None, StorageClass::Uniform, None);
    b.decorate(ssbo_in, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(ssbo_in, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);
    let ssbo_out = b.variable(p_buf, None, StorageClass::Uniform, None);
    b.decorate(ssbo_out, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(ssbo_out, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(1)]);

    let p_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid = b.variable(p_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(i32_t, 0);
    let c4_u = b.constant_bit32(u32_t, 4);
    let c1_u = b.constant_bit32(u32_t, 1);
    let c2_u = b.constant_bit32(u32_t, 2);
    let c3_u = b.constant_bit32(u32_t, 3);
    let c0_u = b.constant_bit32(u32_t, 0);
    let c40_u = b.constant_bit32(u32_t, 40);
    let fn_t = b.type_function(void, []);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let gid_v = b.load(uvec3, None, gid, None, []).unwrap();
    let idx = b.composite_extract(u32_t, None, gid_v, [0]).unwrap();
    let px = b.access_chain(p_f32, None, ssbo_in, [c0, idx]).unwrap();
    let x = b.load(f32_t, None, px, None, []).unwrap();
    let ms = b.ext_inst(modf_s_ty, None, glsl, 36, [rspirv::dr::Operand::IdRef(x)]).unwrap();
    let mf = b.composite_extract(f32_t, None, ms, [0]).unwrap();
    let mw = b.composite_extract(f32_t, None, ms, [1]).unwrap();
    let fs = b.ext_inst(frexp_s_ty, None, glsl, 52, [rspirv::dr::Operand::IdRef(x)]).unwrap();
    let f_sig = b.composite_extract(f32_t, None, fs, [0]).unwrap();
    let f_exp = b.composite_extract(i32_t, None, fs, [1]).unwrap();
    let arr_len = b.array_length(u32_t, None, ssbo_in, 0).unwrap();

    let base = b.i_mul(u32_t, None, idx, c4_u).unwrap();
    let i0 = b.i_add(u32_t, None, base, c0_u).unwrap();
    let i1 = b.i_add(u32_t, None, base, c1_u).unwrap();
    let i2 = b.i_add(u32_t, None, base, c2_u).unwrap();
    let i3 = b.i_add(u32_t, None, base, c3_u).unwrap();
    let p0 = b.access_chain(p_f32, None, ssbo_out, [c0, i0]).unwrap();
    let p1 = b.access_chain(p_f32, None, ssbo_out, [c0, i1]).unwrap();
    let p2 = b.access_chain(p_f32, None, ssbo_out, [c0, i2]).unwrap();
    b.store(p0, mf, None, []).unwrap();
    b.store(p1, mw, None, []).unwrap();
    b.store(p2, f_sig, None, []).unwrap();
    let uexp = b.bitcast(u32_t, None, f_exp).unwrap();
    let p3 = b.access_chain(p_u32, None, ssbo_out, [c0, i3]).unwrap();
    b.store(p3, uexp, None, []).unwrap();
    let p_len = b.access_chain(p_u32, None, ssbo_out, [c0, c40_u]).unwrap();
    b.store(p_len, arr_len, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [gid]);

    let bytes: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let opts = atrium_spv_frontend::Options { native_subgroups: true, ..Default::default() };
    let ir = atrium_spv_frontend::translate_with_options(&bytes, &opts).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    atrium_gir::verify::verify(&gir).expect("GIR verification must accept Modf/Frexp/ArrayLength");
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    assert!(bin.abi.buffer_sizes);
    assert!(bin.abi.descriptor_table);
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("S_LOAD_B32") && text.contains("S_LSHR_B32"), "expected arrayLength S_LOAD_B32 + shift:\n{text}");

    // Test exact IEEE bit patterns on GIR interpreter across normals, subnormals, +/-0, +/-Inf, NaN
    let inputs: [u32; 10] = [
        (-3.75f32).to_bits(),
        3.5f32.to_bits(),
        0.0f32.to_bits(),
        (-0.0f32).to_bits(),
        (-5.0f32).to_bits(),
        1u32,               // +2^-149 subnormal
        0x8040_0000u32,     // -2^-127 subnormal
        f32::INFINITY.to_bits(),
        f32::NEG_INFINITY.to_bits(),
        0x7fc0_1234u32,     // quiet NaN
    ];
    let mut in_buf = Vec::new();
    for u in &inputs {
        in_buf.extend_from_slice(&u.to_le_bytes());
    }
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 0), in_buf);
    res.buffers.insert((0, 1), vec![0u8; 41 * 4]);
    gir.local_size = [inputs.len() as u32, 1, 1];
    atrium_gir::interp::run_with_resources(&gir, [1, 1, 1], &mut res).unwrap();

    let out = &res.buffers[&(0, 1)];
    let rd = |idx: usize| u32::from_le_bytes(out[idx * 4..(idx + 1) * 4].try_into().unwrap());
    let rdi = |idx: usize| i32::from_le_bytes(out[idx * 4..(idx + 1) * 4].try_into().unwrap());
    assert_eq!(rd(40), inputs.len() as u32);
    // -3.75 -> modf (-0.75, -3.0), frexp (-0.9375, 2)
    assert_eq!(rd(0), (-0.75f32).to_bits());
    assert_eq!(rd(1), (-3.0f32).to_bits());
    assert_eq!(rd(2), (-0.9375f32).to_bits());
    assert_eq!(rdi(3), 2);
    // -0.0 -> modf (-0.0, -0.0), frexp (-0.0, 0)
    assert_eq!(rd(3 * 4), (-0.0f32).to_bits());
    assert_eq!(rd(3 * 4 + 1), (-0.0f32).to_bits());
    assert_eq!(rd(3 * 4 + 2), (-0.0f32).to_bits());
    assert_eq!(rdi(3 * 4 + 3), 0);
    // -5.0 -> modf (-0.0, -5.0)
    assert_eq!(rd(4 * 4), (-0.0f32).to_bits());
    assert_eq!(rd(4 * 4 + 1), (-5.0f32).to_bits());
    // +2^-149 -> modf (2^-149, +0.0), frexp (+0.5, -148)
    assert_eq!(rd(5 * 4), 1u32);
    assert_eq!(rd(5 * 4 + 1), 0.0f32.to_bits());
    assert_eq!(rd(5 * 4 + 2), 0.5f32.to_bits());
    assert_eq!(rdi(5 * 4 + 3), -148);
    // -2^-127 -> modf (-2^-127, -0.0), frexp (-0.5, -126)
    assert_eq!(rd(6 * 4), 0x8040_0000u32);
    assert_eq!(rd(6 * 4 + 1), (-0.0f32).to_bits());
    assert_eq!(rd(6 * 4 + 2), (-0.5f32).to_bits());
    assert_eq!(rdi(6 * 4 + 3), -126);
    // -Inf -> modf (-0.0, -Inf), frexp (-Inf, 0)
    assert_eq!(rd(8 * 4), (-0.0f32).to_bits());
    assert_eq!(rd(8 * 4 + 1), f32::NEG_INFINITY.to_bits());
    assert_eq!(rd(8 * 4 + 2), f32::NEG_INFINITY.to_bits());
    // NaN -> NaN
    assert!(f32::from_bits(rd(9 * 4)).is_nan());
    assert!(f32::from_bits(rd(9 * 4 + 1)).is_nan());
    assert!(f32::from_bits(rd(9 * 4 + 2)).is_nan());
}

#[test]
fn fragment_sample_mask_output_exports_mrtz_channel_2() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);

    let c1_u = b.constant_bit32(u32_t, 1);
    let arr_i32 = b.type_array(i32_t, c1_u);
    let p_out_arr = b.type_pointer(None, StorageClass::Output, arr_i32);
    let p_out_i32 = b.type_pointer(None, StorageClass::Output, i32_t);
    let p_out_v4f = b.type_pointer(None, StorageClass::Output, v4f);

    let v_mask = b.variable(p_out_arr, None, StorageClass::Output, None);
    b.decorate(
        v_mask,
        Decoration::BuiltIn,
        [rspirv::dr::Operand::BuiltIn(BuiltIn::SampleMask)],
    );
    let v_col = b.variable(p_out_v4f, None, StorageClass::Output, None);
    b.decorate(
        v_col,
        Decoration::Location,
        [rspirv::dr::Operand::LiteralBit32(0)],
    );

    let c0_i = b.constant_bit32(i32_t, 0);
    let c_mask = b.constant_bit32(i32_t, 0b1010);
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let col_one = b.constant_composite(v4f, [cf1, cf1, cf1, cf1]);

    let fn_t = b.type_function(void, []);
    let m = b
        .begin_function(void, None, FunctionControl::NONE, fn_t)
        .unwrap();
    b.begin_block(None).unwrap();
    let ptr0 = b
        .access_chain(p_out_i32, None, v_mask, [c0_i])
        .unwrap();
    b.store(ptr0, c_mask, None, []).unwrap();
    b.store(v_col, col_one, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_mask, v_col]);
    b.execution_mode(m, rspirv::spirv::ExecutionMode::OriginUpperLeft, []);

    let spv: Vec<u8> = b
        .module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let ir = atrium_spv_frontend::translate_with_options(
        &spv,
        &atrium_spv_frontend::Options {
            native_subgroups: true,
            builtin_blocks: true,
            ..Default::default()
        },
    )
    .expect("translate fragment gl_SampleMask shader");
    let mut gir = atrium_gir::build::build(&ir, 0).expect("build GIR for SampleMask");
    atrium_gir::verify::verify(&gir).expect("verify GIR for SampleMask");
    passes::optimize(&mut gir);
    let bin = compile(&gir).expect("compile SampleMask FS");
    assert_eq!(bin.exports, vec![(8, 0x4), (0, 0xf)]);
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn inline_push_constants_vs_uses_user_sgprs_without_smem_load() {
    use atrium_gir::{
        Function, Inst, Node, Op, Output, OutputKind, Scalar, Space, Stage, Ty,
    };
    let mut f = Function {
        name: "inline_push_vs".into(),
        stage: Stage::Vertex,
        inputs: vec![],
        outputs: vec![Output {
            kind: OutputKind::Position,
            ty: Ty::V(Scalar::F32, 4),
        }],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![],
        push_bytes: 16,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = f.new_value(Ty::I32);
    let pc = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst {
        result: Some(c0),
        op: Op::Const(0),
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(pc),
        op: Op::Load(Space::Push, c0),
    }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::Export(vec![pc]),
    }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::Return,
    }));
    let opts = atrium_rdna4_compiler::Options {
        inline_push_constants: true,
        ..Default::default()
    };
    let bin = atrium_rdna4_compiler::compile_with(&f, &opts).expect("compile inline push VS");
    assert_eq!(bin.abi.inline_push_dwords, 4);
    assert!(bin.abi.user_sgprs() <= 16);
    let text = listing(&bin.code);
    assert!(!text.contains("S_LOAD"), "unexpected SMEM load:\n{text}");
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn inline_push_64b_ps_fits_16_user_sgprs_and_drops_with_buffer() {
    use atrium_gir::{Output, OutputKind, Space};

    let build_ps = |with_buffer: bool| {
        let mut f = Function {
            name: "inline_push_64b_ps".into(),
            stage: Stage::Fragment,
            inputs: vec![],
            outputs: (0..4)
                .map(|i| Output {
                    kind: OutputKind::Location(i),
                    ty: Ty::V(Scalar::F32, 4),
                })
                .collect(),
            local_size: [1, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: if with_buffer { vec![(0, 0)] } else { vec![] },
            push_bytes: 64,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let mut cols = Vec::with_capacity(4);
        for i in 0..4 {
            let off = f.new_value(Ty::I32);
            let col = f.new_value(Ty::V(Scalar::F32, 4));
            f.body.push(Node::Inst(Inst {
                result: Some(off),
                op: Op::Const((i * 16) as u32),
            }));
            f.body.push(Node::Inst(Inst {
                result: Some(col),
                op: Op::Load(Space::Push, off),
            }));
            cols.push(col);
        }
        f.body.push(Node::Inst(Inst {
            result: None,
            op: Op::Export(cols),
        }));
        f.body.push(Node::Inst(Inst {
            result: None,
            op: Op::Return,
        }));
        f
    };

    let opts = atrium_rdna4_compiler::Options {
        inline_push_constants: true,
        ps_wave64: true,
        ..Default::default()
    };

    let f_no_buf = build_ps(false);
    let bin_inline = atrium_rdna4_compiler::compile_with(&f_no_buf, &opts).expect("64B PS compile");
    assert_eq!(bin_inline.abi.inline_push_dwords, 16);
    assert_eq!(bin_inline.abi.user_sgprs(), 16);
    let dis_inline = listing(&bin_inline.code);
    assert!(!dis_inline.contains("S_LOAD"), "unexpected SMEM load:\n{dis_inline}");
    assert!(!dis_inline.contains('<'), "decode error:\n{dis_inline}");

    let f_with_buf = build_ps(true);
    let bin_smem = atrium_rdna4_compiler::compile_with(&f_with_buf, &opts).expect("64B+buf PS compile");
    assert_eq!(bin_smem.abi.inline_push_dwords, 0);
    assert!(bin_smem.abi.push);
    let dis_smem = listing(&bin_smem.code);
    assert!(dis_smem.contains("S_LOAD"), "expected SMEM load when user SGPRs exceed 16:\n{dis_smem}");
    assert!(!dis_smem.contains('<'), "decode error:\n{dis_smem}");
}

#[test]
fn i64vec4_broadcast_and_compare_compiles_with_chunked_loads() {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, Scope, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformBallot);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let i64_t = b.type_int(64, 1);
    let i64v4 = b.type_vector(i64_t, 4);
    let bvec4 = b.type_vector(bool_t, 4);
    let fn_t = b.type_function(void, []);

    let ssbo_st = b.type_struct([i64v4, u32_t]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(ssbo_st, 1, Decoration::Offset, [Operand::LiteralBit32(32)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let p_i64v4 = b.type_pointer(None, StorageClass::StorageBuffer, i64v4);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_sgid = b.type_pointer(None, StorageClass::Input, u32_t);
    let sgid = b.variable(p_sgid, None, StorageClass::Input, None);
    b.decorate(
        sgid,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::SubgroupLocalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c_sg = b.constant_bit32(u32_t, Scope::Subgroup as u32);
    let c_mask = b.constant_bit32(u32_t, 0x1f);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, fn_t)
        .unwrap();
    b.begin_block(None).unwrap();
    let lane = b.load(u32_t, None, sgid, None, []).unwrap();
    let dyn_lane = b.bitwise_and(u32_t, None, lane, c_mask).unwrap();
    let offset = b.i_mul(u32_t, None, lane, c0).unwrap();
    let _ = offset;
    // Dynamic byte index via lane forces non-uniform GLOBAL_LOAD_B128 x2 instead of SMEM.
    let p_vec = b.access_chain(p_i64v4, None, ssbo, [c0]).unwrap();
    let v = b.load(i64v4, None, p_vec, None, []).unwrap();
    let p_ref = b.access_chain(p_i64v4, None, ssbo, [c0]).unwrap();
    let v_ref = b.load(i64v4, None, p_ref, None, []).unwrap();
    let bc = b
        .group_non_uniform_broadcast(i64v4, None, c_sg, v, dyn_lane)
        .unwrap();
    let cmp = b.i_not_equal(bvec4, None, bc, v_ref).unwrap();
    let any_ne = b.any(bool_t, None, cmp).unwrap();
    let out_u = b.select(u32_t, None, any_ne, c1, c0).unwrap();
    let p_out = b.access_chain(p_u32, None, ssbo, [c1]).unwrap();
    b.store(p_out, out_u, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [sgid]);

    let words = b.module().assemble();
    let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let spv_opts = atrium_spv_frontend::Options {
        native_subgroups: true,
        ..Default::default()
    };
    let module = atrium_spv_frontend::translate_with_options(&spv, &spv_opts).expect("spv translate");
    let gir = atrium_gir::build::build(&module, 0).expect("gir build");
    let bin = atrium_rdna4_compiler::compile(&gir).expect("rdna4 compile");
    let dis = listing(&bin.code);
    assert!(
        dis.matches("GLOBAL_LOAD_B128").count() >= 2,
        "expected chunked GLOBAL_LOAD_B128 for 256-bit i64vec4:\n{dis}"
    );
    assert_eq!(
        dis.matches("DS_BPERMUTE_B32").count(),
        8,
        "expected 8x DS_BPERMUTE_B32 (4 i64 lanes * 2 dwords):\n{dis}"
    );
    assert!(
        dis.contains("V_CMP_NE_U64"),
        "expected 64-bit integer compare:\n{dis}"
    );
    assert!(!dis.contains('<'), "decode error:\n{dis}");
}

#[test]
fn wave37_w14_mrt_fp16_export_fuses_fma_mix() {
    use rspirv::binary::Assemble;
    use rspirv::dr::Builder;
    use rspirv::spirv::{Capability, Decoration, ExecutionModel, MemoryModel, StorageClass, AddressingModel};

    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_in4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let p_out_u = b.type_pointer(None, StorageClass::Output, u32_t);

    let in_uv = b.variable(p_in2, None, StorageClass::Input, None);
    let in_col = b.variable(p_in4, None, StorageClass::Input, None);
    let out_albedo = b.variable(p_out4, None, StorageClass::Output, None);
    let out_normal = b.variable(p_out4, None, StorageClass::Output, None);
    let out_hdr = b.variable(p_out4, None, StorageClass::Output, None);
    let out_id = b.variable(p_out_u, None, StorageClass::Output, None);

    b.decorate(in_uv, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(in_col, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(1)]);
    b.decorate(out_albedo, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(out_normal, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(1)]);
    b.decorate(out_hdr, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(2)]);
    b.decorate(out_id, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(3)]);

    let cf025 = b.constant_bit32(f32_t, 0.25f32.to_bits());
    let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cf15 = b.constant_bit32(f32_t, 1.5f32.to_bits());
    let cf2 = b.constant_bit32(f32_t, 2.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, rspirv::spirv::FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    let u = b.composite_extract(f32_t, None, uv, [0]).unwrap();
    let v = b.composite_extract(f32_t, None, uv, [1]).unwrap();
    let cx = b.composite_extract(f32_t, None, col, [0]).unwrap();
    let cy = b.composite_extract(f32_t, None, col, [1]).unwrap();
    let cz = b.composite_extract(f32_t, None, col, [2]).unwrap();
    let cw = b.composite_extract(f32_t, None, col, [3]).unwrap();

    let albedo = b.composite_construct(v4f, None, [u, v, cx, cf1]).unwrap();
    let nu = b.f_mul(f32_t, None, u, cf05).unwrap();
    let nx = b.f_add(f32_t, None, nu, cf025).unwrap();
    let nv = b.f_mul(f32_t, None, v, cf05).unwrap();
    let ny = b.f_add(f32_t, None, nv, cf025).unwrap();
    let normal = b.composite_construct(v4f, None, [nx, ny, cf1, cf1]).unwrap();

    let hx = b.f_mul(f32_t, None, cx, cf2).unwrap();
    let hy = b.f_mul(f32_t, None, cy, cf15).unwrap();
    let hz = b.f_mul(f32_t, None, cz, cf05).unwrap();
    let hdr = b.composite_construct(v4f, None, [hx, hy, hz, cf1]).unwrap();

    let cw_round = b.f_add(f32_t, None, cw, cf05).unwrap();
    let id_val = b.convert_f_to_u(u32_t, None, cw_round).unwrap();

    b.store(out_albedo, albedo, None, []).unwrap();
    b.store(out_normal, normal, None, []).unwrap();
    b.store(out_hdr, hdr, None, []).unwrap();
    b.store(out_id, id_val, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Fragment,
        m,
        "main",
        [in_uv, in_col, out_albedo, out_normal, out_hdr, out_id],
    );

    let words = b.module().assemble();
    let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let module = atrium_spv_frontend::translate(&spv).expect("spv translate");
    let mut gir = atrium_gir::build::build(&module, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    let opts = atrium_rdna4_compiler::Options {
        ps_wave64: true,
        ps_fma_mix: true,
        ..Default::default()
    };
    let bin = atrium_rdna4_compiler::compile_with_fp16(&gir, &opts, 0b0111).expect("compile");
    assert!(bin.wave64_safe, "expected W14 MRT FS to remain wave64_safe");
    let dis = listing(&bin.code);
    assert!(!dis.contains('<'), "decode error:\n{dis}");
    assert!(
        dis.matches("V_FMA_MIXLO_F16").count() >= 3,
        "expected >= 3 V_FMA_MIXLO_F16 ops:\n{dis}"
    );
    assert!(
        dis.matches("V_FMA_MIXHI_F16").count() >= 3,
        "expected >= 3 V_FMA_MIXHI_F16 ops:\n{dis}"
    );
    assert!(!dis.contains("V_FMA_F32"), "unexpected unfused V_FMA_F32:\n{dis}");
    assert!(!dis.contains("V_MUL_F32"), "unexpected unfused V_MUL_F32:\n{dis}");
    assert!(
        dis.contains("0x3c003c00"),
        "expected folded (1.0, 1.0) f16 constant pair:\n{dis}"
    );
}

#[test]
fn wave39_i64vec3_smax_compares_all_three_lanes() {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionModel, FunctionControl, MemoryModel,
        StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    let glsl = b.ext_inst_import("GLSL.std.450");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let i64_t = b.type_int(64, 1);
    let v3_i64 = b.type_vector(i64_t, 3);
    let fn_t = b.type_function(void, []);

    let arr = b.type_runtime_array(v3_i64);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(32)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_v3 = b.type_pointer(None, StorageClass::StorageBuffer, v3_i64);
    let ssbo = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c2 = b.constant_bit32(u32_t, 2);

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(p_v3, None, ssbo, [c0, c0]).unwrap();
    let p1 = b.access_chain(p_v3, None, ssbo, [c0, c1]).unwrap();
    let p2 = b.access_chain(p_v3, None, ssbo, [c0, c2]).unwrap();
    let x = b.load(v3_i64, None, p0, None, []).unwrap();
    let y = b.load(v3_i64, None, p1, None, []).unwrap();
    let mx = b.ext_inst(v3_i64, None, glsl, 42, [Operand::IdRef(x), Operand::IdRef(y)]).unwrap();
    b.store(p2, mx, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", []);

    let words = b.module().assemble();
    let spv: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let module = atrium_spv_frontend::translate(&spv).expect("spv translate");
    let mut gir = atrium_gir::build::build(&module, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    let bin = compile(&gir).expect("compile");
    let dis = listing(&bin.code);
    assert!(!dis.contains('<'), "decode error:\n{dis}");
    let cmp_count = dis.matches("V_CMP_LT_I64").count();
    assert!(
        cmp_count >= 3,
        "expected >= 3 V_CMP_LT_I64 ops for i64vec3 SMax (got {cmp_count}):\n{dis}"
    );
}

/// The SPIR-V path types FrontFacing as I32 (0 or 1 per lane) and tests it
/// with INe 0: the compare must see each lane's value, not the wave's mask
/// (with the mask, one front-facing lane made the whole wave front-facing).
#[test]
fn frontfacing_i32_is_per_lane() {
    let mut ps = Function {
        name: "ps_ff_i32".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }],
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
    let ff = ps.new_value(Ty::I32);
    let zero = ps.new_value(Ty::I32);
    let b = ps.new_value(Ty::BOOL);
    let fz = ps.new_value(Ty::F32);
    let fo = ps.new_value(Ty::F32);
    let g = ps.new_value(Ty::F32);
    let c = ps.new_value(Ty::V(Scalar::F32, 4));
    ps.body.push(Node::Inst(Inst { result: Some(ff), op: Op::Builtin(Builtin::FrontFacing) }));
    ps.body.push(Node::Inst(Inst { result: Some(zero), op: Op::Const(0) }));
    ps.body.push(Node::Inst(Inst { result: Some(b), op: Op::Cmp(CmpOp::INe, ff, zero) }));
    ps.body.push(Node::Inst(Inst { result: Some(fz), op: Op::Const(0.0f32.to_bits()) }));
    ps.body.push(Node::Inst(Inst { result: Some(fo), op: Op::Const(1.0f32.to_bits()) }));
    ps.body.push(Node::Inst(Inst { result: Some(g), op: Op::Select(b, fo, fz) }));
    ps.body.push(Node::Inst(Inst { result: Some(c), op: Op::Construct(vec![fz, g, fz, fo]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![c]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&ps).unwrap();
    let text = listing(&bin.code);
    let cmp = text.lines().find(|l| l.contains("V_CMP_NE_U32")).unwrap_or_else(|| panic!("no INe compare:\n{text}"));
    // Its first source is the 0/1 VGPR, not an SGPR holding the lane mask.
    // SRC0 of 256 and up is a VGPR; below, an SGPR or a constant.
    let src0: u32 = cmp
        .split("(\"SRC0\", ")
        .nth(1)
        .and_then(|t| t.split(')').next())
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| panic!("no SRC0 in {cmp}"));
    assert!(src0 >= 256, "INe reads source {src0}, want a VGPR:\n{text}");
}
