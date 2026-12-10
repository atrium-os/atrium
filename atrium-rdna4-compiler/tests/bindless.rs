//! Comprehensive unit, ABI, end-to-end SPIR-V -> RDNA4, and security regression tests
//! for `Builtin::DrawIndex` and descriptor indexing (`VK_EXT_descriptor_indexing`).

use atrium_gir::build::build;
use atrium_gir::passes::optimize;
use atrium_gir::verify::verify;
use atrium_gir::*;
use atrium_rdna4_compiler::{compile, listing, Abi, Error, MAX_DESC_ARRAYS};
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, MemoryModel, Scope, StorageClass,
};

fn assemble(b: Builder) -> Vec<u8> {
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

fn empty_fn(name: &str, stage: Stage) -> Function {
    Function {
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
    }
}

fn assert_all_decode(code: &[u32]) -> Vec<String> {
    let mut insts = Vec::new();
    let mut i = 0;
    while i < code.len() {
        let d = atrium_rdna4_isa::decode(&code[i..])
            .unwrap_or_else(|e| panic!("decode failed at dword {i} (0x{:08x}): {e:?}", code[i]));
        let mut n = d.words.max(1);
        let has_lit = d
            .fields
            .iter()
            .any(|(k, v)| (k.starts_with("SRC") || k.starts_with("SSRC")) && *v == 255);
        let dpp = d.words == 1
            && d.fields
                .iter()
                .any(|(k, v)| *k == "SRC0" && (*v == 250 || *v == 233));
        if (has_lit || dpp) && i + n < code.len() {
            n += 1;
        }
        insts.push(d.inst.to_string());
        i += n;
    }
    insts
}

#[test]
fn draw_index_abi_layout_matches_draw_indirect_multi_consecutively() {
    // Vertex shader WITHOUT DrawIndex keeps fixed_user unchanged.
    let mut vs_plain = empty_fn("vs_plain", Stage::Vertex);
    vs_plain.outputs.push(Output {
        kind: OutputKind::Position,
        ty: Ty::V(Scalar::F32, 4),
    });
    let z = vs_plain.new_value(Ty::F32);
    let pos = vs_plain.new_value(Ty::V(Scalar::F32, 4));
    vs_plain.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    vs_plain.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![z; 4]) }));
    vs_plain.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos]) }));
    vs_plain.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let abi_plain = Abi::for_function(&vs_plain);
    assert!(!abi_plain.draw_index);
    assert_eq!(abi_plain.draw_index_sgpr(), None);
    assert_eq!(abi_plain.base_vertex_sgpr(), 8);
    assert_eq!(abi_plain.fixed_user(), 2);

    // Vertex shader WITH DrawIndex (no varyings -> attr_ring = 0):
    // [BaseVertex=s8, BaseInstance=s9, DrawIndex=s10], fixed_user=3, desc_table at s11.
    let mut vs_di = empty_fn("vs_di", Stage::Vertex);
    vs_di.outputs.push(Output {
        kind: OutputKind::Position,
        ty: Ty::V(Scalar::F32, 4),
    });
    vs_di.descriptor_arrays.push(DescriptorArrayDecl {
        set: 0,
        binding: 0,
        kind: DescriptorArrayKind::Buffer,
        max_count: None,
    });
    let di = vs_di.new_value(Ty::I32);
    let di_f = vs_di.new_value(Ty::F32);
    let off0 = vs_di.new_value(Ty::I32);
    let loaded = vs_di.new_value(Ty::F32);
    let pos = vs_di.new_value(Ty::V(Scalar::F32, 4));
    vs_di.body.push(Node::Inst(Inst { result: Some(di), op: Op::Builtin(Builtin::DrawIndex) }));
    vs_di.body.push(Node::Inst(Inst { result: Some(off0), op: Op::Const(0) }));
    vs_di.body.push(Node::Inst(Inst {
        result: Some(loaded),
        op: Op::LoadIndexed {
            set: 0,
            binding: 0,
            array_index: di,
            non_uniform: false,
            offset: off0,
        },
    }));
    vs_di.body.push(Node::Inst(Inst { result: Some(di_f), op: Op::Conv(ConvOp::SToF, di) }));
    vs_di.body.push(Node::Inst(Inst { result: Some(pos), op: Op::Construct(vec![di_f, loaded, di_f, di_f]) }));
    vs_di.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos]) }));
    vs_di.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&vs_di).expect("DrawIndex VS should compile");
    assert!(bin.abi.draw_index);
    assert_eq!(bin.abi.base_vertex_sgpr(), 8);
    assert_eq!(bin.abi.draw_index_sgpr(), Some(10));
    assert_eq!(bin.abi.fixed_user(), 3);
    assert_eq!(bin.abi.desc_table_sgpr(), Some(11));
    assert_all_decode(&bin.code);
    let asm = listing(&bin.code);
    assert!(asm.contains("SRC0\", 10)"), "DrawIndex should read SGPR 10:\n{asm}");

    // Vertex shader WITH DrawIndex AND 1 varying (attr_ring = 4 -> s8..s11):
    // [BaseVertex=s12, BaseInstance=s13, DrawIndex=s14], fixed_user=7.
    let mut vs_di_var = empty_fn("vs_di_var", Stage::Vertex);
    vs_di_var.outputs.push(Output {
        kind: OutputKind::Position,
        ty: Ty::V(Scalar::F32, 4),
    });
    vs_di_var.outputs.push(Output {
        kind: OutputKind::Location(0),
        ty: Ty::I32,
    });
    let di2 = vs_di_var.new_value(Ty::I32);
    let zero2 = vs_di_var.new_value(Ty::F32);
    let pos2 = vs_di_var.new_value(Ty::V(Scalar::F32, 4));
    vs_di_var.body.push(Node::Inst(Inst { result: Some(di2), op: Op::Builtin(Builtin::DrawIndex) }));
    vs_di_var.body.push(Node::Inst(Inst { result: Some(zero2), op: Op::Const(0) }));
    vs_di_var.body.push(Node::Inst(Inst { result: Some(pos2), op: Op::Construct(vec![zero2; 4]) }));
    vs_di_var.body.push(Node::Inst(Inst { result: None, op: Op::Export(vec![pos2, di2]) }));
    vs_di_var.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin_var = compile(&vs_di_var).expect("DrawIndex + varying VS should compile");
    assert_eq!(bin_var.abi.attr_ring_sgprs(), 4);
    assert_eq!(bin_var.abi.base_vertex_sgpr(), 12);
    assert_eq!(bin_var.abi.draw_index_sgpr(), Some(14));
    assert_eq!(bin_var.abi.fixed_user(), 7);
    assert_all_decode(&bin_var.code);
}

