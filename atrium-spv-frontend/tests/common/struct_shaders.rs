//! Fragment shaders with struct values, for this crate's struct_values
//! tests and atrium-spv-differential's (which runs them).

use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl, MemoryModel,
    SelectionControl, StorageClass,
};

fn start() -> Builder {
    let mut b = Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    b
}

fn bytes(b: Builder) -> Vec<u8> {
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// ```glsl
/// struct Pair { vec3 a; float b; };
/// Pair pick(float x) {
///     if (x < 0.5) return Pair(vec3(x), 0.25);
///     return Pair(vec3(0.5, 0.25, 0.125), 0.75);   // a constant
/// }
/// void main() { Pair p = pick(x); o = vec4(p.a, p.b); }
/// ```
/// So `x` below 0.5 gives (x, x, x, 0.25), else (0.5, 0.25, 0.125, 0.75).
pub fn returns_struct(x: f32) -> Vec<u8> {
    let mut b = start();
    let void = b.type_void();
    let bool_t = b.type_bool();
    let f32_t = b.type_float(32, None);
    let vec3 = b.type_vector(f32_t, 3);
    let vec4 = b.type_vector(f32_t, 4);
    let pair = b.type_struct([vec3, f32_t]);
    let main_t = b.type_function(void, []);
    let pick_t = b.type_function(pair, [f32_t]);
    let p_pair = b.type_pointer(None, StorageClass::Function, pair);
    let p_out = b.type_pointer(None, StorageClass::Output, vec4);
    let mut c = |v: f32| b.constant_bit32(f32_t, v.to_bits());
    let (cx, half, quarter, eighth, most) = (c(x), c(0.5), c(0.25), c(0.125), c(0.75));
    let k_a = b.constant_composite(vec3, [half, quarter, eighth]);
    let k = b.constant_composite(pair, [k_a, most]);
    let out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, [Operand::LiteralBit32(0)]);

    let pick = b.id();
    let main = b.begin_function(void, None, FunctionControl::NONE, main_t).unwrap();
    b.begin_block(None).unwrap();
    let p = b.variable(p_pair, None, StorageClass::Function, None);
    let got = b.function_call(pair, None, pick, [cx]).unwrap();
    b.store(p, got, None, []).unwrap();
    let whole = b.load(pair, None, p, None, []).unwrap();
    let a = b.composite_extract(vec3, None, whole, [0]).unwrap();
    let w = b.composite_extract(f32_t, None, whole, [1]).unwrap();
    let e: Vec<_> = (0..3).map(|i| b.composite_extract(f32_t, None, a, [i]).unwrap()).collect();
    let color = b.composite_construct(vec4, None, [e[0], e[1], e[2], w]).unwrap();
    b.store(out, color, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.begin_function(pair, Some(pick), FunctionControl::NONE, pick_t).unwrap();
    let arg = b.function_parameter(f32_t).unwrap();
    b.begin_block(None).unwrap();
    let less = b.f_ord_less_than(bool_t, None, arg, half).unwrap();
    let (yes, no) = (b.id(), b.id());
    b.selection_merge(no, SelectionControl::NONE).unwrap();
    b.branch_conditional(less, yes, no, []).unwrap();
    b.begin_block(Some(yes)).unwrap();
    let v = b.composite_construct(vec3, None, [arg, arg, arg]).unwrap();
    let made = b.composite_construct(pair, None, [v, quarter]).unwrap();
    b.ret_value(made).unwrap();
    b.begin_block(Some(no)).unwrap();
    b.ret_value(k).unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", [out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    bytes(b)
}

/// ```glsl
/// struct Pair { vec3 a; float b; };
/// struct Outer { Pair p; vec3 v; float f; };
/// void main() {
///     Outer x; x.p = Pair(vec3(0.5, 0.25, 0.125), 0.75); x.v = vec3(0.75, 0.5, 1); x.f = 1;
///     Outer y = x; Pair q = y.p; o = vec4(q.a.x, q.b, y.v.y, y.f);
/// }
/// ```
/// which is (0.5, 0.75, 0.5, 1). `pad` SPIR-V ids are skipped before the
/// function: the shader means the same for every `pad`.
pub fn copies_nested_struct(pad: u32) -> Vec<u8> {
    let mut b = start();
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let vec3 = b.type_vector(f32_t, 3);
    let vec4 = b.type_vector(f32_t, 4);
    let pair = b.type_struct([vec3, f32_t]);
    let outer = b.type_struct([pair, vec3, f32_t]);
    let main_t = b.type_function(void, []);
    let p_pair = b.type_pointer(None, StorageClass::Function, pair);
    let p_outer = b.type_pointer(None, StorageClass::Function, outer);
    let p_out = b.type_pointer(None, StorageClass::Output, vec4);
    let mut c = |v: f32| b.constant_bit32(f32_t, v.to_bits());
    let (half, quarter, eighth, most, one) = (c(0.5), c(0.25), c(0.125), c(0.75), c(1.0));
    let out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, [Operand::LiteralBit32(0)]);
    for _ in 0..pad {
        b.id();
    }
    let main = b.begin_function(void, None, FunctionControl::NONE, main_t).unwrap();
    b.begin_block(None).unwrap();
    let x = b.variable(p_outer, None, StorageClass::Function, None);
    let y = b.variable(p_outer, None, StorageClass::Function, None);
    let q = b.variable(p_pair, None, StorageClass::Function, None);
    let a = b.composite_construct(vec3, None, [half, quarter, eighth]).unwrap();
    let p = b.composite_construct(pair, None, [a, most]).unwrap();
    let v = b.composite_construct(vec3, None, [most, half, one]).unwrap();
    let whole = b.composite_construct(outer, None, [p, v, one]).unwrap();
    b.store(x, whole, None, []).unwrap();
    let copy = b.load(outer, None, x, None, []).unwrap();
    b.store(y, copy, None, []).unwrap();
    let back = b.load(outer, None, y, None, []).unwrap();
    let inner = b.composite_extract(pair, None, back, [0]).unwrap();
    b.store(q, inner, None, []).unwrap();
    let got = b.load(pair, None, q, None, []).unwrap();
    let r = b.composite_extract(f32_t, None, got, [0, 0]).unwrap();
    let g = b.composite_extract(f32_t, None, got, [1]).unwrap();
    let l = b.composite_extract(f32_t, None, back, [1, 1]).unwrap();
    let f = b.composite_extract(f32_t, None, back, [2]).unwrap();
    let color = b.composite_construct(vec4, None, [r, g, l, f]).unwrap();
    b.store(out, color, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", [out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    bytes(b)
}

/// How [`big_values`] uses its value.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum Use {
    Store,
    Load,
    CopyMemory,
}

