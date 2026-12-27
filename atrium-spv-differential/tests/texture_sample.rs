//! `texture_sample_centre_rgbw` — first differential
//! test for the texture/sampler arc. Builds a `sampler2D`
//! shader that returns `texture(tex, vec2(0.5))`, drives
//! it through the interpreter and the Cranelift backend
//! (the bespoke backend currently skips as `Unsupported`
//! — it lands in phase 5), and asserts both runners agree
//! on the bilinear-centre average pixel.
//!
//! Exercises the v1 descriptor ABI (atrium-spv-runtime
//! `UNIFORMS_HELPERS_BASE` / `UNIFORMS_DESC_BASE`): the
//! uniforms buffer's first 16 bytes carry the runtime
//! helper function pointer, the next 16 bytes carry the
//! descriptor slot (tex_desc* + samp_desc*). The Cranelift
//! backend's emitted code reads those + builds a stack
//! slot for `out_rgba` + calls `atrium_tex_sample_2d` via
//! the loaded fn pointer.

use atrium_spv_runtime::{
    FilterMode, SamplerDesc, TexDesc, TexFormat, WrapMode,
    DESC_SLOT_BYTES, UNIFORMS_DESC_BASE,
    descriptor_table_buffer, write_descriptor_slot, write_helper_pointers,
};
use atrium_spv_tests::harness::{
    assert_shader_agrees, BackendError, InterpreterRunner, ShaderRunner,
};
use atrium_spv_tests::interpreter::{ShaderInputs, TextureBinding};

use atrium_spv_differential::{BespokeRunner, CraneliftRunner};

fn build_sample_centre_shader() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, MemoryModel,
        StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec2_f32 = b.type_vector(f32_ty, 2);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let uv = b.constant_composite(vec2_f32, vec![c_half, c_half]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let pixel = b.image_sample_implicit_lod(
        vec4_f32, None, sampled, uv, None, vec![]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn texture_sample_centre_rgbw() {
    // 2×2 RGBA8 checkerboard: red, green / blue, white.
    // Sampled at u=v=0.5 with Bilinear/Clamp the result
    // is the four-texel mean — (0.5, 0.5, 0.5, 1.0).
    let pixels: Vec<u8> = vec![
        255,   0,   0, 255,   // (0,0) red
          0, 255,   0, 255,   // (1,0) green
          0,   0, 255, 255,   // (0,1) blue
        255, 255, 255, 255,   // (1,1) white
    ];
    // Host-side descriptor structs. Their addresses go into
    // the uniforms buffer below; they must outlive the
    // shader invocations.
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };

    // Build the uniforms buffer per the v1 ABI: helper
    // header at byte 0, descriptor table starting at
    // UNIFORMS_DESC_BASE.
    let mut uniforms = descriptor_table_buffer(/*count=*/1);
    assert_eq!(uniforms.len(), UNIFORMS_DESC_BASE + DESC_SLOT_BYTES);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }

    // For the interpreter, the same texture+sampler shows
    // up via a TextureBinding (host-owned data + dims +
    // format + sampler). The interpreter doesn't read
    // descriptors out of `uniforms`; it looks the binding
    // up by (set, binding).
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };

    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_centre_shader();

    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();

    // The bespoke runner isn't in the corpus here — it
    // currently returns Unsupported for Op::ImageHandle
    // (phase 5 wires it). assert_shader_agrees handles
    // that with skip semantics, but we don't need it in
    // the corpus at all for this test.
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    // Sanity-check pin the absolute value too — guards
    // against both runners agreeing on garbage.
    use atrium_spv_tests::interpreter::Interpreter;
    let interp = Interpreter::new(&spirv).unwrap();
    let out = interp.run_fragment(&inputs).unwrap();
    let p = &out.pixels[0];
    for k in 0..3 { assert!((p[k] - 0.5).abs() < 1e-6,
        "lane {k}: expected 0.5, got {} (full {:?})", p[k], p); }
    assert!((p[3] - 1.0).abs() < 1e-6);

    // Catch the "unused" warning on BackendError without
    // forcing test-time usage.
    let _ = std::marker::PhantomData::<BackendError>;
}

