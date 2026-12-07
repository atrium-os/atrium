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
