use atrium_rdna4::{Blob, Error, Kernel, Options};

fn spv(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/../atrium-rdna4-oracle/shaders/{name}.comp.spv", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn compiles_and_records_a_dispatch() {
    let k = Kernel::from_spirv(&spv("raster_math"), &Options::default()).expect("compile");
    assert_eq!(k.buffers(), &[(0, 0), (0, 1)]);
    assert_eq!(k.local_size(), [64, 1, 1]);
    assert!(!k.uses_push_constants());
    assert_eq!(k.code().len() % 4, 0);
    let d = k.dispatch(0x1_0000, &[((0, 1), 0x2_0000_0000), ((0, 0), 0x3_0000_0000)], None, [4, 1, 1]).unwrap();
    // Buffers in ABI order: (0,0) first.
    assert_eq!(d.user_sgprs, vec![0, 3, 0, 2]);
    let mut ib = Blob::compute();
    k.record(&mut ib, 0x1_0000, &[((0, 0), 0x1000), ((0, 1), 0x2000)], None, [1, 1, 1]).unwrap();
    assert!(!ib.bytes().is_empty());
}

#[test]
fn reports_missing_bindings_and_bad_alignment() {
    let k = Kernel::from_spirv(&spv("raster_math"), &Options::default()).unwrap();
    assert!(matches!(k.dispatch(0x1_0000, &[((0, 0), 0x1000)], None, [1, 1, 1]), Err(Error::Binding(_))));
    assert!(matches!(k.dispatch(0x1_0010, &[((0, 0), 0x1000), ((0, 1), 0x2000)], None, [1, 1, 1]), Err(Error::Binding(_))));
}

/// Minimal compute SPIR-V module that reads `gl_NumWorkGroups` and writes
/// `(x, y, z)` to `ssbo[0..3]`.
fn num_workgroups_spv() -> Vec<u8> {
    let mut words = vec![0x0723_0203u32, 0x0001_0000, 0, 26, 0];
    let emit = |w: &mut Vec<u32>, op: u16, ops: &[u32]| {
        w.push(((ops.len() as u32 + 1) << 16) | op as u32);
        w.extend_from_slice(ops);
    };
    const VOID: u32 = 1;
    const FN_VOID: u32 = 2;
    const U32: u32 = 3;
    const V3U32: u32 = 4;
    const RT_U32: u32 = 5;
    const SSBO_STRUCT: u32 = 6;
    const PTR_SSBO: u32 = 7;
    const PTR_U32_SSBO: u32 = 8;
    const PTR_IN_V3: u32 = 9;
    const SSBO_VAR: u32 = 10;
    const NWG_VAR: u32 = 11;
    const C0: u32 = 12;
    const C1: u32 = 13;
    const C2: u32 = 14;
    const MAIN_FN: u32 = 15;
    const ENTRY_BLK: u32 = 16;
    const NWG_VAL: u32 = 17;
    const NX: u32 = 18;
    const NY: u32 = 19;
    const NZ: u32 = 20;
    const P0: u32 = 21;
    const P1: u32 = 22;
    const P2: u32 = 23;

    emit(&mut words, 17, &[1]); // OpCapability Shader
    emit(&mut words, 14, &[0, 1]); // OpMemoryModel Logical GLSL450
    // OpEntryPoint GLCompute %main "main" %nwg %ssbo
    emit(&mut words, 15, &[5, MAIN_FN, u32::from_le_bytes(*b"main"), 0, NWG_VAR, SSBO_VAR]);
    emit(&mut words, 16, &[MAIN_FN, 17, 1, 1, 1]); // OpExecutionMode LocalSize 1 1 1
    emit(&mut words, 71, &[RT_U32, 6, 4]); // ArrayStride 4
    emit(&mut words, 71, &[SSBO_STRUCT, 2]); // Block
    emit(&mut words, 72, &[SSBO_STRUCT, 0, 35, 0]); // MemberDecorate Offset 0
    emit(&mut words, 71, &[SSBO_VAR, 34, 0]); // DescriptorSet 0
    emit(&mut words, 71, &[SSBO_VAR, 33, 0]); // Binding 0
    emit(&mut words, 71, &[NWG_VAR, 11, 24]); // BuiltIn NumWorkgroups

    emit(&mut words, 19, &[VOID]);
    emit(&mut words, 33, &[FN_VOID, VOID]);
    emit(&mut words, 21, &[U32, 32, 0]);
    emit(&mut words, 23, &[V3U32, U32, 3]);
    emit(&mut words, 29, &[RT_U32, U32]);
    emit(&mut words, 30, &[SSBO_STRUCT, RT_U32]);
    emit(&mut words, 32, &[PTR_SSBO, 12, SSBO_STRUCT]);
    emit(&mut words, 32, &[PTR_U32_SSBO, 12, U32]);
    emit(&mut words, 32, &[PTR_IN_V3, 1, V3U32]);
    emit(&mut words, 43, &[U32, C0, 0]);
    emit(&mut words, 43, &[U32, C1, 1]);
    emit(&mut words, 43, &[U32, C2, 2]);
    emit(&mut words, 59, &[PTR_SSBO, SSBO_VAR, 12]);
    emit(&mut words, 59, &[PTR_IN_V3, NWG_VAR, 1]);

    emit(&mut words, 54, &[VOID, MAIN_FN, 0, FN_VOID]);
    emit(&mut words, 248, &[ENTRY_BLK]);
    emit(&mut words, 61, &[V3U32, NWG_VAL, NWG_VAR]);
    emit(&mut words, 81, &[U32, NX, NWG_VAL, 0]);
    emit(&mut words, 81, &[U32, NY, NWG_VAL, 1]);
    emit(&mut words, 81, &[U32, NZ, NWG_VAL, 2]);
    emit(&mut words, 65, &[PTR_U32_SSBO, P0, SSBO_VAR, C0, C0]);
    emit(&mut words, 65, &[PTR_U32_SSBO, P1, SSBO_VAR, C0, C1]);
    emit(&mut words, 65, &[PTR_U32_SSBO, P2, SSBO_VAR, C0, C2]);
    emit(&mut words, 62, &[P0, NX]);
    emit(&mut words, 62, &[P1, NY]);
    emit(&mut words, 62, &[P2, NZ]);
    emit(&mut words, 253, &[]);
    emit(&mut words, 56, &[]);

    words.into_iter().flat_map(u32::to_le_bytes).collect()
}

#[test]
fn wires_num_workgroups_into_user_sgprs() {
    let k = Kernel::from_spirv(&num_workgroups_spv(), &Options::default()).expect("compile");
    assert!(k.uses_num_workgroups(), "ABI must record NumWorkgroups");
    assert_eq!(k.num_workgroups_sgpr(), Some(2), "s[0:1] is SSBO VA, s[2:4] is NumWorkgroups");
    let d = k.dispatch(0x1_0000, &[((0, 0), 0x4_0000_0000)], None, [7, 5, 3]).unwrap();
    assert_eq!(d.user_sgprs, vec![0, 4, 7, 5, 3]);
}
