//! Target-agnostic SPIR-V / GIR metadata inspection and internal clear-shader
//! GIR generators shared across Tier-3 GPU backends.

#![cfg_attr(not(any(target_os = "freebsd", test)), allow(dead_code))]

use atrium_gir::{
    BinOp, Builtin, ConvOp, Function, Inst, Node, Op, Output, OutputKind, Scalar, Space, Stage, Ty,
};

/// Return `true` if `func` contains any [`Op::Discard`] or [`Op::Demote`] instruction.
pub(crate) fn gir_uses_kill(func: &Function) -> bool {
    fn walk(nodes: &[Node]) -> bool {
        nodes.iter().any(|n| match n {
            Node::Inst(i) => matches!(i.op, Op::Discard | Op::Demote),
            Node::If { then, els, .. } => walk(then) || walk(els),
            Node::Loop { body, .. } => walk(body),
        })
    }
    walk(&func.body)
}

/// Alias of [`gir_uses_kill`] kept for existing Tier-3 call sites.
pub(crate) fn gir_uses_kill_in_func(f: &Function) -> bool {
    gir_uses_kill(f)
}

/// Return `true` if a SPIR-V module declares `OpExecutionMode ... EarlyFragmentTests`.
pub(crate) fn spirv_has_early_fragment_tests(spv: &[u8]) -> bool {
    if spv.len() < 20 || spv.len() % 4 != 0 {
        return false;
    }
    let words: Vec<u32> = spv
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if words[0] != 0x0723_0203 {
        return false;
    }
    let mut idx = 5usize;
    while idx < words.len() {
        let w0 = words[idx];
        let wc = (w0 >> 16) as usize;
        let op = (w0 & 0xffff) as u16;
        if wc == 0 || idx + wc > words.len() {
            break;
        }
        if op == rspirv::spirv::Op::ExecutionMode as u16
            && wc >= 3
            && words[idx + 2] == rspirv::spirv::ExecutionMode::EarlyFragmentTests as u32
        {
            return true;
        }
        idx += wc;
    }
    false
}

/// Whether a shader can write memory other threads see: an image write,
/// an atomic, or an `OpStore` through a pointer into a storage buffer,
/// uniform buffer, image or physical-storage-buffer. A fragment shader
/// that does must run its depth test late unless it asks for early tests.
pub(crate) fn spirv_writes_memory(spv: &[u8]) -> bool {
    if spv.len() < 20 || spv.len() % 4 != 0 {
        return false;
    }
    let words: Vec<u32> = spv
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if words[0] != 0x0723_0203 {
        return false;
    }
    use rspirv::spirv::{Op, StorageClass as Sc};
    let shared = |sc: u32| {
        [Sc::StorageBuffer, Sc::Uniform, Sc::Image, Sc::PhysicalStorageBuffer]
            .iter()
            .any(|c| *c as u32 == sc)
    };
    let mut ptr_type_class: std::collections::HashMap<u32, u32> = Default::default();
    let mut id_class: std::collections::HashMap<u32, u32> = Default::default();
    let mut idx = 5usize;
    while idx < words.len() {
        let w0 = words[idx];
        let wc = (w0 >> 16) as usize;
        let op = w0 & 0xffff;
        if wc == 0 || idx + wc > words.len() {
            break;
        }
        let w = |i: usize| words.get(idx + i).copied().unwrap_or(0);
        if op == Op::TypePointer as u32 && wc >= 4 {
            ptr_type_class.insert(w(1), w(2));
        } else if op == Op::Variable as u32 && wc >= 4 {
            id_class.insert(w(2), w(3));
        } else if [Op::AccessChain, Op::InBoundsAccessChain, Op::PtrAccessChain, Op::CopyObject, Op::FunctionParameter]
            .iter()
            .any(|o| *o as u32 == op)
            && wc >= 3
        {
            if let Some(sc) = ptr_type_class.get(&w(1)) {
                id_class.insert(w(2), *sc);
            }
        } else if op == Op::ImageWrite as u32
            || (Op::AtomicStore as u32..=Op::AtomicXor as u32).contains(&op)
            || op == Op::AtomicFAddEXT as u32
            || op == Op::AtomicFMinEXT as u32
            || op == Op::AtomicFMaxEXT as u32
        {
            return true;
        } else if op == Op::Store as u32 && wc >= 3 && id_class.get(&w(1)).is_some_and(|sc| shared(*sc)) {
            return true;
        }
        idx += wc;
    }
    false
}

