//! atrium-spv-backend-cranelift — atrium-spv-ir → native
//! object file via Cranelift.
//!
//! # Spec references
//!
//! - [`docs/spec/tier2-renderer.md`] §2 — backend
//!   selection: this crate is the graceful-degradation
//!   fallback that ships from day 1, before the bespoke
//!   backend has wide opcode coverage.
//! - [`docs/spec/tier2-renderer.md`] §6.1 — crate layout
//! - [`docs/spec/tier2-shader-codegen-constraints.md`]
//!   §E — Cranelift adapter rules (type parity with
//!   bespoke, same shader ABI, functional indistinguishability).
//!
//! # What it does
//!
//! Takes an [`atrium_spv_ir::Module`], walks every
//! function, emits a Cranelift-IR function with the
//! atrium shader-ABI signature, and produces an object
//! file (Mach-O on Darwin, ELF on Linux/FreeBSD) ready
//! for `ld` to link into a `.so`.
//!
//! # Phase status
//!
//! **Phase 2 v1 skeleton.** The compile pipeline works
//! end-to-end with an empty function body — proves the
//! Cranelift toolchain wiring is correct + produces a
//! valid object file. Real IR-instruction translation
//! lands in v2 (Op::Store + Op::ConstFloat / ConstVec
//! first; arithmetic / control flow / vector ops
//! incrementally as the frontend learns them).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;

pub use error::BackendError;

use std::collections::HashMap;

use atrium_spv_ir::{
    FloatKind, Module, Op, ShaderStage, StorageClass, Type, ValueId,
};

/// Byte offset of the `atrium_barrier` function-pointer slot
/// within the compute image-table.  Sourced from
/// [`atrium_spv_runtime::IMG_TABLE_BARRIER_OFFSET`]; narrowed
/// to `i32` for cranelift's load-offset operand type.  Arc 150.
const IMG_TABLE_BARRIER_OFFSET_I32: i32 =
    atrium_spv_runtime::IMG_TABLE_BARRIER_OFFSET as i32;

/// Byte offset of the first image-descriptor slot within the
/// compute image-table.  Sourced from
/// [`atrium_spv_runtime::IMG_TABLE_DESC_BASE`]; narrowed to
/// `i32` for the same reason as the barrier offset.
const IMG_TABLE_DESC_BASE_I32: i32 =
    atrium_spv_runtime::IMG_TABLE_DESC_BASE as i32;

/// Byte offset from the SSBO descriptor-table pointer (`params[2]`)
/// of the `atrium_num_workgroups(out: *mut u32)` helper pointer slot
/// (second 64-bit word of the 16-byte `SsboTable` header).
const SSBO_NUM_WORKGROUPS_OFFSET_I32: i32 =
    atrium_spv_runtime::SSBO_SINK_OFFSET + 8;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, Function as ClifFunction, InstBuilder, MemFlags, Signature,
    StackSlotData, StackSlotKind, UserFuncName, Value as ClifValue,
};
use cranelift_codegen::ir::types as clif_types;
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::settings;
use cranelift_codegen::Context as ClifContext;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module as ClifModule};
use cranelift_object::{ObjectBuilder, ObjectModule};
use target_lexicon::Triple;

/// Target the produced object file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// FreeBSD on 64-bit ARM (the production tier-2 target).
    Aarch64FreeBSD,
    /// macOS on Apple Silicon (dev iteration).
    Aarch64Darwin,
    /// FreeBSD on x86_64 (native Atrium on x86 hardware).
    X86_64FreeBSD,
    /// Linux on x86_64 (the R9700 oracle box, cloud CI).
    X86_64Linux,
}

impl Target {
    /// Cranelift / target-lexicon triple string.
    fn triple(self) -> &'static str {
        match self {
            Target::Aarch64FreeBSD => "aarch64-unknown-freebsd",
            Target::Aarch64Darwin  => "aarch64-apple-darwin",
            Target::X86_64FreeBSD  => "x86_64-unknown-freebsd",
            Target::X86_64Linux    => "x86_64-unknown-linux-gnu",
        }
    }

    /// True for the x86_64 targets.
    pub fn is_x86_64(self) -> bool {
        matches!(self, Target::X86_64FreeBSD | Target::X86_64Linux)
    }

    /// The `atrium-spv-blob` `arch` tag for this target.
    pub fn blob_arch(self) -> u32 {
        if self.is_x86_64() {
            atrium_spv_blob::ARCH_X86_64
        } else {
            atrium_spv_blob::ARCH_AARCH64
        }
    }

    /// The host's target (from cargo's target triple at
    /// compile time).
    pub fn host() -> Self {
        // Linux arm64 (development, e.g. qemu-user) loads the same
        // ELF objects.
        #[cfg(all(target_arch = "aarch64", any(target_os = "freebsd", target_os = "linux")))]
        { return Target::Aarch64FreeBSD; }
        #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
        { return Target::Aarch64Darwin; }
        #[cfg(all(target_arch = "x86_64",  target_os = "freebsd"))]
        { return Target::X86_64FreeBSD; }
        #[cfg(all(target_arch = "x86_64",  target_os = "linux"))]
        { return Target::X86_64Linux; }
        // Fallback for other dev platforms — Darwin's the
        // most useful for "does it build at all".
        #[cfg(not(any(
            all(target_arch = "aarch64", any(target_os = "freebsd", target_os = "linux")),
            all(target_arch = "aarch64", target_os = "macos"),
            all(target_arch = "x86_64",  target_os = "freebsd"),
            all(target_arch = "x86_64",  target_os = "linux"),
        )))]
        { return Target::Aarch64Darwin; }
    }
}

/// x86-64 ISA features the emitted code may use.
///
/// The flat-blob path forbids relocations, and without these
/// Cranelift lowers `floor`/`ceil`/`trunc`/`nearest` (SSE4.1)
/// and `fma` (FMA3) to libcalls, which are relocations. The
/// baseline is x86-64-v3 (Haswell / Zen 1 and later), which
/// every machine Atrium targets meets, including the R9700
/// box. `ATRIUM_SPV_X86_BASELINE` is not consulted: shaders
/// are cached per machine, and a CPU without these features
/// is not a supported Tier-2 host.
const X86_64_ISA_FLAGS: &[&str] = &[
    "has_sse3", "has_ssse3", "has_sse41", "has_sse42",
    "has_popcnt", "has_avx", "has_avx2", "has_fma",
    "has_bmi1", "has_bmi2", "has_lzcnt",
];

/// f32 -> IEEE half bits (in the low 16 of an i32), round to
/// nearest even, branch-free integer IR. Overflow goes to
/// ±inf, NaN to the quiet NaN 0x7e00, and results below the
/// half normal range become half denormals (via an f32 add
/// that lets the FPU do the rounding).
#[doc(hidden)]
pub fn f32_to_f16_bits(b: &mut FunctionBuilder, x: ClifValue) -> ClifValue {
    use clif_types::{F32, I32};
    let f = b.ins().bitcast(I32, MemFlags::new(), x);
    let sign = b.ins().ushr_imm(f, 16);
    let sign = b.ins().band_imm(sign, 0x8000);
    let a = b.ins().band_imm(f, 0x7fff_ffff);
    // Overflow / inf / NaN.
    let is_nan = b.ins().icmp_imm(IntCC::UnsignedGreaterThan, a, 0x7f80_0000);
    let qnan = b.ins().iconst(I32, 0x7e00);
    let inf = b.ins().iconst(I32, 0x7c00);
    let big = b.ins().select(is_nan, qnan, inf);
    // Denormal / zero: abs(x) + 0.5 puts the half mantissa in
    // the low bits, rounded by the FPU.
    let af = b.ins().bitcast(F32, MemFlags::new(), a);
    let half = b.ins().f32const(0.5);
    let sum = b.ins().fadd(af, half);
    let sum = b.ins().bitcast(I32, MemFlags::new(), sum);
    let den = b.ins().iadd_imm(sum, -0x3f00_0000);
    // Normal: rebias the exponent, add 0xfff plus the parity
    // bit of the kept mantissa (ties to even), shift down.
    let odd = b.ins().ushr_imm(a, 13);
    let odd = b.ins().band_imm(odd, 1);
    let n = b.ins().iadd_imm(a, 0xc800_0fff_u32 as i32 as i64);
    let n = b.ins().iadd(n, odd);
    let n = b.ins().ushr_imm(n, 13);
    let is_big = b.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, a, 0x4780_0000);
    let is_den = b.ins().icmp_imm(IntCC::UnsignedLessThan, a, 0x3880_0000);
    let r = b.ins().select(is_den, den, n);
    let r = b.ins().select(is_big, big, r);
    b.ins().bor(r, sign)
}

/// IEEE half bits (low 16 of an i32) -> f32, exact,
/// branch-free integer IR.
#[doc(hidden)]
pub fn f16_bits_to_f32(b: &mut FunctionBuilder, h: ClifValue) -> ClifValue {
    use clif_types::{F32, I32};
    let m = b.ins().band_imm(h, 0x7fff);
    let o = b.ins().ishl_imm(m, 13);
    let exp = b.ins().band_imm(o, 0x0f80_0000);
    let o = b.ins().iadd_imm(o, (127 - 15) << 23);
    // Inf / NaN: exponent all ones -> push it to 255.
    let o_inf = b.ins().iadd_imm(o, (128 - 16) << 23);
    // Zero / denormal: renormalise by subtracting 2^-14.
    let o_den = b.ins().iadd_imm(o, 1 << 23);
    let o_den = b.ins().bitcast(F32, MemFlags::new(), o_den);
    let magic = b.ins().f32const(f32::from_bits(113 << 23));
    let o_den = b.ins().fsub(o_den, magic);
    let o_den = b.ins().bitcast(I32, MemFlags::new(), o_den);
    let is_inf = b.ins().icmp_imm(IntCC::Equal, exp, 0x0f80_0000);
    let is_den = b.ins().icmp_imm(IntCC::Equal, exp, 0);
    let r = b.ins().select(is_den, o_den, o);
    let r = b.ins().select(is_inf, o_inf, r);
    let sign = b.ins().band_imm(h, 0x8000);
    let sign = b.ins().ishl_imm(sign, 16);
    let r = b.ins().bor(r, sign);
    b.ins().bitcast(F32, MemFlags::new(), r)
}

/// Result of compiling a module.
///
/// `object` is the raw object-file bytes ready to pass
/// to `ld` (production) or `cc -shared`/`-dynamiclib`
/// (test harness) for the final `.so` link.
///
/// `pcmap` is the serialized [`atrium_spv_pcmap`] sidecar.
/// Per spec §10.1, the Cranelift backend produces a
/// function-granularity map (one entry per function start)
/// rather than per-instruction. Cranelift's emission API
/// doesn't expose per-instruction host PCs at the
/// granularity our IR's `source_spirv_offset` field
/// targets. The bespoke backend (phase 3+) emits the
/// fine-grained map by virtue of controlling every
/// instruction byte directly.
///
/// For shaders compiled via this backend, crash triage
/// can attribute a faulting host PC to the containing
/// function via `dlsym` + symbol table, then use the
/// pcmap to find the SPIR-V offset where that function
/// started. Better than a raw native PC; worse than the
/// instruction-level map the bespoke backend will give us.
#[derive(Debug, Clone)]
pub struct CompileOutput {
    /// Object-file bytes.
    pub object: Vec<u8>,
    /// PC-map sidecar bytes (atrium-spv-pcmap format v1).
    pub pcmap: Vec<u8>,
}

/// Result of [`compile_blob`] — the JIT-emit counterpart
/// of [`CompileOutput`], matching
/// [`atrium_spv_backend_bespoke::BlobOutput`] field-for-
/// field so `atrium-spv-compile` can handle both backends'
/// blob output uniformly.
#[derive(Debug, Clone)]
pub struct BlobOutput {
    /// Serialised `atrium-spv-blob` container — a flat
    /// position-independent code blob the loader `mmap`s
    /// `PROT_EXEC` directly. No `cc`, no `dlopen`.
    pub blob: Vec<u8>,
    /// PC-map sidecar bytes (atrium-spv-pcmap format v1).
    pub pcmap: Vec<u8>,
}

/// Compile an atrium-spv-ir module to a native object
/// file + PC-map sidecar.
///
/// On unsupported IR shapes, returns
/// [`BackendError::Unsupported`]. The `atrium-spv-compile`
/// driver interprets that as "fall back to bespoke" in
/// the production path, or "skip this runner" in the
/// test harness.
pub fn compile(module: &Module, target: Target) -> Result<CompileOutput, BackendError> {
    // ── 1. Set up the target ISA ────────────────────────────
    let triple: Triple = target.triple().parse()
        .map_err(|e| BackendError::Internal(format!("triple parse: {e}")))?;
    let flag_builder = settings::builder();
    let mut isa_builder = cranelift_codegen::isa::lookup(triple)
        .map_err(|e| BackendError::Internal(format!("ISA lookup: {e}")))?;
    if target.is_x86_64() {
        use cranelift_codegen::settings::Configurable;
        for flag in X86_64_ISA_FLAGS {
            isa_builder.enable(flag).map_err(|e| BackendError::Internal(
                format!("x86-64 ISA flag {flag}: {e}")))?;
        }
    }
    let isa = isa_builder.finish(settings::Flags::new(flag_builder))
        .map_err(|e| BackendError::Internal(format!("ISA finish: {e}")))?;

    // ── 2. Create the ObjectModule ─────────────────────────
    let builder = ObjectBuilder::new(
        isa,
        b"atrium_spv_compile".to_vec(),
        cranelift_module::default_libcall_names(),
    ).map_err(|e| BackendError::Internal(format!("ObjectBuilder: {e}")))?;
    let mut clif_module = ObjectModule::new(builder);

    // ── 3. Emit each function + build the pcmap ────────────
    //
    // Cranelift's emission API doesn't surface per-host-
    // instruction source-loc → PC mapping cleanly at this
    // version, so the pcmap is function-granularity only.
    // For each atrium-spv-ir function we record one entry
    // whose host_offset is 0 (function-relative — the
    // daemon resolves which function via dlsym first) and
    // whose spirv_offset is the first IR instruction's
    // source_spirv_offset.
    //
    // Today every IR Inst has source_spirv_offset = 0
    // (the frontend phase 1 v1 placeholder, to be wired
    // properly in phase 1 v2 via an rspirv Consumer
    // adapter). So the pcmap entries all show 0; the
    // shape is correct + the data lands when the frontend
    // starts emitting real offsets.
    let mut pcmap = atrium_spv_pcmap::Builder::new();
    for func in &module.functions {
        emit_function(&mut clif_module, func)?;
        // P2.2: additionally emit the span fragment entry
        // (atrium_fs_main_span) for supported fragment shaders.
        // No-op for non-fragment / out-of-scope shapes.
        emit_fragment_span(&mut clif_module, func)?;
        // Add a pcmap entry for this function's start.
        // host_offset stays at 0 — function-relative;
        // production crash handlers resolve which function
        // via dlsym first and consult the pcmap second.
        // First *real* source SPIR-V offset for this fn:
        // skip the entry-block prelude of hoisted constants
        // (source_spirv_offset == 0) and pick the first
        // instruction translated from real SPIR-V.
        let first_spirv_offset = module.functions
            .iter()
            .find(|f| f.name == func.name)
            .and_then(|f| f.blocks.get(&f.entry_block))
            .and_then(|b| b.insts.iter()
                .map(|i| i.source_spirv_offset)
                .find(|o| *o != 0))
            .unwrap_or(0);
        // For multi-function modules every entry currently
        // has host_offset=0 (we don't have real per-
        // function host PCs from Cranelift). The pcmap
        // format tolerates duplicate host_offsets per
        // atrium_spv_pcmap::PcMap's `lookup` contract;
        // for phase 2 v4 we accept that lookup returns
        // the last-recorded entry. Future work: switch
        // to one pcmap per .so symbol when the production
        // dispatcher needs per-function distinction.
        pcmap.push(0, first_spirv_offset);
    }

    // ── 4. Finalise and emit bytes ─────────────────────────
    let product = clif_module.finish();
    let object = product.emit()
        .map_err(|e| BackendError::Internal(format!("object emit: {e}")))?;
    let pcmap = pcmap.finish_to_bytes();
    Ok(CompileOutput { object, pcmap })
}

/// Compile an atrium-spv-ir module straight to a flat
/// executable blob — the JIT-emit path's Cranelift entry,
/// matching [`atrium_spv_backend_bespoke::compile_blob`].
///
/// Cranelift's aarch64 lowering materialises shader
/// constants inline (no literal pool / `.rodata`) and
/// shaders are single-function, so the emitted `.text` for
/// every shader in the corpus has **zero relocations** —
/// it's already self-contained PIC code, exactly like the
/// bespoke backend's output. `compile_blob` builds the
/// object as usual, then re-parses it (`object` read API,
/// ELF/Mach-O-agnostic) to lift out the flat `.text` bytes
/// and the per-stage entry-symbol offsets.
///
/// If the object ever *does* carry a relocation, this
/// returns [`BackendError::Internal`] rather than silently
/// producing broken code — a loud signal to implement a
/// reloc table in the blob format. (`atrium-spv-compile`
/// has no `cc` fallback anymore; that's deliberate.)
pub fn compile_blob(module: &Module, target: Target)
    -> Result<BlobOutput, BackendError>
{
    use object::{Object, ObjectSection, ObjectSymbol};

    let CompileOutput { object, pcmap } = compile(module, target)?;

    let obj = object::File::parse(&*object).map_err(|e|
        BackendError::Internal(format!("re-parsing emitted object: {e}")))?;

    // The single text section holds all the code.
    let text = obj.sections()
        .find(|s| s.kind() == object::SectionKind::Text)
        .ok_or_else(|| BackendError::Internal(
            "emitted object has no text section".into()))?;
    // Self-contained-PIC invariant: no relocations. If this
    // ever trips, the blob format needs a reloc table —
    // fail loud rather than emit code that jumps nowhere.
    if text.relocations().next().is_some() {
        return Err(BackendError::Internal(
            "Cranelift object carries relocations — the flat-blob path \
             needs a relocation table (open question 1 in the RUNBOOK \
             JIT-emit design)".into()));
    }
    let text_addr = text.address();
    let code = text.data()
        .map_err(|e| BackendError::Internal(format!(
            "reading text section: {e}")))?
        .to_vec();

    // Entry offsets from the exported symbols. Mach-O
    // prefixes symbol names with `_`; strip it.
    let mut entries = atrium_spv_blob::EntryOffsets::default();
    for sym in obj.symbols() {
        let Ok(name) = sym.name() else { continue };
        let name = name.strip_prefix('_').unwrap_or(name);
        // In a relocatable object the text section's
        // address is 0, but subtract it anyway to be exact.
        let off = (sym.address() - text_addr) as u32;
        match name {
            "atrium_vs_main" => entries.vs = Some(off),
            "atrium_fs_main" => entries.fs = Some(off),
            "atrium_cs_main" => entries.cs = Some(off),
            // P2: cranelift's inlined-body span entry (self-contained,
            // no call to fs_main, so no relocation — the no-reloc
            // invariant above still holds).
            "atrium_fs_main_span" => entries.fs_span = Some(off),
            _ => {}
        }
    }
    if entries.vs.is_none() && entries.fs.is_none()
        && entries.cs.is_none()
    {
        return Err(BackendError::Internal(
            "emitted object exports no atrium_(vs|fs|cs)_main symbol".into()));
    }

    let blob = atrium_spv_blob::ShaderBlob {
        arch: target.blob_arch(),
        code,
        entries,
    };
    Ok(BlobOutput { blob: blob.to_bytes(), pcmap })
}

/// Emit one function body.
///
/// Phase 2 v2: walks each block's instructions and emits
/// matching Cranelift IR for the supported ops
/// (ConstFloat / ConstVec / Store-to-Output / Return).
/// Unsupported ops return [`BackendError::Unsupported`];
/// the production driver falls through to the bespoke
/// backend on that signal.
fn emit_function(
    clif_module: &mut ObjectModule,
    func: &atrium_spv_ir::Function,
) -> Result<(), BackendError> {
    if func.sample_mask_output.is_some() {
        // There is no argument for it: the store would land in colour output 0.
        return Err(BackendError::Unsupported("gl_SampleMask output".into()));
    }
    let pointer_type = clif_module.target_config().pointer_type();
    let sig = build_signature(func.stage, pointer_type)?;
    let symbol_name = exported_symbol_name(func);

    let func_id = clif_module
        .declare_function(&symbol_name, Linkage::Export, &sig)
        .map_err(|e| BackendError::Internal(
            format!("declare_function({symbol_name}): {e}"),
        ))?;

    let mut ctx = ClifContext::new();
    ctx.func = build_clif_function(
        func,
        pointer_type,
        UserFuncName::user(0, func_id.as_u32()),
        sig,
    )?;

    clif_module
        .define_function(func_id, &mut ctx)
        .map_err(|e| BackendError::Internal(
            format!("define_function({symbol_name}): {e:?}"),
        ))?;
    Ok(())
}

