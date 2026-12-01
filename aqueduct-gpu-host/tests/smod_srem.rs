//! Cross-backend regression tests for SPIR-V `OpSMod` (floored, sign of
//! divisor) and `OpSRem` (truncated, sign of dividend) with negative dividends
//! and divisors across:
//! - the SPIR-V interpreter (`atrium-spv-tests`)
//! - Cranelift (`atrium-spv-compile --force-backend cranelift`)
//! - Bespoke (`atrium-spv-compile --force-backend bespoke`: `bespoke-arm64` on
//!   aarch64, `bespoke-x86` on x86_64)

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aqueduct_gpu::frame::{DispatchCmd, FrameBuilder};
use aqueduct_gpu::ids::{IdNamespace, ResourceId};
use aqueduct_gpu::opcodes::FrameOp;
use aqueduct_gpu::Tier2ComputeStateBlob;
use aqueduct_gpu_host::{Backend, Tier2Backend, Tier2Registry};
use atrium_spv_loader::LoaderConfig;
use atrium_spv_tests::harness::{
    assert_shader_agrees_all, BackendError, InterpreterRunner, ShaderRunner,
};
use atrium_spv_tests::interpreter::{Interpreter, ShaderInputs, ShaderOutputs};
use atrium_spv_tests::pixels::ColorTolerance;
use tempfile::TempDir;

fn locate_compile_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("ATRIUM_SPV_COMPILE") {
        let p = PathBuf::from(p);
        assert!(p.exists(), "ATRIUM_SPV_COMPILE binary not found at {}", p.display());
        return p;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("atrium-spv-compile");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.push("atrium-spv-compile");
    p.push("target");
    p.push("debug");
    p.push("atrium-spv-compile");
    assert!(p.exists(), "atrium-spv-compile binary not found at {}", p.display());
    p
}

fn make_forced_compiler(dir: &Path, real_bin: &Path, backend: &str) -> PathBuf {
    let wrapper = dir.join(format!("compile-{backend}.sh"));
    let escaped = real_bin.to_string_lossy().replace('\'', "'\\''");
    let body = format!("#!/bin/sh\nexec '{escaped}' --force-backend {backend} \"$@\"\n");
    std::fs::write(&wrapper, body).expect("write forced-backend wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
        .expect("chmod forced-backend wrapper");
    wrapper
}

struct Tier2ForcedRunner {
    label: &'static str,
    registry: Arc<Tier2Registry>,
    _cache_dir: TempDir,
    _wrapper_dir: TempDir,
}

impl std::fmt::Debug for Tier2ForcedRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tier2ForcedRunner").field("label", &self.label).finish()
    }
}

impl Tier2ForcedRunner {
    fn new(label: &'static str, force_backend: &'static str) -> Self {
        let cache_dir = TempDir::new().unwrap();
        let wrapper_dir = TempDir::new().unwrap();
        let compile_binary = make_forced_compiler(
            wrapper_dir.path(),
            &locate_compile_binary(),
            force_backend,
        );
        let registry = Arc::new(Tier2Registry::new(LoaderConfig {
            cache_root: cache_dir.path().to_path_buf(),
            abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
            compile_binary,
        }));
        Self {
            label,
            registry,
            _cache_dir: cache_dir,
            _wrapper_dir: wrapper_dir,
        }
    }
}

impl ShaderRunner for Tier2ForcedRunner {
    fn name(&self) -> &'static str {
        self.label
    }

    fn run(&self, spirv: &[u8], inputs: &ShaderInputs) -> Result<ShaderOutputs, BackendError> {
        let sid = self.registry.register(spirv).map_err(|e| match e {
            atrium_spv_loader::LoadError::Unsupported(s) => BackendError::Unsupported(s),
            other => BackendError::CompileFailed(format!("{other:?}")),
        })?;
        let loaded = self.registry.get(sid)
            .ok_or_else(|| BackendError::Runtime("missing loaded shader".into()))?;
        let fs_main = loaded.entry_points.fs_main
            .ok_or_else(|| BackendError::Runtime("missing fs_main".into()))?;

        let n = inputs.varyings_per_invocation.len().max(1);
        let pc_ptr = inputs.push_constants.as_ptr();
        let uni_ptr = if inputs.uniforms.is_empty() {
            std::ptr::null()
        } else {
            inputs.uniforms.as_ptr()
        };
        let mut pixels = Vec::with_capacity(n);
        for i in 0..n {
            let var_ptr = inputs.varyings_per_invocation.get(i)
                .filter(|v| !v.is_empty())
                .map_or(std::ptr::null(), |v| v.as_ptr());
            let mut out_color = [0.0f32; 4];
            let mut out_depth = 0.0f32;
            // SAFETY: `fs_main` was validated at dlopen time by atrium-spv-loader
            // and receives valid input/output slice pointers for this call.
            unsafe {
                fs_main(
                    var_ptr,
                    uni_ptr,
                    pc_ptr,
                    0.5,
                    0.5,
                    0.0,
                    1.0,
                    0,
                    out_color.as_mut_ptr(),
                    &mut out_depth,
                    1,
                    0,
                );
            }
            pixels.push(out_color);
        }
        Ok(ShaderOutputs { pixels })
    }
}

