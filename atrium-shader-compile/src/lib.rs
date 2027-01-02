//! Pure-Rust SPIR-V -> GIR -> RDNA2/RDNA4 shader compilation library and
//! Ludus AOT archive builder (`#![forbid(unsafe_code)]`).
//!
//! Translates bounded `CompileRequest` messages into validated `CompiledShader`
//! binaries + `ShaderManifest` metadata, preserving `abi.gfx10`,
//! `abi.descriptor_table`, and all seven fragment-stage hardware flags so the
//! native GPU executor never links or invokes a SPIR-V/GIR parser.

#![forbid(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::HashMap;
use std::path::Path;

use atrium_gir::{DescriptorArrayKind, Interp, Node, Op, OutputKind, Scalar, Space, Stage};
use atrium_gpu_native_proto::{
    compute_code_sha256, spirv_words_sha256, vertex_attrs_for_pipeline, vertex_layout_hash,
    AotArchive, AotEntry, CompileRequest, CompiledShader, DescArrayDecl, DescArrayKind, ShaderAbi,
    ShaderManifest, ShaderStage, ShaderTarget, SystemShaderId, VaryingInterp, VertexAttrDesc,
    DEFAULT_MRT_REMAP, MAX_SPIRV_BYTES,
};
use atrium_rdna4_compiler::vertex_fetch::{self, VertexAttribute};
use atrium_rdna4_compiler::{Binary, Options as CompilerOptions, Target};

/// Lean MRT remap keeping only logical location 0 (`colour`) at physical MRT 0.
pub const MRT_REMAP_COLOUR: [u8; 4] = [0, 0xff, 0xff, 0xff];
/// Lean MRT remap keeping only logical location 1 (`shown`) at physical MRT 0.
pub const MRT_REMAP_SHOWN: [u8; 4] = [0xff, 0, 0xff, 0xff];

