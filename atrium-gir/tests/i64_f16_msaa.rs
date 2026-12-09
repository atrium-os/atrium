//! GIR build, verify (positive & negative), optimize, and interpreter tests for
//! Int64, 64-bit atomics, Float16, and MSAA ImageLoad (sample).

use atrium_gir::*;

fn empty_cs(name: &str) -> Function {
    Function {
        name: name.into(),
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
    }
}

#[test]
fn interp_i64_arith_shifts_cmp_conv_and_atomics() {
    let mut f = empty_cs("i64_ops");
    let mut r = vec![];
    let c0 = f.new_value(Ty::I32);
    let c8 = f.new_value(Ty::I32);
    let c16 = f.new_value(Ty::I32);
    let c24 = f.new_value(Ty::I32);
    let c32 = f.new_value(Ty::I32);
    let c40 = f.new_value(Ty::I32);
    let c_neg = f.new_value(Ty::I32);
    let c_sh = f.new_value(Ty::I32);
    let c_a = f.new_value(Ty::I64);
    let c_b = f.new_value(Ty::I64);
    let c_exp = f.new_value(Ty::I64);
    let c_des = f.new_value(Ty::I64);

    r.push(Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }));
    r.push(Node::Inst(Inst { result: Some(c8), op: Op::Const(8) }));
    r.push(Node::Inst(Inst { result: Some(c16), op: Op::Const(16) }));
    r.push(Node::Inst(Inst { result: Some(c24), op: Op::Const(24) }));
    r.push(Node::Inst(Inst { result: Some(c32), op: Op::Const(32) }));
    r.push(Node::Inst(Inst { result: Some(c40), op: Op::Const(40) }));
    r.push(Node::Inst(Inst { result: Some(c_neg), op: Op::Const((-5i32) as u32) }));
    r.push(Node::Inst(Inst { result: Some(c_sh), op: Op::Const(4) }));
    r.push(Node::Inst(Inst { result: Some(c_a), op: Op::ConstI64(0x0000_0001_0000_0000) }));
    r.push(Node::Inst(Inst { result: Some(c_b), op: Op::ConstI64(0x0000_0000_0000_0010) }));
    r.push(Node::Inst(Inst { result: Some(c_exp), op: Op::ConstI64(100) }));
    r.push(Node::Inst(Inst { result: Some(c_des), op: Op::ConstI64(999) }));

    // Use dynamic load from offset 0 so optimizer doesn't fold everything away.
    let v_in = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst { result: Some(v_in), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c0) }));
    let sum = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::IAdd, v_in, c_a) }));
    let shl = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst { result: Some(shl), op: Op::Bin(BinOp::Shl, sum, c_sh) }));
    let sext = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst { result: Some(sext), op: Op::Conv(ConvOp::I32ToI64S, c_neg) }));
    let ashr = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst { result: Some(ashr), op: Op::Bin(BinOp::AShr, sext, c_sh) }));
    let cmp_s = f.new_value(Ty::BOOL);
    r.push(Node::Inst(Inst { result: Some(cmp_s), op: Op::Cmp(CmpOp::SLt, ashr, c_b) }));
    let picked = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst { result: Some(picked), op: Op::Select(cmp_s, shl, c_b) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c8, picked) }));

    let old_add = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst {
        result: Some(old_add),
        op: Op::Atomic(AtomicOp::Add, Space::Buffer { set: 0, binding: 0 }, c16, c_b),
    }));
    let old_max = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst {
        result: Some(old_max),
        op: Op::Atomic(AtomicOp::UMax, Space::Buffer { set: 0, binding: 0 }, c24, c_a),
    }));
    let old_cas = f.new_value(Ty::I64);
    r.push(Node::Inst(Inst {
        result: Some(old_cas),
        op: Op::AtomicCompareExchange(Space::Buffer { set: 0, binding: 0 }, c32, c_exp, c_des),
    }));
    r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c40, old_add) }));
    let _ = (old_max, old_cas);
    r.push(Node::Inst(Inst { result: None, op: Op::Return }));
    f.body = r;

    verify::verify(&f).unwrap();
    passes::optimize(&mut f);
    verify::verify(&f).unwrap();

    let mut buf = vec![0u8; 48];
    buf[0..8].copy_from_slice(&3u64.to_le_bytes());
    buf[16..24].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
    buf[24..32].copy_from_slice(&5u64.to_le_bytes());
    buf[32..40].copy_from_slice(&100u64.to_le_bytes());

    let mut res = interp::Resources::default();
    res.buffers.insert((0, 0), buf);
    interp::run_with_resources(&f, [1, 1, 1], &mut res).unwrap();

    let out = &res.buffers[&(0, 0)];
    let g64 = |off: usize| u64::from_le_bytes(out[off..off + 8].try_into().unwrap());
    assert_eq!(g64(8), (3u64 + 0x1_0000_0000u64) << 4);
    assert_eq!(g64(16), 0x1_0000_0010u64);
    assert_eq!(g64(24), 0x1_0000_0000u64);
    assert_eq!(g64(32), 999u64);
    assert_eq!(g64(40), 0x1_0000_0000u64);
}

