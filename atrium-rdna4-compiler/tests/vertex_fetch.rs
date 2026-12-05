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
fn packed_fetch_refuses_unsupported_layouts() {
    let mut f = function();
    for attribute in [
        VertexAttribute {
            stride: 16,
            ..PACKED_POSITION
        },
        VertexAttribute {
            offset: 4,
            ..PACKED_POSITION
        },
        VertexAttribute {
            binding: 1,
            ..PACKED_POSITION
        },
        VertexAttribute {
            location: 1,
            ..PACKED_POSITION
        },
        VertexAttribute {
            per_instance: true,
            ..PACKED_POSITION
        },
        VertexAttribute {
            format: 109,
            ..PACKED_POSITION
        },
    ] {
        assert!(vertex_fetch::compile(&f, &[attribute]).is_err());
    }
    assert!(vertex_fetch::compile(&f, &[]).is_err());
    assert!(vertex_fetch::compile(&f, &[PACKED_POSITION; 2]).is_err());
    f.inputs[0].location = 1;
    assert!(vertex_fetch::compile(&f, &[PACKED_POSITION]).is_err());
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
