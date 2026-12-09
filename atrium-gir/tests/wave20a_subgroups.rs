//! Wave 20A: `shaderSubgroupExtendedTypes` (I64) + `subgroupBroadcastDynamicId` GIR verify & interp tests.

use atrium_gir::*;

fn subgroup_i64_cs(local_x: u32) -> Function {
    Function {
        name: "sg_i64".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [local_x, 1, 1],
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
fn gir_subgroup_i64_reduce_scans_shuffles_and_dynamic_broadcast_interp() {
    let mut f = subgroup_i64_cs(4);
    let lid_vec = f.new_value(Ty::V(Scalar::I32, 3));
    let lid = f.new_value(Ty::I32);
    let lid64 = f.new_value(Ty::I64);
    let one64 = f.new_value(Ty::I64);
    let base64 = f.new_value(Ty::I64);
    let val = f.new_value(Ty::I64);
    let three = f.new_value(Ty::I32);
    let eq_i32 = f.new_value(Ty::I32);
    let dyn_id = f.new_value(Ty::I32);

    let bcast_dyn = f.new_value(Ty::I64);
    let bcast_first = f.new_value(Ty::I64);
    let xor1 = f.new_value(Ty::I64);
    let red_add = f.new_value(Ty::I64);
    let inc_smax = f.new_value(Ty::I64);
    let exc_smin = f.new_value(Ty::I64);
    let eq_c = f.new_value(Ty::BOOL);
    let eq_val = f.new_value(Ty::I64);
    let mul1 = f.new_value(Ty::I64);

    let c1 = f.new_value(Ty::I32);
    let c8 = f.new_value(Ty::I32);
    let byte_stride = f.new_value(Ty::I32);
    let slot_off = f.new_value(Ty::I32);
    let off_bcast = f.new_value(Ty::I32);
    let off_add = f.new_value(Ty::I32);
    let off_inc = f.new_value(Ty::I32);
    let off_exc = f.new_value(Ty::I32);
    let off_xor = f.new_value(Ty::I32);
    let off_eq = f.new_value(Ty::I32);
    let c8_off = f.new_value(Ty::I32);
    let c16_off = f.new_value(Ty::I32);
    let c24_off = f.new_value(Ty::I32);
    let c32_off = f.new_value(Ty::I32);
    let c40_off = f.new_value(Ty::I32);

    f.body = vec![
        Node::Inst(Inst { result: Some(lid_vec), op: Op::Builtin(Builtin::LocalId) }),
        Node::Inst(Inst { result: Some(lid), op: Op::Extract(lid_vec, 0) }),
        Node::Inst(Inst { result: Some(lid64), op: Op::Conv(ConvOp::I32ToI64U, lid) }),
        Node::Inst(Inst { result: Some(one64), op: Op::ConstI64(1) }),
        Node::Inst(Inst { result: Some(base64), op: Op::ConstI64(0x1_0000_0000) }),
        Node::Inst(Inst { result: Some(mul1), op: Op::Bin(BinOp::IAdd, lid64, one64) }),
        Node::Inst(Inst { result: Some(val), op: Op::Bin(BinOp::IAdd, base64, mul1) }),
        Node::Inst(Inst { result: Some(three), op: Op::Const(3) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(c8), op: Op::Const(8) }),
        Node::Inst(Inst { result: Some(byte_stride), op: Op::Const(48) }),
        Node::Inst(Inst { result: Some(c8_off), op: Op::Const(8) }),
        Node::Inst(Inst { result: Some(c16_off), op: Op::Const(16) }),
        Node::Inst(Inst { result: Some(c24_off), op: Op::Const(24) }),
        Node::Inst(Inst { result: Some(c32_off), op: Op::Const(32) }),
        Node::Inst(Inst { result: Some(c40_off), op: Op::Const(40) }),
        // dyn_id = 3 - lid (lane-varying id in 0..3)
        Node::Inst(Inst { result: Some(dyn_id), op: Op::Bin(BinOp::ISub, three, lid) }),
        Node::Inst(Inst { result: Some(bcast_dyn), op: Op::Subgroup(SubgroupOp::Broadcast, vec![val, dyn_id]) }),
        Node::Inst(Inst { result: Some(bcast_first), op: Op::Subgroup(SubgroupOp::BroadcastFirst, vec![val]) }),
        Node::Inst(Inst { result: Some(xor1), op: Op::Subgroup(SubgroupOp::ShuffleXor, vec![val, c1]) }),
        Node::Inst(Inst { result: Some(red_add), op: Op::Subgroup(SubgroupOp::Reduce(GroupArith::IAdd), vec![mul1]) }),
        Node::Inst(Inst { result: Some(inc_smax), op: Op::Subgroup(SubgroupOp::InclusiveScan(GroupArith::SMax), vec![val]) }),
        Node::Inst(Inst { result: Some(exc_smin), op: Op::Subgroup(SubgroupOp::ExclusiveScan(GroupArith::SMin), vec![val]) }),
        Node::Inst(Inst { result: Some(eq_c), op: Op::Subgroup(SubgroupOp::AllEqual, vec![bcast_first]) }),
        Node::Inst(Inst { result: Some(eq_i32), op: Op::Conv(ConvOp::BoolToI, eq_c) }),
        Node::Inst(Inst { result: Some(eq_val), op: Op::Conv(ConvOp::I32ToI64U, eq_i32) }),
        // Store 6 x i64 per lane
        Node::Inst(Inst { result: Some(slot_off), op: Op::Bin(BinOp::IMul, lid, byte_stride) }),
        Node::Inst(Inst { result: Some(off_bcast), op: Op::Bin(BinOp::IAdd, slot_off, c8) }),
        Node::Inst(Inst { result: Some(off_add), op: Op::Bin(BinOp::IAdd, slot_off, c8_off) }),
        Node::Inst(Inst { result: Some(off_inc), op: Op::Bin(BinOp::IAdd, slot_off, c16_off) }),
        Node::Inst(Inst { result: Some(off_exc), op: Op::Bin(BinOp::IAdd, slot_off, c24_off) }),
        Node::Inst(Inst { result: Some(off_xor), op: Op::Bin(BinOp::IAdd, slot_off, c32_off) }),
        Node::Inst(Inst { result: Some(off_eq), op: Op::Bin(BinOp::IAdd, slot_off, c40_off) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, slot_off, bcast_dyn) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off_add, red_add) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off_inc, inc_smax) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off_exc, exc_smin) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off_xor, xor1) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off_eq, eq_val) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let _ = off_bcast;

    verify::verify(&f).expect("i64 subgroup GIR should verify");

    let mut res = interp::Resources::default();
    res.buffers.insert((0, 0), vec![0u8; 4 * 48]);
    interp::run_with_resources(&f, [1, 1, 1], &mut res).expect("interp");

    let out = &res.buffers[&(0, 0)];
    let g64 = |lane: usize, k: usize| -> i64 {
        let off = lane * 48 + k * 8;
        i64::from_le_bytes(out[off..off + 8].try_into().unwrap())
    };
    let base = 0x1_0000_0000i64;
    for lane in 0..4usize {
        // bcast_dyn reads from lane (3 - lane) -> base + (4 - lane)
        assert_eq!(g64(lane, 0), base + (4 - lane) as i64);
        // red_add of 1..=4 = 10
        assert_eq!(g64(lane, 1), 10);
        // inc_smax of [base+1, base+2, base+3, base+4]
        assert_eq!(g64(lane, 2), base + (lane + 1) as i64);
        // exc_smin: lane 0 = i64::MAX, lanes 1..3 = base + 1
        let expected_exc = if lane == 0 { i64::MAX } else { base + 1 };
        assert_eq!(g64(lane, 3), expected_exc);
        // xor1 flips low bit of lane id
        assert_eq!(g64(lane, 4), base + ((lane ^ 1) + 1) as i64);
        // all_equal(BroadcastFirst(val)) == 1
        assert_eq!(g64(lane, 5), 1);
    }
}