fn build_clif_function(
    func: &atrium_spv_ir::Function,
    pointer_type: cranelift_codegen::ir::Type,
    name: UserFuncName,
    sig: Signature,
) -> Result<ClifFunction, BackendError> {
    let mut clif_func = ClifFunction::with_name_signature(name, sig);

    let mut builder_ctx = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut clif_func, &mut builder_ctx);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        builder.append_block_params_for_function_params(entry);

        // Pre-create one Cranelift block per IR block (so
        // terminators in any block can reference each
        // other freely). The entry IR block reuses the
        // Cranelift entry block (which carries the
        // function params).
        let mut block_map: HashMap<atrium_spv_ir::BlockId,
                                   cranelift_codegen::ir::Block> = HashMap::new();
        block_map.insert(func.entry_block, entry);
        for (id, _) in &func.blocks {
            if *id == func.entry_block { continue; }
            block_map.insert(*id, builder.create_block());
        }

        let mut translator = FnTranslator {
            stage: func.stage,
            local_size: func.local_size,
            ssbo_var_ptr: HashMap::new(),
            ssbo_var_size: HashMap::new(),
            guards: HashMap::new(),
            entry_block: entry,
            // Cache the param-index → Cranelift value
            // mapping once; ip-walk reads it for ptr-arg
            // resolution.
            params: builder.func.dfg.block_params(entry).to_vec(),
            scalars: HashMap::new(),
            vectors: HashMap::new(),
            pointers: HashMap::new(),
            block_map,
            image_handles: HashMap::new(),
            matrices: HashMap::new(),
            fs_anchors: None,
            span_latch: None,
        };

        // Multi-binding compute SSBO prologue.  When
        // ssbo_bindings declares 2+ StorageBuffer variables,
        // params[2] is a descriptor-table base (an array of
        // u64 pointers).  Load each binding's pointer into a
        // fresh SSA value at function entry, keyed by the
        // variable's IR ValueId; `resolve_pointer_param`
        // consults `ssbo_var_ptr` before falling back to the
        // legacy params[2]-direct path.
        // Compute uses a descriptor table only for 2+ bindings
        // (single-binding compute passes the pointer directly in
        // params[2]).  Vertex ALWAYS routes StorageBuffers through
        // a table (params[9] = table base), since the vertex ABI
        // has no single-binding direct slot — the rect VS reads
        // the instance SSBO this way.
        // ABI v5: every StorageBuffer goes through the table, whose
        // entries are `{ u64 base, u64 size }` (16 bytes).
        let ssbo_table_base = match func.stage {
            ShaderStage::Compute if !func.ssbo_bindings.is_empty() =>
                Some(translator.params[2]),
            ShaderStage::Vertex if !func.ssbo_bindings.is_empty() =>
                Some(translator.params[9]),
            _ => None,
        };
        if let Some(table_base) = ssbo_table_base {
            builder.switch_to_block(entry);
            let sink = builder.ins().load(
                pointer_type,
                cranelift_codegen::ir::MemFlags::new(),
                table_base,
                atrium_spv_runtime::SSBO_SINK_OFFSET,
            );
            for (&vid, &(_set, binding)) in &func.ssbo_bindings {
                let off = i32::try_from(binding as u64 * SSBO_DESC_BYTES as u64)
                    .map_err(|_| BackendError::Unsupported("SSBO binding".into()))?;
                let p = builder.ins().load(
                    pointer_type,
                    cranelift_codegen::ir::MemFlags::new(),
                    table_base,
                    off,
                );
                let size = builder.ins().load(
                    clif_types::I64,
                    cranelift_codegen::ir::MemFlags::new(),
                    table_base,
                    off + 8,
                );
                translator.ssbo_var_ptr.insert(vid, p);
                translator.ssbo_var_size.insert(vid, (size, sink));
            }
        }

        // Workgroup-shared memory: the 10th compute param
        // (params[9]) is the per-workgroup scratch buffer.
        // Pre-populate `pointers` for every Workgroup OpVariable
        // so resolve_or_make_pointer returns (workgroup_buf,
        // var_offset) straight from the cache.
        if func.stage == ShaderStage::Compute
            && !func.workgroup_var_offset.is_empty()
        {
            let wg_buf = translator.params[9];
            for (&vid, &off) in &func.workgroup_var_offset {
                translator.pointers.insert(vid, (wg_buf, off as i32));
            }
        }

        // Vertex Location-decorated Output variables: route to
        // params[7] (out_varyings) + per-variable byte offset
        // assigned by the frontend in Location order.  Without
        // this, the generic `(Vertex, Output) -> params[6]`
        // rule sends varying writes into out_position --
        // clobbering gl_Position and dropping the varying on
        // the floor, which is exactly the "interp triangle
        // came out black" symptom that bring-up sees.
        if func.stage == ShaderStage::Vertex
            && !func.output_varying_byte_offset.is_empty()
        {
            let out_varyings = translator.params[7];
            for (&vid, &off) in &func.output_varying_byte_offset {
                translator.pointers.insert(vid, (out_varyings, off as i32));
            }
        }

        // Fragment Location-decorated Output variables (MRT):
        // route each colour output to `params[8]` (out_color)
        // + the per-Location byte offset the frontend assigned
        // in Location order.  A single Location=0 output gets
        // offset 0 -> identical to the legacy
        // `(Fragment, Output) -> params[8]` rule, so single-
        // attachment shaders are byte-for-byte unchanged.
        // Multi-attachment shaders write Location=1 at
        // params[8] + 16, Location=2 at +32, etc.; the daemon
        // sizes the out_color scratch to cover every Location
        // and scatters each 16-byte slot to its colour
        // attachment.
        if func.stage == ShaderStage::Fragment
            && !func.output_varying_byte_offset.is_empty()
        {
            let out_color = translator.params[8];
            for (&vid, &off) in &func.output_varying_byte_offset {
                translator.pointers.insert(vid, (out_color, off as i32));
            }
        }
        // Each uniform block of a graphics stage sits at its own offset in
        // the stage's `uniforms` argument, past the descriptor table when
        // the argument is one.
        let uniforms = match func.stage {
            ShaderStage::Fragment => Some(translator.params[1]),
            ShaderStage::Vertex => Some(translator.params[2]),
            _ => None,
        };
        if let Some(uniforms) = uniforms {
            for &id in func.ubo_bindings.keys() {
                translator.pointers.insert(ValueId(id), (uniforms, uniform_block_offset(func, id)?));
            }
        }

        // gl_FragDepth: route stores to the FragDepth-decorated
        // Output variable to params[9] (out_depth) instead of the
        // out_color table.  Without this the generic
        // `(Fragment, Output) -> params[8]` rule would clobber
        // colour attachment 0 with the depth value.
        if let Some(vid) = func.frag_depth_output {
            let out_depth = translator.params[9];
            translator.pointers.insert(vid, (out_depth, 0));
        }

        // Location-decorated `Input`-storage vars: for VS,
        // route to params[0] = in_attributes; for FS,
        // route to params[0] = in_varyings.  Same shape as
        // Output routing -- each var gets a per-Location
        // byte offset assigned by the frontend.  Without
        // this every Input read goes to offset 0 (the
        // symptom: VS reads in_color from the same bytes as
        // in_pos when both are Location-decorated).
        if !func.input_varying_byte_offset.is_empty()
            && matches!(func.stage,
                ShaderStage::Vertex | ShaderStage::Fragment)
        {
            let in_base = translator.params[0];
            for (&vid, &off) in &func.input_varying_byte_offset {
                translator.pointers.insert(vid, (in_base, off as i32));
            }
        }

        // Walk every IR block in id order, switching the
        // builder to the Cranelift block for each. The
        // terminator (Branch / BranchCond / Return) is
        // emitted here directly so it can pass Phi-arm
        // block-args to its target(s).
        let mut block_ids: Vec<atrium_spv_ir::BlockId> =
            func.blocks.keys().copied().collect();
        block_ids.sort_by_key(|b| b.0);

        // First pass: declare Cranelift block params for
        // every leading Op::Phi in non-entry blocks. Done
        // before the second pass emits branches so target
        // block params already exist when we generate the
        // `jump` / `brif` call sites.
        for id in &block_ids {
            if *id == func.entry_block { continue; }
            let block = func.blocks.get(id).unwrap();
            let cl_block = *translator.block_map.get(id).unwrap();
            for inst in &block.insts {
                let result = match &inst.op {
                    Op::Phi(_) => match inst.result.as_ref() {
                        Some(r) => r,
                        None => continue,
                    },
                    _ => break, // Phi must lead its block
                };
                declare_phi_block_param(
                    cl_block, result, &mut builder, &mut translator,
                )?;
            }
        }

        // Second pass: emit instructions + branches.
        for id in &block_ids {
            let block = func.blocks.get(id).ok_or_else(||
                BackendError::Internal(format!("missing block {id:?}")))?;
            let cl_block = *translator.block_map.get(id).ok_or_else(||
                BackendError::Internal(format!("no cl block for {id:?}")))?;
            if *id != func.entry_block {
                builder.switch_to_block(cl_block);
            }
            for inst in &block.insts {
                translator.emit_inst(inst, &mut builder)?;
                // Terminator: emit the right Cranelift
                // control-flow op AFTER emit_inst (which
                // is a no-op for these). Collect any
                // phi-args for the target block(s).
                match &inst.op {
                    Op::Branch(target) => {
                        let args = collect_phi_args(
                            *target, *id, func, &translator)?;
                        let cl_target = *translator.block_map
                            .get(target).unwrap();
                        let bargs: Vec<cranelift_codegen::ir::BlockArg> =
                            args.into_iter().map(Into::into).collect();
                        builder.ins().jump(cl_target, &bargs);
                    }
                    Op::Switch { selector, cases, default } => {
                        // Lower to a chain of icmp + brif:
                        //   for each (lit, target):
                        //     cmp = icmp eq selector, lit
                        //     brif cmp, target, next_fall
                        //   final fall_through: jump default
                        let sv = translator.scalars
                            .get(&selector.id).copied()
                            .ok_or_else(|| BackendError::Internal(format!(
                                "Switch selector {:?} not in scalars",
                                selector.id)))?;
                        for (case_idx, (lit, target)) in cases.iter().enumerate() {
                            let cmp = builder.ins().icmp_imm(
                                cranelift_codegen::ir::condcodes::IntCC::Equal,
                                sv, *lit);
                            let case_args = collect_phi_args(
                                *target, *id, func, &translator)?;
                            let case_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                                case_args.into_iter().map(Into::into).collect();
                            let cl_target = *translator.block_map
                                .get(target).unwrap();
                            if case_idx + 1 == cases.len() {
                                // Last case: false → default.
                                let def_args = collect_phi_args(
                                    *default, *id, func, &translator)?;
                                let def_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                                    def_args.into_iter().map(Into::into).collect();
                                let cl_def = *translator.block_map
                                    .get(default).unwrap();
                                builder.ins().brif(
                                    cmp, cl_target, &case_bargs,
                                    cl_def, &def_bargs);
                            } else {
                                // More cases: false → fresh
                                // fall-through Cranelift block.
                                let fall = builder.create_block();
                                builder.ins().brif(
                                    cmp, cl_target, &case_bargs, fall, &[]);
                                builder.switch_to_block(fall);
                            }
                        }
                        if cases.is_empty() {
                            // No cases: unconditional jump
                            // to default.
                            let def_args = collect_phi_args(
                                *default, *id, func, &translator)?;
                            let def_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                                def_args.into_iter().map(Into::into).collect();
                            let cl_def = *translator.block_map
                                .get(default).unwrap();
                            builder.ins().jump(cl_def, &def_bargs);
                        }
                    }
                    Op::BranchCond { cond, t_block, f_block } => {
                        let cv = translator.scalars.get(&cond.id)
                            .copied()
                            .ok_or_else(|| BackendError::Internal(format!(
                                "BranchCond cond {:?} not in scalars",
                                cond.id)))?;
                        let t_args = collect_phi_args(
                            *t_block, *id, func, &translator)?;
                        let f_args = collect_phi_args(
                            *f_block, *id, func, &translator)?;
                        let cl_t = *translator.block_map
                            .get(t_block).unwrap();
                        let cl_f = *translator.block_map
                            .get(f_block).unwrap();
                        let t_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                            t_args.into_iter().map(Into::into).collect();
                        let f_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                            f_args.into_iter().map(Into::into).collect();
                        builder.ins().brif(cv, cl_t, &t_bargs, cl_f, &f_bargs);
                    }
                    _ => {}
                }
            }
        }

        builder.seal_all_blocks();
        builder.finalize();
    }

    Ok(clif_func)
}

/// Build the Cranelift signature for the span fragment entry
/// (`atrium_fs_main_span`), matching `atrium_spv_loader::FsSpanMain`.
fn build_span_signature(
    pointer_type: cranelift_codegen::ir::Type,
    call_conv: CallConv,
) -> Signature {
    use cranelift_codegen::ir::types;
    // The span has 7 stack args, so the call conv MUST match the
    // Rust caller's platform ABI (AppleAarch64 packs stack args to
    // natural size; SystemV/AAPCS64 uses 8-byte slots).  The scalar
    // fs_main escapes this because it has no stack args.
    let mut sig = Signature::new(call_conv);
    let p = &mut sig.params;
    p.push(AbiParam::new(pointer_type)); // 0  in_varyings_soa
    p.push(AbiParam::new(types::I32));   // 1  varying_stride
    p.push(AbiParam::new(pointer_type)); // 2  uniforms
    p.push(AbiParam::new(pointer_type)); // 3  push_constants
    p.push(AbiParam::new(pointer_type)); // 4  frag_x
    p.push(AbiParam::new(pointer_type)); // 5  frag_y
    p.push(AbiParam::new(pointer_type)); // 6  frag_z
    p.push(AbiParam::new(pointer_type)); // 7  frag_w
    p.push(AbiParam::new(types::I64));   // 8  coverage_mask
    p.push(AbiParam::new(types::I32));   // 9  samples_mask
    p.push(AbiParam::new(pointer_type)); // 10 out_color_soa
    p.push(AbiParam::new(pointer_type)); // 11 out_depth
    p.push(AbiParam::new(types::I32));   // 12 front_facing
    p.push(AbiParam::new(types::I32));   // 13 primitive_id
    p.push(AbiParam::new(types::I32));   // 14 lane_count
    sig
}

/// Two-pass IR block walk (Phi-param declaration, then
/// instruction + terminator emission), switching to each block's
/// Cranelift block.  Shared by the span entry; mirrors the inline
/// walk in `emit_function`.
fn emit_body_blocks(
    func: &atrium_spv_ir::Function,
    translator: &mut FnTranslator,
    builder: &mut FunctionBuilder,
) -> Result<(), BackendError> {
    let mut block_ids: Vec<atrium_spv_ir::BlockId> =
        func.blocks.keys().copied().collect();
    block_ids.sort_by_key(|b| b.0);

    for id in &block_ids {
        if *id == func.entry_block { continue; }
        let block = func.blocks.get(id).unwrap();
        let cl_block = *translator.block_map.get(id).unwrap();
        for inst in &block.insts {
            let result = match &inst.op {
                Op::Phi(_) => match inst.result.as_ref() {
                    Some(r) => r,
                    None => continue,
                },
                _ => break,
            };
            declare_phi_block_param(cl_block, result, builder, translator)?;
        }
    }

    for id in &block_ids {
        let block = func.blocks.get(id).ok_or_else(||
            BackendError::Internal(format!("missing block {id:?}")))?;
        let cl_block = *translator.block_map.get(id).ok_or_else(||
            BackendError::Internal(format!("no cl block for {id:?}")))?;
        // The entry block is already current + partially filled (the
        // caller emitted its prologue there), so don't switch to it
        // — append the body insts to it.  Switching away from an
        // unterminated block would trip Cranelift's "fill your block
        // before switching" assertion.  Requires func.entry_block to
        // sort first (it is BlockId 0), so it's processed before any
        // switch.
        if *id != func.entry_block {
            builder.switch_to_block(cl_block);
        }
        for inst in &block.insts {
            translator.emit_inst(inst, builder)?;
            match &inst.op {
                Op::Branch(target) => {
                    let args = collect_phi_args(*target, *id, func, translator)?;
                    let cl_target = *translator.block_map.get(target).unwrap();
                    let bargs: Vec<cranelift_codegen::ir::BlockArg> =
                        args.into_iter().map(Into::into).collect();
                    builder.ins().jump(cl_target, &bargs);
                }
                Op::Switch { selector, cases, default } => {
                    let sv = translator.scalars.get(&selector.id).copied()
                        .ok_or_else(|| BackendError::Internal(format!(
                            "Switch selector {:?} not in scalars", selector.id)))?;
                    for (case_idx, (lit, target)) in cases.iter().enumerate() {
                        let cmp = builder.ins().icmp_imm(
                            cranelift_codegen::ir::condcodes::IntCC::Equal, sv, *lit);
                        let case_args = collect_phi_args(*target, *id, func, translator)?;
                        let case_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                            case_args.into_iter().map(Into::into).collect();
                        let cl_target = *translator.block_map.get(target).unwrap();
                        if case_idx + 1 == cases.len() {
                            let def_args = collect_phi_args(*default, *id, func, translator)?;
                            let def_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                                def_args.into_iter().map(Into::into).collect();
                            let cl_def = *translator.block_map.get(default).unwrap();
                            builder.ins().brif(cmp, cl_target, &case_bargs, cl_def, &def_bargs);
                        } else {
                            let fall = builder.create_block();
                            builder.ins().brif(cmp, cl_target, &case_bargs, fall, &[]);
                            builder.switch_to_block(fall);
                        }
                    }
                    if cases.is_empty() {
                        let def_args = collect_phi_args(*default, *id, func, translator)?;
                        let def_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                            def_args.into_iter().map(Into::into).collect();
                        let cl_def = *translator.block_map.get(default).unwrap();
                        builder.ins().jump(cl_def, &def_bargs);
                    }
                }
                Op::BranchCond { cond, t_block, f_block } => {
                    let cv = translator.scalars.get(&cond.id).copied()
                        .ok_or_else(|| BackendError::Internal(format!(
                            "BranchCond cond {:?} not in scalars", cond.id)))?;
                    let t_args = collect_phi_args(*t_block, *id, func, translator)?;
                    let f_args = collect_phi_args(*f_block, *id, func, translator)?;
                    let cl_t = *translator.block_map.get(t_block).unwrap();
                    let cl_f = *translator.block_map.get(f_block).unwrap();
                    let t_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                        t_args.into_iter().map(Into::into).collect();
                    let f_bargs: Vec<cranelift_codegen::ir::BlockArg> =
                        f_args.into_iter().map(Into::into).collect();
                    builder.ins().brif(cv, cl_t, &t_bargs, cl_f, &f_bargs);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// P2.2 — emit the span fragment entry `atrium_fs_main_span`, which
/// shades up to `lane_count` pixels in one call (SoA I/O + coverage
/// mask).  Additive: the scalar `atrium_fs_main` is still emitted;
/// the rasterizer uses whichever it prefers.  Emitted only for a
/// supported FS subset — non-MRT, non-image-sampling fragment
/// shaders (textured / MRT span is a follow-up; those keep the
/// per-pixel path).  Returns `Ok(())` without emitting for anything
/// out of scope, so `fs_span_main` is simply absent.
fn emit_fragment_span(
    clif_module: &mut ObjectModule,
    func: &atrium_spv_ir::Function,
) -> Result<(), BackendError> {
    if func.stage != ShaderStage::Fragment { return Ok(()); }
    // MRT (a colour output at a non-zero byte offset) needs a wider
    // per-lane colour slot than 16 B — out of scope for v1.
    if func.output_varying_byte_offset.values().any(|&o| o != 0) {
        return Ok(());
    }
    // Image sampling AND derivatives read helper / descriptor
    // pointers from the uniforms buffer via a hardcoded scalar param
    // index (params[1]) inside emit_inst; that index isn't anchored
    // to the span layout yet (it's `varying_stride` there), so skip
    // those shaders — they keep the per-pixel path.  (Derivatives
    // are inherently quad-based and excluded from the span fast path
    // anyway.)
    let uses_hardcoded_uniforms = func.blocks.values().any(|b|
        b.insts.iter().any(|i| matches!(i.op,
            Op::ImageHandle { .. } | Op::Derivative { .. })));
    if uses_hardcoded_uniforms { return Ok(()); }

    use cranelift_codegen::ir::types;
    use cranelift_codegen::ir::condcodes::IntCC;
    let pointer_type = clif_module.target_config().pointer_type();
    let call_conv = clif_module.isa().default_call_conv();
    let sig = build_span_signature(pointer_type, call_conv);
    let symbol_name = format!("{}_span", exported_symbol_name(func));

    let func_id = clif_module
        .declare_function(&symbol_name, Linkage::Export, &sig)
        .map_err(|e| BackendError::Internal(
            format!("declare_function({symbol_name}): {e}")))?;

    let mut ctx = ClifContext::new();
    ctx.func = ClifFunction::with_name_signature(
        UserFuncName::user(0, func_id.as_u32()), sig.clone());
    let mut builder_ctx = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);

        // ── Scaffold blocks. ────────────────────────────────────
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        let sp = builder.func.dfg.block_params(entry).to_vec();
        let header = builder.create_block();
        let lane = builder.append_block_param(header, types::I32);
        let maskcheck = builder.create_block();
        let latch = builder.create_block();
        let exit = builder.create_block();

        // One Cranelift block per IR block; the IR entry block maps
        // to a fresh body-entry block (the function entry block here
        // is the span scaffold, not the shader body).
        let mut block_map: HashMap<atrium_spv_ir::BlockId,
                                   cranelift_codegen::ir::Block> = HashMap::new();
        for (id, _) in &func.blocks {
            block_map.insert(*id, builder.create_block());
        }
        let body_entry = *block_map.get(&func.entry_block).unwrap();

        // entry: jump header(0)
        builder.switch_to_block(entry);
        let zero = builder.ins().iconst(types::I32, 0);
        builder.ins().jump(header, &[zero.into()]);

        // header(lane): if lane >= lane_count -> exit, else maskcheck
        builder.switch_to_block(header);
        let lane_count = sp[14];
        let done = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, lane, lane_count);
        builder.ins().brif(done, exit, &[], maskcheck, &[]);

        // maskcheck: if (mask >> lane) & 1 -> body_entry, else latch
        builder.switch_to_block(maskcheck);
        let mask = sp[8];
        let lane64 = builder.ins().uextend(types::I64, lane);
        let shifted = builder.ins().ushr(mask, lane64);
        let bit = builder.ins().band_imm(shifted, 1);
        let active = builder.ins().icmp_imm(IntCC::NotEqual, bit, 0);
        builder.ins().brif(active, body_entry, &[], latch, &[]);

        // body_entry: compute lane-relative anchors, then the shader
        // body (walked below) reads/writes through them.
        builder.switch_to_block(body_entry);
        let stride = sp[1];
        let voff = builder.ins().imul(lane, stride);
        let voff_p = builder.ins().uextend(pointer_type, voff);
        let in_varyings = builder.ins().iadd(sp[0], voff_p);
        let coff = builder.ins().imul_imm(lane, 16);
        let coff_p = builder.ins().uextend(pointer_type, coff);
        let out_color = builder.ins().iadd(sp[10], coff_p);
        let doff = builder.ins().imul_imm(lane, 4);
        let doff_p = builder.ins().uextend(pointer_type, doff);
        let out_depth = builder.ins().iadd(sp[11], doff_p);
        // gl_FragCoord SoA arrays (sp[4..8]) are f32-per-lane, so the
        // per-lane byte offset is the same lane*4 as out_depth.
        let frag_x = builder.ins().iadd(sp[4], doff_p);
        let frag_y = builder.ins().iadd(sp[5], doff_p);
        let frag_z = builder.ins().iadd(sp[6], doff_p);
        let frag_w = builder.ins().iadd(sp[7], doff_p);
        let anchors = FsAnchors {
            in_varyings,
            uniforms: sp[2],
            push: sp[3],
            out_color,
            out_depth,
            front_facing: sp[12],
            primitive_id: sp[13],
            frag_x, frag_y, frag_z, frag_w,
        };

        let mut translator = FnTranslator {
            stage: func.stage,
            local_size: func.local_size,
            ssbo_var_ptr: HashMap::new(),
            ssbo_var_size: HashMap::new(),
            guards: HashMap::new(),
            entry_block: body_entry,
            params: sp.clone(),
            scalars: HashMap::new(),
            vectors: HashMap::new(),
            pointers: HashMap::new(),
            block_map,
            image_handles: HashMap::new(),
            matrices: HashMap::new(),
            fs_anchors: Some(anchors),
            span_latch: Some(latch),
        };

        // Route Location-decorated I/O + gl_FragDepth to the
        // lane-relative anchors (mirrors emit_function's FS prologue).
        for &id in func.ubo_bindings.keys() {
            translator.pointers.insert(ValueId(id), (anchors.uniforms, uniform_block_offset(func, id)?));
        }
        for (&vid, &off) in &func.output_varying_byte_offset {
            translator.pointers.insert(vid, (out_color, off as i32));
        }
        for (&vid, &off) in &func.input_varying_byte_offset {
            translator.pointers.insert(vid, (in_varyings, off as i32));
        }
        if let Some(vid) = func.frag_depth_output {
            translator.pointers.insert(vid, (out_depth, 0));
        }

        // Walk + emit the shader body (terminating returns jump to
        // the latch via `span_latch`).
        emit_body_blocks(func, &mut translator, &mut builder)?;

        // latch: lane += 1; jump header
        builder.switch_to_block(latch);
        let next = builder.ins().iadd_imm(lane, 1);
        builder.ins().jump(header, &[next.into()]);

        // exit: return
        builder.switch_to_block(exit);
        builder.ins().return_(&[]);

        builder.seal_all_blocks();
        builder.finalize();
    }

    clif_module
        .define_function(func_id, &mut ctx)
        .map_err(|e| BackendError::Internal(
            format!("define_function({symbol_name}): {e:?}")))?;
    Ok(())
}

/// Declare Cranelift block param(s) for one Op::Phi
/// result. Scalars get one block param; vectors get one
/// per lane. Stored in translator.scalars / .vectors so
/// downstream uses look them up exactly like any other
/// computed Value.
fn declare_phi_block_param(
    cl_block: cranelift_codegen::ir::Block,
    result: &atrium_spv_ir::Value,
    builder: &mut FunctionBuilder,
    translator: &mut FnTranslator,
) -> Result<(), BackendError> {
    match &result.ty {
        Type::F32 => {
            let p = builder.append_block_param(cl_block, clif_types::F32);
            translator.scalars.insert(result.id, p);
        }
        Type::I32 | Type::U32 | Type::Bool => {
            let p = builder.append_block_param(cl_block, clif_types::I32);
            translator.scalars.insert(result.id, p);
        }
        Type::I64 | Type::U64 => {
            let p = builder.append_block_param(cl_block, clif_types::I64);
            translator.scalars.insert(result.id, p);
        }
        Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e) => {
            if !matches!(e, atrium_spv_ir::VecElement::F32 | atrium_spv_ir::VecElement::I32 | atrium_spv_ir::VecElement::U32) {
                return Err(BackendError::Unsupported(format!(
                    "Phi result of vector element {e:?} not supported",
                )));
            }
            let count = match &result.ty {
                Type::Vec2(_) => 2,
                Type::Vec3(_) => 3,
                Type::Vec4(_) => 4,
                _ => unreachable!(),
            };
            let mut lanes = Vec::with_capacity(count);
            for _ in 0..count {
                lanes.push(builder.append_block_param(cl_block, clif_types::F32));
            }
            translator.vectors.insert(result.id, lanes);
        }
        other => return Err(BackendError::Unsupported(format!(
            "Phi result of type {other:?} not supported",
        ))),
    }
    Ok(())
}

/// Collect the Cranelift values to pass as block-args
/// when branching from `source` to `target`. Reads each
/// leading Op::Phi in `target` and picks the arm with
/// `from == source`.
fn collect_phi_args(
    target: atrium_spv_ir::BlockId,
    source: atrium_spv_ir::BlockId,
    func: &atrium_spv_ir::Function,
    translator: &FnTranslator,
) -> Result<Vec<ClifValue>, BackendError> {
    let block = func.blocks.get(&target).ok_or_else(||
        BackendError::Internal(format!(
            "collect_phi_args: target block {target:?} missing",
        )))?;
    let mut args: Vec<ClifValue> = Vec::new();
    for inst in &block.insts {
        let arms = match &inst.op {
            Op::Phi(arms) => arms,
            _ => break, // phis lead the block
        };
        let arm = arms.iter().find(|a| a.from == source).ok_or_else(||
            BackendError::Internal(format!(
                "Op::Phi in block {target:?} has no arm from {source:?}",
            )))?;
        match &arm.value.ty {
            Type::F32 | Type::I32 | Type::U32 | Type::I64 | Type::U64
            | Type::Bool => {
                let v = translator.scalars.get(&arm.value.id).copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "Phi arm scalar {:?} not lowered yet",
                        arm.value.id)))?;
                args.push(v);
            }
            Type::Vec2(_) | Type::Vec3(_) | Type::Vec4(_) => {
                let lanes = translator.vectors.get(&arm.value.id)
                    .cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "Phi arm vector {:?} not lowered yet",
                        arm.value.id)))?;
                args.extend(lanes);
            }
            other => return Err(BackendError::Unsupported(format!(
                "Phi arm of type {other:?} not supported",
            ))),
        }
    }
    Ok(args)
}