/// Compile one validated `CompileRequest` into a validated `CompiledShader`.
pub fn compile_request(req: &CompileRequest) -> Result<CompiledShader, String> {
    req.validate().map_err(|e| format!("invalid compile request: {e}"))?;

    let source_spirv_sha256 = spirv_words_sha256(&req.spirv_words);
    let early_fragment_tests = if req.stage == ShaderStage::Fragment {
        spirv_has_early_fragment_tests(&req.spirv_words)
    } else {
        false
    };

    let mut spirv_bytes = Vec::with_capacity(req.spirv_words.len().saturating_mul(4));
    for &w in &req.spirv_words {
        spirv_bytes.extend_from_slice(&w.to_le_bytes());
    }

    // Untrusted SPIR-V translation runs under catch_unwind so any unexpected
    // frontend panic becomes a clean Err rather than aborting the jail.
    let spv_opts = atrium_spv_frontend::Options {
        spec_overrides: HashMap::new(),
        native_subgroups: true,
        builtin_blocks: true,
    };
    let module = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atrium_spv_frontend::translate_with_options(&spirv_bytes, &spv_opts)
    }))
    .map_err(|_| "SPIR-V frontend panicked on untrusted input".to_string())?
    .map_err(|e| format!("SPIR-V frontend error: {e:?}"))?;

    if module.entry_points.is_empty() {
        return Err("SPIR-V module has no entry points".to_string());
    }

    let mut func = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atrium_gir::build::build(&module, 0)
    }))
    .map_err(|_| "GIR builder panicked on untrusted input".to_string())?
    .map_err(|e| format!("GIR build error: {e:?}"))?;

    let actual_stage = map_gir_stage(func.stage)?;
    if actual_stage != req.stage {
        return Err(format!(
            "SPIR-V stage {:?} does not match requested stage {:?}",
            actual_stage, req.stage
        ));
    }

    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atrium_gir::passes::optimize(&mut func);
    }))
    .map_err(|_| "GIR optimizer panicked on untrusted input".to_string())?;

    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atrium_gir::verify::verify(&func)
    }))
    .map_err(|_| "GIR verifier panicked on untrusted input".to_string())?
    .map_err(|e| format!("GIR verify error: {e:?}"))?;

    // Extract fragment hardware flags from GIR before codegen discards it.
    let (ps_uses_kill, ps_f32_output_mask, ps_writes_memory, gir_writes_depth, gir_writes_smask) =
        if req.stage == ShaderStage::Fragment {
            let kill = gir_uses_kill(&func);
            let mut f32_mask = 0xffu8;
            let mut writes_depth = false;
            let mut writes_smask = false;
            for out in &func.outputs {
                match out.kind {
                    OutputKind::Location(loc) => {
                        if loc < 8 && out.ty.scalar() != Scalar::F32 {
                            f32_mask &= !(1u8 << (loc as u8));
                        }
                    }
                    OutputKind::FragDepth => writes_depth = true,
                    OutputKind::SampleMask => writes_smask = true,
                    _ => {}
                }
            }
            let writes_mem = gir_writes_memory(&func);
            (kill, f32_mask, writes_mem, writes_depth, writes_smask)
        } else {
            (false, 0, false, false, false)
        };

    let compiler_target = match req.target {
        ShaderTarget::Gfx1036 => Target::Gfx1036,
        ShaderTarget::Gfx12 => Target::Gfx12,
    };
    let opts = CompilerOptions {
        target: compiler_target,
        ps_wave64: req.ps_wave64 && req.stage == ShaderStage::Fragment,
        ps_fma_mix: false,
        inline_push_constants: false,
        robust_buffer_access: true,
        mrt_remap: req.mrt_remap,
        ..CompilerOptions::default()
    };

    let bin = match req.stage {
        ShaderStage::Vertex => {
            let attrs: Vec<VertexAttribute> = req
                .vertex_attrs
                .iter()
                .map(|a| VertexAttribute {
                    location: a.location,
                    binding: a.binding,
                    format: a.format,
                    offset: a.offset,
                    stride: a.stride,
                    per_instance: a.per_instance,
                    divisor: a.divisor,
                })
                .collect();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                vertex_fetch::compile_with_prim_export(&func, &attrs, req.ps_primitive_id, &opts)
            }))
            .map_err(|_| "RDNA vertex compiler panicked on untrusted input".to_string())?
            .map_err(|e| format!("RDNA vertex compiler error: {e:?}"))?
        }
        ShaderStage::Fragment | ShaderStage::Compute => {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                atrium_rdna4_compiler::compile_with(&func, &opts)
            }))
            .map_err(|_| "RDNA compiler panicked on untrusted input".to_string())?
            .map_err(|e| format!("RDNA compiler error: {e:?}"))?
        }
    };

    convert_binary(
        bin,
        req.target,
        req.stage,
        source_spirv_sha256,
        req.mrt_remap,
        ps_uses_kill,
        early_fragment_tests,
        gir_writes_depth,
        gir_writes_smask,
        ps_writes_memory,
        ps_f32_output_mask,
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_binary(
    bin: Binary,
    target: ShaderTarget,
    stage: ShaderStage,
    source_spirv_sha256: [u8; 32],
    mrt_remap: [u8; 4],
    ps_uses_kill: bool,
    ps_early_fragment_tests: bool,
    gir_writes_depth: bool,
    gir_writes_sample_mask: bool,
    ps_writes_memory: bool,
    ps_f32_output_mask: u8,
) -> Result<CompiledShader, String> {
    let code_len_dwords = u32::try_from(bin.code.len())
        .map_err(|_| "compiled binary exceeds u32 dword count".to_string())?;
    let code_sha256 = compute_code_sha256(&bin.code);

    let mut ps_col_export_comps = [0u8; 4];
    let mut export_writes_depth = false;
    let mut export_writes_smask = false;
    if stage == ShaderStage::Fragment {
        for &(tgt, mask) in &bin.exports {
            if (tgt as usize) < 4 && mask != 0 {
                ps_col_export_comps[tgt as usize] = mask.count_ones() as u8;
            } else if tgt == 8 {
                if (mask & 0x1) != 0 {
                    export_writes_depth = true;
                }
                if (mask & 0x4) != 0 {
                    export_writes_smask = true;
                }
            }
        }
    }

    let abi_stage = map_gir_stage(bin.abi.stage)?;
    let descriptor_arrays = bin
        .abi
        .descriptor_arrays
        .iter()
        .map(|d| DescArrayDecl {
            set: d.set,
            binding: d.binding,
            kind: match d.kind {
                DescriptorArrayKind::Buffer => DescArrayKind::Buffer,
                DescriptorArrayKind::SampledImage => DescArrayKind::SampledImage,
                DescriptorArrayKind::StorageImage => DescArrayKind::StorageImage,
                DescriptorArrayKind::Sampler => DescArrayKind::Sampler,
                DescriptorArrayKind::CombinedImageSampler => DescArrayKind::CombinedImageSampler,
                DescriptorArrayKind::AccelerationStructure => DescArrayKind::AccelerationStructure,
            },
            max_count: d.max_count,
        })
        .collect();
    let vertex_attributes = bin
        .abi
        .vertex_attributes()
        .iter()
        .map(|a| VertexAttrDesc {
            location: a.location,
            binding: a.binding,
            format: a.format,
            offset: a.offset,
            stride: a.stride,
            per_instance: a.per_instance,
            divisor: a.divisor,
        })
        .collect();

    // Preserve `gfx10` and `descriptor_table` verbatim from the compiler's `Abi`.
    let abi = ShaderAbi {
        stage: abi_stage,
        buffers: bin.abi.buffers,
        images: bin.abi.images,
        samplers: bin.abi.samplers,
        accel_structs: bin.abi.accel_structs,
        descriptor_arrays,
        push: bin.abi.push,
        inline_push_dwords: bin.abi.inline_push_dwords,
        num_workgroups: bin.abi.num_workgroups,
        draw_index: bin.abi.draw_index,
        view_index: bin.abi.view_index,
        descriptor_table: bin.abi.descriptor_table,
        buffer_sizes: bin.abi.buffer_sizes,
        vertex_buffer_sizes: bin.abi.vertex_buffer_sizes,
        vs_params: bin.abi.vs_params,
        gs_prim_export: bin.abi.gs_prim_export,
        gfx10: bin.abi.gfx10,
        vertex_attributes,
    };

    let ps_inputs = bin
        .ps_inputs
        .into_iter()
        .map(|(loc, interp)| {
            let vi = match interp {
                Interp::Smooth => VaryingInterp::Smooth,
                Interp::NoPerspective => VaryingInterp::NoPerspective,
                Interp::Flat => VaryingInterp::Flat,
            };
            (loc, vi)
        })
        .collect();

    let manifest = ShaderManifest {
        target,
        stage,
        code_len_dwords,
        code_sha256,
        source_spirv_sha256,
        mrt_remap,
        vgprs: bin.vgprs,
        sgprs: bin.sgprs,
        lds_bytes: bin.lds_bytes,
        scratch_dwords: bin.scratch_dwords,
        local_size: bin.local_size,
        uses_barrier: bin.uses_barrier,
        wave64_safe: bin.wave64_safe,
        ps_input_ena: bin.ps_input_ena,
        exports: bin.exports,
        vs_params: bin.vs_params,
        ps_inputs,
        ps_primitive_id: bin.ps_primitive_id,
        gs_prim_export: bin.gs_prim_export,
        ps_uses_kill: stage == ShaderStage::Fragment && ps_uses_kill,
        ps_early_fragment_tests: stage == ShaderStage::Fragment && ps_early_fragment_tests,
        ps_writes_depth: stage == ShaderStage::Fragment && (gir_writes_depth || export_writes_depth),
        ps_writes_sample_mask: stage == ShaderStage::Fragment
            && (gir_writes_sample_mask || export_writes_smask),
        ps_writes_memory: stage == ShaderStage::Fragment && ps_writes_memory,
        ps_f32_output_mask: if stage == ShaderStage::Fragment {
            ps_f32_output_mask
        } else {
            0
        },
        ps_col_export_comps,
        abi,
    };

    let compiled = CompiledShader {
        manifest,
        code: bin.code,
        attestation_mac: [0u8; 32],
    };
    compiled
        .validate(Some(target))
        .map_err(|e| format!("compiled shader failed manifest validation: {e}"))?;
    Ok(compiled)
}

fn map_gir_stage(stage: Stage) -> Result<ShaderStage, String> {
    match stage {
        Stage::Vertex => Ok(ShaderStage::Vertex),
        Stage::Fragment => Ok(ShaderStage::Fragment),
        Stage::Compute => Ok(ShaderStage::Compute),
        other => Err(format!("unsupported GIR shader stage: {other:?}")),
    }
}

fn gir_uses_kill(func: &atrium_gir::Function) -> bool {
    fn walk(nodes: &[Node]) -> bool {
        nodes.iter().any(|n| match n {
            Node::Inst(i) => matches!(i.op, Op::Discard | Op::Demote),
            Node::If { then, els, .. } => walk(then) || walk(els),
            Node::Loop { body, .. } => walk(body),
        })
    }
    walk(&func.body)
}

fn gir_writes_memory(func: &atrium_gir::Function) -> bool {
    fn walk(nodes: &[Node]) -> bool {
        nodes.iter().any(|n| match n {
            Node::Inst(i) => matches!(
                i.op,
                Op::Store(Space::Buffer { .. } | Space::PhysicalGlobal, _, _)
                    | Op::StoreIndexed { .. }
                    | Op::Atomic(_, Space::Buffer { .. } | Space::PhysicalGlobal, _, _)
                    | Op::AtomicCompareExchange(
                        Space::Buffer { .. } | Space::PhysicalGlobal,
                        _,
                        _,
                        _
                    )
                    | Op::AtomicIndexed { .. }
                    | Op::AtomicCompareExchangeIndexed { .. }
                    | Op::ImageStore { .. }
                    | Op::ImageStoreIndexed { .. }
                    | Op::ImageAtomic { .. }
                    | Op::ImageAtomicCompareExchange { .. }
                    | Op::ImageAtomicIndexed { .. }
                    | Op::ImageAtomicCompareExchangeIndexed { .. }
            ),
            Node::If { then, els, .. } => walk(then) || walk(els),
            Node::Loop { body, .. } => walk(body),
        })
    }
    walk(&func.body)
}

/// Scan raw SPIR-V words for `OpExecutionMode ... EarlyFragmentTests` (opcode 16, mode 9).
pub fn spirv_has_early_fragment_tests(words: &[u32]) -> bool {
    const OP_EXECUTION_MODE: u16 = 16;
    const EXEC_MODE_EARLY_FRAGMENT_TESTS: u32 = 9;
    if words.len() < 5 || words[0] != 0x0723_0203 {
        return false;
    }
    let mut idx = 5usize;
    while idx < words.len() {
        let w0 = words[idx];
        let wc = (w0 >> 16) as usize;
        let op = (w0 & 0xffff) as u16;
        if wc == 0 {
            break;
        }
        let Some(next) = idx.checked_add(wc) else {
            break;
        };
        if next > words.len() {
            break;
        }
        if op == OP_EXECUTION_MODE && wc >= 3 && words[idx + 2] == EXEC_MODE_EARLY_FRAGMENT_TESTS {
            return true;
        }
        idx = next;
    }
    false
}

/// Canonical vertex layout kind for the 11 Ludus system vertex shaders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LudusVertexLayout {
    ScenePlain,
    SceneRows,
    SceneSkin,
    ShadowPlain,
    ShadowRows,
    ShadowSkin,
    PosUvPlain,
    PosUvRows,
    PosUvSkin,
}

