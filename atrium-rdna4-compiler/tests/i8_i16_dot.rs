//! End-to-end tests for Wave 8A in `atrium-rdna4-compiler`:
//! 1. Shader Int8/Int16 + packed 1-byte / 2-byte SSBO/UBO/LDS loads/stores + conversions + bitcast
//! 2. Cooperative ZeroInitializeWorkgroupMemory prelude (alignment, zero-trip, v0 intact)
//! 3. Vertex shader SSBO AtomicIAdd + Store
//! 4. Bit-exact differential oracle for Op{S,U,SU}Dot[AccSat] executing decoded RDNA4 ISA vs GIR interp

use atrium_gir::*;
use atrium_rdna4_compiler::{compile, listing, Binary};
use atrium_rdna4_isa::{decode, Decoded};
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, MemoryModel, MemorySemantics, Scope, StorageClass,
};
use std::collections::HashMap;

fn assemble_bytes(b: rspirv::dr::Builder) -> Vec<u8> {
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn compile_spirv(spv: &[u8]) -> Binary {
    let m = atrium_spv_frontend::translate(spv).expect("frontend");
    let mut gir = atrium_gir::build::build(&m, 0).expect("gir build");
    atrium_gir::passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).expect("gir verify");
    compile(&gir).expect("rdna4 compile")
}

fn decode_all(code: &[u32]) -> Vec<Decoded> {
    let mut out = vec![];
    let mut i = 0;
    while i < code.len() {
        let d = decode(&code[i..]).unwrap_or_else(|e| panic!("decode@{i}: {e:?}\n{}", listing(code)));
        let mut n = d.words.max(1);
        let has_lit = d
            .fields
            .iter()
            .any(|(k, v)| (k.starts_with("SRC") || k.starts_with("SSRC")) && *v == 255);
        let dpp = d.words == 1 && d.fields.iter().any(|(k, v)| *k == "SRC0" && (*v == 250 || *v == 233));
        if (has_lit || dpp) && i + n < code.len() {
            n += 1;
        }
        out.push(d);
        i += n;
    }
    out
}