/// Arc 72: sample an `Rgba32Float` texture and verify the
/// f32 lanes round-trip exactly through the sampler.  Uses
/// the same single-tap shader as the centre-RGBW test but
/// with a 1×1 texture (no bilinear blending) so the result
/// matches the input bits for bits.  Confirms the new
/// `TexFormat::Rgba32Float` wire value is reachable through
/// compiled SPIR-V on both backends + the interpreter.
#[test]
fn texture_sample_rgba32f_exact_roundtrip() {
    // 1×1 vec4 texture with HDR values: extreme negative,
    // > 1 component, and a tiny finite to catch unintended
    // clamping or u8-unorm round-trips.
    let pixels: Vec<f32> = vec![-3.14, 0.0, 25.5, 1e-6];
    let bytes: Vec<u8> = pixels.iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: bytes.as_ptr(),
        width: 1, height: 1, stride_bytes: 16,
        format: TexFormat::Rgba32Float as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: bytes.clone(),
        width: 1, height: 1, stride_bytes: 16,
        format: TexFormat::Rgba32Float as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_centre_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    // Pin the absolute values: must match the input exactly
    // (single texel, no filtering blend).
    let out = atrium_spv_differential::native_runner().run(&spirv, &inputs).unwrap();
    let p = &out.pixels[0];
    assert_eq!(p[0], -3.14);
    assert_eq!(p[1],  0.0);
    assert_eq!(p[2], 25.5);
    assert_eq!(p[3],  1e-6);
}

/// Arc 81: end-to-end R8Unorm sampling.  Single-channel
/// textures are common for masks, alpha-only data, and
/// stencil-like overlays.  Spec semantics:
///   r = byte / 255.0; g = b = 0; a = 1.
/// Sampled at the centre of a 1×1 texel containing 200 (out
/// of 255) → expected (200/255, 0, 0, 1).
#[test]
fn texture_sample_r8unorm_replicates_red_alpha_one() {
    let pixels: Vec<u8> = vec![200];  // single texel.
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 1, height: 1, stride_bytes: 1,
        format: TexFormat::R8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 1, height: 1, stride_bytes: 1,
        format: TexFormat::R8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_centre_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    let out = atrium_spv_differential::native_runner().run(&spirv, &inputs).unwrap();
    let p = &out.pixels[0];
    assert!((p[0] - 200.0 / 255.0).abs() < 1e-6,
        "R: expected 200/255, got {}", p[0]);
    assert_eq!(p[1], 0.0, "G should be 0");
    assert_eq!(p[2], 0.0, "B should be 0");
    assert_eq!(p[3], 1.0, "A should be 1");
}

/// Arc 77: end-to-end Rgba8Srgb sampling.  Mid-grey sRGB
/// (R=G=B=128) decodes to ≈0.21586 linear; alpha stays
/// linear at 200/255.  Verifies the sRGB→linear de-gamma
/// curve fires through compiled SPIR-V via the real
/// runtime helper.
#[test]
fn texture_sample_rgba8srgb_exact_roundtrip() {
    let pixels: Vec<u8> = vec![128, 128, 128, 200];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Srgb as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Srgb as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_centre_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    // sRGB curve is a `powf(2.4)` — pin tolerance to 1e-4.
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-4 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    // Pin the linear values: R/G/B de-gamma'd, A linear.
    let out = atrium_spv_differential::native_runner().run(&spirv, &inputs).unwrap();
    let p = &out.pixels[0];
    for k in 0..3 {
        assert!((p[k] - 0.21586).abs() < 1e-4,
            "lane {k}: expected ~0.21586 (sRGB 128 -> linear), got {}", p[k]);
    }
    assert!((p[3] - 200.0 / 255.0).abs() < 1e-6,
        "A should stay linear: got {}", p[3]);
}