fn build_frag_push_mod_shader(convert_to_float: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand::LiteralBit32;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, []);

    let pc_st = b.type_struct([i32_ty, i32_ty]);
    b.decorate(pc_st, Decoration::Block, []);
    b.member_decorate(pc_st, 0, Decoration::Offset, [LiteralBit32(0)]);
    b.member_decorate(pc_st, 1, Decoration::Offset, [LiteralBit32(4)]);
    let ptr_pc = b.type_pointer(None, StorageClass::PushConstant, pc_st);
    let ptr_pc_i32 = b.type_pointer(None, StorageClass::PushConstant, i32_ty);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4_f32);

    let pc_var = b.variable(ptr_pc, None, StorageClass::PushConstant, None);
    let out_var = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out_var, Decoration::Location, [LiteralBit32(0)]);

    let c0 = b.constant_bit32(i32_ty, 0);
    let c1 = b.constant_bit32(i32_ty, 1);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let pa = b.access_chain(ptr_pc_i32, None, pc_var, [c0]).unwrap();
    let pb = b.access_chain(ptr_pc_i32, None, pc_var, [c1]).unwrap();
    let va = b.load(i32_ty, None, pa, None, []).unwrap();
    let vb = b.load(i32_ty, None, pb, None, []).unwrap();

    let smod = b.s_mod(i32_ty, None, va, vb).unwrap();
    let srem = b.s_rem(i32_ty, None, va, vb).unwrap();
    let sdiv = b.s_div(i32_ty, None, va, vb).unwrap();
    let umod = b.u_mod(i32_ty, None, va, vb).unwrap();

    let lanes = if convert_to_float {
        [
            b.convert_s_to_f(f32_ty, None, smod).unwrap(),
            b.convert_s_to_f(f32_ty, None, srem).unwrap(),
            b.convert_s_to_f(f32_ty, None, sdiv).unwrap(),
            b.convert_s_to_f(f32_ty, None, umod).unwrap(),
        ]
    } else {
        [
            b.bitcast(f32_ty, None, smod).unwrap(),
            b.bitcast(f32_ty, None, srem).unwrap(),
            b.bitcast(f32_ty, None, sdiv).unwrap(),
            b.bitcast(f32_ty, None, umod).unwrap(),
        ]
    };

    let color = b.composite_construct(vec4_f32, None, lanes).unwrap();
    b.store(out_var, color, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", [out_var]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn build_frag_const_neg_shader(a: i32, c: i32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand::LiteralBit32;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, []);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4_f32);
    let out_var = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out_var, Decoration::Location, [LiteralBit32(0)]);

    let ca = b.constant_bit32(i32_ty, a as u32);
    let cb = b.constant_bit32(i32_ty, c as u32);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    let smod = b.s_mod(i32_ty, None, ca, cb).unwrap();
    let srem = b.s_rem(i32_ty, None, ca, cb).unwrap();
    let sdiv = b.s_div(i32_ty, None, ca, cb).unwrap();
    let umod = b.u_mod(i32_ty, None, ca, cb).unwrap();
    let lanes = [
        b.convert_s_to_f(f32_ty, None, smod).unwrap(),
        b.convert_s_to_f(f32_ty, None, srem).unwrap(),
        b.convert_s_to_f(f32_ty, None, sdiv).unwrap(),
        b.convert_s_to_f(f32_ty, None, umod).unwrap(),
    ];
    let color = b.composite_construct(vec4_f32, None, lanes).unwrap();
    b.store(out_var, color, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", [out_var]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn build_compute_mod_shader(pair_count: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand::LiteralBit32;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let void_fn = b.type_function(void, []);

    let rt_i32 = b.type_runtime_array(i32_ty);
    b.decorate(rt_i32, Decoration::ArrayStride, [LiteralBit32(4)]);
    let ssbo_st = b.type_struct([rt_i32]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_i32 = b.type_pointer(None, StorageClass::StorageBuffer, i32_ty);

    let in_buf = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(in_buf, Decoration::DescriptorSet, [LiteralBit32(0)]);
    b.decorate(in_buf, Decoration::Binding, [LiteralBit32(0)]);

    let out_buf = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(out_buf, Decoration::DescriptorSet, [LiteralBit32(0)]);
    b.decorate(out_buf, Decoration::Binding, [LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();

    for k in 0..pair_count {
        let ia = b.constant_bit32(u32_ty, k * 2);
        let ib = b.constant_bit32(u32_ty, k * 2 + 1);
        let pa = b.access_chain(ptr_ssbo_i32, None, in_buf, [c0, ia]).unwrap();
        let pb = b.access_chain(ptr_ssbo_i32, None, in_buf, [c0, ib]).unwrap();
        let va = b.load(i32_ty, None, pa, None, []).unwrap();
        let vb = b.load(i32_ty, None, pb, None, []).unwrap();

        let smod = b.s_mod(i32_ty, None, va, vb).unwrap();
        let srem = b.s_rem(i32_ty, None, va, vb).unwrap();
        let sdiv = b.s_div(i32_ty, None, va, vb).unwrap();
        let udiv = b.u_div(i32_ty, None, va, vb).unwrap();
        let umod = b.u_mod(i32_ty, None, va, vb).unwrap();

        for (slot, val) in [smod, srem, sdiv, udiv, umod].into_iter().enumerate() {
            let oi = b.constant_bit32(u32_ty, k * 5 + slot as u32);
            let dst = b.access_chain(ptr_ssbo_i32, None, out_buf, [c0, oi]).unwrap();
            b.store(dst, val, None, []).unwrap();
        }
    }

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", [in_buf, out_buf]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1, 1, 1]);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn expected_smod(a: i32, b: i32) -> i32 {
    let r = a.wrapping_rem(b);
    if r != 0 && ((r < 0) != (b < 0)) { r.wrapping_add(b) } else { r }
}

/// Defined SPIR-V signed/unsigned division & remainder pairs (excludes `b == 0`
/// and `i32::MIN / -1` which trap in Cranelift on x86_64).
const DEFINED_CASES: &[(i32, i32)] = &[
    (7, 3),
    (-7, 3),
    (7, -3),
    (-7, -3),
    (6, 3),
    (-6, 3),
    (6, -3),
    (-6, -3),
    (0, 5),
    (0, -5),
    (i32::MIN, 3),
    (i32::MIN, -3),
    (i32::MAX, -2),
    (1, i32::MIN),
    (-1, i32::MIN),
    (-100, 7),
    (-1, 33),
];

#[test]
fn smod_srem_fragment_agrees_across_interpreter_cranelift_and_bespoke() {
    let spv_bits = build_frag_push_mod_shader(false);
    let spv_float = build_frag_push_mod_shader(true);

    let interp = InterpreterRunner::default();
    let cranelift = Tier2ForcedRunner::new("cranelift", "cranelift");
    let bespoke = Tier2ForcedRunner::new("bespoke", "bespoke");
    let runners: [&dyn ShaderRunner; 3] = [&interp, &cranelift, &bespoke];

    // Bit-exact check across all 17 defined negative/positive/boundary pairs.
    for &(a, b) in DEFINED_CASES {
        let mut inp = ShaderInputs::default();
        inp.push_constants[0..4].copy_from_slice(&a.to_le_bytes());
        inp.push_constants[4..8].copy_from_slice(&b.to_le_bytes());

        let expected = [
            expected_smod(a, b),
            a.wrapping_rem(b),
            a.wrapping_div(b),
            ((a as u32) % (b as u32)) as i32,
        ];
        for r in &runners {
            let out = r.run(&spv_bits, &inp)
                .unwrap_or_else(|e| panic!("{} failed for ({a}, {b}): {e}", r.name()));
            let got = out.pixels[0].map(|f| f.to_bits() as i32);
            assert_eq!(got, expected, "{} diverged on ({a}, {b})", r.name());
        }
    }

    // Strict 3-way float-output harness check (`assert_shader_agrees_all`, no skips)
    // on exact-f32-representable negative dividend/divisor pairs.
    let float_cases: &[(i32, i32)] = &[
        (7, 3), (-7, 3), (7, -3), (-7, -3), (-6, 3), (-6, -3), (-100, 7),
    ];
    for &(a, b) in float_cases {
        let mut inp = ShaderInputs::default();
        inp.push_constants[0..4].copy_from_slice(&a.to_le_bytes());
        inp.push_constants[4..8].copy_from_slice(&b.to_le_bytes());
        assert_shader_agrees_all(&spv_float, &inp, ColorTolerance::Exact, &runners);
    }

    // Constant negative-literal shader across all 3 runners.
    for &(a, b) in &[(-7, 3), (7, -3), (-7, -3), (-6, -3)] {
        let spv_const = build_frag_const_neg_shader(a, b);
        assert_shader_agrees_all(
            &spv_const,
            &ShaderInputs::default(),
            ColorTolerance::Exact,
            &runners,
        );
    }
}

fn run_tier2_compute(
    force_backend: &str,
    spv: &[u8],
    in_bytes: &[u8],
    out_byte_len: usize,
) -> Vec<u8> {
    let cache_dir = TempDir::new().unwrap();
    let wrapper_dir = TempDir::new().unwrap();
    let compile_binary = make_forced_compiler(
        wrapper_dir.path(),
        &locate_compile_binary(),
        force_backend,
    );
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary,
    }));
    let shader_id = registry.register(spv)
        .unwrap_or_else(|e| panic!("register compute ({force_backend}): {e:?}"));
    let backend = Tier2Backend::new(registry);
    backend.set_compute_output_capacity(out_byte_len.max(in_bytes.len()).max(256));

    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xC100);
    backend.bind_compute_pipeline(
        pipeline_id,
        shader_id,
        Tier2ComputeStateBlob {
            local_size_x: 1,
            local_size_y: 1,
            local_size_z: 1,
            ssbo_binding_count: 2,
            ..Default::default()
        },
    );
    backend.set_compute_input_for_binding(0, in_bytes.to_vec());

    let mut fb = FrameBuilder::new(256);
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_dispatch(DispatchCmd {
        group_count_x: 1,
        group_count_y: 1,
        group_count_z: 1,
    }).unwrap();
    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xC101);
    assert!(backend.submit_frame(fence, 1, fb.as_bytes()));
    backend.compute_output_bytes_for_binding(1)
        .expect("binding 1 compute output")[..out_byte_len]
        .to_vec()
}

