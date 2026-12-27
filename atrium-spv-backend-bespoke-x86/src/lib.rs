//! Bespoke x86_64 backend for atrium-spv tier-2.
//!
//! The x86 twin of `atrium-spv-backend-bespoke` (arm64): atrium-spv-ir
//! straight to x86-64-v3 machine code, with no Cranelift in the middle. The
//! plan, and the reasons for each choice below, are in
//! `docs/spec/tier2-bespoke-x86.md`.
//!
//! * **Encoder.** iced-x86's `code_asm`. It is a full x86-64 assembler with
//!   labels and branch relaxation, so this crate does instruction selection
//!   and register allocation only. Every emitted function is decoded again
//!   in debug builds (see [`roundtrip_check`]).
//! * **ISA.** x86-64-v3: scalar float uses the 3-operand VEX forms (`vaddss`,
//!   `vfmadd213ss`, `vroundss`), so no copies are needed to keep a source
//!   alive, and there are no SSE/AVX transition stalls. All XMM use is
//!   128-bit, so the upper halves are never dirty and no `vzeroupper` is
//!   needed.
//! * **ABI.** SysV AMD64 with the loader's signatures
//!   (`atrium_spv_loader::{FsMain, ...}`).
//! * **Never silently wrong.** Anything outside the supported subset returns
//!   [`BackendError::Unsupported`], and `atrium-spv-compile` then uses
//!   Cranelift for that shader.
//!
//! # Pipeline
//!
//! 1. [`vcode`]: IR → VCode, x86-shaped instructions over virtual registers,
//!    one per vector lane; phis become edge copies.
//! 2. [`regalloc`]: block liveness, live intervals, linear scan with spill
//!    slots over the XMM and GPR files.
//! 3. [`emit`]: VCode + allocation → machine code via iced-x86.
//!
//! # Supported so far (phases 1-7)
//!
//! Fragment, vertex and compute shaders with any control flow (branches,
//! switch, loops, phis):
//! f32 math (+ - * /, fma, neg, abs, min, max, sqrt, floor/ceil/trunc, dot),
//! i32/u32 math (+ - *, div/mod with safe zero and overflow cases, bitwise,
//! shifts, neg, not, clz), integer and float compares, select, int↔float
//! conversions (saturating), bitcasts, vector construct/extract/insert/
//! shuffle, matrix × vector, every builtin and variable routing the
//! Cranelift backend has, local arrays and dynamic indexing, SSBOs,
//! workgroup memory, atomics and barriers, and the image ops: sampling
//! (implicit/explicit lod, array, cube, dref), gather, fetch, size queries,
//! storage-image read/write and texel pointers, and derivatives. Image ops
//! and derivatives are calls to the runtime's helpers through the
//! uniforms table; arguments go straight to their ABI registers as one
//! parallel move (cycles broken with xchg or a scratch XMM).
//!
//! Fragment shaders in the span subset also get `atrium_fs_main_span`
//! ([`span`]). PackHalf2x16/UnpackHalf2x16 copy Cranelift's integer sequence
//! rather than F16C, so NaN payloads agree. f32 vectors also get packed
//! forms (lane-wise arithmetic, fma, neg/abs/sqrt/rounding, dot, matrix ×
//! vector), and float constants are read from a constant pool placed after
//! each function's code. Not yet: f64.

mod emit;
mod regalloc;
mod span;
mod vcode;

use atrium_spv_ir::{Function, Module, ShaderStage};
use thiserror::Error;

/// What went wrong compiling a module.
#[derive(Debug, Error)]
pub enum BackendError {
    /// The IR uses an opcode or shape this backend doesn't support yet.
    /// The driver falls back to Cranelift.
    #[error("bespoke-x86 backend doesn't support: {0}")]
    Unsupported(String),
    /// Anything else (encoder failure, internal invariant violation).
    #[error("internal error: {0}")]
    Internal(String),
}

fn unsupported<T>(msg: impl Into<String>) -> Result<T, BackendError> {
    Err(BackendError::Unsupported(msg.into()))
}

