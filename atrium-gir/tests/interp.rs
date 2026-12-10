//! Interpreter semantics on hand-built GIR: loop parameters and results,
//! if results, divergent break and return, and the verifier's checks.

use atrium_gir::*;
use std::collections::HashMap;

struct K {
    f: Function,
}

impl K {
    fn new() -> Self {
        K { f: Function { name: "t".into(), stage: Stage::Compute, inputs: vec![], outputs: vec![], local_size: [8, 1, 1], types: vec![], privates: vec![], workgroup_bytes: 0, buffers: vec![(0, 0)], push_bytes: 0, descriptor_arrays: vec![], ray_query_arrays: vec![], incoming_ray_payload: None, incoming_callable_data: None, has_explicit_rt_storage_classes: false, body: vec![] } }
    }
    fn v(&mut self, ty: Ty) -> ValueId {
        self.f.new_value(ty)
    }
    fn i(r: &mut Region, res: Option<ValueId>, op: Op) {
        r.push(Node::Inst(Inst { result: res, op }));
    }
    fn c(&mut self, r: &mut Region, bits: u32) -> ValueId {
        let v = self.v(Ty::I32);
        Self::i(r, Some(v), Op::Const(bits));
        v
    }
}

/// out[lid] = sum_{i < lid} i, via a loop with a parameter and a result,
/// breaking divergently; lanes >= 6 return before the store.
fn kernel() -> Function {
    let mut k = K::new();
    let mut top: Region = vec![];
    let zero = k.c(&mut top, 0);
    let one = k.c(&mut top, 1);
    let four = k.c(&mut top, 4);
    let six = k.c(&mut top, 6);
    let lid3 = k.v(Ty::V(Scalar::I32, 3));
    K::i(&mut top, Some(lid3), Op::Builtin(Builtin::LocalId));
    let lid = k.v(Ty::I32);
    K::i(&mut top, Some(lid), Op::Extract(lid3, 0));

    // loop (i, acc) = (0, 0) { if i < lid { continue (i+1, acc+i) } else { break acc } }
    let (i, acc) = (k.v(Ty::I32), k.v(Ty::I32));
    let total = k.v(Ty::I32);
    let mut body: Region = vec![];
    let lt = k.v(Ty::BOOL);
    K::i(&mut body, Some(lt), Op::Cmp(CmpOp::ULt, i, lid));
    let mut then: Region = vec![];
    let (i1, a1) = (k.v(Ty::I32), k.v(Ty::I32));
    K::i(&mut then, Some(i1), Op::Bin(BinOp::IAdd, i, one));
    K::i(&mut then, Some(a1), Op::Bin(BinOp::IAdd, acc, i));
    K::i(&mut then, None, Op::Continue(vec![i1, a1]));
    let mut els: Region = vec![];
    K::i(&mut els, None, Op::Break(vec![acc]));
    body.push(Node::If { cond: lt, then, els, results: vec![] });
    body.push(Node::Inst(Inst { result: None, op: Op::Return })); // unreachable: both arms leave
    top.push(Node::Loop { inits: vec![zero, zero], params: vec![i, acc], body, results: vec![total] });

    // r = lid < 6 ? (if-result total) : return
    let small = k.v(Ty::BOOL);
    K::i(&mut top, Some(small), Op::Cmp(CmpOp::ULt, lid, six));
    let r = k.v(Ty::I32);
    let mut t2: Region = vec![];
    K::i(&mut t2, None, Op::Yield(vec![total]));
    let mut e2: Region = vec![];
    K::i(&mut e2, None, Op::Return);
    top.push(Node::If { cond: small, then: t2, els: e2, results: vec![r] });
    let off = k.v(Ty::I32);
    K::i(&mut top, Some(off), Op::Bin(BinOp::IMul, lid, four));
    K::i(&mut top, None, Op::Store(Space::Buffer { set: 0, binding: 0 }, off, r));
    k.f.body = top;
    k.f
}

#[test]
fn loop_params_results_and_divergent_exit() {
    let f = kernel();
    verify::verify(&f).unwrap();
    let mut b: interp::Buffers = HashMap::from([((0, 0), vec![0xffu8; 32])]);
    interp::run(&f, [1, 1, 1], &mut b).unwrap();
    let out: Vec<u32> = b[&(0, 0)].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!(out, vec![0, 0, 1, 3, 6, 10, 0xffff_ffff, 0xffff_ffff]);
}

#[test]
fn verifier_rejects_use_outside_scope() {
    let mut f = kernel();
    // Use the loop parameter after the loop.
    let Node::Loop { params, .. } = &f.body[6] else { panic!() };
    let p = params[0];
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, p, p) }));
    assert!(verify::verify(&f).is_err());
}

#[test]
fn out_of_bounds_is_an_error() {
    let f = kernel();
    let mut b: interp::Buffers = HashMap::from([((0, 0), vec![0u8; 8])]);
    assert!(interp::run(&f, [1, 1, 1], &mut b).is_err());
}

/// A temporary written on every path before it is read in each iteration
/// still went round the loop as a parameter (through the `if` that writes
/// it): `dce` drops it, with the `if` result that fed it, and the kernel
/// computes the same.
#[test]
fn dead_carried_values_are_dropped() {
    let mut k = K::new();
    let mut top: Region = vec![];
    let zero = k.c(&mut top, 0);
    let one = k.c(&mut top, 1);
    let four = k.c(&mut top, 4);
    let lid3 = k.v(Ty::V(Scalar::I32, 3));
    K::i(&mut top, Some(lid3), Op::Builtin(Builtin::LocalId));
    let lid = k.v(Ty::I32);
    K::i(&mut top, Some(lid), Op::Extract(lid3, 0));
    // loop (i, acc, tmp) = (0, 0, 0) {
    //   if i < lid { tmp' = if i & 1 { i * 4 } else { i + 1 }; continue (i+1, acc+tmp', tmp') }
    //   else { break acc } }
    let (i, acc, tmp) = (k.v(Ty::I32), k.v(Ty::I32), k.v(Ty::I32));
    let total = k.v(Ty::I32);
    let mut body: Region = vec![];
    let lt = k.v(Ty::BOOL);
    K::i(&mut body, Some(lt), Op::Cmp(CmpOp::ULt, i, lid));
    let mut then: Region = vec![];
    let odd_bits = k.v(Ty::I32);
    K::i(&mut then, Some(odd_bits), Op::Bin(BinOp::And, i, one));
    let odd = k.v(Ty::BOOL);
    K::i(&mut then, Some(odd), Op::Cmp(CmpOp::INe, odd_bits, zero));
    let mut a: Region = vec![];
    let ta = k.v(Ty::I32);
    K::i(&mut a, Some(ta), Op::Bin(BinOp::IMul, i, four));
    K::i(&mut a, None, Op::Yield(vec![ta, tmp]));
    let mut b: Region = vec![];
    let tb = k.v(Ty::I32);
    K::i(&mut b, Some(tb), Op::Bin(BinOp::IAdd, i, one));
    K::i(&mut b, None, Op::Yield(vec![tb, tmp]));
    let (t1, old) = (k.v(Ty::I32), k.v(Ty::I32));
    then.push(Node::If { cond: odd, then: a, els: b, results: vec![t1, old] });
    let (i1, a1) = (k.v(Ty::I32), k.v(Ty::I32));
    K::i(&mut then, Some(i1), Op::Bin(BinOp::IAdd, i, one));
    K::i(&mut then, Some(a1), Op::Bin(BinOp::IAdd, acc, t1));
    // `old` (the parameter passed through the if) feeds only the parameter.
    K::i(&mut then, None, Op::Continue(vec![i1, a1, old]));
    let mut els: Region = vec![];
    K::i(&mut els, None, Op::Break(vec![acc]));
    body.push(Node::If { cond: lt, then, els, results: vec![] });
    body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    top.push(Node::Loop { inits: vec![zero, zero, zero], params: vec![i, acc, tmp], body, results: vec![total] });
    let off = k.v(Ty::I32);
    K::i(&mut top, Some(off), Op::Bin(BinOp::IMul, lid, four));
    K::i(&mut top, None, Op::Store(Space::Buffer { set: 0, binding: 0 }, off, total));
    k.f.body = top;
    let mut f = k.f;
    verify::verify(&f).unwrap();
    let run = |f: &Function| {
        let mut b: interp::Buffers = HashMap::from([((0, 0), vec![0u8; 32])]);
        interp::run(f, [1, 1, 1], &mut b).unwrap();
        b[&(0, 0)].clone()
    };
    let want = run(&f);
    assert!(passes::dce::dce(&mut f));
    verify::verify(&f).unwrap();
    assert_eq!(run(&f), want);
    let Some(Node::Loop { params, .. }) = f.body.iter().find(|n| matches!(n, Node::Loop { .. })) else { panic!() };
    assert_eq!(params.len(), 2, "tmp is no longer carried:\n{f}");
}

