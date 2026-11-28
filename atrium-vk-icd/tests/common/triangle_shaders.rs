/// Vertex-shader SPIR-V: reads a `vec3` position at
/// Location=0, emits `vec4(pos, 1.0)` as Position.
pub fn build_passthrough_vs() -> Vec<u8> {
    passthrough_vs(false)
}

pub fn build_vertex_color_vs() -> Vec<u8> {
    passthrough_vs(true)
}

fn passthrough_vs(vertex_color: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };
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
    let mut interface = vec![in_pos, pv_var];
    let varying = vertex_color.then(|| {
        let ptr_in = b.type_pointer(None, StorageClass::Input, vec4);
        let input = b.variable(ptr_in, None, StorageClass::Input, None);
        let output = b.variable(ptr_out_vec4, None, StorageClass::Output, None);
        b.decorate(
            input,
            Decoration::Location,
            [rspirv::dr::Operand::LiteralBit32(1)],
        );
        b.decorate(
            output,
            Decoration::Location,
            [rspirv::dr::Operand::LiteralBit32(0)],
        );
        interface.extend([input, output]);
        (input, output)
    });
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
    if let Some((input, output)) = varying {
        let rgba = b.load(vec4, None, input, None, []).unwrap();
        b.store(output, rgba, None, []).unwrap();
    }
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", interface);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

/// Fragment-shader SPIR-V: writes `rgba` (constant) as
/// `out_color` at Location=0.
pub fn build_constant_color_fs(rgba: [f32; 4]) -> Vec<u8> {
    color_fs(Some(rgba))
}

pub fn build_vertex_color_fs() -> Vec<u8> {
    color_fs(None)
}

fn color_fs(constant: Option<[f32; 4]>) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, ExecutionMode, ExecutionModel, FunctionControl, MemoryModel,
        StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4_f32);
    let color = constant.map(|rgba| {
        let cs: Vec<_> = rgba
            .iter()
            .map(|x| b.constant_bit32(f32_ty, x.to_bits()))
            .collect();
        b.constant_composite(vec4_f32, cs)
    });
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(
        out,
        rspirv::spirv::Decoration::Location,
        vec![rspirv::dr::Operand::LiteralBit32(0)],
    );
    let mut interface = vec![out];
    let input = constant.is_none().then(|| {
        let ptr = b.type_pointer(None, StorageClass::Input, vec4_f32);
        let input = b.variable(ptr, None, StorageClass::Input, None);
        b.decorate(
            input,
            rspirv::spirv::Decoration::Location,
            [rspirv::dr::Operand::LiteralBit32(0)],
        );
        interface.push(input);
        input
    });
    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let rgba = match input {
        Some(input) => b.load(vec4_f32, None, input, None, []).unwrap(),
        None => color.unwrap(),
    };
    b.store(out, rgba, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", interface);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}
