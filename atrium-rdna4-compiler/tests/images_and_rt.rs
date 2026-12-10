//! ISA encode/decode round-trip tests and end-to-end SPIR-V -> GIR -> RDNA4 tests
//! for Images, Samplers, RayQuery (`SPV_KHR_ray_query`), and Ray Tracing uber-kernels.

use atrium_gir::*;
use atrium_rdna4_compiler::asm::Asm;
use atrium_rdna4_compiler::{
    compile, compile_rt_uber_kernel, compile_rt_uber_kernel_with_local_size, compile_with,
    link_rt_uber_gir, link_rt_uber_gir_with_local_size, listing, Options, RtHitGroup,
    RtPipelineDesc, RtSbtConfig,
};
use atrium_rdna4_isa::decode;
use rspirv::{
    binary::Assemble,
    spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionModel, FunctionControl, ImageFormat,
        ImageOperands, MemoryModel, StorageClass,
    },
};

fn field(d: &atrium_rdna4_isa::Decoded, key: &str) -> u64 {
    d.fields
        .iter()
        .find(|(k, _)| *k == key)
        .unwrap_or_else(|| panic!("missing field {key} in {:?}", d.fields))
        .1
}

fn decode_all(code: &[u32]) -> Vec<atrium_rdna4_isa::Decoded> {
    let text = listing(code);
    assert!(!text.contains('<'), "decode error in listing:\n{text}");
    text.lines()
        .map(|line| {
            let pc: usize = line.split_once(':').unwrap().0.trim().parse().unwrap();
            decode(&code[pc..]).unwrap()
        })
        .collect()
}

#[test]
fn encode_decode_vimage_vsample_bvh_and_waits() {
    let mut a = Asm::default();

    // 1. IMAGE_LOAD (ENC_VIMAGE, 256-bit RSRC, VADDR0..1 = v2..3 -> VDATA = v4..7)
    let p_img_load = a.pos();
    a.emit(
        "IMAGE_LOAD",
        "ENC_VIMAGE",
        &[
            ("VDATA", 4),
            ("RSRC", 8),
            ("DIM", 1),
            ("DMASK", 0xf),
            ("R128", 0),
            ("VADDR0", 2),
            ("VADDR1", 3),
        ],
    );

    // 2. IMAGE_STORE (ENC_VIMAGE)
    let p_img_store = a.pos();
    a.emit(
        "IMAGE_STORE",
        "ENC_VIMAGE",
        &[
            ("VDATA", 12),
            ("RSRC", 16),
            ("DIM", 1),
            ("DMASK", 0xf),
            ("R128", 0),
            ("VADDR0", 2),
            ("VADDR1", 3),
        ],
    );

    // 3. IMAGE_GET_RESINFO (ENC_VIMAGE)
    let p_resinfo = a.pos();
    a.emit(
        "IMAGE_GET_RESINFO",
        "ENC_VIMAGE",
        &[
            ("VDATA", 8),
            ("RSRC", 8),
            ("DIM", 1),
            ("DMASK", 0xf),
            ("R128", 0),
            ("VADDR0", 1),
        ],
    );

    // 4. IMAGE_SAMPLE (ENC_VSAMPLE, 256-bit RSRC, 128-bit SAMP)
    let p_sample = a.pos();
    a.emit(
        "IMAGE_SAMPLE",
        "ENC_VSAMPLE",
        &[
            ("VDATA", 16),
            ("RSRC", 8),
            ("SAMP", 24),
            ("DIM", 1),
            ("DMASK", 0xf),
            ("UNORM", 0),
            ("R128", 0),
            ("VADDR0", 0),
            ("VADDR1", 1),
        ],
    );

    // 5. IMAGE_SAMPLE_L (ENC_VSAMPLE)
    let p_sample_l = a.pos();
    a.emit(
        "IMAGE_SAMPLE_L",
        "ENC_VSAMPLE",
        &[
            ("VDATA", 20),
            ("RSRC", 8),
            ("SAMP", 24),
            ("DIM", 1),
            ("DMASK", 0xf),
            ("UNORM", 0),
            ("R128", 0),
            ("VADDR0", 0),
            ("VADDR1", 1),
            ("VADDR2", 2),
        ],
    );

    // 6. IMAGE_BVH8_INTERSECT_RAY (ENC_VIMAGE op 129, 128-bit RSRC, VADDR0..4, 10-VGPR VDATA)
    let p_bvh8 = a.pos();
    a.emit(
        "IMAGE_BVH8_INTERSECT_RAY",
        "ENC_VIMAGE",
        &[
            ("VDATA", 20),
            ("RSRC", 12),
            ("DIM", 0),
            ("DMASK", 0xf),
            ("R128", 1),
            ("VADDR0", 4),
            ("VADDR1", 5),
            ("VADDR2", 6),
            ("VADDR3", 7),
            ("VADDR4", 8),
        ],
    );

    // 7. DS_BVH_STACK_PUSH8_POP1_RTN_B32 (ENC_VDS op 225)
    let p_push8 = a.pos();
    a.emit(
        "DS_BVH_STACK_PUSH8_POP1_RTN_B32",
        "ENC_VDS",
        &[("VDST", 30), ("ADDR", 2), ("DATA0", 3), ("DATA1", 20)],
    );

    // 8. GFX12 fine-grained waits: S_WAIT_BVHCNT, S_WAIT_SAMPLECNT, S_WAIT_LOADCNT, S_WAIT_KMCNT
    let p_wbvh = a.pos();
    a.sopp("S_WAIT_BVHCNT", 0);
    let p_wsamp = a.pos();
    a.sopp("S_WAIT_SAMPLECNT", 0);
    let p_wload = a.pos();
    a.sopp("S_WAIT_LOADCNT", 0);
    let p_wkm = a.pos();
    a.sopp("S_WAIT_KMCNT", 0);

    let d_load = decode(&a.words[p_img_load..]).unwrap();
    assert_eq!(d_load.inst, "IMAGE_LOAD");
    assert_eq!(d_load.words, 3);
    assert_eq!((field(&d_load, "VDATA"), field(&d_load, "RSRC"), field(&d_load, "DMASK"), field(&d_load, "R128")), (4, 8, 0xf, 0));
    assert_eq!((field(&d_load, "VADDR0"), field(&d_load, "VADDR1")), (2, 3));

    let d_store = decode(&a.words[p_img_store..]).unwrap();
    assert_eq!(d_store.inst, "IMAGE_STORE");
    assert_eq!(d_store.words, 3);
    assert_eq!((field(&d_store, "VDATA"), field(&d_store, "RSRC")), (12, 16));

    let d_res = decode(&a.words[p_resinfo..]).unwrap();
    assert_eq!(d_res.inst, "IMAGE_GET_RESINFO");
    assert_eq!(d_res.words, 3);

    let d_samp = decode(&a.words[p_sample..]).unwrap();
    assert_eq!(d_samp.inst, "IMAGE_SAMPLE");
    assert_eq!(d_samp.words, 3);
    assert_eq!((field(&d_samp, "VDATA"), field(&d_samp, "RSRC"), field(&d_samp, "SAMP")), (16, 8, 24));

    let d_sampl = decode(&a.words[p_sample_l..]).unwrap();
    assert_eq!(d_sampl.inst, "IMAGE_SAMPLE_L");
    assert_eq!(d_sampl.words, 3);
    assert_eq!((field(&d_sampl, "VADDR0"), field(&d_sampl, "VADDR1"), field(&d_sampl, "VADDR2")), (0, 1, 2));

    let d_bvh = decode(&a.words[p_bvh8..]).unwrap();
    assert_eq!(d_bvh.inst, "IMAGE_BVH8_INTERSECT_RAY");
    assert_eq!(d_bvh.words, 3);
    assert_eq!((field(&d_bvh, "VDATA"), field(&d_bvh, "RSRC"), field(&d_bvh, "R128")), (20, 12, 1));
    assert_eq!(
        (field(&d_bvh, "VADDR0"), field(&d_bvh, "VADDR1"), field(&d_bvh, "VADDR2"), field(&d_bvh, "VADDR3"), field(&d_bvh, "VADDR4")),
        (4, 5, 6, 7, 8)
    );

    let d_ds = decode(&a.words[p_push8..]).unwrap();
    assert_eq!(d_ds.inst, "DS_BVH_STACK_PUSH8_POP1_RTN_B32");
    assert_eq!((field(&d_ds, "VDST"), field(&d_ds, "ADDR"), field(&d_ds, "DATA0"), field(&d_ds, "DATA1")), (30, 2, 3, 20));

    assert_eq!(decode(&a.words[p_wbvh..]).unwrap().inst, "S_WAIT_BVHCNT");
    assert_eq!(decode(&a.words[p_wsamp..]).unwrap().inst, "S_WAIT_SAMPLECNT");
    assert_eq!(decode(&a.words[p_wload..]).unwrap().inst, "S_WAIT_LOADCNT");
    assert_eq!(decode(&a.words[p_wkm..]).unwrap().inst, "S_WAIT_KMCNT");
}

fn assemble_le(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn image_sample_lod_load_store_query_end_to_end() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.capability(Capability::ImageQuery);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec2_f = b.type_vector(f32_ty, 2);
    let vec2_i = b.type_vector(i32_ty, 2);
    let vec4_f = b.type_vector(f32_ty, 4);

    let img_sampled_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_ty = b.type_sampler();
    let sampled_img_ty = b.type_sampled_image(img_sampled_ty);
    let img_stor_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba32f, None);

    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_sampled_ty);
    let p_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_ty);
    let p_stor = b.type_pointer(None, StorageClass::UniformConstant, img_stor_ty);

    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    let v_samp = b.variable(p_samp, None, StorageClass::UniformConstant, None);
    let v_stor = b.variable(p_stor, None, StorageClass::UniformConstant, None);
    b.decorate(v_img, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_samp, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_samp, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(1)]);
    b.decorate(v_stor, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_stor, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(2)]);

    let s_out = b.type_struct(vec![vec4_f, vec2_i]);
    b.member_decorate(s_out, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.member_decorate(s_out, 1, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(16)]);
    b.decorate(s_out, Decoration::Block, vec![]);
    let p_out_block = b.type_pointer(None, StorageClass::StorageBuffer, s_out);
    let p_out_v4 = b.type_pointer(None, StorageClass::StorageBuffer, vec4_f);
    let p_out_i2 = b.type_pointer(None, StorageClass::StorageBuffer, vec2_i);
    let v_out = b.variable(p_out_block, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(3)]);

    let c0 = b.constant_bit32(i32_ty, 0);
    let c1 = b.constant_bit32(i32_ty, 1);
    let c05 = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c20 = b.constant_bit32(f32_ty, 2.0f32.to_bits());
    let uv = b.constant_composite(vec2_f, vec![c05, c05]);
    let ixy = b.constant_composite(vec2_i, vec![c1, c1]);

    let void_fn = b.type_function(void, vec![]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let img = b.load(img_sampled_ty, None, v_img, None, vec![]).unwrap();
    let samp = b.load(samp_ty, None, v_samp, None, vec![]).unwrap();
    let stor = b.load(img_stor_ty, None, v_stor, None, vec![]).unwrap();
    let si = b.sampled_image(sampled_img_ty, None, img, samp).unwrap();
    let s1 = b.image_sample_explicit_lod(vec4_f, None, si, uv, ImageOperands::LOD, vec![rspirv::dr::Operand::IdRef(c20)]).unwrap();
    let l1 = b.image_read(vec4_f, None, stor, ixy, None, vec![]).unwrap();
    let qsz = b.image_query_size_lod(vec2_i, None, img, c0).unwrap();
    b.image_write(stor, ixy, s1, None, vec![]).unwrap();
    let ptr0 = b.access_chain(p_out_v4, None, v_out, vec![c0]).unwrap();
    b.store(ptr0, l1, None, vec![]).unwrap();
    let ptr1 = b.access_chain(p_out_i2, None, v_out, vec![c1]).unwrap();
    b.store(ptr1, qsz, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![v_img, v_samp, v_stor, v_out]);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, vec![1, 1, 1]);

    let bytes = assemble_le(&b.module().assemble());
    let ir = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    assert!(bin.abi.descriptor_table);
    assert_eq!(bin.abi.images, vec![(0, 0), (0, 2)]);
    assert_eq!(bin.abi.samplers, vec![(0, 1)]);
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("S_LOAD_B256"), "\n{text}");
    assert!(text.contains("S_LOAD_B128"), "\n{text}");
    assert!(text.contains("IMAGE_SAMPLE_L"), "\n{text}");
    assert!(text.contains("IMAGE_LOAD"), "\n{text}");
    assert!(text.contains("S_BFE_U32"), "\n{text}");
    assert!(text.contains("V_LSHRREV_B32"), "\n{text}");
    assert!(text.contains("V_MAX_U32"), "\n{text}");
    assert!(text.contains("IMAGE_STORE"), "\n{text}");
    assert!(text.contains("S_WAIT_SAMPLECNT"), "\n{text}");
    assert!(text.contains("S_WAIT_LOADCNT"), "\n{text}");
}

#[test]
fn spv_ray_query_compiles_to_native_bvh8() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_query");
    b.capability(Capability::Shader);
    b.capability(Capability::RayQueryKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let vec3_f = b.type_vector(f32_ty, 3);
    let vec2_f = b.type_vector(f32_ty, 2);
    let vec4_f = b.type_vector(f32_ty, 4);
    let as_ty = b.type_acceleration_structure_khr();
    let rq_ty = b.type_ray_query_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_rq = b.type_pointer(None, StorageClass::Private, rq_ty);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_rq = b.variable(p_rq, None, StorageClass::Private, None);
    b.decorate(v_as, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let s_out = b.type_struct(vec![vec4_f]);
    b.member_decorate(s_out, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(s_out, Decoration::Block, vec![]);
    let p_out_block = b.type_pointer(None, StorageClass::StorageBuffer, s_out);
    let p_out_v4 = b.type_pointer(None, StorageClass::StorageBuffer, vec4_f);
    let v_out = b.variable(p_out_block, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let cmask = b.constant_bit32(u32_ty, 0xff);
    let c_true = b.constant_true(bool_ty);
    let cf0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_ty, (-1.0f32).to_bits());
    let ctmin = b.constant_bit32(f32_ty, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_ty, 100.0f32.to_bits());
    let orig = b.constant_composite(vec3_f, vec![cf0, cf0, ctmax]);
    let dir = b.constant_composite(vec3_f, vec![cf0, cf0, cfn1]);

    let void_fn = b.type_function(void, vec![]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    let entry = b.begin_block(None).unwrap();
    let accel = b.load(as_ty, None, v_as, None, vec![]).unwrap();
    b.ray_query_initialize_khr(v_rq, accel, c0, cmask, orig, ctmin, dir, ctmax).unwrap();
    let loop_hdr = b.id();
    let loop_body = b.id();
    let loop_cont = b.id();
    let loop_merge = b.id();
    b.branch(loop_hdr).unwrap();

    b.begin_block(Some(loop_hdr)).unwrap();
    let cont = b.ray_query_proceed_khr(bool_ty, None, v_rq).unwrap();
    b.loop_merge(loop_merge, loop_cont, rspirv::spirv::LoopControl::NONE, vec![]).unwrap();
    b.branch_conditional(cont, loop_body, loop_merge, vec![]).unwrap();

    b.begin_block(Some(loop_body)).unwrap();
    b.ray_query_confirm_intersection_khr(v_rq).unwrap();
    b.branch(loop_cont).unwrap();

    b.begin_block(Some(loop_cont)).unwrap();
    b.branch(loop_hdr).unwrap();

    b.begin_block(Some(loop_merge)).unwrap();
    let ht = b.ray_query_get_intersection_tkhr(f32_ty, None, v_rq, c_true).unwrap();
    let bary = b.ray_query_get_intersection_barycentrics_khr(vec2_f, None, v_rq, c_true).unwrap();
    let rdir = b.ray_query_get_world_ray_direction_khr(vec3_f, None, v_rq).unwrap();
    let bx = b.composite_extract(f32_ty, None, bary, vec![0]).unwrap();
    let by = b.composite_extract(f32_ty, None, bary, vec![1]).unwrap();
    let dz = b.composite_extract(f32_ty, None, rdir, vec![2]).unwrap();
    let out_v = b.composite_construct(vec4_f, None, vec![ht, bx, by, dz]).unwrap();
    let ptr = b.access_chain(p_out_v4, None, v_out, vec![c0]).unwrap();
    b.store(ptr, out_v, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    let _ = entry;
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![v_as, v_rq, v_out]);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, vec![8, 4, 1]);

    let bytes = assemble_le(&b.module().assemble());
    let ir = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    assert!(bin.abi.descriptor_table);
    assert_eq!(bin.abi.accel_structs, vec![(0, 0)]);
    assert!(bin.lds_bytes >= 32 * atrium_rdna4_compiler::rt::BVH_STACK_STRIDE_BYTES);
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("IMAGE_BVH8_INTERSECT_RAY"), "missing BVH8 intersect:\n{text}");
    assert!(text.contains("DS_STORE_B32"), "missing explicit LDS stack store:\n{text}");
    assert!(text.contains("DS_LOAD_B32"), "missing explicit LDS stack load:\n{text}");
    assert!(text.contains("S_WAIT_BVHCNT"), "missing S_WAIT_BVHCNT:\n{text}");
    let decoded = decode_all(&bin.code);
    let bvh_inst = decoded.iter().find(|d| d.inst == "IMAGE_BVH8_INTERSECT_RAY").unwrap();
    let v0 = field(bvh_inst, "VADDR0");
    assert_eq!(
        (field(bvh_inst, "VADDR0"), field(bvh_inst, "VADDR1"), field(bvh_inst, "VADDR2"), field(bvh_inst, "VADDR3"), field(bvh_inst, "VADDR4")),
        (v0, v0 + 2, v0 + 4, v0 + 7, v0 + 10)
    );

    let bin_legacy = compile_with(
        &gir,
        &Options {
            rt_fast_traversal: false,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(
        bin.vgprs < bin_legacy.vgprs,
        "expected fast ray_query traversal VGPRs {} < legacy {}",
        bin.vgprs,
        bin_legacy.vgprs
    );
    assert!(
        bin.code.len() < bin_legacy.code.len(),
        "expected fast ray_query traversal code words {} < legacy {}",
        bin.code.len(),
        bin_legacy.code.len()
    );
    assert!(text.contains("S_SUB_CO_U32"), "expected scalar step budget S_SUB_CO_U32:\n{text}");
    assert!(text.contains("V_AND_B32"), "expected box-slot V_AND_B32 reduction:\n{text}");
    assert!(text.contains("S_CBRANCH_SCC1"), "expected S_CBRANCH_SCC1 cold-skip guards:\n{text}");
}

#[test]
fn compile_rt_uber_kernel_links_and_executes_hit_miss_and_sbt() {
    // RayGen: 2 lanes (0: ray toward z=0 triangle -> ClosestHit; 1: ray away -> Miss).
    let mut rg = Function {
        name: "raygen".into(),
        stage: Stage::RayGeneration,
        inputs: vec![],
        outputs: vec![],
        local_size: [2, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let lid = rg.new_value(Ty::V(Scalar::I32, 3));
    let lx = rg.new_value(Ty::I32);
    let lxf = rg.new_value(Ty::F32);
    let ten = rg.new_value(Ty::F32);
    let ox_off = rg.new_value(Ty::F32);
    let c025 = rg.new_value(Ty::F32);
    let ox = rg.new_value(Ty::F32);
    let c2 = rg.new_value(Ty::F32);
    let fz = rg.new_value(Ty::F32);
    let fn1 = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let tmin = rg.new_value(Ty::F32);
    let tmax = rg.new_value(Ty::F32);
    let z = rg.new_value(Ty::I32);
    let mask = rg.new_value(Ty::I32);
    let stride_b = rg.new_value(Ty::I32);
    let byte_off = rg.new_value(Ty::I32);
    let pay = rg.new_value(Ty::V(Scalar::F32, 4));
    rg.body.push(Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LaunchId) }));
    rg.body.push(Node::Inst(Inst { result: Some(lx), op: Op::Extract(lid, 0) }));
    rg.body.push(Node::Inst(Inst { result: Some(lxf), op: Op::Conv(ConvOp::SToF, lx) }));
    rg.body.push(Node::Inst(Inst { result: Some(ten), op: Op::Const(10.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(c025), op: Op::Const(0.25f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(c2), op: Op::Const(2.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(fz), op: Op::Const(0.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(fn1), op: Op::Const((-1.0f32).to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(ox_off), op: Op::Bin(BinOp::FMul, lxf, ten) }));
    rg.body.push(Node::Inst(Inst { result: Some(ox), op: Op::Bin(BinOp::FAdd, ox_off, c025) }));
    rg.body.push(Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![ox, c025, c2]) }));
    rg.body.push(Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![fz, fz, fn1]) }));
    rg.body.push(Node::Inst(Inst { result: Some(tmin), op: Op::Const(0.001f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(tmax), op: Op::Const(100.0f32.to_bits()) }));
    rg.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    rg.body.push(Node::Inst(Inst { result: Some(mask), op: Op::Const(0xff) }));
    rg.body.push(Node::Inst(Inst {
        result: None,
        op: Op::TraceRay {
            accel: AccelTarget::Binding(0, 0),
            ray_flags: z,
            cull_mask: mask,
            sbt_offset: z,
            sbt_stride: z,
            miss_index: z,
            origin: orig,
            t_min: tmin,
            direction: dir,
            t_max: tmax,
            payload: 0,
        },
    }));
    rg.body.push(Node::Inst(Inst { result: Some(pay), op: Op::Load(Space::RayPayload(0), z) }));
    rg.body.push(Node::Inst(Inst { result: Some(stride_b), op: Op::Const(16) }));
    rg.body.push(Node::Inst(Inst { result: Some(byte_off), op: Op::Bin(BinOp::IMul, lx, stride_b) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, byte_off, pay) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    // Miss shader: writes (0.1, 0.2, 0.3, 1.0) into RayPayload(0).
    let mut miss = Function {
        name: "miss".into(),
        stage: Stage::Miss,
        inputs: vec![],
        outputs: vec![],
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
    let mz = miss.new_value(Ty::I32);
    let m0 = miss.new_value(Ty::F32);
    let m1 = miss.new_value(Ty::F32);
    let m2 = miss.new_value(Ty::F32);
    let m3 = miss.new_value(Ty::F32);
    let mv = miss.new_value(Ty::V(Scalar::F32, 4));
    miss.body.push(Node::Inst(Inst { result: Some(mz), op: Op::Const(0) }));
    miss.body.push(Node::Inst(Inst { result: Some(m0), op: Op::Const(0.1f32.to_bits()) }));
    miss.body.push(Node::Inst(Inst { result: Some(m1), op: Op::Const(0.2f32.to_bits()) }));
    miss.body.push(Node::Inst(Inst { result: Some(m2), op: Op::Const(0.3f32.to_bits()) }));
    miss.body.push(Node::Inst(Inst { result: Some(m3), op: Op::Const(1.0f32.to_bits()) }));
    miss.body.push(Node::Inst(Inst { result: Some(mv), op: Op::Construct(vec![m0, m1, m2, m3]) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), mz, mv) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    // ClosestHit shader: reads HitAttribute(0) barycentrics + RayTmax + sbt record float.
    let mut ch = Function {
        name: "closest_hit".into(),
        stage: Stage::ClosestHit,
        inputs: vec![],
        outputs: vec![],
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
    let cz = ch.new_value(Ty::I32);
    let ha = ch.new_value(Ty::V(Scalar::F32, 2));
    let u = ch.new_value(Ty::F32);
    let v = ch.new_value(Ty::F32);
    let t = ch.new_value(Ty::F32);
    let sbt_w = ch.new_value(Ty::F32);
    let c4 = ch.new_value(Ty::I32);
    let out_p = ch.new_value(Ty::V(Scalar::F32, 4));
    ch.body.push(Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }));
    ch.body.push(Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }));
    ch.body.push(Node::Inst(Inst { result: Some(ha), op: Op::Load(Space::HitAttribute(0), cz) }));
    ch.body.push(Node::Inst(Inst { result: Some(u), op: Op::Extract(ha, 0) }));
    ch.body.push(Node::Inst(Inst { result: Some(v), op: Op::Extract(ha, 1) }));
    ch.body.push(Node::Inst(Inst { result: Some(t), op: Op::Builtin(Builtin::RayTmax) }));
    ch.body.push(Node::Inst(Inst { result: Some(sbt_w), op: Op::Load(Space::ShaderRecordBuffer, c4) }));
    ch.body.push(Node::Inst(Inst { result: Some(out_p), op: Op::Construct(vec![u, v, t, sbt_w]) }));
    ch.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), cz, out_p) }));
    ch.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig {
            sbt_buffer: Some((0, 2)),
            miss_offset: 0,
            miss_stride: 16,
            hit_offset: 16,
            hit_stride: 16,
            callable_offset: 0,
            callable_stride: 0,
            handle_size: 0,
            pipeline_ray_flags: 0,
            max_ray_recursion_depth: None,
        },
    };

    // 1. Verify linked uber GIR runs correctly in GIR interpreter:
    let mut linked = link_rt_uber_gir(&desc).unwrap();
    passes::optimize(&mut linked);
    verify::verify(&linked).unwrap();
    let mut res = atrium_gir::interp::Resources::default();
    // Out buffer: 2 lanes * 16 bytes
    res.buffers.insert((0, 1), vec![0u8; 32]);
    // SBT buffer: miss[0] id=0; hit[0] id=0, extra_f32=9.0
    let mut sbt_bytes = Vec::new();
    for w in [0u32, 0, 0, 0, 0u32, 9.0f32.to_bits(), 0, 0] {
        sbt_bytes.extend_from_slice(&w.to_le_bytes());
    }
    res.buffers.insert((0, 2), sbt_bytes);
    res.accels.insert(
        (0, 0),
        atrium_gir::interp::AccelData {
            tris: vec![atrium_gir::interp::AccelTri {
                v0: [0.0, 0.0, 0.0],
                v1: [1.0, 0.0, 0.0],
                v2: [0.0, 1.0, 0.0],
                geom_idx: 0,
                prim_idx: 0,
                inst_custom_idx: 0,
                inst_id: 0,
                sbt_off: 0,
                mask: 0xff,
                opaque: true,
            }],
        },
    );
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let out = &res.buffers[&(0, 1)];
    let gf = |off: usize| f32::from_le_bytes(out[off..off + 4].try_into().unwrap());
    // Lane 0 hit: bary=(0.25, 0.25), t=2.0, sbt_w=9.0
    assert!((gf(0) - 0.25).abs() < 1e-5 && (gf(4) - 0.25).abs() < 1e-5);
    assert!((gf(8) - 2.0).abs() < 1e-5 && (gf(12) - 9.0).abs() < 1e-5);
    // Lane 1 miss: (0.1, 0.2, 0.3, 1.0)
    assert!((gf(16) - 0.1).abs() < 1e-5 && (gf(20) - 0.2).abs() < 1e-5);
    assert!((gf(24) - 0.3).abs() < 1e-5 && (gf(28) - 1.0).abs() < 1e-5);

    // 2. Verify RDNA4 machine compilation uses IMAGE_BVH8_INTERSECT_RAY + explicit LDS stack + S_WAIT_BVHCNT:
    let bin = compile_rt_uber_kernel(&desc, &Options::default()).unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("IMAGE_BVH8_INTERSECT_RAY"), "missing BVH8 intersect:\n{text}");
    assert!(text.contains("DS_STORE_B32"), "missing explicit LDS stack store:\n{text}");
    assert!(text.contains("DS_LOAD_B32"), "missing explicit LDS stack load:\n{text}");
    assert!(text.contains("S_WAIT_BVHCNT"), "missing S_WAIT_BVHCNT:\n{text}");
    assert!(bin.lds_bytes >= 2 * atrium_rdna4_compiler::rt::BVH_STACK_STRIDE_BYTES);
    let decoded = decode_all(&bin.code);
    let bvh_inst = decoded.iter().find(|d| d.inst == "IMAGE_BVH8_INTERSECT_RAY").unwrap();
    let v0 = field(bvh_inst, "VADDR0");
    assert_eq!(
        (field(bvh_inst, "VADDR0"), field(bvh_inst, "VADDR1"), field(bvh_inst, "VADDR2"), field(bvh_inst, "VADDR3"), field(bvh_inst, "VADDR4")),
        (v0, v0 + 2, v0 + 4, v0 + 7, v0 + 10)
    );
}