/// Per-function translation state.
///
/// `scalars` and `vectors` are the IR ValueId → Cranelift
/// value maps. Scalars hold one ClifValue; vectors hold
/// up to 4 ClifValues (one per lane). We don't yet use
/// Cranelift's first-class SIMD types — keeping per-lane
/// scalars makes the OpStore lane-walking emission
/// trivial and lets the backend run on any target without
/// SIMD ISel concerns.
struct FnTranslator {
    stage: ShaderStage,
    /// Compute `LocalSize` (workgroup size) from the SPIR-V
    /// `OpExecutionMode`, threaded through by the frontend.
    /// `None` for non-compute and for compute functions that
    /// left LocalSize implicit; the backend folds this into
    /// `gl_GlobalInvocationID` codegen (multiplying
    /// WorkgroupId by LocalSize before adding LocalInvocationID).
    local_size: Option<(u32, u32, u32)>,
    /// Multi-binding compute: variable ValueId -> Cranelift
    /// pointer value loaded from the descriptor table.  Empty
    /// when the shader is single-binding (legacy params[2]
    /// path).  Populated by the entry-block prologue when
    /// `func.ssbo_bindings.len() >= 2`.
    ssbo_var_ptr: HashMap<u32, ClifValue>,
    /// StorageBuffer variable ValueId -> the binding's byte size,
    /// loaded with its base by the entry prologue (ABI v5 table).
    /// (and the table's out-of-bounds sink address).
    ssbo_var_size: HashMap<u32, (ClifValue, ClifValue)>,
    /// SSBO-derived pointers: their bounds. For these, `pointers`
    /// holds (buffer base, constant offset) and the dynamic offset
    /// lives here; every access is checked against the size
    /// (docs/spec/tier2-robust-access.md).
    guards: HashMap<ValueId, SsboGuard>,
    #[allow(dead_code)]
    entry_block: cranelift_codegen::ir::Block,
    params: Vec<ClifValue>,
    scalars: HashMap<ValueId, ClifValue>,
    vectors: HashMap<ValueId, Vec<ClifValue>>,
    /// IR Value (Pointer-typed) → (base Cranelift pointer
    /// value from `params`, byte offset). Populated by
    /// `Op::AccessChain` and on first reference to a bare
    /// Variable. `Op::Load` / `Op::Store` consult this map
    /// to find what `mem.load`/`mem.store` should target.
    pointers: HashMap<ValueId, (ClifValue, i32)>,
    /// IR BlockId → Cranelift block. Pre-populated for
    /// every IR block so terminators can branch freely.
    block_map: HashMap<atrium_spv_ir::BlockId,
                       cranelift_codegen::ir::Block>,
    /// IR Value (image / sampler / sampled-image handle) →
    /// the SPIR-V `(DescriptorSet, Binding)` it represents.
    /// Set by `Op::ImageHandle`; propagated unchanged by
    /// `Op::CombineSampledImage`; consumed by `Op::ImageSample*`
    /// + `Op::ImageFetch` to compute the descriptor-table
    /// offset.
    image_handles: HashMap<ValueId, (u32, u32)>,
    /// IR Value (`Mat4`-typed) → its four column vec4s,
    /// each stored as 4 lane `ClifValue`s. Populated by
    /// `Op::Load` of a Mat4; consumed by
    /// `Op::MatrixTimesVector`.
    matrices: HashMap<ValueId, Vec<Vec<ClifValue>>>,
    /// P2 span codegen: when `Some`, the fragment-stage I/O
    /// anchors (varyings-in / uniforms / push / colour-out /
    /// depth-out / front_facing / primitive_id) are taken from
    /// these lane-relative Cranelift values instead of the scalar
    /// `fs_main` param slots.  `None` for the scalar `fs_main` and
    /// every non-fragment stage — those keep the original
    /// `self.params[N]` mapping byte-for-byte.
    fs_anchors: Option<FsAnchors>,
    /// P2 span codegen: when `Some`, `Op::Return` jumps to this
    /// loop-latch block (advance to the next lane) instead of
    /// returning from the function.  `None` for the scalar path.
    span_latch: Option<cranelift_codegen::ir::Block>,
}

/// Lane-relative fragment I/O anchors for the span (`fs_main_span`)
/// entry.  Each is the Cranelift value the body's storage-param /
/// builtin lookups should use for the current lane.
#[derive(Clone, Copy)]
struct FsAnchors {
    in_varyings:  ClifValue, // varyings_soa + lane*stride
    uniforms:     ClifValue, // shared
    push:         ClifValue, // shared
    out_color:    ClifValue, // out_color_soa + lane*16
    out_depth:    ClifValue, // out_depth + lane*4
    front_facing: ClifValue, // shared
    primitive_id: ClifValue, // shared
    // gl_FragCoord SoA: pointers to *this lane's* f32 (base + lane*4).
    // Per-pixel, so loaded fresh each lane — the rasterizer already
    // fills fx/fy/fz/fw, the span entry just reads through these.
    frag_x:       ClifValue,
    frag_y:       ClifValue,
    frag_z:       ClifValue,
    frag_w:       ClifValue,
}

