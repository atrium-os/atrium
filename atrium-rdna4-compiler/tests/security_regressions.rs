use atrium_gir::*;
use atrium_rdna4_compiler::{
    compile, compile_rt_uber_kernel, compile_rt_uber_kernel_with_bounds, emit,
    link_rt_uber_gir_with_bounds, listing, mir, regalloc, vertex_fetch, Error, Options,
    RtHitGroup, RtPipelineDesc, RtSbtConfig,
};

fn empty_fn(name: &str, stage: Stage) -> Function {
    Function {
        name: name.into(),
        stage,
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
    }
}

#[test]
fn huge_private_offset_rejected_instead_of_oom() {
    let mut f = empty_fn("huge_priv", Stage::Compute);
    f.privates = vec![4];
    let off = f.new_value(Ty::I32);
    let val = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(off), op: Op::Const(0xffff_fffc) }));
    f.body.push(Node::Inst(Inst { result: Some(val), op: Op::Const(1) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), off, val) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let err = compile(&f).expect_err("huge private offset must be rejected");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn total_entry_state_vgpr_cap_rejected() {
    let mut f = empty_fn("many_privs", Stage::Compute);
    f.privates = vec![32768; 3]; // 3 * 8192 = 24576 dwords > 16384 cap
    let off = f.new_value(Ty::I32);
    let val = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(off), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(val), op: Op::Const(1) }));
    for i in 0..3u32 {
        f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Private(i), off, val) }));
    }
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let err = compile(&f).expect_err("total entry state > 16384 dwords must be rejected");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn oob_constant_private_load_after_dynamic_write_returns_err() {
    // Dynamic store forces preallocation of 16 dwords (64 bytes); Builtin::NumSubgroups
    // evaluates to 2048 / 32 = 64 at isel time, so loading Private(0) at byte 64 (dword 16)
    // is OOB for the 16-dword slot and must return Err instead of aliasing slot 0.
    let mut f = empty_fn("oob_priv_load", Stage::Compute);
    f.local_size = [2048, 1, 1];
    f.privates = vec![64];
    f.buffers = vec![(0, 0)];
    let z = f.new_value(Ty::I32);
    let dyn_off = f.new_value(Ty::I32);
    let big_off = f.new_value(Ty::I32);
    let v = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(dyn_off), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), dyn_off, z) }));
    f.body.push(Node::Inst(Inst { result: Some(big_off), op: Op::Builtin(Builtin::NumSubgroups) }));
    f.body.push(Node::Inst(Inst { result: Some(v), op: Op::Load(Space::Private(0), big_off) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, v) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let err = compile(&f).expect_err("OOB constant private load must return Err");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn recursive_execute_callable_is_rejected() {
    let mut rg = empty_fn("rg", Stage::RayGeneration);
    let z = rg.new_value(Ty::I32);
    rg.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::ExecuteCallable { sbt_index: z, callable_data: 0 } }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let mut cal = empty_fn("cal", Stage::Callable);
    let cz = cal.new_value(Ty::I32);
    cal.body.push(Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }));
    cal.body.push(Node::Inst(Inst { result: None, op: Op::ExecuteCallable { sbt_index: cz, callable_data: 0 } }));
    cal.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[],
        hit_groups: &[],
        callables: &[&cal],
        sbt: RtSbtConfig::default(),
    };
    let err = compile_rt_uber_kernel(&desc, &Options::default())
        .expect_err("recursive ExecuteCallable must be rejected");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn rt_sbt_bounds_guard_skips_oob_miss_and_shader_record_reads() {
    // RayGen traces a ray that misses with miss_index = 10 (OOB for 32-byte SBT buffer)
    // and also tests an in-bounds miss with an OOB ShaderRecordBuffer read at 0xffff_fff0.
    let mut rg = empty_fn("rg_sbt_oob", Stage::RayGeneration);
    rg.buffers = vec![(0, 1)];
    let z = rg.new_value(Ty::I32);
    let mask = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let fn1 = rg.new_value(Ty::F32);
    let tmin = rg.new_value(Ty::F32);
    let tmax = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let miss_idx = rg.new_value(Ty::I32);
    let sentinel = rg.new_value(Ty::F32);
    let pay = rg.new_value(Ty::F32);
    rg.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    rg.body.push(Node::Inst(Inst { result: Some(mask), op: Op::Const(0xff) }));
    rg.body.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(fn1), op: Op::Const((-1.0f32).to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(tmin), op: Op::Const(0.001f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(tmax), op: Op::Const(100.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }));
    rg.body.push(Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, fn1]) }));
    rg.body.push(Node::Inst(Inst { result: Some(miss_idx), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, z) }));
    rg.body.push(Node::Inst(Inst { result: Some(sentinel), op: Op::Const(42.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), z, sentinel) }));
    rg.body.push(Node::Inst(Inst {
        result: None,
        op: Op::TraceRay {
            accel: AccelTarget::Binding(0, 0),
            ray_flags: z,
            cull_mask: mask,
            sbt_offset: z,
            sbt_stride: z,
            miss_index: miss_idx,
            origin: orig,
            t_min: tmin,
            direction: dir,
            t_max: tmax,
            payload: 0,
        },
    }));
    rg.body.push(Node::Inst(Inst { result: Some(pay), op: Op::Load(Space::RayPayload(0), z) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, pay) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    // Miss reads ShaderRecordBuffer at huge OOB offset 0xffff_fff0 and writes it to payload.
    let mut miss = empty_fn("miss_oob_srb", Stage::Miss);
    let mz = miss.new_value(Ty::I32);
    let m_big = miss.new_value(Ty::I32);
    let m_val = miss.new_value(Ty::F32);
    miss.body.push(Node::Inst(Inst { result: Some(mz), op: Op::Const(0) }));
    miss.body.push(Node::Inst(Inst { result: Some(m_big), op: Op::Const(0xffff_fff0) }));
    miss.body.push(Node::Inst(Inst { result: Some(m_val), op: Op::Load(Space::ShaderRecordBuffer, m_big) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), mz, m_val) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[],
        callables: &[],
        sbt: RtSbtConfig {
            sbt_buffer: Some((0, 2)),
            miss_offset: 0,
            miss_stride: 16,
            ..RtSbtConfig::default()
        },
    };
    let linked = link_rt_uber_gir_with_bounds(&desc, Some(32)).unwrap();
    atrium_gir::verify::verify(&linked).unwrap();
    assert!(!compile_rt_uber_kernel_with_bounds(&desc, &Options::default(), Some(32)).unwrap().code.is_empty());

    // 1) OOB miss_index = 10 -> skips dispatch, payload keeps sentinel 42.0.
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 1), 10u32.to_le_bytes().to_vec());
    res.buffers.insert((0, 2), vec![0u8; 32]);
    res.accels.insert((0, 0), atrium_gir::interp::AccelData { tris: vec![] });
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let out0 = f32::from_le_bytes(res.buffers[&(0, 1)][0..4].try_into().unwrap());
    assert!((out0 - 42.0).abs() < 1e-5, "OOB miss_index must skip dispatch, got {out0}");

    // 2) In-bounds miss_index = 0 -> runs miss, OOB ShaderRecordBuffer read yields 0.0 without error.
    res.buffers.insert((0, 1), 0u32.to_le_bytes().to_vec());
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let out1 = f32::from_le_bytes(res.buffers[&(0, 1)][0..4].try_into().unwrap());
    assert!((out1 - 0.0).abs() < 1e-5, "OOB ShaderRecordBuffer read must yield 0.0, got {out1}");
}