#[test]
fn build_f16_alu_cmp_and_subgroups_verify_and_interp() {
    use atrium_spv_ir as s;
    use std::collections::HashMap;

    let f16_t = s::Type::F16;
    let u32_t = s::Type::U32;
    let bool_t = s::Type::Bool;
    let ptr_ssbo = s::Type::Pointer(s::StorageClass::StorageBuffer, Box::new(f16_t.clone()));

    let c1 = s::Value { id: s::ValueId(1), ty: f16_t.clone() };
    let c_half = s::Value { id: s::ValueId(2), ty: f16_t.clone() };
    let c0_u = s::Value { id: s::ValueId(3), ty: u32_t.clone() };
    let red = s::Value { id: s::ValueId(4), ty: f16_t.clone() };
    let bcast = s::Value { id: s::ValueId(5), ty: f16_t.clone() };
    let added = s::Value { id: s::ValueId(6), ty: f16_t.clone() };
    let ne = s::Value { id: s::ValueId(7), ty: bool_t.clone() };
    let sel = s::Value { id: s::ValueId(8), ty: f16_t.clone() };
    let lid_vec = s::Value { id: s::ValueId(9), ty: s::Type::Vec3(s::VecElement::U32) };
    let lid = s::Value { id: s::ValueId(10), ty: u32_t.clone() };
    let c2_u = s::Value { id: s::ValueId(11), ty: u32_t.clone() };
    let byte_off = s::Value { id: s::ValueId(12), ty: u32_t.clone() };
    let base_ptr = s::Value { id: s::ValueId(13), ty: ptr_ssbo.clone() };
    let dst_ptr = s::Value { id: s::ValueId(14), ty: ptr_ssbo };

    let insts = vec![
        s::Inst { op: s::Op::ConstFloat { value: 1.0, kind: s::FloatKind::F16 }, result: Some(c1.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstFloat { value: 0.5, kind: s::FloatKind::F16 }, result: Some(c_half.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstInt { value: 0, kind: s::IntKind::U32 }, result: Some(c0_u.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::ConstInt { value: 2, kind: s::IntKind::U32 }, result: Some(c2_u.clone()), source_spirv_offset: 0 },
        s::Inst {
            op: s::Op::Subgroup { op: s::SubgroupOp::Reduce(s::GroupArith::FAdd), args: vec![c1.clone()] },
            result: Some(red.clone()),
            source_spirv_offset: 0,
        },
        s::Inst {
            op: s::Op::Subgroup { op: s::SubgroupOp::Broadcast, args: vec![c1, c0_u] },
            result: Some(bcast.clone()),
            source_spirv_offset: 0,
        },
        s::Inst { op: s::Op::FAdd(red, bcast), result: Some(added.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::FUnordNe(added.clone(), c_half.clone()), result: Some(ne.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::Select { cond: ne, t_val: added, f_val: c_half }, result: Some(sel.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::LoadBuiltin(s::BuiltinKind::LocalInvocationId), result: Some(lid_vec.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::VectorExtract { vector: lid_vec, index: 0 }, result: Some(lid.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::PtrOffsetDynamic { base: base_ptr.clone(), index: lid, stride: 2 }, result: Some(dst_ptr.clone()), source_spirv_offset: 0 },
        s::Inst { op: s::Op::Store { ptr: dst_ptr, value: sel }, result: None, source_spirv_offset: 0 },
        s::Inst { op: s::Op::Return, result: None, source_spirv_offset: 0 },
    ];
    let _ = (c2_u, byte_off);

    let eb = s::BlockId(0);
    let mut blocks = HashMap::new();
    blocks.insert(eb, s::Block { id: eb, kind: s::BlockKind::Linear, insts });
    let mut ssbo_bindings = HashMap::new();
    ssbo_bindings.insert(base_ptr.id.0, (0, 0));

    let module = s::Module {
        functions: vec![s::Function {
            name: "main".into(),
            stage: s::ShaderStage::Compute,
            params: vec![],
            return_type: s::Type::Void,
            entry_block: eb,
            blocks,
            local_size: Some((4, 1, 1)),
            ssbo_bindings,
            workgroup_size: 4,
            workgroup_var_offset: HashMap::new(),
            output_varying_byte_offset: HashMap::new(),
            input_varying_byte_offset: HashMap::new(),
            frag_depth_output: None,
            sample_mask_output: None,
            ubo_bindings: HashMap::new(),
            varying_output_bytes: 0,
            scratch_bytes: 0,
            descriptor_arrays: vec![],
        }],
        entry_points: vec![s::EntryPoint {
            stage: s::ShaderStage::Compute,
            function_index: 0,
            name: "main".into(),
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    };

    let gir = build::build(&module, 0).expect("F16 build GIR should succeed");
    verify::verify(&gir).expect("F16 GIR should verify cleanly");

    let mut res = interp::Resources::default();
    res.buffers.insert((0, 0), vec![0u8; 8]);
    interp::run_with_resources(&gir, [1, 1, 1], &mut res).expect("interp F16");
    // 4 lanes * 1.0 + broadcast(1.0) = 5.0 (0x4500 in f16)
    let out = &res.buffers[&(0, 0)];
    for lane in 0..4usize {
        let bits = u16::from_le_bytes([out[lane * 2], out[lane * 2 + 1]]);
        assert_eq!(bits, 0x4500, "lane {lane} expected 5.0f16 (0x4500), got {bits:#06x}");
    }
}