impl FnTranslator {
    fn emit_inst(
        &mut self,
        inst: &atrium_spv_ir::Inst,
        builder: &mut FunctionBuilder,
    ) -> Result<(), BackendError> {
        match &inst.op {
            Op::ConstInt { value, kind } => {
                use atrium_spv_ir::IntKind;
                let (clif_ty, narrowed) = match kind {
                    IntKind::I8 | IntKind::U8 | IntKind::I16 | IntKind::U16 => {
                        return Err(BackendError::Unsupported(format!(
                            "8/16-bit ConstInt {kind:?} not supported in cranelift backend"
                        )));
                    }
                    IntKind::I32 | IntKind::U32 =>
                        (clif_types::I32, (*value as i32) as i64),
                    IntKind::I64 | IntKind::U64 =>
                        (clif_types::I64, *value),
                };
                let v = builder.ins().iconst(clif_ty, narrowed);
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ConstInt without result Value".to_string()))?;
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::ConstFloat { value, kind: FloatKind::F32 } => {
                let v = builder.ins().f32const(*value as f32);
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ConstFloat without result Value".to_string()))?;
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::ConstFloat { value: _, kind: FloatKind::F16 | FloatKind::F64 } => {
                Err(BackendError::Unsupported(
                    "F16/F64 constants not supported in cranelift backend".to_string()))
            }
            Op::ConstNull => {
                // Typed zero (OpConstantNull, or OpUndef folded to
                // Null by the frontend — zero is a legal refinement
                // of undef). Scalars get a zero of their backing
                // type; vectors get zero lanes.
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ConstNull without result Value".to_string()))?;
                use atrium_spv_ir::Type;
                match &result.ty {
                    Type::Bool | Type::I32 | Type::U32 => {
                        let v = builder.ins().iconst(clif_types::I32, 0);
                        self.scalars.insert(result.id, v);
                    }
                    Type::I64 | Type::U64 => {
                        let v = builder.ins().iconst(clif_types::I64, 0);
                        self.scalars.insert(result.id, v);
                    }
                    Type::F32 => {
                        let v = builder.ins().f32const(0.0);
                        self.scalars.insert(result.id, v);
                    }
                    Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e) => {
                        let n = match &result.ty {
                            Type::Vec2(_) => 2,
                            Type::Vec3(_) => 3,
                            _ => 4,
                        };
                        use atrium_spv_ir::VecElement;
                        let mut lanes = Vec::with_capacity(n);
                        for _ in 0..n {
                            let v = match e {
                                VecElement::F32 => builder.ins().f32const(0.0),
                                VecElement::I32 | VecElement::U32 => builder.ins().iconst(clif_types::I32, 0),
                                other => {
                                    return Err(BackendError::Unsupported(format!(
                                        "ConstNull vector element {other:?} not supported",
                                    )));
                                }
                            };
                            lanes.push(v);
                        }
                        self.vectors.insert(result.id, lanes);
                    }
                    other => {
                        return Err(BackendError::Unsupported(format!(
                            "ConstNull of type {other:?} not supported",
                        )));
                    }
                }
                Ok(())
            }
            Op::ConstVec(elements) => {
                // SPIR-V OpCompositeConstruct flattens any vector
                // operand into its component lanes — e.g.
                // `vec4(vec2 v, f, f)` yields 4 lanes (v.x, v.y, f,
                // f).  Splat vector elements; push scalar elements.
                let mut lanes = Vec::with_capacity(elements.len());
                for e in elements {
                    if let Some(v) = self.scalars.get(&e.id).copied() {
                        lanes.push(v);
                    } else if let Some(vec_lanes) = self.vectors.get(&e.id).cloned() {
                        lanes.extend(vec_lanes);
                    } else {
                        return Err(BackendError::Internal(format!(
                            "ConstVec element {:?} not in scalars or vectors", e.id,
                        )));
                    }
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ConstVec without result Value".to_string()))?;
                self.vectors.insert(result.id, lanes);
                Ok(())
            }
            Op::Store { ptr, value } => {
                // Resolve pointer: any prior OpAccessChain has
                // landed (param, byte_offset) in self.pointers,
                // so use resolve_or_make_pointer to honour the
                // chain's offset rather than always writing at
                // the base.  Bare-Variable pointers (no chain)
                // fall through to offset 0.
                let bytes = match self.vectors.get(&value.id) {
                    Some(l) => 4 * l.len() as u32,
                    None => byte_width_for_scalar_ty(&value.ty)?,
                };
                let (ptr_param, base_off) = self.checked_pointer(builder, ptr, bytes)?;
                // Vector value: emit one store per lane at
                // consecutive 4-byte offsets.
                if let Some(lanes) = self.vectors.get(&value.id).cloned() {
                    let bytes_per_lane = 4;
                    for (i, lane) in lanes.iter().enumerate() {
                        let lane_off = base_off
                            .saturating_add((i as i32) * (bytes_per_lane as i32));
                        builder.ins().store(MemFlags::new(), *lane, ptr_param, lane_off);
                    }
                    return Ok(());
                }
                // Scalar value: one store sized to the pointee
                // type (f32 / i32 / u32 / bool -> 4 bytes;
                // i64 / u64 -> 8 bytes).
                if let Some(s) = self.scalars.get(&value.id).copied() {
                    if builder.func.dfg.value_type(s).bytes() != bytes {
                        return Err(BackendError::Unsupported(format!(
                            "Op::Store scalar width mismatch for {:?}",
                            value.ty,
                        )));
                    }
                    builder.ins().store(MemFlags::new(), s, ptr_param, base_off);
                    return Ok(());
                }
                Err(BackendError::Unsupported(format!(
                    "Op::Store value {:?} not in vectors or scalars maps",
                    value.id,
                )))
            }
            // OpAccessChain: produce a (param, offset)
            // pointer repr by adding the IR's resolved
            // byte_offset to the base pointer's existing
            // offset. The frontend has already resolved all
            // chain indices to a single byte_offset
            // (constraint B5).
            Op::AccessChain { base, byte_offset } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "AccessChain without result Value".to_string()))?;
                let (param, base_off) = self.resolve_or_make_pointer(base)?;
                let new_off = i32::try_from(*byte_offset).ok()
                    .and_then(|o| base_off.checked_add(o))
                    .ok_or_else(|| BackendError::Unsupported("AccessChain offset overflow".into()))?;
                self.pointers.insert(result.id, (param, new_off));
                if let Some(g) = self.guards.get(&base.id).copied() {
                    self.guards.insert(result.id, g);
                }
                Ok(())
            }
            Op::AtomicLoad(ptr) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "AtomicLoad without result".to_string()))?;
                reject_non_32bit_atomic(ptr, &[&result.ty])?;
                let addr = self.atomic_addr(builder, ptr)?;
                let v = builder.ins().atomic_load(
                    clif_types::I32, atomic_flags(), addr);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::AtomicStore { ptr, value } => {
                reject_non_32bit_atomic(ptr, &[&value.ty])?;
                let addr = self.atomic_addr(builder, ptr)?;
                let val = *self.scalars.get(&value.id).ok_or_else(||
                    BackendError::Internal(format!(
                        "AtomicStore value {:?} not in scalars", value.id)))?;
                builder.ins().atomic_store(atomic_flags(), val, addr);
                Ok(())
            }
            Op::AtomicCompareExchange { ptr, expected, desired } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "AtomicCompareExchange without result".to_string()))?;
                reject_non_32bit_atomic(ptr, &[&result.ty, &expected.ty, &desired.ty])?;
                let addr = self.atomic_addr(builder, ptr)?;
                let exp = *self.scalars.get(&expected.id).ok_or_else(||
                    BackendError::Internal(format!(
                        "AtomicCompareExchange expected {:?} not in scalars",
                        expected.id)))?;
                let des = *self.scalars.get(&desired.id).ok_or_else(||
                    BackendError::Internal(format!(
                        "AtomicCompareExchange desired {:?} not in scalars",
                        desired.id)))?;
                // A real compare-and-swap: invocations run on several
                // threads at once (parallel dispatch), so a load/select/
                // store sequence loses updates.
                let old = builder.ins().atomic_cas(atomic_flags(), addr, exp, des);
                self.scalars.insert(result.id, old);
                Ok(())
            }
            Op::AtomicIAdd { ptr, value }
            | Op::AtomicAnd { ptr, value }
            | Op::AtomicOr  { ptr, value }
            | Op::AtomicXor { ptr, value }
            | Op::AtomicSMin { ptr, value }
            | Op::AtomicSMax { ptr, value }
            | Op::AtomicUMin { ptr, value }
            | Op::AtomicUMax { ptr, value }
            | Op::AtomicExchange { ptr, value } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "Atomic op without result".to_string()))?;
                reject_non_32bit_atomic(ptr, &[&result.ty, &value.ty])?;
                let addr = self.atomic_addr(builder, ptr)?;
                let val = *self.scalars.get(&value.id).ok_or_else(||
                    BackendError::Internal(format!(
                        "Atomic value {:?} not in scalars",
                        value.id)))?;
                use cranelift_codegen::ir::AtomicRmwOp as R;
                // Real read-modify-write (LSE or LL/SC on aarch64, lock
                // prefix / cmpxchg loop on x86): invocations run on
                // several threads at once, so load/op/store loses updates.
                let op = match &inst.op {
                    Op::AtomicIAdd { .. } => R::Add,
                    Op::AtomicAnd  { .. } => R::And,
                    Op::AtomicOr   { .. } => R::Or,
                    Op::AtomicXor  { .. } => R::Xor,
                    Op::AtomicSMin { .. } => R::Smin,
                    Op::AtomicSMax { .. } => R::Smax,
                    Op::AtomicUMin { .. } => R::Umin,
                    Op::AtomicUMax { .. } => R::Umax,
                    Op::AtomicExchange { .. } => R::Xchg,
                    _ => unreachable!(),
                };
                let old = builder.ins().atomic_rmw(
                    clif_types::I32, atomic_flags(), op, addr, val);
                // SPIR-V returns the OLD value.
                self.scalars.insert(result.id, old);
                Ok(())
            }
            Op::LocalAlloc { offset, bytes } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "LocalAlloc without result".to_string()))?;
                // One cranelift stack slot per allocation (the
                // frontend's offsets partition a shared scratch
                // area; per-slot here is equivalent and lets
                // cranelift do its own frame layout).
                let _ = offset;
                let slot = builder.func.create_sized_stack_slot(
                    StackSlotData::new(
                        StackSlotKind::ExplicitSlot, *bytes, 4));
                let addr = builder.ins().stack_addr(
                    clif_types::I64, slot, 0);
                self.pointers.insert(result.id, (addr, 0));
                Ok(())
            }
            Op::PtrOffsetDynamic { base, index, stride } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "PtrOffsetDynamic without result".to_string()))?;
                let (base_ptr, base_off) = self.resolve_or_make_pointer(base)?;
                let idx = *self.scalars.get(&index.id).ok_or_else(||
                    BackendError::Internal(format!(
                        "PtrOffsetDynamic index {:?} not in scalars",
                        index.id)))?;
                // Widen the 32-bit index to 64-bit so the
                // address arithmetic doesn't truncate.
                // Cranelift's pointer type on aarch64 is I64.
                let idx_ext = builder.ins().uextend(clif_types::I64, idx);
                // Scale by stride.  Use shift for power-of-
                // two; imul otherwise (matches bespoke's
                // shift-or-madd plan).
                let scaled = if stride.is_power_of_two() {
                    let log2 = stride.trailing_zeros() as i64;
                    if log2 == 0 {
                        idx_ext
                    } else {
                        builder.ins().ishl_imm(idx_ext, log2)
                    }
                } else {
                    let s = builder.ins().iconst(
                        clif_types::I64, *stride as i64);
                    builder.ins().imul(idx_ext, s)
                };
                if let Some(g) = self.guards.get(&base.id).copied() {
                    // SSBO: accumulate the dynamic offset; the base
                    // stays the buffer's for the bounds check.
                    let doff = match g.doff {
                        Some(d) => builder.ins().iadd(d, scaled),
                        None => scaled,
                    };
                    self.pointers.insert(result.id, (base_ptr, base_off));
                    self.guards.insert(result.id, SsboGuard { doff: Some(doff), ..g });
                    return Ok(());
                }
                let addr = builder.ins().iadd(base_ptr, scaled);
                // Stash as a pointer with the residual
                // constant offset; downstream Load/Store
                // applies base_off as the load-offset
                // operand.
                self.pointers.insert(result.id, (addr, base_off));
                Ok(())
            }
            // Op::LoadBuiltin: pull a stage built-in value
            // (WorkgroupId, LocalInvocationId, GlobalInvocationId,
            // VertexIndex, InstanceIndex) from the appropriate
            // stage-ABI parameter slot rather than from memory.
            // Param layout per build_signature:
            //   Vertex   params: in_attributes, in_attr_strides,
            //                    uniforms, push_constants,
            //                    vertex_index, instance_index, ...
            //   Compute  params: uniforms, push_constants, out_buffer,
            //                    workgroup_id[0..2], local_id[0..2]
            Op::LoadBuiltin(kind) => {
                use atrium_spv_ir::BuiltinKind as BK;
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "LoadBuiltin without result Value".to_string()))?;
                match (self.stage, kind) {
                    (ShaderStage::Compute, BK::WorkgroupId) => {
                        // Vec3<uint> from params[3..6].
                        self.vectors.insert(result.id, vec![
                            self.params[3], self.params[4], self.params[5],
                        ]);
                    }
                    (ShaderStage::Compute, BK::NumWorkgroups) => {
                        // Call `atrium_num_workgroups(out: *mut u32)` via the
                        // second word of the SSBO descriptor-table header
                        // (`[params[2] - 8]`) so the flat-blob path stays
                        // relocation-free.  When `params[2]` is null or the
                        // slot is 0 (plain `SsboTable::new`), fall back to
                        // `[1, 1, 1]`.
                        let out_table = self.params[2];
                        let ptr_ty = builder.func.dfg.value_type(out_table);
                        let check_fn_block = builder.create_block();
                        let call_block = builder.create_block();
                        builder.append_block_param(call_block, ptr_ty);
                        let fallback_block = builder.create_block();
                        let merge_block = builder.create_block();
                        for _ in 0..3 {
                            builder.append_block_param(merge_block, clif_types::I32);
                        }

                        let zero_ptr = builder.ins().iconst(ptr_ty, 0);
                        let has_table = builder.ins().icmp(
                            IntCC::NotEqual, out_table, zero_ptr);
                        builder.ins().brif(
                            has_table, check_fn_block, &[], fallback_block, &[]);

                        builder.switch_to_block(check_fn_block);
                        let fn_ptr = builder.ins().load(
                            ptr_ty, MemFlags::new(), out_table,
                            SSBO_NUM_WORKGROUPS_OFFSET_I32);
                        let zero_fn = builder.ins().iconst(ptr_ty, 0);
                        let has_fn = builder.ins().icmp(
                            IntCC::NotEqual, fn_ptr, zero_fn);
                        builder.ins().brif(
                            has_fn, call_block, &[fn_ptr.into()],
                            fallback_block, &[]);

                        builder.switch_to_block(call_block);
                        let callee = builder.block_params(call_block)[0];
                        let slot = builder.create_sized_stack_slot(
                            StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                        let out_ptr = builder.ins().stack_addr(ptr_ty, slot, 0);
                        let mut call_sig = Signature::new(CallConv::SystemV);
                        call_sig.params.push(AbiParam::new(ptr_ty));
                        let sig_ref = builder.import_signature(call_sig);
                        builder.ins().call_indirect(sig_ref, callee, &[out_ptr]);
                        let x = builder.ins().load(
                            clif_types::I32, MemFlags::new(), out_ptr, 0);
                        let y = builder.ins().load(
                            clif_types::I32, MemFlags::new(), out_ptr, 4);
                        let z = builder.ins().load(
                            clif_types::I32, MemFlags::new(), out_ptr, 8);
                        builder.ins().jump(
                            merge_block, &[x.into(), y.into(), z.into()]);

                        builder.switch_to_block(fallback_block);
                        let one = builder.ins().iconst(clif_types::I32, 1);
                        builder.ins().jump(
                            merge_block, &[one.into(), one.into(), one.into()]);

                        builder.switch_to_block(merge_block);
                        let lanes = builder.block_params(merge_block).to_vec();
                        self.vectors.insert(result.id, lanes);
                    }
                    (ShaderStage::Compute, BK::LocalInvocationId) => {
                        // Vec3<uint> from params[6..9].
                        self.vectors.insert(result.id, vec![
                            self.params[6], self.params[7], self.params[8],
                        ]);
                    }
                    (ShaderStage::Compute, BK::GlobalInvocationId) => {
                        // gl_GlobalInvocationID =
                        //   WorkgroupID * WorkGroupSize + LocalInvocationID
                        //
                        // WorkGroupSize comes from the SPIR-V
                        // OpExecutionMode LocalSize, which the
                        // frontend stamps onto func.local_size and
                        // we cached on the FnTranslator. Missing
                        // (non-compute, or compute that left
                        // LocalSize implicit) -> default (1,1,1)
                        // which folds the multiply away.
                        let ls = self.local_size.unwrap_or((1, 1, 1));
                        let ls_arr = [ls.0, ls.1, ls.2];
                        let lanes = (0..3).map(|i| {
                            let wg = self.params[3 + i];
                            let li = self.params[6 + i];
                            if ls_arr[i] == 1 {
                                builder.ins().iadd(wg, li)
                            } else {
                                let ls_c = builder.ins().iconst(
                                    clif_types::I32, ls_arr[i] as i64);
                                let scaled = builder.ins().imul(wg, ls_c);
                                builder.ins().iadd(scaled, li)
                            }
                        }).collect();
                        self.vectors.insert(result.id, lanes);
                    }
                    (ShaderStage::Compute, BK::WorkgroupSize) => {
                        // uvec3 from func.local_size --
                        // pure compile-time constants.
                        let ls = self.local_size.unwrap_or((1, 1, 1));
                        let lanes: Vec<ClifValue> = [ls.0, ls.1, ls.2].iter()
                            .map(|v| builder.ins().iconst(
                                clif_types::I32, *v as i64))
                            .collect();
                        self.vectors.insert(result.id, lanes);
                    }
                    (ShaderStage::Compute, BK::LocalInvocationIndex) => {
                        // index = lz * (sx*sy) + ly * sx + lx
                        // (lid.x@params[6], lid.y@params[7], lid.z@params[8])
                        let ls = self.local_size.unwrap_or((1, 1, 1));
                        let sx = ls.0;
                        let sy = ls.1;
                        let sxsy = sx.saturating_mul(sy);
                        let lx = self.params[6];
                        let ly = self.params[7];
                        let lz = self.params[8];
                        let v = if sx == 1 && sy == 1 {
                            // lid.x = 0 always (LocalSize.x=1
                            // means there's only one x lane);
                            // index = lid.z.
                            lz
                        } else if sy == 1 {
                            let sx_c = builder.ins().iconst(
                                clif_types::I32, sx as i64);
                            let lz_scaled = builder.ins().imul(lz, sx_c);
                            builder.ins().iadd(lz_scaled, lx)
                        } else {
                            let sxsy_c = builder.ins().iconst(
                                clif_types::I32, sxsy as i64);
                            let sx_c = builder.ins().iconst(
                                clif_types::I32, sx as i64);
                            let lz_term = builder.ins().imul(lz, sxsy_c);
                            let ly_term = builder.ins().imul(ly, sx_c);
                            let partial = builder.ins().iadd(lz_term, ly_term);
                            builder.ins().iadd(partial, lx)
                        };
                        self.scalars.insert(result.id, v);
                    }
                    (ShaderStage::Vertex, BK::VertexIndex) => {
                        // Scalar uint from params[4].
                        self.scalars.insert(result.id, self.params[4]);
                    }
                    (ShaderStage::Vertex, BK::InstanceIndex) => {
                        // Scalar uint from params[5].
                        self.scalars.insert(result.id, self.params[5]);
                    }
                    (ShaderStage::Vertex, BK::BaseInstance)
                    | (ShaderStage::Vertex, BK::BaseVertex)
                    | (ShaderStage::Vertex, BK::DrawIndex) => {
                        // 0 for a direct (non-indirect, firstInstance=
                        // firstVertex=0) draw.  params[4]/[5] already
                        // carry the absolute VertexIndex/InstanceIndex,
                        // so Slang's `Index - Base` recovers the
                        // intended value.  (Indirect / firstInstance!=0
                        // draws would thread the real base through a
                        // param; not yet wired.)
                        let z = builder.ins().iconst(clif_types::I32, 0);
                        self.scalars.insert(result.id, z);
                    }
                    (ShaderStage::Fragment, BK::FrontFacing) => {
                        // gl_FrontFacing -- scalar FS param index 10
                        // (1 = front, 0 = back), or the span anchor.
                        // An i32 so it feeds OpSelect / comparisons
                        // as the IR's i32-materialised Bool.
                        let v = self.fs_anchors.map(|a| a.front_facing)
                            .unwrap_or(self.params[10]);
                        self.scalars.insert(result.id, v);
                    }
                    (ShaderStage::Fragment, BK::PrimitiveId) => {
                        // gl_PrimitiveID -- scalar FS param index 11
                        // (0-based primitive index), or span anchor.
                        let v = self.fs_anchors.map(|a| a.primitive_id)
                            .unwrap_or(self.params[11]);
                        self.scalars.insert(result.id, v);
                    }
                    (ShaderStage::Fragment, BK::FragCoord) => {
                        // gl_FragCoord -- vec4 {x, y, z, w}. Per-pixel, so
                        // unlike FrontFacing / PrimitiveId it is never a
                        // shared anchor value:
                        //   * scalar (per-pixel) entry: frag_coord arrives by
                        //     value as params 3..6.
                        //   * span (SoA) entry: load this lane's f32 from the
                        //     lane-relative frag_x/y/z/w anchor pointers.
                        let lanes = if let Some(a) = self.fs_anchors {
                            let ld = |b: &mut FunctionBuilder, p: ClifValue|
                                b.ins().load(clif_types::F32, MemFlags::new(), p, 0);
                            vec![
                                ld(builder, a.frag_x), ld(builder, a.frag_y),
                                ld(builder, a.frag_z), ld(builder, a.frag_w),
                            ]
                        } else {
                            vec![
                                self.params[3], self.params[4],
                                self.params[5], self.params[6],
                            ]
                        };
                        self.vectors.insert(result.id, lanes);
                    }
                    (stage, kind) => {
                        return Err(BackendError::Unsupported(format!(
                            "LoadBuiltin({kind:?}) not supported for stage {stage:?}",
                        )));
                    }
                }
                Ok(())
            }
            // OpLoad: read a leaf value through a pointer.
            // The result type is the Pointer's pointee
            // recorded on the result Value.
            Op::Load(ptr) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "Load without result Value".to_string()))?;
                let pointee = match &ptr.ty {
                    Type::Pointer(_, inner) => (**inner).clone(),
                    other => return Err(BackendError::Unsupported(format!(
                        "Op::Load pointer Value is not Pointer-typed: {other:?}",
                    ))),
                };
                let bytes = match &pointee {
                    Type::F32 | Type::I32 | Type::U32 | Type::Bool => 4,
                    Type::Vec2(_) => 8,
                    Type::Vec3(_) => 12,
                    Type::Vec4(_) => 16,
                    Type::Mat4(_) => 64,
                    other if self.guards.contains_key(&ptr.id) =>
                        return Err(BackendError::Unsupported(format!(
                            "StorageBuffer load of {other:?}"))),
                    _ => 0,
                };
                let (param, off) = self.checked_pointer(builder, ptr, bytes)?;
                match &pointee {
                    Type::F32 => {
                        let v = builder.ins().load(
                            clif_types::F32, MemFlags::new(), param, off);
                        self.scalars.insert(result.id, v);
                    }
                    Type::I32 | Type::U32 | Type::Bool => {
                        let v = builder.ins().load(
                            clif_types::I32, MemFlags::new(), param, off);
                        self.scalars.insert(result.id, v);
                    }
                    Type::Vec2(e) | Type::Vec3(e) | Type::Vec4(e) => {
                        // Lane type from the vector's ELEMENT type —
                        // uint4/int4 vectors (e.g. push-constant
                        // `dims`) must load as I32 lanes, not F32:
                        // a mistyped lane poisons every downstream
                        // int op (icmp/isub on f32 = verifier error).
                        use atrium_spv_ir::VecElement;
                        let lane_ty = match e {
                            VecElement::F32 => clif_types::F32,
                            VecElement::I32 | VecElement::U32 => clif_types::I32,
                            other => return Err(BackendError::Unsupported(format!(
                                "vector load with {other:?} lanes not supported",
                            ))),
                        };
                        let lane_count = match &pointee {
                            Type::Vec2(_) => 2usize,
                            Type::Vec3(_) => 3usize,
                            Type::Vec4(_) => 4usize,
                            _ => unreachable!(),
                        };
                        let mut lanes = Vec::with_capacity(lane_count);
                        for i in 0..lane_count {
                            let lane_off = off.saturating_add((i * 4) as i32);
                            let v = builder.ins().load(
                                lane_ty, MemFlags::new(), param, lane_off);
                            lanes.push(v);
                        }
                        self.vectors.insert(result.id, lanes);
                    }
                    Type::Mat4(_) => {
                        // Materialise the matrix as 4 column
                        // vec4s stored in the matrices side
                        // table. 16-byte column stride per
                        // SPIR-V's canonical std140-ish
                        // layout (also matches the v1
                        // host-side packing convention).
                        let mut columns = Vec::with_capacity(4);
                        for c in 0..4usize {
                            let col_base = off.saturating_add((c * 16) as i32);
                            let mut lanes = Vec::with_capacity(4);
                            for i in 0..4usize {
                                let lane_off = col_base
                                    .saturating_add((i * 4) as i32);
                                let v = builder.ins().load(
                                    clif_types::F32, MemFlags::new(),
                                    param, lane_off);
                                lanes.push(v);
                            }
                            columns.push(lanes);
                        }
                        self.matrices.insert(result.id, columns);
                    }
                    other => return Err(BackendError::Unsupported(format!(
                        "Op::Load of pointee type {other:?} not supported",
                    ))),
                }
                Ok(())
            }
            // Op::Branch / Op::BranchCond / Op::Switch are
            // handled at the caller level in `emit_function`
            // so it can collect Phi-args from the target
            // block(s) before emitting `jump` / `brif` /
            // br-table chain.
            Op::Branch(_) | Op::BranchCond { .. }
            | Op::Switch { .. } => Ok(()),
            // Op::Phi is materialised as a Cranelift block
            // param at block entry; the Inst itself is a
            // no-op at this point.
            Op::Phi(_) => Ok(()),
            // Memory-only fence: CPU dispatcher runs invocations serially or per-workgroup
            // with atomic coherence, so no runtime call is needed.
            Op::MemoryBarrier => Ok(()),
            Op::Barrier => {
                // Workgroup-scope control barrier.  Same v2-ABI
                // call-through-descriptor-table approach as the
                // bespoke backend's Op::Barrier emit (Arc 150):
                // load `atrium_barrier` fn ptr from
                // `[uniforms + IMG_TABLE_BARRIER_OFFSET]` and
                // call indirect.  uniforms == self.params[0]
                // for compute (same X0 convention bespoke uses,
                // arrived through the image-table base set up
                // by Tier2Backend::dispatch_compute).
                //
                // Signature: `extern "C" fn()` -- no args, no
                // return.  We import an empty Cranelift
                // signature once and reuse it.
                let img_table = self.params[0];
                let ptr_ty = builder.func.dfg.value_type(img_table);
                let fn_ptr = builder.ins().load(
                    ptr_ty,
                    cranelift_codegen::ir::MemFlags::new(),
                    img_table,
                    IMG_TABLE_BARRIER_OFFSET_I32,
                );
                let sig = cranelift_codegen::ir::Signature::new(
                    cranelift_codegen::isa::CallConv::SystemV,
                );
                let sig_ref = builder.import_signature(sig);
                builder.ins().call_indirect(sig_ref, fn_ptr, &[]);
                Ok(())
            }
            Op::Return => {
                // P2 span: a per-lane "return" advances to the next
                // lane (jump to the loop latch) rather than exiting
                // the whole span function.
                if let Some(latch) = self.span_latch {
                    builder.ins().jump(latch, &[]);
                } else {
                    builder.ins().return_(&[]);
                }
                Ok(())
            }
            Op::ReturnValue(_) => {
                Err(BackendError::Unsupported(
                    "ReturnValue not supported in phase 2 v2 (void shaders only)"
                        .to_string()))
            }
            // ── Float arithmetic (phase 2 v6) ───────────
            //
            // Scalar f32 binops: look up both operands
            // from the scalars map, emit the Cranelift
            // arithmetic instruction, cache the result.
            // Vec arithmetic is the next widening; the
            // bin/unop helper would walk both vectors
            // lane-by-lane.
            // Float arithmetic is polymorphic by operand
            // type — SPIR-V's OpFAdd works on scalar f32
            // AND vec[2,3,4]<f32>. The dispatch helper
            // checks whether the operands live in
            // `scalars` (lane count 1) or `vectors`
            // (lane count >= 2) and walks lanes
            // accordingly.
            // Integer arithmetic. All scalar; vec int
            // ops would lane-walk like float, but we
            // don't support vec ints yet.
            Op::IAdd(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().iadd(x, y)),
            Op::ISub(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().isub(x, y)),
            Op::IMul(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().imul(x, y)),
            Op::SDiv(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().sdiv(x, y)),
            Op::UDiv(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().udiv(x, y)),
            Op::SMod(a, b) => {
                // Arc 63: OpSMod is floored remainder (same
                // sign as divisor), not truncated.  Cranelift's
                // `srem` gives truncated; apply the sign-adjust
                // correction:
                //   r = srem(x, y)
                //   need_adjust = (r != 0) && (sign(r) != sign(y))
                //   result = need_adjust ? r + y : r
                // The frontend lowers OpSMod with the same
                // adjust before emission (Arc 50) so this path
                // is effectively dead from real shaders -- but
                // fixing it defends against hand-crafted IR
                // modules that emit Op::SMod directly.
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("SMod without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "SMod lhs {:?} not in scalars", a.id)))?;
                let bv = self.scalars.get(&b.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "SMod rhs {:?} not in scalars", b.id)))?;
                let r = builder.ins().srem(av, bv);
                let zero = builder.ins().iconst(clif_types::I32, 0);
                let signs_differ = {
                    let xored = builder.ins().bxor(r, bv);
                    builder.ins().icmp(IntCC::SignedLessThan, xored, zero)
                };
                let r_nonzero = builder.ins().icmp(IntCC::NotEqual, r, zero);
                let need_adjust = builder.ins().band(signs_differ, r_nonzero);
                let adjusted = builder.ins().iadd(r, bv);
                let v = builder.ins().select(need_adjust, adjusted, r);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::UMod(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().urem(x, y)),
            Op::INeg(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("INeg without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "INeg operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().ineg(av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            // Bitwise + shifts. Shift amounts in Cranelift
            // are taken modulo the type width; our SPIR-V
            // shift ops have the same semantics for in-range
            // amounts (out-of-range is undefined in SPIR-V).
            Op::BitAnd(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().band(x, y)),
            Op::BitOr(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().bor(x, y)),
            Op::BitXor(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().bxor(x, y)),
            Op::BitNot(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("BitNot without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "BitNot operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().bnot(av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::Clz(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("Clz without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "Clz operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().clz(av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::Rbit(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("Rbit without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "Rbit operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().bitrev(av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            // PackHalf2x16 / UnpackHalf2x16: Cranelift doesn't
            // lower fdemote.f16 / fpromote.f16 on every ISA, so
            // the f32<->f16 conversions are done in integer IR
            // (see f32_to_f16_bits / f16_bits_to_f32). Same
            // results as hardware FCVT (round-to-nearest-even)
            // for every non-NaN input; NaNs become the quiet
            // NaN 0x7e00 with the sign kept.
            Op::PackHalf2x16(v) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("PackHalf2x16 without result".into()))?;
                let lanes = self.vectors.get(&v.id).cloned().ok_or_else(||
                    BackendError::Internal(format!(
                        "PackHalf2x16 operand {:?} not a vector", v.id)))?;
                if lanes.len() < 2 {
                    return Err(BackendError::Unsupported(format!(
                        "PackHalf2x16 needs a vec2, got {} lanes", lanes.len())));
                }
                let lo = f32_to_f16_bits(builder, lanes[0]);
                let hi = f32_to_f16_bits(builder, lanes[1]);
                let hi = builder.ins().ishl_imm(hi, 16);
                let v = builder.ins().bor(lo, hi);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::UnpackHalf2x16(v) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("UnpackHalf2x16 without result".into()))?;
                let w = self.scalars.get(&v.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "UnpackHalf2x16 operand {:?} not in scalars", v.id)))?;
                let lo = builder.ins().band_imm(w, 0xffff);
                let hi = builder.ins().ushr_imm(w, 16);
                let l0 = f16_bits_to_f32(builder, lo);
                let l1 = f16_bits_to_f32(builder, hi);
                self.vectors.insert(result.id, vec![l0, l1]);
                Ok(())
            }
            Op::Shl(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().ishl(x, y)),
            Op::LShr(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().ushr(x, y)),
            Op::AShr(a, b) => self.emit_int_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().sshr(x, y)),
            // Int↔float conversions. Cranelift's
            // fcvt_to_sint/fcvt_to_uint trap on NaN; SPIR-V
            // says NaN→0 (saturated). Use the saturating
            // variants to match.
            Op::ConvertSToF(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("ConvertSToF without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "ConvertSToF operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().fcvt_from_sint(clif_types::F32, av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::ConvertUToF(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("ConvertUToF without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "ConvertUToF operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().fcvt_from_uint(clif_types::F32, av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::ConvertFToS(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("ConvertFToS without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "ConvertFToS operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().fcvt_to_sint_sat(clif_types::I32, av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::ConvertFToU(a) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("ConvertFToU without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Internal(format!(
                        "ConvertFToU operand {:?} not in scalars", a.id)))?;
                let v = builder.ins().fcvt_to_uint_sat(clif_types::I32, av);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::Bitcast(a, target_ty) => {
                // Pure reinterpret between 32-bit scalars or equal-lane
                // 32-bit vectors in Cranelift IR.
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("Bitcast without result".into()))?;
                use atrium_spv_ir::VecElement as VE;
                let lane_clif = |elem: VE| -> Result<clif_types::Type, BackendError> {
                    match elem {
                        VE::F32 => Ok(clif_types::F32),
                        VE::I32 | VE::U32 => Ok(clif_types::I32),
                        other => Err(BackendError::Unsupported(format!(
                            "Bitcast: unsupported vector element {other:?}"
                        ))),
                    }
                };
                let vec_shape = |ty: &Type| match ty {
                    Type::Vec2(e) => Some((2usize, *e)),
                    Type::Vec3(e) => Some((3, *e)),
                    Type::Vec4(e) => Some((4, *e)),
                    _ => None,
                };
                let scalar_clif = |ty: &Type| -> Result<clif_types::Type, BackendError> {
                    match ty {
                        Type::F32 => Ok(clif_types::F32),
                        Type::I32 | Type::U32 => Ok(clif_types::I32),
                        other => Err(BackendError::Unsupported(format!(
                            "Bitcast: unsupported scalar type {other:?}"
                        ))),
                    }
                };
                match (vec_shape(&a.ty), vec_shape(target_ty)) {
                    (Some((src_n, src_e)), Some((dst_n, dst_e))) => {
                        let from = lane_clif(src_e)?;
                        let to = lane_clif(dst_e)?;
                        if src_n != dst_n {
                            return Err(BackendError::Unsupported(format!(
                                "Bitcast: mismatched vector lane counts {:?} -> {:?}",
                                a.ty, target_ty
                            )));
                        }
                        let lanes = self.vectors.get(&a.id).cloned().ok_or_else(||
                            BackendError::Internal(format!(
                                "Bitcast vector operand {:?} not in vectors", a.id)))?;
                        if lanes.len() != dst_n {
                            return Err(BackendError::Internal(format!(
                                "Bitcast vector operand {:?} lane count {} != {}",
                                a.id, lanes.len(), dst_n
                            )));
                        }
                        let out: Vec<ClifValue> = if from == to {
                            lanes
                        } else {
                            lanes.into_iter()
                                .map(|lv| builder.ins().bitcast(to, MemFlags::new(), lv))
                                .collect()
                        };
                        self.vectors.insert(result.id, out);
                        Ok(())
                    }
                    (None, None) => {
                        let from = scalar_clif(&a.ty)?;
                        let to = scalar_clif(target_ty)?;
                        let av = self.scalars.get(&a.id).copied().ok_or_else(||
                            BackendError::Internal(format!(
                                "Bitcast operand {:?} not in scalars", a.id)))?;
                        let v = if from == to {
                            av
                        } else {
                            builder.ins().bitcast(to, MemFlags::new(), av)
                        };
                        self.scalars.insert(result.id, v);
                        Ok(())
                    }
                    _ => Err(BackendError::Unsupported(format!(
                        "Bitcast {:?} -> {:?} not supported", a.ty, target_ty
                    ))),
                }
            }
            // Integer comparisons → Bool (i32 0/1 per B4).
            Op::IEq(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::Equal),
            Op::INe(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::NotEqual),
            Op::SLt(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::SignedLessThan),
            Op::SLe(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::SignedLessThanOrEqual),
            Op::SGt(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::SignedGreaterThan),
            Op::SGe(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::SignedGreaterThanOrEqual),
            Op::ULt(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::UnsignedLessThan),
            Op::ULe(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::UnsignedLessThanOrEqual),
            Op::UGt(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::UnsignedGreaterThan),
            Op::UGe(a, b) => self.emit_icmp(
                builder, &inst.result, a, b, IntCC::UnsignedGreaterThanOrEqual),
            Op::FAdd(a, b) => self.emit_float_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().fadd(x, y),
            ),
            Op::FSub(a, b) => self.emit_float_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().fsub(x, y),
            ),
            Op::FMul(a, b) => self.emit_float_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().fmul(x, y),
            ),
            Op::FDiv(a, b) => self.emit_float_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().fdiv(x, y),
            ),
            // Fused multiply-add a*b+c (scalar only, from the FMA-fusion
            // pass) → one cranelift `fma` (lowers to FMADD), single rounding.
            Op::Fma(a, b, c) => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal("fma without result".into()))?;
                let av = self.scalars.get(&a.id).copied().ok_or_else(||
                    BackendError::Unsupported(format!("fma a {:?} not scalar", a.id)))?;
                let bv = self.scalars.get(&b.id).copied().ok_or_else(||
                    BackendError::Unsupported(format!("fma b {:?} not scalar", b.id)))?;
                let cv = self.scalars.get(&c.id).copied().ok_or_else(||
                    BackendError::Unsupported(format!("fma c {:?} not scalar", c.id)))?;
                let v = builder.ins().fma(av, bv, cv);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            Op::FNeg(a) => self.emit_float_unop(
                builder, &inst.result, a, |b, x| b.ins().fneg(x),
            ),
            Op::FAbs(a) => self.emit_float_unop(
                builder, &inst.result, a, |b, x| b.ins().fabs(x),
            ),
            Op::FSqrt(a) => self.emit_float_unop(
                builder, &inst.result, a, |b, x| b.ins().sqrt(x),
            ),
            Op::FFloor(a) => self.emit_float_unop(
                builder, &inst.result, a, |b, x| b.ins().floor(x),
            ),
            Op::FCeil(a) => self.emit_float_unop(
                builder, &inst.result, a, |b, x| b.ins().ceil(x),
            ),
            Op::FTrunc(a) => self.emit_float_unop(
                builder, &inst.result, a, |b, x| b.ins().trunc(x),
            ),
            Op::FMin(a, b) => self.emit_float_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().fmin(x, y),
            ),
            Op::FMax(a, b) => self.emit_float_binop(
                builder, &inst.result, a, b, |b, x, y| b.ins().fmax(x, y),
            ),
            // Float comparisons (constraint B4: result
            // is i32 0/1). Cranelift's fcmp produces an
            // I8 boolean; we uextend to I32 to match our
            // Bool storage convention.
            Op::FOrdEq(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::Equal),
            Op::FOrdNe(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::OrderedNotEqual),
            Op::FOrdLt(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::LessThan),
            Op::FOrdLe(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::LessThanOrEqual),
            Op::FOrdGt(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::GreaterThan),
            Op::FOrdGe(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::GreaterThanOrEqual),
            Op::FUnordEq(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::UnorderedOrEqual),
            Op::FUnordNe(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::NotEqual),
            Op::FUnordLt(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::UnorderedOrLessThan),
            Op::FUnordLe(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::UnorderedOrLessThanOrEqual),
            Op::FUnordGt(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::UnorderedOrGreaterThan),
            Op::FUnordGe(a, b) => self.emit_fcmp(builder, &inst.result, a, b, FloatCC::UnorderedOrGreaterThanOrEqual),

            // OpSelect: cond ? t : f. Cranelift's select
            // takes any integer ctrl; non-zero selects t.
            // Per constraint B4, Bool is i32 0/1, so a
            // direct pass through works.
            Op::Select { cond, t_val, f_val } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "Select without result Value".to_string()))?;
                let cv = self.scalars.get(&cond.id).copied().ok_or_else(||
                    BackendError::Unsupported(format!(
                        "Select cond id {:?} not in scalars (per-lane vec \
                         cond not supported yet)", cond.id,
                    )))?;
                // Vec select: lane-walk if both t_val and
                // f_val are vectors.
                if let (Some(t_lanes), Some(f_lanes)) =
                    (self.vectors.get(&t_val.id).cloned(),
                     self.vectors.get(&f_val.id).cloned())
                {
                    if t_lanes.len() != f_lanes.len() {
                        return Err(BackendError::Unsupported(format!(
                            "Select vec lane-count mismatch: {} vs {}",
                            t_lanes.len(), f_lanes.len(),
                        )));
                    }
                    let mut out_lanes = Vec::with_capacity(t_lanes.len());
                    for (tl, fl) in t_lanes.iter().zip(f_lanes.iter()) {
                        out_lanes.push(builder.ins().select(cv, *tl, *fl));
                    }
                    self.vectors.insert(result.id, out_lanes);
                    return Ok(());
                }
                // Scalar select.
                let tv = self.scalars.get(&t_val.id).copied().ok_or_else(||
                    BackendError::Unsupported(format!(
                        "Select t_val id {:?} not in scalars", t_val.id,
                    )))?;
                let fv = self.scalars.get(&f_val.id).copied().ok_or_else(||
                    BackendError::Unsupported(format!(
                        "Select f_val id {:?} not in scalars", f_val.id,
                    )))?;
                let v = builder.ins().select(cv, tv, fv);
                self.scalars.insert(result.id, v);
                Ok(())
            }

            // Op::VectorShuffle: gather lanes from
            // src1 ++ src2 by per-output-lane index.
            // With our per-lane scalar storage this is
            // just a permutation — no Cranelift
            // instruction needed.
            Op::VectorShuffle { src1, src2, components } => {
                let s1_lanes = self.vectors.get(&src1.id).cloned()
                    .ok_or_else(|| BackendError::Unsupported(format!(
                        "VectorShuffle src1 id {:?} not in vectors", src1.id,
                    )))?;
                let s2_lanes = self.vectors.get(&src2.id).cloned()
                    .ok_or_else(|| BackendError::Unsupported(format!(
                        "VectorShuffle src2 id {:?} not in vectors", src2.id,
                    )))?;
                let combined_len = s1_lanes.len() + s2_lanes.len();
                let mut out_lanes = Vec::with_capacity(components.len());
                for c in components {
                    let idx = *c as usize;
                    // 0xFFFFFFFF is SPIR-V's "Undefined"
                    // sentinel. The renderer spec § B3
                    // mandates writing all lanes even when
                    // their content is undefined; we
                    // synthesise a zero constant for the
                    // slot so the output is still
                    // well-defined SSA.
                    if *c == 0xFFFF_FFFF {
                        let z = builder.ins().f32const(0.0f32);
                        out_lanes.push(z);
                        continue;
                    }
                    if idx >= combined_len {
                        return Err(BackendError::Unsupported(format!(
                            "VectorShuffle component {idx} out of range \
                             (combined source length {combined_len})",
                        )));
                    }
                    let lane = if idx < s1_lanes.len() {
                        s1_lanes[idx]
                    } else {
                        s2_lanes[idx - s1_lanes.len()]
                    };
                    out_lanes.push(lane);
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "VectorShuffle without result Value".to_string()))?;
                self.vectors.insert(result.id, out_lanes);
                Ok(())
            }

            // Op::VectorExtract: pull lane `index` out of
            // a vector into a scalar. Pure indexing with
            // our per-lane storage.
            Op::VectorExtract { vector, index } => {
                let lanes = self.vectors.get(&vector.id).cloned()
                    .ok_or_else(|| BackendError::Unsupported(format!(
                        "VectorExtract source {:?} not in vectors",
                        vector.id)))?;
                let lane = lanes.get(*index as usize).copied()
                    .ok_or_else(|| BackendError::Unsupported(format!(
                        "VectorExtract index {index} out of range \
                         (vector has {} lanes)", lanes.len())))?;
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "VectorExtract without result Value".to_string()))?;
                self.scalars.insert(result.id, lane);
                Ok(())
            }

            // Op::Dot: per-lane fmul, then tree-reduce
            // with fadd. Result is a scalar.
            Op::IntDot { .. } => {
                Err(BackendError::Unsupported(
                    "integer dot product not supported in cranelift backend".to_string(),
                ))
            }
            Op::Dot(a, b) => {
                let a_lanes = self.vectors.get(&a.id).cloned()
                    .ok_or_else(|| BackendError::Unsupported(format!(
                        "Dot lhs id {:?} not in vectors", a.id,
                    )))?;
                let b_lanes = self.vectors.get(&b.id).cloned()
                    .ok_or_else(|| BackendError::Unsupported(format!(
                        "Dot rhs id {:?} not in vectors", b.id,
                    )))?;
                if a_lanes.len() != b_lanes.len() {
                    return Err(BackendError::Unsupported(format!(
                        "Dot with mismatched lane counts: {} vs {}",
                        a_lanes.len(), b_lanes.len(),
                    )));
                }
                if a_lanes.is_empty() {
                    return Err(BackendError::Unsupported(
                        "Dot on zero-lane vectors".to_string(),
                    ));
                }
                let mut acc = builder.ins().fmul(a_lanes[0], b_lanes[0]);
                for (la, lb) in a_lanes.iter().zip(b_lanes.iter()).skip(1) {
                    let prod = builder.ins().fmul(*la, *lb);
                    acc = builder.ins().fadd(acc, prod);
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "Dot without result Value".to_string()))?;
                self.scalars.insert(result.id, acc);
                Ok(())
            }
            // ── Image / sampler ────────────────────────────
            //
            // ImageHandle and CombineSampledImage emit zero
            // native instructions — they're metadata moves
            // tracking which descriptor slot a Value points
            // at, so the eventual ImageSample call site can
            // compute the right uniforms offset.
            Op::ImageHandle { set, binding } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ImageHandle without result Value".to_string()))?;
                self.image_handles.insert(result.id, (*set, *binding));
                Ok(())
            }
            Op::CombineSampledImage { image, sampler: _ } => {
                if is_subpass_ty(&image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData CombineSampledImage not supported in cranelift backend".to_string(),
                    ));
                }
                // v1 keeps sampler config inside each
                // TextureBinding (one descriptor slot per
                // combined sampler+image), so we propagate
                // the image operand's (set, binding) and
                // ignore the sampler operand's — the
                // descriptor slot at this binding carries
                // both `tex_desc*` and `samp_desc*` already.
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "CombineSampledImage without result Value".to_string()))?;
                let h = self.image_handles.get(&image.id).copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "CombineSampledImage image operand {:?} not an \
                         ImageHandle", image.id)))?;
                self.image_handles.insert(result.id, h);
                Ok(())
            }
            // ImageSampleImplicitLod: emit the four-instruction
            // call-via-pointer sequence the v1 descriptor ABI
            // specifies (atrium-spv-runtime
            // `UNIFORMS_HELPERS_BASE` / `UNIFORMS_DESC_BASE`):
            //   x_fn   = *(uniforms + 0)
            //   x_tex  = *(uniforms + 16 + B*16 + 0)
            //   x_samp = *(uniforms + 16 + B*16 + 8)
            //   blr  x_fn  (call atrium_tex_sample_2d via fn-ptr)
            // plus a 16-byte stack slot for the out_rgba
            // pixel, which we then load lane-by-lane.
            //
            // ImageSampleExplicitLod shares this arm but
            // routes through `atrium_tex_sample_2d_lod`
            // (helper @ #16) and passes the LOD scalar as an
            // additional f32 call arg.  Mip selection happens
            // inside the helper via `TexDesc.mip_descs[lod]`
            // (Arc 29).
            // ImageSampleDref (shadow / depth-comparison
            // sample): call `atrium_tex_sample_2d_dref`
            // (helper @ #64) with (tex, samp, u, v, dref,
            // out).  The helper performs the per-texel
            // compare against the sampler's runtime compareOp
            // + PCF filtering and writes the pass fraction to
            // out[0..4]; the result is a scalar f32 (lane 0).
            // Screen-space derivative: call `atrium_deriv`
            // (helper @ #72) with (value, site, axis).  The
            // rasterizer's 2x2-quad re-execution supplies the
            // real lane-difference; outside the quad path the
            // helper returns 0.  Result is a scalar f32.
            Op::Derivative { value, site, axis } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "Derivative without result".to_string()))?;
                let v = *self.scalars.get(&value.id).ok_or_else(||
                    BackendError::Internal(format!(
                        "Derivative value {:?} not a scalar", value.id)))?;
                let pointer_type = builder.func.dfg.value_type(self.params[1]);
                let uniforms = self.params[1];
                let fn_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, 72);
                let site_v = builder.ins().iconst(clif_types::I32, *site as i64);
                let axis_v = builder.ins().iconst(clif_types::I32, *axis as i64);
                let mut call_sig = Signature::new(CallConv::SystemV);
                call_sig.params.push(AbiParam::new(clif_types::F32)); // value
                call_sig.params.push(AbiParam::new(clif_types::I32)); // site
                call_sig.params.push(AbiParam::new(clif_types::I32)); // axis
                call_sig.returns.push(AbiParam::new(clif_types::F32));
                let sig_ref = builder.import_signature(call_sig);
                let call = builder.ins().call_indirect(
                    sig_ref, fn_ptr, &[v, site_v, axis_v]);
                let res = builder.inst_results(call)[0];
                self.scalars.insert(result.id, res);
                Ok(())
            }
            Op::ImageSampleDrefExplicitLod { .. } => {
                return Err(BackendError::Unsupported(
                    "ImageSampleDrefExplicitLod not supported in cranelift backend".to_string(),
                ));
            }
            Op::ImageSampleDref { sampled_image, coord, dref } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ImageSampleDref without result".to_string()))?;
                if !matches!(
                    sampled_image.ty,
                    atrium_spv_ir::Type::SampledImage(
                        atrium_spv_ir::ImageDimensionality::Dim2D
                    )
                ) {
                    return Err(BackendError::Unsupported(format!(
                        "ImageSampleDref only supports Dim2D in cranelift backend, got {:?}",
                        sampled_image.ty
                    )));
                }
                let (_, binding) = self.image_handles.get(&sampled_image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageSampleDref sampled_image {:?} not an \
                         ImageHandle", sampled_image.id)))?;
                let coord_lanes = self.vectors.get(&coord.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageSampleDref coord {:?} not a vector", coord.id)))?;
                if coord_lanes.len() < 2 {
                    return Err(BackendError::Unsupported(format!(
                        "ImageSampleDref 2D coord needs >=2 lanes, got {}",
                        coord_lanes.len())));
                }
                let u = coord_lanes[0];
                let v = coord_lanes[1];
                let dref_v = *self.scalars.get(&dref.id).ok_or_else(||
                    BackendError::Internal(format!(
                        "ImageSampleDref dref {:?} not a scalar", dref.id)))?;
                let pointer_type = builder.func.dfg.value_type(self.params[1]);
                let uniforms = self.params[1];
                let helper_off: i32 = 64; // sample_2d_dref slot
                let desc_off: i32 = 80 + (binding as i32) * 16;
                let fn_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, helper_off);
                let tex_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off);
                let samp_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off + 8);
                let slot = builder.create_sized_stack_slot(
                    StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                let out_ptr = builder.ins().stack_addr(pointer_type, slot, 0);
                let mut call_sig = Signature::new(CallConv::SystemV);
                call_sig.params.push(AbiParam::new(pointer_type)); // tex
                call_sig.params.push(AbiParam::new(pointer_type)); // samp
                call_sig.params.push(AbiParam::new(clif_types::F32)); // u
                call_sig.params.push(AbiParam::new(clif_types::F32)); // v
                call_sig.params.push(AbiParam::new(clif_types::F32)); // dref
                call_sig.params.push(AbiParam::new(pointer_type));   // out
                let sig_ref = builder.import_signature(call_sig);
                builder.ins().call_indirect(
                    sig_ref, fn_ptr, &[tex_ptr, samp_ptr, u, v, dref_v, out_ptr]);
                let res = builder.ins().load(
                    clif_types::F32, MemFlags::new(), out_ptr, 0);
                self.scalars.insert(result.id, res);
                Ok(())
            }
            // A bias is added to the pixel's implicit level, which the rasterizer
            // leaves in the texture descriptor (0 where it has none).
            Op::ImageSampleImplicitLod { sampled_image, coord }
            | Op::ImageSampleBias { sampled_image, coord, .. }
            | Op::ImageSampleExplicitLod { sampled_image, coord, .. } => {
                if is_subpass_ty(&sampled_image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData image sample not supported in cranelift backend".to_string(),
                    ));
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ImageSampleImplicitLod without result".to_string()))?;
                let (_, binding) = self.image_handles.get(&sampled_image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageSampleImplicitLod sampled_image {:?} not an \
                         ImageHandle", sampled_image.id)))?;
                let coord_lanes = self.vectors.get(&coord.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageSampleImplicitLod coord {:?} not a vector",
                        coord.id)))?;
                if coord_lanes.len() < 2 {
                    return Err(BackendError::Unsupported(format!(
                        "ImageSampleImplicitLod 2D coord must have ≥2 lanes, \
                         got {}", coord_lanes.len())));
                }
                let u = coord_lanes[0];
                let v = coord_lanes[1];
                let is_cube = matches!(sampled_image.ty,
                    atrium_spv_ir::Type::SampledImage(
                        atrium_spv_ir::ImageDimensionality::Cube));
                let is_array = !is_cube && coord_lanes.len() >= 3;
                let third_arg: Option<ClifValue> =
                    if is_cube || is_array {
                        Some(coord_lanes[2])
                    } else { None };
                // Helper-table layout (see runtime):
                //   #0  sample_2d            (ImplicitLod, 2D)
                //   #16 sample_2d_lod        (ExplicitLod, 2D)
                //   #24 sample_2d_array      (ImplicitLod, 2DArray)
                //   #32 sample_cube          (ImplicitLod, Cube)
                //   #48 sample_2d_array_lod  (ExplicitLod, 2DArray)
                //   #56 sample_cube_lod      (ExplicitLod, Cube)
                let explicit_lod: Option<ClifValue> = match &inst.op {
                    Op::ImageSampleExplicitLod { lod, .. }
                    | Op::ImageSampleBias { bias: lod, .. } => {
                        let lv = *self.scalars.get(&lod.id).ok_or_else(||
                            BackendError::Internal(format!(
                                "ImageSampleExplicitLod lod {:?} not \
                                 in scalars", lod.id)))?;
                        Some(lv)
                    }
                    _ => None,
                };
                let helper_off: i32 = match (
                    is_cube, is_array, explicit_lod.is_some(),
                ) {
                    (true,  _, true)  => 56, // cube  + lod
                    (_, true,  true)  => 48, // array + lod
                    (true,  _, false) => 32, // cube
                    (_, true,  false) => 24, // array
                    (_,    _, true)   => 16, // 2D    + lod
                    _                 => 0,  // 2D
                };
                // Call signature: (tex, samp, u, v[, third][, lod], out)
                // - third = layer (sampler2DArray) or z (samplerCube)
                // - both extras present for Array+Lod / Cube+Lod
                let (third_extra, lod_extra): (Option<ClifValue>, Option<ClifValue>) =
                    match (is_cube || is_array, explicit_lod) {
                        (true,  Some(lv)) => (third_arg, Some(lv)),
                        (true,  None)    => (third_arg, None),
                        (false, Some(lv)) => (Some(lv), None), // 2D+lod: lod goes
                                                               // into "third" slot
                        (false, None)    => (None, None),
                    };

                let pointer_type = builder.func.dfg
                    .value_type(self.params[1]); // uniforms ptr
                let uniforms = self.params[1];

                // Load helper fn pointer + descriptor slot
                // pointers from the uniforms buffer at the
                // v1-ABI offsets.  ExplicitLod selects the
                // sample_2d_lod helper at #16.
                let desc_off: i32 = 80 + (binding as i32) * 16;
                let fn_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, helper_off);
                let tex_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off);
                let samp_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off + 8);
                let (third_extra, lod_extra) =
                    if matches!(inst.op, Op::ImageSampleBias { .. }) {
                        let implicit = builder.ins().load(
                            clif_types::F32, MemFlags::new(), tex_ptr,
                            atrium_spv_runtime::TEX_DESC_IMPLICIT_LOD_OFFSET as i32);
                        // 2D: the level is in the "third" slot.
                        match lod_extra {
                            Some(l) => (third_extra, Some(builder.ins().fadd(l, implicit))),
                            None => (third_extra.map(|l| builder.ins().fadd(l, implicit)), None),
                        }
                    } else { (third_extra, lod_extra) };

                // 16-byte stack slot for the out_rgba pixel.
                let slot = builder.create_sized_stack_slot(
                    StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                let out_ptr = builder.ins().stack_addr(pointer_type, slot, 0);

                // Signature variants:
                //   2D       (tex, samp, u, v, out)
                //   2D+lod   (tex, samp, u, v, lod, out)
                //   array    (tex, samp, u, v, layer, out)
                //   cube     (tex, samp, x, y, z, out)
                //   array+lod(tex, samp, u, v, layer, lod, out)
                //   cube+lod (tex, samp, x, y, z, lod, out)
                let mut call_sig = Signature::new(CallConv::SystemV);
                call_sig.params.push(AbiParam::new(pointer_type));
                call_sig.params.push(AbiParam::new(pointer_type));
                call_sig.params.push(AbiParam::new(clif_types::F32));
                call_sig.params.push(AbiParam::new(clif_types::F32));
                if third_extra.is_some() {
                    call_sig.params.push(AbiParam::new(clif_types::F32));
                }
                if lod_extra.is_some() {
                    call_sig.params.push(AbiParam::new(clif_types::F32));
                }
                call_sig.params.push(AbiParam::new(pointer_type));
                let sig_ref = builder.import_signature(call_sig);
                let mut call_args: Vec<ClifValue> =
                    vec![tex_ptr, samp_ptr, u, v];
                if let Some(t) = third_extra { call_args.push(t); }
                if let Some(l) = lod_extra   { call_args.push(l); }
                call_args.push(out_ptr);
                builder.ins().call_indirect(
                    sig_ref, fn_ptr, &call_args);

                // Read the four pixel lanes back out as f32s.
                let mut lanes = Vec::with_capacity(4);
                for i in 0..4i32 {
                    let l = builder.ins().load(
                        clif_types::F32, MemFlags::new(), out_ptr, i * 4);
                    lanes.push(l);
                }
                self.vectors.insert(result.id, lanes);
                Ok(())
            }
            // ImageFetch — unfiltered integer-coord texel
            // load. v1 ABI: helper fn pointer at
            // uniforms[8] (the fetch slot), tex_desc* at
            // the descriptor slot for this binding;
            // sampler ignored. Args by AAPCS64 / SystemV:
            //   atrium_tex_fetch_2d(
            //     const TexDesc*,
            //     int32_t x, int32_t y, int32_t lod,
            //     float *out_rgba);
            // OpMatrixTimesVector — column-major: each
            // result lane `i = Σ matrix[j][i] * vector[j]`.
            // Lowered to 4 vec×scalar broadcasts + 3 vec
            // adds, all using existing FMul/FAdd Cranelift
            // ops. The matrix value lives in `matrices`
            // (4 column vec4s); the vector in `vectors`
            // (4 f32 lanes).
            Op::MatrixTimesVector { matrix, vector } => {
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "MatrixTimesVector without result".to_string()))?;
                let columns = self.matrices.get(&matrix.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "MatrixTimesVector matrix {:?} not in matrices",
                        matrix.id)))?;
                let vec_lanes = self.vectors.get(&vector.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "MatrixTimesVector vector {:?} not in vectors",
                        vector.id)))?;
                if columns.len() != vec_lanes.len() {
                    return Err(BackendError::Unsupported(format!(
                        "MatrixTimesVector: {} columns × {}-lane vector",
                        columns.len(), vec_lanes.len())));
                }
                let n_lanes = columns[0].len();
                let mut out_lanes: Vec<ClifValue> = (0..n_lanes)
                    .map(|i| {
                        let m = columns[0][i];
                        builder.ins().fmul(m, vec_lanes[0])
                    })
                    .collect();
                for j in 1..columns.len() {
                    let vj = vec_lanes[j];
                    for i in 0..n_lanes {
                        let prod = builder.ins().fmul(columns[j][i], vj);
                        out_lanes[i] = builder.ins().fadd(out_lanes[i], prod);
                    }
                }
                self.vectors.insert(result.id, out_lanes);
                Ok(())
            }
            // OpImageGather (Arc 32) -- 2x2 footprint fetch
            // of one channel via `atrium_tex_gather_2d`
            // (helper @ #40).  Call signature:
            //   (tex, samp, u, v, component:i32, out_rgba).
            Op::ImageGather { sampled_image, coord, component } => {
                if is_subpass_ty(&sampled_image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData ImageGather not supported in cranelift backend".to_string(),
                    ));
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ImageGather without result".to_string()))?;
                let (_, binding) = self.image_handles.get(&sampled_image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageGather sampled_image {:?} not an \
                         ImageHandle", sampled_image.id)))?;
                let coord_lanes = self.vectors.get(&coord.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageGather coord {:?} not a vector", coord.id)))?;
                if coord_lanes.len() < 2 {
                    return Err(BackendError::Unsupported(format!(
                        "ImageGather 2D coord must have ≥2 lanes, \
                         got {}", coord_lanes.len())));
                }
                let u = coord_lanes[0];
                let v = coord_lanes[1];
                let comp = *self.scalars.get(&component.id)
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageGather component {:?} not in scalars",
                        component.id)))?;
                let pointer_type = builder.func.dfg
                    .value_type(self.params[1]);
                let uniforms = self.params[1];
                let desc_off: i32 = 80 + (binding as i32) * 16;
                let fn_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, 40);
                let tex_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off);
                let samp_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off + 8);
                let slot = builder.create_sized_stack_slot(
                    StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                let out_ptr = builder.ins().stack_addr(pointer_type, slot, 0);
                let mut call_sig = Signature::new(CallConv::SystemV);
                call_sig.params.push(AbiParam::new(pointer_type));
                call_sig.params.push(AbiParam::new(pointer_type));
                call_sig.params.push(AbiParam::new(clif_types::F32));
                call_sig.params.push(AbiParam::new(clif_types::F32));
                call_sig.params.push(AbiParam::new(clif_types::I32));
                call_sig.params.push(AbiParam::new(pointer_type));
                let sig_ref = builder.import_signature(call_sig);
                builder.ins().call_indirect(
                    sig_ref, fn_ptr,
                    &[tex_ptr, samp_ptr, u, v, comp, out_ptr]);
                let mut lanes = Vec::with_capacity(4);
                for i in 0..4i32 {
                    lanes.push(builder.ins().load(
                        clif_types::F32, MemFlags::new(), out_ptr, i * 4));
                }
                self.vectors.insert(result.id, lanes);
                Ok(())
            }
            Op::ImageFetch { image, coord, lod, sample } => {
                if is_subpass_ty(&image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData ImageFetch not supported in cranelift backend".to_string(),
                    ));
                }
                if sample.is_some()
                    || matches!(
                        image.ty,
                        Type::Image(atrium_spv_ir::ImageDimensionality::Dim2DMS)
                            | Type::SampledImage(atrium_spv_ir::ImageDimensionality::Dim2DMS)
                    )
                {
                    return Err(BackendError::Unsupported(
                        "MSAA ImageFetch not supported in cranelift backend".to_string(),
                    ));
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ImageFetch without result".to_string()))?;
                let (_, binding) = self.image_handles.get(&image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageFetch image {:?} not an ImageHandle",
                        image.id)))?;
                let coord_lanes = self.vectors.get(&coord.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageFetch coord {:?} not a vector", coord.id)))?;
                if coord_lanes.len() < 2 {
                    return Err(BackendError::Unsupported(format!(
                        "ImageFetch 2D coord must have ≥2 lanes, \
                         got {}", coord_lanes.len())));
                }
                let x = coord_lanes[0];
                let y = coord_lanes[1];
                // Optional explicit lod operand; v1 passes
                // 0 if absent. The runtime ignores it for
                // now (mip-0 only).
                let lod_val = match lod {
                    Some(lv) => *self.scalars.get(&lv.id)
                        .ok_or_else(|| BackendError::Internal(format!(
                            "ImageFetch lod {:?} not in scalars", lv.id)))?,
                    None => builder.ins().iconst(clif_types::I32, 0),
                };

                let pointer_type = builder.func.dfg
                    .value_type(self.params[1]);
                let uniforms = self.params[1];

                let desc_off: i32 = 80 + (binding as i32) * 16;
                let fn_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, 8); // fetch slot
                let tex_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off);

                let slot = builder.create_sized_stack_slot(
                    StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                let out_ptr = builder.ins().stack_addr(pointer_type, slot, 0);

                let mut call_sig = Signature::new(CallConv::SystemV);
                call_sig.params.push(AbiParam::new(pointer_type));
                call_sig.params.push(AbiParam::new(clif_types::I32));
                call_sig.params.push(AbiParam::new(clif_types::I32));
                call_sig.params.push(AbiParam::new(clif_types::I32));
                call_sig.params.push(AbiParam::new(pointer_type));
                let sig_ref = builder.import_signature(call_sig);
                builder.ins().call_indirect(
                    sig_ref, fn_ptr,
                    &[tex_ptr, x, y, lod_val, out_ptr]);

                let mut lanes = Vec::with_capacity(4);
                for i in 0..4i32 {
                    let l = builder.ins().load(
                        clif_types::F32, MemFlags::new(), out_ptr, i * 4);
                    lanes.push(l);
                }
                self.vectors.insert(result.id, lanes);
                Ok(())
            }
            // OpImageQuerySize — read width / height [/ depth]
            // off the ImageDesc at [img_table, #32+B*8].  Returns
            // uvec2 (image2D) or uvec3 (image3D); lane count
            // comes from the result Type variant.
            Op::ImageQuerySize(image) => {
                if is_subpass_ty(&image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData ImageQuerySize not supported in cranelift backend".to_string(),
                    ));
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ImageQuerySize without result".into()))?;
                let lane_count = match &result.ty {
                    atrium_spv_ir::Type::Vec2(_) => 2,
                    atrium_spv_ir::Type::Vec3(_) => 3,
                    other => return Err(BackendError::Unsupported(format!(
                        "ImageQuerySize result must be vec2/vec3, got {other:?}"))),
                };
                let (_, binding) = self.image_handles.get(&image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageQuerySize image {:?} not an ImageHandle",
                        image.id)))?;
                let pointer_type = builder.func.dfg
                    .value_type(self.params[0]);
                let img_table = self.params[0];
                let desc_off: i32 = IMG_TABLE_DESC_BASE_I32 + (binding as i32) * 8;
                let desc_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), img_table, desc_off);
                // ImageDesc fields: width @8, height @12, depth @24.
                let field_offs: [i32; 3] = [8, 12, 24];
                let mut lanes = Vec::with_capacity(lane_count);
                for i in 0..lane_count {
                    lanes.push(builder.ins().load(
                        clif_types::I32, MemFlags::new(),
                        desc_ptr, field_offs[i]));
                }
                self.vectors.insert(result.id, lanes);
                Ok(())
            }
            // OpImageQuerySizeLod on a sampled image -- reads
            // TexDesc.width/height off the X1-anchored
            // uniforms table.  LOD operand captured but
            // ignored at codegen (Tier-2 v1 is single-mip
            // for the sampler).
            Op::SampledImageQuerySizeLod { image, lod: _ } => {
                if is_subpass_ty(&image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData SampledImageQuerySizeLod not supported in cranelift backend"
                            .to_string(),
                    ));
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "SampledImageQuerySizeLod without result".into()))?;
                let lane_count = match &result.ty {
                    atrium_spv_ir::Type::Vec2(_) => 2,
                    atrium_spv_ir::Type::Vec3(_) => 3,
                    other => return Err(BackendError::Unsupported(format!(
                        "SampledImageQuerySizeLod result must be \
                         vec2/vec3, got {other:?}"))),
                };
                let (_, binding) = self.image_handles.get(&image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "SampledImageQuerySizeLod image {:?} not an \
                         ImageHandle", image.id)))?;
                let pointer_type = builder.func.dfg
                    .value_type(self.params[1]);
                let uniforms = self.params[1];
                let desc_off: i32 = 80 + (binding as i32) * 16;
                let desc_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), uniforms, desc_off);
                let field_offs: [i32; 2] = [8, 12]; // width, height
                let mut lanes = Vec::with_capacity(lane_count);
                for i in 0..lane_count.min(2) {
                    lanes.push(builder.ins().load(
                        clif_types::I32, MemFlags::new(),
                        desc_ptr, field_offs[i]));
                }
                self.vectors.insert(result.id, lanes);
                Ok(())
            }
            Op::ImageQueryLevels(image) => {
                if is_subpass_ty(&image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData ImageQueryLevels not supported in cranelift backend"
                            .to_string(),
                    ));
                }
                let result = inst.result.as_ref().ok_or_else(|| {
                    BackendError::Internal("ImageQueryLevels without result".into())
                })?;
                let v = builder.ins().iconst(clif_types::I32, 1);
                self.scalars.insert(result.id, v);
                Ok(())
            }
            // OpImageTexelPointer — form a raw byte pointer
            // to a single storage-image texel, computed inline
            // off the image descriptor table just like the
            // bespoke backend.  The result lands in
            // `self.pointers` so the existing atomic arms (the
            // only legal consumers per the SPIR-V spec) pick
            // it up through resolve_or_make_pointer.  Texel
            // address: data + z*slice_bytes + y*stride + x*4.
            Op::ImageTexelPointer { image, coord } => {
                if is_subpass_ty(&image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData ImageTexelPointer not supported in cranelift backend"
                            .to_string(),
                    ));
                }
                let result = inst.result.as_ref().ok_or_else(||
                    BackendError::Internal(
                        "ImageTexelPointer without result".into()))?;
                let (_, binding) = self.image_handles.get(&image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageTexelPointer image {:?} not an ImageHandle",
                        image.id)))?;
                let coord_lanes = self.vectors.get(&coord.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "ImageTexelPointer coord {:?} not a vector",
                        coord.id)))?;
                if coord_lanes.len() < 2 {
                    return Err(BackendError::Unsupported(format!(
                        "ImageTexelPointer coord must have ≥2 lanes, \
                         got {}", coord_lanes.len())));
                }
                let x = coord_lanes[0];
                let y = coord_lanes[1];
                let z = if coord_lanes.len() >= 3 {
                    Some(coord_lanes[2]) } else { None };
                let pointer_type = builder.func.dfg
                    .value_type(self.params[0]);
                let img_table = self.params[0];
                let desc_off: i32 = IMG_TABLE_DESC_BASE_I32 + (binding as i32) * 8;
                let desc_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), img_table, desc_off);
                // Bounds: a coordinate outside the image (width @8,
                // height @12, depth @24) addresses texel 0 on that
                // axis (docs/spec/tier2-robust-access.md).
                let mut clamp = |c: ClifValue, field: i32| {
                    let dim = builder.ins().load(
                        clif_types::I32, MemFlags::new(), desc_ptr, field);
                    let lt = builder.ins().icmp(
                        cranelift_codegen::ir::condcodes::IntCC::UnsignedLessThan, c, dim);
                    let zero = builder.ins().iconst(clif_types::I32, 0);
                    builder.ins().select(lt, c, zero)
                };
                let x = clamp(x, 8);
                let y = clamp(y, 12);
                let z = z.map(|z| clamp(z, 24));
                // data ptr @ #0
                let mut addr = builder.ins().load(
                    pointer_type, MemFlags::new(), desc_ptr, 0);
                // image3D: addr += z * slice_bytes (field @28).
                if let Some(z) = z {
                    let slice = builder.ins().load(
                        clif_types::I32, MemFlags::new(), desc_ptr, 28);
                    let z_off = builder.ins().imul(z, slice);
                    let z_off64 = builder.ins().uextend(
                        clif_types::I64, z_off);
                    addr = builder.ins().iadd(addr, z_off64);
                }
                // y * stride_bytes (field @16)
                let stride = builder.ins().load(
                    clif_types::I32, MemFlags::new(), desc_ptr, 16);
                let row_off = builder.ins().imul(y, stride);
                let row_off64 = builder.ins().uextend(
                    clif_types::I64, row_off);
                addr = builder.ins().iadd(addr, row_off64);
                // x * 4 (one 32-bit texel)
                let x_off = builder.ins().ishl_imm(x, 2);
                let x_off64 = builder.ins().uextend(
                    clif_types::I64, x_off);
                addr = builder.ins().iadd(addr, x_off64);
                self.pointers.insert(result.id, (addr, 0));
                Ok(())
            }
            // OpImageRead / OpImageWrite — storage-image
            // access (compute).  The image descriptor table
            // is a SEPARATE table in params[0] (the compute
            // `uniforms` slot, otherwise null):
            //   helper ptr  at [tbl, #0]  (read_2d)
            //                  [tbl, #8]  (write_2d)
            //                  [tbl, #16] (read_3d)
            //                  [tbl, #24] (write_3d)
            //   ImageDesc*  at [tbl, #32 + binding*8]
            // 2D helper signature: (ImageDesc*, x, y, rgba*)
            // 3D helper signature: (ImageDesc*, x, y, z, rgba*)
            // Cranelift's call_indirect handles caller-saved
            // spilling around the call automatically.
            Op::ImageRead { image, coord }
            | Op::ImageWrite { image, coord, .. }
            | Op::ImageReadLod { image, coord, .. }
            | Op::ImageWriteLod { image, coord, .. } => {
                if is_subpass_ty(&image.ty) {
                    return Err(BackendError::Unsupported(
                        "SubpassData image read/write not supported in cranelift backend".to_string(),
                    ));
                }
                let is_write = matches!(&inst.op,
                    Op::ImageWrite { .. } | Op::ImageWriteLod { .. });
                let is_lod = matches!(&inst.op,
                    Op::ImageReadLod { .. } | Op::ImageWriteLod { .. });
                let (_, binding) = self.image_handles.get(&image.id)
                    .copied()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "Image op image {:?} not an ImageHandle",
                        image.id)))?;
                let coord_lanes = self.vectors.get(&coord.id).cloned()
                    .ok_or_else(|| BackendError::Internal(format!(
                        "Image op coord {:?} not a vector", coord.id)))?;
                if coord_lanes.len() < 2 {
                    return Err(BackendError::Unsupported(format!(
                        "Image op coord must have ≥2 lanes, got {}",
                        coord_lanes.len())));
                }
                let is_3d = coord_lanes.len() >= 3;
                let x = coord_lanes[0];
                let y = coord_lanes[1];
                let z = if is_3d { Some(coord_lanes[2]) } else { None };
                let lod_v: Option<ClifValue> = match &inst.op {
                    Op::ImageReadLod { lod, .. }
                    | Op::ImageWriteLod { lod, .. } =>
                        Some(*self.scalars.get(&lod.id).ok_or_else(||
                            BackendError::Internal(format!(
                                "Image Lod op lod {:?} not in scalars",
                                lod.id)))?),
                    _ => None,
                };
                let pointer_type = builder.func.dfg
                    .value_type(self.params[0]);
                let img_table = self.params[0];
                let helper_off: i32 = {
                    let block_base: i32 = if is_lod { 32 } else { 0 };
                    let within: i32 = match (is_3d, is_write) {
                        (false, false) => 0,
                        (false, true)  => 8,
                        (true,  false) => 16,
                        (true,  true)  => 24,
                    };
                    block_base + within
                };
                let desc_off: i32 = IMG_TABLE_DESC_BASE_I32 + (binding as i32) * 8;
                let fn_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), img_table, helper_off);
                let desc_ptr = builder.ins().load(
                    pointer_type, MemFlags::new(), img_table, desc_off);
                let slot = builder.create_sized_stack_slot(
                    StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 4));
                let rgba_ptr = builder.ins().stack_addr(pointer_type, slot, 0);
                let mut call_sig = Signature::new(CallConv::SystemV);
                call_sig.params.push(AbiParam::new(pointer_type));
                call_sig.params.push(AbiParam::new(clif_types::I32));
                call_sig.params.push(AbiParam::new(clif_types::I32));
                if is_3d {
                    call_sig.params.push(AbiParam::new(clif_types::I32));
                }
                if is_lod {
                    call_sig.params.push(AbiParam::new(clif_types::I32));
                }
                call_sig.params.push(AbiParam::new(pointer_type));
                let sig_ref = builder.import_signature(call_sig);
                let mut call_args: Vec<ClifValue> = vec![desc_ptr, x, y];
                if let Some(z) = z { call_args.push(z); }
                if let Some(lod) = lod_v { call_args.push(lod); }
                call_args.push(rgba_ptr);
                if is_write {
                    let texel = match &inst.op {
                        Op::ImageWrite { texel, .. } => texel,
                        Op::ImageWriteLod { texel, .. } => texel,
                        _ => unreachable!(),
                    };
                    let lanes = self.vectors.get(&texel.id).cloned()
                        .ok_or_else(|| BackendError::Internal(format!(
                            "ImageWrite texel {:?} not a vector", texel.id)))?;
                    if lanes.len() < 4 {
                        return Err(BackendError::Unsupported(format!(
                            "ImageWrite texel must be vec4, got {} lanes",
                            lanes.len())));
                    }
                    for (i, l) in lanes.iter().enumerate().take(4) {
                        builder.ins().store(
                            MemFlags::new(), *l, rgba_ptr, (i as i32) * 4);
                    }
                    builder.ins().call_indirect(
                        sig_ref, fn_ptr, &call_args);
                    Ok(())
                } else {
                    builder.ins().call_indirect(
                        sig_ref, fn_ptr, &call_args);
                    let result = inst.result.as_ref().ok_or_else(||
                        BackendError::Internal(
                            "ImageRead without result".to_string()))?;
                    let mut lanes = Vec::with_capacity(4);
                    for i in 0..4i32 {
                        lanes.push(builder.ins().load(
                            clif_types::F32, MemFlags::new(), rgba_ptr, i * 4));
                    }
                    self.vectors.insert(result.id, lanes);
                    Ok(())
                }
            }
            other => Err(BackendError::Unsupported(format!(
                "Op {other:?} not supported in phase 2 v6",
            ))),
        }
    }

    /// Helper for f32 binary arithmetic that may be
    /// scalar or vector. SPIR-V's OpFAdd / OpFSub /
    /// OpFMul / OpFDiv are polymorphic by operand type;
    /// we dispatch on whether both operands live in the
    /// vectors map (lane-walk) or both in scalars (single
    /// op). Mixed-shape operands aren't allowed by SPIR-V.
    fn emit_float_binop(
        &mut self,
        builder: &mut FunctionBuilder,
        result: &Option<atrium_spv_ir::Value>,
        a: &atrium_spv_ir::Value,
        b: &atrium_spv_ir::Value,
        emit: impl Fn(&mut FunctionBuilder, ClifValue, ClifValue) -> ClifValue,
    ) -> Result<(), BackendError> {
        let result = result.as_ref().ok_or_else(||
            BackendError::Internal(
                "binop without result Value".to_string()))?;

        // Vec → vec.
        if let (Some(a_lanes), Some(b_lanes)) =
            (self.vectors.get(&a.id).cloned(), self.vectors.get(&b.id).cloned())
        {
            if a_lanes.len() != b_lanes.len() {
                return Err(BackendError::Unsupported(format!(
                    "vec binop with mismatched lane counts: {} vs {}",
                    a_lanes.len(), b_lanes.len(),
                )));
            }
            let mut out_lanes = Vec::with_capacity(a_lanes.len());
            for (la, lb) in a_lanes.iter().zip(b_lanes.iter()) {
                out_lanes.push(emit(builder, *la, *lb));
            }
            self.vectors.insert(result.id, out_lanes);
            return Ok(());
        }

        // Vec × scalar (broadcast). OpVectorTimesScalar
        // lowers through here: SPIR-V puts the vec
        // first, scalar second.
        if let (Some(a_lanes), Some(b_scalar)) =
            (self.vectors.get(&a.id).cloned(), self.scalars.get(&b.id).copied())
        {
            let mut out_lanes = Vec::with_capacity(a_lanes.len());
            for la in a_lanes.iter() {
                out_lanes.push(emit(builder, *la, b_scalar));
            }
            self.vectors.insert(result.id, out_lanes);
            return Ok(());
        }

        // Scalar × vec (broadcast, commutative for our
        // supported ops). Symmetric case for safety.
        if let (Some(a_scalar), Some(b_lanes)) =
            (self.scalars.get(&a.id).copied(), self.vectors.get(&b.id).cloned())
        {
            let mut out_lanes = Vec::with_capacity(b_lanes.len());
            for lb in b_lanes.iter() {
                out_lanes.push(emit(builder, a_scalar, *lb));
            }
            self.vectors.insert(result.id, out_lanes);
            return Ok(());
        }

        // Scalar.
        let av = self.scalars.get(&a.id).copied().ok_or_else(||
            BackendError::Unsupported(format!(
                "float binop lhs id {:?} not in scalars or vectors", a.id,
            )))?;
        let bv = self.scalars.get(&b.id).copied().ok_or_else(||
            BackendError::Unsupported(format!(
                "float binop rhs id {:?} not in scalars or vectors", b.id,
            )))?;
        let v = emit(builder, av, bv);
        self.scalars.insert(result.id, v);
        Ok(())
    }

    /// Emit a float-comparison instruction. Polymorphic
    /// by operand shape (scalar/vec). Result is Bool
    /// (constraint B4 == i32 0/1). Cranelift's fcmp
    /// produces an I8 boolean which we uextend to I32.
    /// For vec inputs, emits N fcmps and stores the
    /// uextend'd bools as a vec<i32>.
    /// Emit a scalar integer binary op (iadd / isub /
    /// imul / sdiv / etc.). Operands looked up in
    /// self.scalars; result written there.
    fn emit_int_binop(
        &mut self,
        builder: &mut FunctionBuilder,
        result: &Option<atrium_spv_ir::Value>,
        a: &atrium_spv_ir::Value,
        b: &atrium_spv_ir::Value,
        emit: impl FnOnce(&mut FunctionBuilder, ClifValue, ClifValue) -> ClifValue,
    ) -> Result<(), BackendError> {
        let result = result.as_ref().ok_or_else(||
            BackendError::Internal("int binop without result".into()))?;
        let av = self.scalars.get(&a.id).copied().ok_or_else(||
            BackendError::Internal(format!(
                "int binop lhs {:?} not in scalars", a.id)))?;
        let bv = self.scalars.get(&b.id).copied().ok_or_else(||
            BackendError::Internal(format!(
                "int binop rhs {:?} not in scalars", b.id)))?;
        let v = emit(builder, av, bv);
        self.scalars.insert(result.id, v);
        Ok(())
    }

    /// Emit a scalar integer comparison; Cranelift's icmp
    /// returns I8 boolean which we uextend to I32 per
    /// constraint B4.
    fn emit_icmp(
        &mut self,
        builder: &mut FunctionBuilder,
        result: &Option<atrium_spv_ir::Value>,
        a: &atrium_spv_ir::Value,
        b: &atrium_spv_ir::Value,
        cc: IntCC,
    ) -> Result<(), BackendError> {
        let result = result.as_ref().ok_or_else(||
            BackendError::Internal("icmp without result".into()))?;
        let av = self.scalars.get(&a.id).copied().ok_or_else(||
            BackendError::Internal(format!(
                "icmp lhs {:?} not in scalars", a.id)))?;
        let bv = self.scalars.get(&b.id).copied().ok_or_else(||
            BackendError::Internal(format!(
                "icmp rhs {:?} not in scalars", b.id)))?;
        let bool_v = builder.ins().icmp(cc, av, bv);
        let i32_v = builder.ins().uextend(clif_types::I32, bool_v);
        self.scalars.insert(result.id, i32_v);
        Ok(())
    }

    fn emit_fcmp(
        &mut self,
        builder: &mut FunctionBuilder,
        result: &Option<atrium_spv_ir::Value>,
        a: &atrium_spv_ir::Value,
        b: &atrium_spv_ir::Value,
        cc: FloatCC,
    ) -> Result<(), BackendError> {
        let result = result.as_ref().ok_or_else(||
            BackendError::Internal(
                "fcmp without result Value".to_string()))?;

        // Vec × vec.
        if let (Some(a_lanes), Some(b_lanes)) =
            (self.vectors.get(&a.id).cloned(), self.vectors.get(&b.id).cloned())
        {
            if a_lanes.len() != b_lanes.len() {
                return Err(BackendError::Unsupported(format!(
                    "vec fcmp with mismatched lane counts: {} vs {}",
                    a_lanes.len(), b_lanes.len(),
                )));
            }
            let mut out_lanes = Vec::with_capacity(a_lanes.len());
            for (la, lb) in a_lanes.iter().zip(b_lanes.iter()) {
                let bool_v = builder.ins().fcmp(cc, *la, *lb);
                let i32_v = builder.ins().uextend(clif_types::I32, bool_v);
                out_lanes.push(i32_v);
            }
            self.vectors.insert(result.id, out_lanes);
            return Ok(());
        }

        // Scalar.
        let av = self.scalars.get(&a.id).copied().ok_or_else(||
            BackendError::Unsupported(format!(
                "fcmp lhs id {:?} not in scalars or vectors", a.id,
            )))?;
        let bv = self.scalars.get(&b.id).copied().ok_or_else(||
            BackendError::Unsupported(format!(
                "fcmp rhs id {:?} not in scalars or vectors", b.id,
            )))?;
        let bool_v = builder.ins().fcmp(cc, av, bv);
        let i32_v = builder.ins().uextend(clif_types::I32, bool_v);
        self.scalars.insert(result.id, i32_v);
        Ok(())
    }

    /// Same shape as [`Self::emit_float_binop`] for unary
    /// ops (FNeg).
    fn emit_float_unop(
        &mut self,
        builder: &mut FunctionBuilder,
        result: &Option<atrium_spv_ir::Value>,
        a: &atrium_spv_ir::Value,
        emit: impl Fn(&mut FunctionBuilder, ClifValue) -> ClifValue,
    ) -> Result<(), BackendError> {
        let result = result.as_ref().ok_or_else(||
            BackendError::Internal(
                "unop without result Value".to_string()))?;
        if let Some(a_lanes) = self.vectors.get(&a.id).cloned() {
            let mut out_lanes = Vec::with_capacity(a_lanes.len());
            for la in a_lanes.iter() {
                out_lanes.push(emit(builder, *la));
            }
            self.vectors.insert(result.id, out_lanes);
            return Ok(());
        }
        let av = self.scalars.get(&a.id).copied().ok_or_else(||
            BackendError::Unsupported(format!(
                "float unop operand id {:?} not in scalars or vectors", a.id,
            )))?;
        let v = emit(builder, av);
        self.scalars.insert(result.id, v);
        Ok(())
    }

    /// Look up or materialise the (base param, byte
    /// offset) repr for a pointer-typed IR Value.
    ///
    /// If the Value already has a repr in `self.pointers`
    /// (set by a prior OpAccessChain), return it.
    /// Otherwise the Value is a bare Variable: derive the
    /// param from its storage class and seed offset=0.
    fn resolve_or_make_pointer(
        &mut self,
        v: &atrium_spv_ir::Value,
    ) -> Result<(ClifValue, i32), BackendError> {
        if let Some(p) = self.pointers.get(&v.id) { return Ok(*p); }
        let param = self.resolve_pointer_param(&v.ty, v.id.0)?;
        self.pointers.insert(v.id, (param, 0));
        if let Some(&(size, sink)) = self.ssbo_var_size.get(&v.id.0) {
            self.guards.insert(v.id, SsboGuard { size, sink, doff: None });
        }
        Ok((param, 0))
    }

    /// The (address, offset) for a `bytes`-wide access through `ptr`.
    /// SSBO pointers get the bounds check: an access that would end
    /// past the binding's size goes to the table's sink instead
    /// (docs/spec/tier2-robust-access.md).
    /// The bounds-checked address of a 4-byte atomic, as one value
    /// (Cranelift's atomic instructions take no offset).
    fn atomic_addr(
        &mut self,
        builder: &mut FunctionBuilder,
        ptr: &atrium_spv_ir::Value,
    ) -> Result<ClifValue, BackendError> {
        let (base, off) = self.checked_pointer(builder, ptr, 4)?;
        Ok(if off == 0 { base } else { builder.ins().iadd_imm(base, off as i64) })
    }

    fn checked_pointer(
        &mut self,
        builder: &mut FunctionBuilder,
        ptr: &atrium_spv_ir::Value,
        bytes: u32,
    ) -> Result<(ClifValue, i32), BackendError> {
        let (base, off) = self.resolve_or_make_pointer(ptr)?;
        let Some(g) = self.guards.get(&ptr.id).copied() else {
            return Ok((base, off));
        };
        let doff = match g.doff {
            Some(d) => d,
            None => builder.ins().iconst(clif_types::I64, 0),
        };
        let end = builder.ins().iadd_imm(doff, off as i64 + bytes as i64);
        let inb = builder.ins().icmp(
            cranelift_codegen::ir::condcodes::IntCC::UnsignedLessThanOrEqual, end, g.size);
        let start = builder.ins().iadd_imm(doff, off as i64);
        let addr = builder.ins().iadd(base, start);
        Ok((builder.ins().select(inb, addr, g.sink), 0))
    }

    /// Map a storage-class pointer type to its Cranelift
    /// function-parameter value. The shader-ABI per stage
    /// puts the per-storage pointer at a fixed param
    /// index.  `var_id` is the IR ValueId of the underlying
    /// Variable; for multi-binding compute (where SSBO
    /// pointers were pre-loaded by the entry-block prologue
    /// into `ssbo_var_ptr`) this picks the right per-binding
    /// loaded pointer instead of the params[2] direct path.
    fn resolve_pointer_param(&self, ty: &Type, var_id: u32) -> Result<ClifValue, BackendError> {
        // SSBO short-circuit: per-binding pointer pre-loaded
        // from the descriptor table by the entry prologue
        // (multi-binding compute, or any vertex StorageBuffer).
        if matches!(self.stage, ShaderStage::Compute | ShaderStage::Vertex) {
            if let Some(p) = self.ssbo_var_ptr.get(&var_id) {
                return Ok(*p);
            }
        }
        let storage = match ty {
            Type::Pointer(sc, _) => sc,
            other => return Err(BackendError::Unsupported(format!(
                "Store target is not a Pointer type: {other:?}",
            ))),
        };
        match (self.stage, storage) {
            // Fragment-stage param order (build_signature):
            //   0 in_varyings, 1 uniforms, 2 push_constants,
            //   3..7 frag_coord (4 f32), 7 samples_mask,
            //   8 out_color, 9 out_depth.
            // Wait — that's 10 params total. samples_mask
            // is at index 7, out_color at 8, out_depth at 9.
            // build_signature puts frag_coord across indices
            // 3, 4, 5, 6; then samples_mask at 7; out_color
            // at 8; out_depth at 9. Match that here.
            (ShaderStage::Fragment, StorageClass::Output) => {
                Ok(self.fs_anchors.map(|a| a.out_color).unwrap_or(self.params[8]))
            }
            (ShaderStage::Fragment, StorageClass::Input) => {
                // in_varyings (parameter 0)
                Ok(self.fs_anchors.map(|a| a.in_varyings).unwrap_or(self.params[0]))
            }
            (ShaderStage::Fragment, StorageClass::Uniform) => {
                Ok(self.fs_anchors.map(|a| a.uniforms).unwrap_or(self.params[1]))
            }
            (ShaderStage::Fragment, StorageClass::PushConstant) => {
                Ok(self.fs_anchors.map(|a| a.push).unwrap_or(self.params[2]))
            }
            // Vertex-stage param order (build_signature):
            //   0 in_attributes, 1 in_attr_strides, 2 uniforms,
            //   3 push_constants, 4 vertex_index, 5 instance_index,
            //   6 out_position, 7 out_varyings, 8 out_clip_distance.
            (ShaderStage::Vertex, StorageClass::Input) => Ok(self.params[0]),
            (ShaderStage::Vertex, StorageClass::Uniform) => Ok(self.params[2]),
            (ShaderStage::Vertex, StorageClass::PushConstant) => Ok(self.params[3]),
            // StorageBuffer: the prologue pre-loaded each binding's
            // pointer into ssbo_var_ptr (handled by the short-circuit
            // above).  Reaching here means a binding with no prologue
            // entry — fail loudly rather than read a stray param.
            (ShaderStage::Vertex, StorageClass::StorageBuffer) =>
                Err(BackendError::Unsupported(format!(
                    "vertex StorageBuffer var {var_id} not resolved by the \
                     SSBO prologue (missing ssbo_bindings entry)",
                ))),
            // v1 maps Vertex Output → out_position (param
            // 6) on the assumption the shader only writes
            // gl_Position. A real shader with both
            // gl_Position AND Location-decorated varyings
            // needs richer dispatch (look at the variable's
            // BuiltIn vs Location decoration to choose
            // out_position vs out_varyings); landing that
            // is queued for vertex phase 4+.
            (ShaderStage::Vertex, StorageClass::Output) => Ok(self.params[6]),
            // Compute (params: uniforms, push, out_buffer,
            //          workgroup_id*3, local_id*3)
            (ShaderStage::Compute, StorageClass::Uniform) => Ok(self.params[0]),
            (ShaderStage::Compute, StorageClass::PushConstant) => Ok(self.params[1]),
            (ShaderStage::Compute, StorageClass::StorageBuffer) =>
                Err(BackendError::Unsupported(format!(
                    "compute StorageBuffer var {var_id} not resolved by the \
                     SSBO prologue (missing ssbo_bindings entry)",
                ))),
            (stage, sc) => Err(BackendError::Unsupported(format!(
                "no param mapping for stage={stage:?}, storage={sc:?}",
            ))),
        }
    }
}