#[test]
fn vertex_fetch_draw_range_overflow_and_zero_stride_attr_offset_rejected() {
    // u64 multiplication overflow in draw_range_for
    assert!(vertex_fetch::draw_range_for(1 << 28, 1 << 30, 0, u32::MAX, 100).is_err());

    // stride == 0 with huge attr.offset on a 4-byte buffer must be rejected by draw_range_for_attrs
    let bad_attr = vertex_fetch::VertexAttribute {
        location: 0,
        binding: 0,
        format: vertex_fetch::FORMAT_R32_SFLOAT,
        offset: 0x7fff_fffc,
        stride: 0,
        per_instance: false,
        divisor: 1,
    };
    assert!(vertex_fetch::draw_range_for_attrs(0, &[bad_attr], 4, 0, 0, 1).is_err());

    // vertex_fetch::compile also rejects attribute offset + size > 2 GiB
    let mut vs = empty_fn("vs", Stage::Vertex);
    vs.inputs.push(Input { location: 0, ty: Ty::F32, interp: Interp::Smooth });
    vs.outputs.push(Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) });
    let x = vs.new_value(Ty::F32);
    let pos = vs.new_value(Ty::V(Scalar::F32, 4));
    vs.body.push(Node::Inst(Inst { result: Some(x), op: Op::Load(Space::Input(0), x) })); // dummy index replaced below
    let _ = vs.body.pop();
    let z = vs.new_value(Ty::I32);
    vs.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    vs.body.push(Node::Inst(Inst { result: Some(x), op: Op::Load(Space::Input(0), z) }));
    vs.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![x, x, x, x]) }));
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos]) }));
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    let bad_attr_compile = vertex_fetch::VertexAttribute {
        offset: 0x8000_0000,
        ..bad_attr
    };
    assert!(vertex_fetch::compile(&vs, &[bad_attr_compile]).is_err());
}

#[test]
fn rt_intrinsics_outside_uber_kernel_return_err() {
    let mut f = empty_fn("bad_rt_op", Stage::Compute);
    let ht = f.new_value(Ty::F32);
    let hk = f.new_value(Ty::I32);
    let rep = f.new_value(Ty::BOOL);
    f.body.push(Node::Inst(Inst { result: Some(ht), op: Op::Const(1.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(hk), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(rep), op: Op::ReportIntersection { hit_t: ht, hit_kind: hk } }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let err = compile(&f).expect_err("ReportIntersection outside RT uber kernel must error");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn ray_query_with_preceding_dynamic_private_compiles() {
    // Private(0) is a dynamic 64-byte scratch array, and RayQuery(0) is an independent slot.
    let mut f = empty_fn("priv_plus_rq", Stage::Compute);
    f.privates = vec![64];
    f.buffers = vec![(0, 0), (0, 1)];
    let z = f.new_value(Ty::I32);
    let idx = f.new_value(Ty::I32);
    let val = f.new_value(Ty::I32);
    let f0 = f.new_value(Ty::F32);
    let f1 = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let mask = f.new_value(Ty::I32);
    let cont = f.new_value(Ty::BOOL);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(idx), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, z) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), idx, idx) }));
    f.body.push(Node::Inst(Inst { result: Some(val), op: Op::Load(Space::Private(0), idx) }));
    f.body.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }));
    f.body.push(Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, f1]) }));
    f.body.push(Node::Inst(Inst { result: Some(mask), op: Op::Const(0xff) }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::RayQueryInitialize {
            rq: 0,
            rq_index: None,
            accel: AccelTarget::Binding(0, 0),
            ray_flags: z,
            cull_mask: mask,
            origin: orig,
            t_min: f0,
            direction: dir,
            t_max: f1,
        },
    }));
    f.body.push(Node::Inst(Inst { result: Some(cont), op: Op::RayQueryProceed { rq: 0, rq_index: None } }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, val) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&f).unwrap();
    assert!(!bin.code.is_empty());
}