fn build_fast_clear_vs_gir(z_push_offset: u32) -> Function {
    let mut vs = Function {
        name: "atrium_fast_clear_vs".into(),
        stage: Stage::Vertex,
        inputs: vec![],
        outputs: vec![Output {
            kind: OutputKind::Position,
            ty: Ty::V(Scalar::F32, 4),
        }],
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
    let vid = vs.new_value(Ty::I32);
    let c1 = vs.new_value(Ty::I32);
    let c2 = vs.new_value(Ty::I32);
    let cz = vs.new_value(Ty::I32);
    let z_clear = vs.new_value(Ty::F32);
    let one_f = vs.new_value(Ty::F32);
    let b0 = vs.new_value(Ty::I32);
    let b1 = vs.new_value(Ty::I32);
    let xi = vs.new_value(Ty::I32);
    let yi = vs.new_value(Ty::I32);
    let xf = vs.new_value(Ty::F32);
    let yf = vs.new_value(Ty::F32);
    let x = vs.new_value(Ty::F32);
    let y = vs.new_value(Ty::F32);
    let pos = vs.new_value(Ty::V(Scalar::F32, 4));
    vs.push_bytes = z_push_offset + 4;
    vs.body.push(Node::Inst(Inst { result: Some(vid), op: Op::Builtin(Builtin::VertexIndex) }));
    vs.body.push(Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }));
    vs.body.push(Node::Inst(Inst { result: Some(c2), op: Op::Const(2) }));
    vs.body.push(Node::Inst(Inst { result: Some(cz), op: Op::Const(z_push_offset) }));
    vs.body.push(Node::Inst(Inst { result: Some(z_clear), op: Op::Load(Space::Push, cz) }));
    vs.body.push(Node::Inst(Inst { result: Some(one_f), op: Op::Const(1.0f32.to_bits()) }));
    vs.body.push(Node::Inst(Inst { result: Some(b0), op: Op::Bin(BinOp::And, vid, c1) }));
    vs.body.push(Node::Inst(Inst { result: Some(xi), op: Op::Bin(BinOp::Shl, b0, c2) }));
    vs.body.push(Node::Inst(Inst { result: Some(xf), op: Op::Conv(ConvOp::UToF, xi) }));
    vs.body.push(Node::Inst(Inst { result: Some(x), op: Op::Bin(BinOp::FSub, xf, one_f) }));
    vs.body.push(Node::Inst(Inst { result: Some(b1), op: Op::Bin(BinOp::And, vid, c2) }));
    vs.body.push(Node::Inst(Inst { result: Some(yi), op: Op::Bin(BinOp::Shl, b1, c1) }));
    vs.body.push(Node::Inst(Inst { result: Some(yf), op: Op::Conv(ConvOp::UToF, yi) }));
    vs.body.push(Node::Inst(Inst { result: Some(y), op: Op::Bin(BinOp::FSub, yf, one_f) }));
    vs.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![x, y, z_clear, one_f]) }));
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos]) }));
    vs.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    vs
}

