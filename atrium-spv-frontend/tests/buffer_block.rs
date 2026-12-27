//! A storage buffer declared the old way (`Uniform` + `BufferBlock`) means what
//! one declared the new way does, beside a real uniform block that shares its
//! pointer types.

use atrium_spv_frontend::translate;
use atrium_spv_ir::Module;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, MemoryModel, Op, StorageClass,
};

/// ```glsl
/// buffer B { float v[]; } b;      // set 0, binding 0
/// uniform U { float s[4]; } u;    // set 0, binding 1
/// void main() { uint i = gl_GlobalInvocationID.x; b.v[i] = b.v[i] * u.s[i]; }
/// ```
/// `unsized_uniform`: the uniform block's array has no length either.
fn scale(old_form: bool, unsized_uniform: bool) -> Vec<u8> {
    scale_through(old_form, unsized_uniform, None)
}

/// `through`: the pointer into the buffer comes from this op, given it twice.
fn scale_through(old_form: bool, unsized_uniform: bool, through: Option<Op>) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_t, 3);
    let main_t = b.type_function(void, []);
    let c0 = b.constant_bit32(i32_t, 0);
    let c4 = b.constant_bit32(u32_t, 4);
    let many = b.type_runtime_array(f32_t);
    b.decorate(many, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let four = b.type_array(f32_t, c4);
    b.decorate(four, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let buf_t = b.type_struct([many]);
    // Its own id: the builder would give an equal struct the buffer's.
    let uni_id = b.id();
    let uni_t = b.type_struct_id(Some(uni_id), [if unsized_uniform { many } else { four }]);
    for t in [buf_t, uni_t] {
        b.member_decorate(t, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    }
    let (kind, class) = if old_form {
        (Decoration::BufferBlock, StorageClass::Uniform)
    } else {
        (Decoration::Block, StorageClass::StorageBuffer)
    };
    b.decorate(buf_t, kind, []);
    b.decorate(uni_t, Decoration::Block, []);
    let p_buf = b.type_pointer(None, class, buf_t);
    let p_uni = b.type_pointer(None, StorageClass::Uniform, uni_t);
    // The old form has one type for both.
    let p_uni_f = b.type_pointer(None, StorageClass::Uniform, f32_t);
    let p_buf_f = if old_form { p_uni_f } else { b.type_pointer(None, class, f32_t) };
    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let buf = b.variable(p_buf, None, class, None);
    let uni = b.variable(p_uni, None, StorageClass::Uniform, None);
    for (v, binding) in [(buf, 0), (uni, 1)] {
        b.decorate(v, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(v, Decoration::Binding, [Operand::LiteralBit32(binding)]);
    }
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let bool_t = b.type_bool();
    let yes = b.constant_true(bool_t);
    let main = b.begin_function(void, None, FunctionControl::NONE, main_t).unwrap();
    let first = b.begin_block(None).unwrap();
    let id = b.load(uvec3, None, gid, None, []).unwrap();
    let i = b.composite_extract(u32_t, None, id, [0]).unwrap();
    let p = b.access_chain(p_buf_f, None, buf, [c0, i]).unwrap();
    let p = match through {
        None => p,
        Some(Op::Select) => b.select(p_buf_f, None, yes, p, p).unwrap(),
        Some(Op::Phi) => {
            let next = b.id();
            b.branch(next).unwrap();
            b.begin_block(Some(next)).unwrap();
            b.phi(p_buf_f, None, [(p, first)]).unwrap()
        }
        Some(op) => panic!("{op:?}"),
    };
    let x = b.load(f32_t, None, p, None, []).unwrap();
    let q = b.access_chain(p_uni_f, None, uni, [c0, i]).unwrap();
    let s = b.load(f32_t, None, q, None, []).unwrap();
    let y = b.f_mul(f32_t, None, x, s).unwrap();
    b.store(p, y, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [gid]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1, 1, 1]);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn body(m: &Module) -> Vec<String> {
    let f = &m.functions[0];
    assert_eq!(f.blocks.len(), 1);
    f.blocks[&f.entry_block].insts.iter().map(|i| format!("{:?} {:?}", i.op, i.result)).collect()
}

#[test]
fn the_old_form_translates_as_the_new_one() {
    let old = translate(&scale(true, false)).expect("BufferBlock");
    let new = translate(&scale(false, false)).expect("StorageBuffer");
    assert_eq!(body(&old), body(&new));
    for m in [&old, &new] {
        let f = &m.functions[0];
        assert_eq!(f.ssbo_bindings.values().collect::<Vec<_>>(), [&(0, 0)]);
        assert_eq!(f.ubo_bindings.values().collect::<Vec<_>>(), [&(0, 1)]);
        assert_eq!(m.uniforms.len(), 1);
    }
}

/// What is not a storage buffer keeps the uniform block's limits.
#[test]
fn a_uniform_block_beside_one_is_still_bounded() {
    for old_form in [true, false] {
        let why = translate(&scale(old_form, true)).map(|_| ()).expect_err("refused").to_string();
        assert!(why.contains("unsized array in a uniform block"), "{why}");
    }
}

/// A pointer into one that goes through a Phi or a Select is refused by name.
#[test]
fn a_chosen_pointer_into_one_is_refused() {
    for op in [Op::Select, Op::Phi] {
        let why = translate(&scale_through(true, false, Some(op)))
            .map(|_| ()).expect_err("refused").to_string();
        assert!(why.contains("a pointer into a BufferBlock chosen by Phi or Select"), "{op:?}: {why}");
    }
}