#[test]
fn interp_f16_ssbo_load_add_store() {
    let mut f = empty_cs("f16_ops");
    let c0 = f.new_value(Ty::I32);
    let c2 = f.new_value(Ty::I32);
    let c_half = f.new_value(Ty::F16);
    let v0 = f.new_value(Ty::F16);
    let v0_f32 = f.new_value(Ty::F32);
    let ch_f32 = f.new_value(Ty::F32);
    let sum_f32 = f.new_value(Ty::F32);
    let sum_f16 = f.new_value(Ty::F16);

    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c2), op: Op::Const(2) }),
        Node::Inst(Inst { result: Some(c_half), op: Op::Const(0x3800) }), // 0.5_f16
        Node::Inst(Inst { result: Some(v0), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c0) }),
        Node::Inst(Inst { result: Some(v0_f32), op: Op::Conv(ConvOp::F16ToF32, v0) }),
        Node::Inst(Inst { result: Some(ch_f32), op: Op::Conv(ConvOp::F16ToF32, c_half) }),
        Node::Inst(Inst { result: Some(sum_f32), op: Op::Bin(BinOp::FAdd, v0_f32, ch_f32) }),
        Node::Inst(Inst { result: Some(sum_f16), op: Op::Conv(ConvOp::F32ToF16, sum_f32) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c2, sum_f16) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    verify::verify(&f).unwrap();
    passes::optimize(&mut f);
    verify::verify(&f).unwrap();

    let mut buf = vec![0u8; 4];
    buf[0..2].copy_from_slice(&0x3C00u16.to_le_bytes()); // 1.0_f16
    let mut res = interp::Resources::default();
    res.buffers.insert((0, 0), buf);
    interp::run_with_resources(&f, [1, 1, 1], &mut res).unwrap();

    let out = &res.buffers[&(0, 0)];
    let got = u16::from_le_bytes(out[2..4].try_into().unwrap());
    assert_eq!(got, 0x3E00); // 1.5_f16
}

#[test]
fn verify_and_optimize_msaa_image_load_sample() {
    let mut f = empty_cs("msaa_load");
    f.buffers = vec![(0, 0)];
    let c0 = f.new_value(Ty::I32);
    let c1 = f.new_value(Ty::I32);
    let c2 = f.new_value(Ty::I32);
    let xy = f.new_value(Ty::V(Scalar::I32, 2));
    let tex = f.new_value(Ty::V(Scalar::F32, 4));
    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(c2), op: Op::Const(2) }),
        Node::Inst(Inst { result: Some(xy), op: Op::Construct(vec![c1, c0]) }),
        Node::Inst(Inst {
            result: Some(tex),
            op: Op::ImageLoad { image: (0, 1), coord: xy, lod: None, sample: Some(c2), dim: ImageDim::Dim2D },
        }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c0, tex) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    verify::verify(&f).unwrap();
    passes::optimize(&mut f);
    verify::verify(&f).unwrap();
    assert!(f.body.iter().any(|n| matches!(
        n,
        Node::Inst(Inst { op: Op::ImageLoad { sample: Some(_), lod: None, .. }, .. })
    )));
}