/// Bounds of an SSBO-derived pointer (see `FnTranslator::guards`).
#[derive(Clone, Copy)]
struct SsboGuard {
    /// The binding's byte size (i64).
    size: ClifValue,
    /// Out-of-bounds accesses go here (the table's sink).
    sink: ClifValue,
    /// Dynamic byte offset from the buffer base (i64), if any.
    doff: Option<ClifValue>,
}

/// Bytes per StorageBuffer descriptor-table entry (ABI v5).
const SSBO_DESC_BYTES: usize = atrium_spv_runtime::SSBO_DESC_BYTES;

// Silence the unused-import warning until we use clif_types
// in a future phase.
#[allow(dead_code)]
fn _types_placeholder() -> cranelift_codegen::ir::Type { clif_types::F32 }

/// Build the Cranelift Signature matching the shader ABI
/// (`docs/spec/tier2-renderer.md` §4.1) for the given
/// stage.
fn build_signature(
    stage: ShaderStage,
    pointer_type: cranelift_codegen::ir::Type,
) -> Result<Signature, BackendError> {
    use cranelift_codegen::ir::types;
    let mut params: Vec<AbiParam> = Vec::new();
    match stage {
        ShaderStage::Fragment => {
            // atrium_fs_main(
            //   in_varyings:    *const u8,
            //   uniforms:       *const u8,
            //   push_constants: *const u8,
            //   frag_coord:     [f32; 4],   // 4× f32 by value
            //   samples_mask:   u32,
            //   out_color:      *mut [f32;4],
            //   out_depth:      *mut f32,
            // )
            params.push(AbiParam::new(pointer_type));   // in_varyings
            params.push(AbiParam::new(pointer_type));   // uniforms
            params.push(AbiParam::new(pointer_type));   // push_constants
            params.push(AbiParam::new(types::F32));     // frag_coord.x
            params.push(AbiParam::new(types::F32));     // frag_coord.y
            params.push(AbiParam::new(types::F32));     // frag_coord.z
            params.push(AbiParam::new(types::F32));     // frag_coord.w
            params.push(AbiParam::new(types::I32));     // samples_mask
            params.push(AbiParam::new(pointer_type));   // out_color
            params.push(AbiParam::new(pointer_type));   // out_depth
            params.push(AbiParam::new(types::I32));     // front_facing (gl_FrontFacing)
            params.push(AbiParam::new(types::I32));     // primitive_id (gl_PrimitiveID)
        }
        ShaderStage::Vertex => {
            // atrium_vs_main(
            //   in_attributes, in_attr_strides, uniforms,
            //   push_constants, vertex_index, instance_index,
            //   out_position, out_varyings, out_clip_distance,
            // )
            params.push(AbiParam::new(pointer_type)); // in_attributes
            params.push(AbiParam::new(pointer_type)); // in_attr_strides
            params.push(AbiParam::new(pointer_type)); // uniforms
            params.push(AbiParam::new(pointer_type)); // push_constants
            params.push(AbiParam::new(types::I32));   // vertex_index
            params.push(AbiParam::new(types::I32));   // instance_index
            params.push(AbiParam::new(pointer_type)); // out_position
            params.push(AbiParam::new(pointer_type)); // out_varyings
            params.push(AbiParam::new(pointer_type)); // out_clip_distance
            params.push(AbiParam::new(pointer_type)); // storage_table (SSBO)
        }
        ShaderStage::Compute => {
            // atrium_cs_main(uniforms, push_constants,
            //                out_buffer,
            //                workgroup_id[3], local_id[3],
            //                workgroup_buf)
            params.push(AbiParam::new(pointer_type)); // uniforms
            params.push(AbiParam::new(pointer_type)); // push_constants
            params.push(AbiParam::new(pointer_type)); // out_buffer (SSBO)
            // workgroup_id as three u32 (the C struct is
            // [u32; 3]; on the SystemV ABI it's passed
            // either by value in regs or as a pointer; we
            // use three direct u32 params to keep the ABI
            // explicit and selector-independent).
            params.push(AbiParam::new(types::I32));   // workgroup_id[0]
            params.push(AbiParam::new(types::I32));   // workgroup_id[1]
            params.push(AbiParam::new(types::I32));   // workgroup_id[2]
            params.push(AbiParam::new(types::I32));   // local_id[0]
            params.push(AbiParam::new(types::I32));   // local_id[1]
            params.push(AbiParam::new(types::I32));   // local_id[2]
            // workgroup_buf: per-workgroup scratch for
            // StorageClass::Workgroup variables; null when
            // the shader declares no workgroup-shared memory.
            params.push(AbiParam::new(pointer_type)); // workgroup_buf
        }
        other => return Err(BackendError::Unsupported(format!("shader stage {other:?} not supported on tier-2"))),
    }

    Ok(Signature {
        params,
        returns: vec![],
        call_conv: CallConv::SystemV,
    })
}

