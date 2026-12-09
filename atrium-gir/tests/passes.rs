//! Every pass preserves behaviour: the interpreter gives identical buffers
//! before and after each pass, and the verifier passes after each one.

use atrium_gir::interp::{self, Buffers};
use atrium_gir::passes::{combine, cse, dce, fold, mem2reg, uniformity};
use atrium_gir::{verify::verify, Function, Node, Op, Space};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

fn desktop_inputs(shader: &str, nodes: u32) -> (Buffers, u32) {
    let mut r = Rng(7);
    let mut f = |n: usize| -> Vec<u8> { (0..n).flat_map(|_| (1.0 + (r.next() % 2000) as f32 / 8.0).to_le_bytes()).collect() };
    let mut scene = f(4 + 16 * nodes as usize);
    scene[0..4].copy_from_slice(&nodes.to_le_bytes());
    let mut b = Buffers::new();
    if shader.contains("glyph") {
        let mut total = 0u32;
        for i in 0..nodes as usize {
            let count = (i as u32 * 7) % 4;
            let meta = 16 + 64 * i + 48;
            scene[meta..meta + 4].copy_from_slice(&count.to_le_bytes());
            scene[meta + 4..meta + 8].copy_from_slice(&total.to_le_bytes());
            total += count;
        }
        b.insert((0, 1), f(12 * total as usize));
        b.insert((0, 2), vec![0; 48 * total as usize]);
        b.insert((0, 3), vec![0; 4]);
    } else {
        b.insert((0, 1), vec![0; 64 * nodes as usize]);
        b.insert((0, 2), vec![0; 4]);
    }
    b.insert((0, 0), scene);
    (b, (nodes + 63) / 64 + 1)
}

fn tierb_inputs(g: &Function) -> Buffers {
    let fill = |n: u32, k: u32| -> Vec<u8> { (0..n / 4).flat_map(|i| (i % 7 + k).to_le_bytes()).collect() };
    let mut b: Buffers = g.buffers.iter().map(|&(s, bi)| ((s, bi), fill(1024, bi + 1))).collect();
    b.insert(interp::PUSH, fill(64, 3));
    b
}

fn run(g: &Function, b: &Buffers, groups: u32) -> Buffers {
    let mut b = b.clone();
    interp::run(g, [groups, 1, 1], &mut b).expect("interp");
    b
}

fn count(r: &[Node]) -> usize {
    r.iter().map(|n| match n {
        Node::Inst(_) => 1,
        Node::If { then, els, .. } => 1 + count(then) + count(els),
        Node::Loop { body, .. } => 1 + count(body),
    }).sum()
}

fn private_loads(r: &[Node]) -> usize {
    r.iter().map(|n| match n {
        Node::Inst(i) => matches!(i.op, Op::Load(Space::Private(_), _)) as usize,
        Node::If { then, els, .. } => private_loads(then) + private_loads(els),
        Node::Loop { body, .. } => private_loads(body),
    }).sum()
}

fn check(name: &str, mut g: Function, inputs: &Buffers, groups: u32) -> (usize, usize, Function) {
    let before = count(&g.body);
    let want = run(&g, inputs, groups);
    let steps: [(&str, fn(&mut Function)); 5] = [
        ("mem2reg", |f| { mem2reg::mem2reg(f); }),
        ("fold", |f| { fold::fold(f); }),
        ("cse", |f| { cse::cse(f); }),
        ("combine", |f| { combine::combine_loads(f); }),
        ("dce", |f| { dce::dce(f); }),
    ];
    for round in 0..3 {
        for (pass, p) in steps {
            p(&mut g);
            verify(&g).unwrap_or_else(|e| panic!("{name}: verify after {pass} (round {round}): {e:?}\n{g}"));
            let got = run(&g, inputs, groups);
            assert_eq!(got, want, "{name}: {pass} (round {round}) changed the result\n{g}");
        }
    }
    let _ = uniformity::analyse(&g);
    (before, count(&g.body), g)
}

