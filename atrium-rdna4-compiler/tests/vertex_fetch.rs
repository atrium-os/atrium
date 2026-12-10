//! The same SPIR-V as loader_graphics_clear's position input and gl_Position output.
use atrium_rdna4_compiler::{
    compile, listing,
    vertex_fetch::{self, draw_range, VertexAttribute, PACKED_POSITION},
};
use atrium_rdna4_isa::{decode, Decoded};
use rspirv::{
    binary::Assemble,
    spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    },
};
fn build_passthrough_vs() -> Vec<u8> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec3 = b.type_vector(f32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![vec4]);
    b.member_decorate(
        per_vertex,
        0,
        Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::Position)],
    );
    b.member_decorate(
        per_vertex,
        0,
        Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)],
    );
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec3 = b.type_pointer(None, StorageClass::Input, vec3);
    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(
        in_pos,
        Decoration::Location,
        vec![rspirv::dr::Operand::LiteralBit32(0)],
    );
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let c_zero = b.constant_bit32(i32_ty, 0u32);
    let c_one_f = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let pos = b.load(vec3, None, in_pos, None, vec![]).unwrap();
    let x = b.composite_extract(f32_ty, None, pos, vec![0]).unwrap();
    let y = b.composite_extract(f32_ty, None, pos, vec![1]).unwrap();
    let z = b.composite_extract(f32_ty, None, pos, vec![2]).unwrap();
    let pos4 = b
        .composite_construct(vec4, None, vec![x, y, z, c_one_f])
        .unwrap();
    let dst = b
        .access_chain(ptr_out_vec4, None, pv_var, vec![c_zero])
        .unwrap();
    b.store(dst, pos4, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, pv_var]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

fn function() -> atrium_gir::Function {
    let opts = atrium_spv_frontend::Options {
        builtin_blocks: true,
        ..Default::default()
    };
    let module =
        atrium_spv_frontend::translate_with_options(&build_passthrough_vs(), &opts).unwrap();
    let mut f = atrium_gir::build::build(&module, 0).unwrap();
    atrium_gir::passes::optimize(&mut f);
    f
}

#[test]
fn packed_position_address_and_load() {
    let f = function();
    assert!(compile(&f).is_err());
    let b = vertex_fetch::compile(&f, &[PACKED_POSITION]).unwrap();
    assert_eq!(b.abi.base_vertex_sgpr(), 8);
    assert_eq!(b.abi.vertex_buffer_sgpr(), Some(10));
    assert_eq!(b.abi.user_sgprs(), 4);
    let ops: Vec<_> = listing(&b.code)
        .lines()
        .map(|line| {
            let pc: usize = line.split_once(':').unwrap().0.trim().parse().unwrap();
            decode(&b.code[pc..]).unwrap()
        })
        .collect();
    let field = |op: &Decoded, key| op.fields.iter().find(|(k, _)| *k == key).unwrap().1;
    let index = |name| ops.iter().position(|op| op.inst == name).unwrap();
    let add = index("V_ADD_NC_U32");
    let mul = index("V_MUL_LO_U32");
    let load = index("GLOBAL_LOAD_B96");
    let wait = index("S_WAIT_LOADCNT");
    let position = ops
        .iter()
        .position(|op| op.inst == "EXPORT" && field(op, "TGT") == 12)
        .unwrap();
    let primitive = ops
        .iter()
        .position(|op| op.inst == "EXPORT" && field(op, "TGT") == 20)
        .unwrap();
    assert!(primitive < add && add < mul && mul < load && load < wait && wait < position);
    assert!(ops[primitive + 1..add]
        .iter()
        .any(|op| op.inst == "S_CBRANCH_EXECZ"));
    assert_eq!(
        (field(&ops[add], "SRC0"), field(&ops[add], "VSRC1")),
        (8, 3)
    );
    assert_eq!(field(&ops[mul], "SRC0"), 256 + field(&ops[add], "VDST"));
    assert_eq!(
        field(&ops[mul], "SRC1"),
        u64::from(atrium_rdna4_compiler::asm::inline_const(12).unwrap())
    );
    assert_eq!(field(&ops[load], "VADDR"), field(&ops[mul], "VDST"));
    assert_eq!(
        (field(&ops[load], "SADDR"), field(&ops[load], "IOFFSET")),
        (10, 0)
    );
    assert_eq!(field(&ops[wait], "SIMM16"), 0);
    // Track the loaded components through register coalescing and moves into POS0.
    let mut components = std::collections::HashMap::new();
    for c in 0..3 {
        components.insert(field(&ops[load], "VDST") + c, c);
    }
    for op in &ops[wait + 1..position] {
        if op.inst == "V_MOV_B32" {
            let component = field(op, "SRC0")
                .checked_sub(256)
                .and_then(|r| components.get(&r).copied());
            let dst = field(op, "VDST");
            components.remove(&dst);
            if let Some(c) = component {
                components.insert(dst, c);
            }
        }
    }
    for (c, key) in ["VSRC0", "VSRC1", "VSRC2"].iter().enumerate() {
        assert_eq!(
            components.get(&field(&ops[position], key)),
            Some(&(c as u64))
        );
    }
}

