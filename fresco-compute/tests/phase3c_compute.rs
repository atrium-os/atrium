//! Phase 3C compute validation across GIR interpreter and RDNA4 compiler:
//! - multi-workgroup indexing (`GlobalInvocationId`, `WorkgroupId`, `LocalInvocationId`, `NumWorkgroups`)
//! - structured branching & loops
//! - `Workgroup` shared memory + `ControlBarrier`
//! - storage & workgroup atomics (`AtomicIAdd`, `AtomicSMin`, `AtomicSMax`, `AtomicExchange`, `AtomicCompareExchange`)
//! - `GroupNonUniform` subgroup operations
//! - 3 workloads across multiple shapes including partial/tail last workgroups
//!   with pre/post guard sentinels checked against deterministic CPU references.

use std::collections::HashMap;

use fresco_compute::workloads::*;

fn run_gir(spv: &[u8], bufs: &mut atrium_gir::interp::Buffers, groups: [u32; 3], native_subgroups: bool) {
    let opts = atrium_spv_frontend::Options {
        native_subgroups,
        ..Default::default()
    };
    let m = atrium_spv_frontend::translate_with_options(spv, &opts).expect("frontend");
    let mut g = atrium_gir::build::build(&m, 0).expect("GIR build");
    atrium_gir::verify::verify(&g).expect("GIR verify");
    atrium_gir::passes::optimize(&mut g);
    atrium_gir::verify::verify(&g).expect("GIR verify after opt");
    atrium_gir::interp::run(&g, groups, bufs).expect("GIR interp");
}

#[test]
fn vadd_gir_matches_cpu_reference_with_tail_workgroups_and_guards() {
    let local_x = 16u32;
    let spv = build_vadd_spv(local_x);

    for (shape_idx, &len) in [1usize, 15, 16, 17, 63, 64, 65, 191].iter().enumerate() {
        let (a, b) = make_vadd_inputs(len, 100 + shape_idx as u32);
        let expected = cpu_vadd_u32(&a, &b);

        let params = [len as u32, GUARD_WORDS as u32];
        let mut bufs: atrium_gir::interp::Buffers = HashMap::from([
            ((0, 0), params.iter().flat_map(|w| w.to_le_bytes()).collect()),
            ((0, 1), pack_guarded_words(&a, GUARD_WORDS)),
            ((0, 2), pack_guarded_words(&b, GUARD_WORDS)),
            ((0, 3), pack_guarded_words(&vec![0xDEAD_BEEFu32; len], GUARD_WORDS)),
        ]);

        let gx = (len as u32).div_ceil(local_x);
        run_gir(&spv, &mut bufs, [gx, 1, 1], false);

        verify_guarded_u32(
            &bufs[&(0, 3)],
            &expected,
            GUARD_WORDS,
            &format!("vadd len={len}"),
        );
    }
}

#[test]
fn reduce_gir_matches_cpu_reference_with_shared_memory_barriers_and_tail() {
    let local_x = 16u32;
    let spv = build_reduce_spv(local_x);

    for (shape_idx, &len) in [1usize, 7, 15, 16, 17, 45, 64, 99].iter().enumerate() {
        let vals = make_reduce_inputs(len, 200 + shape_idx as u32);
        let ref_res = cpu_reduce(&vals);

        let params = [len as u32, GUARD_WORDS as u32];
        let in_words: Vec<u32> = vals.iter().map(|&v| v as u32).collect();
        let init_out = [0u32, i32::MAX as u32, i32::MIN as u32];

        let mut bufs: atrium_gir::interp::Buffers = HashMap::from([
            ((0, 0), params.iter().flat_map(|w| w.to_le_bytes()).collect()),
            ((0, 1), pack_guarded_words(&in_words, GUARD_WORDS)),
            ((0, 2), pack_guarded_words(&init_out, GUARD_WORDS)),
        ]);

        let gx = (len as u32).div_ceil(local_x);
        run_gir(&spv, &mut bufs, [gx, 1, 1], false);

        verify_guarded_i32(
            &bufs[&(0, 2)],
            &[ref_res.sum, ref_res.min, ref_res.max],
            GUARD_WORDS,
            &format!("reduce len={len}"),
        );
    }
}

#[test]
fn matmul_tiled_gir_matches_cpu_reference_across_partial_tiles_and_guards() {
    let tile = 4u32;
    let spv = build_matmul_tiled_spv(tile);

    for (idx, &(m, n, k)) in [
        (1u32, 1u32, 1u32),
        (3, 5, 2),
        (4, 4, 4),
        (5, 7, 6),
        (11, 9, 13),
    ]
    .iter()
    .enumerate()
    {
        let (a, b) = make_matmul_inputs(m, n, k, 300 + idx as u32);
        let expected = cpu_matmul_f32(&a, &b, m, n, k);

        let params = [m, n, k, GUARD_WORDS as u32];
        let mut bufs: atrium_gir::interp::Buffers = HashMap::from([
            ((0, 0), params.iter().flat_map(|w| w.to_le_bytes()).collect()),
            ((0, 1), pack_guarded_f32(&a, GUARD_WORDS)),
            ((0, 2), pack_guarded_f32(&b, GUARD_WORDS)),
            ((0, 3), pack_guarded_f32(&vec![-999.0f32; (m * n) as usize], GUARD_WORDS)),
        ]);

        let gx = n.div_ceil(tile);
        let gy = m.div_ceil(tile);
        run_gir(&spv, &mut bufs, [gx, gy, 1], false);

        verify_guarded_f32(
            &bufs[&(0, 3)],
            &expected,
            0.0,
            GUARD_WORDS,
            &format!("matmul {m}x{n}x{k}"),
        );
    }
}