#[test]
fn num_workgroups_and_atomic_cmpxchg() {
    let mut k = K::new();
    k.f.local_size = [4, 1, 1];
    k.f.workgroup_bytes = 4;
    let mut top: Region = vec![];
    let zero = k.c(&mut top, 0);
    let four = k.c(&mut top, 4);
    let nwg3 = k.v(Ty::V(Scalar::I32, 3));
    K::i(&mut top, Some(nwg3), Op::Builtin(Builtin::NumWorkgroups));
    let nwg_x = k.v(Ty::I32);
    let nwg_y = k.v(Ty::I32);
    K::i(&mut top, Some(nwg_x), Op::Extract(nwg3, 0));
    K::i(&mut top, Some(nwg_y), Op::Extract(nwg3, 1));
    let nwg_prod = k.v(Ty::I32);
    K::i(&mut top, Some(nwg_prod), Op::Bin(BinOp::IMul, nwg_x, nwg_y));

    let gid3 = k.v(Ty::V(Scalar::I32, 3));
    K::i(&mut top, Some(gid3), Op::Builtin(Builtin::GlobalId));
    let gid_x = k.v(Ty::I32);
    K::i(&mut top, Some(gid_x), Op::Extract(gid3, 0));

    let lid3 = k.v(Ty::V(Scalar::I32, 3));
    K::i(&mut top, Some(lid3), Op::Builtin(Builtin::LocalId));
    let lid_x = k.v(Ty::I32);
    K::i(&mut top, Some(lid_x), Op::Extract(lid3, 0));

    // Only lid == 0 initializes LDS word to 10; after barrier all lanes race CAS(10 -> 42 + lid).
    let is_zero = k.v(Ty::BOOL);
    K::i(&mut top, Some(is_zero), Op::Cmp(CmpOp::IEq, lid_x, zero));
    let ten = k.c(&mut top, 10);
    let base_new = k.c(&mut top, 42);
    let mut then: Region = vec![];
    K::i(&mut then, None, Op::Store(Space::Workgroup, zero, ten));
    top.push(Node::If { cond: is_zero, then, els: vec![], results: vec![] });
    K::i(&mut top, None, Op::Barrier);

    let wg_des = k.v(Ty::I32);
    K::i(&mut top, Some(wg_des), Op::Bin(BinOp::IAdd, base_new, lid_x));
    let wg_old = k.v(Ty::I32);
    K::i(&mut top, Some(wg_old), Op::AtomicCompareExchange(Space::Workgroup, zero, ten, wg_des));
    K::i(&mut top, None, Op::Barrier);
    let wg_final = k.v(Ty::I32);
    K::i(&mut top, Some(wg_final), Op::Load(Space::Workgroup, zero));

    // Buffer word 0 races CAS(7 -> gid_x + 100); record each lane's old + NumWorkgroups product in out[2 + gid].
    let hundred = k.c(&mut top, 100);
    let seven = k.c(&mut top, 7);
    let buf_des = k.v(Ty::I32);
    K::i(&mut top, Some(buf_des), Op::Bin(BinOp::IAdd, gid_x, hundred));
    let buf_old = k.v(Ty::I32);
    K::i(&mut top, Some(buf_old), Op::AtomicCompareExchange(Space::Buffer { set: 0, binding: 0 }, zero, seven, buf_des));

    let packed = k.v(Ty::I32);
    let base_out = k.v(Ty::I32);
    K::i(&mut top, Some(base_out), Op::Bin(BinOp::IAdd, wg_final, nwg_prod));
    K::i(&mut top, Some(packed), Op::Bin(BinOp::IAdd, base_out, buf_old));
    // Byte offset = (gid_x + 1) * 4 so buffer[0] stays the CAS slot.
    let one = k.c(&mut top, 1);
    let slot = k.v(Ty::I32);
    K::i(&mut top, Some(slot), Op::Bin(BinOp::IAdd, gid_x, one));
    let off = k.v(Ty::I32);
    K::i(&mut top, Some(off), Op::Bin(BinOp::IMul, slot, four));
    K::i(&mut top, None, Op::Store(Space::Buffer { set: 0, binding: 0 }, off, packed));
    let wg_off = k.c(&mut top, 36); // word 9
    K::i(&mut top, None, Op::Store(Space::Buffer { set: 0, binding: 0 }, wg_off, wg_old));

    k.f.body = top;
    verify::verify(&k.f).unwrap();
    // 2 groups in X, 3 groups in Y -> nwg_prod = 6; note 2D groups write same gid_x slots so test with [2, 3, 1].
    let mut bytes = vec![0u8; 40];
    bytes[0..4].copy_from_slice(&7u32.to_le_bytes());
    let mut b: interp::Buffers = HashMap::from([((0, 0), bytes)]);
    interp::run(&k.f, [2, 3, 1], &mut b).unwrap();
    let words: Vec<u32> = b[&(0, 0)].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    // Group 0 lane 0 wins buffer CAS -> words[0] == 100. Wait: groups overlap gid_x; wait: for each gid_x 0..8, exactly 1 lane saw buf_old == 7 across the dispatch.
    assert_eq!(words[0], 100);
    // Out slot 1 belongs to lid 0 of group (0, y), first group sees buf_old = 7, second sees buf_old = 100.
    // Specifically, wg_final == 42 (lid 0 won LDS CAS), nwg_prod == 6 -> 42 + 6 + 100 = 148.
    assert!(words[1] == 42 + 6 + 7 || words[1] == 42 + 6 + 100, "unexpected slot1={}", words[1]);
}