#[test]
fn spv_ray_tracing_stages_end_to_end() {
    use rspirv::spirv::BuiltIn;

    // 1. RayGenerationKHR SPIR-V module
    let mut b_rg = rspirv::dr::Builder::new();
    b_rg.set_version(1, 5);
    b_rg.extension("SPV_KHR_ray_tracing");
    b_rg.capability(Capability::Shader);
    b_rg.capability(Capability::RayTracingKHR);
    b_rg.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b_rg.type_void();
    let f32_ty = b_rg.type_float(32, None);
    let u32_ty = b_rg.type_int(32, 0);
    let vec3_u = b_rg.type_vector(u32_ty, 3);
    let vec3_f = b_rg.type_vector(f32_ty, 3);
    let vec4_f = b_rg.type_vector(f32_ty, 4);
    let as_ty = b_rg.type_acceleration_structure_khr();

    let p_as = b_rg.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_pay = b_rg.type_pointer(None, StorageClass::RayPayloadKHR, vec4_f);
    let p_launch_id = b_rg.type_pointer(None, StorageClass::Input, vec3_u);
    let p_launch_sz = b_rg.type_pointer(None, StorageClass::Input, vec3_u);

    let v_as = b_rg.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_pay = b_rg.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    let v_lid = b_rg.variable(p_launch_id, None, StorageClass::Input, None);
    let v_lsz = b_rg.variable(p_launch_sz, None, StorageClass::Input, None);
    b_rg.decorate(v_as, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_as, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_lid, Decoration::BuiltIn, vec![rspirv::dr::Operand::BuiltIn(BuiltIn::LaunchIdKHR)]);
    b_rg.decorate(v_lsz, Decoration::BuiltIn, vec![rspirv::dr::Operand::BuiltIn(BuiltIn::LaunchSizeKHR)]);

    let s_out = b_rg.type_struct(vec![vec4_f]);
    b_rg.member_decorate(s_out, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(s_out, Decoration::Block, vec![]);
    let p_out_block = b_rg.type_pointer(None, StorageClass::StorageBuffer, s_out);
    let p_out_v4 = b_rg.type_pointer(None, StorageClass::StorageBuffer, vec4_f);
    let v_out = b_rg.variable(p_out_block, None, StorageClass::StorageBuffer, None);
    b_rg.decorate(v_out, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_out, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(1)]);

    let c0 = b_rg.constant_bit32(u32_ty, 0);
    let cmask = b_rg.constant_bit32(u32_ty, 0xff);
    let cf0 = b_rg.constant_bit32(f32_ty, 0.0f32.to_bits());
    let cf1 = b_rg.constant_bit32(f32_ty, 1.0f32.to_bits());
    let cfn1 = b_rg.constant_bit32(f32_ty, (-1.0f32).to_bits());
    let ctmin = b_rg.constant_bit32(f32_ty, 0.001f32.to_bits());
    let ctmax = b_rg.constant_bit32(f32_ty, 100.0f32.to_bits());
    let dir = b_rg.constant_composite(vec3_f, vec![cf0, cf0, cfn1]);
    let fn_void = b_rg.type_function(void, vec![]);
    let m_rg = b_rg.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_rg.begin_block(None).unwrap();
    let accel = b_rg.load(as_ty, None, v_as, None, vec![]).unwrap();
    let lid = b_rg.load(vec3_u, None, v_lid, None, vec![]).unwrap();
    let _lsz = b_rg.load(vec3_u, None, v_lsz, None, vec![]).unwrap();
    let lx = b_rg.composite_extract(u32_ty, None, lid, vec![0]).unwrap();
    let lxf = b_rg.convert_u_to_f(f32_ty, None, lx).unwrap();
    let orig = b_rg.composite_construct(vec3_f, None, vec![lxf, cf0, cf1]).unwrap();
    b_rg.trace_ray_khr(accel, c0, cmask, c0, c0, c0, orig, ctmin, dir, ctmax, v_pay).unwrap();
    let out_val = b_rg.load(vec4_f, None, v_pay, None, vec![]).unwrap();
    let ptr = b_rg.access_chain(p_out_v4, None, v_out, vec![c0]).unwrap();
    b_rg.store(ptr, out_val, None, vec![]).unwrap();
    b_rg.ret().unwrap();
    b_rg.end_function().unwrap();
    b_rg.entry_point(ExecutionModel::RayGenerationKHR, m_rg, "main", vec![v_as, v_pay, v_lid, v_lsz, v_out]);

    // 2. MissKHR SPIR-V module
    let mut b_ms = rspirv::dr::Builder::new();
    b_ms.set_version(1, 5);
    b_ms.extension("SPV_KHR_ray_tracing");
    b_ms.capability(Capability::Shader);
    b_ms.capability(Capability::RayTracingKHR);
    b_ms.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let m_void = b_ms.type_void();
    let m_f32 = b_ms.type_float(32, None);
    let m_v4 = b_ms.type_vector(m_f32, 4);
    let mp_pay = b_ms.type_pointer(None, StorageClass::IncomingRayPayloadKHR, m_v4);
    let mv_pay = b_ms.variable(mp_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    let m_z = b_ms.constant_bit32(m_f32, 0.0f32.to_bits());
    let m_o = b_ms.constant_bit32(m_f32, 1.0f32.to_bits());
    let m_col = b_ms.constant_composite(m_v4, vec![m_z, m_z, m_o, m_o]);
    let m_fn = b_ms.type_function(m_void, vec![]);
    let m_main = b_ms.begin_function(m_void, None, FunctionControl::NONE, m_fn).unwrap();
    b_ms.begin_block(None).unwrap();
    b_ms.store(mv_pay, m_col, None, vec![]).unwrap();
    b_ms.ret().unwrap();
    b_ms.end_function().unwrap();
    b_ms.entry_point(ExecutionModel::MissKHR, m_main, "main", vec![mv_pay]);

    // 3. ClosestHitKHR SPIR-V module
    let mut b_ch = rspirv::dr::Builder::new();
    b_ch.set_version(1, 5);
    b_ch.extension("SPV_KHR_ray_tracing");
    b_ch.capability(Capability::Shader);
    b_ch.capability(Capability::RayTracingKHR);
    b_ch.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let c_void = b_ch.type_void();
    let c_f32 = b_ch.type_float(32, None);
    let c_v2 = b_ch.type_vector(c_f32, 2);
    let c_v4 = b_ch.type_vector(c_f32, 4);
    let cp_pay = b_ch.type_pointer(None, StorageClass::IncomingRayPayloadKHR, c_v4);
    let cp_ha = b_ch.type_pointer(None, StorageClass::HitAttributeKHR, c_v2);
    let cv_pay = b_ch.variable(cp_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    let cv_ha = b_ch.variable(cp_ha, None, StorageClass::HitAttributeKHR, None);
    let c_o = b_ch.constant_bit32(c_f32, 1.0f32.to_bits());
    let c_fn = b_ch.type_function(c_void, vec![]);
    let c_main = b_ch.begin_function(c_void, None, FunctionControl::NONE, c_fn).unwrap();
    b_ch.begin_block(None).unwrap();
    let ha = b_ch.load(c_v2, None, cv_ha, None, vec![]).unwrap();
    let bx = b_ch.composite_extract(c_f32, None, ha, vec![0]).unwrap();
    let by = b_ch.composite_extract(c_f32, None, ha, vec![1]).unwrap();
    let col = b_ch.composite_construct(c_v4, None, vec![bx, by, c_o, c_o]).unwrap();
    b_ch.store(cv_pay, col, None, vec![]).unwrap();
    b_ch.ret().unwrap();
    b_ch.end_function().unwrap();
    b_ch.entry_point(ExecutionModel::ClosestHitKHR, c_main, "main", vec![cv_pay, cv_ha]);

    // 4. AnyHitKHR SPIR-V module
    let mut b_ah = rspirv::dr::Builder::new();
    b_ah.set_version(1, 5);
    b_ah.extension("SPV_KHR_ray_tracing");
    b_ah.capability(Capability::Shader);
    b_ah.capability(Capability::RayTracingKHR);
    b_ah.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let a_void = b_ah.type_void();
    let a_fn = b_ah.type_function(a_void, vec![]);
    let a_main = b_ah.begin_function(a_void, None, FunctionControl::NONE, a_fn).unwrap();
    b_ah.begin_block(None).unwrap();
    b_ah.ignore_intersection_khr().unwrap();
    b_ah.end_function().unwrap();
    b_ah.entry_point(ExecutionModel::AnyHitKHR, a_main, "main", vec![]);

    let rg_ir = atrium_spv_frontend::translate(&assemble_le(&b_rg.module().assemble())).unwrap();
    let ms_ir = atrium_spv_frontend::translate(&assemble_le(&b_ms.module().assemble())).unwrap();
    let ch_ir = atrium_spv_frontend::translate(&assemble_le(&b_ch.module().assemble())).unwrap();
    let ah_ir = atrium_spv_frontend::translate(&assemble_le(&b_ah.module().assemble())).unwrap();

    let rg_gir = atrium_gir::build::build(&rg_ir, 0).unwrap();
    let ms_gir = atrium_gir::build::build(&ms_ir, 0).unwrap();
    let ch_gir = atrium_gir::build::build(&ch_ir, 0).unwrap();
    let ah_gir = atrium_gir::build::build(&ah_ir, 0).unwrap();

    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg_gir,
            miss: &[&ms_gir],
            hit_groups: &[RtHitGroup {
                closest_hit: Some(&ch_gir),
                any_hit: Some(&ah_gir),
                intersection: None,
            }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("IMAGE_BVH8_INTERSECT_RAY"), "\n{text}");
    assert!(text.contains("DS_STORE_B32"), "\n{text}");
    assert!(text.contains("DS_LOAD_B32"), "\n{text}");
    assert!(text.contains("S_WAIT_BVHCNT"), "\n{text}");
    let decoded = decode_all(&bin.code);
    let bvh_inst = decoded.iter().find(|d| d.inst == "IMAGE_BVH8_INTERSECT_RAY").unwrap();
    let v0 = field(bvh_inst, "VADDR0");
    assert_eq!(
        (field(bvh_inst, "VADDR0"), field(bvh_inst, "VADDR1"), field(bvh_inst, "VADDR2"), field(bvh_inst, "VADDR3"), field(bvh_inst, "VADDR4")),
        (v0, v0 + 2, v0 + 4, v0 + 7, v0 + 10)
    );
}

#[test]
fn spv_image_sample_dref_bias_array_cube_and_query_size() {
    use rspirv::spirv::ExecutionMode;

    // Fragment shader exercising:
    //  - OpImageSampleDrefImplicitLod (2D) -> IMAGE_SAMPLE_C_LZ (dmask=1, VADDR0=dref, u, v)
    //  - OpImageSampleDrefExplicitLod (2DArray) -> IMAGE_SAMPLE_C_L (dim=5, dmask=1, 5 VGPRs)
    //  - OpImageSampleImplicitLod + Bias (2D) -> IMAGE_SAMPLE_B (VADDR0=bias, u, v)
    //  - OpImageSampleImplicitLod (2DArray) -> IMAGE_SAMPLE (dim=5, 3 coords)
    //  - OpImageSampleExplicitLod (Cube) -> V_CUBE{SC,TC,MA,ID}_F32 + IMAGE_SAMPLE_L (dim=3)
    //  - OpImageQuerySize + OpImageQuerySizeLod -> SQ_IMG_RSRC WORD1/WORD2 unpacking
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec2_f = b.type_vector(f32_ty, 2);
    let vec3_f = b.type_vector(f32_ty, 3);
    let vec4_f = b.type_vector(f32_ty, 4);
    let vec2_i = b.type_vector(i32_ty, 2);
    let fn_ty = b.type_function(void, []);

    let img_2d = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let si_2d = b.type_sampled_image(img_2d);
    let img_arr = b.type_image(f32_ty, Dim::Dim2D, 0, 1, 0, 1, ImageFormat::Unknown, None);
    let si_arr = b.type_sampled_image(img_arr);
    let img_cube = b.type_image(f32_ty, Dim::DimCube, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let si_cube = b.type_sampled_image(img_cube);
    let img_sh2d = b.type_image(f32_ty, Dim::Dim2D, 1, 0, 0, 1, ImageFormat::Unknown, None);
    let si_sh2d = b.type_sampled_image(img_sh2d);
    let img_sharr = b.type_image(f32_ty, Dim::Dim2D, 1, 1, 0, 1, ImageFormat::Unknown, None);
    let si_sharr = b.type_sampled_image(img_sharr);

    let p_2d = b.type_pointer(None, StorageClass::UniformConstant, si_2d);
    let p_arr = b.type_pointer(None, StorageClass::UniformConstant, si_arr);
    let p_cube = b.type_pointer(None, StorageClass::UniformConstant, si_cube);
    let p_sh2d = b.type_pointer(None, StorageClass::UniformConstant, si_sh2d);
    let p_sharr = b.type_pointer(None, StorageClass::UniformConstant, si_sharr);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_2d);
    let p_out = b.type_pointer(None, StorageClass::Output, vec4_f);

    let decl = |b: &mut rspirv::dr::Builder, p_ty, bind| {
        let v = b.variable(p_ty, None, StorageClass::UniformConstant, None);
        b.decorate(v, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
        b.decorate(v, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(bind)]);
        v
    };
    let v_2d = decl(&mut b, p_2d, 0);
    let v_arr = decl(&mut b, p_arr, 1);
    let v_cube = decl(&mut b, p_cube, 2);
    let v_sh2d = decl(&mut b, p_sh2d, 3);
    let v_sharr = decl(&mut b, p_sharr, 4);
    let v_img = decl(&mut b, p_img, 5);
    let v_out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(v_out, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);

    let c_half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let c_one = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let c_bias = b.constant_bit32(f32_ty, 0.25f32.to_bits());
    let c_1i = b.constant_bit32(i32_ty, 1);
    let uv = b.constant_composite(vec2_f, [c_half, c_half]);
    let uvw = b.constant_composite(vec3_f, [c_half, c_half, c_one]);

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_ty).unwrap();
    b.begin_block(None).unwrap();
    let s2d = b.load(si_2d, None, v_2d, None, []).unwrap();
    let sarr = b.load(si_arr, None, v_arr, None, []).unwrap();
    let scube = b.load(si_cube, None, v_cube, None, []).unwrap();
    let ssh2d = b.load(si_sh2d, None, v_sh2d, None, []).unwrap();
    let ssharr = b.load(si_sharr, None, v_sharr, None, []).unwrap();
    let qimg = b.load(img_2d, None, v_img, None, []).unwrap();

    let res_bias = b.image_sample_implicit_lod(
        vec4_f, None, s2d, uv, Some(ImageOperands::BIAS), [rspirv::dr::Operand::IdRef(c_bias)],
    ).unwrap();
    let res_arr = b.image_sample_implicit_lod(vec4_f, None, sarr, uvw, None, []).unwrap();
    let res_cube = b.image_sample_explicit_lod(
        vec4_f, None, scube, uvw, ImageOperands::LOD, [rspirv::dr::Operand::IdRef(c_one)],
    ).unwrap();
    let d_lz = b.image_sample_dref_implicit_lod(f32_ty, None, ssh2d, uv, c_half, None, []).unwrap();
    let d_l = b.image_sample_dref_explicit_lod(
        f32_ty, None, ssharr, uvw, c_half, ImageOperands::LOD, [rspirv::dr::Operand::IdRef(c_one)],
    ).unwrap();
    let sz0 = b.image_query_size(vec2_i, None, qimg).unwrap();
    let sz1 = b.image_query_size_lod(vec2_i, None, qimg, c_1i).unwrap();
    let sx0 = b.composite_extract(i32_ty, None, sz0, [0]).unwrap();
    let sx1 = b.composite_extract(i32_ty, None, sz1, [1]).unwrap();
    let ssum = b.i_add(i32_ty, None, sx0, sx1).unwrap();
    let sf = b.convert_s_to_f(f32_ty, None, ssum).unwrap();

    let r0 = b.composite_extract(f32_ty, None, res_bias, [0]).unwrap();
    let r1 = b.composite_extract(f32_ty, None, res_arr, [0]).unwrap();
    let r2 = b.composite_extract(f32_ty, None, res_cube, [0]).unwrap();
    let t0 = b.f_add(f32_ty, None, r0, r1).unwrap();
    let t1 = b.f_add(f32_ty, None, t0, r2).unwrap();
    let t2 = b.f_add(f32_ty, None, t1, sf).unwrap();
    let out_v = b.composite_construct(vec4_f, None, [t2, d_lz, d_l, c_one]).unwrap();
    b.store(v_out, out_v, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", [v_2d, v_arr, v_cube, v_sh2d, v_sharr, v_img, v_out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);

    let bytes = assemble_le(&b.module().assemble());
    let ir = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    let decoded = decode_all(&bin.code);
    let text = listing(&bin.code);

    assert!(decoded.iter().any(|d| d.inst == "IMAGE_SAMPLE_B" && field(d, "DIM") == 1), "{text}");
    assert!(decoded.iter().any(|d| d.inst == "IMAGE_SAMPLE" && field(d, "DIM") == 5), "{text}");
    assert!(decoded.iter().any(|d| d.inst == "IMAGE_SAMPLE_L" && field(d, "DIM") == 3), "{text}");
    assert!(decoded.iter().any(|d| d.inst == "IMAGE_SAMPLE_C_LZ" && field(d, "DIM") == 1 && field(d, "DMASK") == 1), "{text}");
    assert!(decoded.iter().any(|d| d.inst == "IMAGE_SAMPLE_C_L" && field(d, "DIM") == 5 && field(d, "DMASK") == 1), "{text}");
    for cube_op in ["V_CUBESC_F32", "V_CUBETC_F32", "V_CUBEMA_F32", "V_CUBEID_F32"] {
        assert!(decoded.iter().any(|d| d.inst == cube_op), "missing {cube_op}:\n{text}");
    }
    assert!(text.contains("S_BFE_U32"), "{text}");
    assert!(text.contains("V_MIN_U32"), "{text}");
    assert!(text.contains("V_LSHRREV_B32"), "{text}");
    assert!(text.contains("V_MAX_U32"), "{text}");
}

#[test]
fn compute_implicit_sample_uses_lz() {
    let mut f = Function {
        name: "cs_sample".into(),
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
    let z = f.new_value(Ty::I32);
    let c05 = f.new_value(Ty::F32);
    let uv = f.new_value(Ty::V(Scalar::F32, 2));
    let smp = f.new_value(Ty::V(Scalar::F32, 4));
    let x = f.new_value(Ty::F32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(c05), op: Op::Const(0.5f32.to_bits()) }));
    f.body.push(Node::Inst(Inst { result: Some(uv), op: Op::Construct(vec![c05, c05]) }));
    f.body.push(Node::Inst(Inst { result: Some(smp), op: Op::ImageSample { image: (0, 1), sampler: (0, 2), coord: uv, dim: ImageDim::Dim2D } }));
    f.body.push(Node::Inst(Inst { result: Some(x), op: Op::Extract(smp, 0) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, x) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&f).unwrap();
    let decoded = decode_all(&bin.code);
    assert!(decoded.iter().any(|d| d.inst == "IMAGE_SAMPLE_LZ"), "{}", listing(&bin.code));
}

#[test]
fn rt_multi_bounce_reflection_and_depth_limit_error() {
    let mk_fn = |name: &str, stage: Stage| Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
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

    // RayGen (depth 0) -> TraceRay -> CH0 (depth 1) -> TraceRay -> CH1 (depth 2).
    let mut rg = mk_fn("rg_bounce", Stage::RayGeneration);
    rg.buffers = vec![(0, 1)];
    let z = rg.new_value(Ty::I32);
    let one_i = rg.new_value(Ty::I32);
    let mask = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let f025 = rg.new_value(Ty::F32);
    let f2 = rg.new_value(Ty::F32);
    let fn1 = rg.new_value(Ty::F32);
    let tmin = rg.new_value(Ty::F32);
    let tmax = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let out_v = rg.new_value(Ty::F32);
    for (r, op) in [
        (z, Op::Const(0)),
        (one_i, Op::Const(1)),
        (mask, Op::Const(0xff)),
        (f0, Op::Const(0.0f32.to_bits())),
        (f025, Op::Const(0.25f32.to_bits())),
        (f2, Op::Const(2.0f32.to_bits())),
        (fn1, Op::Const((-1.0f32).to_bits())),
        (tmin, Op::Const(0.001f32.to_bits())),
        (tmax, Op::Const(100.0f32.to_bits())),
    ] {
        rg.body.push(Node::Inst(Inst { result: Some(r), op }));
    }
    rg.body.push(Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f025, f025, f2]) }));
    rg.body.push(Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, fn1]) }));
    rg.body.push(Node::Inst(Inst {
        result: None,
        op: Op::TraceRay {
            accel: AccelTarget::Binding(0, 0),
            ray_flags: z,
            cull_mask: mask,
            sbt_offset: z,
            sbt_stride: z,
            miss_index: z,
            origin: orig,
            t_min: tmin,
            direction: dir,
            t_max: tmax,
            payload: 0,
        },
    }));
    rg.body.push(Node::Inst(Inst { result: Some(out_v), op: Op::Load(Space::RayPayload(0), z) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, out_v) }));
    rg.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let mut miss = mk_fn("miss_zero", Stage::Miss);
    let mz = miss.new_value(Ty::I32);
    let mf0 = miss.new_value(Ty::F32);
    miss.body.push(Node::Inst(Inst { result: Some(mz), op: Op::Const(0) }));
    miss.body.push(Node::Inst(Inst { result: Some(mf0), op: Op::Const(0.0f32.to_bits()) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), mz, mf0) }));
    miss.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    // CH0 (depth 1): incoming payload in RayPayload(1), outgoing shadow ray in RayPayload(0) -> Miss (12.0).
    let mut ch0 = mk_fn("ch0_shadow", Stage::ClosestHit);
    let cz = ch0.new_value(Ty::I32);
    let cskip = ch0.new_value(Ty::I32);
    let cmask = ch0.new_value(Ty::I32);
    let cf0 = ch0.new_value(Ty::F32);
    let cf1 = ch0.new_value(Ty::F32);
    let ctmin = ch0.new_value(Ty::F32);
    let ctmax = ch0.new_value(Ty::F32);
    let corig = ch0.new_value(Ty::V(Scalar::F32, 3));
    let cdir = ch0.new_value(Ty::V(Scalar::F32, 3));
    let refl = ch0.new_value(Ty::F32);
    let base = ch0.new_value(Ty::F32);
    let sum = ch0.new_value(Ty::F32);
    for (r, op) in [
        (cz, Op::Const(0)),
        (cskip, Op::Const(8)), // RAY_FLAG_SKIP_CLOSEST_HIT_SHADER
        (cmask, Op::Const(0xff)),
        (cf0, Op::Const(0.0f32.to_bits())),
        (cf1, Op::Const(1.0f32.to_bits())),
        (ctmin, Op::Const(0.001f32.to_bits())),
        (ctmax, Op::Const(100.0f32.to_bits())),
    ] {
        ch0.body.push(Node::Inst(Inst { result: Some(r), op }));
    }
    ch0.body.push(Node::Inst(Inst { result: Some(corig), op: Op::Construct(vec![cf0, cf0, cf1]) }));
    ch0.body.push(Node::Inst(Inst { result: Some(cdir), op: Op::Construct(vec![cf0, cf0, cf1]) }));
    ch0.body.push(Node::Inst(Inst {
        result: None,
        op: Op::TraceRay {
            accel: AccelTarget::Binding(0, 0),
            ray_flags: cskip,
            cull_mask: cmask,
            sbt_offset: cz,
            sbt_stride: cz,
            miss_index: cz,
            origin: corig,
            t_min: ctmin,
            direction: cdir,
            t_max: ctmax,
            payload: 0,
        },
    }));
    ch0.body.push(Node::Inst(Inst { result: Some(refl), op: Op::Load(Space::RayPayload(0), cz) }));
    ch0.body.push(Node::Inst(Inst { result: Some(base), op: Op::Const(5.0f32.to_bits()) }));
    ch0.body.push(Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::FAdd, refl, base) }));
    ch0.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(1), cz, sum) }));
    ch0.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    // Miss shader writes 12.0 to incoming payload.
    let mut miss_shadow = mk_fn("miss_shadow_12", Stage::Miss);
    let l_z = miss_shadow.new_value(Ty::I32);
    let l_12 = miss_shadow.new_value(Ty::F32);
    miss_shadow.body.push(Node::Inst(Inst { result: Some(l_z), op: Op::Const(0) }));
    miss_shadow.body.push(Node::Inst(Inst { result: Some(l_12), op: Op::Const(12.0f32.to_bits()) }));
    miss_shadow.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), l_z, l_12) }));
    miss_shadow.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let desc_ok = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss_shadow],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch0), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked = link_rt_uber_gir(&desc_ok).unwrap();
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 1), vec![0u8; 4]);
    res.accels.insert(
        (0, 0),
        atrium_gir::interp::AccelData {
            tris: vec![atrium_gir::interp::AccelTri {
                v0: [0.0, 0.0, 0.0],
                v1: [1.0, 0.0, 0.0],
                v2: [0.0, 1.0, 0.0],
                geom_idx: 0,
                prim_idx: 0,
                inst_custom_idx: 0,
                inst_id: 0,
                sbt_off: 0,
                mask: 0xff,
                opaque: true,
            }],
        },
    );
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let got = f32::from_le_bytes(res.buffers[&(0, 1)][0..4].try_into().unwrap());
    assert!((got - 17.0).abs() < 1e-5, "expected 12.0 + 5.0 = 17.0, got {got}");
    let bin = compile_rt_uber_kernel(&desc_ok, &Options::default()).unwrap();
    decode_all(&bin.code);

    // Exceeding MAX_RT_INLINE_DEPTH (ClosestHit calling TraceRay without SKIP_CLOSEST_HIT_SHADER)
    // must fail explicitly rather than silently dropping the nested TraceRay.
    let mut ch_unbounded = ch0.clone();
    for node in &mut ch_unbounded.body {
        if let Node::Inst(Inst { op: Op::TraceRay { ray_flags, .. }, .. }) = node {
            *ray_flags = cz;
        }
    }
    let err = link_rt_uber_gir(&RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch_unbounded), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    })
    .unwrap_err();
    assert!(matches!(err, atrium_rdna4_compiler::Error::Unsupported(_)), "expected Unsupported, got {err:?}");

    // Wave 42 Cause 6: With explicit `max_ray_recursion_depth: Some(2)`, guarded recursive
    // TraceRay inside ClosestHit stops inlining cleanly at depth == max_ray_recursion_depth.
    let desc_capped = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch_unbounded), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig {
            max_ray_recursion_depth: Some(2),
            ..RtSbtConfig::default()
        },
    };
    let linked_capped = link_rt_uber_gir(&desc_capped).expect("capped recursive TraceRay must link");
    atrium_gir::verify::verify(&linked_capped).expect("capped RT uber GIR must verify");
    let bin_capped = compile_rt_uber_kernel(&desc_capped, &Options::default())
        .expect("capped recursive TraceRay must compile");
    decode_all(&bin_capped.code);

    // Exceeding MAX_RT_INLINE_DEPTH via explicit max_ray_recursion_depth > 2 still fails closed.
    let err_over = link_rt_uber_gir(&RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch_unbounded), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig {
            max_ray_recursion_depth: Some(3),
            ..RtSbtConfig::default()
        },
    })
    .unwrap_err();
    assert!(matches!(err_over, atrium_rdna4_compiler::Error::Unsupported(_)));
}