#[test]
fn incoming_and_outgoing_payload_slots_separated_in_closest_hit() {
    // ClosestHit uses RayPayload(0) for outgoing nested TraceRay, and RayPayload(1) as incoming
    // payload back to RayGen!
    let mut rg = empty_fn("rg_nested", Stage::RayGeneration);
    rg.buffers = vec![(0, 1)];
    let z = rg.new_value(Ty::I32);
    let mask = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let f025 = rg.new_value(Ty::F32);
    let f2 = rg.new_value(Ty::F32);
    let fn1 = rg.new_value(Ty::F32);
    let tmin = rg.new_value(Ty::F32);
    let tmax = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let out_v = rg.new_value(Ty::F32);
    rg.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    rg.body.push(Node::Inst(Inst { result: Some(mask), op: Op::Const(0xff) }));
    rg.body.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(f025), op: Op::Const(0.25f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(f2), op: Op::Const(2.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(fn1), op: Op::Const((-1.0f32).to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(tmin), op: Op::Const(0.001f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(tmax), op: Op::Const(100.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f025, f025, f2]) }));
    rg.body.push(Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, fn1]) }));
    rg.body.push(Node::Inst(Inst {
        result: None,
        op: Op::TraceRay {
            accel: AccelTarget::Binding(0, 0),
            ray_flags: z,
            cull_mask: mask,
            sbt_offset: z,
            sbt_stride: z,
            miss_index: z,
            origin: orig,
            t_min: tmin,
            direction: dir,
            t_max: tmax,
            payload: 0,
        },
    }));
    rg.body.push(Node::Inst(Inst { result: Some(out_v), op: Op::Load(Space::RayPayload(0), z) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, out_v) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let mut miss = empty_fn("miss_shadow", Stage::Miss);
    let mz = miss.new_value(Ty::I32);
    let m7 = miss.new_value(Ty::F32);
    miss.body.push(Node::Inst(Inst { result: Some(mz), op: Op::Const(0) }));
    miss.body.push(Node::Inst(Inst { result: Some(m7), op: Op::Const(7.0f32.to_bits()) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), mz, m7) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    // ClosestHit: RayPayload(0) is outgoing shadow ray payload, RayPayload(1) is incoming!
    let mut ch = empty_fn("ch_nested", Stage::ClosestHit);
    let cz = ch.new_value(Ty::I32);
    let cskip = ch.new_value(Ty::I32);
    let cmask = ch.new_value(Ty::I32);
    let cf0 = ch.new_value(Ty::F32);
    let cf1 = ch.new_value(Ty::F32);
    let ctmin = ch.new_value(Ty::F32);
    let ctmax = ch.new_value(Ty::F32);
    let corig = ch.new_value(Ty::V(Scalar::F32, 3));
    let cdir = ch.new_value(Ty::V(Scalar::F32, 3));
    let shadow_res = ch.new_value(Ty::F32);
    let c10 = ch.new_value(Ty::F32);
    let total = ch.new_value(Ty::F32);
    ch.body.push(Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }));
    ch.body.push(Node::Inst(Inst { result: Some(cskip), op: Op::Const(8) })); // RAY_FLAG_SKIP_CLOSEST_HIT_SHADER
    ch.body.push(Node::Inst(Inst { result: Some(cmask), op: Op::Const(0xff) }));
    ch.body.push(Node::Inst(Inst { result: Some(cf0), op: Op::Const(0.0f32.to_bits()) }));
    ch.body.push(Node::Inst(Inst { result: Some(cf1), op: Op::Const(1.0f32.to_bits()) }));
    ch.body.push(Node::Inst(Inst { result: Some(ctmin), op: Op::Const(0.001f32.to_bits()) }));
    ch.body.push(Node::Inst(Inst { result: Some(ctmax), op: Op::Const(100.0f32.to_bits()) }));
    ch.body.push(Node::Inst(Inst { result: Some(corig), op: Op::Construct(vec![cf0, cf0, cf1]) }));
    ch.body.push(Node::Inst(Inst { result: Some(cdir), op: Op::Construct(vec![cf0, cf0, cf1]) }));
    ch.body.push(Node::Inst(Inst {
        result: None,
        op: Op::TraceRay {
            accel: AccelTarget::Binding(0, 0),
            ray_flags: cskip,
            cull_mask: cmask,
            sbt_offset: cz,
            sbt_stride: cz,
            miss_index: cz,
            origin: corig,
            t_min: ctmin,
            direction: cdir,
            t_max: ctmax,
            payload: 0,
        },
    }));
    ch.body.push(Node::Inst(Inst { result: Some(shadow_res), op: Op::Load(Space::RayPayload(0), cz) }));
    ch.body.push(Node::Inst(Inst { result: Some(c10), op: Op::Const(10.0f32.to_bits()) }));
    ch.body.push(Node::Inst(Inst { result: Some(total), op: Op::Bin(BinOp::FAdd, shadow_res, c10) }));
    ch.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(1), cz, total) }));
    ch.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked = link_rt_uber_gir_with_bounds(&desc, None).unwrap();
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 1), vec![0u8; 4]);
    res.accels.insert(
        (0, 0),
        atrium_gir::interp::AccelData {
            tris: vec![atrium_gir::interp::AccelTri {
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
        },
    );
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let got = f32::from_le_bytes(res.buffers[&(0, 1)][0..4].try_into().unwrap());
    assert!((got - 17.0).abs() < 1e-5, "expected 7.0 + 10.0 = 17.0, got {got}");
}

#[test]
fn emit_waits_storecnt_at_barrier_and_vdst_on_mov_dpp() {
    // 1) Global store followed by Barrier emits S_WAIT_STORECNT before S_BARRIER_SIGNAL.
    let mut f = empty_fn("store_barrier", Stage::Compute);
    f.buffers = vec![(0, 0)];
    let z = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, z) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Barrier }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&f).unwrap();
    let text = listing(&bin.code);
    let wait_pos = text.find("S_WAIT_STORECNT").expect("missing S_WAIT_STORECNT before barrier");
    let sig_pos = text.find("S_BARRIER_SIGNAL").expect("missing S_BARRIER_SIGNAL");
    assert!(wait_pos < sig_pos, "S_WAIT_STORECNT must precede S_BARRIER_SIGNAL:\n{text}");

    // 2) MI::Global load into v0 followed by MI::MovDpp writing v0 emits S_WAIT_LOADCNT.
    let vregs = vec![
        mir::VRegInfo { class: mir::Class::V, size: 1 },
        mir::VRegInfo { class: mir::Class::V, size: 1 },
        mir::VRegInfo { class: mir::Class::S, size: 2 },
    ];
    let asg = regalloc::Assignment {
        phys: vec![0, 1, 0],
        vgprs: 2,
        sgprs: 2,
    };
    let mi = vec![
        mir::MI::Global {
            name: "GLOBAL_LOAD_B32",
            vdst: Some(mir::O::R(0, 0)),
            vaddr: mir::O::R(1, 0),
            saddr: mir::O::R(2, 0),
            data: None,
            ioff: 0,
            th: 0,
            scope: 0,
        },
        mir::MI::MovDpp {
            vdst: mir::O::R(0, 0),
            src: mir::O::R(1, 0),
            ctrl: 0x130,
        },
        mir::MI::Endpgm,
    ];
    let code = emit::emit(&mi, &vregs, &asg).unwrap();
    let dpp_text = listing(&code);
    assert!(dpp_text.contains("S_WAIT_LOADCNT"), "MovDpp must wait on vdst:\n{dpp_text}");
}