#[test]
fn descriptor_array_abi_layout_is_sorted_and_16_byte_aligned() {
    let mut f = empty_fn("abi_layout", Stage::Compute);
    f.buffers = vec![(0, 0)];
    f.descriptor_arrays = vec![
        DescriptorArrayDecl {
            set: 1,
            binding: 2,
            kind: DescriptorArrayKind::CombinedImageSampler,
            max_count: None,
        },
        DescriptorArrayDecl {
            set: 0,
            binding: 1,
            kind: DescriptorArrayKind::Buffer,
            max_count: Some(8),
        },
        DescriptorArrayDecl {
            set: 0,
            binding: 3,
            kind: DescriptorArrayKind::StorageImage,
            max_count: Some(4),
        },
    ];
    let z = f.new_value(Ty::I32);
    let r = f.new_value(Ty::I32);
    let img = f.new_value(Ty::V(Scalar::F32, 4));
    let samp = f.new_value(Ty::V(Scalar::F32, 4));
    let uv = f.new_value(Ty::V(Scalar::F32, 2));
    let xy = f.new_value(Ty::V(Scalar::I32, 2));
    let f0 = f.new_value(Ty::F32);
    f.body.push(Node::Inst(Inst { result: Some(z), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(uv), op: Op::Construct(vec![f0, f0]) }));
    f.body.push(Node::Inst(Inst { result: Some(xy), op: Op::Construct(vec![z, z]) }));
    f.body.push(Node::Inst(Inst {
        result: Some(r),
        op: Op::LoadIndexed { set: 0, binding: 1, array_index: z, non_uniform: false, offset: z },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(samp),
        op: Op::ImageSampleIndexed {
            image: DescriptorSource::Array { set: 1, binding: 2, index: z, non_uniform: false },
            sampler: None,
            coord: uv,
            bias: None,
            lod: Some(f0),
            dref: None,
            dim: ImageDim::Dim2D,
        },
    }));
    f.body.push(Node::Inst(Inst {
        result: Some(img),
        op: Op::ImageLoadIndexed { set: 0, binding: 3, array_index: z, non_uniform: false, coord: xy, lod: None, sample: None, dim: ImageDim::Dim2D },
    }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, r) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, samp) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 0 }, z, img) }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&f).expect("descriptor array ABI test should compile");
    assert!(bin.abi.descriptor_table);
    assert_eq!(bin.abi.descriptor_arrays.len(), 3);
    // Sorted order: (0,1,Buffer), (0,3,StorageImage), (1,2,CombinedImageSampler)
    assert_eq!(bin.abi.descriptor_arrays[0].binding, 1);
    assert_eq!(bin.abi.descriptor_arrays[1].binding, 3);
    assert_eq!(bin.abi.descriptor_arrays[2].set, 1);

    let base = bin.abi.desc_arrays_base();
    assert_eq!(base % 16, 0);
    assert_eq!(bin.abi.desc_array_offset(0), base);
    assert_eq!(bin.abi.desc_array_offset(1), base + 16);
    assert_eq!(bin.abi.desc_array_offset(2), base + 32);
    assert_eq!(bin.abi.desc_table_bytes(), base + 48);

    let ops = assert_all_decode(&bin.code);
    assert!(ops.contains(&"S_CMP_LT_U32".to_string()));
    assert!(ops.contains(&"S_CBRANCH_SCC0".to_string()));
    assert!(ops.contains(&"S_MUL_I32".to_string()));
    assert!(ops.contains(&"S_MUL_HI_U32".to_string()));
    assert!(ops.contains(&"S_ADD_CO_U32".to_string()));
    assert!(ops.contains(&"S_ADD_CO_CI_U32".to_string()));
    // Uniform index path must NOT emit waterfall loop!
    assert!(!ops.contains(&"S_AND_SAVEEXEC_B32".to_string()));
}

