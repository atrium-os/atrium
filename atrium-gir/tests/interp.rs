//! Interpreter semantics on hand-built GIR: loop parameters and results,
//! if results, divergent break and return, and the verifier's checks.

use atrium_gir::*;
use std::collections::HashMap;

struct K {
    f: Function,
}

impl K {
    fn new() -> Self {
        K { f: Function { name: "t".into(), stage: Stage::Compute, inputs: vec![], outputs: vec![], local_size: [8, 1, 1], types: vec![], privates: vec![], workgroup_bytes: 0, buffers: vec![(0, 0)], push_bytes: 0, body: vec![] } }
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
        varying_output_bytes: 0,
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