fn field(d: &Decoded, key: &str) -> Option<u64> {
    d.fields.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

#[test]
fn rdna4_i8_i16_packed_global_and_lds_arith_conv_bitcast() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_8bit_storage");
    b.extension("SPV_KHR_16bit_storage");
    b.capability(Capability::Shader);
    b.capability(Capability::Int8);
    b.capability(Capability::Int16);
    b.capability(Capability::StorageBuffer8BitAccess);
    b.capability(Capability::UniformAndStorageBuffer8BitAccess);
    b.capability(Capability::UniformAndStorageBuffer16BitAccess);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u8_ty = b.type_int(8, 0);
    let i8_ty = b.type_int(8, 1);
    let u16_ty = b.type_int(16, 0);
    let i16_ty = b.type_int(16, 1);
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let u8v4 = b.type_vector(u8_ty, 4);
    let i16v2 = b.type_vector(i16_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    let rarr_u8 = b.type_runtime_array(u8_ty);
    b.decorate(rarr_u8, Decoration::ArrayStride, vec![Operand::LiteralBit32(1)]);
    let ssbo_struct = b.type_struct(vec![rarr_u8]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_ssbo_u8 = b.type_pointer(None, StorageClass::StorageBuffer, u8_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let c4 = b.constant_bit32(u32_ty, 4);
    let arr_i16 = b.type_array(i16_ty, c4);
    b.decorate(arr_i16, Decoration::ArrayStride, vec![Operand::LiteralBit32(2)]);
    let ubo_struct = b.type_struct(vec![arr_i16]);
    b.decorate(ubo_struct, Decoration::Block, vec![]);
    b.member_decorate(ubo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ubo = b.type_pointer(None, StorageClass::Uniform, ubo_struct);
    let ptr_ubo_i16 = b.type_pointer(None, StorageClass::Uniform, i16_ty);
    let ubo = b.variable(ptr_ubo, None, StorageClass::Uniform, None);
    b.decorate(ubo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ubo, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let arr_wg16 = b.type_array(i16_ty, c4);
    let ptr_wg_arr16 = b.type_pointer(None, StorageClass::Workgroup, arr_wg16);
    let ptr_wg_i16 = b.type_pointer(None, StorageClass::Workgroup, i16_ty);
    let wg16 = b.variable(ptr_wg_arr16, None, StorageClass::Workgroup, None);

    let arr_wg8 = b.type_array(u8_ty, c4);
    let ptr_wg_arr8 = b.type_pointer(None, StorageClass::Workgroup, arr_wg8);
    let ptr_wg_u8 = b.type_pointer(None, StorageClass::Workgroup, u8_ty);
    let wg8 = b.variable(ptr_wg_arr8, None, StorageClass::Workgroup, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let lid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(lid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::LocalInvocationId)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c2 = b.constant_bit32(u32_ty, 2);
    let c_k8 = b.constant_bit32(i8_ty, 0xfbu32); // -5
    let c_div16 = b.constant_bit32(i16_ty, 3);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let lid = b.load(uvec3, None, lid_var, None, vec![]).unwrap();
    let lx = b.composite_extract(u32_ty, None, lid, vec![0]).unwrap();

    let p_ssbo0 = b.access_chain(ptr_ssbo_u8, None, ssbo, vec![c0, lx]).unwrap();
    let v_u8 = b.load(u8_ty, None, p_ssbo0, None, vec![]).unwrap();
    let p_wg8 = b.access_chain(ptr_wg_u8, None, wg8, vec![lx]).unwrap();
    b.store(p_wg8, v_u8, None, vec![]).unwrap();
    let wg_u8_back = b.load(u8_ty, None, p_wg8, None, vec![]).unwrap();

    let v_i8 = b.bitcast(i8_ty, None, wg_u8_back).unwrap();
    let sum_i8 = b.i_add(i8_ty, None, v_i8, c_k8).unwrap();
    let ext_i16 = b.s_convert(i16_ty, None, sum_i8).unwrap();

    let p_ubo = b.access_chain(ptr_ubo_i16, None, ubo, vec![c0, c1]).unwrap();
    let v_ubo16 = b.load(i16_ty, None, p_ubo, None, vec![]).unwrap();
    let prod16 = b.i_mul(i16_ty, None, ext_i16, v_ubo16).unwrap();
    let div16 = b.s_div(i16_ty, None, prod16, c_div16).unwrap();

    let p_wg16 = b.access_chain(ptr_wg_i16, None, wg16, vec![lx]).unwrap();
    b.store(p_wg16, div16, None, vec![]).unwrap();
    let wg_i16_back = b.load(i16_ty, None, p_wg16, None, vec![]).unwrap();

    let as_f = b.convert_s_to_f(f32_ty, None, wg_i16_back).unwrap();
    let as_u16 = b.convert_f_to_u(u16_ty, None, as_f).unwrap();
    let as_u8 = b.u_convert(u8_ty, None, as_u16).unwrap();
    let vec8 = b.composite_construct(u8v4, None, vec![wg_u8_back, as_u8, wg_u8_back, as_u8]).unwrap();
    let pk32 = b.bitcast(u32_ty, None, vec8).unwrap();
    let vec16 = b.bitcast(i16v2, None, pk32).unwrap();
    let hi16 = b.composite_extract(i16_ty, None, vec16, vec![1]).unwrap();
    let hi8 = b.u_convert(u8_ty, None, hi16).unwrap();
    let p_out = b.access_chain(ptr_ssbo_u8, None, ssbo, vec![c0, c2]).unwrap();
    b.store(p_out, hi8, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![]);
    b.execution_mode(main, ExecutionMode::LocalSize, vec![4, 1, 1]);

    let bin = compile_spirv(&assemble_bytes(b));
    let decoded = decode_all(&bin.code);
    let names: Vec<&str> = decoded.iter().map(|d| d.inst).collect();
    assert!(names.contains(&"GLOBAL_LOAD_U8"), "missing GLOBAL_LOAD_U8: {names:?}");
    assert!(names.contains(&"GLOBAL_LOAD_U16"), "missing GLOBAL_LOAD_U16: {names:?}");
    assert!(names.contains(&"GLOBAL_STORE_B8"), "missing GLOBAL_STORE_B8: {names:?}");
    assert!(names.contains(&"DS_STORE_B8"), "missing DS_STORE_B8: {names:?}");
    assert!(names.contains(&"DS_LOAD_U8"), "missing DS_LOAD_U8: {names:?}");
    assert!(names.contains(&"DS_STORE_B16"), "missing DS_STORE_B16: {names:?}");
    assert!(names.contains(&"DS_LOAD_U16"), "missing DS_LOAD_U16: {names:?}");
    assert!(names.contains(&"V_BFE_I32"), "missing V_BFE_I32: {names:?}");
}

#[test]
fn rdna4_lds_zero_init_prelude_alignment_zero_trip_and_v0_preservation() {
    let make_lds_cs = |workgroup_bytes: u32, local_size: [u32; 3]| -> Function {
        let mut f = Function {
            name: "lds_zinit".into(),
            stage: Stage::Compute,
            inputs: vec![],
            outputs: vec![],
            local_size,
            types: vec![],
            privates: vec![],
            workgroup_bytes,
            buffers: vec![(0, 0)],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        };
        let mut r = vec![];
        let c0 = f.new_value(Ty::I32);
        r.push(Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }));
        let lid = f.new_value(Ty::I32);
        r.push(Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalIndex) }));
        let sh2 = f.new_value(Ty::I32);
        r.push(Node::Inst(Inst { result: Some(sh2), op: Op::Const(2) }));
        let off = f.new_value(Ty::I32);
        r.push(Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::Shl, lid, sh2) }));
        let prev = f.new_value(Ty::I32);
        r.push(Node::Inst(Inst { result: Some(prev), op: Op::Load(Space::Workgroup, c0) }));
        r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, off, prev) }));
        r.push(Node::Inst(Inst { result: None, op: Op::Return }));
        f.body = r;
        f
    };

    // Case 1: unaligned 6 bytes -> rounds to 8 bytes; prelude precedes user code and never writes v0.
    let f1 = make_lds_cs(6, [2, 2, 1]);
    let b1 = compile(&f1).expect("compile unaligned lds");
    assert_eq!(b1.lds_bytes, 8);
    let d1 = decode_all(&b1.code);
    let names1: Vec<&str> = d1.iter().map(|d| d.inst).collect();
    let ds_store_pos = names1.iter().position(|n| *n == "DS_STORE_B32").expect("DS_STORE_B32 prelude");
    let wait_pos = names1.iter().position(|n| *n == "S_WAIT_DSCNT").expect("S_WAIT_DSCNT");
    let sig_pos = names1.iter().position(|n| *n == "S_BARRIER_SIGNAL").expect("S_BARRIER_SIGNAL");
    let bar_wait_pos = names1.iter().position(|n| *n == "S_BARRIER_WAIT").expect("S_BARRIER_WAIT");
    let user_load_pos = names1.iter().position(|n| *n == "DS_LOAD_B32").expect("user DS_LOAD_B32");
    assert!(ds_store_pos < wait_pos && wait_pos < sig_pos && sig_pos < bar_wait_pos && bar_wait_pos < user_load_pos);

    // Verify zero writes to VGPR 0 (v0) across the entire kernel!
    for inst in &d1 {
        let writes_vgpr = inst.inst.starts_with("GLOBAL_LOAD_")
            || inst.inst.starts_with("DS_LOAD_")
            || (inst.inst.starts_with("V_")
                && !inst.inst.starts_with("V_CMP_")
                && !inst.inst.starts_with("V_READ"));
        if writes_vgpr {
            if let Some(vdst) = field(inst, "VDST") {
                assert_ne!(vdst, 0, "unexpected write to v0 by {} ({:?})", inst.inst, inst.fields);
            }
        }
    }

    // Case 2: wg_threads * 4 (256) >= aligned_lds_bytes (16) -> zero-trip branch present.
    let f2 = make_lds_cs(16, [64, 1, 1]);
    let b2 = compile(&f2).expect("compile single-trip lds");
    let d2 = decode_all(&b2.code);
    let names2: Vec<&str> = d2.iter().map(|d| d.inst).collect();
    assert!(names2.contains(&"S_CBRANCH_EXECZ"), "expected zero-trip S_CBRANCH_EXECZ: {names2:?}");
    assert!(names2.contains(&"DS_STORE_B32"));
    assert!(names2.contains(&"S_BARRIER_WAIT"));

    // Case 3: lds_bytes == 0 -> no LDS zero-init prelude emitted.
    let f3 = make_lds_cs(0, [64, 1, 1]);
    let b3 = compile(&f3).expect("compile no-lds");
    let d3 = decode_all(&b3.code);
    let names3: Vec<&str> = d3.iter().map(|d| d.inst).collect();
    assert!(!names3.contains(&"S_BARRIER_SIGNAL"), "unexpected barrier when lds_bytes=0: {names3:?}");
    assert!(!names3.contains(&"DS_STORE_B32"), "unexpected DS_STORE_B32 when lds_bytes=0: {names3:?}");
}