#[test]
fn draw_extent_checks_the_actual_first_vertex_stride_and_bound_offset() {
    assert_eq!(draw_range(96, 12, 2, 3).unwrap(), 36..72);
    assert!(draw_range(71, 12, 2, 3).is_err());
    assert_eq!(draw_range(72, 12, 2, 3).unwrap(), 36..72);
    assert!(draw_range(u64::MAX, u64::MAX - 3, 0, 1).is_err());
    assert!(draw_range(u64::MAX, 0, u32::MAX, 3).is_err());
    assert!(draw_range(64, 1, 0, 3).is_err());
    assert_eq!(draw_range(64, 64, 0, 0).unwrap(), 64..64);
}

#[test]
fn flexible_fetch_accepts_supported_and_refuses_invalid_layouts() {
    let mut f = function();
    // Previously forbidden flexible layouts are now supported:
    for attribute in [
        VertexAttribute { stride: 16, ..PACKED_POSITION },
        VertexAttribute { offset: 4, ..PACKED_POSITION },
        VertexAttribute { binding: 3, ..PACKED_POSITION },
        VertexAttribute { per_instance: true, ..PACKED_POSITION },
        VertexAttribute { format: 109, ..PACKED_POSITION }, // R32G32B32A32_SFLOAT
        VertexAttribute { format: 37, stride: 4, ..PACKED_POSITION }, // R8G8B8A8_UNORM
        VertexAttribute { format: 83, stride: 4, ..PACKED_POSITION }, // R16G16_SFLOAT
        VertexAttribute { format: 76, stride: 2, ..PACKED_POSITION }, // R16_SFLOAT
        VertexAttribute { format: 97, stride: 8, ..PACKED_POSITION }, // R16G16B16A16_SFLOAT
    ] {
        let bin = vertex_fetch::compile(&f, &[attribute]).unwrap();
        let text = listing(&bin.code);
        assert!(!text.contains('<'), "decode error for {attribute:?}:\n{text}");
    }
    // Truly invalid layouts must still be rejected:
    for attribute in [
        VertexAttribute { stride: 13, ..PACKED_POSITION }, // unaligned stride
        VertexAttribute { offset: 2, ..PACKED_POSITION },  // unaligned offset
        VertexAttribute { binding: 4, ..PACKED_POSITION }, // >4 bindings
        VertexAttribute { location: 1, ..PACKED_POSITION }, // missing location 0
        VertexAttribute { format: 999, ..PACKED_POSITION }, // unsupported VkFormat
    ] {
        assert!(vertex_fetch::compile(&f, &[attribute]).is_err(), "{attribute:?} should fail");
    }
    assert!(vertex_fetch::compile(&f, &[]).is_err());
    assert!(vertex_fetch::compile(&f, &[PACKED_POSITION; 2]).is_err());
    f.inputs[0].location = 1;
    assert!(vertex_fetch::compile(&f, &[PACKED_POSITION]).is_err());
}