/// Target the produced object file is for. The machine code is identical
/// for both; only the object format's OS ABI differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// FreeBSD/amd64.
    X86_64FreeBSD,
    /// Linux/x86_64 (the R9700 box, CI).
    X86_64Linux,
}

impl Target {
    /// The host target. Non-FreeBSD hosts get `X86_64Linux`.
    pub fn host() -> Self {
        if cfg!(target_os = "freebsd") { Target::X86_64FreeBSD } else { Target::X86_64Linux }
    }
}

/// Result of [`compile`], field-for-field like the other backends'.
#[derive(Debug, Clone)]
pub struct CompileOutput {
    /// ELF object bytes, ready for `cc -shared`.
    pub object: Vec<u8>,
    /// PC-map sidecar (atrium-spv-pcmap v1).
    pub pcmap: Vec<u8>,
}

/// Result of [`compile_blob`].
#[derive(Debug, Clone)]
pub struct BlobOutput {
    /// Serialised `atrium-spv-blob` container (flat PIC code + entries).
    pub blob: Vec<u8>,
    /// PC-map sidecar (atrium-spv-pcmap v1).
    pub pcmap: Vec<u8>,
}

/// Compile a module to an ELF object with exported `atrium_*_main` symbols.
pub fn compile(module: &Module, _target: Target) -> Result<CompileOutput, BackendError> {
    let mut obj = object::write::Object::new(
        object::BinaryFormat::Elf,
        object::Architecture::X86_64,
        object::Endianness::Little,
    );
    let text = obj.section_id(object::write::StandardSection::Text);
    // Non-executable stack marker, so linking the object doesn't
    // make the whole shared library ask for an executable stack.
    obj.add_section(Vec::new(), b".note.GNU-stack".to_vec(), object::SectionKind::Elf(object::elf::SHT_PROGBITS));
    let mut pcmap = atrium_spv_pcmap::Builder::new();
    for func in &module.functions {
        let (mut body, pcs) = emit_function(func)?;
        let main_len = body.len();
        let span_at = with_span_thunk(func, &mut body)?;
        let sym = obj.add_symbol(object::write::Symbol {
            name: exported_symbol_name(func).into_bytes(),
            value: 0,
            size: main_len as u64,
            kind: object::SymbolKind::Text,
            scope: object::SymbolScope::Dynamic,
            weak: false,
            section: object::write::SymbolSection::Section(text),
            flags: object::SymbolFlags::None,
        });
        let off = obj.add_symbol_data(sym, text, &body, 16);
        if let Some(at) = span_at {
            obj.add_symbol(object::write::Symbol {
                name: format!("{}_span", exported_symbol_name(func)).into_bytes(),
                value: off + at as u64,
                size: (body.len() - at) as u64,
                kind: object::SymbolKind::Text,
                scope: object::SymbolScope::Dynamic,
                weak: false,
                section: object::write::SymbolSection::Section(text),
                flags: object::SymbolFlags::None,
            });
        }
        for (rel, spirv) in pcs {
            pcmap.push(off as u32 + rel, spirv);
        }
    }
    let object = obj
        .write()
        .map_err(|e| BackendError::Internal(format!("object write: {e}")))?;
    Ok(CompileOutput { object, pcmap: pcmap.finish_to_bytes() })
}

/// Compile a module straight to a flat executable blob (no ELF, no linker).
pub fn compile_blob(module: &Module, _target: Target) -> Result<BlobOutput, BackendError> {
    let mut code: Vec<u8> = Vec::new();
    let mut pcmap = atrium_spv_pcmap::Builder::new();
    let mut entries = atrium_spv_blob::EntryOffsets::default();
    for func in &module.functions {
        // 16-byte align each entry (int3 padding).
        while code.len() % 16 != 0 {
            code.push(0xCC);
        }
        let (mut body, pcs) = emit_function(func)?;
        let span_at = with_span_thunk(func, &mut body)?;
        let off = code.len() as u32;
        if let Some(at) = span_at {
            entries.fs_span = Some(off + at as u32);
        }
        for (rel, spirv) in pcs {
            pcmap.push(off + rel, spirv);
        }
        match func.stage {
            ShaderStage::Vertex => entries.vs = Some(off),
            ShaderStage::Fragment => entries.fs = Some(off),
            ShaderStage::Compute => entries.cs = Some(off),
            other => return Err(BackendError::Unsupported(format!("shader stage {other:?} not supported on x86"))),
        }
        code.extend_from_slice(&body);
    }
    let blob = atrium_spv_blob::ShaderBlob { arch: atrium_spv_blob::ARCH_X86_64, code, entries };
    Ok(BlobOutput { blob: blob.to_bytes(), pcmap: pcmap.finish_to_bytes() })
}