#[test]
fn verify_rejects_invalid_i64_f16_and_msaa_forms() {
    // 1. Const on Ty::I64 must fail (must use ConstI64).
    {
        let mut f = empty_cs("bad_const_i64");
        let v = f.new_value(Ty::I64);
        f.body = vec![
            Node::Inst(Inst { result: Some(v), op: Op::Const(0) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
    // 2. ConstI64 on Ty::I32 must fail.
    {
        let mut f = empty_cs("bad_const64_i32");
        let v = f.new_value(Ty::I32);
        f.body = vec![
            Node::Inst(Inst { result: Some(v), op: Op::ConstI64(0) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
    // 3. Bitcast changing byte width (I32 -> I64) must fail.
    {
        let mut f = empty_cs("bad_bitcast");
        let a = f.new_value(Ty::I32);
        let b = f.new_value(Ty::I64);
        f.body = vec![
            Node::Inst(Inst { result: Some(a), op: Op::Const(1) }),
            Node::Inst(Inst { result: Some(b), op: Op::Bitcast(a) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
    // 4. F16ToF32 on non-F16 input must fail.
    {
        let mut f = empty_cs("bad_f16_conv");
        let a = f.new_value(Ty::F32);
        let b = f.new_value(Ty::F32);
        f.body = vec![
            Node::Inst(Inst { result: Some(a), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(b), op: Op::Conv(ConvOp::F16ToF32, a) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
    // 5. FAdd on F16 must fail (arithmetic requires F32).
    {
        let mut f = empty_cs("bad_fadd_f16");
        let a = f.new_value(Ty::F16);
        let b = f.new_value(Ty::F16);
        f.body = vec![
            Node::Inst(Inst { result: Some(a), op: Op::Const(0x3C00) }),
            Node::Inst(Inst { result: Some(b), op: Op::Bin(BinOp::FAdd, a, a) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
    // 6. 64-bit Atomic with I32 result must fail.
    {
        let mut f = empty_cs("bad_atomic_i64_res");
        let off = f.new_value(Ty::I32);
        let val = f.new_value(Ty::I64);
        let res = f.new_value(Ty::I32);
        f.body = vec![
            Node::Inst(Inst { result: Some(off), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(val), op: Op::ConstI64(1) }),
            Node::Inst(Inst {
                result: Some(res),
                op: Op::Atomic(AtomicOp::Add, Space::Buffer { set: 0, binding: 0 }, off, val),
            }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
    // 7. ImageLoad with both lod and sample must fail.
    {
        let mut f = empty_cs("bad_msaa_lod_and_sample");
        let z = f.new_value(Ty::I32);
        let xy = f.new_value(Ty::V(Scalar::I32, 2));
        let out = f.new_value(Ty::V(Scalar::F32, 4));
        f.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(xy), op: Op::Construct(vec![z, z]) }),
            Node::Inst(Inst {
                result: Some(out),
                op: Op::ImageLoad { image: (0, 1), coord: xy, lod: Some(z), sample: Some(z), dim: ImageDim::Dim2D },
            }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
    // 8. ImageLoad with non-I32 sample must fail.
    {
        let mut f = empty_cs("bad_msaa_sample_ty");
        let z = f.new_value(Ty::I32);
        let sf = f.new_value(Ty::F32);
        let xy = f.new_value(Ty::V(Scalar::I32, 2));
        let out = f.new_value(Ty::V(Scalar::F32, 4));
        f.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(sf), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(xy), op: Op::Construct(vec![z, z]) }),
            Node::Inst(Inst {
                result: Some(out),
                op: Op::ImageLoad { image: (0, 1), coord: xy, lod: None, sample: Some(sf), dim: ImageDim::Dim2D },
            }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        assert!(verify::verify(&f).is_err());
    }
}