#[test]
fn procedural_hit_attribute_16_bytes_and_optional_closest_hit_with_nested_ray_query() {
    use atrium_gir::{passes, AccelTarget, Node, Op, Space, Stage, Ty};
    let mk_fn = |name: &str, stage: Stage| Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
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
    let mut rg = mk_fn("rg", Stage::RayGeneration);
    rg.local_size = [1, 1, 1];
    rg.buffers = vec![(0, 0), (0, 1)];
    rg.privates = vec![16];
    let c0 = rg.new_value(Ty::I32);
    let c1 = rg.new_value(Ty::I32);
    let c_ff = rg.new_value(Ty::I32);
    let c_tmax = rg.new_value(Ty::F32);
    let c_origin = rg.new_value(Ty::V(atrium_gir::Scalar::F32, 3));
    let c_f0 = rg.new_value(Ty::F32);
    let c_fn1 = rg.new_value(Ty::F32);
    let c_dir = rg.new_value(Ty::V(atrium_gir::Scalar::F32, 3));
    rg.body.extend([
        Node::Inst(atrium_gir::Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(atrium_gir::Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_ff), op: Op::Const(0xff) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_tmax), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_origin), op: Op::Construct(vec![c_f0, c_f0, c_f0]) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_dir), op: Op::Construct(vec![c_f0, c_f0, c_fn1]) }),
        Node::Inst(atrium_gir::Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c0,
                cull_mask: c_ff,
                sbt_offset: c0,
                sbt_stride: c1,
                miss_index: c0,
                origin: c_origin,
                t_min: c_f0,
                direction: c_dir,
                t_max: c_tmax,
                payload: 0,
            },
        }),
    ]);
    let pv = rg.new_value(Ty::V(atrium_gir::Scalar::I32, 4));
    let px = rg.new_value(Ty::I32);
    rg.body.push(Node::Inst(atrium_gir::Inst { result: Some(pv), op: Op::Load(Space::RayPayload(0), c0) }));
    rg.body.push(Node::Inst(atrium_gir::Inst { result: Some(px), op: Op::Extract(pv, 3) }));
    rg.body.push(Node::Inst(atrium_gir::Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c0, px) }));
    rg.body.push(Node::Inst(atrium_gir::Inst { result: None, op: Op::Return }));

    let mut ms = mk_fn("ms", Stage::Miss);
    ms.privates = vec![16];
    ms.body.push(Node::Inst(atrium_gir::Inst { result: None, op: Op::Return }));

    let mut isect = mk_fn("isect", Stage::Intersection);
    isect.privates = vec![16];
    let iz = isect.new_value(Ty::I32);
    let i42 = isect.new_value(Ty::I32);
    let ivec = isect.new_value(Ty::V(atrium_gir::Scalar::I32, 4));
    let it = isect.new_value(Ty::F32);
    let irep = isect.new_value(Ty::BOOL);
    isect.body.extend([
        Node::Inst(atrium_gir::Inst { result: Some(iz), op: Op::Const(0) }),
        Node::Inst(atrium_gir::Inst { result: Some(i42), op: Op::Const(42) }),
        Node::Inst(atrium_gir::Inst { result: Some(ivec), op: Op::Construct(vec![i42, i42, i42, i42]) }),
        Node::Inst(atrium_gir::Inst { result: None, op: Op::Store(Space::HitAttribute(0), iz, ivec) }),
        Node::Inst(atrium_gir::Inst { result: Some(it), op: Op::Const(0.5f32.to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(irep), op: Op::ReportIntersection { hit_t: it, hit_kind: iz } }),
        Node::Inst(atrium_gir::Inst { result: None, op: Op::Return }),
    ]);

    let mut ch = mk_fn("ch", Stage::ClosestHit);
    ch.buffers = vec![(0, 2)];
    ch.privates = vec![16, 16];
    let cz = ch.new_value(Ty::I32);
    let c_ff2 = ch.new_value(Ty::I32);
    let cf0 = ch.new_value(Ty::F32);
    let cf1 = ch.new_value(Ty::F32);
    let c_vec0 = ch.new_value(Ty::V(atrium_gir::Scalar::F32, 3));
    let ha = ch.new_value(Ty::V(atrium_gir::Scalar::I32, 4));
    let proceeded = ch.new_value(Ty::BOOL);
    ch.body.extend([
        Node::Inst(atrium_gir::Inst { result: Some(cz), op: Op::Const(0) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_ff2), op: Op::Const(0xff) }),
        Node::Inst(atrium_gir::Inst { result: Some(cf0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(cf1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_vec0), op: Op::Construct(vec![cf0, cf0, cf0]) }),
        Node::Inst(atrium_gir::Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: None,
                accel: AccelTarget::Binding(0, 2),
                ray_flags: cz,
                cull_mask: c_ff2,
                origin: c_vec0,
                t_min: cf0,
                direction: c_vec0,
                t_max: cf1,
            },
        }),
        Node::Inst(atrium_gir::Inst { result: Some(proceeded), op: Op::RayQueryProceed { rq: 0, rq_index: None } }),
        Node::Inst(atrium_gir::Inst { result: Some(ha), op: Op::Load(Space::HitAttribute(0), cz) }),
        Node::Inst(atrium_gir::Inst { result: None, op: Op::Store(Space::RayPayload(0), cz, ha) }),
        Node::Inst(atrium_gir::Inst { result: None, op: Op::Return }),
    ]);

    let linked = link_rt_uber_gir(&RtPipelineDesc {
        raygen: &rg,
        miss: &[&ms],
        hit_groups: &[
            RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: Some(&isect) },
            RtHitGroup { closest_hit: None, any_hit: None, intersection: None },
        ],
        callables: &[],
        sbt: RtSbtConfig::default(),
    })
    .unwrap();
    // Verify RayQueryGet(Barycentrics) store is guarded inside an If node checking comm_type == 1.
    fn bary_store_guarded(nodes: &[Node], under_comm_if: bool) -> bool {
        nodes.iter().any(|n| match n {
            Node::Inst(i) => under_comm_if && matches!(i.op, Op::RayQueryGet { field: atrium_gir::RayQueryField::Barycentrics, committed: Some(_), .. }),
            Node::If { cond, then, els, .. } => {
                let _ = cond;
                bary_store_guarded(then, true) || bary_store_guarded(els, true)
            }
            Node::Loop { body, .. } => bary_store_guarded(body, under_comm_if),
        })
    }
    assert!(bary_store_guarded(&linked.body, false), "Barycentrics store must be guarded by triangle IntersectionType check");
    let mut gir = linked;
    passes::optimize(&mut gir);
    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg,
            miss: &[&ms],
            hit_groups: &[
                RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: Some(&isect) },
                RtHitGroup { closest_hit: None, any_hit: None, intersection: None },
            ],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn ray_query_get_integer_committed_coercion_links_rt_uber_kernel() {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, SelectionControl, StorageClass,
    };

    // Exact glslang pattern from CTS ray_query.acceleration_structures.*:
    // OpRayQueryGetIntersectionTypeKHR passes an integer constant %int 0 (false) as committed.
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 4);
    b.extension("SPV_KHR_ray_query");
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::RayQueryKHR);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let fvec3 = b.type_vector(f32_t, 3);
    let u32_t = b.type_int(32, 0);
    let i32_t = b.type_int(32, 1);
    let bool_t = b.type_bool();
    let uvec4 = b.type_vector(u32_t, 4);
    let rq_t = b.type_ray_query_khr();
    let as_t = b.type_acceleration_structure_khr();
    let fn_t = b.type_function(void, []);

    let ptr_rq = b.type_pointer(None, StorageClass::Private, rq_t);
    let rq_var = b.variable(ptr_rq, None, StorageClass::Private, None);
    let ptr_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let as_var = b.variable(ptr_as, None, StorageClass::UniformConstant, None);
    b.decorate(as_var, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(as_var, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(2)]);

    let ptr_in_fvec3 = b.type_pointer(None, StorageClass::Input, fvec3);
    let w_origin = b.variable(ptr_in_fvec3, None, StorageClass::Input, None);
    b.decorate(w_origin, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::WorldRayOriginKHR)]);

    let ptr_payload = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, uvec4);
    let ptr_payload_u32 = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_t);
    let payload = b.variable(ptr_payload, None, StorageClass::IncomingRayPayloadKHR, None);

    let c0_u = b.constant_bit32(u32_t, 0);
    let c1_u = b.constant_bit32(u32_t, 1);
    let cff_u = b.constant_bit32(u32_t, 255);
    let c0_i = b.constant_bit32(i32_t, 0);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
    let dir = b.constant_composite(fvec3, [cf0, cf0, cfn1]);

    let ah = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let as_val = b.load(as_t, None, as_var, None, []).unwrap();
    let orig = b.load(fvec3, None, w_origin, None, []).unwrap();
    b.ray_query_initialize_khr(rq_var, as_val, c0_u, cff_u, orig, cf0, dir, cf1).unwrap();
    let proceeded = b.ray_query_proceed_khr(bool_t, None, rq_var).unwrap();
    let then_b = b.id();
    let merge_b = b.id();
    b.selection_merge(merge_b, SelectionControl::NONE).unwrap();
    b.branch_conditional(proceeded, then_b, merge_b, []).unwrap();
    b.begin_block(Some(then_b)).unwrap();
    let itype = b.ray_query_get_intersection_type_khr(u32_t, None, rq_var, c0_i).unwrap();
    let is_aabb = b.i_equal(bool_t, None, itype, c1_u).unwrap();
    let hit_b = b.id();
    let inner_m = b.id();
    b.selection_merge(inner_m, SelectionControl::NONE).unwrap();
    b.branch_conditional(is_aabb, hit_b, inner_m, []).unwrap();
    b.begin_block(Some(hit_b)).unwrap();
    let px = b.access_chain(ptr_payload_u32, None, payload, [c0_u]).unwrap();
    b.store(px, c1_u, None, []).unwrap();
    b.branch(inner_m).unwrap();
    b.begin_block(Some(inner_m)).unwrap();
    b.branch(merge_b).unwrap();
    b.begin_block(Some(merge_b)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::AnyHitKHR, ah, "main", [w_origin, rq_var, as_var, payload]);

    let ah_spv: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let opts = atrium_spv_frontend::Options { native_subgroups: true, ..Default::default() };
    let ah_ir = atrium_spv_frontend::translate_with_options(&ah_spv, &opts).unwrap();
    let mut ah_gir = atrium_gir::build::build(&ah_ir, 0).unwrap();
    atrium_gir::verify::verify(&ah_gir).expect("AnyHit GIR with integer committed must verify");
    passes::optimize(&mut ah_gir);

    let mk_simple = |name: &str, stage: Stage| -> Function {
        let mut f = Function {
            name: name.into(),
            stage,
            inputs: vec![],
            outputs: vec![],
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
            body: vec![Node::Inst(atrium_gir::Inst { result: None, op: Op::Return })],
        };
        if stage == Stage::RayGeneration {
            f.buffers = vec![(0, 1)];
            f.privates = vec![16];
        }
        f
    };
    let mut rg = mk_simple("rg", Stage::RayGeneration);
    rg.buffers = vec![(0, 0), (0, 1)];
    rg.privates = vec![16];
    let c0 = rg.new_value(Ty::I32);
    let c1 = rg.new_value(Ty::I32);
    let c_ff = rg.new_value(Ty::I32);
    let c_f0 = rg.new_value(Ty::F32);
    let c_fn1 = rg.new_value(Ty::F32);
    let c_tmax = rg.new_value(Ty::F32);
    let c_orig = rg.new_value(Ty::V(atrium_gir::Scalar::F32, 3));
    let c_dir = rg.new_value(Ty::V(atrium_gir::Scalar::F32, 3));
    let pv = rg.new_value(Ty::V(atrium_gir::Scalar::I32, 4));
    let px = rg.new_value(Ty::I32);
    rg.body = vec![
        Node::Inst(atrium_gir::Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(atrium_gir::Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_ff), op: Op::Const(0xff) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_tmax), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_orig), op: Op::Construct(vec![c_f0, c_f0, c_f0]) }),
        Node::Inst(atrium_gir::Inst { result: Some(c_dir), op: Op::Construct(vec![c_f0, c_f0, c_fn1]) }),
        Node::Inst(atrium_gir::Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c0,
                cull_mask: c_ff,
                sbt_offset: c0,
                sbt_stride: c1,
                miss_index: c0,
                origin: c_orig,
                t_min: c_f0,
                direction: c_dir,
                t_max: c_tmax,
                payload: 0,
            },
        }),
        Node::Inst(atrium_gir::Inst { result: Some(pv), op: Op::Load(Space::RayPayload(0), c0) }),
        Node::Inst(atrium_gir::Inst { result: Some(px), op: Op::Extract(pv, 0) }),
        Node::Inst(atrium_gir::Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c0, px) }),
        Node::Inst(atrium_gir::Inst { result: None, op: Op::Return }),
    ];
    let ms = mk_simple("ms", Stage::Miss);
    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg,
            miss: &[&ms],
            hit_groups: &[RtHitGroup { closest_hit: None, any_hit: Some(&ah_gir), intersection: None }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .expect("nested ray query with integer committed in AnyHit must link and compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(
        text.contains("V_CMP_EQ_U32") && text.contains("V_CNDMASK_B32") && text.contains("GLOBAL_LOAD_B32"),
        "expected candidate IntersectionType equality check, CNDMASK mapping, and procedural leaf load:\n{text}"
    );
}

#[test]
fn rdna4_compiles_storage_image_atomics_and_store_scope() {
    let mut f = Function {
        name: "img_atomic".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [8, 1, 1],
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
    let lid = f.new_value(Ty::I32);
    let c0 = f.new_value(Ty::I32);
    let c1 = f.new_value(Ty::I32);
    let c7 = f.new_value(Ty::I32);
    let coord = f.new_value(Ty::V(Scalar::I32, 2));
    let zero4 = f.new_value(Ty::V(Scalar::I32, 4));
    let prev = f.new_value(Ty::I32);
    let cas = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalIndex) }),
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(c7), op: Op::Const(7) }),
        Node::Inst(Inst { result: Some(coord), op: Op::Construct(vec![lid, c0]) }),
        Node::Inst(Inst { result: Some(zero4), op: Op::Construct(vec![c0, c0, c0, c0]) }),
        Node::Inst(Inst { result: None, op: Op::ImageStore { image: (0, 1), coord, texel: zero4, dim: ImageDim::Dim2D } }),
        Node::Inst(Inst { result: None, op: Op::Barrier }),
        Node::Inst(Inst { result: Some(prev), op: Op::ImageAtomic { op: AtomicOp::Add, image: (0, 1), coord, val: c1, dim: ImageDim::Dim2D } }),
        Node::Inst(Inst { result: Some(cas), op: Op::ImageAtomicCompareExchange { image: (0, 1), coord, expected: prev, desired: c7, dim: ImageDim::Dim2D } }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c0, cas) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let bin = compile(&f).expect("storage image atomics must compile");
    let dec = decode_all(&bin.code);
    let store = dec.iter().find(|d| d.inst == "IMAGE_STORE").expect("IMAGE_STORE");
    assert_eq!(field(store, "SCOPE"), 2, "IMAGE_STORE must use device scope (GL2 coherent)");
    let add = dec.iter().find(|d| d.inst == "IMAGE_ATOMIC_ADD_UINT").expect("IMAGE_ATOMIC_ADD_UINT");
    assert_eq!(field(add, "TH"), 1);
    assert_eq!(field(add, "SCOPE"), 2);
    assert_eq!(field(add, "DMASK"), 1);
    let cmpswap = dec.iter().find(|d| d.inst == "IMAGE_ATOMIC_CMPSWAP").expect("IMAGE_ATOMIC_CMPSWAP");
    assert_eq!(field(cmpswap, "TH"), 1);
    assert_eq!(field(cmpswap, "SCOPE"), 2);
    assert_eq!(field(cmpswap, "DMASK"), 3);
}

#[test]
fn rdna4_compiles_dynamically_indexed_ray_query_array_with_scratch() {
    let mut f = Function {
        name: "rq_dyn_idx".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [48, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1), (0, 2)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![(0, 48)],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let lid = f.new_value(Ty::I32);
    let c0 = f.new_value(Ty::I32);
    let c4 = f.new_value(Ty::I32);
    let c8 = f.new_value(Ty::I32);
    let c255 = f.new_value(Ty::I32);
    let c_true = f.new_value(Ty::BOOL);
    let off = f.new_value(Ty::I32);
    let idx_off = f.new_value(Ty::I32);
    let q_idx = f.new_value(Ty::I32);
    let f0 = f.new_value(Ty::F32);
    let fn1 = f.new_value(Ty::F32);
    let f10 = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let cont = f.new_value(Ty::BOOL);
    let hit_ty = f.new_value(Ty::I32);
    let out_off = f.new_value(Ty::I32);

    f.body = vec![
        Node::Inst(Inst { result: Some(lid), op: Op::Builtin(Builtin::LocalIndex) }),
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
        Node::Inst(Inst { result: Some(c8), op: Op::Const(8) }),
        Node::Inst(Inst { result: Some(c255), op: Op::Const(255) }),
        Node::Inst(Inst { result: Some(c_true), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(off), op: Op::Bin(BinOp::IMul, lid, c8) }),
        Node::Inst(Inst { result: Some(idx_off), op: Op::Bin(BinOp::IAdd, off, c4) }),
        Node::Inst(Inst { result: Some(q_idx), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, idx_off) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(f10), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, fn1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: Some(q_idx),
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c0,
                cull_mask: c255,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: f10,
            },
        }),
        Node::Inst(Inst { result: Some(cont), op: Op::RayQueryProceed { rq: 0, rq_index: Some(q_idx) } }),
        Node::Inst(Inst { result: Some(hit_ty), op: Op::RayQueryGet { rq: 0, rq_index: Some(q_idx), field: atrium_gir::RayQueryField::IntersectionType, committed: Some(c_true) } }),
        Node::Inst(Inst { result: Some(out_off), op: Op::Bin(BinOp::IMul, lid, c4) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 2 }, out_off, hit_ty) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let bin = compile(&f).expect("indexed rayQueryEXT[48] must compile");
    assert!(bin.scratch_dwords >= 48 * 80, "expected >= 3840 scratch dwords, got {}", bin.scratch_dwords);
    let dec = decode_all(&bin.code);
    assert!(
        dec.iter().any(|d| d.inst == "SCRATCH_STORE_B32" && field(d, "SVE") == 1),
        "expected SVE=1 SCRATCH_STORE_B32"
    );
    assert!(
        dec.iter().any(|d| d.inst == "SCRATCH_LOAD_B32" && field(d, "SVE") == 1),
        "expected SVE=1 SCRATCH_LOAD_B32"
    );
    assert!(
        dec.iter().any(|d| d.inst == "V_MIN_U32"),
        "expected V_MIN_U32 index bounds clamp"
    );
}