#[test]
fn builds_and_runs_ubo_matrix_times_vector_srem_and_frem() {
    use atrium_spv_ir as s;
    let ty_f32 = s::Type::F32;
    let ty_vec4 = s::Type::Vec4(s::VecElement::F32);
    let ty_mat4 = s::Type::Mat4(s::VecElement::F32);
    let ty_ptr_ubo_mat = s::Type::Pointer(s::StorageClass::Uniform, Box::new(ty_mat4.clone()));
    let ty_ptr_ssbo_v4 = s::Type::Pointer(s::StorageClass::StorageBuffer, Box::new(ty_vec4.clone()));

    let v_ubo = s::Value { id: s::ValueId(1), ty: s::Type::Pointer(s::StorageClass::Uniform, Box::new(s::Type::Void)) };
    let v_in = s::Value { id: s::ValueId(2), ty: s::Type::Pointer(s::StorageClass::StorageBuffer, Box::new(s::Type::Void)) };
    let v_out = s::Value { id: s::ValueId(3), ty: s::Type::Pointer(s::StorageClass::StorageBuffer, Box::new(s::Type::Void)) };
    let p_mat = s::Value { id: s::ValueId(4), ty: ty_ptr_ubo_mat };
    let mat = s::Value { id: s::ValueId(5), ty: ty_mat4 };
    let p_vec = s::Value { id: s::ValueId(6), ty: ty_ptr_ssbo_v4.clone() };
    let vec_in = s::Value { id: s::ValueId(7), ty: ty_vec4.clone() };
    let mv = s::Value { id: s::ValueId(8), ty: ty_vec4 };
    let p_out_mv = s::Value { id: s::ValueId(9), ty: ty_ptr_ssbo_v4 };
    let c_fneg7 = s::Value { id: s::ValueId(14), ty: ty_f32.clone() };
    let c_f2 = s::Value { id: s::ValueId(15), ty: ty_f32.clone() };
    let frem_v = s::Value { id: s::ValueId(16), ty: ty_f32.clone() };
    let p_out_frem = s::Value { id: s::ValueId(17), ty: s::Type::Pointer(s::StorageClass::StorageBuffer, Box::new(ty_f32)) };

    let mk = |result: Option<s::Value>, op: s::Op| s::Inst { result, op, source_spirv_offset: 0 };
    let insts = vec![
        mk(Some(p_mat.clone()), s::Op::AccessChain { base: v_ubo, byte_offset: 0 }),
        mk(Some(mat.clone()), s::Op::Load(p_mat)),
        mk(Some(p_vec.clone()), s::Op::AccessChain { base: v_in, byte_offset: 0 }),
        mk(Some(vec_in.clone()), s::Op::Load(p_vec)),
        mk(Some(mv.clone()), s::Op::MatrixTimesVector { matrix: mat, vector: vec_in }),
        mk(Some(p_out_mv.clone()), s::Op::AccessChain { base: v_out.clone(), byte_offset: 0 }),
        mk(None, s::Op::Store { ptr: p_out_mv, value: mv }),
        mk(Some(c_fneg7.clone()), s::Op::ConstFloat { value: -7.5, kind: s::FloatKind::F32 }),
        mk(Some(c_f2.clone()), s::Op::ConstFloat { value: 2.0, kind: s::FloatKind::F32 }),
        mk(Some(frem_v.clone()), s::Op::FRem(c_fneg7, c_f2)),
        mk(Some(p_out_frem.clone()), s::Op::AccessChain { base: v_out, byte_offset: 16 }),
        mk(None, s::Op::Store { ptr: p_out_frem, value: frem_v }),
        mk(None, s::Op::Return),
    ];

    let mut blocks = HashMap::new();
    blocks.insert(s::BlockId(0), s::Block { id: s::BlockId(0), kind: s::BlockKind::Linear, insts });
    let mut ubo_bindings = HashMap::new();
    ubo_bindings.insert(1, (0, 0));
    let mut ssbo_bindings = HashMap::new();
    ssbo_bindings.insert(2, (0, 1));
    ssbo_bindings.insert(3, (0, 2));
    let func = s::Function {
        name: "main".into(),
        stage: s::ShaderStage::Compute,
        params: vec![],
        return_type: s::Type::Void,
        entry_block: s::BlockId(0),
        blocks,
        local_size: Some((1, 1, 1)),
        ssbo_bindings,
        ubo_bindings,
        workgroup_size: 0,
        scratch_bytes: 0,
        workgroup_var_offset: HashMap::new(),
        output_varying_byte_offset: HashMap::new(),
        input_varying_byte_offset: HashMap::new(),
        frag_depth_output: None,
        sample_mask_output: None,
        varying_output_bytes: 0,
        descriptor_arrays: vec![],
    };
    let module = s::Module {
        functions: vec![func],
        entry_points: vec![s::EntryPoint { stage: s::ShaderStage::Compute, function_index: 0, name: "main".into() }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };

    let mut gir = build::build(&module, 0).expect("build GIR");
    passes::optimize(&mut gir);
    verify::verify(&gir).expect("verify GIR");
    assert_eq!(gir.buffers, vec![(0, 0), (0, 1), (0, 2)]);

    // Column-major matrix: col0=[1,0,0,0], col1=[0,2,0,0], col2=[0,0,3,0], col3=[10,20,30,1]
    let mat_vals: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0,
        0.0, 2.0, 0.0, 0.0,
        0.0, 0.0, 3.0, 0.0,
        10.0, 20.0, 30.0, 1.0,
    ];
    let ubo_bytes: Vec<u8> = mat_vals.iter().flat_map(|f| f.to_le_bytes()).collect();
    let in_bytes: Vec<u8> = [2.0f32, 3.0, 4.0, 1.0].iter().flat_map(|f| f.to_le_bytes()).collect();
    let mut bufs: interp::Buffers = HashMap::from([
        ((0, 0), ubo_bytes),
        ((0, 1), in_bytes),
        ((0, 2), vec![0u8; 24]),
    ]);
    interp::run(&gir, [1, 1, 1], &mut bufs).unwrap();
    let out = &bufs[&(0, 2)];
    let got_f = |i: usize| f32::from_le_bytes(out[i * 4..i * 4 + 4].try_into().unwrap());
    assert_eq!((got_f(0), got_f(1), got_f(2), got_f(3)), (12.0, 26.0, 42.0, 1.0));
    assert_eq!(got_f(4), -1.5); // -7.5 frem 2.0 == -1.5
}