#[test]
fn desktop_passes_preserve_results() {
    for p in ["atrium-core/compute/op_rectangle.comp.spv", "atrium-core/compute/op_path.comp.spv",
              "atrium-core/compute/op_texture.comp.spv", "atrium-text/compute/op_glyph_run.comp.spv"] {
        let Ok(bytes) = std::fs::read(format!("{}/../bundles/{p}", env!("CARGO_MANIFEST_DIR"))) else { continue };
        let g = atrium_gir::build::build(&atrium_spv_frontend::translate(&bytes).unwrap(), 0).unwrap();
        for nodes in [1, 70] {
            let (b, groups) = desktop_inputs(p, nodes);
            let (before, after, g2) = check(p, g.clone(), &b, groups);
            if nodes == 1 {
                eprintln!("{p}: {before} -> {after} nodes, {} private loads left", private_loads(&g2.body));
                if std::env::var("GIR_PRINT").is_ok() { eprintln!("{g2}"); }
                assert_eq!(private_loads(&g2.body), 0, "{p}: locals left after mem2reg");
            }
        }
    }
}

#[test]
fn tierb_passes_preserve_results() {
    let dir = format!("{}/../atrium-vk-icd/examples/shaders", env!("CARGO_MANIFEST_DIR"));
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut paths: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.to_string_lossy().ends_with(".comp.spv")).collect();
    paths.sort();
    for p in paths {
        let n = p.file_name().unwrap().to_string_lossy().to_string();
        let Ok(m) = atrium_spv_frontend::translate(&std::fs::read(&p).unwrap()) else { continue };
        let Ok(g) = atrium_gir::build::build(&m, 0) else { continue };
        let b = tierb_inputs(&g);
        let (before, after, _) = check(&n, g, &b, 1);
        eprintln!("{n}: {before} -> {after}");
    }
}

#[test]
fn uniformity_on_op_rectangle() {
    let Ok(bytes) = std::fs::read(format!("{}/../bundles/atrium-core/compute/op_rectangle.comp.spv", env!("CARGO_MANIFEST_DIR"))) else { return };
    let mut g = atrium_gir::build::build(&atrium_spv_frontend::translate(&bytes).unwrap(), 0).unwrap();
    atrium_gir::passes::optimize(&mut g);
    let u = uniformity::analyse(&g);
    let mut seen = (false, false, false);
    fn walk(r: &[Node], g: &Function, u: &uniformity::Uniformity, seen: &mut (bool, bool, bool)) {
        for n in r {
            match n {
                Node::Inst(i) => match (&i.op, i.result) {
                    // node_count: read-only buffer at a constant offset.
                    (Op::Load(Space::Buffer { binding: 0, .. }, o), Some(v)) if matches!(find_const(g, *o), Some(0)) => {
                        assert!(u.is_uniform(v), "node_count load should be uniform");
                        seen.0 = true;
                    }
                    (Op::Builtin(_), Some(v)) => { assert!(!u.is_uniform(v)); seen.1 = true; }
                    (Op::Atomic(..), Some(v)) => { assert!(!u.is_uniform(v)); seen.2 = true; }
                    _ => {}
                },
                Node::If { cond, then, els, .. } => {
                    assert!(!u.is_uniform(*cond), "id >= node_count is divergent");
                    walk(then, g, u, seen);
                    walk(els, g, u, seen);
                }
                Node::Loop { body, .. } => walk(body, g, u, seen),
            }
        }
    }
    fn find_const(g: &Function, v: atrium_gir::ValueId) -> Option<u32> {
        g.body.iter().find_map(|n| match n {
            Node::Inst(i) if i.result == Some(v) => match i.op { Op::Const(b) => Some(b), _ => None },
            _ => None,
        })
    }
    walk(&g.body, &g, &u, &mut seen);
    assert_eq!(seen, (true, true, true));
}