#[test]
fn excessive_descriptor_counts_rejected() {
    let mut f = empty_fn("too_many_imgs", Stage::Compute);
    let z = f.new_value(Ty::I32);
    let coord = f.new_value(Ty::V(Scalar::I32, 2));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(coord), op: Op::Construct(vec![z, z]) }));
    for b in 0..1025u32 {
        let v = f.new_value(Ty::V(Scalar::F32, 4));
        f.body.push(Node::Inst(Inst {
            result: Some(v),
            op: Op::ImageLoad { image: (0, b), coord, lod: None, sample: None, dim: ImageDim::Dim2D },
        }));
    }
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let err = compile(&f).expect_err("> 1024 images must be rejected");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn ray_query_reinit_with_distinct_as_and_multi_hit_group_anyhit_intersection() {
    // 1) RayQuery re-initialized with two distinct acceleration structures compiles and emits
    //    both accel descriptor loads.
    let mut f = empty_fn("rq_reinit", Stage::Compute);
    f.buffers = vec![(0, 2)];
    let z = f.new_value(Ty::I32);
    let mask = f.new_value(Ty::I32);
    let f0 = f.new_value(Ty::F32);
    let f1 = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let p1 = f.new_value(Ty::BOOL);
    let p2 = f.new_value(Ty::BOOL);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(mask), op: Op::Const(0xff) }));
    f.body.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }));
    f.body.push(Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, f1]) }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::RayQueryInitialize {
            rq: 0,
            rq_index: None,
            accel: AccelTarget::Binding(0, 0),
            ray_flags: z,
            cull_mask: mask,
            origin: orig,
            t_min: f0,
            direction: dir,
            t_max: f1,
        },
    }));
    f.body.push(Node::Inst(Inst { result: Some(p1), op: Op::RayQueryProceed { rq: 0, rq_index: None } }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::RayQueryInitialize {
            rq: 0,
            rq_index: None,
            accel: AccelTarget::Binding(0, 1),
            ray_flags: z,
            cull_mask: mask,
            origin: orig,
            t_min: f0,
            direction: dir,
            t_max: f1,
        },
    }));
    f.body.push(Node::Inst(Inst { result: Some(p2), op: Op::RayQueryProceed { rq: 0, rq_index: None } }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&f).unwrap();
    assert_eq!(bin.abi.accel_structs, vec![(0, 0), (0, 1)]);

    // 2) Multi-hit-group AnyHit: hit_group[0] has no AnyHit, hit_group[1] has AnyHit calling
    //    IgnoreIntersection so hit_group[1] non-opaque triangle falls back to Miss!
    let mut rg = empty_fn("rg_multi_hg", Stage::RayGeneration);
    rg.buffers = vec![(0, 1)];
    let rz = rg.new_value(Ty::I32);
    let rone = rg.new_value(Ty::I32);
    let rmask = rg.new_value(Ty::I32);
    let rf0 = rg.new_value(Ty::F32);
    let rf025 = rg.new_value(Ty::F32);
    let rf2 = rg.new_value(Ty::F32);
    let rfn1 = rg.new_value(Ty::F32);
    let rtmin = rg.new_value(Ty::F32);
    let rtmax = rg.new_value(Ty::F32);
    let rorig = rg.new_value(Ty::V(Scalar::F32, 3));
    let rdir = rg.new_value(Ty::V(Scalar::F32, 3));
    let rpay = rg.new_value(Ty::F32);
    rg.body.push(Node::Inst(Inst { result: Some(rz), op: Op::Const(0) }));
    rg.body.push(Node::Inst(Inst { result: Some(rone), op: Op::Const(1) }));
    rg.body.push(Node::Inst(Inst { result: Some(rmask), op: Op::Const(0xff) }));
    rg.body.push(Node::Inst(Inst { result: Some(rf0), op: Op::Const(0.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(rf025), op: Op::Const(0.25f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(rf2), op: Op::Const(2.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(rfn1), op: Op::Const((-1.0f32).to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(rtmin), op: Op::Const(0.001f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(rtmax), op: Op::Const(100.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(rorig), op: Op::Construct(vec![rf025, rf025, rf2]) }));
    rg.body.push(Node::Inst(Inst { result: Some(rdir), op: Op::Construct(vec![rf0, rf0, rfn1]) }));
    rg.body.push(Node::Inst(Inst {
        result: None,
        op: Op::TraceRay {
            accel: AccelTarget::Binding(0, 0),
            ray_flags: rz,
            cull_mask: rmask,
            sbt_offset: rone,
            sbt_stride: rz,
            miss_index: rz,
            origin: rorig,
            t_min: rtmin,
            direction: rdir,
            t_max: rtmax,
            payload: 0,
        },
    }));
    rg.body.push(Node::Inst(Inst { result: Some(rpay), op: Op::Load(Space::RayPayload(0), rz) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, rz, rpay) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let mut miss = empty_fn("ms_multi_hg", Stage::Miss);
    let mz = miss.new_value(Ty::I32);
    let mv = miss.new_value(Ty::F32);
    miss.body.push(Node::Inst(Inst { result: Some(mz), op: Op::Const(0) }));
    miss.body.push(Node::Inst(Inst { result: Some(mv), op: Op::Const(99.0f32.to_bits()) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), mz, mv) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let mut ch0 = empty_fn("ch0", Stage::ClosestHit);
    let cz0 = ch0.new_value(Ty::I32);
    let cv0 = ch0.new_value(Ty::F32);
    ch0.body.push(Node::Inst(Inst { result: Some(cz0), op: Op::Const(0) }));
    ch0.body.push(Node::Inst(Inst { result: Some(cv0), op: Op::Const(1.0f32.to_bits()) }));
    ch0.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), cz0, cv0) }));
    ch0.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let mut ch1 = empty_fn("ch1", Stage::ClosestHit);
    let cz1 = ch1.new_value(Ty::I32);
    let cv1 = ch1.new_value(Ty::F32);
    ch1.body.push(Node::Inst(Inst { result: Some(cz1), op: Op::Const(0) }));
    ch1.body.push(Node::Inst(Inst { result: Some(cv1), op: Op::Const(2.0f32.to_bits()) }));
    ch1.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), cz1, cv1) }));
    ch1.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let mut ah1 = empty_fn("ah1_ignore", Stage::AnyHit);
    ah1.body.push(Node::Inst(Inst { result: None, op: Op::IgnoreIntersection }));
    ah1.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[
            RtHitGroup { closest_hit: Some(&ch0), any_hit: None, intersection: None },
            RtHitGroup { closest_hit: Some(&ch1), any_hit: Some(&ah1), intersection: None },
        ],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked = link_rt_uber_gir_with_bounds(&desc, None).unwrap();
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 1), vec![0u8; 4]);
    res.accels.insert(
        (0, 0),
        atrium_gir::interp::AccelData {
            tris: vec![atrium_gir::interp::AccelTri {
                v0: [0.0, 0.0, 0.0],
                v1: [1.0, 0.0, 0.0],
                v2: [0.0, 1.0, 0.0],
                geom_idx: 0,
                prim_idx: 0,
                inst_custom_idx: 0,
                inst_id: 0,
                sbt_off: 0,
                mask: 0xff,
                opaque: false,
            }],
        },
    );
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let got = f32::from_le_bytes(res.buffers[&(0, 1)][0..4].try_into().unwrap());
    assert!((got - 99.0).abs() < 1e-5, "hit_group[1] AnyHit must ignore and reach Miss (99.0), got {got}");

    // 3) Intersection shader returning false from out-of-range ReportIntersection does not emit
    //    unconditional RayQueryConfirmIntersection in GIR.
    let mut isect = empty_fn("isect_check", Stage::Intersection);
    let ht = isect.new_value(Ty::F32);
    let hk = isect.new_value(Ty::I32);
    let _rep = isect.new_value(Ty::BOOL);
    isect.body.push(Node::Inst(Inst { result: Some(ht), op: Op::Const(0.0f32.to_bits()) }));
    isect.body.push(Node::Inst(Inst { result: Some(hk), op: Op::Const(0) }));
    isect.body.push(Node::Inst(Inst { result: Some(_rep), op: Op::ReportIntersection { hit_t: ht, hit_kind: hk } }));
    isect.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let desc_is = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[
            RtHitGroup { closest_hit: Some(&ch0), any_hit: None, intersection: None },
            RtHitGroup { closest_hit: Some(&ch1), any_hit: None, intersection: Some(&isect) },
        ],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked_is = link_rt_uber_gir_with_bounds(&desc_is, None).unwrap();
    fn has_gated_confirm(r: &[Node], inside_if: bool) -> bool {
        r.iter().any(|n| match n {
            Node::Inst(i) => inside_if && matches!(i.op, Op::RayQueryConfirmIntersection { .. }),
            Node::If { then, els, .. } => has_gated_confirm(then, true) || has_gated_confirm(els, true),
            Node::Loop { body, .. } => has_gated_confirm(body, inside_if),
        })
    }
    assert!(has_gated_confirm(&linked_is.body, false), "RayQueryConfirmIntersection must be gated by ReportIntersection result");
}