/// `lengths` are those of an array nest of float, outermost last: a value of
/// it is stored, loaded or copied whole, between two local variables.
#[allow(dead_code)]
pub fn big_values(lengths: &[u32], how: Use) -> Vec<u8> {
    let mut b = start();
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let u32_t = b.type_int(32, 0);
    let main_t = b.type_function(void, []);
    let mut value = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let mut nest = vec![f32_t];
    for &len in lengths {
        let n = b.constant_bit32(u32_t, len);
        let elem = *nest.last().unwrap();
        nest.push(b.type_array(elem, n));
    }
    let whole = *nest.last().unwrap();
    // Workgroup memory: a function's own is too small for the largest.
    let ptr = b.type_pointer(None, StorageClass::Workgroup, whole);
    let x = b.variable(ptr, None, StorageClass::Workgroup, None);
    let y = b.variable(ptr, None, StorageClass::Workgroup, None);
    let main = b.begin_function(void, None, FunctionControl::NONE, main_t).unwrap();
    b.begin_block(None).unwrap();
    match how {
        Use::Store => {
            for (k, &len) in lengths.iter().enumerate() {
                value = b.composite_construct(nest[k + 1], None, vec![value; len as usize]).unwrap();
            }
            b.store(x, value, None, []).unwrap();
        }
        Use::Load => {
            b.load(whole, None, x, None, []).unwrap();
        }
        Use::CopyMemory => b.copy_memory(y, x, None, None, []).unwrap(),
    }
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", []);
    b.execution_mode(main, ExecutionMode::LocalSize, [1, 1, 1]);
    bytes(b)
}

/// A local variable of a struct whose two members are structs whose two
/// members are ..., `depth` deep around nothing.
#[allow(dead_code)]
pub fn doubling_struct(depth: u32) -> Vec<u8> {
    let mut b = start();
    let void = b.type_void();
    let main_t = b.type_function(void, []);
    let mut t = b.type_struct([]);
    for _ in 0..depth {
        t = b.type_struct([t, t]);
    }
    let ptr = b.type_pointer(None, StorageClass::Function, t);
    let main = b.begin_function(void, None, FunctionControl::NONE, main_t).unwrap();
    b.begin_block(None).unwrap();
    let x = b.variable(ptr, None, StorageClass::Function, None);
    b.load(t, None, x, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", []);
    b.execution_mode(main, ExecutionMode::LocalSize, [1, 1, 1]);
    bytes(b)
}
