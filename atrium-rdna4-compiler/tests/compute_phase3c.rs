//! Phase 3C compiler checks: `NumWorkgroups` ABI/isel and 32-bit
//! global + LDS atomic compare-exchange lowering & ISA round-trip.

use atrium_gir::*;
use atrium_rdna4_compiler::{compile, listing};

fn compile_and_check(f: &Function) -> (atrium_rdna4_compiler::Binary, String) {
    let mut opt = f.clone();
    atrium_gir::passes::optimize(&mut opt);
    let bin = compile(&opt).expect("compile");
    let asm = listing(&bin.code);
    assert!(!asm.contains('<'), "undecodable words in listing:\n{asm}");
    (bin, asm)
}

#[test]
fn num_workgroups_reserves_three_user_sgprs_after_buffers_and_push() {
    let mut f = Function {
        name: "nwg".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [64, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 0), (0, 1)],
        push_bytes: 16,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let z = f.new_value(Ty::I32);
    let nwg = f.new_value(Ty::V(Scalar::I32, 3));
    let nx = f.new_value(Ty::I32);
    let ny = f.new_value(Ty::I32);
    let nz = f.new_value(Ty::I32);
    let sum = f.new_value(Ty::I32);
    let sum2 = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(nwg), op: Op::Builtin(Builtin::NumWorkgroups) }),
        Node::Inst(Inst { result: Some(nx), op: Op::Extract(nwg, 0) }),
        Node::Inst(Inst { result: Some(ny), op: Op::Extract(nwg, 1) }),
        Node::Inst(Inst { result: Some(nz), op: Op::Extract(nwg, 2) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::IAdd, nx, ny) }),
        Node::Inst(Inst { result: Some(sum2), op: Op::Bin(BinOp::IAdd, sum, nz) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, sum2) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let (bin, asm) = compile_and_check(&f);
    assert!(bin.abi.num_workgroups);
    // 2 buffers (4 SGPRs) + push (2 SGPRs) + NumWorkgroups (3 SGPRs) = 9 user SGPRs.
    assert_eq!(bin.abi.push_sgpr(), Some(4));
    assert_eq!(bin.abi.num_workgroups_sgpr(), Some(6));
    assert_eq!(bin.abi.user_sgprs(), 9);
    assert!(bin.sgprs >= 9);
    assert!(asm.contains("V_MOV_B32") || asm.contains("GLOBAL_STORE_B32"), "{asm}");
}