#[test]
fn four_bindings_mixed_rates_and_formats() {
    use atrium_gir::*;
    // Build a vertex shader reading 4 locations from 4 separate bindings:
    // loc 0 (binding 0, vertex, R32G32B32_SFLOAT),
    // loc 1 (binding 1, instance, R8G8B8A8_UNORM),
    // loc 2 (binding 2, vertex, R16G16_SFLOAT -> vec4 default fill),
    // loc 3 (binding 3, instance, R16G16B16A16_SFLOAT).
    let mut f = Function {
        name: "flex4".into(),
        stage: Stage::Vertex,
        inputs: vec![
            Input { location: 0, ty: Ty::V(Scalar::F32, 3), interp: Interp::Smooth },
            Input { location: 1, ty: Ty::V(Scalar::F32, 4), interp: Interp::Smooth },
            Input { location: 2, ty: Ty::V(Scalar::F32, 4), interp: Interp::Smooth },
            Input { location: 3, ty: Ty::V(Scalar::F32, 4), interp: Interp::Smooth },
        ],
        outputs: vec![
            Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) },
            Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) },
        ],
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
    let one = f.new_value(Ty::F32);
    let p = f.new_value(Ty::V(Scalar::F32, 3));
    let c1 = f.new_value(Ty::V(Scalar::F32, 4));
    let c2 = f.new_value(Ty::V(Scalar::F32, 4));
    let c3 = f.new_value(Ty::V(Scalar::F32, 4));
    let px = f.new_value(Ty::F32);
    let py = f.new_value(Ty::F32);
    let pz = f.new_value(Ty::F32);
    let pos = f.new_value(Ty::V(Scalar::F32, 4));
    let mut out_c = vec![];
    for c in 0..4u8 {
        let a = f.new_value(Ty::F32);
        let b_v = f.new_value(Ty::F32);
        let d = f.new_value(Ty::F32);
        let s1 = f.new_value(Ty::F32);
        let s2 = f.new_value(Ty::F32);
        out_c.push((c, a, b_v, d, s1, s2));
    }
    let col = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(one), op: Op::Const(1.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(p), op: Op::Load(Space::Input(0), z) }));
    f.body.push(Node::Inst(Inst { result: Some(c1), op: Op::Load(Space::Input(1), z) }));
    f.body.push(Node::Inst(Inst { result: Some(c2), op: Op::Load(Space::Input(2), z) }));
    f.body.push(Node::Inst(Inst { result: Some(c3), op: Op::Load(Space::Input(3), z) }));
    f.body.push(Node::Inst(Inst { result: Some(px), op: Op::Extract(p, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(py), op: Op::Extract(p, 1) }));
    f.body.push(Node::Inst(Inst { result: Some(pz), op: Op::Extract(p, 2) }));
    f.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![px, py, pz, one]) }));
    let mut col_elems = vec![];
    for (c, a, b_v, d, s1, s2) in out_c {
        f.body.push(Node::Inst(Inst { result: Some(a), op: Op::Extract(c1, c) }));
        f.body.push(Node::Inst(Inst { result: Some(b_v), op: Op::Extract(c2, c) }));
        f.body.push(Node::Inst(Inst { result: Some(d), op: Op::Extract(c3, c) }));
        f.body.push(Node::Inst(Inst { result: Some(s1), op: Op::Bin(BinOp::FAdd, a, b_v) }));
        f.body.push(Node::Inst(Inst { result: Some(s2), op: Op::Bin(BinOp::FAdd, s1, d) }));
        col_elems.push(s2);
    }
    f.body.push(Node::Inst(Inst { result: Some(col), op: Op::Construct(col_elems) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos, col]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let attrs = [
        VertexAttribute { location: 0, binding: 0, format: vertex_fetch::FORMAT_R32G32B32_SFLOAT, offset: 0, stride: 16, per_instance: false, divisor: 1 },
        VertexAttribute { location: 1, binding: 1, format: vertex_fetch::FORMAT_R8G8B8A8_UNORM, offset: 4, stride: 16, per_instance: true, divisor: 1 },
        VertexAttribute { location: 2, binding: 2, format: vertex_fetch::FORMAT_R16G16_SFLOAT, offset: 8, stride: 24, per_instance: false, divisor: 1 },
        VertexAttribute { location: 3, binding: 3, format: vertex_fetch::FORMAT_R16G16B16A16_SFLOAT, offset: 0, stride: 16, per_instance: true, divisor: 1 },
    ];
    let bin = vertex_fetch::compile(&f, &attrs).unwrap();
    assert_eq!(bin.abi.vertex_bindings(), vec![0, 1, 2, 3]);
    assert_eq!(bin.abi.vertex_buffer_sgpr(), None);
    assert!(bin.abi.vertex_table_sgpr().is_some());
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("S_LOAD_B64"), "expected multi-binding table S_LOAD_B64:\n{text}");
    assert!(text.contains("GLOBAL_LOAD_B96"), "\n{text}");
    assert!(text.contains("V_BFE_U32"), "expected UNORM unpack:\n{text}");
    assert!(text.contains("V_CVT_F32_F16"), "expected F16 unpack:\n{text}");
}