#[test]
fn nonuniform_waterfall_buffer_image_and_split_sampler_arrays_end_to_end() {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.capability(Capability::Shader);
    b.capability(Capability::RuntimeDescriptorArray);
    b.capability(Capability::StorageBufferArrayNonUniformIndexing);
    b.capability(Capability::SampledImageArrayNonUniformIndexing);
    b.capability(Capability::StorageImageArrayNonUniformIndexing);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let vec2_ty = b.type_vector(f32_ty, 2);
    let vec4_ty = b.type_vector(f32_ty, 4);
    let ivec2 = b.type_vector(i32_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let void_fn = b.type_function(void, vec![]);

    // Buffer array at (0, 0)
    let rt_u32 = b.type_runtime_array(u32_ty);
    b.decorate(rt_u32, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let buf_struct = b.type_struct(vec![rt_u32]);
    b.decorate(buf_struct, Decoration::Block, vec![]);
    b.member_decorate(buf_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let rt_bufs = b.type_runtime_array(buf_struct);
    let ptr_bufs = b.type_pointer(None, StorageClass::StorageBuffer, rt_bufs);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let bufs_var = b.variable(ptr_bufs, None, StorageClass::StorageBuffer, None);
    b.decorate(bufs_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(bufs_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    // SampledImage array at (0, 1) + scalar Sampler at (0, 2)
    let sampled_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let rt_tex = b.type_runtime_array(sampled_img_ty);
    let ptr_tex_arr = b.type_pointer(None, StorageClass::UniformConstant, rt_tex);
    let ptr_tex = b.type_pointer(None, StorageClass::UniformConstant, sampled_img_ty);
    let tex_var = b.variable(ptr_tex_arr, None, StorageClass::UniformConstant, None);
    b.decorate(tex_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(tex_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let samp_ty = b.type_sampler();
    let ptr_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_ty);
    let samp_var = b.variable(ptr_samp, None, StorageClass::UniformConstant, None);
    b.decorate(samp_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(samp_var, Decoration::Binding, vec![Operand::LiteralBit32(2)]);

    let si_ty = b.type_sampled_image(sampled_img_ty);

    // StorageImage array at (0, 3)
    let storage_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba32f, None);
    let rt_st = b.type_runtime_array(storage_img_ty);
    let ptr_st_arr = b.type_pointer(None, StorageClass::UniformConstant, rt_st);
    let ptr_st = b.type_pointer(None, StorageClass::UniformConstant, storage_img_ty);
    let st_var = b.variable(ptr_st_arr, None, StorageClass::UniformConstant, None);
    b.decorate(st_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(st_var, Decoration::Binding, vec![Operand::LiteralBit32(3)]);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let c_scope = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_ty, 0);
    let half = b.constant_bit32(f32_ty, 0.5f32.to_bits());
    let uv = b.constant_composite(vec2_ty, vec![half, half]);
    let lod0 = b.constant_bit32(f32_ty, 0);
    let i0 = b.constant_bit32(i32_ty, 0);
    let icoord = b.constant_composite(ivec2, vec![i0, i0]);

    let main = b
        .begin_function(void, None, FunctionControl::NONE, void_fn)
        .unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();

    // Buffer load + atomic + store with NonUniform
    let p_in = b.access_chain(ptr_u32, None, bufs_var, vec![idx, c0, c0]).unwrap();
    b.decorate(p_in, Decoration::NonUniform, vec![]);
    let v = b.load(u32_ty, None, p_in, None, vec![]).unwrap();
    let p_atom = b.access_chain(ptr_u32, None, bufs_var, vec![idx, c0, c1]).unwrap();
    b.decorate(p_atom, Decoration::NonUniform, vec![]);
    let old = b.atomic_i_add(u32_ty, None, p_atom, c_scope, c_sem, v).unwrap();
    b.store(p_in, old, None, vec![]).unwrap();

    // SampledImage[idx] + scalar Sampler -> sample -> StorageImage[idx] write
    let p_t = b.access_chain(ptr_tex, None, tex_var, vec![idx]).unwrap();
    b.decorate(p_t, Decoration::NonUniform, vec![]);
    let t = b.load(sampled_img_ty, None, p_t, None, vec![]).unwrap();
    let s = b.load(samp_ty, None, samp_var, None, vec![]).unwrap();
    let si = b.sampled_image(si_ty, None, t, s).unwrap();
    let texel = b
        .image_sample_explicit_lod(
            vec4_ty,
            None,
            si,
            uv,
            rspirv::spirv::ImageOperands::LOD,
            vec![Operand::IdRef(lod0)],
        )
        .unwrap();

    let p_st = b.access_chain(ptr_st, None, st_var, vec![idx]).unwrap();
    b.decorate(p_st, Decoration::NonUniform, vec![]);
    let st = b.load(storage_img_ty, None, p_st, None, vec![]).unwrap();
    b.image_write(st, icoord, texel, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![bufs_var, tex_var, samp_var, st_var, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [64u32, 1, 1]);

    let spv_mod = atrium_spv_frontend::translate(&assemble(b)).unwrap();
    let mut gir = build(&spv_mod, 0).unwrap();
    verify(&gir).unwrap();
    optimize(&mut gir);
    verify(&gir).unwrap();

    let bin = compile(&gir).expect("waterfall compute kernel should compile");
    let ops = assert_all_decode(&bin.code);
    for expected in [
        "S_LOAD_B128",
        "V_CMP_LT_U32",
        "S_CBRANCH_EXECZ",
        "V_READFIRSTLANE_B32",
        "V_CMP_EQ_U32",
        "S_AND_SAVEEXEC_B32",
        "S_MUL_I32",
        "S_MUL_HI_U32",
        "S_ADD_CO_U32",
        "S_ADD_CO_CI_U32",
        "S_LOAD_B64",
        "S_LOAD_B256",
        "GLOBAL_LOAD_B32",
        "GLOBAL_ATOMIC_ADD_U32",
        "GLOBAL_STORE_B32",
        "IMAGE_SAMPLE_L",
        "IMAGE_STORE",
        "S_XOR_B32",
        "S_CBRANCH_EXECNZ",
        "S_WAIT_KMCNT",
    ] {
        assert!(ops.iter().any(|o| o == expected), "missing {expected} in {ops:?}");
    }
}

#[test]
fn dual_sampled_image_and_sampler_arrays_and_oob_u32_max_compile_cleanly() {
    let mut f = empty_fn("dual_arrays", Stage::Compute);
    f.descriptor_arrays = vec![
        DescriptorArrayDecl {
            set: 0,
            binding: 0,
            kind: DescriptorArrayKind::SampledImage,
            max_count: Some(4),
        },
        DescriptorArrayDecl {
            set: 0,
            binding: 1,
            kind: DescriptorArrayKind::Sampler,
            max_count: Some(4),
        },
        DescriptorArrayDecl {
            set: 0,
            binding: 2,
            kind: DescriptorArrayKind::Buffer,
            max_count: None,
        },
    ];
    let c_max = f.new_value(Ty::I32);
    let c0 = f.new_value(Ty::I32);
    let gid3 = f.new_value(Ty::V(Scalar::I32, 3));
    let gid_x = f.new_value(Ty::I32);
    let f0 = f.new_value(Ty::F32);
    let uv = f.new_value(Ty::V(Scalar::F32, 2));
    let s1 = f.new_value(Ty::V(Scalar::F32, 4));
    let oob_load = f.new_value(Ty::I32);
    f.body.push(Node::Inst(Inst { result: Some(c_max), op: Op::Const(u32::MAX) }));
    f.body.push(Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(gid3), op: Op::Builtin(Builtin::GlobalId) }));
    f.body.push(Node::Inst(Inst { result: Some(gid_x), op: Op::Extract(gid3, 0) }));
    f.body.push(Node::Inst(Inst { result: Some(f0), op: Op::Const(0) }));
    f.body.push(Node::Inst(Inst { result: Some(uv), op: Op::Construct(vec![f0, f0]) }));
    f.body.push(Node::Inst(Inst {
        result: Some(s1),
        op: Op::ImageSampleIndexed {
            image: DescriptorSource::Array { set: 0, binding: 0, index: gid_x, non_uniform: true },
            sampler: Some(DescriptorSource::Array { set: 0, binding: 1, index: c_max, non_uniform: true }),
            coord: uv,
            bias: None,
            lod: Some(f0),
            dref: None,
            dim: ImageDim::Dim2D,
        },
    }));
    // Uniform OOB u32::MAX index load -> bounds check S_CMP_LT_U32 u32::MAX, count skips safely
    f.body.push(Node::Inst(Inst {
        result: Some(oob_load),
        op: Op::LoadIndexed { set: 0, binding: 2, array_index: c_max, non_uniform: false, offset: c0 },
    }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::StoreIndexed { set: 0, binding: 2, array_index: c0, non_uniform: false, offset: c0, val: s1 },
    }));
    f.body.push(Node::Inst(Inst {
        result: None,
        op: Op::StoreIndexed { set: 0, binding: 2, array_index: gid_x, non_uniform: true, offset: c0, val: oob_load },
    }));
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));

    let bin = compile(&f).expect("dual array + u32::MAX OOB should compile cleanly");
    let ops = assert_all_decode(&bin.code);
    assert!(ops.contains(&"S_CMP_LT_U32".to_string()));
    assert!(ops.contains(&"V_CMP_LT_U32".to_string()));
    assert!(ops.contains(&"IMAGE_SAMPLE_L".to_string()));
}

#[test]
fn excessive_descriptor_array_count_rejected() {
    let mut f = empty_fn("too_many_arrays", Stage::Compute);
    for i in 0..=(MAX_DESC_ARRAYS as u32) {
        f.descriptor_arrays.push(DescriptorArrayDecl {
            set: 0,
            binding: i,
            kind: DescriptorArrayKind::Buffer,
            max_count: None,
        });
    }
    f.body.push(Node::Inst(Inst { result: None, op: Op::Return }));
    let err = compile(&f).expect_err("exceeding MAX_DESC_ARRAYS must return Error::Unsupported");
    assert!(matches!(err, Error::Unsupported(_)));
}

#[test]
fn image_query_levels_and_indexed_image_atomics_compile_and_decode() {
    use atrium_gir::{AtomicOp, Builtin, ImageDim, Space};
    let mut f = empty_fn("img_levels_and_atomics", Stage::Compute);
    f.descriptor_arrays = vec![
        DescriptorArrayDecl {
            set: 0,
            binding: 0,
            kind: DescriptorArrayKind::SampledImage,
            max_count: Some(8),
        },
        DescriptorArrayDecl {
            set: 0,
            binding: 1,
            kind: DescriptorArrayKind::StorageImage,
            max_count: Some(8),
        },
    ];
    f.buffers = vec![(0, 2)];
    let c0 = f.new_value(Ty::I32);
    let c1 = f.new_value(Ty::I32);
    let gid3 = f.new_value(Ty::V(Scalar::I32, 3));
    let gid_x = f.new_value(Ty::I32);
    let coord = f.new_value(Ty::V(Scalar::I32, 2));
    let lv_scalar = f.new_value(Ty::I32);
    let lv_idx = f.new_value(Ty::I32);
    let at_old = f.new_value(Ty::I32);
    let cas_old = f.new_value(Ty::I32);
    let s1 = f.new_value(Ty::I32);
    let s2 = f.new_value(Ty::I32);
    let sum = f.new_value(Ty::I32);

    f.body.extend([
        Node::Inst(Inst { result: Some(c0), op: Op::Const(0) }),
        Node::Inst(Inst { result: Some(c1), op: Op::Const(1) }),
        Node::Inst(Inst { result: Some(gid3), op: Op::Builtin(Builtin::GlobalId) }),
        Node::Inst(Inst { result: Some(gid_x), op: Op::Extract(gid3, 0) }),
        Node::Inst(Inst { result: Some(coord), op: Op::Construct(vec![gid_x, c0]) }),
        Node::Inst(Inst { result: Some(lv_scalar), op: Op::ImageQueryLevels { image: (0, 3) } }),
        Node::Inst(Inst {
            result: Some(lv_idx),
            op: Op::ImageQueryLevelsIndexed { set: 0, binding: 0, array_index: gid_x, non_uniform: true },
        }),
        Node::Inst(Inst {
            result: Some(at_old),
            op: Op::ImageAtomicIndexed {
                op: AtomicOp::Add,
                set: 0,
                binding: 1,
                array_index: gid_x,
                non_uniform: true,
                coord,
                val: c1,
                dim: ImageDim::Dim2D,
            },
        }),
        Node::Inst(Inst {
            result: Some(cas_old),
            op: Op::ImageAtomicCompareExchangeIndexed {
                set: 0,
                binding: 1,
                array_index: gid_x,
                non_uniform: true,
                coord,
                expected: c0,
                desired: c1,
                dim: ImageDim::Dim2D,
            },
        }),
        Node::Inst(Inst { result: Some(s1), op: Op::Bin(atrium_gir::BinOp::IAdd, lv_scalar, lv_idx) }),
        Node::Inst(Inst { result: Some(s2), op: Op::Bin(atrium_gir::BinOp::IAdd, at_old, cas_old) }),
        Node::Inst(Inst { result: Some(sum), op: Op::Bin(atrium_gir::BinOp::IAdd, s1, s2) }),
        Node::Inst(Inst { result: None, op: Op::Store(Space::Buffer { set: 0, binding: 2 }, c0, sum) }),
        Node::Inst(Inst { result: None, op: Op::Return }),
    ]);

    let bin = compile(&f).expect("ImageQueryLevels + indexed ImageAtomic must compile");
    let ops = assert_all_decode(&bin.code);
    assert!(ops.contains(&"IMAGE_ATOMIC_ADD_UINT".to_string()));
    assert!(ops.contains(&"IMAGE_ATOMIC_CMPSWAP".to_string()));
    assert!(ops.contains(&"S_BFE_U32".to_string()));
}