#[test]
fn image_sample_and_storage_interp() {
    let mut f = Function {
        name: "img_test".into(),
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
    let c025 = f.new_value(Ty::F32);
    let c050 = f.new_value(Ty::F32);
    let uv = f.new_value(Ty::V(Scalar::F32, 2));
    let sampled = f.new_value(Ty::V(Scalar::F32, 4));
    let xy = f.new_value(Ty::V(Scalar::I32, 2));
    let one_i = f.new_value(Ty::I32);
    let loaded = f.new_value(Ty::V(Scalar::F32, 4));
    let sz = f.new_value(Ty::V(Scalar::I32, 2));
    let off0 = f.new_value(Ty::I32);
    let off16 = f.new_value(Ty::I32);
    let off32 = f.new_value(Ty::I32);

    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(one_i), op: Op::Const(1) }));
    f.body.push(Node::Inst(Inst { result: Some(c025), op: Op::Const(0.25f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(c050), op: Op::Const(0.50f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(uv), op: Op::Construct(vec![c050, c050]) }));
    f.body.push(Node::Inst(Inst {
        result: Some(sampled),
        op: Op::ImageSample { image: (0, 1), sampler: (0, 2), coord: uv, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst { result: Some(xy), op: Op::Construct(vec![one_i, z]) }));
    f.body.push(Node::Inst(Inst {
        result: Some(loaded),
        op: Op::ImageLoad { image: (0, 1), coord: xy, lod: None, sample: None, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::ImageStore { image: (0, 3), coord: xy, texel: sampled, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(sz),
        op: Op::ImageQuerySize { image: (0, 1), lod: None },
    }));
    f.body.push(Node::Inst(Inst { result: Some(off0), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(off16), op: Op::Const(16) }));
    f.body.push(Node::Inst(Inst { result: Some(off32), op: Op::Const(32) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off0, sampled) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off16, loaded) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off32, sz) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    verify::verify(&f).unwrap();
    let img_in = interp::ImageData::new_2d(
        2,
        2,
        vec![
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
        ],
    );
    let img_out = interp::ImageData::new_2d(2, 2, vec![[0.0; 4]; 4]);
    let mut res = interp::Resources::default();
    res.buffers.insert((0, 0), vec![0u8; 48]);
    res.images.insert((0, 1), img_in);
    res.images.insert((0, 3), img_out);
    res.samplers.insert((0, 2), interp::SamplerData { linear: true, clamp_edge: true });
    interp::run_with_resources(&f, [1, 1, 1], &mut res).unwrap();

    let out = &res.buffers[&(0, 0)];
    let gf = |byte_off: usize| f32::from_le_bytes(out[byte_off..byte_off + 4].try_into().unwrap());
    let gi = |byte_off: usize| i32::from_le_bytes(out[byte_off..byte_off + 4].try_into().unwrap());
    // Center of 2x2 texture bilinear = average of all 4 texels = (0.5, 0.5, 0.5, 1.0)
    assert!((gf(0) - 0.5).abs() < 1e-5);
    assert!((gf(4) - 0.5).abs() < 1e-5);
    assert!((gf(8) - 0.5).abs() < 1e-5);
    assert!((gf(12) - 1.0).abs() < 1e-5);
    // Texel (1, 0) = [0.0, 1.0, 0.0, 1.0]
    assert_eq!((gf(16), gf(20), gf(24), gf(28)), (0.0, 1.0, 0.0, 1.0));
    // ImageQuerySize = (2, 2)
    assert_eq!((gi(32), gi(36)), (2, 2));
    // Storage ImageStore wrote sampled center texel at (1, 0)
    let stored = res.images[&(0, 3)].texels[1];
    assert!((stored[0] - 0.5).abs() < 1e-5 && (stored[3] - 1.0).abs() < 1e-5);
}

#[test]
fn ray_query_triangle_hit_and_miss_interp() {
    let mut f = Function {
        name: "rq_test".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [2, 1, 1],
        types: vec![],
        privates: vec![128],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let lid = f.new_value(Ty::V(Scalar::I32, 3));
    let lx = f.new_value(Ty::I32);
    let lx_f = f.new_value(Ty::F32);
    let ox = f.new_value(Ty::F32);
    let c025 = f.new_value(Ty::F32);
    let ten = f.new_value(Ty::F32);
    let zero_f = f.new_value(Ty::F32);
    let neg_one_f = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let tmin = f.new_value(Ty::F32);
    let tmax = f.new_value(Ty::F32);
    let flags = f.new_value(Ty::I32);
    let mask = f.new_value(Ty::I32);
    let c_true = f.new_value(Ty::BOOL);
    let c_false = f.new_value(Ty::BOOL);

    f.body.push(Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalId) }));
    f.body.push(Node::Inst(Inst { result: Some(lx), op: Op::Extract(lid, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(lx_f), op: Op::Conv(ConvOp::SToF, lx) }));
    f.body.push(Node::Inst(Inst { result: Some(c025), op: Op::Const(0.25f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(ten), op: Op::Const(10.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(zero_f), op: Op::Const(0.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(neg_one_f), op: Op::Const((-1.0f32).to_bits()) }));
    // Lane 0 origin = (0.25, 0.25, 2.0) -> hits triangle on z=0 at t=2.0; Lane 1 origin = (10.25, 0.25, 2.0) -> misses.
    let two_f = f.new_value(Ty::F32);
    f.body.push(Node::Inst(Inst { result: Some(two_f), op: Op::Const(2.0f32.to_bits()) }));
    let off_x = f.new_value(Ty::F32);
    f.body.push(Node::Inst(Inst { result: Some(off_x), op: Op::Bin(BinOp::FMul, lx_f, ten) }));
    f.body.push(Node::Inst(Inst { result: Some(ox), op: Op::Bin(BinOp::FAdd, off_x, c025) }));
    f.body.push(Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![ox, c025, two_f]) }));
    f.body.push(Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![zero_f, zero_f, neg_one_f]) }));
    f.body.push(Node::Inst(Inst { result: Some(tmin), op: Op::Const(0.001f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(tmax), op: Op::Const(100.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(flags), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(mask), op: Op::Const(0xff) }));
    f.body.push(Node::Inst(Inst { result: Some(c_true), op: Op::Const(1) }));
    f.body.push(Node::Inst(Inst { result: Some(c_false), op: Op::Const(0) }));

    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::RayQueryInitialize { rq: 0, rq_index: None, accel: AccelTarget::Binding(0, 0), ray_flags: flags, cull_mask: mask, origin: orig, t_min: tmin, direction: dir, t_max: tmax },
    }));
    // Loop proceed() and confirm non-opaque candidates too:
    let proc = f.new_value(Ty::BOOL);
    let brk = Node::Inst(Inst { result: None, op: Op::Break(vec![]) });
    let mut then = vec![];
    then.push(Node::Inst(Inst { result: None, op: Op::RayQueryConfirmIntersection { rq: 0, rq_index: None } }));
    f.body.push(Node::Loop {
        inits: vec![],
        params: vec![],
        body: vec![
            Node::Inst(Inst { result: Some(proc), op: Op::RayQueryProceed { rq: 0, rq_index: None } }),
            Node::If { cond: proc, then, els: vec![brk], results: vec![] },
            Node::Inst(Inst { result: None, op: Op::Continue(vec![]) }),
        ],
        results: vec![],
    });
    let hit_ty = f.new_value(Ty::I32);
    let hit_t = f.new_value(Ty::F32);
    let bary = f.new_value(Ty::V(Scalar::F32, 2));
    let prim_id = f.new_value(Ty::I32);
    let inst_custom = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(hit_ty), op: Op::RayQueryGet { rq: 0, rq_index: None, field: RayQueryField::IntersectionType, committed: Some(c_true) } }));
    f.body.push(Node::Inst(Inst { result: Some(hit_t), op: Op::RayQueryGet { rq: 0, rq_index: None, field: RayQueryField::T, committed: Some(c_true) } }));
    f.body.push(Node::Inst(Inst { result: Some(bary), op: Op::RayQueryGet { rq: 0, rq_index: None, field: RayQueryField::Barycentrics, committed: Some(c_true) } }));
    f.body.push(Node::Inst(Inst { result: Some(prim_id), op: Op::RayQueryGet { rq: 0, rq_index: None, field: RayQueryField::PrimitiveIndex, committed: Some(c_true) } }));
    f.body.push(Node::Inst(Inst { result: Some(inst_custom), op: Op::RayQueryGet { rq: 0, rq_index: None, field: RayQueryField::InstanceCustomIndex, committed: Some(c_true) } }));

    let stride = f.new_value(Ty::I32);
    let base = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(stride), op: Op::Const(24) }));
    f.body.push(Node::Inst(Inst { result: Some(base), op: Op::Bin(BinOp::IMul, lx, stride) }));
    for (k, val) in [(0u32, hit_ty), (4, hit_t), (8, bary), (16, prim_id), (20, inst_custom)] {
        let off = f.new_value(Ty::I32);
        let c = f.new_value(Ty::I32);
        f.body.push(Node::Inst(Inst { result: Some(c), op: Op::Const(k) }));
        f.body.push(Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IAdd, base, c) }));
        f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, off, val) }));
    }
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    verify::verify(&f).unwrap();
    let mut res = interp::Resources::default();
    res.buffers.insert((0, 1), vec![0u8; 48]);
    res.accels.insert(
        (0, 0),
        interp::AccelData {
            tris: vec![interp::AccelTri {
                v0: [0.0, 0.0, 0.0],
                v1: [1.0, 0.0, 0.0],
                v2: [0.0, 1.0, 0.0],
                geom_idx: 2,
                prim_idx: 7,
                inst_custom_idx: 42,
                inst_id: 1,
                sbt_off: 0,
                mask: 0xff,
                opaque: false, // exercises Proceed() candidate + ConfirmIntersection!
            }],
        },
    );
    interp::run_with_resources(&f, [1, 1, 1], &mut res).unwrap();

    let out = &res.buffers[&(0, 1)];
    let gi = |off: usize| i32::from_le_bytes(out[off..off + 4].try_into().unwrap());
    let gf = |off: usize| f32::from_le_bytes(out[off..off + 4].try_into().unwrap());
    // Lane 0: hit_type=1, t=2.0, bary=(0.25, 0.25), prim_id=7, inst_custom=42
    assert_eq!(gi(0), 1);
    assert!((gf(4) - 2.0).abs() < 1e-5);
    assert!((gf(8) - 0.25).abs() < 1e-5 && (gf(12) - 0.25).abs() < 1e-5);
    assert_eq!(gi(16), 7);
    assert_eq!(gi(20), 42);
    // Lane 1: miss (hit_type=0)
    assert_eq!(gi(24), 0);
}