#[test]
fn atomic_compare_exchange_global_and_lds_encode_and_decode() {
    let mut f = Function {
        name: "cas".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [32, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 16,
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
    let four = f.new_value(Ty::I32);
    let exp = f.new_value(Ty::I32);
    let des = f.new_value(Ty::I32);
    let lds_old = f.new_value(Ty::I32);
    let _lds_unused = f.new_value(Ty::I32);
    let gbl_old = f.new_value(Ty::I32);
    let _gbl_unused = f.new_value(Ty::I32);
    let comb = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(four), op: Op::Const(4) }),
        Node::Inst(Inst { result: Some(exp), op: Op::Const(10) }),
        Node::Inst(Inst { result: Some(des), op: Op::Const(99) }),
        Node::Inst(Inst { result: Some(lds_old), op: Op::AtomicCompareExchange(Space::Workgroup, z, exp, des) }),
        Node::Inst(Inst { result: Some(_lds_unused), op: Op::AtomicCompareExchange(Space::Workgroup, four, exp, des) }),
        Node::Inst(Inst { result: Some(gbl_old), op: Op::AtomicCompareExchange(Space::Buffer { set: 0, binding: 0 }, z, exp, des) }),
        Node::Inst(Inst { result: Some(_gbl_unused), op: Op::AtomicCompareExchange(Space::Buffer { set: 0, binding: 0 }, four, exp, des) }),
        Node::Inst(Inst { result: Some(comb), op: Op::Bin(BinOp::IAdd, lds_old, gbl_old) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, comb) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let (bin, asm) = compile_and_check(&f);
    assert!(!bin.abi.num_workgroups);
    assert_eq!(bin.abi.num_workgroups_sgpr(), None);
    assert!(asm.contains("DS_CMPSTORE_RTN_B32"), "expected DS_CMPSTORE_RTN_B32:\n{asm}");
    assert!(asm.contains("DS_CMPSTORE_B32"), "expected DS_CMPSTORE_B32:\n{asm}");
    assert!(asm.contains("GLOBAL_ATOMIC_CMPSWAP_B32"), "expected GLOBAL_ATOMIC_CMPSWAP_B32:\n{asm}");
}

#[test]
fn descriptor_table_abi_supports_ten_buffers() {
    let buffers: Vec<(u32, u32)> = (0..10).map(|b| (0, b)).collect();
    let mut f = Function {
        name: "ten_bufs".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [64, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers,
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let z = f.new_value(Ty::I32);
    let mut nodes = vec![Node::Inst(Inst { result: Some(z), op: Op::Const(0) })];
    let mut acc = None;
    for b in 0..9u32 {
        let v = f.new_value(Ty::I32);
        nodes.push(Node::Inst(Inst {
            result: Some(v),
            op: Op::Load(Space::Buffer { set: 0, binding: b }, z),
        }));
        acc = Some(match acc {
            None => v,
            Some(prev) => {
                let s = f.new_value(Ty::I32);
                nodes.push(Node::Inst(Inst {
                    result: Some(s),
                    op: Op::Bin(BinOp::IAdd, prev, v),
                }));
                s
            }
        });
    }
    let out_val = acc.unwrap();
    nodes.push(Node::Inst(Inst {
        result: None,
        op: Op::Store(Space::Buffer { set: 0, binding: 9 }, z, out_val),
    }));
    nodes.push(Node::Inst(Inst { result: None, op: Op::Return }));
    f.body = nodes;

    let (bin, asm) = compile_and_check(&f);
    assert!(bin.abi.descriptor_table, "expected descriptor_table for 10 buffers");
    assert_eq!(bin.abi.user_sgprs(), 2);
    assert_eq!(bin.abi.desc_table_sgpr(), Some(0));
    assert!(asm.contains("S_LOAD_B64"), "expected S_LOAD_B64 from descriptor table:\n{asm}");
    assert!(asm.contains("S_WAIT_KMCNT"), "expected S_WAIT_KMCNT before global access:\n{asm}");
    assert!(asm.contains("GLOBAL_STORE_B32"), "expected GLOBAL_STORE_B32:\n{asm}");
}

#[test]
fn wave25_streaming_triad_uses_th_nt_shift_and_unit_global_id() {
    use atrium_rdna4_compiler::{compile_with, Options};
    use atrium_rdna4_isa::decode;

    fn field(d: &atrium_rdna4_isa::Decoded, key: &str) -> u64 {
        d.fields
            .iter()
            .find(|(k, _)| *k == key)
            .unwrap_or_else(|| panic!("missing field {key} in {:?}", d.fields))
            .1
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

    let mut f = Function {
        name: "w6_triad".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [64, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 0), (0, 1), (0, 2)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let gid = f.new_value(Ty::V(Scalar::I32, 3));
    let gx = f.new_value(Ty::I32);
    let gy = f.new_value(Ty::I32);
    let c_stride = f.new_value(Ty::I32);
    let c4 = f.new_value(Ty::I32);
    let c2f = f.new_value(Ty::F32);
    let row_off = f.new_value(Ty::I32);
    let idx = f.new_value(Ty::I32);
    let byte_off = f.new_value(Ty::I32);
    let a = f.new_value(Ty::F32);
    let b = f.new_value(Ty::F32);
    let scaled = f.new_value(Ty::F32);
    let sum = f.new_value(Ty::F32);
    f.body = vec![
        Node::Inst(Inst { result: Some(gid), op: Op::Builtin(Builtin::GlobalId) }),
        Node::Inst(Inst { result: Some(gx), op: Op::Extract(gid, 0) }),
        Node::Inst(Inst { result: Some(gy), op: Op::Extract(gid, 1) }),
        Node::Inst(Inst { result: Some(c_stride), op: Op::Const(262_144) }),
        Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
        Node::Inst(Inst { result: Some(c2f), op: Op::Const(2.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(row_off), op: Op::Bin(BinOp::IMul, gy, c_stride) }),
        Node::Inst(Inst { result: Some(idx), op: Op::Bin(BinOp::IAdd, row_off, gx) }),
        Node::Inst(Inst { result: Some(byte_off), op: Op::Bin(BinOp::IMul, idx, c4) }),
        Node::Inst(Inst { result: Some(a), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, byte_off) }),
        Node::Inst(Inst { result: Some(b), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, byte_off) }),
        Node::Inst(Inst { result: Some(scaled), op: Op::Bin(BinOp::FMul, a, c2f) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::FAdd, scaled, b) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 2 }, byte_off, sum) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut opt = f.clone();
    atrium_gir::passes::optimize(&mut opt);
    let bin_base = compile_with(
        &opt,
        &Options {
            stream_nt_opt: false,
            ..Options::default()
        },
    )
    .expect("base triad");
    let bin_nt = compile_with(
        &opt,
        &Options {
            stream_nt_opt: true,
            ..Options::default()
        },
    )
    .expect("stream_nt triad");

    assert!(bin_base.wave64_safe);
    assert!(bin_nt.wave64_safe);
    assert!(bin_nt.code.len() <= bin_base.code.len());

    let asm_nt = listing(&bin_nt.code);
    assert!(!asm_nt.contains('<'), "undecodable words:\n{asm_nt}");
    assert!(asm_nt.contains("V_LSHLREV_B32"), "expected pow2 shift:\n{asm_nt}");
    assert!(!asm_nt.contains("V_MUL_LO_U32"), "unexpected V_MUL_LO_U32:\n{asm_nt}");

    let dec_nt = decode_all(&bin_nt.code);
    let mut saw_global_nt = 0usize;
    for d in &dec_nt {
        if matches!(d.inst, "GLOBAL_LOAD_B32" | "GLOBAL_STORE_B32") {
            assert_eq!(field(d, "TH"), 1, "expected TH=1 (TH_NT) on {}:\n{asm_nt}", d.inst);
            saw_global_nt += 1;
        }
    }
    assert_eq!(saw_global_nt, 3);

    for d in &decode_all(&bin_base.code) {
        if matches!(d.inst, "GLOBAL_LOAD_B32" | "GLOBAL_STORE_B32") {
            assert_eq!(field(d, "TH"), 0, "expected TH=0 when stream_nt_opt=false on {}", d.inst);
        }
    }
}
