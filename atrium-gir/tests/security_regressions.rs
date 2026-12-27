use atrium_gir::build::{build, BuildError};
use atrium_gir::interp::ImageData;
use atrium_gir::verify::verify;
use atrium_gir::{Function, Inst, Node, Op, Space, Stage, Ty};
use atrium_spv_ir as spv;
use std::collections::HashMap;

fn make_spv_module(blocks: HashMap<spv::BlockId, spv::Block>) -> spv::Module {
    spv::Module {
        entry_points: vec![spv::EntryPoint {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            function_index: 0,
        }],
        functions: vec![spv::Function {
            name: "main".into(),
            stage: spv::ShaderStage::Compute,
            params: vec![],
            return_type: spv::Type::Void,
            entry_block: spv::BlockId(0),
            blocks,
            local_size: Some((1, 1, 1)),
            ssbo_bindings: Default::default(),
            ubo_bindings: Default::default(),
            workgroup_size: 0,
            scratch_bytes: 0,
            workgroup_var_offset: Default::default(),
            output_varying_byte_offset: Default::default(),
            input_varying_byte_offset: Default::default(),
            frag_depth_output: None,
            sample_mask_output: None,
            varying_output_bytes: 0,
            descriptor_arrays: vec![],
        }],
        uniforms: vec![],
        push_constants_size: 0,
        vertex_inputs: vec![],
        varyings: vec![],
    }
}

#[test]
fn build_rejects_empty_block_function() {
    let m = make_spv_module(HashMap::new());
    let err = build(&m, 0).expect_err("empty blocks must be rejected");
    assert!(matches!(err, BuildError::Malformed(_)), "got {err:?}");
}

#[test]
#[should_panic(expected = "requires non-zero non-overflowing dimensions")]
fn image_data_new_2d_rejects_zero_dimensions() {
    let _ = ImageData::new_2d(0, 0, vec![]);
}

#[test]
fn verify_rejects_oob_private_index() {
    let mut f = Function {
        name: "bad_priv".into(),
        stage: Stage::Compute,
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
    };
    let z = f.new_value(Ty::I32);
    let r = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(r), op: Op::Load(Space::Private(0), z) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    assert!(verify(&f).is_err());
}

#[test]
fn ray_query_slot_decoupled_from_preceding_private_var() {
    let mut blocks = HashMap::new();
    let v0 = spv::Value {
        id: spv::ValueId(0),
        ty: spv::Type::Pointer(spv::StorageClass::Function, Box::new(spv::Type::I32)),
    };
    let v1 = spv::Value { id: spv::ValueId(1), ty: spv::Type::I32 };
    let v2 = spv::Value {
        id: spv::ValueId(2),
        ty: spv::Type::Pointer(spv::StorageClass::Function, Box::new(spv::Type::RayQuery)),
    };
    let v3 = spv::Value { id: spv::ValueId(3), ty: spv::Type::I32 };
    blocks.insert(
        spv::BlockId(0),
        spv::Block {
            id: spv::BlockId(0),
            kind: spv::BlockKind::Linear,
            insts: vec![
                spv::Inst { op: spv::Op::LocalAlloc { offset: 0, bytes: 4 }, result: Some(v0.clone()), source_spirv_offset: 0 },
                spv::Inst { op: spv::Op::LocalAlloc { offset: 0, bytes: 128 }, result: Some(v2.clone()), source_spirv_offset: 0 },
                spv::Inst { op: spv::Op::ConstInt { value: 7, kind: spv::IntKind::I32 }, result: Some(v1.clone()), source_spirv_offset: 0 },
                spv::Inst { op: spv::Op::Store { ptr: v0.clone(), value: v1 }, result: None, source_spirv_offset: 0 },
                spv::Inst { op: spv::Op::Load(v0), result: Some(v3), source_spirv_offset: 0 },
                spv::Inst { op: spv::Op::RayQueryTerminate(v2), result: None, source_spirv_offset: 0 },
                spv::Inst { op: spv::Op::Return, result: None, source_spirv_offset: 0 },
            ],
        },
    );
    let m = make_spv_module(blocks);
    let gir = build(&m, 0).unwrap();
    verify(&gir).unwrap();
    assert_eq!(gir.privates, vec![4]);
}