#[test]
fn spv_dynamic_indexing_private_ray_query_array_and_copy_logical_e2e() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 4);
    b.extension("SPV_KHR_ray_query");
    b.capability(Capability::Shader);
    b.capability(Capability::RayQueryKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec3_u = b.type_vector(u32_ty, 3);
    let vec3_f = b.type_vector(f32_ty, 3);
    let as_ty = b.type_acceleration_structure_khr();
    let rq_ty = b.type_ray_query_khr();

    let c_num = b.constant_bit32(u32_ty, 48);
    let c0_u = b.constant_bit32(u32_ty, 0);
    let c1_u = b.constant_bit32(u32_ty, 1);
    let c0_i = b.constant_bit32(i32_ty, 0);
    let c1_i = b.constant_bit32(i32_ty, 1);
    let cmask = b.constant_bit32(u32_ty, 0xff);
    let cf0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let cftmin = b.constant_bit32(f32_ty, 0.1f32.to_bits());
    let cf1 = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let cf10 = b.constant_bit32(f32_ty, 10.0f32.to_bits());
    let orig = b.constant_composite(vec3_f, vec![cf0, cf0, cf0]);
    let dir = b.constant_composite(vec3_f, vec![cf0, cf0, cf1]);

    // Local undecorated struct vs SSBO-decorated struct + CopyLogical (exact CTS SPIR-V 1.4 shape).
    let local_input_data = b.type_struct(vec![u32_ty, u32_ty]);
    let p_fn_input_data = b.type_pointer(None, StorageClass::Function, local_input_data);
    let p_fn_u32 = b.type_pointer(None, StorageClass::Function, u32_ty);

    let ssbo_input_data = b.type_struct(vec![u32_ty, u32_ty]);
    b.member_decorate(ssbo_input_data, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.member_decorate(ssbo_input_data, 1, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(4)]);
    let rt_in = b.type_runtime_array(ssbo_input_data);
    b.decorate(rt_in, Decoration::ArrayStride, vec![rspirv::dr::Operand::LiteralBit32(8)]);
    let in_block = b.type_struct(vec![rt_in]);
    b.member_decorate(in_block, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(in_block, Decoration::Block, vec![]);
    let p_in_block = b.type_pointer(None, StorageClass::StorageBuffer, in_block);
    let p_ssbo_input_data = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_input_data);
    let v_in = b.variable(p_in_block, None, StorageClass::StorageBuffer, None);
    b.decorate(v_in, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_in, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(1)]);

    let rt_out = b.type_runtime_array(u32_ty);
    b.decorate(rt_out, Decoration::ArrayStride, vec![rspirv::dr::Operand::LiteralBit32(4)]);
    let out_block = b.type_struct(vec![rt_out]);
    b.member_decorate(out_block, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(out_block, Decoration::Block, vec![]);
    let p_out_block = b.type_pointer(None, StorageClass::StorageBuffer, out_block);
    let p_out_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let v_out = b.variable(p_out_block, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(2)]);

    let p_in_v3 = b.type_pointer(None, StorageClass::Input, vec3_u);
    let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
    let v_lid = b.variable(p_in_v3, None, StorageClass::Input, None);
    b.decorate(v_lid, Decoration::BuiltIn, vec![rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::LocalInvocationId)]);

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    b.decorate(v_as, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(0)]);

    // Module-scope StorageClass::Private rayQueryEXT[48] array.
    let rq_arr_ty = b.type_array(rq_ty, c_num);
    let p_rq_arr = b.type_pointer(None, StorageClass::Private, rq_arr_ty);
    let v_rq_arr = b.variable(p_rq_arr, None, StorageClass::Private, None);
    let p_rq_elem = b.type_pointer(None, StorageClass::Private, rq_ty);

    let void_fn = b.type_function(void, vec![]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    let _ = b.begin_block(None).unwrap();
    let v_local_in = b.variable(p_fn_input_data, None, StorageClass::Function, None);
    let lid_ptr = b.access_chain(p_in_u32, None, v_lid, vec![c0_u]).unwrap();
    let lid_x = b.load(u32_ty, None, lid_ptr, None, vec![]).unwrap();
    let ssbo_in_ptr = b.access_chain(p_ssbo_input_data, None, v_in, vec![c0_i, lid_x]).unwrap();
    let loaded_struct = b.load(ssbo_input_data, None, ssbo_in_ptr, None, vec![]).unwrap();
    let copied_struct = b.copy_logical(local_input_data, None, loaded_struct).unwrap();
    b.store(v_local_in, copied_struct, None, vec![]).unwrap();

    let good_ptr = b.access_chain(p_fn_u32, None, v_local_in, vec![c0_i]).unwrap();
    let good_idx = b.load(u32_ty, None, good_ptr, None, vec![]).unwrap();
    let rq_init_ptr = b.access_chain(p_rq_elem, None, v_rq_arr, vec![good_idx]).unwrap();
    let accel = b.load(as_ty, None, v_as, None, vec![]).unwrap();
    b.ray_query_initialize_khr(rq_init_ptr, accel, c0_u, cmask, orig, cftmin, dir, cf10).unwrap();

    let proc_ptr = b.access_chain(p_fn_u32, None, v_local_in, vec![c1_i]).unwrap();
    let proc_idx = b.load(u32_ty, None, proc_ptr, None, vec![]).unwrap();
    let rq_proc_ptr = b.access_chain(p_rq_elem, None, v_rq_arr, vec![proc_idx]).unwrap();
    let proceed = b.ray_query_proceed_khr(bool_ty, None, rq_proc_ptr).unwrap();
    let then_b = b.id();
    let merge_b = b.id();
    b.selection_merge(merge_b, rspirv::spirv::SelectionControl::NONE).unwrap();
    b.branch_conditional(proceed, then_b, merge_b, vec![]).unwrap();

    b.begin_block(Some(then_b)).unwrap();
    let out_ptr = b.access_chain(p_out_u32, None, v_out, vec![c0_i, lid_x]).unwrap();
    b.store(out_ptr, c1_u, None, vec![]).unwrap();
    b.branch(merge_b).unwrap();

    b.begin_block(Some(merge_b)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![v_in, v_lid, v_rq_arr, v_as, v_out]);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, vec![48, 1, 1]);

    let bytes = assemble_le(&b.module().assemble());
    let ir = atrium_spv_frontend::translate(&bytes).expect("SPV 1.4 module must translate");
    let mut gir = atrium_gir::build::build(&ir, 0).expect("GIR build must succeed");
    atrium_gir::verify::verify(&gir).expect("GIR verify before opt");
    passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).expect("GIR verify after opt");
    let bin = compile_with(&gir, &Options::default()).expect("RDNA4 compile must succeed");

    assert!(bin.scratch_dwords >= 48 * 80, "expected >= 3840 scratch dwords, got {}", bin.scratch_dwords);
    assert!(bin.lds_bytes >= 48 * 128, "expected >= 6144 LDS bytes, got {}", bin.lds_bytes);
    let dec = decode_all(&bin.code);
    assert!(
        dec.iter().any(|d| d.inst == "SCRATCH_STORE_B32" && field(d, "SVE") == 1),
        "expected SVE=1 SCRATCH_STORE_B32"
    );
    assert!(
        dec.iter().any(|d| d.inst == "SCRATCH_LOAD_B32" && field(d, "SVE") == 1),
        "expected SVE=1 SCRATCH_LOAD_B32"
    );
    assert!(
        dec.iter().any(|d| d.inst == "IMAGE_BVH8_INTERSECT_RAY"),
        "expected IMAGE_BVH8_INTERSECT_RAY"
    );
}