#[test]
fn more_than_16_ps_inputs_or_vs_params_rejected_without_u8_wrap() {
    use atrium_rdna4_compiler::Abi;

    // 17 fragment inputs -> Err(Error::Unsupported)
    let mut fs = empty_fn("too_many_ps_in", Stage::Fragment);
    for i in 0..17u32 {
        fs.inputs.push(Input {
            location: i,
            interp: Interp::Smooth,
            ty: Ty::V(Scalar::F32, 4),
        });
    }
    fs.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    assert!(matches!(compile(&fs), Err(Error::Unsupported(_))));

    // 17 vertex location outputs -> Err(Error::Unsupported)
    let mut vs_17 = empty_fn("too_many_vs_out_17", Stage::Vertex);
    let pos = vs_17.new_value(Ty::V(Scalar::F32, 4));
    let c0 = vs_17.new_value(Ty::F32);
    vs_17.body.push(Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }));
    vs_17.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![c0; 4]) }));
    vs_17.outputs.push(Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) });
    for i in 0..17u32 {
        vs_17.outputs.push(Output { kind: OutputKind::Location(i), ty: Ty::V(Scalar::F32, 4) });
    }
    let exp_args = vec![pos; 18];
    vs_17.body.push(Node::Inst(Inst { result: None, op: Op::Export(exp_args) }));
    vs_17.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    assert!(matches!(compile(&vs_17), Err(Error::Unsupported(_))));

    // 256 vertex location outputs previously wrapped `256 as u8 == 0` in Abi::for_function!
    let mut vs_256 = empty_fn("too_many_vs_out_256", Stage::Vertex);
    let pos2 = vs_256.new_value(Ty::V(Scalar::F32, 4));
    let c02 = vs_256.new_value(Ty::F32);
    vs_256.body.push(Node::Inst(Inst { result: Some(c02), op: Op::Const(0) }));
    vs_256.body.push(Node::Inst(Inst { result: Some(pos2), op: Op::Construct(vec![c02; 4]) }));
    vs_256.outputs.push(Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) });
    for i in 0..256u32 {
        vs_256.outputs.push(Output { kind: OutputKind::Location(i), ty: Ty::V(Scalar::F32, 4) });
    }
    let exp_args2 = vec![pos2; 257];
    vs_256.body.push(Node::Inst(Inst { result: None, op: Op::Export(exp_args2) }));
    vs_256.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    assert_eq!(Abi::for_function(&vs_256).vs_params, u8::MAX);
    assert!(matches!(compile(&vs_256), Err(Error::Unsupported(_))));
}