#[test]
fn smod_srem_compute_agrees_across_interpreter_cranelift_and_bespoke() {
    let spv = build_compute_mod_shader(DEFINED_CASES.len() as u32);
    let mut in_bytes = Vec::with_capacity(DEFINED_CASES.len() * 8);
    for &(a, b) in DEFINED_CASES {
        in_bytes.extend_from_slice(&a.to_le_bytes());
        in_bytes.extend_from_slice(&b.to_le_bytes());
    }
    let out_len = DEFINED_CASES.len() * 5 * 4;

    let interp = Interpreter::new(&spv).expect("parse compute spv");
    let mut interp_ssbos = vec![in_bytes.clone(), vec![0u8; out_len]];
    interp.run_compute([1, 1, 1], &mut interp_ssbos).expect("interpreter compute");
    let interp_out = &interp_ssbos[1];

    let cranelift_out = run_tier2_compute("cranelift", &spv, &in_bytes, out_len);
    let bespoke_out = run_tier2_compute("bespoke", &spv, &in_bytes, out_len);

    assert_eq!(interp_out.as_slice(), cranelift_out.as_slice(),
        "interpreter vs cranelift compute mismatch");
    assert_eq!(bespoke_out.as_slice(), cranelift_out.as_slice(),
        "bespoke vs cranelift compute mismatch");

    let words: Vec<i32> = interp_out
        .chunks_exact(4)
        .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    for (k, &(a, b)) in DEFINED_CASES.iter().enumerate() {
        let base = k * 5;
        assert_eq!(words[base], expected_smod(a, b), "smod({a}, {b})");
        assert_eq!(words[base + 1], a.wrapping_rem(b), "srem({a}, {b})");
        assert_eq!(words[base + 2], a.wrapping_div(b), "sdiv({a}, {b})");
        assert_eq!(words[base + 3] as u32, (a as u32) / (b as u32), "udiv({a}, {b})");
        assert_eq!(words[base + 4] as u32, (a as u32) % (b as u32), "umod({a}, {b})");
    }
}