/// Append the fragment span thunk (16-byte aligned, int3 padding) to a
/// function body when the shader is in the span subset. Returns its
/// offset in the body.
fn with_span_thunk(func: &Function, body: &mut Vec<u8>) -> Result<Option<usize>, BackendError> {
    let at = body.len().next_multiple_of(16);
    let Some(thunk) = span::thunk(func, at as u64)? else { return Ok(None) };
    body.resize(at, 0xCC);
    if cfg!(debug_assertions) {
        roundtrip_check(&thunk)?;
    }
    body.extend_from_slice(&thunk);
    Ok(Some(at))
}

fn exported_symbol_name(func: &Function) -> String {
    match func.stage {
        ShaderStage::Vertex => "atrium_vs_main".to_string(),
        ShaderStage::Fragment => "atrium_fs_main".to_string(),
        ShaderStage::Compute => "atrium_cs_main".to_string(),
        _ => format!("atrium_{:?}_main", func.stage),
    }
}

// ── Function emission ─────────────────────────────────────────────────────

/// Lower one function. Returns its machine code and the PC-map entries
/// `(body offset, SPIR-V offset)`.
fn emit_function(func: &Function) -> Result<(Vec<u8>, Vec<(u32, u32)>), BackendError> {
    if func.sample_mask_output.is_some() {
        // There is no argument for it: the store would land in colour output 0.
        return Err(BackendError::Unsupported("gl_SampleMask output".into()));
    }
    let mut vc = vcode::lower(func)?;
    vcode::thread_jumps(&mut vc);
    vcode::fold_immediates(&mut vc);
    vcode::dce(&mut vc);
    vcode::sink_compares(&mut vc);
    let al = regalloc::allocate(&vc);
    let (code, pcs, code_len) = emit::emit(&vc, &al)?;
    if cfg!(debug_assertions) {
        roundtrip_check(&code[..code_len])?;
    }
    if std::env::var_os("ATRIUM_SPV_X86_DUMP").is_some() {
        eprintln!(
            "bespoke-x86 {} ({code_len} bytes + {} pool):\n{}",
            func.name,
            code.len() - code_len,
            disassemble(&code[..code_len])
        );
    }
    Ok((code, pcs))
}

/// Intel-syntax listing of `code`, for `ATRIUM_SPV_X86_DUMP=1`.
pub fn disassemble(code: &[u8]) -> String {
    use iced_x86::Formatter;
    let mut d = iced_x86::Decoder::with_ip(64, code, 0, iced_x86::DecoderOptions::NONE);
    let mut f = iced_x86::IntelFormatter::new();
    let mut out = String::new();
    while d.can_decode() {
        let ins = d.decode();
        let mut s = String::new();
        f.format(&ins, &mut s);
        out.push_str(&format!("  {:4x}  {s}\n", ins.ip()));
    }
    out
}