#[test]
fn vertex_pointer_follows_existing_buffer_and_push_arguments() {
    let mut f = function();
    f.buffers.push((0, 0));
    f.push_bytes = 16;
    let b = vertex_fetch::compile(&f, &[PACKED_POSITION]).unwrap();
    assert_eq!(b.abi.buffer_sgpr(0), 10);
    assert_eq!(b.abi.push_sgpr(), Some(12));
    assert_eq!(b.abi.vertex_buffer_sgpr(), Some(14));
    assert_eq!(b.abi.user_sgprs(), 8);
    f.buffers = (0..7).map(|binding| (0, binding)).collect();
    let b7 = vertex_fetch::compile(&f, &[PACKED_POSITION]).unwrap();
    assert!(b7.abi.descriptor_table);
    assert_eq!(b7.abi.desc_table_sgpr(), Some(10));
    assert_eq!(b7.abi.push_sgpr(), Some(12));
    assert_eq!(b7.abi.vertex_buffer_sgpr(), Some(14));
    assert_eq!(b7.abi.user_sgprs(), 8);
    f.buffers = (0..513).map(|binding| (0, binding)).collect();
    assert!(vertex_fetch::compile(&f, &[PACKED_POSITION]).is_err());
}

#[test]
fn a2b10g10r10_unorm_unpack() {
    use atrium_gir::*;
    let mut f = Function {
        name: "rgb10a2".into(),
        stage: Stage::Vertex,
        inputs: vec![
            Input { location: 0, ty: Ty::V(Scalar::F32, 3), interp: Interp::Smooth },
            Input { location: 1, ty: Ty::V(Scalar::F32, 4), interp: Interp::Smooth },
        ],
        outputs: vec![
            Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) },
            Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) },
        ],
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
    let one = f.new_value(Ty::F32);
    let p = f.new_value(Ty::V(Scalar::F32, 3));
    let c = f.new_value(Ty::V(Scalar::F32, 4));
    let px = f.new_value(Ty::F32);
    let py = f.new_value(Ty::F32);
    let pz = f.new_value(Ty::F32);
    let pos = f.new_value(Ty::V(Scalar::F32, 4));
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(one), op: Op::Const(1.0f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(p), op: Op::Load(Space::Input(0), z) }));
    f.body.push(Node::Inst(Inst { result: Some(c), op: Op::Load(Space::Input(1), z) }));
    f.body.push(Node::Inst(Inst { result: Some(px), op: Op::Extract(p, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(py), op: Op::Extract(p, 1) }));
    f.body.push(Node::Inst(Inst { result: Some(pz), op: Op::Extract(p, 2) }));
    f.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![px, py, pz, one]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos, c]) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let attrs = [
        VertexAttribute { location: 0, binding: 0, format: vertex_fetch::FORMAT_R32G32B32_SFLOAT, offset: 0, stride: 16, per_instance: false, divisor: 1 },
        VertexAttribute { location: 1, binding: 0, format: vertex_fetch::FORMAT_A2B10G10R10_UNORM, offset: 12, stride: 16, per_instance: false, divisor: 1 },
    ];
    let bin = vertex_fetch::compile(&f, &attrs).unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("GLOBAL_LOAD_B32"), "\n{text}");
    let inv1023 = format!("0x{:08x}", (1.0f32 / 1023.0f32).to_bits());
    let inv3 = format!("0x{:08x}", (1.0f32 / 3.0f32).to_bits());
    assert!(text.contains(&inv1023), "expected 1/1023 scale in:\n{text}");
    assert!(text.contains(&inv3), "expected 1/3 scale in:\n{text}");
    assert!(text.contains("V_BFE_U32"), "\n{text}");
    assert!(text.contains("V_CVT_F32_U32"), "\n{text}");
}