/// Build the internal RB fast-clear vertex and fragment GIR functions:
/// 3-vertex full-screen triangle + 16-byte push-constant `vec4<f32>` clear color.
pub(crate) fn build_fast_clear_gir() -> (Function, Function) {
    let vs = build_fast_clear_vs_gir(16);

    let mut ps = Function {
        name: "atrium_fast_clear_ps".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output {
            kind: OutputKind::Location(0),
            ty: Ty::V(Scalar::F32, 4),
        }],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![],
        push_bytes: 16,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let z = ps.new_value(Ty::I32);
    let col = ps.new_value(Ty::V(Scalar::F32, 4));
    ps.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    ps.body.push(Node::Inst(Inst { result: Some(col), op: Op::Load(Space::Push, z) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![col]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    (vs, ps)
}

/// Build a compact single-target FP16 fast-clear fragment GIR (`8 B` pre-packed
/// `[rg_f16, ba_f16]` clear color at push offset `0`).
pub(crate) fn build_fast_clear_fp16_ps_gir() -> Function {
    let mut ps = Function {
        name: "atrium_fast_clear_fp16_ps".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output {
            kind: OutputKind::Location(0),
            ty: Ty::V(Scalar::I32, 2),
        }],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![],
        push_bytes: 8,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let z = ps.new_value(Ty::I32);
    let pk = ps.new_value(Ty::V(Scalar::I32, 2));
    ps.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    ps.body.push(Node::Inst(Inst { result: Some(pk), op: Op::Load(Space::Push, z) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pk]) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    ps
}

/// Build the internal MRT fast-clear vertex and fragment GIR functions
/// for `num_outputs` (`2..=4`) color targets.
pub(crate) fn build_fast_clear_mrt_gir(
    num_outputs: usize,
    fp16_mask: u8,
    single_ch_mask: u8,
) -> (Function, Function) {
    assert!((2..=4).contains(&num_outputs), "MRT fast clear expects 2..=4 outputs");
    let vs = build_fast_clear_vs_gir(0);
    let mut outputs = Vec::with_capacity(num_outputs);
    let mut push_offs = Vec::with_capacity(num_outputs);
    let mut push_off = 0u32;
    for i in 0..num_outputs {
        let bit = 1u8 << (i as u8);
        let (ty, sz) = if (fp16_mask & bit) != 0 {
            (Ty::V(Scalar::I32, 2), 8u32)
        } else if (single_ch_mask & bit) != 0 {
            (Ty::I32, 4u32)
        } else {
            (Ty::V(Scalar::F32, 4), 16u32)
        };
        outputs.push(Output {
            kind: OutputKind::Location(i as u32),
            ty,
        });
        push_offs.push((push_off, ty));
        push_off += sz;
    }
    let mut ps = Function {
        name: format!("atrium_fast_clear_mrt{num_outputs}_ps"),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs,
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![],
        push_bytes: push_off,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let mut cols = Vec::with_capacity(num_outputs);
    for (byte_off, ty) in push_offs {
        let off = ps.new_value(Ty::I32);
        let col = ps.new_value(ty);
        ps.body.push(Node::Inst(Inst { result: Some(off), op: Op::Const(byte_off) }));
        ps.body.push(Node::Inst(Inst { result: Some(col), op: Op::Load(Space::Push, off) }));
        cols.push(col);
    }
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Export(cols) }));
    ps.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    (vs, ps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_memory_writes_are_found() {
        use rspirv::binary::Assemble;
        use rspirv::spirv::*;
        let build = |class: StorageClass, store: bool| {
            let mut b = rspirv::dr::Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let fnt = b.type_function(void, vec![]);
            let f = b.type_float(32, None);
            let st = b.type_struct(vec![f]);
            let p_st = b.type_pointer(None, class, st);
            let p_f = b.type_pointer(None, class, f);
            let i = b.type_int(32, 0);
            let c0 = b.constant_bit32(i, 0);
            let one = b.constant_bit32(f, 1.0f32.to_bits());
            let var = b.variable(p_st, None, class, None);
            let m = b.begin_function(void, None, FunctionControl::NONE, fnt).unwrap();
            b.begin_block(None).unwrap();
            let ptr = b.access_chain(p_f, None, var, vec![c0]).unwrap();
            if store {
                b.store(ptr, one, None, vec![]).unwrap();
            } else {
                b.load(f, None, ptr, None, vec![]).unwrap();
            }
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Fragment, m, "main", vec![]);
            let w = b.module().assemble();
            w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()
        };
        assert!(spirv_writes_memory(&build(StorageClass::StorageBuffer, true)));
        assert!(!spirv_writes_memory(&build(StorageClass::StorageBuffer, false)));
        assert!(!spirv_writes_memory(&build(StorageClass::Private, true)));
    }
}