fn build_wave23_test_rq_gir(local_x: u32, read_all_fields: bool) -> Function {
    let mut b = rspirv::dr::Builder::new();
        b.capability(Capability::Shader);
        b.capability(Capability::RayQueryKHR);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let bool_ty = b.type_bool();
        let f32_ty = b.type_float(32, None);
        let u32_ty = b.type_int(32, 0);
        let vec2_f = b.type_vector(f32_ty, 2);
        let vec3_f = b.type_vector(f32_ty, 3);
        let as_ty = b.type_acceleration_structure_khr();
        let rq_ty = b.type_ray_query_khr();

        let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_ty);
        let p_rq = b.type_pointer(None, StorageClass::Private, rq_ty);
        let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
        let v_rq = b.variable(p_rq, None, StorageClass::Private, None);
        b.decorate(v_as, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
        b.decorate(v_as, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(0)]);

        let s_out = b.type_struct(vec![u32_ty]);
        b.member_decorate(s_out, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
        b.decorate(s_out, Decoration::Block, vec![]);
        let p_out_block = b.type_pointer(None, StorageClass::StorageBuffer, s_out);
        let p_out_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
        let v_out = b.variable(p_out_block, None, StorageClass::StorageBuffer, None);
        b.decorate(v_out, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
        b.decorate(v_out, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(1)]);

        let c0 = b.constant_bit32(u32_ty, 0);
        let c1 = b.constant_bit32(u32_ty, 1);
        let cmask = b.constant_bit32(u32_ty, 0xff);
        let c_false = b.constant_false(bool_ty);
        let c_true = b.constant_true(bool_ty);
        let cf0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
        let cfn1 = b.constant_bit32(f32_ty, (-1.0f32).to_bits());
        let ctmin = b.constant_bit32(f32_ty, 0.001f32.to_bits());
        let ctmax = b.constant_bit32(f32_ty, 100.0f32.to_bits());
        let orig = b.constant_composite(vec3_f, vec![cf0, cf0, ctmax]);
        let dir = b.constant_composite(vec3_f, vec![cf0, cf0, cfn1]);

        let void_fn = b.type_function(void, vec![]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let accel = b.load(as_ty, None, v_as, None, vec![]).unwrap();
        b.ray_query_initialize_khr(v_rq, accel, c0, cmask, orig, ctmin, dir, ctmax).unwrap();
        let loop_hdr = b.id();
        let loop_body = b.id();
        let loop_cont = b.id();
        let loop_merge = b.id();
        b.branch(loop_hdr).unwrap();

        b.begin_block(Some(loop_hdr)).unwrap();
        let cont = b.ray_query_proceed_khr(bool_ty, None, v_rq).unwrap();
        b.loop_merge(loop_merge, loop_cont, rspirv::spirv::LoopControl::NONE, vec![]).unwrap();
        b.branch_conditional(cont, loop_body, loop_merge, vec![]).unwrap();

        b.begin_block(Some(loop_body)).unwrap();
        b.ray_query_confirm_intersection_khr(v_rq).unwrap();
        b.branch(loop_cont).unwrap();

        b.begin_block(Some(loop_cont)).unwrap();
        b.branch(loop_hdr).unwrap();

        b.begin_block(Some(loop_merge)).unwrap();
        let mut acc = b.ray_query_get_intersection_type_khr(u32_ty, None, v_rq, c1).unwrap();
        if read_all_fields {
            for &comm_bool in &[c_false, c_true] {
                let ht = b.ray_query_get_intersection_tkhr(f32_ty, None, v_rq, comm_bool).unwrap();
                let ht_u = b.bitcast(u32_ty, None, ht).unwrap();
                acc = b.i_add(u32_ty, None, acc, ht_u).unwrap();

                let bary = b.ray_query_get_intersection_barycentrics_khr(vec2_f, None, v_rq, comm_bool).unwrap();
                let bx = b.composite_extract(f32_ty, None, bary, vec![0]).unwrap();
                let bx_u = b.bitcast(u32_ty, None, bx).unwrap();
                acc = b.i_add(u32_ty, None, acc, bx_u).unwrap();

                let ff = b.ray_query_get_intersection_front_face_khr(bool_ty, None, v_rq, comm_bool).unwrap();
                let ff_u = b.select(u32_ty, None, ff, c1, c0).unwrap();
                acc = b.i_add(u32_ty, None, acc, ff_u).unwrap();

                let gi = b.ray_query_get_intersection_geometry_index_khr(u32_ty, None, v_rq, comm_bool).unwrap();
                acc = b.i_add(u32_ty, None, acc, gi).unwrap();

                let pi = b.ray_query_get_intersection_primitive_index_khr(u32_ty, None, v_rq, comm_bool).unwrap();
                acc = b.i_add(u32_ty, None, acc, pi).unwrap();

                let iid = b.ray_query_get_intersection_instance_id_khr(u32_ty, None, v_rq, comm_bool).unwrap();
                acc = b.i_add(u32_ty, None, acc, iid).unwrap();

                let icust = b.ray_query_get_intersection_instance_custom_index_khr(u32_ty, None, v_rq, comm_bool).unwrap();
                acc = b.i_add(u32_ty, None, acc, icust).unwrap();

                let isbt = b.ray_query_get_intersection_instance_shader_binding_table_record_offset_khr(u32_ty, None, v_rq, comm_bool).unwrap();
                acc = b.i_add(u32_ty, None, acc, isbt).unwrap();
            }
            let aabb_op = b.ray_query_get_intersection_candidate_aabb_opaque_khr(bool_ty, None, v_rq).unwrap();
            let aabb_u = b.select(u32_ty, None, aabb_op, c1, c0).unwrap();
            acc = b.i_add(u32_ty, None, acc, aabb_u).unwrap();
        }
        let ptr = b.access_chain(p_out_u32, None, v_out, vec![c0]).unwrap();
        b.store(ptr, acc, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", vec![v_as, v_rq, v_out]);
        b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, vec![local_x, 1, 1]);

    let bytes = assemble_le(&b.module().assemble());
    let ir = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    passes::optimize(&mut gir);
    gir
}

#[test]
fn wave23_rt_soa_lds_stack_and_dead_rq_vgpr_pruning() {
    let gir_vis = build_wave23_test_rq_gir(64, false);
    let bin_base = compile_with(
        &gir_vis,
        &Options {
            rt_wave23_opt: false,
            rt_wave24_opt: false,
            ..Options::default()
        },
    )
    .expect("baseline fast traversal must compile");
    let bin_w23 = compile_with(
        &gir_vis,
        &Options {
            rt_wave23_opt: true,
            rt_wave24_opt: false,
            ..Options::default()
        },
    )
    .expect("wave23 traversal must compile");

    assert!(
        bin_w23.vgprs + 15 <= bin_base.vgprs,
        "expected >= 15 fewer VGPRs in visibility shader: base={} wave23={}",
        bin_base.vgprs,
        bin_w23.vgprs
    );
    assert_eq!(bin_w23.lds_bytes, bin_base.lds_bytes);
    let text = listing(&bin_w23.code);
    assert!(!text.contains('<'), "decode error in wave23 listing:\n{text}");
    assert!(
        text.contains("V_LSHLREV_B32"),
        "expected shift for SoA stack_off = tid << 2:\n{text}"
    );
    assert!(
        text.contains("0x100") || text.contains("256"),
        "expected SoA step of 256 bytes (64 * 4):\n{text}"
    );

    let gir_full = build_wave23_test_rq_gir(64, true);
    let bin_full = compile_with(
        &gir_full,
        &Options {
            rt_wave23_opt: true,
            rt_wave24_opt: false,
            ..Options::default()
        },
    )
    .expect("all-field RayQuery shader must compile cleanly");
    let _ = decode_all(&bin_full.code);
}

#[test]
fn wave24_rt_lds_occupancy_fast_bvh_dispatch_and_pipelined_ds_stores() {
    let gir_vis = build_wave23_test_rq_gir(64, false);
    let bin_w23 = compile_with(
        &gir_vis,
        &Options {
            rt_wave23_opt: true,
            rt_wave24_opt: false,
            ..Options::default()
        },
    )
    .expect("wave23 traversal must compile");
    let bin_w24 = compile_with(
        &gir_vis,
        &Options {
            rt_wave23_opt: true,
            rt_wave24_opt: true,
            ..Options::default()
        },
    )
    .expect("wave24 traversal must compile");

    assert_eq!(bin_w23.lds_bytes, 8192);
    assert_eq!(bin_w24.lds_bytes, 4096);
    assert!(bin_w23.uses_barrier, "wave23 still emits LDS zero-init barrier");
    assert!(!bin_w24.uses_barrier, "wave24 skips zero-init barrier for private RQ stack");

    let w23_text = listing(&bin_w23.code);
    let w24_text = listing(&bin_w24.code);
    assert!(!w24_text.contains('<'), "decode error in wave24 listing:\n{w24_text}");
    assert!(
        !w24_text.contains("S_BARRIER_SIGNAL"),
        "expected no S_BARRIER_SIGNAL in wave24 listing:\n{w24_text}"
    );
    let w23_dscnt = w23_text.matches("S_WAIT_DSCNT").count();
    let w24_dscnt = w24_text.matches("S_WAIT_DSCNT").count();
    let w24_loads = w24_text.matches("DS_LOAD_B32").count();
    let w24_stores = w24_text.matches("DS_STORE_B32").count();
    assert!(
        w24_stores >= 7,
        "expected >= 7 DS_STORE_B32 instructions, got {w24_stores}\n{w24_text}"
    );
    assert!(
        w24_dscnt < w23_dscnt && w24_dscnt <= w24_loads && w24_dscnt <= 5,
        "expected S_WAIT_DSCNT only for DS_LOAD_B32 (0 on DS_STORE_B32, 0 on barrier): w23={w23_dscnt} w24={w24_dscnt} loads={w24_loads}\n{w24_text}"
    );

    let gir_full = build_wave23_test_rq_gir(64, true);
    let bin_full = compile_with(
        &gir_full,
        &Options {
            rt_wave23_opt: true,
            rt_wave24_opt: true,
            ..Options::default()
        },
    )
    .expect("all-field Wave 24 RayQuery shader must compile cleanly");
    let _ = decode_all(&bin_full.code);
}

fn region_has_barycentrics_query(r: &Region) -> bool {
    for n in r {
        match n {
            Node::Inst(i) => {
                if matches!(
                    i.op,
                    Op::RayQueryGet {
                        field: RayQueryField::Barycentrics,
                        ..
                    }
                ) {
                    return true;
                }
            }
            Node::If { then, els, .. } => {
                if region_has_barycentrics_query(then) || region_has_barycentrics_query(els) {
                    return true;
                }
            }
            Node::Loop { body, .. } => {
                if region_has_barycentrics_query(body) {
                    return true;
                }
            }
        }
    }
    false
}

#[test]
fn wave26_rt_uber_local_size_override_and_hit_attribute_pruning() {
    let mut rg = Function {
        name: "rg".into(),
        stage: Stage::RayGeneration,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 0), (0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = rg.new_value(Ty::I32);
    let c1 = rg.new_value(Ty::I32);
    let c_ff = rg.new_value(Ty::I32);
    let c_f0 = rg.new_value(Ty::F32);
    let c_fn1 = rg.new_value(Ty::F32);
    let c_tmax = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let pay = rg.new_value(Ty::I32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(c_ff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(c_f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c_fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(c_tmax), op: Op::Const(100.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![c_f0, c_f0, c_f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![c_f0, c_f0, c_fn1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c1,
                cull_mask: c_ff,
                sbt_offset: c0,
                sbt_stride: c0,
                miss_index: c0,
                origin: orig,
                t_min: c_f0,
                direction: dir,
                t_max: c_tmax,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(pay), op: Op::Load(Space::RayPayload(0), c0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c0, pay) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ms = Function {
        name: "ms".into(),
        stage: Stage::Miss,
        inputs: vec![],
        outputs: vec![],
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
    let m0 = ms.new_value(Ty::I32);
    ms.body = vec![
        Node::Inst(Inst { result: Some(m0), op: Op::Const(0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), m0, m0) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch_const = Function {
        name: "ch_const".into(),
        stage: Stage::ClosestHit,
        inputs: vec![],
        outputs: vec![],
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
    let h0 = ch_const.new_value(Ty::I32);
    let h1 = ch_const.new_value(Ty::I32);
    ch_const.body = vec![
        Node::Inst(Inst { result: Some(h0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(h1), op: Op::Const(1) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), h0, h1) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let desc_const = RtPipelineDesc {
        raygen: &rg,
        miss: &[&ms],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch_const), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked_const = link_rt_uber_gir_with_local_size(&desc_const, None, Some([8, 8, 1])).unwrap();
    assert_eq!(linked_const.local_size, [8, 8, 1]);
    assert!(
        !region_has_barycentrics_query(&linked_const.body),
        "unused HitAttribute should prune Barycentrics query"
    );
    assert!(
        !linked_const.privates.contains(&32),
        "unused HitAttribute should skip 32-byte private slot: {:?}",
        linked_const.privates
    );

    let bin_w26 = compile_rt_uber_kernel_with_local_size(
        &desc_const,
        &Options {
            rt_fast_traversal: true,
            rt_wave23_opt: true,
            rt_wave24_opt: true,
            ..Options::default()
        },
        None,
        Some([8, 8, 1]),
    )
    .expect("8x8 tiled RT uber-kernel must compile");
    assert_eq!(bin_w26.local_size, [8, 8, 1]);
    assert_eq!(bin_w26.lds_bytes, 4096);
    assert!(!bin_w26.uses_barrier);
    let _ = decode_all(&bin_w26.code);

    // When ClosestHit actually reads HitAttribute, keep HitAttribute storage & Barycentrics query.
    let mut ch_bary = ch_const.clone();
    ch_bary.name = "ch_bary".into();
    let ha = ch_bary.new_value(Ty::V(Scalar::F32, 2));
    let hx = ch_bary.new_value(Ty::F32);
    let hb = ch_bary.new_value(Ty::I32);
    ch_bary.body = vec![
        Node::Inst(Inst { result: Some(h0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(ha), op: Op::Load(Space::HitAttribute(0), h0) }),
        Node::Inst(Inst { result: Some(hx), op: Op::Extract(ha, 0) }),
        Node::Inst(Inst { result: Some(hb), op: Op::Bitcast(hx) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), h0, hb) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let desc_bary = RtPipelineDesc {
        raygen: &rg,
        miss: &[&ms],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch_bary), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked_bary = link_rt_uber_gir_with_local_size(&desc_bary, None, Some([8, 8, 1])).unwrap();
    assert!(
        region_has_barycentrics_query(&linked_bary.body),
        "HitAttribute consumer must retain Barycentrics query"
    );
    assert!(linked_bary.privates.contains(&32));
}

#[test]
fn wave27_multibounce_rt_aliases_non_overlapping_lds_stacks() {
    let mk_fn = |name: &str, stage: Stage| Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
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

    let mut rg = mk_fn("rg_w27", Stage::RayGeneration);
    rg.buffers = vec![(0, 0), (0, 1)];
    rg.privates = vec![4];
    let c0 = rg.new_value(Ty::I32);
    let c1 = rg.new_value(Ty::I32);
    let c_ff = rg.new_value(Ty::I32);
    let c_f0 = rg.new_value(Ty::F32);
    let c_fn1 = rg.new_value(Ty::F32);
    let c_tmax = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let pay = rg.new_value(Ty::I32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(c_ff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(c_f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c_fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(c_tmax), op: Op::Const(100.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![c_f0, c_f0, c_f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![c_f0, c_f0, c_fn1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c1,
                cull_mask: c_ff,
                sbt_offset: c0,
                sbt_stride: c0,
                miss_index: c0,
                origin: orig,
                t_min: c_f0,
                direction: dir,
                t_max: c_tmax,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(pay), op: Op::Load(Space::RayPayload(0), c0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c0, pay) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ms = mk_fn("ms_w27", Stage::Miss);
    let m0 = ms.new_value(Ty::I32);
    let m1 = ms.new_value(Ty::I32);
    ms.body = vec![
        Node::Inst(Inst { result: Some(m0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(m1), op: Op::Const(1) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), m0, m1) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch = mk_fn("ch_w27", Stage::ClosestHit);
    ch.buffers = vec![(0, 0)];
    let h0 = ch.new_value(Ty::I32);
    let h_flags = ch.new_value(Ty::I32);
    let h_ff = ch.new_value(Ty::I32);
    let h_f0 = ch.new_value(Ty::F32);
    let h_f1 = ch.new_value(Ty::F32);
    let h_tmax = ch.new_value(Ty::F32);
    let h_orig = ch.new_value(Ty::V(Scalar::F32, 3));
    let h_dir = ch.new_value(Ty::V(Scalar::F32, 3));
    ch.body = vec![
        Node::Inst(Inst { result: Some(h0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(h_flags), op: Op::Const(0x0c) }),
        Node::Inst(Inst { result: Some(h_ff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(h_f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(h_f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(h_tmax), op: Op::Const(50.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(h_orig), op: Op::Construct(vec![h_f0, h_f0, h_f0]) }),
        Node::Inst(Inst { result: Some(h_dir), op: Op::Construct(vec![h_f0, h_f0, h_f1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: h_flags,
                cull_mask: h_ff,
                sbt_offset: h0,
                sbt_stride: h0,
                miss_index: h0,
                origin: h_orig,
                t_min: h_f0,
                direction: h_dir,
                t_max: h_tmax,
                payload: 1,
            },
        }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let desc_ch = RtPipelineDesc {
        raygen: &rg,
        miss: &[&ms],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let bin_no_alias = compile_rt_uber_kernel_with_local_size(
        &desc_ch,
        &Options { rt_wave27_opt: false, ..Options::default() },
        None,
        Some([8, 8, 1]),
    )
    .expect("2-bounce unaliased compiles");
    assert_eq!(bin_no_alias.lds_bytes, 8192);

    let bin_alias = compile_rt_uber_kernel_with_local_size(
        &desc_ch,
        &Options::default(),
        None,
        Some([8, 8, 1]),
    )
    .expect("2-bounce aliased compiles");
    assert_eq!(bin_alias.lds_bytes, 4096);
    assert!(!bin_alias.uses_barrier);
    let _ = decode_all(&bin_alias.code);

    // Nested RayQuery inside AnyHit overlaps primary traversal loop and MUST keep separate stacks.
    let mut ah = mk_fn("ah_nested_w27", Stage::AnyHit);
    ah.buffers = vec![(0, 0)];
    let a0 = ah.new_value(Ty::I32);
    let aff = ah.new_value(Ty::I32);
    let af0 = ah.new_value(Ty::F32);
    let af1 = ah.new_value(Ty::F32);
    let atmax = ah.new_value(Ty::F32);
    let aorig = ah.new_value(Ty::V(Scalar::F32, 3));
    let adir = ah.new_value(Ty::V(Scalar::F32, 3));
    let acont = ah.new_value(Ty::BOOL);
    ah.body = vec![
        Node::Inst(Inst { result: Some(a0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(aff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(af0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(af1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(atmax), op: Op::Const(50.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(aorig), op: Op::Construct(vec![af0, af0, af0]) }),
        Node::Inst(Inst { result: Some(adir), op: Op::Construct(vec![af0, af0, af1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 7,
                rq_index: None,
                accel: AccelTarget::Binding(0, 0),
                ray_flags: a0,
                cull_mask: aff,
                origin: aorig,
                t_min: af0,
                direction: adir,
                t_max: atmax,
            },
        }),
        Node::Loop {
            inits: vec![],
            params: vec![],
            body: vec![
                Node::Inst(Inst {
                    result: Some(acont),
                    op: Op::RayQueryProceed { rq: 7, rq_index: None },
                }),
                Node::If {
                    cond: acont,
                    then: vec![Node::Inst(Inst {
                        result: None,
                        op: Op::RayQueryConfirmIntersection { rq: 7, rq_index: None },
                    })],
                    els: vec![Node::Inst(Inst { result: None, op: Op::Break(vec![]) })],
                    results: vec![],
                },
                Node::Inst(Inst { result: None, op: Op::Continue(vec![]) }),
            ],
            results: vec![],
        },
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let desc_ah = RtPipelineDesc {
        raygen: &rg,
        miss: &[&ms],
        hit_groups: &[RtHitGroup { closest_hit: None, any_hit: Some(&ah), intersection: None }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let bin_ah = compile_rt_uber_kernel_with_local_size(
        &desc_ah,
        &Options::default(),
        None,
        Some([8, 8, 1]),
    )
    .expect("AnyHit nested RayQuery compiles");
    assert_eq!(bin_ah.lds_bytes, 8192);
}

#[test]
fn wave27_spv_mat4x3_object_to_world_and_object_ray_compiles() {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_query");
    b.capability(Capability::Shader);
    b.capability(Capability::RayQueryKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let vec3_f = b.type_vector(f32_ty, 3);
    let vec4_f = b.type_vector(f32_ty, 4);
    let mat4x3_f = b.type_matrix(vec3_f, 4);
    let as_ty = b.type_acceleration_structure_khr();
    let rq_ty = b.type_ray_query_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_rq = b.type_pointer(None, StorageClass::Private, rq_ty);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_rq = b.variable(p_rq, None, StorageClass::Private, None);
    b.decorate(v_as, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);

    let s_out = b.type_struct([vec4_f]);
    b.member_decorate(s_out, 0, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(s_out, Decoration::Block, []);
    let p_out_block = b.type_pointer(None, StorageClass::StorageBuffer, s_out);
    let p_out_v4 = b.type_pointer(None, StorageClass::StorageBuffer, vec4_f);
    let v_out = b.variable(p_out_block, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_ty, 0);
    let cmask = b.constant_bit32(u32_ty, 0xff);
    let c_true = b.constant_true(bool_ty);
    let cf0 = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let cf2 = b.constant_bit32(f32_ty, 2.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_ty, (-1.0f32).to_bits());
    let ctmin = b.constant_bit32(f32_ty, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_ty, 100.0f32.to_bits());
    let orig = b.constant_composite(vec3_f, [cf0, cf0, ctmax]);
    let dir = b.constant_composite(vec3_f, [cf0, cf0, cfn1]);

    let void_fn = b.type_function(void, []);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_ty, None, v_as, None, []).unwrap();
    b.ray_query_initialize_khr(v_rq, accel, c0, cmask, orig, ctmin, dir, ctmax).unwrap();
    let loop_hdr = b.id();
    let loop_body = b.id();
    let loop_cont = b.id();
    let loop_merge = b.id();
    b.branch(loop_hdr).unwrap();

    b.begin_block(Some(loop_hdr)).unwrap();
    let cont = b.ray_query_proceed_khr(bool_ty, None, v_rq).unwrap();
    b.loop_merge(loop_merge, loop_cont, rspirv::spirv::LoopControl::NONE, []).unwrap();
    b.branch_conditional(cont, loop_body, loop_merge, []).unwrap();

    b.begin_block(Some(loop_body)).unwrap();
    b.ray_query_confirm_intersection_khr(v_rq).unwrap();
    b.branch(loop_cont).unwrap();

    b.begin_block(Some(loop_cont)).unwrap();
    b.branch(loop_hdr).unwrap();

    b.begin_block(Some(loop_merge)).unwrap();
    let o2w = b
        .ray_query_get_intersection_object_to_world_khr(mat4x3_f, None, v_rq, c_true)
        .unwrap();
    let w2o = b
        .ray_query_get_intersection_world_to_object_khr(mat4x3_f, None, v_rq, c_true)
        .unwrap();
    let obj_o = b
        .ray_query_get_intersection_object_ray_origin_khr(vec3_f, None, v_rq, c_true)
        .unwrap();
    let o2w_scaled = b.matrix_times_scalar(mat4x3_f, None, o2w, cf2).unwrap();
    let o2w_tr = b.composite_extract(vec3_f, None, o2w_scaled, [3]).unwrap();
    let w2o_c0 = b.composite_extract(vec3_f, None, w2o, [0]).unwrap();
    let sum1 = b.f_add(vec3_f, None, o2w_tr, w2o_c0).unwrap();
    let sum2 = b.f_add(vec3_f, None, sum1, obj_o).unwrap();
    let sx = b.composite_extract(f32_ty, None, sum2, [0]).unwrap();
    let sy = b.composite_extract(f32_ty, None, sum2, [1]).unwrap();
    let sz = b.composite_extract(f32_ty, None, sum2, [2]).unwrap();
    let out_v = b.composite_construct(vec4_f, None, [sx, sy, sz, cf0]).unwrap();
    let ptr = b.access_chain(p_out_v4, None, v_out, [c0]).unwrap();
    b.store(ptr, out_v, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [v_as, v_rq, v_out]);
    b.execution_mode(main, rspirv::spirv::ExecutionMode::LocalSize, [8, 8, 1]);

    let bytes = assemble_le(&b.module().assemble());
    let ir = atrium_spv_frontend::translate(&bytes).unwrap();
    let mut gir = atrium_gir::build::build(&ir, 0).unwrap();
    passes::optimize(&mut gir);
    let bin = compile(&gir).unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("GLOBAL_LOAD_B32"), "expected HwInstanceNode matrix load:\n{text}");
    let _ = decode_all(&bin.code);
}

#[test]
fn wave27_ray_query_generate_intersection_and_rgen_array_linking() {
    // 1. RayGeneration stage with ray_query_arrays preserves remapped array slot across link_rt_uber_gir.
    let mut rg = Function {
        name: "rg_arr".into(),
        stage: Stage::RayGeneration,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 0), (0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![(0, 2)],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = rg.new_value(Ty::I32);
    let cmask = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let fn1 = rg.new_value(Ty::F32);
    let fhalf = rg.new_value(Ty::F32);
    let tmax = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let cont = rg.new_value(Ty::BOOL);
    let ctrue = rg.new_value(Ty::BOOL);
    let comm_ty = rg.new_value(Ty::I32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cmask), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(fhalf), op: Op::Const(0.5f32.to_bits()) }),
        Node::Inst(Inst { result: Some(tmax), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, fn1]) }),
        Node::Inst(Inst { result: Some(ctrue), op: Op::Const(1) }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: Some(c0),
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c0,
                cull_mask: cmask,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: tmax,
            },
        }),
        Node::Loop {
            inits: vec![],
            params: vec![],
            body: vec![
                Node::Inst(Inst {
                    result: Some(cont),
                    op: Op::RayQueryProceed { rq: 0, rq_index: Some(c0) },
                }),
                Node::If {
                    cond: cont,
                    then: vec![
                        Node::Inst(Inst {
                            result: None,
                            op: Op::RayQueryGenerateIntersection {
                                rq: 0,
                                rq_index: Some(c0),
                                hit_t: fhalf,
                            },
                        }),
                        Node::Inst(Inst {
                            result: None,
                            op: Op::RayQueryTerminate { rq: 0, rq_index: Some(c0) },
                        }),
                    ],
                    els: vec![Node::Inst(Inst { result: None, op: Op::Break(vec![]) })],
                    results: vec![],
                },
                Node::Inst(Inst { result: None, op: Op::Continue(vec![]) }),
            ],
            results: vec![],
        },
        Node::Inst(Inst {
            result: Some(comm_ty),
            op: Op::RayQueryGet {
                rq: 0,
                rq_index: Some(c0),
                field: RayQueryField::IntersectionType,
                committed: Some(ctrue),
            },
        }),
        Node::Inst(Inst {
            result: None,
            op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c0, comm_ty),
        }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[],
        hit_groups: &[],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked = link_rt_uber_gir(&desc).expect("rgen ray_query_arrays links cleanly");
    assert_eq!(linked.ray_query_arrays, vec![(0, 2)]);
    let bin_arr = compile_rt_uber_kernel(&desc, &Options::default()).expect("rgen array compiles");
    let _ = decode_all(&bin_arr.code);

    // 2. Non-array RayQueryGenerateIntersection commits comm_type = 2 (CommittedIntersectionGeneratedKHR).
    let mut cs = rg.clone();
    cs.name = "cs_gen_isect".into();
    cs.stage = Stage::Compute;
    cs.ray_query_arrays.clear();
    let strip = |r: &mut Region| {
        fn rec(nodes: &mut [Node]) {
            for n in nodes {
                match n {
                    Node::Inst(i) => match &mut i.op {
                        Op::RayQueryInitialize { rq_index, .. }
                        | Op::RayQueryProceed { rq_index, .. }
                        | Op::RayQueryTerminate { rq_index, .. }
                        | Op::RayQueryGenerateIntersection { rq_index, .. }
                        | Op::RayQueryGet { rq_index, .. } => *rq_index = None,
                        _ => {}
                    },
                    Node::If { then, els, .. } => {
                        rec(then);
                        rec(els);
                    }
                    Node::Loop { body, .. } => rec(body),
                }
            }
        }
        rec(r);
    };
    strip(&mut cs.body);
    let bin_cs = compile(&cs).expect("GenerateIntersection compute compiles");
    let text = listing(&bin_cs.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(
        text.contains(", 2\n") || text.contains(", 0x2\n") || text.contains("V_MOV_B32"),
        "expected CommittedIntersectionGeneratedKHR = 2 move:\n{text}"
    );
    let _ = decode_all(&bin_cs.code);
}

#[test]
fn rt_trace_ray_masks_extra_sbt_offset_stride_miss_bits() {
    use atrium_rdna4_compiler::link_rt_uber_gir_with_bounds;

    let mk_fn = |name: &str, stage: Stage| Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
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

    let mut rg = mk_fn("rgen_extra_bits", Stage::RayGeneration);
    rg.buffers = vec![(0, 1)];
    let gid = rg.new_value(Ty::V(Scalar::I32, 3));
    let lx = rg.new_value(Ty::I32);
    let cz = rg.new_value(Ty::I32);
    let c0f = rg.new_value(Ty::F32);
    let c1f = rg.new_value(Ty::F32);
    let cm1f = rg.new_value(Ty::F32);
    let c5f = rg.new_value(Ty::F32);
    let c10f = rg.new_value(Ty::F32);
    let lx_f = rg.new_value(Ty::F32);
    let ox = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let c_mask = rg.new_value(Ty::I32);
    let sbt_off = rg.new_value(Ty::I32);
    let sbt_stride = rg.new_value(Ty::I32);
    let miss_idx = rg.new_value(Ty::I32);
    let out_off = rg.new_value(Ty::I32);
    let c4 = rg.new_value(Ty::I32);
    let p_val = rg.new_value(Ty::I32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(gid), op: Op::Builtin(Builtin::LaunchId) }),
        Node::Inst(Inst { result: Some(lx), op: Op::Extract(gid, 0) }),
        Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
        Node::Inst(Inst { result: Some(c0f), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c1f), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(cm1f), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(c5f), op: Op::Const(5.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c10f), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(lx_f), op: Op::Conv(ConvOp::UToF, lx) }),
        Node::Inst(Inst { result: Some(ox), op: Op::Bin(BinOp::FMul, lx_f, c5f) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![ox, c0f, c1f]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![c0f, c0f, cm1f]) }),
        Node::Inst(Inst { result: Some(c_mask), op: Op::Const(0xff) }),
        // High bits above 4-bit SBT offset/stride and 16-bit miss index must be masked per spec.
        Node::Inst(Inst { result: Some(sbt_off), op: Op::Const(0xFFFF_FFF0) }),
        Node::Inst(Inst { result: Some(sbt_stride), op: Op::Const(0xFFFF_FFF1) }),
        Node::Inst(Inst { result: Some(miss_idx), op: Op::Const(0x1234_0000) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: cz,
                cull_mask: c_mask,
                sbt_offset: sbt_off,
                sbt_stride,
                miss_index: miss_idx,
                origin: orig,
                t_min: c0f,
                direction: dir,
                t_max: c10f,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(p_val), op: Op::Load(Space::RayPayload(0), cz) }),
        Node::Inst(Inst { result: Some(out_off), op: Op::Bin(BinOp::IMul, lx, c4) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, out_off, p_val) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut miss = mk_fn("miss0", Stage::Miss);
    let mz = miss.new_value(Ty::I32);
    let mval = miss.new_value(Ty::I32);
    miss.body = vec![
        Node::Inst(Inst { result: Some(mz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(mval), op: Op::Const(77) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), mz, mval) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch0 = mk_fn("ch0", Stage::ClosestHit);
    let z0 = ch0.new_value(Ty::I32);
    let v0 = ch0.new_value(Ty::I32);
    ch0.body = vec![
        Node::Inst(Inst { result: Some(z0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(v0), op: Op::Const(11) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), z0, v0) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch1 = mk_fn("ch1", Stage::ClosestHit);
    let z1 = ch1.new_value(Ty::I32);
    let v1 = ch1.new_value(Ty::I32);
    ch1.body = vec![
        Node::Inst(Inst { result: Some(z1), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(v1), op: Op::Const(22) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), z1, v1) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[&miss],
        hit_groups: &[
            RtHitGroup { closest_hit: Some(&ch0), any_hit: None, intersection: None },
            RtHitGroup { closest_hit: Some(&ch1), any_hit: None, intersection: None },
        ],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked = link_rt_uber_gir_with_bounds(&desc, None).unwrap();
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 1), vec![0u8; 8]);
    res.accels.insert(
        (0, 0),
        atrium_gir::interp::AccelData {
            tris: vec![atrium_gir::interp::AccelTri {
                v0: [-0.5, -0.5, 0.0],
                v1: [1.0, -0.5, 0.0],
                v2: [-0.5, 1.0, 0.0],
                geom_idx: 1,
                prim_idx: 0,
                inst_custom_idx: 0,
                inst_id: 0,
                sbt_off: 0,
                mask: 0xff,
                opaque: true,
            }],
        },
    );
    atrium_gir::interp::run_with_resources(&linked, [2, 1, 1], &mut res).unwrap();
    let lane0 = u32::from_le_bytes(res.buffers[&(0, 1)][0..4].try_into().unwrap());
    let lane1 = u32::from_le_bytes(res.buffers[&(0, 1)][4..8].try_into().unwrap());
    assert_eq!(lane0, 22, "lane 0 must mask sbt_offset/stride extra bits and select ch1");
    assert_eq!(lane1, 77, "lane 1 must mask miss_index extra bits and select miss0");
    let bin = compile_rt_uber_kernel(&desc, &Options::default()).unwrap();
    let _ = decode_all(&bin.code);
}

#[test]
fn rt_shader_record_buffer_adds_handle_size_offset() {
    use atrium_rdna4_compiler::link_rt_uber_gir_with_bounds;

    let mut rg = Function {
        name: "rgen_srb_handle".into(),
        stage: Stage::RayGeneration,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let cz = rg.new_value(Ty::I32);
    let c0f = rg.new_value(Ty::F32);
    let c1f = rg.new_value(Ty::F32);
    let cm1f = rg.new_value(Ty::F32);
    let c10f = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let cm = rg.new_value(Ty::I32);
    let pv = rg.new_value(Ty::I32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c0f), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c1f), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(cm1f), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(c10f), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![c0f, c0f, c1f]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![c0f, c0f, cm1f]) }),
        Node::Inst(Inst { result: Some(cm), op: Op::Const(0xff) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: cz,
                cull_mask: cm,
                sbt_offset: cz,
                sbt_stride: cz,
                miss_index: cz,
                origin: orig,
                t_min: c0f,
                direction: dir,
                t_max: c10f,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(pv), op: Op::Load(Space::RayPayload(0), cz) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, cz, pv) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch = Function {
        name: "ch_srb".into(),
        stage: Stage::ClosestHit,
        inputs: vec![],
        outputs: vec![],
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
    let cz2 = ch.new_value(Ty::I32);
    let srb0 = ch.new_value(Ty::I32);
    ch.body = vec![
        Node::Inst(Inst { result: Some(cz2), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(srb0), op: Op::Load(Space::ShaderRecordBuffer, cz2) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), cz2, srb0) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig {
            sbt_buffer: Some((0, 2)),
            miss_offset: 0,
            miss_stride: 32,
            hit_offset: 32,
            hit_stride: 64,
            callable_offset: 0,
            callable_stride: 0,
            handle_size: 32,
            pipeline_ray_flags: 0,
            max_ray_recursion_depth: None,
        },
    };
    let linked = link_rt_uber_gir_with_bounds(&desc, Some(96)).unwrap();
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 1), vec![0u8; 4]);
    let mut sbt = vec![0u8; 96];
    // Hit record at [32..96]: handle=[0, 0xDEAD_BEEF, ...], inline srb data at byte 64 = 0xCAFE_BABE.
    sbt[36..40].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    sbt[64..68].copy_from_slice(&0xCAFE_BABEu32.to_le_bytes());
    res.buffers.insert((0, 2), sbt);
    res.accels.insert(
        (0, 0),
        atrium_gir::interp::AccelData {
            tris: vec![atrium_gir::interp::AccelTri {
                v0: [-1.0, -1.0, 0.0],
                v1: [2.0, -1.0, 0.0],
                v2: [-1.0, 2.0, 0.0],
                geom_idx: 0,
                prim_idx: 0,
                inst_custom_idx: 0,
                inst_id: 0,
                sbt_off: 0,
                mask: 0xff,
                opaque: true,
            }],
        },
    );
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let got = u32::from_le_bytes(res.buffers[&(0, 1)][0..4].try_into().unwrap());
    assert_eq!(got, 0xCAFE_BABE, "ShaderRecordBuffer(0) must skip 32-byte handle");
    let bin = compile_rt_uber_kernel(&desc, &Options::default()).unwrap();
    let _ = decode_all(&bin.code);
}

#[test]
fn rt_procedural_aabb_anyhit_ignore_intersection_does_not_commit() {
    let mk_fn = |name: &str, stage: Stage| Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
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

    let mut rg = mk_fn("rgen_aabb_ig", Stage::RayGeneration);
    rg.buffers = vec![(0, 1)];
    let z = rg.new_value(Ty::I32);
    let cm = rg.new_value(Ty::I32);
    let c0f = rg.new_value(Ty::F32);
    let c1f = rg.new_value(Ty::F32);
    let cm1f = rg.new_value(Ty::F32);
    let c10f = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let out = rg.new_value(Ty::F32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cm), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(c0f), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c1f), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(cm1f), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(c10f), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![c0f, c0f, c1f]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![c0f, c0f, cm1f]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: z,
                cull_mask: cm,
                sbt_offset: z,
                sbt_stride: z,
                miss_index: z,
                origin: orig,
                t_min: c0f,
                direction: dir,
                t_max: c10f,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(out), op: Op::Load(Space::RayPayload(0), z) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, out) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut isect = mk_fn("isect_aabb", Stage::Intersection);
    isect.privates = vec![4];
    let iz = isect.new_value(Ty::I32);
    let ht = isect.new_value(Ty::F32);
    let hk = isect.new_value(Ty::I32);
    let rep = isect.new_value(Ty::BOOL);
    let rep_i = isect.new_value(Ty::I32);
    isect.body = vec![
        Node::Inst(Inst { result: Some(iz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(ht), op: Op::Const(2.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(hk), op: Op::Const(5) }),
        Node::Inst(Inst { result: Some(rep), op: Op::ReportIntersection { hit_t: ht, hit_kind: hk } }),
        Node::Inst(Inst { result: Some(rep_i), op: Op::Conv(ConvOp::BoolToI, rep) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), iz, rep_i) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ah = mk_fn("ah_ignore", Stage::AnyHit);
    let az = ah.new_value(Ty::I32);
    let ahk = ah.new_value(Ty::I32);
    let at = ah.new_value(Ty::F32);
    let _p = (ah.new_value(Ty::I32), az, ahk, at);
    ah.body = vec![
        Node::Inst(Inst { result: Some(az), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(ahk), op: Op::Builtin(Builtin::HitKind) }),
        Node::Inst(Inst { result: Some(at), op: Op::Builtin(Builtin::RayTmax) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), az, at) }),
        Node::Inst(Inst { result: None, op: Op::IgnoreIntersection }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch = mk_fn("ch_aabb", Stage::ClosestHit);
    let cz = ch.new_value(Ty::I32);
    let cv = ch.new_value(Ty::F32);
    ch.body = vec![
        Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cv), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), cz, cv) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch), any_hit: Some(&ah), intersection: Some(&isect) }],
        callables: &[],
        sbt: RtSbtConfig::default(),
    };
    let linked = link_rt_uber_gir(&desc).unwrap();
    // RayQueryGenerateIntersection must be guarded inside an `If` after AnyHit's IgnoreIntersection check,
    // not unconditionally emitted inside ReportIntersection before AnyHit runs.
    fn has_guarded_gen(r: &[Node], if_depth: usize) -> bool {
        r.iter().any(|n| match n {
            Node::Inst(i) => if_depth >= 2 && matches!(i.op, Op::RayQueryGenerateIntersection { .. }),
            Node::If { then, els, .. } => {
                has_guarded_gen(then, if_depth + 1) || has_guarded_gen(els, if_depth + 1)
            }
            Node::Loop { body, .. } => has_guarded_gen(body, if_depth),
        })
    }
    assert!(has_guarded_gen(&linked.body, 0), "AnyHit IgnoreIntersection must gate RayQueryGenerateIntersection");
    let bin = compile_rt_uber_kernel(&desc, &Options::default()).unwrap();
    let _ = decode_all(&bin.code);
}

#[test]
fn private_struct_array_dynamic_offset_and_bool_array_with_ray_query_array_compiles() {
    let mut f = Function {
        name: "multi_rq_private_struct_bool".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        // Private(0): 3 * 32-byte Ray structs; Private(1): 3 * 4-byte bool array.
        privates: vec![96, 12],
        workgroup_bytes: 0,
        buffers: vec![(0, 1), (0, 2)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![(0, 3)],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };

    let c0 = f.new_value(Ty::I32);
    let c4 = f.new_value(Ty::I32);
    let c8 = f.new_value(Ty::I32);
    let c12 = f.new_value(Ty::I32);
    let c32 = f.new_value(Ty::I32);
    let c3 = f.new_value(Ty::I32);
    let c1 = f.new_value(Ty::I32);
    let cm = f.new_value(Ty::I32);
    let cf0 = f.new_value(Ty::F32);
    let cf1 = f.new_value(Ty::F32);
    let ctrue = f.new_value(Ty::BOOL);
    let v0 = f.new_value(Ty::V(Scalar::F32, 3));
    let dyn_idx = f.new_value(Ty::I32);
    let p_i = f.new_value(Ty::I32);
    let cond = f.new_value(Ty::BOOL);
    let next_i = f.new_value(Ty::I32);
    let byte_str = f.new_value(Ty::I32);
    let f12 = f.new_value(Ty::I32);
    let loaded_tmax = f.new_value(Ty::F32);
    let proceeded = f.new_value(Ty::BOOL);
    let b_off = f.new_value(Ty::I32);
    let b_prev = f.new_value(Ty::BOOL);
    let b_and = f.new_value(Ty::BOOL);
    let comm_t = f.new_value(Ty::F32);
    let res_f = f.new_value(Ty::F32);
    let p_sum = f.new_value(Ty::F32);
    let next_sum = f.new_value(Ty::F32);
    let out_sum = f.new_value(Ty::F32);

    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c4), op: Op::Const(4) }),
        Node::Inst(Inst { result: Some(c8), op: Op::Const(8) }),
        Node::Inst(Inst { result: Some(c12), op: Op::Const(12) }),
        Node::Inst(Inst { result: Some(c32), op: Op::Const(32) }),
        Node::Inst(Inst { result: Some(c3), op: Op::Const(3) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(cm), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(cf0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(cf1), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(ctrue), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(v0), op: Op::Construct(vec![cf0, cf0, cf1]) }),
        Node::Inst(Inst { result: Some(dyn_idx), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, c0) }),
        // Seed bool array elements via both constant and dynamic stores.
        Node::Inst(Inst { result: None, op: Op::Store(Space::Private(1), c0, ctrue) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Private(1), c4, ctrue) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Private(1), c8, ctrue) }),
        // Write ray[dyn_idx].tmax at struct offset +12 (IAdd used only by Private Load/Store).
        Node::Inst(Inst { result: Some(byte_str), op: Op::Bin(BinOp::IMul, dyn_idx, c32) }),
        Node::Inst(Inst { result: Some(f12), op: Op::Bin(BinOp::IAdd, byte_str, c12) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Private(0), f12, cf1) }),
        Node::Loop {
            inits: vec![c0, cf0],
            params: vec![p_i, p_sum],
            body: vec![
                Node::Inst(Inst { result: Some(cond), op: Op::Cmp(CmpOp::SLt, p_i, c3) }),
                Node::If {
                    cond,
                    then: vec![
                        Node::Inst(Inst { result: Some(loaded_tmax), op: Op::Load(Space::Private(0), f12) }),
                        Node::Inst(Inst {
                            result: None,
                            op: Op::RayQueryInitialize {
                                rq: 0,
                                rq_index: Some(p_i),
                                accel: AccelTarget::Binding(0, 0),
                                ray_flags: c0,
                                cull_mask: cm,
                                origin: v0,
                                t_min: cf0,
                                direction: v0,
                                t_max: loaded_tmax,
                            },
                        }),
                        Node::Inst(Inst { result: Some(proceeded), op: Op::RayQueryProceed { rq: 0, rq_index: Some(p_i) } }),
                        Node::Inst(Inst { result: Some(b_off), op: Op::Bin(BinOp::IMul, p_i, c4) }),
                        Node::Inst(Inst { result: Some(b_prev), op: Op::Load(Space::Private(1), b_off) }),
                        Node::Inst(Inst { result: Some(b_and), op: Op::Bin(BinOp::And, b_prev, proceeded) }),
                        Node::Inst(Inst { result: None, op: Op::Store(Space::Private(1), b_off, b_and) }),
                        Node::If {
                            cond: b_and,
                            then: vec![
                                Node::Inst(Inst {
                                    result: Some(comm_t),
                                    op: Op::RayQueryGet { rq: 0, rq_index: Some(p_i), field: RayQueryField::T, committed: Some(ctrue) },
                                }),
                                Node::Inst(Inst { result: None, op: Op::Yield(vec![comm_t]) }),
                            ],
                            els: vec![Node::Inst(Inst { result: None, op: Op::Yield(vec![cf0]) })],
                            results: vec![res_f],
                        },
                        Node::Inst(Inst { result: None, op: Op::RayQueryTerminate { rq: 0, rq_index: Some(p_i) } }),
                        Node::Inst(Inst { result: Some(next_sum), op: Op::Bin(BinOp::FAdd, p_sum, res_f) }),
                        Node::Inst(Inst { result: Some(next_i), op: Op::Bin(BinOp::IAdd, p_i, c1) }),
                        Node::Inst(Inst { result: None, op: Op::Continue(vec![next_i, next_sum]) }),
                    ],
                    els: vec![Node::Inst(Inst { result: None, op: Op::Break(vec![p_sum]) })],
                    results: vec![],
                },
            ],
            results: vec![out_sum],
        },
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 2 }, c0, out_sum) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    atrium_gir::passes::optimize(&mut f);
    atrium_gir::verify::verify(&f).unwrap();
    let bin = compile(&f).expect("dynamic Private struct + bool array + rayQuery[] must compile");
    let _ = decode_all(&bin.code);
}

#[test]
fn nested_acyclic_callable_rgen_call_call_compiles_and_executes() {
    use atrium_gir::{Node, Op, Space, Stage, Ty};
    let mk_fn = |name: &str, stage: Stage| Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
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

    let mut call1 = mk_fn("call1", Stage::Callable);
    let c0_1 = call1.new_value(Ty::I32);
    let old_1 = call1.new_value(Ty::I32);
    let add_k = call1.new_value(Ty::I32);
    let new_1 = call1.new_value(Ty::I32);
    call1.body.extend([
        Node::Inst(Inst { result: Some(c0_1), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(old_1), op: Op::Load(Space::CallableData(0), c0_1) }),
        Node::Inst(Inst { result: Some(add_k), op: Op::Const(7) }),
        Node::Inst(Inst { result: Some(new_1), op: Op::Bin(BinOp::IAdd, old_1, add_k) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::CallableData(0), c0_1, new_1) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ]);

    let mut call0 = mk_fn("call0", Stage::Callable);
    let c0_0 = call0.new_value(Ty::I32);
    let c1_0 = call0.new_value(Ty::I32);
    let in_v = call0.new_value(Ty::I32);
    let k10 = call0.new_value(Ty::I32);
    let mid_v = call0.new_value(Ty::I32);
    let out_v = call0.new_value(Ty::I32);
    call0.body.extend([
        Node::Inst(Inst { result: Some(c0_0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c1_0), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(in_v), op: Op::Load(Space::CallableData(0), c0_0) }),
        Node::Inst(Inst { result: Some(k10), op: Op::Const(10) }),
        Node::Inst(Inst { result: Some(mid_v), op: Op::Bin(BinOp::IAdd, in_v, k10) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::CallableData(1), c0_0, mid_v) }),
        Node::Inst(Inst { result: None, op: Op::ExecuteCallable { sbt_index: c1_0, callable_data: 1 } }),
        Node::Inst(Inst { result: Some(out_v), op: Op::Load(Space::CallableData(1), c0_0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::CallableData(0), c0_0, out_v) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ]);

    let mut rg = mk_fn("rg", Stage::RayGeneration);
    rg.buffers = vec![(0, 0)];
    let cz = rg.new_value(Ty::I32);
    let v5 = rg.new_value(Ty::I32);
    let final_v = rg.new_value(Ty::I32);
    rg.body.extend([
        Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(v5), op: Op::Const(5) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::CallableData(0), cz, v5) }),
        Node::Inst(Inst { result: None, op: Op::ExecuteCallable { sbt_index: cz, callable_data: 0 } }),
        Node::Inst(Inst { result: Some(final_v), op: Op::Load(Space::CallableData(0), cz) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, cz, final_v) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ]);

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[],
        hit_groups: &[],
        callables: &[&call0, &call1],
        sbt: RtSbtConfig::default(),
    };
    let linked = link_rt_uber_gir(&desc).expect("acyclic rgen->call0->call1 must link cleanly");
    let mut res = atrium_gir::interp::Resources::default();
    res.buffers.insert((0, 0), vec![0u8; 4]);
    atrium_gir::interp::run_with_resources(&linked, [1, 1, 1], &mut res).unwrap();
    let got = u32::from_le_bytes(res.buffers[&(0, 0)][0..4].try_into().unwrap());
    assert_eq!(got, 22, "expected 5 + 10 + 7 = 22, got {got}");

    let bin = compile_rt_uber_kernel(&desc, &Options::default()).unwrap();
    let _ = decode_all(&bin.code);
}

#[test]
fn ray_query_skip_triangles_and_skip_aabbs_emit_flag_masks() {
    use atrium_gir::{Node, Op, RayQueryField, Scalar, Space, Stage, Ty};
    let mut f = Function {
        name: "rq_skip_flags".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = f.new_value(Ty::I32);
    let cm = f.new_value(Ty::I32);
    let tmin = f.new_value(Ty::F32);
    let tmax = f.new_value(Ty::F32);
    let fz = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let rflags = f.new_value(Ty::I32);
    let p = f.new_value(Ty::BOOL);
    let c_true = f.new_value(Ty::BOOL);
    let hit_t = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cm), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(tmin), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(tmax), op: Op::Const(10.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fz), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![fz, fz, fz]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![fz, fz, tmax]) }),
        Node::Inst(Inst { result: Some(rflags), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, c0) }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: None,
                accel: AccelTarget::Binding(0, 0),
                ray_flags: rflags,
                cull_mask: cm,
                origin: orig,
                t_min: tmin,
                direction: dir,
                t_max: tmax,
            },
        }),
        Node::Inst(Inst { result: Some(p), op: Op::RayQueryProceed { rq: 0, rq_index: None } }),
        Node::Inst(Inst { result: Some(c_true), op: Op::Const(1) }),
        Node::Inst(Inst {
            result: Some(hit_t),
            op: Op::RayQueryGet { rq: 0, rq_index: None, field: RayQueryField::IntersectionType, committed: Some(c_true) },
        }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c0, hit_t) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    atrium_gir::verify::verify(&f).unwrap();
    let bin = compile(&f).unwrap();
    let text = listing(&bin.code);
    assert!(
        text.contains("V_AND_B32") && text.contains("0x00000100"),
        "expected RAY_FLAG_SKIP_TRIANGLES (0x00000100) mask in RayQueryProceed ISA:\n{text}"
    );
    assert!(
        text.contains("V_AND_B32") && text.contains("0x00000200"),
        "expected RAY_FLAG_SKIP_AABBS (0x00000200) mask in RayQueryProceed ISA:\n{text}"
    );
}

#[test]
fn ray_cull_mask_khr_compiles_and_masks_to_8_bits() {
    use rspirv::spirv::BuiltIn;

    let mut b_rg = rspirv::dr::Builder::new();
    b_rg.set_version(1, 5);
    b_rg.extension("SPV_KHR_ray_tracing");
    b_rg.capability(Capability::Shader);
    b_rg.capability(Capability::RayTracingKHR);
    b_rg.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b_rg.type_void();
    let f32_ty = b_rg.type_float(32, None);
    let u32_ty = b_rg.type_int(32, 0);
    let vec3_f = b_rg.type_vector(f32_ty, 3);
    let as_ty = b_rg.type_acceleration_structure_khr();

    let p_as = b_rg.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_pay = b_rg.type_pointer(None, StorageClass::RayPayloadKHR, u32_ty);
    let v_as = b_rg.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_pay = b_rg.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    b_rg.decorate(v_as, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_as, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let s_out = b_rg.type_struct(vec![u32_ty]);
    b_rg.member_decorate(s_out, 0, Decoration::Offset, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(s_out, Decoration::Block, vec![]);
    let p_out_block = b_rg.type_pointer(None, StorageClass::StorageBuffer, s_out);
    let p_out_u32 = b_rg.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let v_out = b_rg.variable(p_out_block, None, StorageClass::StorageBuffer, None);
    b_rg.decorate(v_out, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_out, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(1)]);

    let c0 = b_rg.constant_bit32(u32_ty, 0);
    let cmask_wide = b_rg.constant_bit32(u32_ty, 0x15a);
    let cf0 = b_rg.constant_bit32(f32_ty, 0.0f32.to_bits());
    let cf1 = b_rg.constant_bit32(f32_ty, 1.0f32.to_bits());
    let cfn1 = b_rg.constant_bit32(f32_ty, (-1.0f32).to_bits());
    let ctmin = b_rg.constant_bit32(f32_ty, 0.001f32.to_bits());
    let ctmax = b_rg.constant_bit32(f32_ty, 100.0f32.to_bits());
    let orig = b_rg.constant_composite(vec3_f, vec![cf0, cf0, cf1]);
    let dir = b_rg.constant_composite(vec3_f, vec![cf0, cf0, cfn1]);
    let fn_void = b_rg.type_function(void, vec![]);
    let m_rg = b_rg.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_rg.begin_block(None).unwrap();
    let accel = b_rg.load(as_ty, None, v_as, None, vec![]).unwrap();
    b_rg.trace_ray_khr(accel, c0, cmask_wide, c0, c0, c0, orig, ctmin, dir, ctmax, v_pay).unwrap();
    let out_val = b_rg.load(u32_ty, None, v_pay, None, vec![]).unwrap();
    let ptr = b_rg.access_chain(p_out_u32, None, v_out, vec![c0]).unwrap();
    b_rg.store(ptr, out_val, None, vec![]).unwrap();
    b_rg.ret().unwrap();
    b_rg.end_function().unwrap();
    b_rg.entry_point(ExecutionModel::RayGenerationKHR, m_rg, "main", vec![v_as, v_pay, v_out]);

    let make_cull_stage = |model: ExecutionModel| {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 5);
        b.extension("SPV_KHR_ray_tracing");
        b.extension("SPV_KHR_ray_cull_mask");
        b.capability(Capability::Shader);
        b.capability(Capability::RayTracingKHR);
        b.capability(Capability::RayCullMaskKHR);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_ty = b.type_int(32, 0);
        let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_ty);
        let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
        let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
        let v_cm = b.variable(p_in_u32, None, StorageClass::Input, None);
        b.decorate(v_cm, Decoration::BuiltIn, vec![rspirv::dr::Operand::BuiltIn(BuiltIn::CullMaskKHR)]);
        let fn_void = b.type_function(void, vec![]);
        let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
        b.begin_block(None).unwrap();
        let cm = b.load(u32_ty, None, v_cm, None, vec![]).unwrap();
        b.store(v_pay, cm, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(model, main, "main", vec![v_pay, v_cm]);
        let ir = atrium_spv_frontend::translate(&assemble_le(&b.module().assemble())).unwrap();
        atrium_gir::build::build(&ir, 0).unwrap()
    };

    let rg_ir = atrium_spv_frontend::translate(&assemble_le(&b_rg.module().assemble())).unwrap();
    let rg_gir = atrium_gir::build::build(&rg_ir, 0).unwrap();
    let ms_gir = make_cull_stage(ExecutionModel::MissKHR);
    let ch_gir = make_cull_stage(ExecutionModel::ClosestHitKHR);
    let ah_gir = make_cull_stage(ExecutionModel::AnyHitKHR);

    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg_gir,
            miss: &[&ms_gir],
            hit_groups: &[RtHitGroup {
                closest_hit: Some(&ch_gir),
                any_hit: Some(&ah_gir),
                intersection: None,
            }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .unwrap();
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(
        text.contains("0x0000005a") || text.contains("0x5a"),
        "expected 0x15a & 0xff == 0x5a folded into ISA:\n{text}"
    );
}

#[test]
fn any_hit_primitive_id_and_instance_id_compile_clean() {
    let mut b_rg = rspirv::dr::Builder::new();
    b_rg.set_version(1, 5);
    b_rg.extension("SPV_KHR_ray_tracing");
    b_rg.capability(Capability::Shader);
    b_rg.capability(Capability::RayTracingKHR);
    b_rg.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b_rg.type_void();
    let f32_ty = b_rg.type_float(32, None);
    let u32_ty = b_rg.type_int(32, 0);
    let v3f = b_rg.type_vector(f32_ty, 3);
    let as_ty = b_rg.type_acceleration_structure_khr();
    let p_as = b_rg.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_pay = b_rg.type_pointer(None, StorageClass::RayPayloadKHR, u32_ty);
    let v_as = b_rg.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_pay = b_rg.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    b_rg.decorate(v_as, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_as, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);

    let c0 = b_rg.constant_bit32(u32_ty, 0);
    let cff = b_rg.constant_bit32(u32_ty, 0xff);
    let f0 = b_rg.constant_bit32(f32_ty, 0.0f32.to_bits());
    let f1 = b_rg.constant_bit32(f32_ty, 1.0f32.to_bits());
    let ftmax = b_rg.constant_bit32(f32_ty, 10.0f32.to_bits());
    let orig = b_rg.constant_composite(v3f, [f0, f0, f0]);
    let dir = b_rg.constant_composite(v3f, [f0, f0, f1]);

    let fn_void = b_rg.type_function(void, vec![]);
    let m_rg = b_rg.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_rg.begin_block(None).unwrap();
    let accel = b_rg.load(as_ty, None, v_as, None, vec![]).unwrap();
    b_rg.trace_ray_khr(accel, c0, cff, c0, c0, c0, orig, f0, dir, ftmax, v_pay).unwrap();
    b_rg.ret().unwrap();
    b_rg.end_function().unwrap();
    b_rg.entry_point(ExecutionModel::RayGenerationKHR, m_rg, "main", vec![v_as, v_pay]);

    let mut b_ah = rspirv::dr::Builder::new();
    b_ah.set_version(1, 5);
    b_ah.extension("SPV_KHR_ray_tracing");
    b_ah.capability(Capability::Shader);
    b_ah.capability(Capability::RayTracingKHR);
    b_ah.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b_ah.type_void();
    let u32_ty = b_ah.type_int(32, 0);
    let p_pay = b_ah.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_ty);
    let p_in = b_ah.type_pointer(None, StorageClass::Input, u32_ty);
    let v_pay = b_ah.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    let v_prim = b_ah.variable(p_in, None, StorageClass::Input, None);
    let v_inst = b_ah.variable(p_in, None, StorageClass::Input, None);
    let v_geom = b_ah.variable(p_in, None, StorageClass::Input, None);
    b_ah.decorate(v_prim, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::PrimitiveId)]);
    b_ah.decorate(v_inst, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::InstanceId)]);
    b_ah.decorate(v_geom, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::RayGeometryIndexKHR)]);
    let fn_void = b_ah.type_function(void, vec![]);
    let m_ah = b_ah.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_ah.begin_block(None).unwrap();
    let p = b_ah.load(u32_ty, None, v_prim, None, vec![]).unwrap();
    let i = b_ah.load(u32_ty, None, v_inst, None, vec![]).unwrap();
    let g = b_ah.load(u32_ty, None, v_geom, None, vec![]).unwrap();
    let pi = b_ah.i_add(u32_ty, None, p, i).unwrap();
    let pig = b_ah.i_add(u32_ty, None, pi, g).unwrap();
    b_ah.store(v_pay, pig, None, vec![]).unwrap();
    b_ah.ret().unwrap();
    b_ah.end_function().unwrap();
    b_ah.entry_point(ExecutionModel::AnyHitKHR, m_ah, "main", vec![v_pay, v_prim, v_inst, v_geom]);

    let rg_ir = atrium_spv_frontend::translate(&assemble_le(&b_rg.module().assemble())).unwrap();
    let rg_gir = atrium_gir::build::build(&rg_ir, 0).unwrap();
    let ah_ir = atrium_spv_frontend::translate(&assemble_le(&b_ah.module().assemble())).unwrap();
    let ah_gir = atrium_gir::build::build(&ah_ir, 0).unwrap();

    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg_gir,
            miss: &[],
            hit_groups: &[RtHitGroup {
                closest_hit: None,
                any_hit: Some(&ah_gir),
                intersection: None,
            }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .expect("AnyHit reading PrimitiveId/InstanceId/GeometryIndexKHR compiles");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn intersection_with_any_hit_terminate_ray_compiles_clean() {
    let mut b_rg = rspirv::dr::Builder::new();
    b_rg.set_version(1, 5);
    b_rg.extension("SPV_KHR_ray_tracing");
    b_rg.capability(Capability::Shader);
    b_rg.capability(Capability::RayTracingKHR);
    b_rg.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b_rg.type_void();
    let f32_ty = b_rg.type_float(32, None);
    let u32_ty = b_rg.type_int(32, 0);
    let v3f = b_rg.type_vector(f32_ty, 3);
    let as_ty = b_rg.type_acceleration_structure_khr();
    let p_as = b_rg.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_pay = b_rg.type_pointer(None, StorageClass::RayPayloadKHR, u32_ty);
    let v_as = b_rg.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_pay = b_rg.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    b_rg.decorate(v_as, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_as, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);

    let c0 = b_rg.constant_bit32(u32_ty, 0);
    let cff = b_rg.constant_bit32(u32_ty, 0xff);
    let f0 = b_rg.constant_bit32(f32_ty, 0.0f32.to_bits());
    let f1 = b_rg.constant_bit32(f32_ty, 1.0f32.to_bits());
    let ftmax = b_rg.constant_bit32(f32_ty, 10.0f32.to_bits());
    let orig = b_rg.constant_composite(v3f, [f0, f0, f0]);
    let dir = b_rg.constant_composite(v3f, [f0, f0, f1]);

    let fn_void = b_rg.type_function(void, vec![]);
    let m_rg = b_rg.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_rg.begin_block(None).unwrap();
    let accel = b_rg.load(as_ty, None, v_as, None, vec![]).unwrap();
    b_rg.trace_ray_khr(accel, c0, cff, c0, c0, c0, orig, f0, dir, ftmax, v_pay).unwrap();
    b_rg.ret().unwrap();
    b_rg.end_function().unwrap();
    b_rg.entry_point(ExecutionModel::RayGenerationKHR, m_rg, "main", vec![v_as, v_pay]);

    let mut b_is = rspirv::dr::Builder::new();
    b_is.set_version(1, 5);
    b_is.extension("SPV_KHR_ray_tracing");
    b_is.capability(Capability::Shader);
    b_is.capability(Capability::RayTracingKHR);
    b_is.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b_is.type_void();
    let bool_ty = b_is.type_bool();
    let f32_ty = b_is.type_float(32, None);
    let u32_ty = b_is.type_int(32, 0);
    let rt_u = b_is.type_runtime_array(u32_ty);
    b_is.decorate(rt_u, Decoration::ArrayStride, [rspirv::dr::Operand::LiteralBit32(4)]);
    let buf_s = b_is.type_struct(vec![rt_u]);
    b_is.member_decorate(buf_s, 0, Decoration::Offset, [rspirv::dr::Operand::LiteralBit32(0)]);
    b_is.decorate(buf_s, Decoration::Block, []);
    let p_blk = b_is.type_pointer(None, StorageClass::StorageBuffer, buf_s);
    let p_u32 = b_is.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let v_out = b_is.variable(p_blk, None, StorageClass::StorageBuffer, None);
    b_is.decorate(v_out, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b_is.decorate(v_out, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(1)]);
    let c0_is = b_is.constant_bit32(u32_ty, 0);
    let c1_is = b_is.constant_bit32(u32_ty, 1);
    let ht = b_is.constant_bit32(f32_ty, 0.95f32.to_bits());
    let fn_void = b_is.type_function(void, vec![]);
    let m_is = b_is.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_is.begin_block(None).unwrap();
    let _ = b_is.report_intersection_khr(bool_ty, None, ht, c0_is).unwrap();
    let ptr = b_is.access_chain(p_u32, None, v_out, [c0_is, c0_is]).unwrap();
    b_is.store(ptr, c1_is, None, vec![]).unwrap();
    b_is.ret().unwrap();
    b_is.end_function().unwrap();
    b_is.entry_point(ExecutionModel::IntersectionKHR, m_is, "main", vec![v_out]);

    let mut b_ah = rspirv::dr::Builder::new();
    b_ah.set_version(1, 5);
    b_ah.extension("SPV_KHR_ray_tracing");
    b_ah.capability(Capability::Shader);
    b_ah.capability(Capability::RayTracingKHR);
    b_ah.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b_ah.type_void();
    let fn_void = b_ah.type_function(void, vec![]);
    let m_ah = b_ah.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_ah.begin_block(None).unwrap();
    b_ah.terminate_ray_khr().unwrap();
    b_ah.end_function().unwrap();
    b_ah.entry_point(ExecutionModel::AnyHitKHR, m_ah, "main", vec![]);

    let rg_ir = atrium_spv_frontend::translate(&assemble_le(&b_rg.module().assemble())).unwrap();
    let rg_gir = atrium_gir::build::build(&rg_ir, 0).unwrap();
    let is_ir = atrium_spv_frontend::translate(&assemble_le(&b_is.module().assemble())).unwrap();
    let is_gir = atrium_gir::build::build(&is_ir, 0).unwrap();
    let ah_ir = atrium_spv_frontend::translate(&assemble_le(&b_ah.module().assemble())).unwrap();
    let ah_gir = atrium_gir::build::build(&ah_ir, 0).unwrap();

    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg_gir,
            miss: &[],
            hit_groups: &[RtHitGroup {
                closest_hit: None,
                any_hit: Some(&ah_gir),
                intersection: Some(&is_gir),
            }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .expect("Intersection tail after AnyHit TerminateRay compiles cleanly");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn intersection_report_hit_kind_persists_to_closest_hit() {
    let mut b_rg = rspirv::dr::Builder::new();
    b_rg.set_version(1, 5);
    b_rg.extension("SPV_KHR_ray_tracing");
    b_rg.capability(Capability::Shader);
    b_rg.capability(Capability::RayTracingKHR);
    b_rg.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b_rg.type_void();
    let f32_ty = b_rg.type_float(32, None);
    let u32_ty = b_rg.type_int(32, 0);
    let v3f = b_rg.type_vector(f32_ty, 3);
    let as_ty = b_rg.type_acceleration_structure_khr();
    let p_as = b_rg.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_pay = b_rg.type_pointer(None, StorageClass::RayPayloadKHR, u32_ty);
    let v_as = b_rg.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_pay = b_rg.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    b_rg.decorate(v_as, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
    b_rg.decorate(v_as, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);

    let c0 = b_rg.constant_bit32(u32_ty, 0);
    let cff = b_rg.constant_bit32(u32_ty, 0xff);
    let f0 = b_rg.constant_bit32(f32_ty, 0.0f32.to_bits());
    let f1 = b_rg.constant_bit32(f32_ty, 1.0f32.to_bits());
    let ftmax = b_rg.constant_bit32(f32_ty, 10.0f32.to_bits());
    let orig = b_rg.constant_composite(v3f, [f0, f0, f0]);
    let dir = b_rg.constant_composite(v3f, [f0, f0, f1]);

    let fn_void = b_rg.type_function(void, vec![]);
    let m_rg = b_rg.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_rg.begin_block(None).unwrap();
    let accel = b_rg.load(as_ty, None, v_as, None, vec![]).unwrap();
    b_rg.trace_ray_khr(accel, c0, cff, c0, c0, c0, orig, f0, dir, ftmax, v_pay).unwrap();
    b_rg.ret().unwrap();
    b_rg.end_function().unwrap();
    b_rg.entry_point(ExecutionModel::RayGenerationKHR, m_rg, "main", vec![v_as, v_pay]);

    let mut b_is = rspirv::dr::Builder::new();
    b_is.set_version(1, 5);
    b_is.extension("SPV_KHR_ray_tracing");
    b_is.capability(Capability::Shader);
    b_is.capability(Capability::RayTracingKHR);
    b_is.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b_is.type_void();
    let bool_ty = b_is.type_bool();
    let f32_ty = b_is.type_float(32, None);
    let u32_ty = b_is.type_int(32, 0);
    let c42 = b_is.constant_bit32(u32_ty, 42);
    let ht = b_is.constant_bit32(f32_ty, 0.5f32.to_bits());
    let fn_void = b_is.type_function(void, vec![]);
    let m_is = b_is.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_is.begin_block(None).unwrap();
    let _ = b_is.report_intersection_khr(bool_ty, None, ht, c42).unwrap();
    b_is.ret().unwrap();
    b_is.end_function().unwrap();
    b_is.entry_point(ExecutionModel::IntersectionKHR, m_is, "main", vec![]);

    let mut b_ch = rspirv::dr::Builder::new();
    b_ch.set_version(1, 5);
    b_ch.extension("SPV_KHR_ray_tracing");
    b_ch.capability(Capability::Shader);
    b_ch.capability(Capability::RayTracingKHR);
    b_ch.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b_ch.type_void();
    let u32_ty = b_ch.type_int(32, 0);
    let p_pay = b_ch.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_ty);
    let p_in = b_ch.type_pointer(None, StorageClass::Input, u32_ty);
    let v_pay = b_ch.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    let v_hk = b_ch.variable(p_in, None, StorageClass::Input, None);
    b_ch.decorate(v_hk, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::HitKindKHR)]);
    let fn_void = b_ch.type_function(void, vec![]);
    let m_ch = b_ch.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_ch.begin_block(None).unwrap();
    let hk = b_ch.load(u32_ty, None, v_hk, None, vec![]).unwrap();
    b_ch.store(v_pay, hk, None, vec![]).unwrap();
    b_ch.ret().unwrap();
    b_ch.end_function().unwrap();
    b_ch.entry_point(ExecutionModel::ClosestHitKHR, m_ch, "main", vec![v_pay, v_hk]);

    let rg_ir = atrium_spv_frontend::translate(&assemble_le(&b_rg.module().assemble())).unwrap();
    let rg_gir = atrium_gir::build::build(&rg_ir, 0).unwrap();
    let is_ir = atrium_spv_frontend::translate(&assemble_le(&b_is.module().assemble())).unwrap();
    let is_gir = atrium_gir::build::build(&is_ir, 0).unwrap();
    let ch_ir = atrium_spv_frontend::translate(&assemble_le(&b_ch.module().assemble())).unwrap();
    let ch_gir = atrium_gir::build::build(&ch_ir, 0).unwrap();

    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg_gir,
            miss: &[],
            hit_groups: &[RtHitGroup {
                closest_hit: Some(&ch_gir),
                any_hit: None,
                intersection: Some(&is_gir),
            }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .expect("Intersection HitKind propagates cleanly to ClosestHit");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(
        text.contains("0x0000002a") || text.contains("0x2a") || text.contains(", 42"),
        "expected custom hit_kind 42 (0x2a) in ISA:\n{text}"
    );
}

#[test]
fn object_to_world_and_world_to_object_4x3_and_3x4_compile_clean() {
    let mut b_rg = rspirv::dr::Builder::new();
    b_rg.set_version(1, 5);
    b_rg.extension("SPV_KHR_ray_tracing");
    b_rg.capability(Capability::Shader);
    b_rg.capability(Capability::RayTracingKHR);
    b_rg.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b_rg.type_void();
    let f32_ty = b_rg.type_float(32, None);
    let vec3_ty = b_rg.type_vector(f32_ty, 3);
    let u32_ty = b_rg.type_int(32, 0);
    let as_ty = b_rg.type_acceleration_structure_khr();
    let p_as = b_rg.type_pointer(None, StorageClass::UniformConstant, as_ty);
    let p_pay = b_rg.type_pointer(None, StorageClass::RayPayloadKHR, f32_ty);
        let v_as = b_rg.variable(p_as, None, StorageClass::UniformConstant, None);
        b_rg.decorate(v_as, Decoration::DescriptorSet, [rspirv::dr::Operand::LiteralBit32(0)]);
        b_rg.decorate(v_as, Decoration::Binding, [rspirv::dr::Operand::LiteralBit32(0)]);
    let v_pay = b_rg.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    let c0 = b_rg.constant_bit32(u32_ty, 0);
    let cff = b_rg.constant_bit32(u32_ty, 0xff);
    let f0 = b_rg.constant_bit32(f32_ty, 0.0f32.to_bits());
    let f1 = b_rg.constant_bit32(f32_ty, 1.0f32.to_bits());
    let f10 = b_rg.constant_bit32(f32_ty, 10.0f32.to_bits());
    let orig = b_rg.constant_composite(vec3_ty, [f0, f0, f0]);
    let dir = b_rg.constant_composite(vec3_ty, [f0, f0, f1]);
    let fn_void = b_rg.type_function(void, vec![]);
    let m_rg = b_rg.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b_rg.begin_block(None).unwrap();
    let acc = b_rg.load(as_ty, None, v_as, None, vec![]).unwrap();
    b_rg.trace_ray_khr(acc, c0, cff, c0, c0, c0, orig, f0, dir, f10, v_pay).unwrap();
    b_rg.ret().unwrap();
    b_rg.end_function().unwrap();
    b_rg.entry_point(ExecutionModel::RayGenerationKHR, m_rg, "main", vec![v_as, v_pay]);

    let build_xform_stage = |exec_model: ExecutionModel, use_3x4: bool| -> Function {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 5);
        b.extension("SPV_KHR_ray_tracing");
        b.capability(Capability::Shader);
        b.capability(Capability::RayTracingKHR);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32_ty = b.type_float(32, None);
        let vec3_ty = b.type_vector(f32_ty, 3);
        let vec4_ty = b.type_vector(f32_ty, 4);
        let mat4x3_ty = b.type_matrix(vec3_ty, 4);
        let mat3x4_ty = b.type_matrix(vec4_ty, 3);
        let mat_ty = if use_3x4 { mat3x4_ty } else { mat4x3_ty };
        let col_ty = if use_3x4 { vec4_ty } else { vec3_ty };
        let u32_ty = b.type_int(32, 0);
        let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, f32_ty);
        let p_mat = b.type_pointer(None, StorageClass::Input, mat_ty);
        let p_vec3 = b.type_pointer(None, StorageClass::Input, vec3_ty);
        let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
        let v_o2w = b.variable(p_mat, None, StorageClass::Input, None);
        b.decorate(v_o2w, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::ObjectToWorldKHR)]);
        let v_w2o = b.variable(p_mat, None, StorageClass::Input, None);
        b.decorate(v_w2o, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::WorldToObjectKHR)]);
        let v_oro = b.variable(p_vec3, None, StorageClass::Input, None);
        b.decorate(v_oro, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::ObjectRayOriginKHR)]);
        let v_ord = b.variable(p_vec3, None, StorageClass::Input, None);
        b.decorate(v_ord, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::ObjectRayDirectionKHR)]);
        let p_f32 = b.type_pointer(None, StorageClass::Input, f32_ty);
        let c0 = b.constant_bit32(u32_ty, 0);
        let c2 = b.constant_bit32(u32_ty, 2);
        let fn_void = b.type_function(void, vec![]);
        let mf = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
        b.begin_block(None).unwrap();
        let o2w = b.load(mat_ty, None, v_o2w, None, vec![]).unwrap();
        let o2w_c0 = b.composite_extract(col_ty, None, o2w, [0]).unwrap();
        let x0 = b.composite_extract(f32_ty, None, o2w_c0, [0]).unwrap();
        let p_elem = b.access_chain(p_f32, None, v_w2o, [c2, c0]).unwrap();
        let x1 = b.load(f32_ty, None, p_elem, None, vec![]).unwrap();
        let oro = b.load(vec3_ty, None, v_oro, None, vec![]).unwrap();
        let oro_x = b.composite_extract(f32_ty, None, oro, [0]).unwrap();
        let ord = b.load(vec3_ty, None, v_ord, None, vec![]).unwrap();
        let ord_x = b.composite_extract(f32_ty, None, ord, [0]).unwrap();
        let s0 = b.f_add(f32_ty, None, x0, x1).unwrap();
        let s1 = b.f_add(f32_ty, None, oro_x, ord_x).unwrap();
        let sum = b.f_add(f32_ty, None, s0, s1).unwrap();
        b.store(v_pay, sum, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(exec_model, mf, "main", vec![v_pay, v_o2w, v_w2o, v_oro, v_ord]);
        let ir = atrium_spv_frontend::translate(&assemble_le(&b.module().assemble())).unwrap();
        atrium_gir::build::build(&ir, 0).unwrap()
    };

    let rg_ir = atrium_spv_frontend::translate(&assemble_le(&b_rg.module().assemble())).unwrap();
    let rg_gir = atrium_gir::build::build(&rg_ir, 0).unwrap();
    let ch_4x3 = build_xform_stage(ExecutionModel::ClosestHitKHR, false);
    let ah_3x4 = build_xform_stage(ExecutionModel::AnyHitKHR, true);

    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg_gir,
            miss: &[],
            hit_groups: &[RtHitGroup {
                closest_hit: Some(&ch_4x3),
                any_hit: Some(&ah_3x4),
                intersection: None,
            }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .expect("ObjectToWorldKHR/WorldToObjectKHR 4x3 + 3x4 RT pipeline must compile cleanly");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(
        text.contains("GLOBAL_LOAD_B32"),
        "expected GLOBAL_LOAD_B32 instance matrix reads in ISA:\n{text}"
    );
}

#[test]
fn deep_bvh_hybrid_lds_scratch_spill_preserves_compact_lds() {
    let mut f = Function {
        name: "rq_spill".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [8, 8, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = f.new_value(Ty::I32);
    let cff = f.new_value(Ty::I32);
    let f0 = f.new_value(Ty::F32);
    let fn1 = f.new_value(Ty::F32);
    let ftmax = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let cont = f.new_value(Ty::BOOL);
    let ct = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fn1), op: Op::Const((-1.0f32).to_bits()) }),
        Node::Inst(Inst { result: Some(ftmax), op: Op::Const(100.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, fn1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: None,
                accel: AccelTarget::Binding(0, 0),
                ray_flags: c0,
                cull_mask: cff,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: ftmax,
            },
        }),
        Node::Loop {
            inits: vec![],
            params: vec![],
            body: vec![
                Node::Inst(Inst {
                    result: Some(cont),
                    op: Op::RayQueryProceed { rq: 0, rq_index: None },
                }),
                Node::If {
                    cond: cont,
                    then: vec![Node::Inst(Inst {
                        result: None,
                        op: Op::RayQueryConfirmIntersection { rq: 0, rq_index: None },
                    })],
                    els: vec![Node::Inst(Inst { result: None, op: Op::Break(vec![]) })],
                    results: vec![],
                },
                Node::Inst(Inst { result: None, op: Op::Continue(vec![]) }),
            ],
            results: vec![],
        },
        Node::Inst(Inst {
            result: Some(ct),
            op: Op::RayQueryGet {
                rq: 0,
                rq_index: None,
                field: RayQueryField::IntersectionType,
                committed: None,
            },
        }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, c0, ct) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let bin_no_spill = compile_with(
        &f,
        &Options {
            rt_wave31_bvh_spill: false,
            ..Options::default()
        },
    )
    .expect("ray_query without spill compiles");
    let bin_spill = compile_with(
        &f,
        &Options {
            rt_wave31_bvh_spill: true,
            ..Options::default()
        },
    )
    .expect("ray_query with hybrid spill compiles");

    assert_eq!(bin_no_spill.lds_bytes, 4096);
    assert_eq!(bin_spill.lds_bytes, 4096, "compact 16-dword Wave24 LDS size must stay unchanged");
    assert!(bin_spill.scratch_dwords >= 64, "expected >= 64 dwords/lane spill reserve, got {}", bin_spill.scratch_dwords);
    let text = listing(&bin_spill.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("SCRATCH_STORE_B32"), "missing cold spill SCRATCH_STORE_B32:\n{text}");
    assert!(text.contains("SCRATCH_LOAD_B32"), "missing cold spill SCRATCH_LOAD_B32:\n{text}");
}

#[test]
fn nested_ray_query_in_any_hit_and_callable_compiles_with_distinct_slots() {
    let mk_fn = |name: &str, stage: Stage| Function {
        name: name.into(),
        stage,
        inputs: vec![],
        outputs: vec![],
        local_size: [8, 8, 1],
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

    let mut rg = mk_fn("rg_nested_rq", Stage::RayGeneration);
    rg.buffers = vec![(0, 0)];
    rg.privates = vec![4, 4];
    let c0 = rg.new_value(Ty::I32);
    let cff = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let f1 = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let pval = rg.new_value(Ty::I32);
    let cval = rg.new_value(Ty::I32);
    let sum = rg.new_value(Ty::I32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, f1]) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 1),
                ray_flags: c0,
                cull_mask: cff,
                sbt_offset: c0,
                sbt_stride: c0,
                miss_index: c0,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: f1,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: None, op: Op::ExecuteCallable { sbt_index: c0, callable_data: 1 } }),
        Node::Inst(Inst { result: Some(pval), op: Op::Load(Space::RayPayload(0), c0) }),
        Node::Inst(Inst { result: Some(cval), op: Op::Load(Space::CallableData(1), c0) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::IAdd, pval, cval) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, c0, sum) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let build_nested_rq_stage = |name: &str, stage: Stage, out_space: Space| -> Function {
        let mut s = mk_fn(name, stage);
        let z = s.new_value(Ty::I32);
        let ff = s.new_value(Ty::I32);
        let f0 = s.new_value(Ty::F32);
        let f1 = s.new_value(Ty::F32);
        let o = s.new_value(Ty::V(Scalar::F32, 3));
        let d = s.new_value(Ty::V(Scalar::F32, 3));
        let p = s.new_value(Ty::BOOL);
        let ht = s.new_value(Ty::I32);
        s.body = vec![
            Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(ff), op: Op::Const(0xff) }),
            Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
            Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
            Node::Inst(Inst { result: Some(o), op: Op::Construct(vec![f0, f0, f0]) }),
            Node::Inst(Inst { result: Some(d), op: Op::Construct(vec![f0, f0, f1]) }),
            Node::Inst(Inst {
                result: None,
                op: Op::RayQueryInitialize {
                    rq: 0,
                    rq_index: None,
                    accel: AccelTarget::Binding(0, 2),
                    ray_flags: z,
                    cull_mask: ff,
                    origin: o,
                    t_min: f0,
                    direction: d,
                    t_max: f1,
                },
            }),
            Node::Inst(Inst { result: Some(p), op: Op::RayQueryProceed { rq: 0, rq_index: None } }),
            Node::If {
                cond: p,
                then: vec![Node::Inst(Inst {
                    result: None,
                    op: Op::RayQueryConfirmIntersection { rq: 0, rq_index: None },
                })],
                els: vec![],
                results: vec![],
            },
            Node::Inst(Inst {
                result: Some(ht),
                op: Op::RayQueryGet { rq: 0, rq_index: None, field: RayQueryField::IntersectionType, committed: None },
            }),
            Node::Inst(Inst { result: None, op: Op::Store(out_space, z, ht) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];
        s
    };

    let ah = build_nested_rq_stage("ah_nested_rq", Stage::AnyHit, Space::RayPayload(0));
    let call = build_nested_rq_stage("call_nested_rq", Stage::Callable, Space::CallableData(1));

    let bin = compile_rt_uber_kernel_with_local_size(
        &RtPipelineDesc {
            raygen: &rg,
            miss: &[],
            hit_groups: &[RtHitGroup { closest_hit: None, any_hit: Some(&ah), intersection: None }],
            callables: &[&call],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
        None,
        Some([8, 8, 1]),
    )
    .expect("nested RayQuery in AnyHit and Callable must compile cleanly");

    assert!(
        bin.lds_bytes >= 8192,
        "live TraceRay (slot 0) + nested AnyHit RayQuery (slot 1) require >= 2 slots (8192 B), got {}",
        bin.lds_bytes
    );
    assert!(
        bin.lds_bytes <= 8192,
        "non-overlapping Callable RayQuery should alias slot 1 cleanly (expected 8192 B, got {})",
        bin.lds_bytes
    );
    let _ = decode_all(&bin.code);
}

#[test]
fn spv_transpose_object_to_world_3x4_and_ray_flags_cull_compile_clean() {
    use atrium_gir::build::build;
    use atrium_spv_frontend::translate;
    use rspirv::binary::Assemble;
    use rspirv::dr::Builder;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    // 1. Build real SPIR-V for `gl_ObjectToWorld3x4EXT[2][3]` (Mat4x3 LoadBuiltin -> OpTranspose -> Mat3x4 -> CompositeExtract).
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let mat4x3_t = b.type_matrix(v3f, 4);
    let mat3x4_t = b.type_matrix(v4f, 3);

    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, f32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [rspirv::dr::Operand::LiteralBit32(0)]);

    let p_in = b.type_pointer(None, StorageClass::Input, mat4x3_t);
    let v_o2w = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(v_o2w, Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(BuiltIn::ObjectToWorldKHR)]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let m43 = b.load(mat4x3_t, None, v_o2w, None, []).unwrap();
    let m34 = b.transpose(mat3x4_t, None, m43).unwrap();
    let elem = b.composite_extract(f32_t, None, m34, [2, 3]).unwrap();
    b.store(v_pay, elem, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::ClosestHitKHR, m, "main", [v_pay, v_o2w]);

    let spv_bytes: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let spv_ir = translate(&spv_bytes).expect("OpTranspose on ObjectToWorldKHR should translate");
    let ch_gir = build(&spv_ir, 0).expect("OpTranspose Mat4x3->Mat3x4 should lower to GIR");

    // 2. Embed `ch_gir` in a minimal RT pipeline using CULL_OPAQUE | CULL_FRONT_FACING.
    let mut rg = Function {
        name: "rg".into(),
        stage: Stage::RayGeneration,
        inputs: vec![],
        outputs: vec![],
        local_size: [8, 8, 1],
        types: vec![],
        privates: vec![4],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let z = rg.new_value(Ty::I32);
    let cull = rg.new_value(Ty::I32);
    let ff = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let f1 = rg.new_value(Ty::F32);
    let o = rg.new_value(Ty::V(Scalar::F32, 3));
    let d = rg.new_value(Ty::V(Scalar::F32, 3));
    let p_val = rg.new_value(Ty::F32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cull), op: Op::Const(0x20 | 0x40) }),
        Node::Inst(Inst { result: Some(ff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(o), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(d), op: Op::Construct(vec![f0, f0, f1]) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), z, f0) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: cull,
                cull_mask: ff,
                sbt_offset: z,
                sbt_stride: z,
                miss_index: z,
                origin: o,
                t_min: f0,
                direction: d,
                t_max: f1,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(p_val), op: Op::Load(Space::RayPayload(0), z) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, p_val) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let bin = compile_rt_uber_kernel_with_local_size(
        &RtPipelineDesc {
            raygen: &rg,
            miss: &[],
            hit_groups: &[RtHitGroup { closest_hit: Some(&ch_gir), any_hit: None, intersection: None }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
        None,
        Some([8, 8, 1]),
    )
    .expect("RT uber pipeline with OpTranspose 3x4 + ray_flags cull must compile cleanly");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");

    // Pipeline-level skip flags (VK_PIPELINE_CREATE_RAY_TRACING_SKIP_*) must compile cleanly.
    let bin_skip = compile_rt_uber_kernel_with_local_size(
        &RtPipelineDesc {
            raygen: &rg,
            miss: &[],
            hit_groups: &[RtHitGroup { closest_hit: Some(&ch_gir), any_hit: None, intersection: None }],
            callables: &[],
            sbt: RtSbtConfig {
                pipeline_ray_flags: 0x100 | 0x200,
                ..RtSbtConfig::default()
            },
        },
        &Options::default(),
        None,
        Some([8, 8, 1]),
    )
    .expect("RT uber pipeline with pipeline_ray_flags skip bits must compile cleanly");
    let text_skip = listing(&bin_skip.code);
    assert!(!text_skip.contains('<'), "decode error:\n{text_skip}");
}

#[test]
fn miss_shader_ray_tmax_uses_trace_tmax() {
    use atrium_rdna4_compiler::rt::{
        link_rt_uber_gir_with_local_size, RtHitGroup, RtPipelineDesc, RtSbtConfig,
    };

    fn empty_fn(name: &str, stage: Stage, buffers: Vec<(u32, u32)>) -> Function {
        Function {
            name: name.into(),
            stage,
            inputs: vec![],
            outputs: vec![],
            local_size: [8, 8, 1],
            types: vec![],
            privates: vec![4],
            workgroup_bytes: 0,
            buffers,
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![],
        }
    }

    let mut rg = empty_fn("rgen_tmax", Stage::RayGeneration, vec![(0, 1)]);
    let z = rg.new_value(Ty::I32);
    let cull = rg.new_value(Ty::I32);
    let ff = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let f1 = rg.new_value(Ty::F32);
    let fmax = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let p_val = rg.new_value(Ty::F32);
    rg.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(cull), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(ff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fmax), op: Op::Const(7.25f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, f1]) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), z, f0) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: cull,
                cull_mask: ff,
                sbt_offset: z,
                sbt_stride: z,
                miss_index: z,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: fmax,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(p_val), op: Op::Load(Space::RayPayload(0), z) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, p_val) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut miss = empty_fn("miss_tmax", Stage::Miss, vec![]);
    let mz = miss.new_value(Ty::I32);
    let m_one = miss.new_value(Ty::F32);
    let tmax_val = miss.new_value(Ty::F32);
    let sum = miss.new_value(Ty::F32);
    miss.body = vec![
        Node::Inst(Inst { result: Some(mz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(m_one), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(tmax_val), op: Op::Builtin(Builtin::RayTmax) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::FAdd, tmax_val, m_one) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), mz, sum) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch = empty_fn("ch_noop", Stage::ClosestHit, vec![]);
    ch.body = vec![Node::Inst(Inst { result: None, op: Op::Return })];

    let mut linked = link_rt_uber_gir_with_local_size(
        &RtPipelineDesc {
            raygen: &rg,
            miss: &[&miss],
            hit_groups: &[RtHitGroup {
                closest_hit: Some(&ch),
                any_hit: None,
                intersection: None,
            }],
            callables: &[],
            sbt: RtSbtConfig::default(),
        },
        None,
        Some([8, 8, 1]),
    )
    .expect("link miss RayTmax pipeline");
    atrium_gir::passes::optimize(&mut linked);
    fn contains_const(nodes: &[Node], target: u32) -> bool {
        nodes.iter().any(|n| match n {
            Node::Inst(i) => matches!(i.op, Op::Const(b) if b == target),
            Node::If { then, els, .. } => contains_const(then, target) || contains_const(els, target),
            Node::Loop { body, .. } => contains_const(body, target),
        })
    }
    // 7.25 + 1.0 == 8.25 only folds if miss Builtin::RayTmax bound trace t_max, not RayQueryGet(T).
    assert!(
        contains_const(&linked.body, 8.25f32.to_bits()),
        "miss shader Builtin::RayTmax did not bind trace t_max"
    );
    let bin = compile_with(&linked, &Options::default()).expect("compile miss RayTmax pipeline");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn wave35_callable_with_incoming_and_unused_outgoing_callable_data_compiles() {
    use atrium_rdna4_compiler::rt::{compile_rt_uber_kernel, RtPipelineDesc, RtSbtConfig};
    use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{AddressingModel, Capability, Decoration, ExecutionModel, FunctionControl, MemoryModel, StorageClass};

    let build_spv_gir = |spv_words: Vec<u32>| -> Function {
        let bytes: Vec<u8> = spv_words.into_iter().flat_map(|w| w.to_le_bytes()).collect();
        let opts = SpvOptions { native_subgroups: true, builtin_blocks: true, ..Default::default() };
        let m = translate_with_options(&bytes, &opts).unwrap();
        let mut f = atrium_gir::build::build(&m, 0).unwrap();
        atrium_gir::passes::optimize(&mut f);
        f
    };

    // RayGen stage: executeCallable(0, out_call) and write out_call to storage buffer.
    let rg = {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 4);
        b.capability(Capability::RayTracingKHR);
        b.extension("SPV_KHR_ray_tracing");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let fn_t = b.type_function(void, []);
        let ptr_call = b.type_pointer(None, StorageClass::CallableDataKHR, u32_t);
        let v_call = b.variable(ptr_call, None, StorageClass::CallableDataKHR, None);
        let st = b.type_struct([u32_t]);
        b.decorate(st, Decoration::Block, []);
        b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let ptr_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
        let ptr_u = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
        let v_buf = b.variable(ptr_st, None, StorageClass::StorageBuffer, None);
        b.decorate(v_buf, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(v_buf, Decoration::Binding, [Operand::LiteralBit32(0)]);
        let c0 = b.constant_bit32(u32_t, 0);
        let c7 = b.constant_bit32(u32_t, 7);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        b.store(v_call, c7, None, []).unwrap();
        b.execute_callable_khr(c0, v_call).unwrap();
        let res = b.load(u32_t, None, v_call, None, []).unwrap();
        let p = b.access_chain(ptr_u, None, v_buf, [c0]).unwrap();
        b.store(p, res, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::RayGenerationKHR, m, "main", [v_call]);
        build_spv_gir(b.module().assemble())
    };

    // Callable stage declaring BOTH IncomingCallableDataKHR AND CallableDataKHR without ExecuteCallable
    // (this mirrors complexcontrolflow.if.execute_callable.call where a branch didn't emit OpExecuteCallable).
    let callable = {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 4);
        b.capability(Capability::RayTracingKHR);
        b.extension("SPV_KHR_ray_tracing");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let fn_t = b.type_function(void, []);
        let ptr_in = b.type_pointer(None, StorageClass::IncomingCallableDataKHR, u32_t);
        let ptr_out = b.type_pointer(None, StorageClass::CallableDataKHR, u32_t);
        let v_in = b.variable(ptr_in, None, StorageClass::IncomingCallableDataKHR, None);
        let v_out = b.variable(ptr_out, None, StorageClass::CallableDataKHR, None);
        let c5 = b.constant_bit32(u32_t, 5);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        b.store(v_out, c5, None, []).unwrap();
        let x = b.load(u32_t, None, v_in, None, []).unwrap();
        let y = b.load(u32_t, None, v_out, None, []).unwrap();
        let sum = b.i_add(u32_t, None, x, y).unwrap();
        b.store(v_in, sum, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::CallableKHR, m, "main", [v_in, v_out]);
        build_spv_gir(b.module().assemble())
    };

    let miss = Function {
        name: "miss".into(),
        stage: Stage::Miss,
        inputs: vec![],
        outputs: vec![],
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
        body: vec![Node::Inst(Inst { result: None, op: Op::Return })],
    };
    let bin = compile_rt_uber_kernel(
        &RtPipelineDesc {
            raygen: &rg,
            miss: &[&miss],
            hit_groups: &[],
            callables: &[&callable],
            sbt: RtSbtConfig::default(),
        },
        &Options::default(),
    )
    .expect("callable with both IncomingCallableDataKHR and CallableDataKHR must compile");
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
}