/// Arc 76: end-to-end Rgba16Float sampling.  Builds a 1×1
/// HDR texture with values that are exactly f16-representable
/// (so the round-trip is lossless), samples through compiled
/// SPIR-V, asserts byte-identical output across all three
/// runners.  Exercises the `f16_to_f32` decoder via the real
/// runtime helper.
#[test]
fn texture_sample_rgba16f_exact_roundtrip() {
    // f16 bit patterns:
    //   0x3C00 =  1.0
    //   0xBC00 = -1.0
    //   0x4000 =  2.0
    //   0xB800 = -0.5
    let pixels: Vec<u16> = vec![0x3C00, 0xBC00, 0x4000, 0xB800];
    let bytes: Vec<u8> = pixels.iter()
        .flat_map(|h| h.to_le_bytes())
        .collect();
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: bytes.as_ptr(),
        width: 1, height: 1, stride_bytes: 8,
        format: TexFormat::Rgba16Float as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: bytes.clone(),
        width: 1, height: 1, stride_bytes: 8,
        format: TexFormat::Rgba16Float as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_centre_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    // Pin via bespoke (the f16 decoder ran via real
    // function call); values are exactly f16-representable
    // so no rounding error.
    let out = atrium_spv_differential::native_runner().run(&spirv, &inputs).unwrap();
    let p = &out.pixels[0];
    assert_eq!(p[0],  1.0);
    assert_eq!(p[1], -1.0);
    assert_eq!(p[2],  2.0);
    assert_eq!(p[3], -0.5);
}