#[test]
fn image_query_size_reads_base_level_and_depth_for_2d_array_and_3d() {
    // 1) With explicit lod (ivec3 result, e.g. Dim2DArray / Dim3D):
    let mut f_lod = empty_fn("iqs_lod", Stage::Compute);
    f_lod.buffers = vec![(0, 0)];
    let z = f_lod.new_value(Ty::I32);
    let lod = f_lod.new_value(Ty::I32);
    let sz = f_lod.new_value(Ty::V(Scalar::I32, 3));
    let d = f_lod.new_value(Ty::I32);
    f_lod.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f_lod.body.push(Node::Inst(Inst { result: Some(lod), op: Op::Const(1) }));
    f_lod.body.push(Node::Inst(Inst { result: Some(sz), op: Op::ImageQuerySize { image: (0, 1), lod: Some(lod) } }));
    f_lod.body.push(Node::Inst(Inst { result: Some(d), op: Op::Extract(sz, 2) }));
    f_lod.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, d) }));
    f_lod.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin_lod = compile(&f_lod).unwrap();
    let text_lod = listing(&bin_lod.code);
    // Must extract BASE_LEVEL (WORD1[29:25]), DEPTH (WORD4[13:0]), TYPE (WORD3[31:28]),
    // add base_level to lod, and select 3D-shifted vs 2DArray-unshifted depth via V_CNDMASK_B32.
    assert!(text_lod.contains("S_BFE_U32"), "{text_lod}");
    assert!(text_lod.contains("V_ADD_NC_U32"), "{text_lod}");
    assert!(text_lod.contains("S_XOR_B32"), "{text_lod}");
    assert!(text_lod.contains("V_CNDMASK_B32"), "{text_lod}");
    // Must read SQ_IMG_RSRC WORD1[29:25] (0x50019), WORD3[31:28] (0x4001c), WORD4[13:0] (0xe0000).
    assert!(bin_lod.code.contains(&0x5_0019), "missing BASE_LEVEL bitfield constant:\n{text_lod}");
    assert!(bin_lod.code.contains(&0x4_001c), "missing TYPE bitfield constant:\n{text_lod}");
    assert!(bin_lod.code.contains(&0xe_0000), "missing DEPTH bitfield constant:\n{text_lod}");

    // 2) Without explicit lod (storage image / Op::ImageQuerySize with lod = None):
    let mut f_nolod = empty_fn("iqs_nolod", Stage::Compute);
    f_nolod.buffers = vec![(0, 0)];
    let z2 = f_nolod.new_value(Ty::I32);
    let sz2 = f_nolod.new_value(Ty::V(Scalar::I32, 3));
    let w2 = f_nolod.new_value(Ty::I32);
    let d2 = f_nolod.new_value(Ty::I32);
    let sum2 = f_nolod.new_value(Ty::I32);
    f_nolod.body.push(Node::Inst(Inst { result: Some(z2), op: Op::Const(0) }));
    f_nolod.body.push(Node::Inst(Inst { result: Some(sz2), op: Op::ImageQuerySize { image: (0, 1), lod: None } }));
    f_nolod.body.push(Node::Inst(Inst { result: Some(w2), op: Op::Extract(sz2, 0) }));
    f_nolod.body.push(Node::Inst(Inst { result: Some(d2), op: Op::Extract(sz2, 2) }));
    f_nolod.body.push(Node::Inst(Inst { result: Some(sum2), op: Op::Bin(BinOp::IAdd, w2, d2) }));
    f_nolod.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z2, sum2) }));
    f_nolod.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin_nolod = compile(&f_nolod).unwrap();
    let text_nolod = listing(&bin_nolod.code);
    assert!(text_nolod.contains("S_LSHR_B32"), "{text_nolod}");
    assert!(text_nolod.contains("S_CSELECT_B32"), "{text_nolod}");
    assert!(bin_nolod.code.contains(&0x5_0019), "missing BASE_LEVEL bitfield constant:\n{text_nolod}");
    assert!(bin_nolod.code.contains(&0xe_0000), "missing DEPTH bitfield constant:\n{text_nolod}");
}