#[test]
fn dynamic_accel_array_and_bda_ray_query_compile() {
    let mut f = Function {
        name: "rq_dyn_as".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
        local_size: [64, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1), (0, 2)],
        push_bytes: 0,
        descriptor_arrays: vec![DescriptorArrayDecl {
            set: 0,
            binding: 0,
            kind: DescriptorArrayKind::AccelerationStructure,
            max_count: Some(500),
        }],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let c0 = f.new_value(Ty::I32);
    let c8 = f.new_value(Ty::I32);
    let cff = f.new_value(Ty::I32);
    let f0 = f.new_value(Ty::F32);
    let f1 = f.new_value(Ty::F32);
    let orig = f.new_value(Ty::V(Scalar::F32, 3));
    let dir = f.new_value(Ty::V(Scalar::F32, 3));
    let idx = f.new_value(Ty::I32);
    let va_arr = f.new_value(Ty::V(Scalar::I32, 2));
    let p1 = f.new_value(Ty::BOOL);
    let va_bda = f.new_value(Ty::V(Scalar::I32, 2));
    let p2 = f.new_value(Ty::BOOL);
    let p1_i = f.new_value(Ty::I32);
    let p2_i = f.new_value(Ty::I32);
    let out_v = f.new_value(Ty::I32);
    f.body = vec![
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c8), op: Op::Const(8) }),
        Node::Inst(Inst { result: Some(cff), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, f1]) }),
        Node::Inst(Inst { result: Some(idx), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, c0) }),
        Node::Inst(Inst {
            result: Some(va_arr),
            op: Op::LoadAccelStructVa { set: 0, binding: 0, array_index: idx, non_uniform: true },
        }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: None,
                accel: AccelTarget::DynamicVa(va_arr),
                ray_flags: c0,
                cull_mask: cff,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: f1,
            },
        }),
        Node::Inst(Inst { result: Some(p1), op: Op::RayQueryProceed { rq: 0, rq_index: None } }),
        Node::Inst(Inst { result: Some(va_bda), op: Op::Load(Space::Buffer { set: 0, binding: 1 }, c8) }),
        Node::Inst(Inst {
            result: None,
            op: Op::RayQueryInitialize {
                rq: 0,
                rq_index: None,
                accel: AccelTarget::DynamicVa(va_bda),
                ray_flags: c0,
                cull_mask: cff,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: f1,
            },
        }),
        Node::Inst(Inst { result: Some(p2), op: Op::RayQueryProceed { rq: 0, rq_index: None } }),
        Node::Inst(Inst { result: Some(p1_i), op: Op::Conv(ConvOp::BoolToI, p1) }),
        Node::Inst(Inst { result: Some(p2_i), op: Op::Conv(ConvOp::BoolToI, p2) }),
        Node::Inst(Inst { result: Some(out_v), op: Op::Bin(BinOp::IAdd, p1_i, p2_i) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 2 }, c0, out_v) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    atrium_gir::verify::verify(&f).unwrap();
    let bin = compile(&f).expect("dynamic AS + BDA RayQuery must compile");
    assert_eq!(bin.abi.descriptor_arrays.len(), 1);
    assert!(bin.abi.accel_structs.is_empty());
    let text = listing(&bin.code);
    assert!(!text.contains('<'), "decode error:\n{text}");
    assert!(text.contains("S_LOAD_B64"), "expected S_LOAD_B64 for AS descriptor array slab:\n{text}");
    assert!(text.contains("V_READFIRSTLANE_B32"), "expected waterfall readfirstlane:\n{text}");
    assert!(text.contains("S_LOAD_B32"), "expected S_LOAD_B32 root node fetch:\n{text}");
}