impl LudusVertexLayout {
    /// Produce the exact canonical `Vec<VertexAttrDesc>` matching `ludus-render`.
    pub fn attrs(self) -> Vec<VertexAttrDesc> {
        let res = match self {
            Self::ScenePlain => vertex_attrs_for_pipeline(32, Some(12), Some(20), false, None),
            Self::SceneRows => vertex_attrs_for_pipeline(32, Some(12), Some(20), true, None),
            Self::SceneSkin => vertex_attrs_for_pipeline(40, Some(12), Some(20), false, Some(32)),
            Self::ShadowPlain => vertex_attrs_for_pipeline(32, None, None, false, None),
            Self::ShadowRows => vertex_attrs_for_pipeline(32, None, None, true, None),
            Self::ShadowSkin => vertex_attrs_for_pipeline(40, None, None, false, Some(32)),
            Self::PosUvPlain => vertex_attrs_for_pipeline(32, Some(12), None, false, None),
            Self::PosUvRows => vertex_attrs_for_pipeline(32, Some(12), None, true, None),
            Self::PosUvSkin => vertex_attrs_for_pipeline(40, Some(12), None, false, Some(32)),
        };
        res.expect("static Ludus vertex layouts are always valid")
    }
}

/// Specification of one entry in the Ludus AOT archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LudusAotSpec {
    pub id: SystemShaderId,
    pub filename: &'static str,
    pub name: &'static str,
    pub stage: ShaderStage,
    pub layout: Option<LudusVertexLayout>,
    pub mrt_remap: [u8; 4],
}