#[test]
fn buffer_count_128_promotes_descriptor_table_without_u8_wrap() {
    use atrium_rdna4_compiler::{compile_with_abi, Abi};

    let mut f = empty_fn("buf128", Stage::Compute);
    for i in 0..128u32 {
        f.buffers.push((0, i));
    }
    let z = f.new_value(Ty::I32);
    let loaded = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst {
        result: Some(loaded),
        op: Op::Load(Space::Buffer { set: 0, binding: 127 }, z),
    }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, loaded),
    }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let abi = Abi::for_function(&f);
    assert!(abi.descriptor_table, "128 buffers must promote to descriptor_table = true");
    assert_eq!(abi.user_sgprs(), 2);
    assert_eq!(abi.user_sgprs_usize(), 2);

    let bin = compile(&f).expect("128-buffer shader must compile cleanly via descriptor table");
    assert!(bin.abi.descriptor_table);
    let mut i = 0;
    while i < bin.code.len() {
        let d = atrium_rdna4_isa::decode(&bin.code[i..])
            .unwrap_or_else(|e| panic!("decode failed at dword {i}: {e:?}"));
        let mut n = d.words.max(1);
        let has_lit = d
            .fields
            .iter()
            .any(|(k, v)| (k.starts_with("SRC") || k.starts_with("SSRC")) && *v == 255);
        let dpp = d.words == 1
            && d.fields
                .iter()
                .any(|(k, v)| *k == "SRC0" && (*v == 250 || *v == 233));
        if (has_lit || dpp) && i + n < bin.code.len() {
            n += 1;
        }
        i += n;
    }

    // Manual Abi with descriptor_table = false and 128 buffers must not wrap u8 and must be rejected.
    let mut bad_abi = abi.clone();
    bad_abi.descriptor_table = false;
    assert_eq!(bad_abi.buf_user_sgprs_usize(), 256);
    assert_eq!(bad_abi.buf_user_sgprs(), u8::MAX);
    assert_eq!(bad_abi.user_sgprs_usize(), 256);
    assert_eq!(bad_abi.user_sgprs(), u8::MAX);
    assert_eq!(bad_abi.buffer_sgpr(127), 254);
    assert_eq!(bad_abi.buffer_sgpr(128), u8::MAX);
    let err = compile_with_abi(&f, &Options::default(), bad_abi)
        .expect_err("manual non-table 128-buffer Abi must be rejected");
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn dynamic_private_sub_dword_load_and_store_compile_safely() {
    for (ty, is_load) in [
        (Ty::I8, true),
        (Ty::I8, false),
        (Ty::I16, true),
        (Ty::I16, false),
        (Ty::F16, true),
        (Ty::F16, false),
    ] {
        let mut f = empty_fn("dyn_priv_sub32", Stage::Compute);
        f.privates = vec![16];
        f.buffers = vec![(0, 0)];
        let z = f.new_value(Ty::I32);
        let off = f.new_value(Ty::I32);
        f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
        f.body.push(Node::Inst(Inst {
            result: Some(off),
            op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z),
        }));
        if is_load {
            let v = f.new_value(ty);
            f.body.push(Node::Inst(Inst { result: Some(v), op: Op::Load(Space::Private(0), off) }));
            f.body.push(Node::Inst(Inst {
                result: None,
                op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, v),
            }));
        } else {
            let val = f.new_value(ty);
            f.body.push(Node::Inst(Inst { result: Some(val), op: Op::Const(0x3c00) }));
            f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), off, val) }));
        }
        f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        let bin = compile(&f).expect("dynamic sub-32-bit private access must compile");
        let text = listing(&bin.code);
        assert!(!text.contains('<'), "decode error in listing:\n{text}");
        assert!(text.contains("V_CNDMASK_B32"), "expected mux in:\n{text}");
    }

    // Unaligned and slot-exceeding constant sub-dword private accesses remain rejected.
    for (byte_off, is_load) in [(1u32, true), (1, false), (32768, true), (32768, false)] {
        let mut f = empty_fn("bad_const_priv_sub32", Stage::Compute);
        f.privates = vec![16];
        f.buffers = vec![(0, 0)];
        let z = f.new_value(Ty::I32);
        let off = f.new_value(Ty::I32);
        f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
        f.body.push(Node::Inst(Inst { result: Some(off), op: Op::Const(byte_off) }));
        if is_load {
            let v = f.new_value(Ty::F16);
            f.body.push(Node::Inst(Inst { result: Some(v), op: Op::Load(Space::Private(0), off) }));
            f.body.push(Node::Inst(Inst {
                result: None,
                op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, v),
            }));
        } else {
            let val = f.new_value(Ty::F16);
            f.body.push(Node::Inst(Inst { result: Some(val), op: Op::Const(0x3c00) }));
            f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), off, val) }));
        }
        f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        let err = compile(&f).expect_err("bad constant sub-32-bit private access must be rejected");
        assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
    }
}