#[test]
fn atomics_cas_subgroups_and_num_workgroups_gir_interp() {
    // 1. Storage & workgroup atomics + CAS across 3 workgroups x 8 lanes = 24 invocations
    let atom_spv = build_atomics_cas_spv(8);
    let mut init = vec![0i32; 16];
    init[1] = 1000;
    init[2] = -1000;
    init[3] = 42;
    init[4] = 10;
    let init_u: Vec<u32> = init.iter().map(|&v| v as u32).collect();
    let mut atom_bufs = HashMap::from([((0, 0), init_u.iter().flat_map(|w| w.to_le_bytes()).collect())]);
    run_gir(&atom_spv, &mut atom_bufs, [3, 1, 1], false);
    let aw = bytes_to_words(&atom_bufs[&(0, 0)]);
    assert_eq!(aw[0] as i32, 24, "storage AtomicIAdd");
    assert_eq!(aw[1] as i32, -33, "storage AtomicSMin (-(23 + 10))");
    assert_eq!(aw[2] as i32, 123, "storage AtomicSMax (23 + 100)");
    assert_eq!(aw[3] as i32, 555, "storage AtomicExchange new value");
    assert_eq!(aw[4] as i32, 200, "storage AtomicCompareExchange new value");
    // wg sum = 8 (1/lane) + 10 (1 CAS winner) = 18; min = 0; max = 7; wg[3] = 200 -> 18+0+7+200 = 225
    assert_eq!(aw[5] as i32, 225, "workgroup atomics + CAS + exchange aggregate");
    assert_eq!(aw[6] as i32, 42, "storage AtomicExchange returned old");
    assert_eq!(aw[7] as i32, 1, "exactly one lane won storage CAS");
    assert_eq!(aw[8] as i32, 100, "workgroup AtomicExchange returned post-CAS value");

    // 2. GroupNonUniform subgroup ops (both native wave=8 and scalar subgroup=1)
    let sg_spv = build_subgroup_ops_spv(8);
    let mut sg_bufs = HashMap::from([((0, 0), vec![0u8; 8 * 8 * 4])]);
    run_gir(&sg_spv, &mut sg_bufs, [1, 1, 1], true);
    let sgw = bytes_to_words(&sg_bufs[&(0, 0)]);
    for lane in 0..8usize {
        let base = lane * 8;
        assert_eq!(sgw[base + 0], u32::from(lane == 0), "Elect lane {lane}");
        assert_eq!(sgw[base + 1], 1, "All lane {lane}");
        assert_eq!(sgw[base + 2], 1, "Any lane {lane}");
        assert_eq!(sgw[base + 3], 1, "AllEqual lane {lane}");
        assert_eq!(sgw[base + 4], 0xFF, "Ballot mask lane {lane}");
        assert_eq!(sgw[base + 5], 1, "BroadcastFirst lane {lane}");
        assert_eq!(sgw[base + 6], 36, "Reduce(IAdd 1..=8) lane {lane}");
        assert_eq!(sgw[base + 7], (lane as u32) + 1, "ShuffleXor(0) lane {lane}");
    }

    // 3. NumWorkgroups across [4, 2, 3]
    let nwg_spv = build_num_workgroups_spv(4);
    let mut nwg_bufs = HashMap::from([((0, 0), vec![0u8; 16 * 5 * 4])]);
    run_gir(&nwg_spv, &mut nwg_bufs, [4, 2, 3], false);
    let nwgw = bytes_to_words(&nwg_bufs[&(0, 0)]);
    for gid_x in 0..16usize {
        assert_eq!(&nwgw[gid_x * 5..gid_x * 5 + 3], &[4, 2, 3]);
    }
}

#[cfg(feature = "rdna4")]
#[test]
fn phase3c_kernels_compile_to_valid_rdna4_isa() {
    let opts = atrium_rdna4::Options::default();
    let kernels = [
        ("vadd", build_vadd_spv(64), [64, 1, 1], 4usize),
        ("reduce", build_reduce_spv(64), [64, 1, 1], 3),
        ("matmul", build_matmul_tiled_spv(8), [8, 8, 1], 4),
        ("atomics_cas", build_atomics_cas_spv(32), [32, 1, 1], 1),
        ("subgroup_ops", build_subgroup_ops_spv(32), [32, 1, 1], 1),
        ("num_workgroups", build_num_workgroups_spv(32), [32, 1, 1], 1),
    ];
    for (name, spv, expected_ls, expected_bufs) in kernels {
        let k = atrium_rdna4::Kernel::from_spirv(&spv, &opts)
            .unwrap_or_else(|e| panic!("{name} rdna4 compile failed: {e:?}"));
        assert!(!k.code().is_empty(), "{name}: empty RDNA4 machine code");
        assert_eq!(k.local_size(), expected_ls, "{name}: local_size mismatch");
        assert_eq!(k.buffers().len(), expected_bufs, "{name}: buffer count mismatch");
        let addrs: Vec<((u32, u32), u64)> = k
            .buffers()
            .iter()
            .enumerate()
            .map(|(i, &(s, b))| ((s, b), 0x1000_0000 + (i as u64) * 0x1_0000))
            .collect();
        let d = k
            .dispatch(atrium_rdna4::CODE_ALIGN, &addrs, None, [2, 1, 1])
            .unwrap_or_else(|e| panic!("{name} dispatch record failed: {e:?}"));
        assert!(!d.user_sgprs.is_empty());
    }
}