/// Decode `code` again and require every byte to form a valid instruction.
/// Catches encoder misuse (an operand combination iced accepted but that
/// means something else) before the code ever runs.
pub fn roundtrip_check(code: &[u8]) -> Result<(), BackendError> {
    let mut d = iced_x86::Decoder::new(64, code, iced_x86::DecoderOptions::NONE);
    while d.can_decode() {
        let ins = d.decode();
        if ins.is_invalid() {
            return Err(BackendError::Internal(format!(
                "round-trip decode failed at offset {:#x}",
                d.position() - ins.len()
            )));
        }
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    #[test]
    fn barrier_slot_matches_runtime() {
        assert_eq!(
            crate::vcode::IMG_TABLE_BARRIER_OFFSET as usize,
            atrium_spv_runtime::IMG_TABLE_BARRIER_OFFSET
        );
        assert_eq!(crate::vcode::IMG_TABLE_DESC_BASE as usize, atrium_spv_runtime::IMG_TABLE_DESC_BASE);
        assert_eq!(crate::vcode::TEX_DESC_IMPLICIT_LOD as usize, atrium_spv_runtime::TEX_DESC_IMPLICIT_LOD_OFFSET);
        assert_eq!(crate::vcode::SSBO_DESC_BYTES as usize, atrium_spv_runtime::SSBO_DESC_BYTES);
        assert_eq!(crate::vcode::SSBO_SINK_OFFSET, atrium_spv_runtime::SSBO_SINK_OFFSET);
        assert_eq!(
            crate::vcode::SSBO_NUM_WORKGROUPS_OFFSET,
            atrium_spv_runtime::SSBO_SINK_OFFSET + 8
        );
    }

    #[test]
    fn num_workgroups_compiles_blob_and_rejects_non_compute() {
        use std::collections::HashMap;
        use atrium_spv_ir::{
            Block, BlockId, BlockKind, BuiltinKind, EntryPoint, Function, Inst, Module, Op,
            ShaderStage, StorageClass, Type, Value, ValueId, VecElement,
        };
        let make = |stage: ShaderStage| {
            let mut insts = Vec::new();
            let nwg = Value { id: ValueId(1), ty: Type::Vec3(VecElement::U32) };
            insts.push(Inst {
                op: Op::LoadBuiltin(BuiltinKind::NumWorkgroups),
                result: Some(nwg.clone()),
                source_spirv_offset: 0,
            });
            for idx in 0..3u32 {
                let lane = Value { id: ValueId(2 + idx), ty: Type::U32 };
                insts.push(Inst {
                    op: Op::VectorExtract { vector: nwg.clone(), index: idx },
                    result: Some(lane.clone()),
                    source_spirv_offset: 0,
                });
                if stage == ShaderStage::Compute {
                    let ptr = Value {
                        id: ValueId(10 + idx),
                        ty: Type::Pointer(StorageClass::StorageBuffer, Box::new(Type::U32)),
                    };
                    insts.push(Inst {
                        op: Op::AccessChain {
                            base: Value {
                                id: ValueId(100),
                                ty: Type::Pointer(StorageClass::StorageBuffer, Box::new(Type::U32)),
                            },
                            byte_offset: idx * 4,
                        },
                        result: Some(ptr.clone()),
                        source_spirv_offset: 0,
                    });
                    insts.push(Inst {
                        op: Op::Store { ptr, value: lane },
                        result: None,
                        source_spirv_offset: 0,
                    });
                }
            }
            insts.push(Inst { op: Op::Return, result: None, source_spirv_offset: 0 });
            let entry_block = BlockId(0);
            let mut blocks = HashMap::new();
            blocks.insert(entry_block, Block { id: entry_block, kind: BlockKind::Linear, insts });
            let mut ssbo_bindings = HashMap::new();
            if stage == ShaderStage::Compute {
                ssbo_bindings.insert(100, (0, 0));
            }
            Module {
                functions: vec![Function {
                    name: "main".to_string(),
                    stage,
                    params: Vec::new(),
                    return_type: Type::Void,
                    entry_block,
                    blocks,
                    local_size: None,
                    ssbo_bindings,
                    workgroup_size: 0,
                    workgroup_var_offset: HashMap::new(),
                    output_varying_byte_offset: HashMap::new(),
                    input_varying_byte_offset: HashMap::new(),
                    frag_depth_output: None,
                    sample_mask_output: None,
                    ubo_bindings: HashMap::new(),
                    varying_output_bytes: 0,
                    scratch_bytes: 0,
                    descriptor_arrays: Vec::new(),
                }],
                entry_points: vec![EntryPoint { stage, function_index: 0, name: "main".to_string() }],
                uniforms: Vec::new(),
                push_constants_size: 0,
                vertex_inputs: Vec::new(),
                varyings: Vec::new(),
            }
        };

        let cs = make(ShaderStage::Compute);
        for target in [super::Target::X86_64FreeBSD, super::Target::X86_64Linux] {
            let out = super::compile_blob(&cs, target).expect("compute compile_blob");
            assert!(!out.blob.is_empty());
        }
        for stage in [ShaderStage::Vertex, ShaderStage::Fragment] {
            let m = make(stage);
            for target in [super::Target::X86_64FreeBSD, super::Target::X86_64Linux] {
                assert!(matches!(
                    super::compile(&m, target),
                    Err(super::BackendError::Unsupported(_))
                ));
            }
        }
    }

    #[test]
    fn image_sample_dref_rejects_non_2d_images() {
        use std::collections::HashMap;
        use atrium_spv_ir::{
            Block, BlockId, BlockKind, EntryPoint, FloatKind, Function, ImageDimensionality, Inst,
            Module, Op, ShaderStage, Type, Value, ValueId, VecElement,
        };

        for dim in [ImageDimensionality::Dim2DArray, ImageDimensionality::Cube] {
            let sampled_image = Value { id: ValueId(1), ty: Type::SampledImage(dim) };
            let coord = Value { id: ValueId(2), ty: Type::Vec3(VecElement::F32) };
            let dref = Value { id: ValueId(3), ty: Type::F32 };
            let res = Value { id: ValueId(4), ty: Type::F32 };
            let f_zero = Value { id: ValueId(5), ty: Type::F32 };
            let insts = vec![
                Inst {
                    op: Op::ImageHandle { set: 0, binding: 0 },
                    result: Some(sampled_image.clone()),
                    source_spirv_offset: 0,
                },
                Inst {
                    op: Op::ConstFloat { value: 0.0, kind: FloatKind::F32 },
                    result: Some(f_zero.clone()),
                    source_spirv_offset: 0,
                },
                Inst {
                    op: Op::ConstVec(vec![f_zero.clone(), f_zero.clone(), f_zero.clone()]),
                    result: Some(coord.clone()),
                    source_spirv_offset: 0,
                },
                Inst {
                    op: Op::ConstFloat { value: 0.0, kind: FloatKind::F32 },
                    result: Some(dref.clone()),
                    source_spirv_offset: 0,
                },
                Inst {
                    op: Op::ImageSampleDref { sampled_image, coord, dref },
                    result: Some(res),
                    source_spirv_offset: 0,
                },
                Inst { op: Op::Return, result: None, source_spirv_offset: 0 },
            ];
            let entry_block = BlockId(0);
            let mut blocks = HashMap::new();
            blocks.insert(entry_block, Block { id: entry_block, kind: BlockKind::Linear, insts });
            let m = Module {
                functions: vec![Function {
                    name: "main".to_string(),
                    stage: ShaderStage::Fragment,
                    params: Vec::new(),
                    return_type: Type::Void,
                    entry_block,
                    blocks,
                    local_size: None,
                    ssbo_bindings: HashMap::new(),
                    workgroup_size: 0,
                    workgroup_var_offset: HashMap::new(),
                    output_varying_byte_offset: HashMap::new(),
                    input_varying_byte_offset: HashMap::new(),
                    frag_depth_output: None,
                    sample_mask_output: None,
                    ubo_bindings: HashMap::new(),
                    varying_output_bytes: 0,
                    scratch_bytes: 0,
                    descriptor_arrays: Vec::new(),
                }],
                entry_points: vec![EntryPoint { stage: ShaderStage::Fragment, function_index: 0, name: "main".to_string() }],
                uniforms: Vec::new(),
                push_constants_size: 0,
                vertex_inputs: Vec::new(),
                varyings: Vec::new(),
            };
            for target in [super::Target::X86_64FreeBSD, super::Target::X86_64Linux] {
                assert!(
                    matches!(super::compile(&m, target), Err(super::BackendError::Unsupported(_))),
                    "dim {dim:?} should fail closed on {target:?}"
                );
            }
        }
    }

    #[test]
    fn draw_index_compiles_in_vertex_and_indexed_ops_return_unsupported() {
        use std::collections::HashMap;
        use atrium_spv_ir::{
            Block, BlockId, BlockKind, BuiltinKind, EntryPoint, Function, Inst, IntKind, Module,
            Op, ShaderStage, Type, Value, ValueId,
        };

        let di = Value { id: ValueId(1), ty: Type::I32 };
        let entry_block = BlockId(0);
        let mut blocks = HashMap::new();
        blocks.insert(
            entry_block,
            Block {
                id: entry_block,
                kind: BlockKind::Linear,
                insts: vec![
                    Inst { op: Op::LoadBuiltin(BuiltinKind::DrawIndex), result: Some(di), source_spirv_offset: 0 },
                    Inst { op: Op::Return, result: None, source_spirv_offset: 0 },
                ],
            },
        );
        let mut m = Module {
            functions: vec![Function {
                name: "main".to_string(),
                stage: ShaderStage::Vertex,
                params: Vec::new(),
                return_type: Type::Void,
                entry_block,
                blocks,
                local_size: None,
                ssbo_bindings: HashMap::new(),
                workgroup_size: 0,
                workgroup_var_offset: HashMap::new(),
                output_varying_byte_offset: HashMap::new(),
                input_varying_byte_offset: HashMap::new(),
                frag_depth_output: None,
                sample_mask_output: None,
                ubo_bindings: HashMap::new(),
                varying_output_bytes: 0,
                scratch_bytes: 0,
                descriptor_arrays: Vec::new(),
            }],
            entry_points: vec![EntryPoint { stage: ShaderStage::Vertex, function_index: 0, name: "main".to_string() }],
            uniforms: Vec::new(),
            push_constants_size: 0,
            vertex_inputs: Vec::new(),
            varyings: Vec::new(),
        };
        assert!(super::compile(&m, super::Target::X86_64FreeBSD).is_ok());

        let idx = Value { id: ValueId(2), ty: Type::U32 };
        let r = Value { id: ValueId(3), ty: Type::U32 };
        m.functions[0].blocks.get_mut(&entry_block).unwrap().insts = vec![
            Inst { op: Op::ConstInt { value: 0, kind: IntKind::U32 }, result: Some(idx.clone()), source_spirv_offset: 0 },
            Inst {
                op: Op::LoadIndexed { set: 0, binding: 0, array_index: idx.clone(), non_uniform: false, offset: idx },
                result: Some(r),
                source_spirv_offset: 0,
            },
            Inst { op: Op::Return, result: None, source_spirv_offset: 0 },
        ];
        assert!(matches!(
            super::compile(&m, super::Target::X86_64FreeBSD),
            Err(super::BackendError::Unsupported(_))
        ));
    }

    #[test]
    fn rejects_msaa_image_fetch_without_sample() {
        use std::collections::HashMap;
        use atrium_spv_ir::{
            Block, BlockId, BlockKind, EntryPoint, Function, ImageDimensionality, Inst, IntKind,
            Module, Op, ShaderStage, Type, Value, ValueId, VecElement,
        };

        let img = Value { id: ValueId(1), ty: Type::Image(ImageDimensionality::Dim2DMS) };
        let c_zero = Value { id: ValueId(2), ty: Type::I32 };
        let coord = Value { id: ValueId(3), ty: Type::Vec2(VecElement::I32) };
        let tex = Value { id: ValueId(4), ty: Type::Vec4(VecElement::F32) };
        let entry_block = BlockId(0);
        let mut blocks = HashMap::new();
        blocks.insert(
            entry_block,
            Block {
                id: entry_block,
                kind: BlockKind::Linear,
                insts: vec![
                    Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(img.clone()), source_spirv_offset: 0 },
                    Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(c_zero.clone()), source_spirv_offset: 0 },
                    Inst { op: Op::ConstVec(vec![c_zero.clone(), c_zero]), result: Some(coord.clone()), source_spirv_offset: 0 },
                    Inst { op: Op::ImageFetch { image: img, coord, lod: None, sample: None }, result: Some(tex), source_spirv_offset: 0 },
                    Inst { op: Op::Return, result: None, source_spirv_offset: 0 },
                ],
            },
        );
        let m = Module {
            functions: vec![Function {
                name: "main".to_string(),
                stage: ShaderStage::Fragment,
                params: Vec::new(),
                return_type: Type::Void,
                entry_block,
                blocks,
                local_size: None,
                ssbo_bindings: HashMap::new(),
                workgroup_size: 0,
                workgroup_var_offset: HashMap::new(),
                output_varying_byte_offset: HashMap::new(),
                input_varying_byte_offset: HashMap::new(),
                frag_depth_output: None,
                sample_mask_output: None,
                ubo_bindings: HashMap::new(),
                varying_output_bytes: 0,
                scratch_bytes: 0,
                descriptor_arrays: Vec::new(),
            }],
            entry_points: vec![EntryPoint { stage: ShaderStage::Fragment, function_index: 0, name: "main".to_string() }],
            uniforms: Vec::new(),
            push_constants_size: 0,
            vertex_inputs: Vec::new(),
            varyings: Vec::new(),
        };
        assert!(matches!(
            super::compile(&m, super::Target::X86_64FreeBSD),
            Err(super::BackendError::Unsupported(_))
        ));
    }

    #[test]
    fn rejects_sub32_ints_and_int_dot_cleanly() {
        use std::collections::HashMap;
        use atrium_spv_ir::{
            Block, BlockId, BlockKind, EntryPoint, Function, Inst, IntDotKind, IntKind, Module,
            Op, ShaderStage, Type, Value, ValueId,
        };

        let make_mod = |insts: Vec<Inst>| {
            let entry_block = BlockId(0);
            let mut blocks = HashMap::new();
            blocks.insert(entry_block, Block { id: entry_block, kind: BlockKind::Linear, insts });
            Module {
                functions: vec![Function {
                    name: "main".to_string(),
                    stage: ShaderStage::Compute,
                    params: Vec::new(),
                    return_type: Type::Void,
                    entry_block,
                    blocks,
                    local_size: Some((1, 1, 1)),
                    ssbo_bindings: HashMap::new(),
                    workgroup_size: 0,
                    workgroup_var_offset: HashMap::new(),
                    output_varying_byte_offset: HashMap::new(),
                    input_varying_byte_offset: HashMap::new(),
                    frag_depth_output: None,
                    sample_mask_output: None,
                    ubo_bindings: HashMap::new(),
                    varying_output_bytes: 0,
                    scratch_bytes: 0,
                    descriptor_arrays: Vec::new(),
                }],
                entry_points: vec![EntryPoint { stage: ShaderStage::Compute, function_index: 0, name: "main".to_string() }],
                uniforms: Vec::new(),
                push_constants_size: 0,
                vertex_inputs: Vec::new(),
                varyings: Vec::new(),
            }
        };

        let c8 = Value { id: ValueId(1), ty: Type::I8 };
        let c16 = Value { id: ValueId(2), ty: Type::U16 };
        let c32a = Value { id: ValueId(3), ty: Type::I32 };
        let c32b = Value { id: ValueId(4), ty: Type::I32 };
        let dot_res = Value { id: ValueId(5), ty: Type::I32 };
        let ret = Inst { op: Op::Return, result: None, source_spirv_offset: 0 };

        for insts in [
            vec![
                Inst { op: Op::ConstInt { value: 7, kind: IntKind::I8 }, result: Some(c8), source_spirv_offset: 0 },
                ret.clone(),
            ],
            vec![
                Inst { op: Op::ConstInt { value: 9, kind: IntKind::U16 }, result: Some(c16), source_spirv_offset: 0 },
                ret.clone(),
            ],
            vec![
                Inst { op: Op::ConstInt { value: 0x0102_0304, kind: IntKind::I32 }, result: Some(c32a.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0x0506_0708, kind: IntKind::I32 }, result: Some(c32b.clone()), source_spirv_offset: 0 },
                Inst {
                    op: Op::IntDot { kind: IntDotKind::Signed, a: c32a, b: c32b, acc: None, packed: true },
                    result: Some(dot_res),
                    source_spirv_offset: 0,
                },
                ret,
            ],
        ] {
            let m = make_mod(insts);
            assert!(matches!(
                super::compile(&m, super::Target::X86_64FreeBSD),
                Err(super::BackendError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn rejects_view_index_and_subpass_data_cleanly() {
        use std::collections::HashMap;
        use atrium_spv_ir::{
            Block, BlockId, BlockKind, BuiltinKind, EntryPoint, Function, ImageDimensionality,
            Inst, IntKind, Module, Op, ShaderStage, Type, Value, ValueId, VecElement,
        };
        let make_stage = |stage: ShaderStage, insts: Vec<Inst>| Module {
            functions: vec![Function {
                name: "main".into(),
                stage,
                params: vec![],
                return_type: Type::Void,
                entry_block: BlockId(0),
                blocks: HashMap::from([(BlockId(0), Block { id: BlockId(0), kind: BlockKind::Linear, insts })]),
                local_size: (stage == ShaderStage::Compute).then_some((1, 1, 1)),
                ssbo_bindings: HashMap::new(),
                workgroup_size: 0,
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
            entry_points: vec![EntryPoint { stage, function_index: 0, name: "main".into() }],
            uniforms: vec![],
            push_constants_size: 0,
            vertex_inputs: vec![],
            varyings: vec![],
        };
        let ret = Inst { op: Op::Return, result: None, source_spirv_offset: 0 };
        let vi = Value { id: ValueId(1), ty: Type::I32 };
        let img = Value { id: ValueId(2), ty: Type::Image(ImageDimensionality::SubpassData) };
        let img_ms = Value { id: ValueId(2), ty: Type::Image(ImageDimensionality::SubpassDataMs) };
        let z = Value { id: ValueId(3), ty: Type::I32 };
        let coord = Value { id: ValueId(4), ty: Type::Vec2(VecElement::I32) };
        let tex = Value { id: ValueId(5), ty: Type::Vec4(VecElement::F32) };
        let qsize = Value { id: ValueId(6), ty: Type::Vec2(VecElement::U32) };
        let ptr_texel = Value { id: ValueId(7), ty: Type::Pointer(atrium_spv_ir::StorageClass::Image, Box::new(Type::F32)) };
        let mut cases = vec![
            make_stage(ShaderStage::Fragment, vec![Inst { op: Op::LoadBuiltin(BuiltinKind::ViewIndex), result: Some(vi), source_spirv_offset: 0 }, ret.clone()]),
        ];
        for sub in [img, img_ms] {
            cases.push(make_stage(ShaderStage::Fragment, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![z.clone(), z.clone()]), result: Some(coord.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageRead { image: sub.clone(), coord: coord.clone() }, result: Some(tex.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_stage(ShaderStage::Fragment, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![z.clone(), z.clone()]), result: Some(coord.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageFetch { image: sub.clone(), coord: coord.clone(), lod: None, sample: None }, result: Some(tex.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_stage(ShaderStage::Fragment, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::SampledImageQuerySizeLod { image: sub.clone(), lod: z.clone() }, result: Some(qsize.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_stage(ShaderStage::Compute, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageQuerySize(sub.clone()), result: Some(qsize.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_stage(ShaderStage::Compute, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![z.clone(), z.clone()]), result: Some(coord.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageTexelPointer { image: sub, coord: coord.clone() }, result: Some(ptr_texel.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
        }
        for m in cases {
            assert!(matches!(
                super::compile(&m, super::Target::X86_64FreeBSD),
                Err(super::BackendError::Unsupported(_))
            ));
        }
    }
}