#[test]
fn wave40_matrix_vertex_input_and_mandatory_vertex_formats() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{BuiltIn, Decoration, ExecutionModel, StorageClass};

    // 1. Build a real SPIR-V vertex shader reading `layout(location = 4) in mat3 m;`
    //    via OpAccessChain (`m[col][row]`), checking GIR lowers Mat3 input to
    //    locations 4, 5, 6 and RDNA4 compiles it cleanly.
    let mut b = rspirv::dr::Builder::new();
    b.capability(rspirv::spirv::Capability::Shader);
    b.memory_model(
        rspirv::spirv::AddressingModel::Logical,
        rspirv::spirv::MemoryModel::GLSL450,
    );
    let void_t = b.type_void();
    let fn_t = b.type_function(void_t, vec![]);
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let v3_t = b.type_vector(f32_t, 3);
    let v4_t = b.type_vector(f32_t, 4);
    let mat3_t = b.type_matrix(v3_t, 3);
    let ptr_in_mat3 = b.type_pointer(None, StorageClass::Input, mat3_t);
    let ptr_in_f32 = b.type_pointer(None, StorageClass::Input, f32_t);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4_t);

    let in_mat = b.variable(ptr_in_mat3, None, StorageClass::Input, None);
    b.decorate(in_mat, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(4)]);
    let out_pos = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_pos, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::Position)]);

    let c0 = b.constant_bit32(i32_t, 0);
    let c1 = b.constant_bit32(i32_t, 1);
    let c2 = b.constant_bit32(i32_t, 2);
    let f1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

    let main_fn = b
        .begin_function(void_t, None, rspirv::spirv::FunctionControl::NONE, fn_t)
        .unwrap();
    let _ = b.begin_block(None).unwrap();
    let p0 = b.access_chain(ptr_in_f32, None, in_mat, [c0, c1]).unwrap();
    let p1 = b.access_chain(ptr_in_f32, None, in_mat, [c1, c2]).unwrap();
    let p2 = b.access_chain(ptr_in_f32, None, in_mat, [c2, c0]).unwrap();
    let v0 = b.load(f32_t, None, p0, None, []).unwrap();
    let v1 = b.load(f32_t, None, p1, None, []).unwrap();
    let v2 = b.load(f32_t, None, p2, None, []).unwrap();
    let pos = b.composite_construct(v4_t, None, [v0, v1, v2, f1]).unwrap();
    b.store(out_pos, pos, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main_fn, "main", [in_mat, out_pos]);

    let words = b.module().assemble();
    let spv_bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let spv_ir = atrium_spv_frontend::translate(&spv_bytes).expect("translate mat3 VS");
    let gir = atrium_gir::build::build(&spv_ir, 0).expect("GIR build mat3 vertex input");
    assert_eq!(gir.inputs.len(), 3);
    assert_eq!(
        gir.inputs.iter().map(|i| i.location).collect::<Vec<_>>(),
        vec![4, 5, 6]
    );
    let mat_attrs = [
        VertexAttribute { location: 4, binding: 0, format: vertex_fetch::FORMAT_R32G32B32_SFLOAT, offset: 0, stride: 36, per_instance: false, divisor: 1 },
        VertexAttribute { location: 5, binding: 0, format: vertex_fetch::FORMAT_R32G32B32_SFLOAT, offset: 12, stride: 36, per_instance: false, divisor: 1 },
        VertexAttribute { location: 6, binding: 0, format: vertex_fetch::FORMAT_R32G32B32_SFLOAT, offset: 24, stride: 36, per_instance: false, divisor: 1 },
    ];
    let mat_bin = vertex_fetch::compile(&gir, &mat_attrs).expect("compile mat3 VS");
    let mat_dis = listing(&mat_bin.code);
    assert!(!mat_dis.contains('<'), "decode error:\n{mat_dis}");

    // 2. Compile all new 8-bit and 16-bit formats (with 1-byte/2-byte alignment).
    let float_vs = function();
    let int_vs = {
        use atrium_gir::*;
        let mut f = Function {
            name: "int_vs".into(),
            stage: Stage::Vertex,
            inputs: vec![Input { location: 0, ty: Ty::V(Scalar::I32, 4), interp: Interp::Flat }],
            outputs: vec![Output { kind: OutputKind::Position, ty: Ty::V(Scalar::F32, 4) }],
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
        let iv = f.new_value(Ty::V(Scalar::I32, 4));
        let pos = f.new_value(Ty::V(Scalar::F32, 4));
        f.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(iv), op: Op::Load(Space::Input(0), z) }),
            Node::Inst(Inst { result: Some(pos), op: Op::Bitcast(iv) }),
            Node::Inst(Inst { result: None, op: Op::Export(vec![pos]) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        f
    };
    for (fmt, align, stride, is_int) in [
        (vertex_fetch::FORMAT_R8_UNORM, 1, 3, false),
        (vertex_fetch::FORMAT_R8_SNORM, 1, 3, false),
        (vertex_fetch::FORMAT_R8_UINT, 1, 3, true),
        (vertex_fetch::FORMAT_R8_SINT, 1, 3, true),
        (vertex_fetch::FORMAT_R8G8_UNORM, 1, 5, false),
        (vertex_fetch::FORMAT_R8G8_SNORM, 1, 5, false),
        (vertex_fetch::FORMAT_R8G8_UINT, 1, 5, true),
        (vertex_fetch::FORMAT_R8G8_SINT, 1, 5, true),
        (vertex_fetch::FORMAT_R8G8B8A8_SNORM, 1, 5, false),
        (vertex_fetch::FORMAT_R8G8B8A8_UINT, 1, 5, true),
        (vertex_fetch::FORMAT_R8G8B8A8_SINT, 1, 5, true),
        (vertex_fetch::FORMAT_B8G8R8A8_UNORM, 1, 5, false),
        (vertex_fetch::FORMAT_R16_UNORM, 2, 6, false),
        (vertex_fetch::FORMAT_R16_SNORM, 2, 6, false),
        (vertex_fetch::FORMAT_R16_UINT, 2, 6, true),
        (vertex_fetch::FORMAT_R16_SINT, 2, 6, true),
        (vertex_fetch::FORMAT_R16_SFLOAT, 2, 6, false),
        (vertex_fetch::FORMAT_R16G16_UNORM, 2, 6, false),
        (vertex_fetch::FORMAT_R16G16_SNORM, 2, 6, false),
        (vertex_fetch::FORMAT_R16G16_UINT, 2, 6, true),
        (vertex_fetch::FORMAT_R16G16_SINT, 2, 6, true),
        (vertex_fetch::FORMAT_R16G16_SFLOAT, 2, 6, false),
        (vertex_fetch::FORMAT_R16G16B16_UNORM, 2, 6, false),
        (vertex_fetch::FORMAT_R16G16B16_SNORM, 2, 6, false),
        (vertex_fetch::FORMAT_R16G16B16_UINT, 2, 6, true),
        (vertex_fetch::FORMAT_R16G16B16_SINT, 2, 6, true),
        (vertex_fetch::FORMAT_R16G16B16_SFLOAT, 2, 6, false),
        (vertex_fetch::FORMAT_R16G16B16A16_UNORM, 2, 10, false),
        (vertex_fetch::FORMAT_R16G16B16A16_SNORM, 2, 10, false),
        (vertex_fetch::FORMAT_R16G16B16A16_UINT, 2, 10, true),
        (vertex_fetch::FORMAT_R16G16B16A16_SINT, 2, 10, true),
    ] {
        let attr = VertexAttribute {
            location: 0,
            binding: 0,
            format: fmt,
            offset: align,
            stride,
            per_instance: false,
            divisor: 1,
        };
        let target_vs = if is_int { &int_vs } else { &float_vs };
        let bin = vertex_fetch::compile(target_vs, &[attr])
            .unwrap_or_else(|e| panic!("failed to compile VkFormat {fmt}: {e:?}"));
        let text = listing(&bin.code);
        assert!(!text.contains('<'), "decode error for VkFormat {fmt}:\n{text}");
    }
}