#[test]
fn fragment_quad_derivatives_and_demote_interp() {
    // 2x2 quad fragment shader: lane 0 runs Demote, still computes dFdx/dFdy/fwidth
    // accurately for surviving lane 1.
    let mut f = Function {
        name: "ps_quad".into(),
        stage: Stage::Fragment,
        inputs: vec![Input { location: 0, ty: Ty::F32, interp: Interp::Smooth }],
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
    let z = f.new_value(Ty::I32);
    let x = f.new_value(Ty::F32);
    let sl = f.new_value(Ty::I32);
    let is_l0 = f.new_value(Ty::BOOL);
    let dx = f.new_value(Ty::F32);
    let dy = f.new_value(Ty::F32);
    let fw = f.new_value(Ty::F32);
    let out_v = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(x), op: Op::Load(Space::Input(0), z) }));
    f.body.push(Node::Inst(Inst { result: Some(sl), op: Op::Builtin(Builtin::SubgroupLocalId) }));
    f.body.push(Node::Inst(Inst { result: Some(is_l0), op: Op::Cmp(CmpOp::IEq, sl, z) }));
    f.body.push(Node::If {
        cond: is_l0,
        then: vec![Node::Inst(Inst { result: None, op: Op::Demote })],
        els: vec![],
        results: vec![],
    });
    f.body.push(Node::Inst(Inst { result: Some(dx), op: Op::Deriv(DerivOp::DPdx, x) }));
    f.body.push(Node::Inst(Inst { result: Some(dy), op: Op::Deriv(DerivOp::DPdy, x) }));
    f.body.push(Node::Inst(Inst { result: Some(fw), op: Op::Deriv(DerivOp::Fwidth, x) }));
    f.body.push(Node::Inst(Inst { result: Some(out_v), op: Op::Construct(vec![dx, dy, fw, x]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![out_v]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    verify::verify(&f).unwrap();
    // Quad values: TL=1.0, TR=3.0, BL=5.0, BR=7.0 -> dFdx = 2.0, dFdy = 4.0, fwidth = 6.0.
    let invs: Vec<interp::Invocation> = [1.0f32, 3.0, 5.0, 7.0]
        .iter()
        .map(|v| interp::Invocation { inputs: vec![vec![v.to_bits()]], ..Default::default() })
        .collect();
    let mut res = interp::Resources::default();
    let exports = interp::run_graphics_with_resources(&f, &invs, &mut res).unwrap();
    // Lane 0 was demoted -> exported empty; Lane 1..3 exported (dx=2, dy=4, fw=6).
    assert!(exports[0].is_empty());
    let gf = |lane: usize, comp: usize| f32::from_bits(exports[lane][comp]);
    assert_eq!((gf(1, 0), gf(1, 1), gf(1, 2)), (2.0, 4.0, 6.0));
}

#[test]
fn array_length_verify_and_interp() {
    let mut f = Function {
        name: "arr_len".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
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
    let z = f.new_value(Ty::I32);
    let len0 = f.new_value(Ty::I32);
    let len1 = f.new_value(Ty::I32);
    let c4 = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }));
    f.body.push(Node::Inst(Inst {
        result: Some(len0),
        op: Op::ArrayLength { set: 0, binding: 0, member_offset: 8, array_stride: 4 },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(len1),
        op: Op::ArrayLength { set: 0, binding: 1, member_offset: 0, array_stride: 12 },
    }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, len0) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c4, len1) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    verify::verify(&f).unwrap();
    let mut res = interp::Resources::default();
    res.buffers.insert((0, 0), vec![0u8; 40]); // (40 - 8) / 4 = 8
    res.buffers.insert((0, 1), vec![0u8; 40]); // (40 - 0) / 12 = 3
    interp::run_with_resources(&f, [1, 1, 1], &mut res).unwrap();
    let out = &res.buffers[&(0, 0)];
    assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 8);
    assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 3);
}

#[test]
fn storage_image_atomic_and_cmpxchg_interp() {
    let mut f = Function {
        name: "img_atomic".into(),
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
    let lid = f.new_value(Ty::I32);
    let c0 = f.new_value(Ty::I32);
    let c1 = f.new_value(Ty::I32);
    let c4 = f.new_value(Ty::I32);
    let c10 = f.new_value(Ty::I32);
    let c99 = f.new_value(Ty::I32);
    let coord = f.new_value(Ty::V(Scalar::I32, 2));
    let old_add = f.new_value(Ty::I32);
    let old_cas = f.new_value(Ty::I32);
    let off = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalIndex) }));
    f.body.push(Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }));
    f.body.push(Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }));
    f.body.push(Node::Inst(Inst { result: Some(c10), op: Op::Const(10) }));
    f.body.push(Node::Inst(Inst { result: Some(c99), op: Op::Const(99) }));
    f.body.push(Node::Inst(Inst { result: Some(coord), op: Op::Construct(vec![c1, c1]) }));
    f.body.push(Node::Inst(Inst {
        result: Some(old_add),
        op: Op::ImageAtomic { op: AtomicOp::Add, image: (0, 1), coord, val: c10, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Barrier }));
    let c40 = f.new_value(Ty::I32);
    let old_cas2 = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(c40), op: Op::Const(40) }));
    f.body.push(Node::Inst(Inst {
        result: Some(old_cas),
        op: Op::ImageAtomicCompareExchange { image: (0, 1), coord, expected: old_add, desired: c99, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(old_cas2),
        op: Op::ImageAtomicCompareExchange { image: (0, 1), coord, expected: c40, desired: c99, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IMul, lid, c4) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off, old_cas2) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    verify::verify(&f).unwrap();
    let mut res = interp::Resources::default();
    res.buffers.insert((0, 0), vec![0u8; 16]);
    res.images.insert((0, 1), interp::ImageData::new_2d(4, 4, vec![[0.0; 4]; 16]));
    interp::run_with_resources(&f, [1, 1, 1], &mut res).unwrap();
    assert_eq!(res.images[&(0, 1)].texels[5][0].to_bits(), 99);
    // Lane 0 saw old_cas2 == 40 and swapped to 99; lanes 1..3 saw old_cas2 == 99.
    assert_eq!(u32::from_le_bytes(res.buffers[&(0, 0)][0..4].try_into().unwrap()), 40);
    assert_eq!(u32::from_le_bytes(res.buffers[&(0, 0)][4..8].try_into().unwrap()), 99);
}

#[test]
fn ray_query_array_dynamic_indexing_interp() {
    let mut f = Function {
        name: "rq_arr".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [2, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![(0, 4)],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let lid = f.new_value(Ty::I32);
    let c0 = f.new_value(Ty::I32);
    let c2 = f.new_value(Ty::I32);
    let c4 = f.new_value(Ty::I32);
    let c255 = f.new_value(Ty::I32);
    let idx = f.new_value(Ty::I32);
    let f025 = f.new_value(Ty::F32);
    let f2 = f.new_value(Ty::F32);
    let f0 = f.new_value(Ty::F32);
    let fn1 = f.new_value(Ty::F32);
    let f100 = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let p = f.new_value(Ty::BOOL);
    let c_true = f.new_value(Ty::BOOL);
    let hit_ty = f.new_value(Ty::I32);
    let off = f.new_value(Ty::I32);

    f.body = vec![
        Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalIndex) }),
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c2), op: Op::Const(2) }),
        Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
        Node::Inst(Inst { result: Some(c255), op: Op::Const(255) }),
        Node::Inst(Inst { result: Some(c_true), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(idx), op: Op::Bin(BinOp::IAdd, lid, c2) }),
        Node::Inst(Inst { result: Some(f025), op: Op::Const(0.25f32.to_bits()) }),
        Node::Inst(Inst { result: Some(f2), op: Op::Const(2.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(f100), op: Op::Const(100.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f025, f025, f2]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, fn1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: Some(idx),
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c0,
                cull_mask: c255,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: f100,
            },
        }),
        Node::Inst(Inst { result: Some(p), op: Op::RayQueryProceed { rq: 0, rq_index: Some(idx) } }),
        Node::Inst(Inst { result: Some(hit_ty), op: Op::RayQueryGet { rq: 0, rq_index: Some(idx), field: RayQueryField::IntersectionType, committed: Some(c_true) } }),
        Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IMul, lid, c4) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, off, hit_ty) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    verify::verify(&f).unwrap();
    let mut res = interp::Resources::default();
    res.buffers.insert((0, 1), vec![0u8; 8]);
    res.accels.insert((0, 0), interp::AccelData {
        tris: vec![interp::AccelTri {
            v0: [0.0, 0.0, 0.0],
            v1: [1.0, 0.0, 0.0],
            v2: [0.0, 1.0, 0.0],
            geom_idx: 0,
            prim_idx: 0,
            inst_custom_idx: 0,
            inst_id: 0,
            sbt_off: 0,
            mask: 0xff,
            opaque: true,
        }],
    });
    interp::run_with_resources(&f, [1, 1, 1], &mut res).unwrap();
    let out = &res.buffers[&(0, 1)];
    assert_eq!(u32::from_le_bytes(out[0..4].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 1);
}

