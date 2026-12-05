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
            varying_output_bytes: 0,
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
#[should_panic(expected = "non-zero width and height")]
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