#[test]
fn rdna4_vertex_shader_ssbo_atomic_and_store() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let fvec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let rarr_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rarr_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_struct = b.type_struct(vec![rarr_u32]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let ptr_out = b.type_pointer(None, StorageClass::Output, fvec4);
    let pos_out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(pos_out, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, MemorySemantics::empty().bits());
    let f0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let f1 = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let pos = b.constant_composite(fvec4, vec![f0, f0, f0, f1]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(ptr_u32, None, ssbo, vec![c0, c0]).unwrap();
    let prev = b.atomic_i_add(u32_ty, None, p0, c_scope, c_sem, c1).unwrap();
    let p1 = b.access_chain(ptr_u32, None, ssbo, vec![c0, c1]).unwrap();
    b.store(p1, prev, None, vec![]).unwrap();
    b.store(pos_out, pos, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Vertex, main, "main", vec![pos_out]);

    let bin = compile_spirv(&assemble_bytes(b));
    let decoded = decode_all(&bin.code);
    let names: Vec<&str> = decoded.iter().map(|d| d.inst).collect();
    assert!(names.contains(&"GLOBAL_ATOMIC_ADD_U32"), "missing VS GLOBAL_ATOMIC_ADD_U32: {names:?}");
    assert!(names.contains(&"GLOBAL_STORE_B32"), "missing VS GLOBAL_STORE_B32: {names:?}");
    assert!(names.contains(&"EXPORT"), "missing VS EXPORT: {names:?}");
}

/// Minimal single-lane RDNA4 decoded-ISA evaluator for straight-line VALU/SALU/GLOBAL dot-product kernels.
fn eval_rdna4_single_lane(code: &[u32], mem: &mut [u8]) {
    const BUF_BASE: u64 = 0x1000_0000_0000;
    let mut s = [0u32; 106];
    let mut v = [0u32; 256];
    let mut vcc_lo: u32 = 0;
    let mut exec_lo: u32 = 1;
    let scc: u32 = 0;
    s[0] = BUF_BASE as u32;
    s[1] = (BUF_BASE >> 32) as u32;

    let read_src = |code_val: u64, lit: Option<u32>, s: &[u32; 106], v: &[u32; 256], vcc: u32, exec: u32| -> u32 {
        let c = code_val as u16;
        match c {
            0..=105 => s[c as usize],
            106 => vcc,
            124 => 0,
            126 => exec,
            128..=192 => (c - 128) as u32,
            193..=208 => (192i32 - c as i32) as u32,
            255 => lit.expect("missing literal"),
            256..=511 => v[(c - 256) as usize],
            _ => panic!("unsupported src code {c}"),
        }
    };
    let write_dst = |code_val: u64, val: u32, s: &mut [u32; 106], v: &mut [u32; 256], vcc: &mut u32| {
        let c = code_val as u16;
        match c {
            0..=105 => s[c as usize] = val,
            106 => *vcc = val,
            124 => {}
            256..=511 => v[(c - 256) as usize] = val,
            _ => panic!("unsupported dst code {c}"),
        }
    };
    let sext24 = |x: u32| -> i64 { (((x as i32) << 8) >> 8) as i64 };
    let zext24 = |x: u32| -> u64 { (x & 0x00ff_ffff) as u64 };

    let mut pc = 0usize;
    while pc < code.len() {
        let d = decode(&code[pc..]).unwrap();
        let mut n = d.words.max(1);
        let has_lit = d
            .fields
            .iter()
            .any(|(k, v)| (k.starts_with("SRC") || k.starts_with("SSRC")) && *v == 255);
        let lit = if has_lit {
            let w = code[pc + n];
            n += 1;
            Some(w)
        } else {
            None
        };
        pc += n;
        let get = |k: &str| field(&d, k);
        let src0 = || get("SRC0").map(|c| read_src(c, lit, &s, &v, vcc_lo, exec_lo));
        let src1 = || {
            get("SRC1")
                .or_else(|| get("VSRC1").map(|x| x + 256))
                .map(|c| read_src(c, lit, &s, &v, vcc_lo, exec_lo))
        };
        let src2 = || get("SRC2").map(|c| read_src(c, lit, &s, &v, vcc_lo, exec_lo));

        match d.inst {
            "S_ENDPGM" => break,
            name if name.starts_with("S_WAIT_") || name == "S_NOP" => {}
            "S_MOV_B32" => {
                let val = read_src(get("SSRC0").unwrap(), lit, &s, &v, vcc_lo, exec_lo);
                let dst = get("SDST").unwrap();
                if dst == 126 {
                    exec_lo = val;
                } else {
                    write_dst(dst, val, &mut s, &mut v, &mut vcc_lo);
                }
            }
            "V_MOV_B32" => {
                let x = src0().unwrap();
                v[get("VDST").unwrap() as usize] = x;
            }
            "V_AND_B32" => {
                let r = src0().unwrap() & src1().unwrap();
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_OR_B32" => {
                let r = src0().unwrap() | src1().unwrap();
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_XOR_B32" => {
                let r = src0().unwrap() ^ src1().unwrap();
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_LSHLREV_B32" => {
                let r = src1().unwrap().wrapping_shl(src0().unwrap() & 31);
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_LSHRREV_B32" => {
                let r = src1().unwrap().wrapping_shr(src0().unwrap() & 31);
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_ASHRREV_I32" => {
                let r = ((src1().unwrap() as i32).wrapping_shr(src0().unwrap() & 31)) as u32;
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_BFE_U32" => {
                let a = src0().unwrap();
                let off = src1().unwrap() & 31;
                let w = src2().unwrap() & 31;
                let r = if w == 0 { 0 } else { (a >> off) & ((1u64 << w) - 1) as u32 };
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_BFE_I32" => {
                let a = src0().unwrap();
                let off = src1().unwrap() & 31;
                let w = src2().unwrap() & 31;
                let r = if w == 0 {
                    0
                } else {
                    let shl = 32 - w;
                    ((((a >> off) << shl) as i32) >> shl) as u32
                };
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MUL_I32_I24" => {
                let r = sext24(src0().unwrap()).wrapping_mul(sext24(src1().unwrap())) as u32;
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MUL_U32_U24" => {
                let r = zext24(src0().unwrap()).wrapping_mul(zext24(src1().unwrap())) as u32;
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MAD_I32_I24" => {
                let r = (sext24(src0().unwrap()) * sext24(src1().unwrap()) + (src2().unwrap() as i32) as i64) as u32;
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MAD_U32_U24" => {
                let r = (zext24(src0().unwrap()) * zext24(src1().unwrap()) + src2().unwrap() as u64) as u32;
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MUL_LO_U32" => {
                let r = src0().unwrap().wrapping_mul(src1().unwrap());
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MUL_HI_U32" => {
                let p = (src0().unwrap() as u64) * (src1().unwrap() as u64);
                v[get("VDST").unwrap() as usize] = (p >> 32) as u32;
            }
            "V_MUL_HI_I32" => {
                let p = (src0().unwrap() as i32 as i64) * (src1().unwrap() as i32 as i64);
                v[get("VDST").unwrap() as usize] = (p >> 32) as u32;
            }
            "V_ADD_NC_U32" => {
                let r = src0().unwrap().wrapping_add(src1().unwrap());
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_SUB_NC_U32" => {
                let r = src0().unwrap().wrapping_sub(src1().unwrap());
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_ADD_CO_U32" => {
                let sum = src0().unwrap() as u64 + src1().unwrap() as u64;
                v[get("VDST").unwrap() as usize] = sum as u32;
                write_dst(get("SDST").unwrap(), (sum >> 32) as u32, &mut s, &mut v, &mut vcc_lo);
            }
            "V_ADD_CO_CI_U32" => {
                let c = src2().unwrap() & 1;
                let sum = src0().unwrap() as u64 + src1().unwrap() as u64 + c as u64;
                v[get("VDST").unwrap() as usize] = sum as u32;
                write_dst(get("SDST").unwrap(), (sum >> 32) as u32, &mut s, &mut v, &mut vcc_lo);
            }
            "V_MIN_I32" => {
                let r = (src0().unwrap() as i32).min(src1().unwrap() as i32) as u32;
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MAX_I32" => {
                let r = (src0().unwrap() as i32).max(src1().unwrap() as i32) as u32;
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MIN_U32" => {
                let r = src0().unwrap().min(src1().unwrap());
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_MAX_U32" => {
                let r = src0().unwrap().max(src1().unwrap());
                v[get("VDST").unwrap() as usize] = r;
            }
            "V_CMP_NE_U32" | "V_CMP_LT_I32" | "V_CMP_LT_U32" => {
                let a = src0().unwrap();
                let b = src1().unwrap();
                let bit = match d.inst {
                    "V_CMP_NE_U32" => a != b,
                    "V_CMP_LT_I32" => (a as i32) < (b as i32),
                    "V_CMP_LT_U32" => a < b,
                    _ => unreachable!(),
                } as u32;
                let dst = get("VDST").unwrap_or(106);
                write_dst(dst, bit, &mut s, &mut v, &mut vcc_lo);
            }
            "V_CNDMASK_B32" => {
                let m = get("SRC2").map(|c| read_src(c, lit, &s, &v, vcc_lo, exec_lo)).unwrap_or(vcc_lo);
                let r = if (m & 1) != 0 { src1().unwrap() } else { src0().unwrap() };
                v[get("VDST").unwrap() as usize] = r;
            }
            "GLOBAL_LOAD_U8" | "GLOBAL_LOAD_U16" | "GLOBAL_LOAD_B32" | "GLOBAL_LOAD_B64" | "GLOBAL_LOAD_B128" => {
                let saddr_reg = get("SADDR").unwrap() as usize;
                let base = ((s[saddr_reg + 1] as u64) << 32) | (s[saddr_reg] as u64);
                let vaddr = v[get("VADDR").unwrap() as usize] as u64;
                let raw_ioff = get("IOFFSET").unwrap() as i32;
                let ioff = ((raw_ioff << 8) >> 8) as i64;
                let off = ((base + vaddr).wrapping_add_signed(ioff) - BUF_BASE) as usize;
                let vdst = get("VDST").unwrap() as usize;
                match d.inst {
                    "GLOBAL_LOAD_U8" => v[vdst] = mem[off] as u32,
                    "GLOBAL_LOAD_U16" => v[vdst] = u16::from_le_bytes(mem[off..off + 2].try_into().unwrap()) as u32,
                    "GLOBAL_LOAD_B32" => v[vdst] = u32::from_le_bytes(mem[off..off + 4].try_into().unwrap()),
                    "GLOBAL_LOAD_B64" => {
                        v[vdst] = u32::from_le_bytes(mem[off..off + 4].try_into().unwrap());
                        v[vdst + 1] = u32::from_le_bytes(mem[off + 4..off + 8].try_into().unwrap());
                    }
                    "GLOBAL_LOAD_B128" => {
                        for k in 0..4 {
                            v[vdst + k] = u32::from_le_bytes(mem[off + k * 4..off + k * 4 + 4].try_into().unwrap());
                        }
                    }
                    _ => unreachable!(),
                }
            }
            "GLOBAL_STORE_B8" | "GLOBAL_STORE_B16" | "GLOBAL_STORE_B32" | "GLOBAL_STORE_B64" => {
                let saddr_reg = get("SADDR").unwrap() as usize;
                let base = ((s[saddr_reg + 1] as u64) << 32) | (s[saddr_reg] as u64);
                let vaddr = v[get("VADDR").unwrap() as usize] as u64;
                let raw_ioff = get("IOFFSET").unwrap() as i32;
                let ioff = ((raw_ioff << 8) >> 8) as i64;
                let off = ((base + vaddr).wrapping_add_signed(ioff) - BUF_BASE) as usize;
                let vdata = get("VSRC").unwrap() as usize;
                match d.inst {
                    "GLOBAL_STORE_B8" => mem[off] = v[vdata] as u8,
                    "GLOBAL_STORE_B16" => mem[off..off + 2].copy_from_slice(&(v[vdata] as u16).to_le_bytes()),
                    "GLOBAL_STORE_B32" => mem[off..off + 4].copy_from_slice(&v[vdata].to_le_bytes()),
                    "GLOBAL_STORE_B64" => {
                        mem[off..off + 4].copy_from_slice(&v[vdata].to_le_bytes());
                        mem[off + 4..off + 8].copy_from_slice(&v[vdata + 1].to_le_bytes());
                    }
                    _ => unreachable!(),
                }
            }
            other => panic!("unhandled op in mini RDNA4 emulator: {other} ({:?})", d.fields),
        }
        let _ = scc;
    }
}

#[test]
fn rdna4_int_dot_matches_gir_interp_bit_exact() {
    let build_dot_fn = |packed: bool, in_ty: Ty, out_ty: Ty, kind: IntDotKind, has_acc: bool| -> Function {
        let mut f = Function {
            name: "dot_oracle".into(),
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
        let mut r = vec![];
        let c0 = f.new_value(Ty::I32);
        let c16 = f.new_value(Ty::I32);
        let c32 = f.new_value(Ty::I32);
        let c48 = f.new_value(Ty::I32);
        r.push(Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }));
        r.push(Node::Inst(Inst { result: Some(c16), op: Op::Const(16) }));
        r.push(Node::Inst(Inst { result: Some(c32), op: Op::Const(32) }));
        r.push(Node::Inst(Inst { result: Some(c48), op: Op::Const(48) }));

        let a = f.new_value(in_ty);
        let b = f.new_value(in_ty);
        r.push(Node::Inst(Inst { result: Some(a), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c0) }));
        r.push(Node::Inst(Inst { result: Some(b), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c16) }));
        let acc = if has_acc {
            let av = f.new_value(out_ty);
            r.push(Node::Inst(Inst { result: Some(av), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, c32) }));
            Some(av)
        } else {
            None
        };
        let res = f.new_value(out_ty);
        r.push(Node::Inst(Inst { result: Some(res), op: Op::IntDot { kind, a, b, acc, packed } }));
        r.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c48, res) }));
        r.push(Node::Inst(Inst { result: None, op: Op::Return }));
        f.body = r;
        f
    };

    let packed_a: [u32; 4] = [
        u32::from_le_bytes([(-128i8) as u8, 127, (-1i8) as u8, 42]),
        u32::from_le_bytes([0, 0, 0, 0]),
        u32::from_le_bytes([(-128i8) as u8; 4]),
        u32::from_le_bytes([255u8; 4]),
    ];
    let packed_b: [u32; 4] = [
        u32::from_le_bytes([255u8, 250u8, (-3i8) as u8, 10]),
        u32::from_le_bytes([127, 127, 127, 127]),
        u32::from_le_bytes([(-128i8) as u8; 4]),
        u32::from_le_bytes([255u8; 4]),
    ];

    for (packed, in_ty, out_ty, kind, has_acc, a_bytes, b_bytes, acc_bytes) in [
        // 8-bit packed into I32
        (true, Ty::I32, Ty::I32, IntDotKind::Signed, false, packed_a[0].to_le_bytes().to_vec(), packed_b[0].to_le_bytes().to_vec(), 0u64.to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I32, IntDotKind::Unsigned, false, packed_a[0].to_le_bytes().to_vec(), packed_b[0].to_le_bytes().to_vec(), 0u64.to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I32, IntDotKind::SignedUnsigned, false, packed_a[0].to_le_bytes().to_vec(), packed_b[0].to_le_bytes().to_vec(), 0u64.to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I32, IntDotKind::Signed, true, packed_a[3].to_le_bytes().to_vec(), packed_b[3].to_le_bytes().to_vec(), (i32::MAX - 10).to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I32, IntDotKind::Signed, true, packed_a[2].to_le_bytes().to_vec(), packed_b[1].to_le_bytes().to_vec(), (i32::MIN + 10).to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I32, IntDotKind::Unsigned, true, packed_a[3].to_le_bytes().to_vec(), packed_b[3].to_le_bytes().to_vec(), (u32::MAX - 10).to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I32, IntDotKind::SignedUnsigned, true, packed_a[2].to_le_bytes().to_vec(), packed_b[3].to_le_bytes().to_vec(), (i32::MIN + 100).to_le_bytes().to_vec()),
        // 8-bit unpacked vector into I8 & I16 & I64
        (false, Ty::V(Scalar::I8, 4), Ty::I8, IntDotKind::Signed, true, packed_a[0].to_le_bytes().to_vec(), packed_b[0].to_le_bytes().to_vec(), 120u32.to_le_bytes().to_vec()),
        (false, Ty::V(Scalar::I8, 4), Ty::I16, IntDotKind::Unsigned, true, packed_a[3].to_le_bytes().to_vec(), packed_b[3].to_le_bytes().to_vec(), 200u32.to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I64, IntDotKind::SignedUnsigned, true, packed_a[2].to_le_bytes().to_vec(), packed_b[3].to_le_bytes().to_vec(), (i64::MIN + 50).to_le_bytes().to_vec()),
        (true, Ty::I32, Ty::I64, IntDotKind::Unsigned, true, packed_a[3].to_le_bytes().to_vec(), packed_b[3].to_le_bytes().to_vec(), (u64::MAX - 50).to_le_bytes().to_vec()),
        // 16-bit vectors into I32 & I64
        (false, Ty::V(Scalar::I16, 2), Ty::I32, IntDotKind::Signed, true, [(-32768i16).to_le_bytes(), (-32768i16).to_le_bytes()].concat(), [(-32768i16).to_le_bytes(), (-32768i16).to_le_bytes()].concat(), 0u32.to_le_bytes().to_vec()),
        (false, Ty::V(Scalar::I16, 2), Ty::I32, IntDotKind::SignedUnsigned, true, [(-32768i16).to_le_bytes(), 100i16.to_le_bytes()].concat(), [65535u16.to_le_bytes(), 2u16.to_le_bytes()].concat(), 0u32.to_le_bytes().to_vec()),
        // 32-bit vectors into I64 (tests general 96-bit SIGNED/UNSIGNED/SIGNED_UNSIGNED + saturation!)
        (false, Ty::V(Scalar::I32, 2), Ty::I64, IntDotKind::SignedUnsigned, true, [(-0x4000_0000i32).to_le_bytes(), (-1i32).to_le_bytes()].concat(), [0xffff_ffffu32.to_le_bytes(), 0x8000_0000u32.to_le_bytes()].concat(), (i64::MIN + 1000).to_le_bytes().to_vec()),
        (false, Ty::V(Scalar::I32, 2), Ty::I64, IntDotKind::Unsigned, true, [0xffff_ffffu32.to_le_bytes(), 1u32.to_le_bytes()].concat(), [0xffff_ffffu32.to_le_bytes(), 2u32.to_le_bytes()].concat(), 0u64.to_le_bytes().to_vec()),
    ] {
        let f = build_dot_fn(packed, in_ty, out_ty, kind, has_acc);
        verify::verify(&f).expect("verify");
        let bin = compile(&f).expect("compile int dot");

        let mut init_mem = vec![0u8; 64];
        init_mem[0..a_bytes.len()].copy_from_slice(&a_bytes);
        init_mem[16..16 + b_bytes.len()].copy_from_slice(&b_bytes);
        init_mem[32..32 + acc_bytes.len()].copy_from_slice(&acc_bytes);

        let mut gir_bufs: interp::Buffers = HashMap::from([((0, 0), init_mem.clone())]);
        interp::run(&f, [1, 1, 1], &mut gir_bufs).expect("interp");

        let mut gpu_mem = init_mem;
        eval_rdna4_single_lane(&bin.code, &mut gpu_mem);

        let out_bytes = out_ty.scalar().bytes() as usize;
        assert_eq!(
            &gpu_mem[48..48 + out_bytes],
            &gir_bufs[&(0, 0)][48..48 + out_bytes],
            "RDNA4 ISA vs GIR interp mismatch for packed={packed} {in_ty}->{out_ty} {kind:?} acc={has_acc}"
        );
    }
}