#[test]
fn sample_coord_component_count_must_match_image_dim() {
    use atrium_gir::{ImageDim, Scalar};

    let make_sample = |dim: ImageDim, comps: usize, op_kind: u8| {
        let mut f = Function {
            name: "bad_sample".into(),
            stage: Stage::Compute,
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
        };
        let c0 = f.new_value(Ty::F32);
        f.body.push(Node::Inst(Inst { result: Some(c0), op: Op::Const(0.5f32.to_bits()) }));
        let coord = if comps == 1 {
            c0
        } else {
            let v = f.new_value(Ty::V(Scalar::F32, comps as u8));
            f.body.push(Node::Inst(Inst { result: Some(v), op: Op::Construct(vec![c0; comps]) }));
            v
        };
        match op_kind {
            0 => {
                let res = f.new_value(Ty::V(Scalar::F32, 4));
                f.body.push(Node::Inst(Inst {
                    result: Some(res),
                    op: Op::ImageSample { image: (0, 0), sampler: (0, 1), coord, dim },
                }));
            }
            1 => {
                let res = f.new_value(Ty::V(Scalar::F32, 4));
                f.body.push(Node::Inst(Inst {
                    result: Some(res),
                    op: Op::ImageSampleBias { image: (0, 0), sampler: (0, 1), coord, bias: c0, dim },
                }));
            }
            2 => {
                let res = f.new_value(Ty::V(Scalar::F32, 4));
                f.body.push(Node::Inst(Inst {
                    result: Some(res),
                    op: Op::ImageSampleLod { image: (0, 0), sampler: (0, 1), coord, lod: c0, dim },
                }));
            }
            _ => {
                let res = f.new_value(Ty::F32);
                f.body.push(Node::Inst(Inst {
                    result: Some(res),
                    op: Op::ImageSampleDref { image: (0, 0), sampler: (0, 1), coord, dref: c0, lod: None, dim },
                }));
            }
        }
        f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
        f
    };

    for kind in 0..4u8 {
        assert!(verify(&make_sample(ImageDim::Dim2D, 1, kind)).is_err());
        assert!(verify(&make_sample(ImageDim::Dim3D, 2, kind)).is_err());
        assert!(verify(&make_sample(ImageDim::Dim2DArray, 2, kind)).is_err());
        assert!(verify(&make_sample(ImageDim::Cube, 2, kind)).is_err());

        assert!(verify(&make_sample(ImageDim::Dim1D, 1, kind)).is_ok());
        assert!(verify(&make_sample(ImageDim::Dim2D, 2, kind)).is_ok());
        assert!(verify(&make_sample(ImageDim::Dim3D, 3, kind)).is_ok());
        assert!(verify(&make_sample(ImageDim::Dim2DArray, 3, kind)).is_ok());
        assert!(verify(&make_sample(ImageDim::Cube, 3, kind)).is_ok());
    }
}