#[test]
fn fragment_input_sub32_and_unaligned_load_rejected() {
    // Sub-32-bit Ty::I8 fragment input load
    {
        let mut fs = empty_fn("frag_i8_in", Stage::Fragment);
        fs.inputs.push(Input { location: 0, ty: Ty::I8, interp: Interp::Flat });
        fs.outputs.push(Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) });
        let z = fs.new_value(Ty::I32);
        let x = fs.new_value(Ty::I8);
        let f0 = fs.new_value(Ty::F32);
        let out = fs.new_value(Ty::V(Scalar::F32, 4));
        fs.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
        fs.body.push(Node::Inst(Inst { result: Some(x), op: Op::Load(Space::Input(0), z) }));
        fs.body.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }));
        fs.body.push(Node::Inst(Inst { result: Some(out), op: Op::Construct(vec![f0, f0, f0, f0]) }));
        fs.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![out]) }));
        fs.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        let err = compile(&fs).expect_err("fragment sub-32-bit Space::Input load must be rejected");
        assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
    }

    // Unaligned (byte offset 2) fragment input load
    {
        let mut fs = empty_fn("frag_unaligned_in", Stage::Fragment);
        fs.inputs.push(Input { location: 0, ty: Ty::V(Scalar::F32, 2), interp: Interp::Smooth });
        fs.outputs.push(Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) });
        let off = fs.new_value(Ty::I32);
        let x = fs.new_value(Ty::F32);
        let out = fs.new_value(Ty::V(Scalar::F32, 4));
        fs.body.push(Node::Inst(Inst { result: Some(off), op: Op::Const(2) }));
        fs.body.push(Node::Inst(Inst { result: Some(x), op: Op::Load(Space::Input(0), off) }));
        fs.body.push(Node::Inst(Inst { result: Some(out), op: Op::Construct(vec![x, x, x, x]) }));
        fs.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![out]) }));
        fs.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        let err = compile(&fs).expect_err("fragment unaligned Space::Input load must be rejected");
        assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
    }
}

#[test]
fn pathological_local_size_overflow_rejected() {
    for ls in [[1 << 16, 1 << 14, 1], [1 << 16, 1 << 16, 1]] {
        let mut f = empty_fn("bad_local_size", Stage::Compute);
        f.local_size = ls;
        f.workgroup_bytes = 16;
        f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        let err = compile(&f).expect_err("pathological local_size overflow must be rejected");
        assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
    }
}