/// Compute the C-ABI symbol name a function exports.
///
/// Entry-point functions use the spec'd names
/// (`atrium_vs_main` / `atrium_fs_main` / `atrium_cs_main`)
/// regardless of their atrium-spv-ir `Function.name` —
/// that's the contract the daemon loads against.
fn byte_width_for_scalar_ty(ty: &Type) -> Result<u32, BackendError> {
    match ty {
        Type::I64 | Type::U64 => Ok(8),
        Type::F32 | Type::I32 | Type::U32 | Type::Bool => Ok(4),
        other => Err(BackendError::Unsupported(format!(
            "Op::Store scalar type {other:?} not supported on Cranelift CPU backend"
        ))),
    }
}

fn reject_non_32bit_atomic(
    ptr: &atrium_spv_ir::Value,
    tys: &[&Type],
) -> Result<(), BackendError> {
    let pointee_is_64 = matches!(
        &ptr.ty,
        Type::Pointer(_, inner) if matches!(**inner, Type::I64 | Type::U64)
    );
    if pointee_is_64 || tys.iter().any(|ty| matches!(ty, Type::I64 | Type::U64)) {
        return Err(BackendError::Unsupported(
            "64-bit SSBO atomics not supported on Cranelift CPU backend".into(),
        ));
    }
    if tys.iter().any(|ty| !matches!(ty, Type::I32 | Type::U32)) {
        return Err(BackendError::Unsupported(
            "non-32-bit SSBO atomics not supported on Cranelift CPU backend".into(),
        ));
    }
    Ok(())
}

