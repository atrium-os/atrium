//! GIR verify, fold/opt, and interpreter oracle tests for 8/16-bit integers,
//! Op::Bitcast vector repacking, Op::IntDot, and Vertex SSBO stores/atomics.

use atrium_gir::*;
use std::collections::HashMap;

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

fn c32(f: &mut Function, r: &mut Region, bits: u32) -> ValueId {
    let v = f.new_value(Ty::I32);
    r.push(Node::Inst(Inst { result: Some(v), op: Op::Const(bits) }));
    v
}

#[test]
fn gir_i8_i16_verify_fold_and_interp_oracle() {
    let mut f = empty_cs("i8_i16_ops");
    let mut r = vec![];
    let c0 = c32(&mut f, &mut r, 0);
    let c1 = c32(&mut f, &mut r, 1);
    let c2 = c32(&mut f, &mut r, 2);
    let c4 = c32(&mut f, &mut r, 4);
    let c6 = c32(&mut f, &mut r, 6);
    let c8 = c32(&mut f, &mut r, 8);
    let c12 = c32(&mut f, &mut r, 12);
    let c16 = c32(&mut f, &mut r, 16);

    // Tightly packed i8 loads (offset 0, 1) and i16 load (offset 2).
    let a8 = f.new_value(Ty::I8);
    let b8 = f.new_value(Ty::I8);
    let a16 = f.new_value(Ty::I16);
    r.push(Node::Inst(Inst { result: Some(a8), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c0) }));
    r.push(Node::Inst(Inst { result: Some(b8), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c1) }));
    r.push(Node::Inst(Inst { result: Some(a16), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c2) }));

    // 8-bit wrapping add (200 + 100 = 44 mod 256) and signed compare (-56 < -100? no -> false).
    let sum8 = f.new_value(Ty::I8);
    r.push(Node::Inst(Inst { result: Some(sum8), op: Op::Bin(BinOp::IAdd, a8, b8) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c4, sum8) }));

    // Signed arithmetic shift right on 8-bit value 0xf0 (-16 >> 2 = -4 -> 0xfc).
    let sh2_8 = f.new_value(Ty::I8);
    r.push(Node::Inst(Inst { result: Some(sh2_8), op: Op::Const(2) }));
    let ashr8 = f.new_value(Ty::I8);
    r.push(Node::Inst(Inst { result: Some(ashr8), op: Op::Bin(BinOp::AShr, b8, sh2_8) }));
    let sext_ashr = f.new_value(Ty::I32);
    r.push(Node::Inst(Inst { result: Some(sext_ashr), op: Op::Conv(ConvOp::SExt, ashr8) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c8, sext_ashr) }));

    // Bitcast v4u8 -> u32 and u32 -> v2i16, then store v2i16 at offset 12 (2-byte stride).
    let v4 = f.new_value(Ty::V(Scalar::I8, 4));
    r.push(Node::Inst(Inst { result: Some(v4), op: Op::Construct(vec![a8, b8, sum8, ashr8]) }));
    let pk = f.new_value(Ty::I32);
    r.push(Node::Inst(Inst { result: Some(pk), op: Op::Bitcast(v4) }));
    let v2 = f.new_value(Ty::V(Scalar::I16, 2));
    r.push(Node::Inst(Inst { result: Some(v2), op: Op::Bitcast(pk) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c12, v2) }));

    // Signed division on i16: (-300i16) / 7i16 = -42 (0xffd6).
    let seven16 = f.new_value(Ty::I16);
    r.push(Node::Inst(Inst { result: Some(seven16), op: Op::Const(7) }));
    let sdiv16 = f.new_value(Ty::I16);
    r.push(Node::Inst(Inst { result: Some(sdiv16), op: Op::Bin(BinOp::SDiv, a16, seven16) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c6, sdiv16) }));

    // Signed vs unsigned cmp on i8: 200u8 as i8 is -56, vs 100: -56 < 100 (SLt=true), 200 > 100 (ULt=false).
    let slt8 = f.new_value(Ty::BOOL);
    let ult8 = f.new_value(Ty::BOOL);
    r.push(Node::Inst(Inst { result: Some(slt8), op: Op::Cmp(CmpOp::SLt, a8, b8) }));
    r.push(Node::Inst(Inst { result: Some(ult8), op: Op::Cmp(CmpOp::ULt, a8, b8) }));
    let slt_i = f.new_value(Ty::I32);
    let ult_i = f.new_value(Ty::I32);
    r.push(Node::Inst(Inst { result: Some(slt_i), op: Op::Conv(ConvOp::BoolToI, slt8) }));
    r.push(Node::Inst(Inst { result: Some(ult_i), op: Op::Conv(ConvOp::BoolToI, ult8) }));
    let packed_cmp = f.new_value(Ty::I32);
    let c1_32 = c32(&mut f, &mut r, 1);
    let ult_sh = f.new_value(Ty::I32);
    r.push(Node::Inst(Inst { result: Some(ult_sh), op: Op::Bin(BinOp::Shl, ult_i, c1_32) }));
    r.push(Node::Inst(Inst { result: Some(packed_cmp), op: Op::Bin(BinOp::Or, slt_i, ult_sh) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c16, packed_cmp) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Return }));
    f.body = r;

    verify::verify(&f).expect("verify pre-opt");
    let mut mem = vec![0u8; 32];
    mem[0] = 200u8; // -56i8 / 200u8
    mem[1] = 100u8; // 100i8 / 100u8
    mem[2..4].copy_from_slice(&(-300i16).to_le_bytes());

    let mut bufs_unopt: interp::Buffers = HashMap::from([((0, 0), mem.clone())]);
    interp::run(&f, [1, 1, 1], &mut bufs_unopt).expect("interp unopt");

    passes::optimize(&mut f);
    verify::verify(&f).expect("verify post-opt");
    let mut bufs_opt: interp::Buffers = HashMap::from([((0, 0), mem)]);
    interp::run(&f, [1, 1, 1], &mut bufs_opt).expect("interp opt");
    assert_eq!(bufs_unopt[&(0, 0)], bufs_opt[&(0, 0)], "optimizer changed behavior");

    let out = &bufs_opt[&(0, 0)];
    assert_eq!(out[4], 44u8); // (200 + 100) & 0xff = 44
    assert_eq!(i16::from_le_bytes(out[6..8].try_into().unwrap()), -42i16);
    assert_eq!(i32::from_le_bytes(out[8..12].try_into().unwrap()), 25i32); // 100 >> 2 = 25
    assert_eq!(&out[12..16], &[200u8, 100u8, 44u8, 25u8]);
    assert_eq!(u32::from_le_bytes(out[16..20].try_into().unwrap()), 1u32); // slt(-56 < 100)=1, ult(200 < 100)=0
}