/// Complete specification of all 58 Ludus AOT entries:
/// - `SystemShaderId(1..=26)` + `SystemShaderId(48)`: all 27 Ludus forward system shaders
///   in `ShaderFiles::with_scene_of` order (including `depth.cut.frag.spv`).
/// - `SystemShaderId(27..=47)`: 21 lean `mrt_remap` variants (`Colour` + `Shown` on 8 opaque/cut FS,
///   `Colour` on 5 blended FS).
/// - `SystemShaderId(49..=58)`: 10 Step 1.4 Visibility Buffer + tile-classified compute
///   shading shaders (`vis*.vert`, `vis*.frag`, `vis_classify.comp`, `vis_shade.{plain,bare,finish}.comp`).
pub fn ludus_aot_specs() -> Vec<LudusAotSpec> {
    let base: [LudusAotSpec; 26] = [
        LudusAotSpec {
            id: SystemShaderId(1),
            filename: "scene.vert.spv",
            name: "scene.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::ScenePlain),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(2),
            filename: "scene.frag.spv",
            name: "scene.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(3),
            filename: "shadow.vert.spv",
            name: "shadow.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::ShadowPlain),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(4),
            filename: "scene.rows.vert.spv",
            name: "scene.rows.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::SceneRows),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(5),
            filename: "scene.rows.frag.spv",
            name: "scene.rows.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(6),
            filename: "shadow.rows.vert.spv",
            name: "shadow.rows.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::ShadowRows),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(7),
            filename: "scene.skin.vert.spv",
            name: "scene.skin.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::SceneSkin),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(8),
            filename: "shadow.skin.vert.spv",
            name: "shadow.skin.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::ShadowSkin),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(9),
            filename: "particle.vert.spv",
            name: "particle.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::PosUvRows),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(10),
            filename: "particle.frag.spv",
            name: "particle.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(11),
            filename: "show.vert.spv",
            name: "show.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::PosUvPlain),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(12),
            filename: "show.frag.spv",
            name: "show.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(13),
            filename: "scene.finish.frag.spv",
            name: "scene.finish.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(14),
            filename: "scene.finish.rows.frag.spv",
            name: "scene.finish.rows.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(15),
            filename: "scene.finish.bare.frag.spv",
            name: "scene.finish.bare.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(16),
            filename: "scene.finish.bare.rows.frag.spv",
            name: "scene.finish.bare.rows.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(17),
            filename: "scene.finish.cut.frag.spv",
            name: "scene.finish.cut.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(18),
            filename: "scene.finish.cut.rows.frag.spv",
            name: "scene.finish.cut.rows.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(19),
            filename: "scene.finish.sheer.frag.spv",
            name: "scene.finish.sheer.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(20),
            filename: "scene.finish.sheer.rows.frag.spv",
            name: "scene.finish.sheer.rows.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(21),
            filename: "scene.finish.bare.sheer.frag.spv",
            name: "scene.finish.bare.sheer.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(22),
            filename: "scene.finish.bare.sheer.rows.frag.spv",
            name: "scene.finish.bare.sheer.rows.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(23),
            filename: "shadow.cut.vert.spv",
            name: "shadow.cut.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::PosUvPlain),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(24),
            filename: "shadow.cut.rows.vert.spv",
            name: "shadow.cut.rows.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::PosUvRows),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(25),
            filename: "shadow.cut.skin.vert.spv",
            name: "shadow.cut.skin.vert",
            stage: ShaderStage::Vertex,
            layout: Some(LudusVertexLayout::PosUvSkin),
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(26),
            filename: "cut.frag.spv",
            name: "cut.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
    ];

    let lean: [LudusAotSpec; 22] = [
        // 8 opaque/cut scene fragment shaders × 2 (Colour + Shown) = 16
        LudusAotSpec {
            id: SystemShaderId(27),
            filename: "scene.frag.spv",
            name: "scene.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(28),
            filename: "scene.frag.spv",
            name: "scene.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        LudusAotSpec {
            id: SystemShaderId(29),
            filename: "scene.rows.frag.spv",
            name: "scene.rows.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(30),
            filename: "scene.rows.frag.spv",
            name: "scene.rows.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        LudusAotSpec {
            id: SystemShaderId(31),
            filename: "scene.finish.frag.spv",
            name: "scene.finish.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(32),
            filename: "scene.finish.frag.spv",
            name: "scene.finish.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        LudusAotSpec {
            id: SystemShaderId(33),
            filename: "scene.finish.rows.frag.spv",
            name: "scene.finish.rows.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(34),
            filename: "scene.finish.rows.frag.spv",
            name: "scene.finish.rows.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        LudusAotSpec {
            id: SystemShaderId(35),
            filename: "scene.finish.bare.frag.spv",
            name: "scene.finish.bare.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(36),
            filename: "scene.finish.bare.frag.spv",
            name: "scene.finish.bare.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        LudusAotSpec {
            id: SystemShaderId(37),
            filename: "scene.finish.bare.rows.frag.spv",
            name: "scene.finish.bare.rows.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(38),
            filename: "scene.finish.bare.rows.frag.spv",
            name: "scene.finish.bare.rows.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        LudusAotSpec {
            id: SystemShaderId(39),
            filename: "scene.finish.cut.frag.spv",
            name: "scene.finish.cut.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(40),
            filename: "scene.finish.cut.frag.spv",
            name: "scene.finish.cut.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        LudusAotSpec {
            id: SystemShaderId(41),
            filename: "scene.finish.cut.rows.frag.spv",
            name: "scene.finish.cut.rows.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(42),
            filename: "scene.finish.cut.rows.frag.spv",
            name: "scene.finish.cut.rows.frag.shown",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_SHOWN,
        },
        // 5 blended fragment shaders × 1 (Colour) = 5
        LudusAotSpec {
            id: SystemShaderId(43),
            filename: "particle.frag.spv",
            name: "particle.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(44),
            filename: "scene.finish.sheer.frag.spv",
            name: "scene.finish.sheer.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(45),
            filename: "scene.finish.sheer.rows.frag.spv",
            name: "scene.finish.sheer.rows.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(46),
            filename: "scene.finish.bare.sheer.frag.spv",
            name: "scene.finish.bare.sheer.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        LudusAotSpec {
            id: SystemShaderId(47),
            filename: "scene.finish.bare.sheer.rows.frag.spv",
            name: "scene.finish.bare.sheer.rows.frag.colour",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: MRT_REMAP_COLOUR,
        },
        // Stage 1.1 depth pre-pass cutout fragment shader.
        LudusAotSpec {
            id: SystemShaderId(48),
            filename: "depth.cut.frag.spv",
            name: "depth.cut.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
    ];

    let visbuf: [LudusAotSpec; 10] = [
        // Stage 1.4 Visibility Buffer vertex-pulling geometry pass (layout: None -> SSBO vertex pull).
        LudusAotSpec {
            id: SystemShaderId(49),
            filename: "vis.vert.spv",
            name: "vis.vert",
            stage: ShaderStage::Vertex,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(50),
            filename: "vis.rows.vert.spv",
            name: "vis.rows.vert",
            stage: ShaderStage::Vertex,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(51),
            filename: "vis.cut.vert.spv",
            name: "vis.cut.vert",
            stage: ShaderStage::Vertex,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(52),
            filename: "vis.cut.rows.vert.spv",
            name: "vis.cut.rows.vert",
            stage: ShaderStage::Vertex,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(53),
            filename: "vis.frag.spv",
            name: "vis.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(54),
            filename: "vis.cut.frag.spv",
            name: "vis.cut.frag",
            stage: ShaderStage::Fragment,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        // Stage 1.4 8x8 tile classifier + 3 material-class compute shading shaders.
        LudusAotSpec {
            id: SystemShaderId(55),
            filename: "vis_classify.comp.spv",
            name: "vis_classify.comp",
            stage: ShaderStage::Compute,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(56),
            filename: "vis_shade.plain.comp.spv",
            name: "vis_shade.plain.comp",
            stage: ShaderStage::Compute,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(57),
            filename: "vis_shade.bare.comp.spv",
            name: "vis_shade.bare.comp",
            stage: ShaderStage::Compute,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
        LudusAotSpec {
            id: SystemShaderId(58),
            filename: "vis_shade.finish.comp.spv",
            name: "vis_shade.finish.comp",
            stage: ShaderStage::Compute,
            layout: None,
            mrt_remap: DEFAULT_MRT_REMAP,
        },
    ];

    let mut all = Vec::with_capacity(base.len() + lean.len() + visbuf.len());
    all.extend_from_slice(&base);
    all.extend_from_slice(&lean);
    all.extend_from_slice(&visbuf);
    all
}

/// Read a bounded `.spv` file from disk into little-endian SPIR-V words.
pub fn read_spirv_words(path: &Path) -> Result<Vec<u32>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) || bytes.len() > MAX_SPIRV_BYTES {
        return Err(format!(
            "{}: invalid SPIR-V byte length {}",
            path.display(),
            bytes.len()
        ));
    }
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    if words.first().copied() != Some(0x0723_0203) {
        return Err(format!("{}: bad SPIR-V magic word", path.display()));
    }
    Ok(words)
}

/// Compile all 37 Ludus system `.spv` shaders (58 entries including lean MRT
/// variants and Step 1.4 VisBuf shaders) for `target` into a validated `AotArchive`.
pub fn build_ludus_archive(shaders_dir: &Path, target: ShaderTarget) -> Result<AotArchive, String> {
    let specs = ludus_aot_specs();
    let mut loaded: HashMap<&'static str, Vec<u32>> = HashMap::new();
    let mut entries = Vec::with_capacity(specs.len());

    // Wave32 on Gfx1036 (measured faster on Ludus iGPU), Wave64-when-safe on Gfx12.
    let ps_wave64 = matches!(target, ShaderTarget::Gfx12);

    for spec in specs {
        let words = match loaded.get(spec.filename) {
            Some(w) => w.clone(),
            None => {
                let w = read_spirv_words(&shaders_dir.join(spec.filename))?;
                loaded.insert(spec.filename, w.clone());
                w
            }
        };
        let vertex_attrs = spec.layout.map(|l| l.attrs()).unwrap_or_default();
        let req = CompileRequest {
            target,
            stage: spec.stage,
            vertex_attrs: vertex_attrs.clone(),
            ps_primitive_id: false,
            ps_wave64: ps_wave64 && spec.stage == ShaderStage::Fragment,
            mrt_remap: spec.mrt_remap,
            spirv_words: words,
        };
        let shader = compile_request(&req)
            .map_err(|e| format!("failed compiling {} ({}): {e}", spec.name, spec.filename))?;
        let layout_hash = vertex_layout_hash(&shader.manifest.abi.vertex_attributes);
        entries.push(AotEntry {
            id: spec.id,
            name: spec.name.to_string(),
            source_spirv_sha256: shader.manifest.source_spirv_sha256,
            vertex_layout_hash: layout_hash,
            mrt_remap: spec.mrt_remap,
            shader,
        });
    }

    let archive = AotArchive { target, entries };
    archive
        .validate()
        .map_err(|e| format!("built Ludus AOT archive failed validation: {e}"))?;
    Ok(archive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    fn ludus_shaders_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ludus-render/shaders")
    }

    fn ludus_archive(target: ShaderTarget) -> &'static AotArchive {
        static GFX1036: OnceLock<AotArchive> = OnceLock::new();
        static GFX12: OnceLock<AotArchive> = OnceLock::new();
        match target {
            ShaderTarget::Gfx1036 => GFX1036.get_or_init(|| {
                build_ludus_archive(&ludus_shaders_dir(), ShaderTarget::Gfx1036)
                    .expect("build gfx1036 archive")
            }),
            ShaderTarget::Gfx12 => GFX12.get_or_init(|| {
                build_ludus_archive(&ludus_shaders_dir(), ShaderTarget::Gfx12)
                    .expect("build gfx12 archive")
            }),
        }
    }

    #[test]
    fn all_ludus_shaders_compile_gfx1036() {
        let arch = ludus_archive(ShaderTarget::Gfx1036);
        assert_eq!(arch.entries.len(), 58);
        for id in (1..=26u16).chain(48..=58u16) {
            let entry = arch
                .get_by_id(SystemShaderId(id))
                .unwrap_or_else(|| panic!("missing SystemShaderId({id})"));
            entry
                .shader
                .validate(Some(ShaderTarget::Gfx1036))
                .expect("valid gfx1036 shader");
            assert!(entry.shader.manifest.abi.gfx10);
            assert_eq!(
                entry.shader.manifest.scratch_dwords, 0,
                "gfx1036 scratch spill in id {id} ({})",
                entry.name
            );
            assert!(entry.shader.manifest.abi.user_sgprs_usize() <= 16);
            let expect_kill = matches!(id, 17 | 18 | 26 | 48 | 54);
            assert_eq!(
                entry.shader.manifest.ps_uses_kill, expect_kill,
                "ps_uses_kill mismatch for id {id} ({})",
                entry.name
            );
        }
    }

    #[test]
    fn all_ludus_shaders_compile_gfx12() {
        let arch = ludus_archive(ShaderTarget::Gfx12);
        assert_eq!(arch.entries.len(), 58);
        for id in (1..=26u16).chain(48..=58u16) {
            let entry = arch
                .get_by_id(SystemShaderId(id))
                .unwrap_or_else(|| panic!("missing SystemShaderId({id})"));
            entry
                .shader
                .validate(Some(ShaderTarget::Gfx12))
                .expect("valid gfx12 shader");
            assert!(!entry.shader.manifest.abi.gfx10);
            assert_eq!(
                entry.shader.manifest.scratch_dwords, 0,
                "gfx12 scratch spill in id {id} ({})",
                entry.name
            );
            assert!(entry.shader.manifest.abi.user_sgprs_usize() <= 16);
        }
    }

    #[test]
    fn lean_mrt_remap_variants_compile_both_targets() {
        let dir = ludus_shaders_dir();
        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            for filename in ["scene.frag.spv", "scene.finish.cut.rows.frag.spv"] {
                let words = read_spirv_words(&dir.join(filename)).unwrap();
                for remap in [MRT_REMAP_COLOUR, MRT_REMAP_SHOWN] {
                    let req = CompileRequest {
                        target,
                        stage: ShaderStage::Fragment,
                        vertex_attrs: vec![],
                        ps_primitive_id: false,
                        ps_wave64: matches!(target, ShaderTarget::Gfx12),
                        mrt_remap: remap,
                        spirv_words: words.clone(),
                    };
                    let cs = compile_request(&req).unwrap();
                    cs.validate(Some(target)).unwrap();
                    assert_eq!(cs.manifest.mrt_remap, remap);
                    // Lean remaps keep only physical MRT0.
                    for &(tgt, mask) in &cs.manifest.exports {
                        if tgt < 8 && mask != 0 {
                            assert_eq!(
                                tgt, 0,
                                "lean remap {remap:?} for {filename} should export only MRT0, got {tgt}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn toon_surface_stage_asset_compiles_both_targets() {
        let dir = ludus_shaders_dir();
        let words = read_spirv_words(&dir.join("toon.surface.spv")).unwrap();
        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            let req = CompileRequest {
                target,
                stage: ShaderStage::Fragment,
                vertex_attrs: vec![],
                ps_primitive_id: false,
                ps_wave64: matches!(target, ShaderTarget::Gfx12),
                mrt_remap: DEFAULT_MRT_REMAP,
                spirv_words: words.clone(),
            };
            let cs = compile_request(&req).unwrap();
            cs.validate(Some(target)).unwrap();
            assert!(
                cs.manifest.abi.buffers.contains(&(3, 0)),
                "toon.surface.spv must declare Own UBO at (set=3, binding=0), got {:?}",
                cs.manifest.abi.buffers
            );
            assert!(!cs.manifest.ps_uses_kill);
        }
    }

    #[test]
    fn ludus_vs_fs_varying_compatibility() {
        let pairs: &[(u16, u16)] = &[
            (1, 2),
            (4, 5),
            (7, 2),
            (9, 10),
            (11, 12),
            (1, 13),
            (4, 14),
            (7, 13),
            (1, 15),
            (4, 16),
            (7, 15),
            (1, 17),
            (4, 18),
            (7, 17),
            (1, 19),
            (4, 20),
            (7, 19),
            (1, 21),
            (4, 22),
            (7, 21),
            (23, 26),
            (24, 26),
            (25, 26),
            (1, 48),
            (4, 48),
            (7, 48),
            (49, 53),
            (50, 53),
            (51, 54),
            (52, 54),
        ];
        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            let arch = ludus_archive(target);
            for &(vs_id, fs_id) in pairs {
                let vs = &arch.get_by_id(SystemShaderId(vs_id)).unwrap().shader;
                let fs = &arch.get_by_id(SystemShaderId(fs_id)).unwrap().shader;
                for &(loc, _) in &fs.manifest.ps_inputs {
                    assert!(
                        vs.manifest.vs_params.contains(&loc),
                        "target {target:?}: FS {fs_id} input loc {loc} missing from VS {vs_id} params {:?}",
                        vs.manifest.vs_params
                    );
                }
            }
        }
    }

    #[test]
    fn abi_gfx10_and_descriptor_table_survive_roundtrip() {
        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            let arch = ludus_archive(target);
            let encoded = arch.encode().unwrap();
            let decoded = AotArchive::decode(&encoded).unwrap();
            assert_eq!(decoded.entries.len(), 58);
            for (a, b) in arch.entries.iter().zip(decoded.entries.iter()) {
                assert_eq!(a.shader.manifest.abi.gfx10, b.shader.manifest.abi.gfx10);
                assert_eq!(
                    a.shader.manifest.abi.descriptor_table,
                    b.shader.manifest.abi.descriptor_table
                );
                if !a.shader.manifest.abi.vertex_attributes.is_empty() {
                    assert!(
                        a.shader.manifest.abi.vertex_buffer_sizes,
                        "vertex shader {:?} must enable vertex_buffer_sizes for bounds-checked fetches",
                        a.id
                    );
                }
                if !a.shader.manifest.abi.buffers.is_empty() {
                    assert!(
                        a.shader.manifest.abi.buffer_sizes,
                        "shader {:?} with buffers must enable buffer_sizes for bounds-checked loads",
                        a.id
                    );
                }
                assert_eq!(a, b);
            }
        }
    }
}