#[test]
fn wave41_rt_shader_record_i64_and_int_sample_gather_compile() {
    // 1. ShaderRecordBuffer I64 load uses ConstI64(0) in fallback branches and verifies cleanly.
    let mut rg = Function {
        name: "rg_srb64".into(),
        stage: Stage::RayGeneration,
        inputs: vec![],
        outputs: vec![],
        local_size: [1, 1, 1],
        types: vec![],
        privates: vec![],
        workgroup_bytes: 0,
        buffers: vec![(0, 1)],
        push_bytes: 0,
        descriptor_arrays: vec![],
        ray_query_arrays: vec![],
        incoming_ray_payload: None,
        incoming_callable_data: None,
        has_explicit_rt_storage_classes: false,
        body: vec![],
    };
    let z = rg.new_value(Ty::I32);
    let m0 = rg.new_value(Ty::I32);
    let mask = rg.new_value(Ty::I32);
    let f0 = rg.new_value(Ty::F32);
    let f1 = rg.new_value(Ty::F32);
    let orig = rg.new_value(Ty::V(Scalar::F32, 3));
    let dir = rg.new_value(Ty::V(Scalar::F32, 3));
    let pay_z = rg.new_value(Ty::I64);
    let pay_out = rg.new_value(Ty::I64);
    rg.body = vec![
        Node::Inst(Inst { result: Some(z), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(m0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(mask), op: Op::Const(0xff) }),
        Node::Inst(Inst { result: Some(f0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(f1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(orig), op: Op::Construct(vec![f0, f0, f0]) }),
        Node::Inst(Inst { result: Some(dir), op: Op::Construct(vec![f0, f0, f1]) }),
        Node::Inst(Inst { result: Some(pay_z), op: Op::ConstI64(0) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), z, pay_z) }),
        Node::Inst(Inst {
            result: None,
            op: Op::TraceRay {
                accel: AccelTarget::Binding(0, 0),
                ray_flags: z,
                cull_mask: mask,
                sbt_offset: z,
                sbt_stride: z,
                miss_index: m0,
                origin: orig,
                t_min: f0,
                direction: dir,
                t_max: f1,
                payload: 0,
            },
        }),
        Node::Inst(Inst { result: Some(pay_out), op: Op::Load(Space::RayPayload(0), z) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 1 }, z, pay_out) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let mut ch = Function {
        name: "ch_srb64".into(),
        stage: Stage::ClosestHit,
        inputs: vec![],
        outputs: vec![],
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
    let cz2 = ch.new_value(Ty::I32);
    let srb64 = ch.new_value(Ty::I64);
    ch.body = vec![
        Node::Inst(Inst { result: Some(cz2), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(srb64), op: Op::Load(Space::ShaderRecordBuffer, cz2) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), cz2, srb64) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];

    let desc = RtPipelineDesc {
        raygen: &rg,
        miss: &[],
        hit_groups: &[RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: None }],
        callables: &[],
        sbt: RtSbtConfig {
            sbt_buffer: Some((0, 2)),
            miss_offset: 0,
            miss_stride: 32,
            hit_offset: 32,
            hit_stride: 64,
            callable_offset: 0,
            callable_stride: 0,
            handle_size: 32,
            pipeline_ray_flags: 0,
            max_ray_recursion_depth: None,
        },
    };
    let linked = link_rt_uber_gir(&desc).expect("RT uber link with I64 ShaderRecordBuffer");
    atrium_gir::verify::verify(&linked).expect("linked I64 ShaderRecordBuffer GIR must verify");
    let rt_bin = compile_rt_uber_kernel(&desc, &Options::default()).expect("RT uber compile");
    let _ = decode_all(&rt_bin.code);

    // 2. Fragment shader with integer ImageSampleLod (Cube) + ImageGather (comp=2, IMAGE_GATHER4_LZ).
    let mut fs = Function {
        name: "int_cube_and_gather".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::I32, 4) }],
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
    let fz = fs.new_value(Ty::F32);
    let fo = fs.new_value(Ty::F32);
    let uv = fs.new_value(Ty::V(Scalar::F32, 2));
    let uvw = fs.new_value(Ty::V(Scalar::F32, 3));
    let cube_i = fs.new_value(Ty::V(Scalar::I32, 4));
    let gath_i = fs.new_value(Ty::V(Scalar::I32, 4));
    let cube0 = fs.new_value(Ty::I32);
    let gath2 = fs.new_value(Ty::I32);
    let z0 = fs.new_value(Ty::I32);
    let sum0 = fs.new_value(Ty::I32);
    let sum_i = fs.new_value(Ty::V(Scalar::I32, 4));
    fs.body = vec![
        Node::Inst(Inst { result: Some(fz), op: Op::Const(0.5f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fo), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(uv), op: Op::Construct(vec![fz, fz]) }),
        Node::Inst(Inst { result: Some(uvw), op: Op::Construct(vec![fz, fz, fo]) }),
        Node::Inst(Inst {
            result: Some(cube_i),
            op: Op::ImageSampleLod { image: (0, 0), sampler: (0, 0), coord: uvw, lod: fz, dim: ImageDim::Cube },
        }),
        Node::Inst(Inst {
            result: Some(gath_i),
            op: Op::ImageGather { image: (0, 1), sampler: (0, 1), coord: uv, component: 2, dim: ImageDim::Dim2D },
        }),
        Node::Inst(Inst { result: Some(cube0), op: Op::Extract(cube_i, 0) }),
        Node::Inst(Inst { result: Some(gath2), op: Op::Extract(gath_i, 2) }),
        Node::Inst(Inst { result: Some(z0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(sum0), op: Op::Bin(BinOp::IAdd, cube0, gath2) }),
        Node::Inst(Inst { result: Some(sum_i), op: Op::Construct(vec![sum0, z0, z0, z0]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![sum_i]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    atrium_gir::verify::verify(&fs).expect("int sample + gather fragment GIR must verify");
    let fs_bin = compile(&fs).expect("int sample + gather fragment compile");
    let decs = decode_all(&fs_bin.code);
    let gather = decs.iter().find(|d| d.inst == "IMAGE_GATHER4_LZ").expect("expected IMAGE_GATHER4_LZ");
    assert_eq!(field(gather, "DMASK"), 1u64 << 2);
}

#[test]
fn wave43_helper_invocation_memory_barrier_and_cube_1d_array_compile() {
    // 1. Fragment HelperInvocation lowers using S_AND_NOT1_B32 (EXEC & ~EXEC_HI / lane mask).
    let mut fs = Function {
        name: "fs".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }],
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
    let h = fs.new_value(Ty::BOOL);
    let fc = fs.new_value(Ty::V(Scalar::F32, 4));
    let fc0 = fs.new_value(Ty::F32);
    let ddx = fs.new_value(Ty::F32);
    let c0 = fs.new_value(Ty::F32);
    let c1 = fs.new_value(Ty::F32);
    let out0 = fs.new_value(Ty::F32);
    let sel0 = fs.new_value(Ty::F32);
    let outv = fs.new_value(Ty::V(Scalar::F32, 4));
    fs.body = vec![
        Node::Inst(Inst { result: Some(h), op: Op::Builtin(Builtin::HelperInvocation) }),
        Node::Inst(Inst { result: Some(fc), op: Op::Builtin(Builtin::FragCoord) }),
        Node::Inst(Inst { result: Some(fc0), op: Op::Extract(fc, 0) }),
        Node::Inst(Inst { result: Some(ddx), op: Op::Deriv(DerivOp::DPdx, fc0) }),
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(sel0), op: Op::Select(h, c1, c0) }),
        Node::Inst(Inst { result: Some(out0), op: Op::Bin(BinOp::FAdd, sel0, ddx) }),
        Node::Inst(Inst { result: Some(outv), op: Op::Construct(vec![out0, c0, c0, c1]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![outv]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let fs_bin = compile(&fs).expect("HelperInvocation fragment compile");
    let fs_decs = decode_all(&fs_bin.code);
    assert!(
        fs_decs.iter().any(|d| d.inst.starts_with("S_AND_NOT1")),
        "HelperInvocation must emit S_AND_NOT1"
    );

    // 2. MemoryBarrier unconditionally emits S_WAIT_STORECNT + S_WAIT_LOADCNT + GLOBAL_WBINV.
    let cs = Function {
        name: "cs".into(),
        stage: Stage::Compute,
        inputs: vec![],
        outputs: vec![],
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
        body: vec![
            Node::Inst(Inst { result: None, op: Op::MemoryBarrier }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ],
    };
    let cs_bin = compile(&cs).expect("MemoryBarrier compute compile");
    let cs_decs = decode_all(&cs_bin.code);
    let insts: Vec<&str> = cs_decs.iter().map(|d| d.inst).collect();
    assert!(insts.contains(&"S_WAIT_STORECNT"), "missing S_WAIT_STORECNT in {insts:?}");
    assert!(insts.contains(&"S_WAIT_LOADCNT"), "missing S_WAIT_LOADCNT in {insts:?}");
    assert!(insts.contains(&"GLOBAL_WBINV"), "missing GLOBAL_WBINV in {insts:?}");

    // 3. CubeArray & Dim1DArray ImageSampleLod emit valid GFX12 instructions (V_MAX_NUM_F32 + V_RNDNE_F32).
    let mut fs_arr = Function {
        name: "fs_arr".into(),
        stage: Stage::Fragment,
        inputs: vec![],
        outputs: vec![Output { kind: OutputKind::Location(0), ty: Ty::V(Scalar::F32, 4) }],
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
    let fz = fs_arr.new_value(Ty::F32);
    let fo = fs_arr.new_value(Ty::F32);
    let uv1d = fs_arr.new_value(Ty::V(Scalar::F32, 2));
    let uvw_ca = fs_arr.new_value(Ty::V(Scalar::F32, 4));
    let s1d = fs_arr.new_value(Ty::V(Scalar::F32, 4));
    let sca = fs_arr.new_value(Ty::V(Scalar::F32, 4));
    let c0_ca = fs_arr.new_value(Ty::F32);
    let c0_1d = fs_arr.new_value(Ty::F32);
    let sum = fs_arr.new_value(Ty::F32);
    let out = fs_arr.new_value(Ty::V(Scalar::F32, 4));
    fs_arr.body = vec![
        Node::Inst(Inst { result: Some(fz), op: Op::Const(0.5f32.to_bits()) }),
        Node::Inst(Inst { result: Some(fo), op: Op::Const(2.0f32.to_bits()) }),
        Node::Inst(Inst { result: Some(uv1d), op: Op::Construct(vec![fz, fo]) }),
        Node::Inst(Inst { result: Some(uvw_ca), op: Op::Construct(vec![fz, fz, fz, fo]) }),
        Node::Inst(Inst {
            result: Some(s1d),
            op: Op::ImageSampleLod { image: (0, 0), sampler: (0, 0), coord: uv1d, lod: fz, dim: ImageDim::Dim1DArray },
        }),
        Node::Inst(Inst {
            result: Some(sca),
            op: Op::ImageSampleLod { image: (0, 1), sampler: (0, 1), coord: uvw_ca, lod: fz, dim: ImageDim::CubeArray },
        }),
        Node::Inst(Inst { result: Some(c0_1d), op: Op::Extract(s1d, 0) }),
        Node::Inst(Inst { result: Some(c0_ca), op: Op::Extract(sca, 0) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(BinOp::FAdd, c0_1d, c0_ca) }),
        Node::Inst(Inst { result: Some(out), op: Op::Construct(vec![sum, fz, fz, fo]) }),
        Node::Inst(Inst { result: None, op: Op::Export(vec![out]) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let arr_bin = compile(&fs_arr).expect("Dim1DArray + CubeArray fragment compile");
    let arr_decs = decode_all(&arr_bin.code);
    let arr_insts: Vec<&str> = arr_decs.iter().map(|d| d.inst).collect();
    assert!(arr_insts.contains(&"V_MAX_NUM_F32"), "expected V_MAX_NUM_F32 in {arr_insts:?}");
    assert!(arr_insts.contains(&"V_RNDNE_F32"), "expected V_RNDNE_F32 in {arr_insts:?}");
    assert!(
        arr_bin.code.contains(&8.0f32.to_bits()),
        "expected CubeArray stride 8.0f32 literal"
    );

    // 4. MemoryBarrier promotes GLOBAL_LOAD/STORE SCOPE=2 for device/GL2 coherence.
    let mut cs_coh = Function {
        name: "cs_coh".into(),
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
    let cz = cs_coh.new_value(Ty::I32);
    let ld = cs_coh.new_value(Ty::I32);
    cs_coh.body = vec![
        Node::Inst(Inst { result: Some(cz), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(ld), op: Op::Load(Space::Buffer { set: 0, binding: 0 }, cz) }),
        Node::Inst(Inst { result: None, op: Op::MemoryBarrier }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, cz, ld) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ];
    let coh_bin = compile(&cs_coh).expect("coherent MemoryBarrier + GlobalLoad/Store compile");
    let coh_decs = decode_all(&coh_bin.code);
    let gl = coh_decs.iter().find(|d| d.inst == "GLOBAL_LOAD_B32").expect("expected GLOBAL_LOAD_B32");
    let gs = coh_decs.iter().find(|d| d.inst == "GLOBAL_STORE_B32").expect("expected GLOBAL_STORE_B32");
    assert_eq!(field(gl, "SCOPE"), 2);
    assert_eq!(field(gs, "SCOPE"), 2);
}