fn ref_int_dot(kind: IntDotKind, a: &[i128], b: &[i128], acc: Option<i128>, out_bits: usize) -> u64 {
    let dot: i128 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let res = match acc {
        None => dot,
        Some(acc_v) => {
            let total = dot + acc_v;
            if kind == IntDotKind::Unsigned {
                let max_u: i128 = match out_bits {
                    8 => u8::MAX as i128,
                    16 => u16::MAX as i128,
                    32 => u32::MAX as i128,
                    64 => u64::MAX as i128,
                    _ => unreachable!(),
                };
                total.clamp(0, max_u)
            } else {
                let (min_i, max_i): (i128, i128) = match out_bits {
                    8 => (i8::MIN as i128, i8::MAX as i128),
                    16 => (i16::MIN as i128, i16::MAX as i128),
                    32 => (i32::MIN as i128, i32::MAX as i128),
                    64 => (i64::MIN as i128, i64::MAX as i128),
                    _ => unreachable!(),
                };
                total.clamp(min_i, max_i)
            }
        }
    };
    match out_bits {
        8 => (res as u8) as u64,
        16 => (res as u16) as u64,
        32 => (res as u32) as u64,
        64 => res as u64,
        _ => unreachable!(),
    }
}

#[test]
fn gir_int_dot_oracle_signed_unsigned_and_saturation() {
    let packed_a: u32 = u32::from_le_bytes([(-128i8) as u8, 127, (-1i8) as u8, 42]);
    let packed_b: u32 = u32::from_le_bytes([255u8, 250u8, (-3i8) as u8, 10]);

    for (kind, acc_opt, out_ty) in [
        (IntDotKind::Signed, None, Ty::I32),
        (IntDotKind::Unsigned, None, Ty::I32),
        (IntDotKind::SignedUnsigned, None, Ty::I32),
        (IntDotKind::Signed, Some(i32::MAX as i64 - 5), Ty::I32),
        (IntDotKind::Signed, Some(i32::MIN as i64 + 5), Ty::I32),
        (IntDotKind::Unsigned, Some(u32::MAX as i64 - 5), Ty::I32),
        (IntDotKind::SignedUnsigned, Some(i32::MIN as i64 + 1), Ty::I32),
        (IntDotKind::Signed, Some(100), Ty::I8),
        (IntDotKind::Unsigned, Some(200), Ty::I16),
        (IntDotKind::SignedUnsigned, Some(i64::MIN + 10), Ty::I64),
        (IntDotKind::Unsigned, Some(u64::MAX as i64), Ty::I64),
    ] {
        let mut f = empty_cs("dot_packed");
        let mut r = vec![];
        let c0 = c32(&mut f, &mut r, 0);
        let c4 = c32(&mut f, &mut r, 4);
        let c8 = c32(&mut f, &mut r, 8);
        let va = f.new_value(Ty::I32);
        let vb = f.new_value(Ty::I32);
        r.push(Node::Inst(Inst { result: Some(va), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c0) }));
        r.push(Node::Inst(Inst { result: Some(vb), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c4) }));
        let acc_val = acc_opt.map(|k| {
            let v = f.new_value(out_ty);
            let op = if out_ty == Ty::I64 { Op::ConstI64(k as u64) } else { Op::Const(k as u32) };
            r.push(Node::Inst(Inst { result: Some(v), op }));
            v
        });
        let res = f.new_value(out_ty);
        r.push(Node::Inst(Inst {
            result: Some(res),
            op: Op::IntDot { kind, a: va, b: vb, acc: acc_val, packed: true },
        }));
        r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c8, res) }));
        r.push(Node::Inst(Inst { result: None, op: Op::Return }));
        f.body = r;
        verify::verify(&f).expect("verify dot");

        let mut mem = vec![0u8; 16];
        mem[0..4].copy_from_slice(&packed_a.to_le_bytes());
        mem[4..8].copy_from_slice(&packed_b.to_le_bytes());
        let mut bufs: interp::Buffers = HashMap::from([((0, 0), mem)]);
        interp::run(&f, [1, 1, 1], &mut bufs).expect("interp dot");

        let a_lanes: Vec<i128> = packed_a
            .to_le_bytes()
            .into_iter()
            .map(|b| if kind != IntDotKind::Unsigned { (b as i8) as i128 } else { b as i128 })
            .collect();
        let b_lanes: Vec<i128> = packed_b
            .to_le_bytes()
            .into_iter()
            .map(|b| if kind == IntDotKind::Signed { (b as i8) as i128 } else { b as i128 })
            .collect();
        let out_bits = out_ty.scalar().bytes() as usize * 8;
        let acc_ref = acc_opt.map(|k| match (out_bits, kind == IntDotKind::Unsigned) {
            (8, true) => (k as u8) as i128,
            (8, false) => (k as i8) as i128,
            (16, true) => (k as u16) as i128,
            (16, false) => (k as i16) as i128,
            (32, true) => (k as u32) as i128,
            (32, false) => (k as i32) as i128,
            (64, true) => (k as u64) as i128,
            (64, false) => k as i128,
            _ => unreachable!(),
        });
        let expected = ref_int_dot(kind, &a_lanes, &b_lanes, acc_ref, out_bits);
        let actual = match out_bits {
            8 => bufs[&(0, 0)][8] as u64,
            16 => u16::from_le_bytes(bufs[&(0, 0)][8..10].try_into().unwrap()) as u64,
            32 => u32::from_le_bytes(bufs[&(0, 0)][8..12].try_into().unwrap()) as u64,
            64 => u64::from_le_bytes(bufs[&(0, 0)][8..16].try_into().unwrap()),
            _ => unreachable!(),
        };
        assert_eq!(actual, expected, "mismatch for ({kind:?}, {acc_opt:?}, {out_ty})");
    }
}