/// Flags for SPIR-V atomics: always little-endian, aligned and
/// non-trapping like the rest of our memory accesses.
fn atomic_flags() -> cranelift_codegen::ir::MemFlags {
    let mut f = cranelift_codegen::ir::MemFlags::new();
    f.set_endianness(cranelift_codegen::ir::Endianness::Little);
    f
}

fn exported_symbol_name(func: &atrium_spv_ir::Function) -> String {
    match func.stage {
        ShaderStage::Vertex   => "atrium_vs_main".to_string(),
        ShaderStage::Fragment => "atrium_fs_main".to_string(),
        ShaderStage::Compute  => "atrium_cs_main".to_string(),
        _ => format!("atrium_{:?}_main", func.stage),
    }
}

fn is_subpass_ty(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Image(d) | Type::SampledImage(d) if d.is_subpass()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_spv_ir::{
        Block, BlockId, BlockKind, BuiltinKind, EntryPoint, Function, Inst, Value, VecElement,
    };

    fn num_workgroups_ir(stage: ShaderStage) -> Module {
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
    }

    #[test]
    fn num_workgroups_compiles_blob_and_rejects_non_compute() {
        let cs = num_workgroups_ir(ShaderStage::Compute);
        for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
            let out = compile_blob(&cs, target).expect("compute compile_blob");
            assert!(!out.blob.is_empty());
        }
        for stage in [ShaderStage::Vertex, ShaderStage::Fragment] {
            let m = num_workgroups_ir(stage);
            for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
                assert!(matches!(compile(&m, target), Err(BackendError::Unsupported(_))));
            }
        }
    }

    #[test]
    fn image_sample_dref_rejects_non_2d_images() {
        use atrium_spv_ir::ImageDimensionality;

        for dim in [ImageDimensionality::Dim2DArray, ImageDimensionality::Cube] {
            let img_ty = Type::SampledImage(dim);
            let sampled_image = Value { id: ValueId(1), ty: img_ty.clone() };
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
                    op: Op::ConstFloat { value: 0.0, kind: atrium_spv_ir::FloatKind::F32 },
                    result: Some(f_zero.clone()),
                    source_spirv_offset: 0,
                },
                Inst {
                    op: Op::ConstVec(vec![f_zero.clone(), f_zero.clone(), f_zero.clone()]),
                    result: Some(coord.clone()),
                    source_spirv_offset: 0,
                },
                Inst {
                    op: Op::ConstFloat { value: 0.0, kind: atrium_spv_ir::FloatKind::F32 },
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
            for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
                assert!(
                    matches!(compile(&m, target), Err(BackendError::Unsupported(_))),
                    "dim {dim:?} should fail closed on {target:?}"
                );
            }
        }
    }

    #[test]
    fn draw_index_compiles_in_vertex_and_indexed_ops_return_unsupported() {
        use atrium_spv_ir::{Block, BlockId, BlockKind, BuiltinKind, EntryPoint, Function, Inst, IntKind, Value};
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
        assert!(compile(&m, Target::Aarch64FreeBSD).is_ok());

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
        assert!(matches!(compile(&m, Target::Aarch64FreeBSD), Err(BackendError::Unsupported(_))));
    }

    fn ssbo_64bit_module(insts: Vec<Inst>) -> Module {
        let entry_block = BlockId(0);
        let mut blocks = HashMap::new();
        blocks.insert(entry_block, Block { id: entry_block, kind: BlockKind::Linear, insts });
        let mut ssbo_bindings = HashMap::new();
        ssbo_bindings.insert(100, (0, 0));
        Module {
            functions: vec![Function {
                name: "main".to_string(),
                stage: ShaderStage::Compute,
                params: Vec::new(),
                return_type: Type::Void,
                entry_block,
                blocks,
                local_size: Some((1, 1, 1)),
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
            entry_points: vec![EntryPoint {
                stage: ShaderStage::Compute,
                function_index: 0,
                name: "main".to_string(),
            }],
            uniforms: Vec::new(),
            push_constants_size: 0,
            vertex_inputs: Vec::new(),
            varyings: Vec::new(),
        }
    }

    #[test]
    fn rejects_64bit_atomics_and_msaa_image_fetch_without_sample() {
        use atrium_spv_ir::{ImageDimensionality, IntKind};
        let ssbo_ptr = Value {
            id: ValueId(100),
            ty: Type::Pointer(StorageClass::StorageBuffer, Box::new(Type::U64)),
        };
        let c64 = Value { id: ValueId(1), ty: Type::U64 };
        let res64 = Value { id: ValueId(2), ty: Type::U64 };
        let c64_inst = Inst {
            op: Op::ConstInt { value: 1, kind: IntKind::U64 },
            result: Some(c64.clone()),
            source_spirv_offset: 0,
        };
        let ret_inst = Inst { op: Op::Return, result: None, source_spirv_offset: 0 };

        let atomic_cases = vec![
            vec![
                Inst { op: Op::AtomicLoad(ssbo_ptr.clone()), result: Some(res64.clone()), source_spirv_offset: 0 },
                ret_inst.clone(),
            ],
            vec![
                c64_inst.clone(),
                Inst { op: Op::AtomicStore { ptr: ssbo_ptr.clone(), value: c64.clone() }, result: None, source_spirv_offset: 0 },
                ret_inst.clone(),
            ],
            vec![
                c64_inst.clone(),
                Inst { op: Op::AtomicIAdd { ptr: ssbo_ptr.clone(), value: c64.clone() }, result: Some(res64.clone()), source_spirv_offset: 0 },
                ret_inst.clone(),
            ],
            vec![
                c64_inst.clone(),
                Inst {
                    op: Op::AtomicCompareExchange {
                        ptr: ssbo_ptr.clone(),
                        expected: c64.clone(),
                        desired: c64.clone(),
                    },
                    result: Some(res64.clone()),
                    source_spirv_offset: 0,
                },
                ret_inst.clone(),
            ],
        ];

        for insts in atomic_cases {
            let m = ssbo_64bit_module(insts);
            for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
                assert!(
                    matches!(compile(&m, target), Err(BackendError::Unsupported(_))),
                    "64-bit atomic must return Err(Unsupported) on {target:?}"
                );
            }
        }

        // Defense in depth: ImageFetch on Dim2DMS without sample operand.
        let img = Value { id: ValueId(10), ty: Type::Image(ImageDimensionality::Dim2DMS) };
        let c_zero = Value { id: ValueId(11), ty: Type::I32 };
        let coord = Value { id: ValueId(12), ty: Type::Vec2(VecElement::I32) };
        let tex = Value { id: ValueId(13), ty: Type::Vec4(VecElement::F32) };
        let mut msaa_m = ssbo_64bit_module(vec![
            Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(img.clone()), source_spirv_offset: 0 },
            Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(c_zero.clone()), source_spirv_offset: 0 },
            Inst { op: Op::ConstVec(vec![c_zero.clone(), c_zero]), result: Some(coord.clone()), source_spirv_offset: 0 },
            Inst { op: Op::ImageFetch { image: img, coord, lod: None, sample: None }, result: Some(tex), source_spirv_offset: 0 },
            ret_inst,
        ]);
        msaa_m.functions[0].stage = ShaderStage::Fragment;
        msaa_m.entry_points[0].stage = ShaderStage::Fragment;
        msaa_m.functions[0].ssbo_bindings.clear();
        for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
            assert!(
                matches!(compile(&msaa_m, target), Err(BackendError::Unsupported(_))),
                "Dim2DMS ImageFetch without sample must return Err(Unsupported) on {target:?}"
            );
        }
    }

    #[test]
    fn store_64bit_guards_8_bytes() {
        use atrium_spv_ir::IntKind;
        let base_ptr = Value {
            id: ValueId(100),
            ty: Type::Pointer(StorageClass::StorageBuffer, Box::new(Type::U64)),
        };
        let ptr = Value {
            id: ValueId(101),
            ty: Type::Pointer(StorageClass::StorageBuffer, Box::new(Type::U64)),
        };
        let val = Value { id: ValueId(1), ty: Type::U64 };
        let m = ssbo_64bit_module(vec![
            Inst {
                op: Op::ConstInt { value: 0x0102_0304_0506_0708_u64 as i64, kind: IntKind::U64 },
                result: Some(val.clone()),
                source_spirv_offset: 0,
            },
            Inst {
                op: Op::AccessChain { base: base_ptr, byte_offset: 4 },
                result: Some(ptr.clone()),
                source_spirv_offset: 0,
            },
            Inst { op: Op::Store { ptr, value: val }, result: None, source_spirv_offset: 0 },
            Inst { op: Op::Return, result: None, source_spirv_offset: 0 },
        ]);
        let sig = build_signature(ShaderStage::Compute, clif_types::I64).unwrap();
        let clif = build_clif_function(
            &m.functions[0],
            clif_types::I64,
            UserFuncName::user(0, 0),
            sig,
        )
        .expect("build_clif_function");
        let ir = clif.display().to_string();
        assert!(
            ir.contains("iadd_imm") && ir.contains(", 12"),
            "expected 8-byte store at offset 4 to guard end = 12 in CLIF IR:\n{ir}"
        );
        assert!(
            ir.contains("store ") && ir.contains("v"),
            "expected store instruction in CLIF IR:\n{ir}"
        );
        for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
            compile(&m, target).expect("8-byte Store compiles cleanly");
        }
    }

    #[test]
    fn rejects_sub32_ints_and_int_dot_cleanly() {
        use atrium_spv_ir::{IntDotKind, IntKind};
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
            let m = ssbo_64bit_module(insts);
            for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
                assert!(
                    matches!(compile(&m, target), Err(BackendError::Unsupported(_))),
                    "sub-32-bit int / IntDot must return Err(Unsupported) on {target:?}"
                );
            }
        }
    }

    #[test]
    fn bitcast_rejects_sub32_bool_and_shape_mismatches() {
        use atrium_spv_ir::IntKind;
        let i32_a = Value { id: ValueId(1), ty: Type::I32 };
        let i32_b = Value { id: ValueId(2), ty: Type::I32 };
        let v2_i32 = Value { id: ValueId(3), ty: Type::Vec2(VecElement::I32) };
        let ret = Inst { op: Op::Return, result: None, source_spirv_offset: 0 };

        let cases: Vec<Vec<Inst>> = vec![
            // vec2<i32> -> vec4<i16> (sub-32-bit VecElement + lane count mismatch)
            vec![
                Inst { op: Op::ConstInt { value: 1, kind: IntKind::I32 }, result: Some(i32_a.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 2, kind: IntKind::I32 }, result: Some(i32_b.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![i32_a.clone(), i32_b.clone()]), result: Some(v2_i32.clone()), source_spirv_offset: 0 },
                Inst {
                    op: Op::Bitcast(v2_i32.clone(), Type::Vec4(VecElement::I16)),
                    result: Some(Value { id: ValueId(4), ty: Type::Vec4(VecElement::I16) }),
                    source_spirv_offset: 0,
                },
                ret.clone(),
            ],
            // i32 -> vec4<u8> (scalar-to-vector + sub-32-bit VecElement)
            vec![
                Inst { op: Op::ConstInt { value: 1, kind: IntKind::I32 }, result: Some(i32_a.clone()), source_spirv_offset: 0 },
                Inst {
                    op: Op::Bitcast(i32_a.clone(), Type::Vec4(VecElement::U8)),
                    result: Some(Value { id: ValueId(4), ty: Type::Vec4(VecElement::U8) }),
                    source_spirv_offset: 0,
                },
                ret.clone(),
            ],
            // vec2<i32> -> vec3<f32> (lane count mismatch)
            vec![
                Inst { op: Op::ConstInt { value: 1, kind: IntKind::I32 }, result: Some(i32_a.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 2, kind: IntKind::I32 }, result: Some(i32_b.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![i32_a.clone(), i32_b.clone()]), result: Some(v2_i32.clone()), source_spirv_offset: 0 },
                Inst {
                    op: Op::Bitcast(v2_i32.clone(), Type::Vec3(VecElement::F32)),
                    result: Some(Value { id: ValueId(4), ty: Type::Vec3(VecElement::F32) }),
                    source_spirv_offset: 0,
                },
                ret.clone(),
            ],
            // vec2<i32> -> i64 (vector-to-scalar bit-width repack)
            vec![
                Inst { op: Op::ConstInt { value: 1, kind: IntKind::I32 }, result: Some(i32_a.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 2, kind: IntKind::I32 }, result: Some(i32_b.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![i32_a.clone(), i32_b.clone()]), result: Some(v2_i32.clone()), source_spirv_offset: 0 },
                Inst {
                    op: Op::Bitcast(v2_i32.clone(), Type::I64),
                    result: Some(Value { id: ValueId(4), ty: Type::I64 }),
                    source_spirv_offset: 0,
                },
                ret.clone(),
            ],
            // i32 -> bool
            vec![
                Inst { op: Op::ConstInt { value: 1, kind: IntKind::I32 }, result: Some(i32_a.clone()), source_spirv_offset: 0 },
                Inst {
                    op: Op::Bitcast(i32_a.clone(), Type::Bool),
                    result: Some(Value { id: ValueId(4), ty: Type::Bool }),
                    source_spirv_offset: 0,
                },
                ret.clone(),
            ],
            // bool -> i32
            vec![
                Inst {
                    op: Op::ConstInt { value: 1, kind: IntKind::I32 },
                    result: Some(Value { id: ValueId(4), ty: Type::Bool }),
                    source_spirv_offset: 0,
                },
                Inst {
                    op: Op::Bitcast(Value { id: ValueId(4), ty: Type::Bool }, Type::I32),
                    result: Some(Value { id: ValueId(5), ty: Type::I32 }),
                    source_spirv_offset: 0,
                },
                ret.clone(),
            ],
        ];

        for insts in cases {
            let m = ssbo_64bit_module(insts);
            for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
                assert!(
                    matches!(compile(&m, target), Err(BackendError::Unsupported(_))),
                    "invalid Bitcast must return Err(Unsupported) on {target:?}"
                );
            }
        }

        // Valid 32-bit scalar and equal-lane 32-bit vector bitcasts still compile cleanly.
        let valid_m = ssbo_64bit_module(vec![
            Inst { op: Op::ConstInt { value: 0x3f80_0000, kind: IntKind::I32 }, result: Some(i32_a.clone()), source_spirv_offset: 0 },
            Inst { op: Op::ConstInt { value: 0x4000_0000, kind: IntKind::I32 }, result: Some(i32_b.clone()), source_spirv_offset: 0 },
            Inst { op: Op::ConstVec(vec![i32_a.clone(), i32_b.clone()]), result: Some(v2_i32.clone()), source_spirv_offset: 0 },
            Inst {
                op: Op::Bitcast(v2_i32, Type::Vec2(VecElement::F32)),
                result: Some(Value { id: ValueId(4), ty: Type::Vec2(VecElement::F32) }),
                source_spirv_offset: 0,
            },
            Inst {
                op: Op::Bitcast(i32_a, Type::F32),
                result: Some(Value { id: ValueId(5), ty: Type::F32 }),
                source_spirv_offset: 0,
            },
            ret,
        ]);
        for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
            compile(&valid_m, target).expect("valid 32-bit Bitcast must compile");
        }
    }

    #[test]
    fn rejects_view_index_and_subpass_data_cleanly() {
        use atrium_spv_ir::{
            Block, BlockId, BlockKind, BuiltinKind, EntryPoint, ImageDimensionality, Inst, IntKind,
            Value, VecElement,
        };
        let make_mod = |stage: ShaderStage, insts: Vec<Inst>| Module {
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
            make_mod(ShaderStage::Vertex, vec![Inst { op: Op::LoadBuiltin(BuiltinKind::ViewIndex), result: Some(vi.clone()), source_spirv_offset: 0 }, ret.clone()]),
            make_mod(ShaderStage::Fragment, vec![Inst { op: Op::LoadBuiltin(BuiltinKind::ViewIndex), result: Some(vi), source_spirv_offset: 0 }, ret.clone()]),
        ];
        for sub in [img, img_ms] {
            cases.push(make_mod(ShaderStage::Fragment, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![z.clone(), z.clone()]), result: Some(coord.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageRead { image: sub.clone(), coord: coord.clone() }, result: Some(tex.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_mod(ShaderStage::Fragment, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![z.clone(), z.clone()]), result: Some(coord.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageFetch { image: sub.clone(), coord: coord.clone(), lod: None, sample: None }, result: Some(tex.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_mod(ShaderStage::Fragment, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageQuerySize(sub.clone()), result: Some(qsize.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_mod(ShaderStage::Fragment, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::SampledImageQuerySizeLod { image: sub.clone(), lod: z.clone() }, result: Some(qsize.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
            cases.push(make_mod(ShaderStage::Compute, vec![
                Inst { op: Op::ImageHandle { set: 0, binding: 0 }, result: Some(sub.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstInt { value: 0, kind: IntKind::I32 }, result: Some(z.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ConstVec(vec![z.clone(), z.clone()]), result: Some(coord.clone()), source_spirv_offset: 0 },
                Inst { op: Op::ImageTexelPointer { image: sub, coord: coord.clone() }, result: Some(ptr_texel.clone()), source_spirv_offset: 0 },
                ret.clone(),
            ]));
        }
        for m in cases {
            for target in [Target::Aarch64FreeBSD, Target::X86_64FreeBSD] {
                assert!(
                    matches!(compile(&m, target), Err(BackendError::Unsupported(_))),
                    "ViewIndex/SubpassData must return Err(Unsupported) on {target:?}"
                );
            }
        }
    }
}

/// The byte offset of uniform block variable `id` in its stage's
/// `uniforms` argument ([`Function::uniform_block_offset`]).
fn uniform_block_offset(func: &atrium_spv_ir::Function, id: u32) -> Result<i32, BackendError> {
    func.uniform_block_offset(id)
        .and_then(|o| i32::try_from(o).ok())
        .ok_or_else(|| BackendError::Unsupported("uniform block offset out of range".into()))
}