#[test]
fn interp_and_fold_mixed32_shifts_with_i64_rhs() {
    use atrium_gir::interp::{run_with_resources, Resources};
    use atrium_gir::passes::fold::fold;
    use atrium_gir::{BinOp, ConvOp};

    for (dst_ty, lhs_val, sh_val, op, expected) in [
        (Ty::I8, 0xf0u32, 0x1_0000_0002u64, BinOp::LShr, 0x3cu32),
        (Ty::I8, 0xf0u32, 9u64, BinOp::LShr, 0x78u32),
        (Ty::I8, 0xf0u32, 2u64, BinOp::AShr, 0xfcu32),
        (Ty::I8, 0x15u32, 3u64, BinOp::Shl, 0xa8u32),
        (Ty::I16, 0xfff0u32, 2u64, BinOp::LShr, 0x3ffcu32),
        (Ty::I16, 0xfff0u32, 18u64, BinOp::AShr, 0xfffcu32),
        (Ty::I32, 0x8000_0008u32, 0x2_0000_0002u64, BinOp::LShr, 0x2000_0002u32),
        (Ty::I32, 0x8000_0008u32, 2u64, BinOp::AShr, 0xe000_0002u32),
        (Ty::I32, 3u32, 4u64, BinOp::Shl, 48u32),
    ] {
        // 1) Dynamic I64 rhs loaded from SSBO -> interpreter must not panic.
        let mut f = Function {
            name: "mixed_shift_dyn".into(),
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
        };
        let z = f.new_value(Ty::I32);
        let lhs = f.new_value(dst_ty);
        let sh = f.new_value(Ty::I64);
        let shifted = f.new_value(dst_ty);
        f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
        f.body.push(Node::Inst(Inst { result: Some(lhs), op: Op::Const(lhs_val) }));
        f.body.push(Node::Inst(Inst { result: Some(sh), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, z) }));
        f.body.push(Node::Inst(Inst { result: Some(shifted), op: Op::Bin(op, lhs, sh) }));
        let out_v = if dst_ty == Ty::I32 {
            shifted
        } else {
            let ext = f.new_value(Ty::I32);
            f.body.push(Node::Inst(Inst { result: Some(ext), op: Op::Conv(ConvOp::ZExt, shifted) }));
            ext
        };
        f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, out_v) }));
        f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        verify(&f).unwrap();
        let mut res = Resources::default();
        res.buffers.insert((0, 0), sh_val.to_le_bytes().to_vec());
        run_with_resources(&f, [1, 1, 1], &mut res).unwrap();
        let got = u32::from_le_bytes(res.buffers[&(0, 0)][0..4].try_into().unwrap());
        assert_eq!(got, expected, "interp failed for {dst_ty:?} {op:?}");

        // 2) Constant I64 rhs -> fold() must fold via eval_mixed32_typed and interp matches.
        let mut ff = Function {
            name: "mixed_shift_const".into(),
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
        };
        let z2 = ff.new_value(Ty::I32);
        let lhs2 = ff.new_value(dst_ty);
        let sh2 = ff.new_value(Ty::I64);
        let shifted2 = ff.new_value(dst_ty);
        ff.body.push(Node::Inst(Inst { result: Some(z2), op: Op::Const(0) }));
        ff.body.push(Node::Inst(Inst { result: Some(lhs2), op: Op::Const(lhs_val) }));
        ff.body.push(Node::Inst(Inst { result: Some(sh2), op: Op::ConstI64(sh_val) }));
        ff.body.push(Node::Inst(Inst { result: Some(shifted2), op: Op::Bin(op, lhs2, sh2) }));
        let out_v2 = if dst_ty == Ty::I32 {
            shifted2
        } else {
            let ext2 = ff.new_value(Ty::I32);
            ff.body.push(Node::Inst(Inst { result: Some(ext2), op: Op::Conv(ConvOp::ZExt, shifted2) }));
            ext2
        };
        ff.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z2, out_v2) }));
        ff.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

        assert!(fold(&mut ff), "expected fold() to fold constant mixed-width shift");
        verify(&ff).unwrap();
        let mut res2 = Resources::default();
        res2.buffers.insert((0, 0), vec![0u8; 4]);
        run_with_resources(&ff, [1, 1, 1], &mut res2).unwrap();
        let got2 = u32::from_le_bytes(res2.buffers[&(0, 0)][0..4].try_into().unwrap());
        assert_eq!(got2, expected, "folded interp failed for {dst_ty:?} {op:?}");
    }
}

#[test]
fn verify_rejects_bitcast_with_bool() {
    use atrium_gir::CmpOp;
    for (src_ty, dst_ty) in [(Ty::I32, Ty::BOOL), (Ty::BOOL, Ty::I32)] {
        let mut f = Function {
            name: "bad_bitcast".into(),
            stage: Stage::Compute,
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
        };
        let z = f.new_value(Ty::I32);
        let src = f.new_value(src_ty);
        let dst = f.new_value(dst_ty);
        f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(1) }));
        if src_ty == Ty::BOOL {
            f.body.push(Node::Inst(Inst { result: Some(src), op: Op::Cmp(CmpOp::IEq, z, z) }));
        } else {
            f.body.push(Node::Inst(Inst { result: Some(src), op: Op::Const(1) }));
        }
        f.body.push(Node::Inst(Inst { result: Some(dst), op: Op::Bitcast(src) }));
        f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
        assert!(verify(&f).is_err(), "verify must reject Bitcast {src_ty} -> {dst_ty}");
    }
}