#[test]
fn gir_verify_rejects_invalid_int_dot_and_allows_vertex_atomics() {
    // Reject non-32-bit packed input.
    let mut bad = empty_cs("bad_dot");
    let a = bad.new_value(Ty::I16);
    let b = bad.new_value(Ty::I16);
    let res = bad.new_value(Ty::I32);
    bad.body = vec![
        Node::Inst(Inst { result: Some(a), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(b), op: Op::Const(2) }),
        Node::Inst(Inst {
            result: Some(res),
            op: Op::IntDot { kind: IntDotKind::Signed, a, b, acc: None, packed: true },
        }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    assert!(verify::verify(&bad).is_err());

    // Vertex shader with SSBO Atomic Add + Store verifies cleanly.
    let mut vs = Function {
        name: "vs_atomic".into(),
        stage: Stage::Vertex,
        inputs: vec![],
        outputs: vec![Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) }],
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
    let mut r = vec![];
    let c0 = c32(&mut vs, &mut r, 0);
    let c1 = c32(&mut vs, &mut r, 1);
    let c4 = c32(&mut vs, &mut r, 4);
    let old = vs.new_value(Ty::I32);
    r.push(Node::Inst(Inst {
        result: Some(old),
        op: Op::Atomic(AtomicOp::Add, Space::Buffer { set: 0, binding: 0 }, c0, c1),
    }));
    r.push(Node::Inst(Inst {
        result: None,
        op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c4, old),
    }));
    let f0 = vs.new_value(Ty::F32);
    let f1 = vs.new_value(Ty::F32);
    r.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }));
    r.push(Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }));
    let pos = vs.new_value(Ty::V(Scalar::F32, 4));
    r.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![f0, f0, f0, f1]) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos]) }));
    r.push(Node::Inst(Inst { result: None, op: Op::Return }));
    vs.body = r;
    verify::verify(&vs).expect("VS with SSBO atomic + store must verify");
}