/// Same texture, but the shader also computes a tint
/// vec4 *before* the sample and multiplies the sampled
/// pixel by it. The tint's V-regs are loop-carried across
/// the `blr` to `atrium_tex_sample_2d`, so the bespoke
/// backend's cross-call spill/reload of every owned V-reg
/// gates this test — without it the post-sample FMul
/// would read clobbered tint values and produce garbage.
fn build_tinted_sample_shader() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, MemoryModel,
        StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec2_f32 = b.type_vector(f32_ty, 2);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    // uv = (0.25, 0.25) → centre of texel (0,0) under
    // Nearest/Clamp on the 2x2 RGBW checker → red.
    let c_quarter = b.constant_bit32(f32_ty, 0.25f32.to_bits());
    let uv = b.constant_composite(vec2_f32, vec![c_quarter, c_quarter]);
    // tint = (0.5, 0.25, 0.75, 1.0) — four distinct lanes
    // so a garbled cross-call reload would visibly diverge.
    let c_t0 = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_t1 = b.constant_bit32(f32_ty, 0.25f32.to_bits());
    let c_t2 = b.constant_bit32(f32_ty, 0.75f32.to_bits());
    let c_t3 = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let tint = b.constant_composite(vec4_f32, vec![c_t0, c_t1, c_t2, c_t3]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let pixel = b.image_sample_implicit_lod(
        vec4_f32, None, sampled, uv, None, vec![]).unwrap();
    let result = b.f_mul(vec4_f32, None, pixel, tint).unwrap();
    b.store(out, result, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

/// `texture_sample_tinted` — exercises the cross-call
/// save/restore by carrying a tint vec4 across the
/// `ImageSample`. The tint lanes are live across `blr` to
/// `atrium_tex_sample_2d`; the bespoke spill/reload
/// preserves them. Also covers the `last_use` fix for
/// ImageSample's coord-lane propagation — without it
/// `c_quarter`'s V-reg would be recycled before the
/// sample reads it, clobbering the uv argument.
#[test]
fn texture_sample_tinted() {
    // Same 2x2 RGBW checker + Nearest/Clamp sampler. At
    // u=v=0.25 the Nearest sampler resolves to texel
    // (0,0) → red (1, 0, 0, 1). The shader multiplies by
    // tint=(0.5, 0.25, 0.75, 1.0), so we expect
    // (0.5, 0, 0, 1).
    let pixels: Vec<u8> = vec![
        255,   0,   0, 255,
          0, 255,   0, 255,
          0,   0, 255, 255,
        255, 255, 255, 255,
    ];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
            mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Nearest as u32,
        min_filter: FilterMode::Nearest as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_tinted_sample_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    // Sanity pin.
    use atrium_spv_tests::interpreter::Interpreter;
    let interp = Interpreter::new(&spirv).unwrap();
    let out = interp.run_fragment(&inputs).unwrap();
    let p = &out.pixels[0];
    let expected = [0.5_f32, 0.0, 0.0, 1.0];
    for k in 0..4 {
        assert!((p[k] - expected[k]).abs() < 1e-6,
            "lane {k}: expected {}, got {} (full {:?})",
            expected[k], p[k], p);
    }
    let _ = DESC_SLOT_BYTES;
    let _ = UNIFORMS_DESC_BASE;
}

/// Arc 40: shadow sampler `texture(sampler2DShadow, vec3)`.
/// Lowered at the frontend to:
///   r        = ImageSample(coord)
///   cond     = FOrdLe(r.r, dref)
///   result   = cond ? 1.0 : 0.0
/// No new helpers, no backend changes.
fn build_sample_dref_shader(dref_val: f32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, MemoryModel,
        StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec2_f32 = b.type_vector(f32_ty, 2);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    // Depth-image type: Dim2D + Depth=1.
    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 1, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_one  = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let c_zero = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let c_dref = b.constant_bit32(f32_ty, dref_val.to_bits());
    let uv = b.constant_composite(vec2_f32, vec![c_half, c_half]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let compare = b.image_sample_dref_implicit_lod(
        f32_ty, None, sampled, uv, c_dref, None, vec![]).unwrap();
    // Splat scalar compare into vec4 (compare, 0, 0, 1) for
    // the output store.
    let pixel = b.composite_construct(vec4_f32, None,
        vec![compare, c_zero, c_zero, c_one]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

fn run_dref_shader(dref_val: f32, expected: f32) {
    // 1x1 texture with R = 128/255 ≈ 0.502, sampled at centre.
    let pixels: Vec<u8> = vec![128, 0, 0, 255];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Nearest as u32,
        min_filter: FilterMode::Nearest as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_dref_shader(dref_val);
    // Interpreter doesn't handle OpImageSampleDrefImplicitLod,
    // so it'll report Unsupported.  Drop it and let
    // bespoke + cranelift agree (assert_shader_agrees needs
    // ≥2 successful runners).
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    // Pin against the bespoke runner directly (skip interp).
    let out = atrium_spv_differential::native_runner().run(&spirv, &inputs).unwrap();
    let p = &out.pixels[0];
    assert!((p[0] - expected).abs() < 1e-6,
        "dref={dref_val} expected {expected}, got {} (full {:?})",
        p[0], p);
}

/// Arc 42: projective shadow sampler (Arc 37 + Arc 40 combo).
/// `textureProj(sampler2DShadow, vec3(s, t, q), dref)` →
/// coord' = (s/q, t/q); sample; compare R <= dref.
fn build_sample_proj_dref_shader(dref_val: f32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, MemoryModel,
        StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec3_f32 = b.type_vector(f32_ty, 3);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 1, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_one  = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let c_zero = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let c_dref = b.constant_bit32(f32_ty, dref_val.to_bits());
    // (0.5, 0.5, 1.0) → after /q = (0.5, 0.5).
    let uvq = b.constant_composite(vec3_f32, vec![c_half, c_half, c_one]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let compare = b.image_sample_proj_dref_implicit_lod(
        f32_ty, None, sampled, uvq, c_dref, None, vec![]).unwrap();
    let pixel = b.composite_construct(vec4_f32, None,
        vec![compare, c_zero, c_zero, c_one]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

fn run_proj_dref_shader(dref_val: f32, expected: f32) {
    let pixels: Vec<u8> = vec![128, 0, 0, 255];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Nearest as u32,
        min_filter: FilterMode::Nearest as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_proj_dref_shader(dref_val);
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    let out = atrium_spv_differential::native_runner().run(&spirv, &inputs).unwrap();
    let p = &out.pixels[0];
    assert!((p[0] - expected).abs() < 1e-6,
        "dref={dref_val} expected {expected}, got {} (full {:?})",
        p[0], p);
}

#[test]
fn texture_sample_proj_dref_pass() { run_proj_dref_shader(0.8, 1.0); }

/// Arc 54: shadow gather.  textureGather(sampler2DShadow,
/// vec2(0.5, 0.5), dref) returns a vec4 of depth-compare
/// results at the 2x2 footprint.  Texture is a 2x2 grid with
/// R values (0.2, 0.5, 0.7, 1.0).  With dref=0.6, depth-le-
/// dref is (true, true, false, false).  The exact lane order
/// depends on gather's footprint convention; we just check
/// the count of 1.0 lanes (must be 2) and that bespoke +
/// cranelift produce identical output.
fn build_sample_dref_gather_shader(dref_val: f32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, MemoryModel,
        StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec2_f32 = b.type_vector(f32_ty, 2);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    // Depth image: Dim2D + Depth=1.
    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 1, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_dref = b.constant_bit32(f32_ty, dref_val.to_bits());
    let uv = b.constant_composite(vec2_f32, vec![c_half, c_half]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let pixel = b.image_dref_gather(
        vec4_f32, None, sampled, uv, c_dref, None, vec![]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn texture_dref_gather_counts_match() {
    // 2x2 texture: R values 0.2, 0.5 / 0.7, 1.0 (as u8 / 255).
    // dref = 0.6 → expect 2 lanes pass (0.2 and 0.5 are ≤ 0.6).
    let pixels: Vec<u8> = vec![
        ( 0.2 * 255.0) as u8, 0, 0, 255,
        ( 0.5 * 255.0) as u8, 0, 0, 255,
        ( 0.7 * 255.0) as u8, 0, 0, 255,
        ( 1.0 * 255.0) as u8, 0, 0, 255,
    ];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Nearest as u32,
        min_filter: FilterMode::Nearest as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_dref_gather_shader(0.6);
    let runners: [Box<dyn ShaderRunner>; 2] = [
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    // The interpreter doesn't do gather-dref, so the
    // comparison needs bespoke; on other hosts the pin below
    // still checks Cranelift's answer.
    if atrium_spv_differential::HOST_HAS_BESPOKE {
        assert_shader_agrees(&spirv, &inputs, tol, &refs);
    }

    // Pin via cranelift: must be exactly 2 lanes == 1.0 (the
    // texels 0.2 and 0.5 satisfy ≤ 0.6).
    let out = CraneliftRunner::default().run(&spirv, &inputs).unwrap();
    let p = &out.pixels[0];
    let count_one = p.iter().filter(|&&v| (v - 1.0).abs() < 1e-5).count();
    let count_zero = p.iter().filter(|&&v| v.abs() < 1e-5).count();
    assert_eq!(count_one, 2, "expected 2 lanes ≤ dref, got {p:?}");
    assert_eq!(count_zero, 2, "expected 2 lanes > dref, got {p:?}");
}

#[test]
fn texture_sample_proj_dref_fail() { run_proj_dref_shader(0.2, 0.0); }

#[test]
fn texture_sample_dref_pass() {
    // Texel R ≈ 0.502; dref = 0.8 → 0.502 ≤ 0.8 → compare = 1.
    run_dref_shader(0.8, 1.0);
}

#[test]
fn texture_sample_dref_fail() {
    // Texel R ≈ 0.502; dref = 0.2 → 0.502 ≤ 0.2 false → 0.
    run_dref_shader(0.2, 0.0);
}

/// Arc 37 follow-up: projective texturing with an explicit
/// LOD operand.  `OpImageSampleProjExplicitLod` with coord
/// `(0.5, 0.5, 1.0)` and lod=0 — after the q=1 divide reduces
/// to a plain sample at `(0.5, 0.5)` with mip 0.  Exercises
/// the Proj-Explicit branch (extracts the LOD operand from
/// SPIR-V index 2, *before* the image-operand mask shift).
fn build_sample_proj_explicit_lod_shader() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, ImageOperands,
        MemoryModel, StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec3_f32 = b.type_vector(f32_ty, 3);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_one  = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let c_zero = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let uvq = b.constant_composite(vec3_f32, vec![c_half, c_half, c_one]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let pixel = b.image_sample_proj_explicit_lod(
        vec4_f32, None, sampled, uvq,
        ImageOperands::LOD,
        vec![rspirv::dr::Operand::IdRef(c_zero)]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn texture_sample_proj_explicit_lod() {
    let pixels: Vec<u8> = vec![
        255,   0,   0, 255,
          0, 255,   0, 255,
          0,   0, 255, 255,
        255, 255, 255, 255,
    ];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_proj_explicit_lod_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    use atrium_spv_tests::interpreter::Interpreter;
    let interp = Interpreter::new(&spirv).unwrap();
    let out = interp.run_fragment(&inputs).unwrap();
    let p = &out.pixels[0];
    for k in 0..3 { assert!((p[k] - 0.5).abs() < 1e-6,
        "lane {k}: expected 0.5, got {} (full {:?})", p[k], p); }
    assert!((p[3] - 1.0).abs() < 1e-6);
}

/// Arc 38: `textureQueryLod(sampler, uv)` returns vec2(0, 0)
/// in Tier-2's derivative-free implicit-LOD world.  Shader
/// stores the lod into the red channel of the output.
fn build_query_lod_shader() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, MemoryModel,
        StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.capability(Capability::ImageQuery);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec2_f32 = b.type_vector(f32_ty, 2);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_one  = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let uv = b.constant_composite(vec2_f32, vec![c_half, c_half]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let lod = b.image_query_lod(vec2_f32, None, sampled, uv).unwrap();
    let lod0 = b.composite_extract(f32_ty, None, lod, vec![0]).unwrap();
    let lod1 = b.composite_extract(f32_ty, None, lod, vec![1]).unwrap();
    let pixel = b.composite_construct(vec4_f32, None,
        vec![lod0, lod1, c_half, c_one]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn texture_query_lod_returns_zero_vec2() {
    let pixels: Vec<u8> = vec![255, 0, 0, 255];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 1, height: 1, stride_bytes: 4,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_query_lod_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    use atrium_spv_tests::interpreter::Interpreter;
    let interp = Interpreter::new(&spirv).unwrap();
    let out = interp.run_fragment(&inputs).unwrap();
    let p = &out.pixels[0];
    assert_eq!(p[0], 0.0, "lod lane 0 should be 0, got {}", p[0]);
    assert_eq!(p[1], 0.0, "lod lane 1 should be 0, got {}", p[1]);
}

/// Arc 37: projective texturing.  Builds a shader that uses
/// `OpImageSampleProjImplicitLod` with coord `(0.5, 0.5, 1.0)`.
/// After the q=1 divide this reduces to a plain sample at
/// `(0.5, 0.5)` — same expected output as the non-proj test.
/// Exercises the frontend's Proj→FDiv+ConstVec lowering.
fn build_sample_proj_centre_shader() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, MemoryModel,
        StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec3_f32 = b.type_vector(f32_ty, 3);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_one  = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    // (0.5, 0.5, 1.0) → after /q gives (0.5, 0.5).
    let uvq = b.constant_composite(vec3_f32, vec![c_half, c_half, c_one]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let pixel = b.image_sample_proj_implicit_lod(
        vec4_f32, None, sampled, uvq, None, vec![]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn texture_sample_proj_implicit_lod() {
    let pixels: Vec<u8> = vec![
        255,   0,   0, 255,
          0, 255,   0, 255,
          0,   0, 255, 255,
        255, 255, 255, 255,
    ];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_proj_centre_shader();
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    use atrium_spv_tests::interpreter::Interpreter;
    let interp = Interpreter::new(&spirv).unwrap();
    let out = interp.run_fragment(&inputs).unwrap();
    let p = &out.pixels[0];
    for k in 0..3 { assert!((p[k] - 0.5).abs() < 1e-6,
        "lane {k}: expected 0.5, got {} (full {:?})", p[k], p); }
    assert!((p[3] - 1.0).abs() < 1e-6);
}

/// Arc 36: same centre-RGBW sample, but the shader uses
/// `OpImageSampleImplicitLod` with an `Image-Operands::Bias`
/// argument.  With a single-mip texture and our mip-0-only
/// implicit-LOD, Bias collapses to "select mip 0", so all
/// three runners must still agree on the bilinear-centre
/// average.  Exercises the frontend's new Bias→ExplicitLod
/// translation.
fn build_sample_centre_bias_shader(bias: f32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode,
        ExecutionModel, FunctionControl, ImageFormat, ImageOperands,
        MemoryModel, StorageClass as SpvStorageClass,
    };

    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec2_f32 = b.type_vector(f32_ty, 2);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let image_ty = b.type_image(
        f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let sampled_image_ty = b.type_sampled_image(image_ty);

    let ptr_uc_si = b.type_pointer(
        None, SpvStorageClass::UniformConstant, sampled_image_ty);
    let ptr_out_vec4 = b.type_pointer(
        None, SpvStorageClass::Output, vec4_f32);

    let tex = b.variable(ptr_uc_si, None, SpvStorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out_vec4, None, SpvStorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let uv = b.constant_composite(vec2_f32, vec![c_half, c_half]);
    let c_bias = b.constant_bit32(f32_ty, bias.to_bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let sampled = b.load(sampled_image_ty, None, tex, None, vec![]).unwrap();
    let pixel = b.image_sample_implicit_lod(
        vec4_f32, None, sampled, uv,
        Some(ImageOperands::BIAS),
        vec![rspirv::dr::Operand::IdRef(c_bias)]).unwrap();
    b.store(out, pixel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn texture_sample_implicit_lod_with_bias() {
    let pixels: Vec<u8> = vec![
        255,   0,   0, 255,
          0, 255,   0, 255,
          0,   0, 255, 255,
        255, 255, 255, 255,
    ];
    let tex_desc = TexDesc {
        implicit_lod: 0.0,
        data: pixels.as_ptr(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: 0, mip_descs: std::ptr::null(),
    };
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let texture = TextureBinding {
        set: 0, binding: 0,
        data: pixels.clone(),
        width: 2, height: 2, stride_bytes: 8,
        format: TexFormat::Rgba8Unorm as u32,
        sampler: samp_desc,
    };
    let inputs = ShaderInputs {
        textures: vec![texture],
        uniforms,
        ..ShaderInputs::default()
    };

    let spirv = build_sample_centre_bias_shader(0.0);
    let runners: [Box<dyn ShaderRunner>; 3] = [
        Box::new(InterpreterRunner),
        Box::new(CraneliftRunner::default()),
        Box::new(BespokeRunner::default()),
    ];
    let refs: Vec<&dyn ShaderRunner> =
        runners.iter().map(|b| b.as_ref()).collect();
    let tol = atrium_spv_tests::pixels::ColorTolerance::AbsEpsilon { eps: 1e-6 };
    assert_shader_agrees(&spirv, &inputs, tol, &refs);

    use atrium_spv_tests::interpreter::Interpreter;
    let interp = Interpreter::new(&spirv).unwrap();
    let out = interp.run_fragment(&inputs).unwrap();
    let p = &out.pixels[0];
    for k in 0..3 { assert!((p[k] - 0.5).abs() < 1e-6,
        "lane {k}: expected 0.5, got {} (full {:?})", p[k], p); }
    assert!((p[3] - 1.0).abs() < 1e-6);
}

/// The bias is added to the implicit level the descriptor carries, and the sum
/// is clamped to the levels there are. (The interpreter has no mip levels.)
#[test]
fn texture_sample_bias_picks_the_mip_level() {
    let level0: Vec<u8> = [255, 0, 0, 255].repeat(4);
    let level1: Vec<u8> = vec![0, 0, 255, 255];
    let desc = |data: &[u8], side: u32, mips: &[TexDesc]| TexDesc {
        implicit_lod: 0.0,
        data: data.as_ptr(),
        width: side, height: side, stride_bytes: side * 4,
        format: TexFormat::Rgba8Unorm as u32,
        depth: 1, slice_bytes: 0,
        mip_count: mips.len() as u32,
        mip_descs: if mips.is_empty() { std::ptr::null() } else { mips.as_ptr() },
    };
    let mips = [desc(&level0, 2, &[]), desc(&level1, 1, &[])];
    let mut tex_desc = desc(&level0, 2, &mips);
    let samp_desc = SamplerDesc {
        mip_linear: 0,
        mag_filter: FilterMode::Linear as u32,
        min_filter: FilterMode::Linear as u32,
        wrap_s: WrapMode::ClampToEdge as u32,
        wrap_t: WrapMode::ClampToEdge as u32,
        compare_enable: 0, compare_op: 0,
        min_lod: 0.0, max_lod: 1000.0,
    };
    let mut uniforms = descriptor_table_buffer(1);
    unsafe {
        write_helper_pointers(&mut uniforms,
            atrium_spv_runtime::atrium_tex_sample_2d,
            atrium_spv_runtime::atrium_tex_fetch_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_array,
            atrium_spv_runtime::atrium_tex_sample_cube,
            atrium_spv_runtime::atrium_tex_gather_2d,
            atrium_spv_runtime::atrium_tex_sample_2d_array_lod,
            atrium_spv_runtime::atrium_tex_sample_cube_lod,
            atrium_spv_runtime::atrium_tex_sample_2d_dref,
            atrium_spv_runtime::atrium_deriv);
        write_descriptor_slot(&mut uniforms, 0,
            &tex_desc as *const _, &samp_desc as *const _);
    }
    let inputs = ShaderInputs { uniforms, ..ShaderInputs::default() };
    let red = [1.0, 0.0, 0.0, 1.0];
    let blue = [0.0, 0.0, 1.0, 1.0];
    for (implicit, bias, want) in [
        (0.0, 0.0, red), (0.0, 1.0, blue), (0.0, -1.0, red),
        (1.0, 0.0, blue), (1.0, -1.0, red), (-1.0, 1.0, red), (3.0, -1.0, blue),
    ] {
        // SAFETY: `inputs` holds this address; no shader is running.
        unsafe { (&raw mut tex_desc.implicit_lod).write_volatile(implicit) };
        let spirv = build_sample_centre_bias_shader(bias);
        let runners: [&dyn ShaderRunner; 2] = [&CraneliftRunner, &BespokeRunner];
        for runner in runners {
            let out = runner.run(&spirv, &inputs)
                .unwrap_or_else(|e| panic!("bias {bias}: {}: {e}", runner.name()));
            assert_eq!(out.pixels[0], want, "level {implicit} bias {bias}: {}", runner.name());
        }
    }
}