#[test]
fn unroll_4x_counted_loop_matches_interpreter_for_all_trip_counts() {
    use atrium_gir::passes::unroll::unroll;
    use atrium_gir::{BinOp, Builtin, CmpOp, Inst, Ty};

    for trips in [0u32, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 23, 24, 31, 32, 63, 64, 65, 67] {
        let mut f = Function {
            name: format!("fma_loop_{trips}"),
            stage: atrium_gir::Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            push_bytes: 0,
            buffers: vec![(0, 0), (0, 1)],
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
        let c_trips = f.new_value(Ty::I32);
        let c_scale = f.new_value(Ty::F32);
        let c_bias = f.new_value(Ty::F32);
        let gid = f.new_value(Ty::V(atrium_gir::Scalar::I32, 3));
        let gx = f.new_value(Ty::I32);
        let off = f.new_value(Ty::I32);
        let x0 = f.new_value(Ty::F32);
        let p_i = f.new_value(Ty::I32);
        let p_acc = f.new_value(Ty::F32);
        let cond = f.new_value(Ty::BOOL);
        let mul = f.new_value(Ty::F32);
        let acc_next = f.new_value(Ty::F32);
        let i_next = f.new_value(Ty::I32);
        let res_acc = f.new_value(Ty::F32);

        f.body = vec![
            Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
            Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
            Node::Inst(Inst { result: Some(c_trips), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c0) }),
            const_node(c_scale, 1.0001f32.to_bits()),
            const_node(c_bias, 0.0002f32.to_bits()),
            Node::Inst(Inst { result: Some(gid), op: Op::Builtin(Builtin::GlobalId) }),
            Node::Inst(Inst { result: Some(gx), op: Op::Extract(gid, 0) }),
            Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IMul, gx, c4) }),
            Node::Inst(Inst { result: Some(x0), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, off) }),
            Node::Loop {
                inits: vec![c0, x0],
                params: vec![p_i, p_acc],
                body: vec![
                    Node::Inst(Inst { result: Some(cond), op: Op::Cmp(CmpOp::ULt, p_i, c_trips) }),
                    Node::If {
                        cond,
                        then: vec![
                            Node::Inst(Inst { result: Some(mul), op: Op::Bin(BinOp::FMul, p_acc, c_scale) }),
                            Node::Inst(Inst { result: Some(acc_next), op: Op::Bin(BinOp::FAdd, mul, c_bias) }),
                            Node::Inst(Inst { result: Some(i_next), op: Op::Bin(BinOp::IAdd, p_i, c1) }),
                            Node::Inst(Inst { result: None, op: Op::Continue(vec![i_next, acc_next]) }),
                        ],
                        els: vec![
                            Node::Inst(Inst { result: None, op: Op::Break(vec![p_acc]) }),
                        ],
                        results: vec![],
                    },
                ],
                results: vec![res_acc],
            },
            Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, off, res_acc) }),
        ];

        verify(&f).unwrap();
        let mut bufs = Buffers::new();
        bufs.insert((0, 0), trips.to_le_bytes().to_vec());
        let init_vals: Vec<u8> = (0..64u32).flat_map(|i| (1.0f32 + i as f32 * 0.01).to_le_bytes()).collect();
        bufs.insert((0, 1), init_vals);

        let want = run(&f, &bufs, 1);

        let mut g_unrolled = f.clone();
        assert!(unroll(&mut g_unrolled), "expected 4x unroll on {trips}");
        verify(&g_unrolled).unwrap();
        let got_u = run(&g_unrolled, &bufs, 1);
        assert_eq!(got_u, want, "unroll mismatch for trips={trips}");

        let mut g_opt = f;
        atrium_gir::passes::optimize(&mut g_opt);
        verify(&g_opt).unwrap();
        let got_o = run(&g_opt, &bufs, 1);
        assert_eq!(got_o, want, "optimize mismatch for trips={trips}");
    }

    // Exercise the 4x fallback path (> 6 pure instructions in loop body).
    for trips in [0u32, 1, 3, 4, 5, 7, 9, 12] {
        let mut f = Function {
            name: format!("wide_loop_{trips}"),
            stage: atrium_gir::Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            push_bytes: 0,
            buffers: vec![(0, 0), (0, 1)],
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
        let c_trips = f.new_value(Ty::I32);
        let c_scale = f.new_value(Ty::F32);
        let c_bias = f.new_value(Ty::F32);
        let gid = f.new_value(Ty::V(atrium_gir::Scalar::I32, 3));
        let gx = f.new_value(Ty::I32);
        let off = f.new_value(Ty::I32);
        let x0 = f.new_value(Ty::F32);
        let p_i = f.new_value(Ty::I32);
        let p_acc = f.new_value(Ty::F32);
        let cond = f.new_value(Ty::BOOL);
        let m0 = f.new_value(Ty::F32);
        let a0 = f.new_value(Ty::F32);
        let m1 = f.new_value(Ty::F32);
        let a1 = f.new_value(Ty::F32);
        let m2 = f.new_value(Ty::F32);
        let a2 = f.new_value(Ty::F32);
        let i_next = f.new_value(Ty::I32);
        let res_acc = f.new_value(Ty::F32);

        f.body = vec![
            Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
            Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
            Node::Inst(Inst { result: Some(c_trips), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c0) }),
            const_node(c_scale, 1.0001f32.to_bits()),
            const_node(c_bias, 0.0002f32.to_bits()),
            Node::Inst(Inst { result: Some(gid), op: Op::Builtin(Builtin::GlobalId) }),
            Node::Inst(Inst { result: Some(gx), op: Op::Extract(gid, 0) }),
            Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IMul, gx, c4) }),
            Node::Inst(Inst { result: Some(x0), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, off) }),
            Node::Loop {
                inits: vec![c0, x0],
                params: vec![p_i, p_acc],
                body: vec![
                    Node::Inst(Inst { result: Some(cond), op: Op::Cmp(CmpOp::ULt, p_i, c_trips) }),
                    Node::If {
                        cond,
                        then: vec![
                            Node::Inst(Inst { result: Some(m0), op: Op::Bin(BinOp::FMul, p_acc, c_scale) }),
                            Node::Inst(Inst { result: Some(a0), op: Op::Bin(BinOp::FAdd, m0, c_bias) }),
                            Node::Inst(Inst { result: Some(m1), op: Op::Bin(BinOp::FMul, a0, c_scale) }),
                            Node::Inst(Inst { result: Some(a1), op: Op::Bin(BinOp::FAdd, m1, c_bias) }),
                            Node::Inst(Inst { result: Some(m2), op: Op::Bin(BinOp::FMul, a1, c_scale) }),
                            Node::Inst(Inst { result: Some(a2), op: Op::Bin(BinOp::FAdd, m2, c_bias) }),
                            Node::Inst(Inst { result: Some(i_next), op: Op::Bin(BinOp::IAdd, p_i, c1) }),
                            Node::Inst(Inst { result: None, op: Op::Continue(vec![i_next, a2]) }),
                        ],
                        els: vec![
                            Node::Inst(Inst { result: None, op: Op::Break(vec![p_acc]) }),
                        ],
                        results: vec![],
                    },
                ],
                results: vec![res_acc],
            },
            Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, off, res_acc) }),
        ];

        let mut bufs = Buffers::new();
        bufs.insert((0, 0), trips.to_le_bytes().to_vec());
        let init_vals: Vec<u8> = (0..64u32).flat_map(|i| (1.0f32 + i as f32 * 0.01).to_le_bytes()).collect();
        bufs.insert((0, 1), init_vals);
        let want = run(&f, &bufs, 1);

        let mut g_unrolled = f;
        assert!(unroll(&mut g_unrolled), "expected 4x unroll on {trips}");
        verify(&g_unrolled).unwrap();
        let got_u = run(&g_unrolled, &bufs, 1);
        assert_eq!(got_u, want, "4x fallback unroll mismatch for trips={trips}");
    }
}

fn const_node(v: atrium_gir::ValueId, bits: u32) -> Node {
    Node::Inst(atrium_gir::Inst {
        result: Some(v),
        op: Op::Const(bits),
    })
}