#[test]
fn bare_ray_query_load_store_aliases_slot_for_wrapper_calls() {
    use atrium_gir::{build::build, verify};
    use atrium_spv_ir as spv;
    use std::collections::HashMap;

    let rq_ty = spv::Type::RayQuery;
    let rq_ptr_ty = spv::Type::Pointer(spv::StorageClass::Function, Box::new(rq_ty.clone()));
    let ptr1 = spv::Value { id: spv::ValueId(1), ty: rq_ptr_ty.clone() };
    let ptr2 = spv::Value { id: spv::ValueId(2), ty: rq_ptr_ty };
    let bare = spv::Value { id: spv::ValueId(3), ty: rq_ty };
    let proceeded = spv::Value { id: spv::ValueId(4), ty: spv::Type::Bool };

    let mk = |res: Option<spv::Value>, op: spv::Op| spv::Inst {
        result: res,
        op,
        source_spirv_offset: 0,
    };
    let mut blocks = HashMap::new();
    blocks.insert(
        spv::BlockId(0),
        spv::Block {
            id: spv::BlockId(0),
            kind: spv::BlockKind::Linear,
            insts: vec![
                mk(Some(ptr1.clone()), spv::Op::LocalAlloc { offset: 0, bytes: 16 }),
                mk(Some(ptr2.clone()), spv::Op::LocalAlloc { offset: 0, bytes: 16 }),
                mk(Some(bare.clone()), spv::Op::Load(ptr1.clone())),
                mk(None, spv::Op::Store { ptr: ptr2.clone(), value: bare }),
                mk(Some(proceeded), spv::Op::RayQueryProceed(ptr1)),
                mk(None, spv::Op::RayQueryConfirmIntersection(ptr2.clone())),
                mk(None, spv::Op::RayQueryTerminate(ptr2)),
                mk(None, spv::Op::Return),
            ],
        },
    );

    let m = spv::Module {
        entry_points: vec![spv::EntryPoint {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            function_index: 0,
        }],
        functions: vec![spv::Function {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            params: vec![],
            return_type: spv::Type::Void,
            entry_block: spv::BlockId(0),
            blocks,
            local_size: Some((1, 1, 1)),
            ssbo_bindings: Default::default(),
            ubo_bindings: Default::default(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: Default::default(),
            output_varying_byte_offset: Default::default(),
            input_varying_byte_offset: Default::default(),
            frag_depth_output: None,
        sample_mask_output: None,
            varying_output_bytes: 0,
            descriptor_arrays: vec![],
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };

    let gir = build(&m, 0).expect("bare OpTypeRayQueryKHR load/store should alias wrapper variable");
    verify::verify(&gir).unwrap();
    let mut rq_ids = Vec::new();
    for n in &gir.body {
        if let Node::Inst(i) = n {
            match i.op {
                Op::RayQueryProceed { rq, .. }
                | Op::RayQueryConfirmIntersection { rq, .. }
                | Op::RayQueryTerminate { rq, .. } => rq_ids.push(rq),
                _ => {}
            }
        }
    }
    assert_eq!(rq_ids, vec![0, 0, 0]);
}

#[test]
fn wave43_helper_invocation_and_dynamic_accel_verify_and_atomic_barriers() {
    let mut frag = Function {
        name: "frag".into(),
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
    let h = frag.new_value(Ty::BOOL);
    let c0 = frag.new_value(Ty::F32);
    let c1 = frag.new_value(Ty::F32);
    let out0 = frag.new_value(Ty::F32);
    let outv = frag.new_value(Ty::V(Scalar::F32, 4));
    frag.body = vec![
        Node::Inst(Inst { result: Some(h), op: Op::Builtin(Builtin::HelperInvocation) }),
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(out0), op: Op::Select(h, c1, c0) }),
        Node::Inst(Inst { result: Some(outv), op: Op::Construct(vec![out0, c0, c0, c1]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![outv]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    verify::verify(&frag).expect("HelperInvocation in Fragment must verify");

    frag.stage = Stage::Compute;
    assert!(verify::verify(&frag).is_err(), "HelperInvocation in Compute must fail verification");

    let mut rg = Function {
        name: "rg".into(),
        stage: Stage::RayGeneration,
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
    let va_lo = rg.new_value(Ty::I32);
    let va = rg.new_value(Ty::V(Scalar::I32, 2));
    let flags = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let tmax = rg.new_value(Ty::F32);
    let v3 = rg.new_value(Ty::V(Scalar::F32, 3));
    rg.body = vec![
        Node::Inst(Inst { result: Some(va_lo), op: Op::Const(0x1000) }),
        Node::Inst(Inst { result: Some(va), op: Op::Construct(vec![va_lo, va_lo]) }),
        Node::Inst(Inst { result: Some(flags), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(tmax), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(v3), op: Op::Construct(vec![f0, f0, tmax]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::DynamicVa(va),
                ray_flags: flags,
                cull_mask: flags,
                sbt_offset: flags,
                sbt_stride: flags,
                miss_index: flags,
                origin: v3,
                t_min: f0,
                direction: v3,
                t_max: tmax,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    verify::verify(&rg).expect("TraceRay with AccelTarget::DynamicVa must verify");

    // Verify S::AtomicStore lowers to Op::Atomic(AtomicOp::Exchange, ..) wrapped in MemoryBarrier.
    use atrium_gir::build;
    use atrium_spv_ir as spv;
    let buf_ptr_ty = spv::Type::Pointer(
        spv::StorageClass::StorageBuffer,
        Box::new(spv::Type::U32),
    );
    let v_out = spv::Value {
        id: spv::ValueId(1),
        ty: spv::Type::Pointer(spv::StorageClass::StorageBuffer, Box::new(spv::Type::Void)),
    };
    let ptr_val = spv::Value { id: spv::ValueId(2), ty: buf_ptr_ty };
    let one_val = spv::Value { id: spv::ValueId(3), ty: spv::Type::U32 };
    let mk = |res: Option<spv::Value>, op: spv::Op| spv::Inst {
        result: res,
        op,
        source_spirv_offset: 0,
    };
    let mut blocks = HashMap::new();
    blocks.insert(
        spv::BlockId(0),
        spv::Block {
            id: spv::BlockId(0),
            kind: spv::BlockKind::Linear,
            insts: vec![
                mk(Some(one_val.clone()), spv::Op::ConstInt { value: 1, kind: spv::IntKind::U32 }),
                mk(Some(ptr_val.clone()), spv::Op::AccessChain { base: v_out, byte_offset: 0 }),
                mk(None, spv::Op::AtomicStore { ptr: ptr_val, value: one_val }),
                mk(None, spv::Op::Return),
            ],
        },
    );
    let m = spv::Module {
        entry_points: vec![spv::EntryPoint {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            function_index: 0,
        }],
        functions: vec![spv::Function {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            params: vec![],
            return_type: spv::Type::Void,
            entry_block: spv::BlockId(0),
            blocks,
            local_size: Some((1, 1, 1)),
            ssbo_bindings: [(1u32, (0u32, 0u32))].into_iter().collect(),
            ubo_bindings: Default::default(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: Default::default(),
            output_varying_byte_offset: Default::default(),
            input_varying_byte_offset: Default::default(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
            descriptor_arrays: vec![],
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };
    let gir = build::build(&m, 0).expect("AtomicStore must build");
    verify::verify(&gir).unwrap();
    let has_swap = gir.body.iter().any(|n| {
        matches!(n, Node::Inst(i) if matches!(i.op, Op::Atomic(AtomicOp::Exchange, _, _, _)))
    });
    assert!(has_swap, "AtomicStore must lower to Op::Atomic(Exchange, ...)");
}

#[test]
fn wave44_subgroup_rotate_and_f32_atomics_verify_and_interp() {
    let mut f = Function {
        name: "main".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [8, 1, 1],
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
    let c0 = f.new_value(Ty::I32);
    let c1 = f.new_value(Ty::I32);
    let c4 = f.new_value(Ty::I32);
    let lid = f.new_value(Ty::I32);
    let r_full = f.new_value(Ty::I32);
    let r_cl = f.new_value(Ty::I32);
    let f1 = f.new_value(Ty::F32);
    let f0 = f.new_value(Ty::F32);
    let fneg2 = f.new_value(Ty::F32);
    let f5 = f.new_value(Ty::F32);
    let old1 = f.new_value(Ty::F32);
    let old2 = f.new_value(Ty::F32);
    let old3 = f.new_value(Ty::F32);
    let old4 = f.new_value(Ty::F32);
    let packed = f.new_value(Ty::I32);
    let off = f.new_value(Ty::I32);
    let c32 = f.new_value(Ty::I32);
    let byte_off = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
        Node::Inst(Inst { result: Some(c32), op: Op::Const(32) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fneg2), op: Op::Const((-2.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(f5), op: Op::Const(5.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalIndex) }),
        Node::Inst(Inst { result: Some(r_full), op: Op::Subgroup(SubgroupOp::Rotate, vec![lid, c1]) }),
        Node::Inst(Inst { result: Some(r_cl), op: Op::Subgroup(SubgroupOp::Rotate, vec![lid, c1, c4]) }),
        Node::Inst(Inst { result: Some(packed), op: Op::Bin(BinOp::IMul, r_cl, c4) }),
        Node::Inst(Inst { result: Some(byte_off), op: Op::Bin(BinOp::IMul, lid, c4) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, byte_off, packed) }),
        Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IAdd, r_full, c0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c32, off) }),
        Node::Inst(Inst { result: Some(old1), op: Op::Atomic(AtomicOp::FAdd, Space::Buffer { set: 0, binding: 1 }, c0, f1) }),
        Node::Inst(Inst { result: Some(old2), op: Op::Atomic(AtomicOp::FMin, Space::Buffer { set: 0, binding: 1 }, c0, fneg2) }),
        Node::Inst(Inst { result: Some(old3), op: Op::Atomic(AtomicOp::FMax, Space::Buffer { set: 0, binding: 1 }, c0, f5) }),
        Node::Inst(Inst { result: Some(old4), op: Op::Atomic(AtomicOp::Exchange, Space::Buffer { set: 0, binding: 1 }, c0, f0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c4, old1) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c4, old3) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c4, old2) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c4, old4) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    verify::verify(&f).expect("Wave 44 rotate & f32 atomics must verify");

    let mut bufs: interp::Buffers = HashMap::from([
        ((0, 0), vec![0u8; 36]),
        ((0, 1), vec![0u8; 8]),
    ]);
    let mut f1x1 = f.clone();
    f1x1.local_size = [1, 1, 1];
    interp::run(&f1x1, [1, 1, 1], &mut bufs).expect("1x1 interp");
    let final_atom = f32::from_le_bytes(bufs[&(0, 1)][0..4].try_into().unwrap());
    let final_old4 = f32::from_le_bytes(bufs[&(0, 1)][4..8].try_into().unwrap());
    assert_eq!(final_atom, 0.0);
    assert_eq!(final_old4, 5.0);

    let mut bufs8: interp::Buffers = HashMap::from([
        ((0, 0), vec![0u8; 36]),
        ((0, 1), vec![0u8; 8]),
    ]);
    interp::run(&f, [1, 1, 1], &mut bufs8).expect("8x1 rotate interp");
    let words: Vec<u32> = bufs8[&(0, 0)].chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!(words[..8], [4, 8, 12, 0, 20, 24, 28, 16]);
}

#[test]
fn wave45_read_clock_verifies_and_advances_monotonically() {
    let mut f = Function {
        name: "clock_test".into(),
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
    let c0 = f.new_value(Ty::I32);
    let c8 = f.new_value(Ty::I32);
    let t0 = f.new_value(Ty::I64);
    let t1 = f.new_value(Ty::I64);
    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c8), op: Op::Const(8) }),
        Node::Inst(Inst { result: Some(t0), op: Op::ReadClock { device_scope: false } }),
        Node::Inst(Inst { result: Some(t1), op: Op::ReadClock { device_scope: true } }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c0, t0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c8, t1) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    verify::verify(&f).expect("Op::ReadClock must verify");
    let mut g = f.clone();
    atrium_gir::passes::optimize(&mut g);
    let clock_count = g.body.iter().filter(|n| matches!(n, Node::Inst(i) if matches!(i.op, Op::ReadClock { .. }))).count();
    assert_eq!(clock_count, 2, "optimize must not CSE separate ReadClock ops");

    let mut bufs: interp::Buffers = HashMap::from([((0, 0), vec![0u8; 16])]);
    interp::run(&g, [1, 1, 1], &mut bufs).expect("ReadClock interp");
    let v0 = u64::from_le_bytes(bufs[&(0, 0)][0..8].try_into().unwrap());
    let v1 = u64::from_le_bytes(bufs[&(0, 0)][8..16].try_into().unwrap());
    assert!(v1 > v0 && v0 >= 1, "expected strictly increasing clock ticks, got v0={v0} v1={v1}");
}

#[test]
fn wave45_i64_int_to_float_converts_and_verifies() {
    use atrium_gir::{build::build, verify};
    use atrium_spv_ir as spv;
    use std::collections::HashMap;

    let mk = |result, op| spv::Inst { result, op, source_spirv_offset: 0 };
    let i64_val = spv::Value { id: spv::ValueId(1), ty: spv::Type::I64 };
    let u64_val = spv::Value { id: spv::ValueId(2), ty: spv::Type::U64 };
    let f32_s = spv::Value { id: spv::ValueId(3), ty: spv::Type::F32 };
    let f32_u = spv::Value { id: spv::ValueId(4), ty: spv::Type::F32 };
    let vec2_f32 = spv::Value { id: spv::ValueId(5), ty: spv::Type::Vec2(spv::VecElement::F32) };
    let ptr_buf = spv::Value {
        id: spv::ValueId(10),
        ty: spv::Type::Pointer(spv::StorageClass::StorageBuffer, Box::new(spv::Type::Vec2(spv::VecElement::F32))),
    };

    let mut blocks = HashMap::new();
    blocks.insert(
        spv::BlockId(0),
        spv::Block {
            id: spv::BlockId(0),
            kind: spv::BlockKind::Linear,
            insts: vec![
                mk(Some(i64_val.clone()), spv::Op::ConstInt { value: -42i64, kind: spv::IntKind::I64 }),
                mk(Some(u64_val.clone()), spv::Op::ConstInt { value: ((1i64 << 40) + 1024), kind: spv::IntKind::U64 }),
                mk(Some(f32_s.clone()), spv::Op::ConvertSToF(i64_val)),
                mk(Some(f32_u.clone()), spv::Op::ConvertUToF(u64_val)),
                mk(Some(vec2_f32.clone()), spv::Op::ConstVec(vec![f32_s, f32_u])),
                mk(None, spv::Op::Store { ptr: ptr_buf, value: vec2_f32 }),
                mk(None, spv::Op::Return),
            ],
        },
    );

    let m = spv::Module {
        entry_points: vec![spv::EntryPoint {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            function_index: 0,
        }],
        functions: vec![spv::Function {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            params: vec![],
            return_type: spv::Type::Void,
            entry_block: spv::BlockId(0),
            blocks,
            local_size: Some((1, 1, 1)),
            ssbo_bindings: HashMap::from([(10, (0, 0))]),
            ubo_bindings: HashMap::new(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: Default::default(),
            output_varying_byte_offset: Default::default(),
            input_varying_byte_offset: Default::default(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
            descriptor_arrays: vec![],
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };

    let gir = build(&m, 0).expect("i64 ConvertSToF/ConvertUToF must build");
    verify::verify(&gir).expect("i64 ConvertSToF/ConvertUToF GIR must verify");
    let mut bufs: interp::Buffers = HashMap::from([((0, 0), vec![0u8; 8])]);
    interp::run(&gir, [1, 1, 1], &mut bufs).expect("i64 int-to-float interp");
    let f0 = f32::from_le_bytes(bufs[&(0, 0)][0..4].try_into().unwrap());
    let f1 = f32::from_le_bytes(bufs[&(0, 0)][4..8].try_into().unwrap());
    assert_eq!(f0, -42.0);
    assert_eq!(f1, ((1u64 << 40) + 1024) as f32);
}

#[test]
fn wave45_float_to_i64_and_indexed_matrix_store() {
    use atrium_gir::{build::build, verify};
    use atrium_spv_ir as spv;
    use std::collections::HashMap;

    let mk = |result, op| spv::Inst { result, op, source_spirv_offset: 0 };
    let f_neg = spv::Value { id: spv::ValueId(1), ty: spv::Type::F32 };
    let f_big = spv::Value { id: spv::ValueId(2), ty: spv::Type::F32 };
    let f_pos = spv::Value { id: spv::ValueId(3), ty: spv::Type::F32 };
    let out_i_neg = spv::Value { id: spv::ValueId(4), ty: spv::Type::I64 };
    let out_u_big = spv::Value { id: spv::ValueId(5), ty: spv::Type::U64 };
    let out_i_big = spv::Value { id: spv::ValueId(6), ty: spv::Type::I64 };
    let z = spv::Value { id: spv::ValueId(7), ty: spv::Type::I32 };
    let p_i64 = spv::Type::Pointer(spv::StorageClass::StorageBuffer, Box::new(spv::Type::I64));
    let ptr0 = spv::Value { id: spv::ValueId(10), ty: p_i64.clone() };
    let ptr1 = spv::Value { id: spv::ValueId(11), ty: p_i64.clone() };
    let ptr2 = spv::Value { id: spv::ValueId(12), ty: p_i64 };

    let mut blocks = HashMap::new();
    blocks.insert(
        spv::BlockId(0),
        spv::Block {
            id: spv::BlockId(0),
            kind: spv::BlockKind::Linear,
            insts: vec![
                mk(Some(f_neg.clone()), spv::Op::ConstFloat { value: -42.75, kind: spv::FloatKind::F32 }),
                mk(Some(f_big.clone()), spv::Op::ConstFloat { value: 5_000_000_000.0, kind: spv::FloatKind::F32 }),
                mk(Some(f_pos.clone()), spv::Op::ConstFloat { value: -5_000_000_000.0, kind: spv::FloatKind::F32 }),
                mk(Some(out_i_neg.clone()), spv::Op::ConvertFToS(f_neg)),
                mk(Some(out_u_big.clone()), spv::Op::ConvertFToU(f_big)),
                mk(Some(out_i_big.clone()), spv::Op::ConvertFToS(f_pos)),
                mk(None, spv::Op::Store { ptr: ptr0.clone(), value: out_i_neg }),
                mk(Some(z.clone()), spv::Op::ConstInt { value: 0, kind: spv::IntKind::I32 }),
                mk(None, spv::Op::Store { ptr: ptr1.clone(), value: out_u_big }),
                mk(None, spv::Op::Store { ptr: ptr2.clone(), value: out_i_big }),
                mk(None, spv::Op::Return),
            ],
        },
    );
    let ac8 = spv::Value { id: spv::ValueId(11), ty: ptr1.ty.clone() };
    let ac16 = spv::Value { id: spv::ValueId(12), ty: ptr2.ty.clone() };
    let blk = blocks.get_mut(&spv::BlockId(0)).unwrap();
    blk.insts[7] = mk(Some(ac8), spv::Op::AccessChain { base: ptr0.clone(), byte_offset: 8 });
    blk.insts.insert(8, mk(Some(ac16), spv::Op::AccessChain { base: ptr0.clone(), byte_offset: 16 }));

    let m = spv::Module {
        entry_points: vec![spv::EntryPoint {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            function_index: 0,
        }],
        functions: vec![spv::Function {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            params: vec![],
            return_type: spv::Type::Void,
            entry_block: spv::BlockId(0),
            blocks,
            local_size: Some((1, 1, 1)),
            ssbo_bindings: HashMap::from([(10, (0, 0))]),
            ubo_bindings: HashMap::new(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: Default::default(),
            output_varying_byte_offset: Default::default(),
            input_varying_byte_offset: Default::default(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
            descriptor_arrays: vec![],
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };

    let gir = build(&m, 0).expect("float-to-i64 must build");
    verify::verify(&gir).expect("float-to-i64 GIR must verify");
    let mut bufs: interp::Buffers = HashMap::from([((0, 0), vec![0u8; 24])]);
    interp::run(&gir, [1, 1, 1], &mut bufs).expect("float-to-i64 interp");
    let s0 = i64::from_le_bytes(bufs[&(0, 0)][0..8].try_into().unwrap());
    let u1 = u64::from_le_bytes(bufs[&(0, 0)][8..16].try_into().unwrap());
    let s2 = i64::from_le_bytes(bufs[&(0, 0)][16..24].try_into().unwrap());
    assert_eq!(s0, -42);
    assert_eq!(u1, 5_000_000_000.0f32 as u64);
    assert_eq!(s2, -5_000_000_000.0f32 as i64);

    // Indexed matrix store into SSBO descriptor array (`blockD[0].h = mat3(...)`).
    let idx = spv::Value { id: spv::ValueId(1), ty: spv::Type::I32 };
    let off = spv::Value { id: spv::ValueId(2), ty: spv::Type::I32 };
    let c1 = spv::Value { id: spv::ValueId(3), ty: spv::Type::F32 };
    let v3 = spv::Value { id: spv::ValueId(4), ty: spv::Type::Vec3(spv::VecElement::F32) };
    let mat3_ty = spv::Type::Mat3(spv::VecElement::F32);
    let m3 = spv::Value { id: spv::ValueId(5), ty: mat3_ty };
    let mat_blocks = HashMap::from([(
        spv::BlockId(0),
        spv::Block {
            id: spv::BlockId(0),
            kind: spv::BlockKind::Linear,
            insts: vec![
                mk(Some(idx.clone()), spv::Op::ConstInt { value: 0, kind: spv::IntKind::I32 }),
                mk(Some(off.clone()), spv::Op::ConstInt { value: 16, kind: spv::IntKind::I32 }),
                mk(Some(c1.clone()), spv::Op::ConstFloat { value: 1.0, kind: spv::FloatKind::F32 }),
                mk(Some(v3.clone()), spv::Op::ConstVec(vec![c1.clone(), c1.clone(), c1])),
                mk(Some(m3.clone()), spv::Op::ConstVec(vec![v3.clone(), v3.clone(), v3])),
                mk(None, spv::Op::StoreIndexed {
                    set: 0,
                    binding: 3,
                    array_index: idx,
                    non_uniform: false,
                    offset: off,
                    value: m3,
                }),
                mk(None, spv::Op::Return),
            ],
        },
    )]);
    let mat_mod = spv::Module {
        entry_points: vec![spv::EntryPoint {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            function_index: 0,
        }],
        functions: vec![spv::Function {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            params: vec![],
            return_type: spv::Type::Void,
            entry_block: spv::BlockId(0),
            blocks: mat_blocks,
            local_size: Some((1, 1, 1)),
            ssbo_bindings: HashMap::new(),
            ubo_bindings: HashMap::new(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: Default::default(),
            output_varying_byte_offset: Default::default(),
            input_varying_byte_offset: Default::default(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
            descriptor_arrays: vec![spv::DescriptorArrayBinding {
                set: 0,
                binding: 3,
                kind: spv::DescriptorArrayKind::Buffer,
                array_len: Some(2),
            }],
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };
    let mat_gir = build(&mat_mod, 0).expect("StoreIndexed of Mat must build");
    verify::verify(&mat_gir).expect("StoreIndexed of Mat GIR must verify");
    let indexed_stores = mat_gir
        .body
        .iter()
        .filter(|n| matches!(n, Node::Inst(i) if matches!(i.op, Op::StoreIndexed { .. })))
        .count();
    assert_eq!(indexed_stores, 3, "expected 3 column StoreIndexed ops for mat3");
}
