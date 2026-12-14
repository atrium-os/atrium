//! 6-workload bare-metal R9700 silicon gate for Wave A (Vulkan 1.3 Graphics,
//! Images/Samplers, Indirect/DMA, Ray Query, Ray Tracing Pipelines, and
//! Dynamic Rendering + Buffer Device Address).
//!
//! Workloads:
//!   G1: Textured, alpha-blended, depth-tested 3D overlapping triangles
//!       (256x256 RGBA8 + D32_SFLOAT, indexed u16 draw, UBO MVP, 2D texture + linear sampler)
//!   G2: MRT (2 color targets) + dynamic state (SetCullMode/SetFrontFace) +
//!       CopyBuffer (CP DMA) + DispatchIndirect + DrawIndexedIndirect
//!   G3: Storage image (IMAGE_LOAD / IMAGE_STORE) + IMAGE_SAMPLE_L compute filter
//!   G4: Hardware VK_KHR_ray_query (native GFX12 IMAGE_BVH8_INTERSECT_RAY against BLAS+TLAS)
//!   G5: Hardware VK_KHR_ray_tracing_pipeline (TraceRays RayGen + ClosestHit + Miss + SBT)
//!   G6: Dynamic rendering (12B) + push descriptors + ClearAttachments + CopyImage + BDA

#![deny(clippy::undocumented_unsafe_blocks)]

use anyhow::{bail, ensure, Context, Result};
use aqueduct::Connection;
use aqueduct_gpu::frame::{
    BindDepthAttachmentCmd, BindIndexBufCmd, BindVertexBufCmd, BufferCopyRegion,
    BuildAccelerationStructuresCmd, BuildAsEntry, BuildAsGeometry, BuildAsRangeInfo,
    ClearAttachment, ClearAttachmentsCmd, ClearRect, CopyBufferCmd, CopyImageCmd, DescriptorWrite,
    DispatchCmd, DrawCmd, DrawIndexedCmd, DrawIndexedIndirectCmd, ImageCopyRegion,
    ImageSubresourceLayers, IndexType as WireIndexType, SetViewportCmd, StridedDeviceAddressRegion,
    TraceRaysCmd,
};
use aqueduct_gpu::opcodes::FrameOp;
use aqueduct_gpu::payloads::{
    AccelerationStructureKind, AsBuildGeometryDesc, AsBuildSizesPayload, AsCreatePayload,
    BufferCreatePayload, ClientKind, HandshakeResponse, ImageCreatePayload, MemoryUsage,
    RtPipelineCreatePayload, RtShaderGroupDesc, RtShaderStageDesc, SamplerCreatePayload,
};
use aqueduct_gpu::{
    BackendId, FrameBuilder, PipelineKind, ResourceId, ShaderKind, Tier2BlendFactor,
    Tier2BlendOp, Tier2BlendState, Tier2CompareOp, Tier2ComputeStateBlob, Tier2CullMode,
    Tier2DepthState, Tier2FrontFace, Tier2PipelineStateBlob, Tier2RasterState, VertexAttributeDesc,
    VertexBindingDesc, VertexFormat, VertexInputState,
};
use aqueduct_gpu_client::GpuClient;
use atrium_rdna4_rt::{SbtLayout, SbtProperties, SbtRecord};
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, ImageOperands, LoopControl, MemoryModel, StorageClass,
};
use sha2::{Digest, Sha256};

const DEFAULT_SOCKET: &str = "/tmp/rdna4-broker.sock";
const BUF_USAGE_TRANSFER_RW: u32 = 0x03;
const BUF_USAGE_UBO: u32 = 0x13;
const BUF_USAGE_STORAGE_RW: u32 = 0xa3;
const BUF_USAGE_VERTEX: u32 = 0x83;
const BUF_USAGE_INDEX: u32 = 0x43;
const BUF_USAGE_AS_BUILD: u32 = 0x0008_0023;
const BUF_USAGE_SBT: u32 = 0x0000_0423;

struct GateArgs {
    socket: String,
    only: Option<String>,
}

fn parse_args() -> Result<GateArgs> {
    let mut args = std::env::args().skip(1);
    let mut socket = DEFAULT_SOCKET.to_string();
    let mut only: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = args.next().context("--socket requires a path")?,
            "--only" => {
                let w = args.next().context("--only requires G1|G2|G3|G4|G5|G6")?;
                let upper = w.to_ascii_uppercase();
                ensure!(
                    matches!(upper.as_str(), "G1" | "G2" | "G3" | "G4" | "G5" | "G6"),
                    "invalid --only value {w:?} (expected G1|G2|G3|G4|G5|G6)"
                );
                only = Some(upper);
            }
            "--help" | "-h" => {
                println!("usage: rdna4-vulkan-rt-gate [--socket <path>] [--only <G1|G2|G3|G4|G5|G6>]");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}"),
        }
    }
    Ok(GateArgs { socket, only })
}

fn assemble(b: Builder) -> Vec<u8> {
    b.module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

fn alloc_buf(client: &mut GpuClient, size: u64, usage: u32) -> Result<ResourceId> {
    let mem = client.allocate_memory(size.max(4096), MemoryUsage::Staging)?;
    let bid = client.create_buffer(BufferCreatePayload {
        buffer_id: ResourceId(0),
        backing_region: mem.region_id,
        region_offset: 0,
        size,
        usage,
    })?;
    Ok(bid)
}

fn alloc_img(
    client: &mut GpuClient,
    width: u32,
    height: u32,
    format: u32,
    usage: u32,
) -> Result<ResourceId> {
    let bytes = u64::from(width) * u64::from(height) * 4;
    let mem = client.allocate_memory(bytes.max(16384), MemoryUsage::ImageBacking)?;
    let iid = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: mem.region_id,
        region_offset: 0,
        format,
        width,
        height,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage,
        samples: 1,
    })?;
    Ok(iid)
}

fn push_words(fb: &mut FrameBuilder, op: FrameOp, words: &[u32]) -> Result<()> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    fb.push(op, &bytes)?;
    Ok(())
}

fn push_barrier(fb: &mut FrameBuilder) -> Result<()> {
    fb.push(FrameOp::PipelineBarrier, &[0u8; 20])?;
    Ok(())
}

fn push_copy_buf_to_img(
    fb: &mut FrameBuilder,
    buf_id: ResourceId,
    img_id: ResourceId,
    width: u32,
    height: u32,
) -> Result<()> {
    let mut body = Vec::with_capacity(16 + 56);
    body.extend_from_slice(&buf_id.raw().to_le_bytes());
    body.extend_from_slice(&img_id.raw().to_le_bytes());
    body.extend_from_slice(&7u32.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes());
    let mut reg = [0u8; 56];
    reg[16..20].copy_from_slice(&1u32.to_le_bytes());
    reg[28..32].copy_from_slice(&1u32.to_le_bytes());
    reg[44..48].copy_from_slice(&width.to_le_bytes());
    reg[48..52].copy_from_slice(&height.to_le_bytes());
    reg[52..56].copy_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(&reg);
    fb.push(FrameOp::CopyBufToImg, &body)?;
    Ok(())
}

fn push_copy_img_to_buf(
    fb: &mut FrameBuilder,
    img_id: ResourceId,
    buf_id: ResourceId,
    width: u32,
    height: u32,
) -> Result<()> {
    let mut body = Vec::with_capacity(16 + 56);
    body.extend_from_slice(&img_id.raw().to_le_bytes());
    body.extend_from_slice(&buf_id.raw().to_le_bytes());
    body.extend_from_slice(&6u32.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes());
    let mut reg = [0u8; 56];
    reg[16..20].copy_from_slice(&1u32.to_le_bytes());
    reg[28..32].copy_from_slice(&1u32.to_le_bytes());
    reg[44..48].copy_from_slice(&width.to_le_bytes());
    reg[48..52].copy_from_slice(&height.to_le_bytes());
    reg[52..56].copy_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(&reg);
    fb.push(FrameOp::CopyImgToBuf, &body)?;
    Ok(())
}

fn mat4_identity_bytes() -> Vec<u8> {
    let m = [
        1.0f32, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ];
    m.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn make_vk_instance(
    transform: [[f32; 4]; 3],
    custom_index: u32,
    mask: u8,
    sbt_offset: u32,
    flags: u8,
    blas_va: u64,
) -> [u8; 64] {
    let mut out = [0u8; 64];
    let mut off = 0;
    for row in &transform {
        for &val in row {
            out[off..off + 4].copy_from_slice(&val.to_le_bytes());
            off += 4;
        }
    }
    let w12 = (custom_index & 0x00ff_ffff) | (u32::from(mask) << 24);
    let w13 = (sbt_offset & 0x00ff_ffff) | (u32::from(flags) << 24);
    out[48..52].copy_from_slice(&w12.to_le_bytes());
    out[52..56].copy_from_slice(&w13.to_le_bytes());
    out[56..64].copy_from_slice(&blas_va.to_le_bytes());
    out
}

fn build_blas_and_tlas(
    client: &mut GpuClient,
    fence: ResourceId,
    timeline: &mut u64,
    tris_per_inst: &[[[f32; 3]; 3]],
    instances: &[([[f32; 4]; 3], u32)],
) -> Result<(ResourceId, ResourceId, u64, Vec<ResourceId>)> {
    let mut keep_bufs = Vec::new();
    let mut blas_vas = Vec::with_capacity(tris_per_inst.len());
    let mut blas_ids = Vec::with_capacity(tris_per_inst.len());

    let mut fb = client.frame_builder();
    let mut entries = Vec::new();

    for tri in tris_per_inst {
        let mut vb_bytes = Vec::with_capacity(36);
        for v in tri {
            for &c in v {
                vb_bytes.extend_from_slice(&c.to_le_bytes());
            }
        }
        let vb = alloc_buf(client, vb_bytes.len() as u64, BUF_USAGE_AS_BUILD)?;
        client.write_buffer(vb, 0, vb_bytes)?;
        let vb_va = client.get_buffer_device_address(vb)?;
        keep_bufs.push(vb);

        let sz = client.get_as_build_sizes(AsBuildSizesPayload {
            kind: AccelerationStructureKind::BottomLevel,
            build_flags: 0,
            build_type: 1,
            geometries: vec![AsBuildGeometryDesc {
                geometry_type: 0,
                flags: 1,
                max_primitive_count: 1,
                max_vertex: 3,
                vertex_format: 106,
                index_type: u32::MAX,
            }],
        })?;
        let blas_buf = alloc_buf(client, sz.acceleration_structure_size, BUF_USAGE_AS_BUILD)?;
        let as_resp = client.create_acceleration_structure(AsCreatePayload {
            as_id: ResourceId(0),
            kind: AccelerationStructureKind::BottomLevel,
            buffer_id: blas_buf,
            offset: 0,
            size: sz.acceleration_structure_size,
            create_flags: 0,
        })?;
        let blas_id = as_resp.as_id;
        let blas_va = as_resp.device_address;
        keep_bufs.push(blas_buf);
        blas_vas.push(blas_va);
        blas_ids.push(blas_id);

        entries.push(BuildAsEntry {
            as_kind: AccelerationStructureKind::BottomLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: blas_id.raw(),
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 0,
                flags: 1,
                vertex_format: 106,
                index_type: u32::MAX,
                data_address: vb_va,
                stride_or_array_of_pointers: 12,
                index_address: 0,
                transform_address: 0,
                max_vertex: 3,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        });
    }

    fb.push_build_acceleration_structures(&BuildAccelerationStructuresCmd { entries })?;
    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "BLAS build fence timeout");

    let mut inst_bytes = Vec::with_capacity(instances.len() * 64);
    for &(xform, custom_and_blas_idx) in instances {
        let blas_idx = (custom_and_blas_idx >> 16) as usize;
        let custom_idx = custom_and_blas_idx & 0xffff;
        inst_bytes.extend_from_slice(&make_vk_instance(
            xform,
            custom_idx,
            0xff,
            0,
            1,
            blas_vas[blas_idx],
        ));
    }
    let inst_buf = alloc_buf(client, inst_bytes.len().max(64) as u64, BUF_USAGE_AS_BUILD)?;
    client.write_buffer(inst_buf, 0, inst_bytes)?;
    let inst_va = client.get_buffer_device_address(inst_buf)?;
    keep_bufs.push(inst_buf);

    let tlas_sz = client.get_as_build_sizes(AsBuildSizesPayload {
        kind: AccelerationStructureKind::TopLevel,
        build_flags: 0,
        build_type: 1,
        geometries: vec![AsBuildGeometryDesc {
            geometry_type: 2,
            flags: 0,
            max_primitive_count: instances.len() as u32,
            max_vertex: 0,
            vertex_format: 0,
            index_type: u32::MAX,
        }],
    })?;
    let tlas_buf = alloc_buf(client, tlas_sz.acceleration_structure_size, BUF_USAGE_AS_BUILD)?;
    let tlas_resp = client.create_acceleration_structure(AsCreatePayload {
        as_id: ResourceId(0),
        kind: AccelerationStructureKind::TopLevel,
        buffer_id: tlas_buf,
        offset: 0,
        size: tlas_sz.acceleration_structure_size,
        create_flags: 0,
    })?;
    let tlas_id = tlas_resp.as_id;
    keep_bufs.push(tlas_buf);

    let mut fb2 = client.frame_builder();
    fb2.push_build_acceleration_structures(&BuildAccelerationStructuresCmd {
        entries: vec![BuildAsEntry {
            as_kind: AccelerationStructureKind::TopLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: tlas_id.raw(),
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 2,
                flags: 0,
                vertex_format: 0,
                index_type: u32::MAX,
                data_address: inst_va,
                stride_or_array_of_pointers: 0,
                index_address: 0,
                transform_address: 0,
                max_vertex: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: instances.len() as u32,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        }],
    })?;
    *timeline += 1;
    client.submit_frame(fence, fb2, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "TLAS build fence timeout");

    Ok((tlas_id, blas_ids[0], blas_vas[0], keep_bufs))
}

// ─── G1 SPIR-V: Textured + UBO MVP + Alpha Blend + Depth Test ─────────

fn spv_g1_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let u32_t = b.type_int(32, 0);
    let v2 = b.type_vector(f32_t, 2);
    let v3 = b.type_vector(f32_t, 3);
    let v4 = b.type_vector(f32_t, 4);
    let m4 = b.type_matrix(v4, 4);

    let st_ubo = b.type_struct([m4]);
    b.decorate(st_ubo, Decoration::Block, []);
    b.member_decorate(st_ubo, 0, Decoration::ColMajor, []);
    b.member_decorate(st_ubo, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(st_ubo, 0, Decoration::MatrixStride, [Operand::LiteralBit32(16)]);
    let p_ubo = b.type_pointer(None, StorageClass::Uniform, st_ubo);
    let p_ubo_m4 = b.type_pointer(None, StorageClass::Uniform, m4);
    let v_ubo = b.variable(p_ubo, None, StorageClass::Uniform, None);
    b.decorate(v_ubo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ubo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in_v3 = b.type_pointer(None, StorageClass::Input, v3);
    let p_in_v2 = b.type_pointer(None, StorageClass::Input, v2);
    let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let in_pos = b.variable(p_in_v3, None, StorageClass::Input, None);
    let in_uv = b.variable(p_in_v2, None, StorageClass::Input, None);
    let in_col = b.variable(p_in_v4, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(2)]);

    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let p_out_v2 = b.type_pointer(None, StorageClass::Output, v2);
    let out_pos = b.variable(p_out_v4, None, StorageClass::Output, None);
    let out_uv = b.variable(p_out_v2, None, StorageClass::Output, None);
    let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let pos3 = b.load(v3, None, in_pos, None, []).unwrap();
    let px = b.composite_extract(f32_t, None, pos3, [0]).unwrap();
    let py = b.composite_extract(f32_t, None, pos3, [1]).unwrap();
    let pz = b.composite_extract(f32_t, None, pos3, [2]).unwrap();
    let pos4 = b.composite_construct(v4, None, [px, py, pz, cf1]).unwrap();
    let mp = b.access_chain(p_ubo_m4, None, v_ubo, [c0]).unwrap();
    let mat = b.load(m4, None, mp, None, []).unwrap();
    let clip = b.matrix_times_vector(v4, None, mat, pos4).unwrap();
    let uv = b.load(v2, None, in_uv, None, []).unwrap();
    let col = b.load(v4, None, in_col, None, []).unwrap();
    b.store(out_pos, clip, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Vertex,
        m,
        "main",
        [v_ubo, in_pos, in_uv, in_col, out_pos, out_uv, out_col],
    );
    assemble(b)
}

fn spv_g1_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2 = b.type_vector(f32_t, 2);
    let v4 = b.type_vector(f32_t, 4);

    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_t = b.type_sampler();
    let si_t = b.type_sampled_image(img_t);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_t);
    let p_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_t);
    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    let v_samp = b.variable(p_samp, None, StorageClass::UniformConstant, None);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(1)]);
    b.decorate(v_samp, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_samp, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_in_v2 = b.type_pointer(None, StorageClass::Input, v2);
    let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let in_uv = b.variable(p_in_v2, None, StorageClass::Input, None);
    let in_col = b.variable(p_in_v4, None, StorageClass::Input, None);
    let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0f = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let img = b.load(img_t, None, v_img, None, []).unwrap();
    let samp = b.load(samp_t, None, v_samp, None, []).unwrap();
    let si = b.sampled_image(si_t, None, img, samp).unwrap();
    let uv = b.load(v2, None, in_uv, None, []).unwrap();
    let texel = b
        .image_sample_explicit_lod(v4, None, si, uv, ImageOperands::LOD, [Operand::IdRef(c0f)])
        .unwrap();
    let col = b.load(v4, None, in_col, None, []).unwrap();
    let tr = b.composite_extract(f32_t, None, texel, [0]).unwrap();
    let cr = b.composite_extract(f32_t, None, col, [0]).unwrap();
    let r = b.f_mul(f32_t, None, tr, cr).unwrap();
    let tg = b.composite_extract(f32_t, None, texel, [1]).unwrap();
    let cg = b.composite_extract(f32_t, None, col, [1]).unwrap();
    let g = b.f_mul(f32_t, None, tg, cg).unwrap();
    let tb = b.composite_extract(f32_t, None, texel, [2]).unwrap();
    let cb = b.composite_extract(f32_t, None, col, [2]).unwrap();
    let bl = b.f_mul(f32_t, None, tb, cb).unwrap();
    let a = b.composite_extract(f32_t, None, col, [3]).unwrap();
    let out = b.composite_construct(v4, None, [r, g, bl, a]).unwrap();
    b.store(out_col, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Fragment,
        m,
        "main",
        [v_img, v_samp, in_uv, in_col, out_col],
    );
    b.execution_mode(m, ExecutionMode::OriginUpperLeft, []);
    assemble(b)
}

fn run_g1(client: &mut GpuClient, backend: BackendId, fence: ResourceId, tl: &mut u64) -> Result<()> {
    const W: u32 = 256;
    const H: u32 = 256;
    const TW: u32 = 16;
    const TH: u32 = 16;

    let color_img = alloc_img(client, W, H, 37, 0x11)?;
    let depth_img = alloc_img(client, W, H, 126, 0x20)?;

    let tex_img = alloc_img(client, TW, TH, 37, 0x06)?;
    let mut tex_px = Vec::with_capacity((TW * TH * 4) as usize);
    for y in 0..TH {
        for _x in 0..TW {
            if y < 8 {
                tex_px.extend_from_slice(&[255, 255, 255, 255]);
            } else {
                tex_px.extend_from_slice(&[0, 0, 255, 255]);
            }
        }
    }
    let tex_stage = alloc_buf(client, tex_px.len() as u64, BUF_USAGE_TRANSFER_RW)?;
    client.write_buffer(tex_stage, 0, tex_px)?;

    let sampler = client.create_sampler(SamplerCreatePayload {
        sampler_id: ResourceId(0),
        min_filter: 1,
        mag_filter: 1,
        mip_filter: 0,
        address_modes: [2, 2, 2],
        max_anisotropy: 1.0,
        min_lod: 0.0,
        max_lod: 0.0,
        compare_enable: 0,
        compare_op: 0,
        lod_bias: 0.0,
        border_color: 0,
        unnormalized_coords: 0,
        non_seamless_cube_map: false,
    })?;

    let ubo = alloc_buf(client, 64, BUF_USAGE_UBO)?;
    client.write_buffer(ubo, 0, mat4_identity_bytes())?;

    let verts: [[f32; 9]; 9] = [
        [-0.75, -0.75, 0.5, 0.5, 0.75, 1.0, 1.0, 1.0, 1.0],
        [0.75, -0.75, 0.5, 0.5, 0.75, 1.0, 1.0, 1.0, 1.0],
        [0.0, 0.75, 0.5, 0.5, 0.75, 1.0, 1.0, 1.0, 1.0],
        [-0.5, -0.5, 0.2, 0.5, 0.25, 1.0, 0.0, 0.0, 0.5],
        [0.5, -0.5, 0.2, 0.5, 0.25, 1.0, 0.0, 0.0, 0.5],
        [0.0, 0.5, 0.2, 0.5, 0.25, 1.0, 0.0, 0.0, 0.5],
        [-0.5, -0.5, 0.8, 0.5, 0.25, 0.0, 1.0, 0.0, 1.0],
        [0.5, -0.5, 0.8, 0.5, 0.25, 0.0, 1.0, 0.0, 1.0],
        [0.0, 0.5, 0.8, 0.5, 0.25, 0.0, 1.0, 0.0, 1.0],
    ];
    let vb_bytes: Vec<u8> = verts
        .iter()
        .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
        .collect();
    let vb = alloc_buf(client, vb_bytes.len() as u64, BUF_USAGE_VERTEX)?;
    client.write_buffer(vb, 0, vb_bytes)?;

    let indices: [u16; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 8];
    let ib_bytes: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
    let ib = alloc_buf(client, ib_bytes.len() as u64, BUF_USAGE_INDEX)?;
    client.write_buffer(ib, 0, ib_bytes)?;

    let rb = alloc_buf(client, u64::from(W * H * 4), BUF_USAGE_TRANSFER_RW)?;

    let vs_spv = spv_g1_vs();
    let fs_spv = spv_g1_fs();
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let fs_id = client.upload_shader(sha256(&fs_spv), ShaderKind::SpirV, backend, fs_spv)?;

    let pipe_state = Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc {
                binding: 0,
                stride: 36,
                per_instance: false,
            }],
            attributes: vec![
                VertexAttributeDesc {
                    location: 0,
                    binding: 0,
                    format: VertexFormat::R32g32b32Sfloat,
                    offset: 0,
                },
                VertexAttributeDesc {
                    location: 1,
                    binding: 0,
                    format: VertexFormat::R32g32Sfloat,
                    offset: 12,
                },
                VertexAttributeDesc {
                    location: 2,
                    binding: 0,
                    format: VertexFormat::R32g32b32a32Sfloat,
                    offset: 20,
                },
            ],
        },
        depth: Some(Tier2DepthState {
            test_enable: true,
            write_enable: true,
            compare_op: Tier2CompareOp::Less,
            bounds_test_enable: false,
            min_depth_bounds: 0.0,
            max_depth_bounds: 1.0,
        }),
        blend: Some(Tier2BlendState {
            enable: true,
            color_src: Tier2BlendFactor::SrcAlpha,
            color_dst: Tier2BlendFactor::OneMinusSrcAlpha,
            color_op: Tier2BlendOp::Add,
            alpha_src: Tier2BlendFactor::One,
            alpha_dst: Tier2BlendFactor::Zero,
            alpha_op: Tier2BlendOp::Add,
            write_mask_rgba: [true; 4],
        }),
        sample_count: 1,
        ..Default::default()
    };
    let pipe = client.create_pipeline(
        PipelineKind::Graphics,
        vec![vs_id, fs_id],
        postcard::to_stdvec(&pipe_state)?,
    )?;

    let mut fb = client.frame_builder();
    push_copy_buf_to_img(&mut fb, tex_stage, tex_img, TW, TH)?;
    push_words(
        &mut fb,
        FrameOp::BeginRenderPass,
        &[color_img.raw(), u32::from_le_bytes([10, 20, 30, 255]), 0],
    )?;
    fb.push_bind_depth_attachment(BindDepthAttachmentCmd {
        image_id: depth_img.raw(),
        clear_value: 1.0,
    })?;
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0,
        y: 0.0,
        width: W as f32,
        height: H as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    })?;
    push_words(&mut fb, FrameOp::SetScissor, &[0, 0, W, H])?;
    fb.push_bind_descriptors(
        0,
        &[
            DescriptorWrite::uniform_buffer(0, ubo.raw(), 0, 64),
            DescriptorWrite::sampled_image(1, tex_img.raw()),
            DescriptorWrite::sampler(2, sampler.raw()),
        ],
    )?;
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0,
        buffer_id: vb.raw(),
        offset: 0,
    })?;
    fb.push_bind_index_buf(BindIndexBufCmd {
        buffer_id: ib.raw(),
        offset: 0,
        index_type: WireIndexType::Uint16,
    })?;
    fb.push_draw_indexed(DrawIndexedCmd {
        index_count: 3,
        instance_count: 1,
        first_index: 0,
        vertex_offset: 0,
        first_instance: 0,
    })?;
    fb.push_draw_indexed(DrawIndexedCmd {
        index_count: 3,
        instance_count: 1,
        first_index: 3,
        vertex_offset: 0,
        first_instance: 0,
    })?;
    fb.push_draw_indexed(DrawIndexedCmd {
        index_count: 3,
        instance_count: 1,
        first_index: 6,
        vertex_offset: 0,
        first_instance: 0,
    })?;
    fb.push(FrameOp::EndRenderPass, &[])?;
    push_copy_img_to_buf(&mut fb, color_img, rb, W, H)?;

    *tl += 1;
    client.submit_frame(fence, fb, *tl)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "G1 fence timeout");

    let px = client.read_buffer(rb, 0, u64::from(W * H * 4))?;
    let at = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    };
    let corner = at(4, 4);
    let center = at(128, 128);
    let outer_tri = at(128, 60);
    ensure!(
        corner == [10, 20, 30, 255],
        "G1 corner mismatch: corner={corner:?} center={center:?} outer_tri={outer_tri:?}"
    );
    ensure!(
        center[0] >= 115 && center[0] <= 140 && center[1] <= 15 && center[2] >= 115 && center[2] <= 140,
        "G1 center blended/depth pixel mismatch: corner={corner:?} center={center:?} outer_tri={outer_tri:?}"
    );
    ensure!(
        outer_tri[2] > 230 && outer_tri[0] < 20,
        "G1 outer z=0.5 triangle mismatch: corner={corner:?} center={center:?} outer_tri={outer_tri:?}"
    );
    println!("PASS G1: textured alpha-blended depth-tested 256x256 indexed pass (center={center:?}, outer={outer_tri:?})");
    Ok(())
}

// ─── G2: MRT + Dynamic State + CopyBuffer (DMA) + DispatchIndirect + DrawIndexedIndirect ───

fn spv_g2_mrt_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v3 = b.type_vector(f32_t, 3);
    let v4 = b.type_vector(f32_t, 4);
    let p_in = b.type_pointer(None, StorageClass::Input, v3);
    let p_out = b.type_pointer(None, StorageClass::Output, v4);
    let in_pos = b.variable(p_in, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);

    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p = b.load(v3, None, in_pos, None, []).unwrap();
    let px = b.composite_extract(f32_t, None, p, [0]).unwrap();
    let py = b.composite_extract(f32_t, None, p, [1]).unwrap();
    let pz = b.composite_extract(f32_t, None, p, [2]).unwrap();
    let p4 = b.composite_construct(v4, None, [px, py, pz, cf1]).unwrap();
    b.store(out_pos, p4, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, m, "main", [in_pos, out_pos]);
    assemble(b)
}

fn spv_g2_mrt_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4 = b.type_vector(f32_t, 4);
    let p_out = b.type_pointer(None, StorageClass::Output, v4);
    let out0 = b.variable(p_out, None, StorageClass::Output, None);
    let out1 = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out0, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out1, Decoration::Location, [Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let c1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let red = b.constant_composite(v4, [c1, c0, c0, c1]);
    let green = b.constant_composite(v4, [c0, c1, c0, c1]);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(out0, red, None, []).unwrap();
    b.store(out1, green, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [out0, out1]);
    b.execution_mode(m, ExecutionMode::OriginUpperLeft, []);
    assemble(b)
}

fn spv_g2_fill_compute(local_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let v3u = b.type_vector(u32_t, 3);
    let arr = b.type_runtime_array(u32_t);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_blk = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo = b.variable(p_blk, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c_bias = b.constant_bit32(u32_t, 0x1000);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let idx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let val = b.i_add(u32_t, None, idx, c_bias).unwrap();
    let ptr = b.access_chain(p_u32, None, ssbo, [c0, idx]).unwrap();
    b.store(ptr, val, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [ssbo, v_gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [local_x, 1, 1]);
    assemble(b)
}

fn run_g2(client: &mut GpuClient, backend: BackendId, fence: ResourceId, tl: &mut u64) -> Result<()> {
    const W: u32 = 64;
    const H: u32 = 64;

    let mrt0 = alloc_img(client, W, H, 37, 0x11)?;
    let mrt1 = alloc_img(client, W, H, 37, 0x11)?;
    let rb0 = alloc_buf(client, u64::from(W * H * 4), BUF_USAGE_TRANSFER_RW)?;
    let rb1 = alloc_buf(client, u64::from(W * H * 4), BUF_USAGE_TRANSFER_RW)?;

    let mut ind_words: Vec<u32> = Vec::new();
    ind_words.extend_from_slice(&[2, 1, 1]);
    ind_words.extend_from_slice(&[3, 1, 0, 0, 0]);
    let ind_bytes: Vec<u8> = ind_words.into_iter().flat_map(u32::to_le_bytes).collect();
    let src_ind = alloc_buf(client, ind_bytes.len() as u64, BUF_USAGE_STORAGE_RW)?;
    client.write_buffer(src_ind, 0, ind_bytes.clone())?;
    let dst_ind = alloc_buf(client, ind_bytes.len() as u64, BUF_USAGE_STORAGE_RW)?;
    let ssbo_out = alloc_buf(client, 128 * 4, BUF_USAGE_STORAGE_RW)?;

    let verts: [[f32; 3]; 6] = [
        [-0.9, -0.7, 0.0],
        [-0.2, -0.7, 0.0],
        [-0.55, 0.7, 0.0],
        [0.2, -0.7, 0.0],
        [0.9, -0.7, 0.0],
        [0.55, 0.7, 0.0],
    ];
    let vb = alloc_buf(client, 6 * 12, BUF_USAGE_VERTEX)?;
    client.write_buffer(
        vb,
        0,
        verts
            .iter()
            .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
            .collect(),
    )?;
    let idx_bytes: Vec<u8> = [0u16, 1, 2, 3, 4, 5]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();
    let ib = alloc_buf(client, idx_bytes.len() as u64, BUF_USAGE_INDEX)?;
    client.write_buffer(ib, 0, idx_bytes)?;

    let comp_spv = spv_g2_fill_compute(64);
    let comp_sh = client.upload_shader(sha256(&comp_spv), ShaderKind::SpirV, backend, comp_spv)?;
    let comp_pipe = client.create_pipeline(
        PipelineKind::Compute,
        vec![comp_sh],
        postcard::to_stdvec(&Tier2ComputeStateBlob {
            local_size_x: 64,
            local_size_y: 1,
            local_size_z: 1,
            ..Default::default()
        })?,
    )?;

    let vs_spv = spv_g2_mrt_vs();
    let fs_spv = spv_g2_mrt_fs();
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let fs_id = client.upload_shader(sha256(&fs_spv), ShaderKind::SpirV, backend, fs_spv)?;
    let gfx_state = Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc {
                binding: 0,
                stride: 12,
                per_instance: false,
            }],
            attributes: vec![VertexAttributeDesc {
                location: 0,
                binding: 0,
                format: VertexFormat::R32g32b32Sfloat,
                offset: 0,
            }],
        },
        blend: Some(Tier2BlendState::default()),
        blend_extra: vec![Tier2BlendState::default()],
        raster: Some(Tier2RasterState {
            cull_mode: Tier2CullMode::None,
            front_face: Tier2FrontFace::CounterClockwise,
            ..Default::default()
        }),
        sample_count: 1,
        ..Default::default()
    };
    let gfx_pipe = client.create_pipeline(
        PipelineKind::Graphics,
        vec![vs_id, fs_id],
        postcard::to_stdvec(&gfx_state)?,
    )?;

    let mut fb = client.frame_builder();
    fb.push_copy_buffer(&CopyBufferCmd {
        src_buffer_id: src_ind.raw(),
        dst_buffer_id: dst_ind.raw(),
        regions: vec![BufferCopyRegion {
            src_offset: 0,
            dst_offset: 0,
            size: ind_bytes.len() as u64,
        }],
    })?;
    push_barrier(&mut fb)?;
    fb.push(FrameOp::BindPipeline, &comp_pipe.raw().to_le_bytes())?;
    fb.push_bind_storage_buffers(&[(0, ssbo_out.raw())])?;
    let mut disp_ind = [0u8; 16];
    disp_ind[0..4].copy_from_slice(&dst_ind.raw().to_le_bytes());
    fb.push(FrameOp::DispatchIndirect, &disp_ind)?;
    push_barrier(&mut fb)?;

    push_words(
        &mut fb,
        FrameOp::BeginRenderPass,
        &[mrt0.raw(), u32::from_le_bytes([5, 5, 5, 255]), 0],
    )?;
    push_words(&mut fb, FrameOp::BindColorAttachments, &[1, mrt1.raw()])?;
    fb.push(FrameOp::BindPipeline, &gfx_pipe.raw().to_le_bytes())?;
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0,
        y: 0.0,
        width: W as f32,
        height: H as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    })?;
    push_words(&mut fb, FrameOp::SetScissor, &[0, 0, W, H])?;
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0,
        buffer_id: vb.raw(),
        offset: 0,
    })?;
    fb.push_bind_index_buf(BindIndexBufCmd {
        buffer_id: ib.raw(),
        offset: 0,
        index_type: WireIndexType::Uint16,
    })?;

    // Input vertices are Clockwise in Vulkan Y-down screen space:
    // Draw 1 sets FrontFace = CCW (0) + CullMode = Back (2) -> culled.
    push_words(&mut fb, FrameOp::SetCullMode, &[2])?;
    push_words(&mut fb, FrameOp::SetFrontFace, &[0])?;
    fb.push_draw(DrawCmd {
        vertex_count: 3,
        instance_count: 1,
        first_vertex: 0,
        first_instance: 0,
    })?;

    // Draw 2 sets FrontFace = CW (1) + CullMode = Back (2) -> drawn.
    fb.push_bind_index_buf(BindIndexBufCmd {
        buffer_id: ib.raw(),
        offset: 6,
        index_type: WireIndexType::Uint16,
    })?;
    push_words(&mut fb, FrameOp::SetFrontFace, &[1])?;
    fb.push_draw_indexed_indirect(DrawIndexedIndirectCmd {
        buffer_id: dst_ind.raw(),
        offset: 12,
        draw_count: 1,
        stride: 20,
    })?;
    fb.push(FrameOp::EndRenderPass, &[])?;

    push_copy_img_to_buf(&mut fb, mrt0, rb0, W, H)?;
    push_copy_img_to_buf(&mut fb, mrt1, rb1, W, H)?;

    *tl += 1;
    client.submit_frame(fence, fb, *tl)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "G2 fence timeout");

    let ssbo_bytes = client.read_buffer(ssbo_out, 0, 128 * 4)?;
    for i in 0..128u32 {
        let off = (i * 4) as usize;
        let got = u32::from_le_bytes(ssbo_bytes[off..off + 4].try_into()?);
        ensure!(got == 0x1000 + i, "G2 DispatchIndirect mismatch at {i}: {got:#x}");
    }

    let px0 = client.read_buffer(rb0, 0, u64::from(W * H * 4))?;
    let px1 = client.read_buffer(rb1, 0, u64::from(W * H * 4))?;
    let sample = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    let left0 = sample(&px0, 14, 32);
    let right0 = sample(&px0, 50, 32);
    let right1 = sample(&px1, 50, 32);
    ensure!(left0 == [5, 5, 5, 255], "G2 culled left triangle should stay clear: {left0:?}");
    ensure!(right0 == [255, 0, 0, 255], "G2 MRT0 right mismatch: {right0:?}");
    ensure!(right1 == [0, 255, 0, 255], "G2 MRT1 right mismatch: {right1:?}");
    println!("PASS G2: MRT + dynamic cull/front-face + CopyBuffer DMA + DispatchIndirect + DrawIndexedIndirect");
    Ok(())
}

// ─── G3: Storage Image (IMAGE_LOAD/STORE) + IMAGE_SAMPLE_L Compute Filter ───

fn spv_g3_sample_and_store() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::ImageQuery);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let v2f = b.type_vector(f32_t, 2);
    let v2i = b.type_vector(i32_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v4f = b.type_vector(f32_t, 4);

    let img_s_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_t = b.type_sampler();
    let si_t = b.type_sampled_image(img_s_t);
    let img_st_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);

    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_s_t);
    let p_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_t);
    let p_stor = b.type_pointer(None, StorageClass::UniformConstant, img_st_t);
    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    let v_samp = b.variable(p_samp, None, StorageClass::UniformConstant, None);
    let v_stor = b.variable(p_stor, None, StorageClass::UniformConstant, None);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_samp, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_samp, Decoration::Binding, [Operand::LiteralBit32(1)]);
    b.decorate(v_stor, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_stor, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0f = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let c05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let c1f = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let c64f = b.constant_bit32(f32_t, 64.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let gy = b.composite_extract(u32_t, None, gid, [1]).unwrap();
    let gxi = b.bitcast(i32_t, None, gx).unwrap();
    let gyi = b.bitcast(i32_t, None, gy).unwrap();
    let ixy = b.composite_construct(v2i, None, [gxi, gyi]).unwrap();
    let gxf = b.convert_u_to_f(f32_t, None, gx).unwrap();
    let gyf = b.convert_u_to_f(f32_t, None, gy).unwrap();
    let gxf_h = b.f_add(f32_t, None, gxf, c05).unwrap();
    let gyf_h = b.f_add(f32_t, None, gyf, c05).unwrap();
    let u = b.f_div(f32_t, None, gxf_h, c64f).unwrap();
    let v = b.f_div(f32_t, None, gyf_h, c64f).unwrap();
    let uv = b.composite_construct(v2f, None, [u, v]).unwrap();

    let img = b.load(img_s_t, None, v_img, None, []).unwrap();
    let samp = b.load(samp_t, None, v_samp, None, []).unwrap();
    let stor = b.load(img_st_t, None, v_stor, None, []).unwrap();
    let si = b.sampled_image(si_t, None, img, samp).unwrap();
    let s = b
        .image_sample_explicit_lod(v4f, None, si, uv, ImageOperands::LOD, [Operand::IdRef(c0f)])
        .unwrap();
    let r = b.composite_extract(f32_t, None, s, [0]).unwrap();
    let g = b.composite_extract(f32_t, None, s, [1]).unwrap();
    let bl = b.composite_extract(f32_t, None, s, [2]).unwrap();
    let out = b.composite_construct(v4f, None, [bl, g, r, c1f]).unwrap();
    b.image_write(stor, ixy, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_img, v_samp, v_stor, v_gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [8, 8, 1]);
    assemble(b)
}

fn spv_g3_image_load_scale() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let v2i = b.type_vector(i32_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v4f = b.type_vector(f32_t, 4);

    let img_st_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);
    let p_stor = b.type_pointer(None, StorageClass::UniformConstant, img_st_t);
    let v_stor = b.variable(p_stor, None, StorageClass::UniformConstant, None);
    b.decorate(v_stor, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_stor, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c_half = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let c1f = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let gx_u = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let gy_u = b.composite_extract(u32_t, None, gid, [1]).unwrap();
    let gx = b.bitcast(i32_t, None, gx_u).unwrap();
    let gy = b.bitcast(i32_t, None, gy_u).unwrap();
    let ixy = b.composite_construct(v2i, None, [gx, gy]).unwrap();
    let stor = b.load(img_st_t, None, v_stor, None, []).unwrap();
    let cur = b.image_read(v4f, None, stor, ixy, None, []).unwrap();
    let cur_r = b.composite_extract(f32_t, None, cur, [0]).unwrap();
    let r = b.f_mul(f32_t, None, cur_r, c_half).unwrap();
    let g = b.composite_extract(f32_t, None, cur, [1]).unwrap();
    let bl = b.composite_extract(f32_t, None, cur, [2]).unwrap();
    let out = b.composite_construct(v4f, None, [r, g, bl, c1f]).unwrap();
    b.image_write(stor, ixy, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_stor, v_gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [8, 8, 1]);
    assemble(b)
}

fn run_g3(client: &mut GpuClient, backend: BackendId, fence: ResourceId, tl: &mut u64) -> Result<()> {
    const W: u32 = 64;
    const H: u32 = 64;
    let src_img = alloc_img(client, W, H, 37, 0x06)?;
    let dst_img = alloc_img(client, W, H, 37, 0x0b)?;

    let mut px = Vec::with_capacity((W * H * 4) as usize);
    for _y in 0..H {
        for x in 0..W {
            if x < 32 {
                px.extend_from_slice(&[40, 120, 200, 255]);
            } else {
                px.extend_from_slice(&[10, 220, 160, 255]);
            }
        }
    }
    client.write_image(src_img, W * 4, px)?;
    let samp = client.create_sampler(SamplerCreatePayload {
        sampler_id: ResourceId(0),
        min_filter: 0,
        mag_filter: 0,
        mip_filter: 0,
        address_modes: [2, 2, 2],
        max_anisotropy: 1.0,
        min_lod: 0.0,
        max_lod: 0.0,
        compare_enable: 0,
        compare_op: 0,
        lod_bias: 0.0,
        border_color: 0,
        unnormalized_coords: 0,
        non_seamless_cube_map: false,
    })?;

    let spv1 = spv_g3_sample_and_store();
    let spv2 = spv_g3_image_load_scale();
    let s1 = client.upload_shader(sha256(&spv1), ShaderKind::SpirV, backend, spv1)?;
    let s2 = client.upload_shader(sha256(&spv2), ShaderKind::SpirV, backend, spv2)?;
    let blob = postcard::to_stdvec(&Tier2ComputeStateBlob {
        local_size_x: 8,
        local_size_y: 8,
        local_size_z: 1,
        ..Default::default()
    })?;
    let p1 = client.create_pipeline(PipelineKind::Compute, vec![s1], blob.clone())?;
    let p2 = client.create_pipeline(PipelineKind::Compute, vec![s2], blob)?;
    let rb = alloc_buf(client, u64::from(W * H * 4), BUF_USAGE_TRANSFER_RW)?;

    let mut fb = client.frame_builder();
    fb.push(FrameOp::BindPipeline, &p1.raw().to_le_bytes())?;
    fb.push_bind_descriptors(
        0,
        &[
            DescriptorWrite::sampled_image(0, src_img.raw()),
            DescriptorWrite::sampler(1, samp.raw()),
            DescriptorWrite::storage_image(2, dst_img.raw()),
        ],
    )?;
    fb.push_dispatch(DispatchCmd {
        group_count_x: 8,
        group_count_y: 8,
        group_count_z: 1,
    })?;
    push_barrier(&mut fb)?;
    fb.push(FrameOp::BindPipeline, &p2.raw().to_le_bytes())?;
    fb.push_bind_descriptors(0, &[DescriptorWrite::storage_image(0, dst_img.raw())])?;
    fb.push_dispatch(DispatchCmd {
        group_count_x: 8,
        group_count_y: 8,
        group_count_z: 1,
    })?;
    push_barrier(&mut fb)?;
    push_copy_img_to_buf(&mut fb, dst_img, rb, W, H)?;

    *tl += 1;
    client.submit_frame(fence, fb, *tl)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "G3 fence timeout");

    let out = client.read_buffer(rb, 0, u64::from(W * H * 4))?;
    let at = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [out[i], out[i + 1], out[i + 2], out[i + 3]]
    };
    let l = at(10, 10);
    let r = at(50, 50);
    ensure!(
        (96..=104).contains(&l[0]) && (116..=124).contains(&l[1]) && (36..=44).contains(&l[2]),
        "G3 left pixel mismatch: {l:?}"
    );
    ensure!(
        (76..=84).contains(&r[0]) && (216..=224).contains(&r[1]) && (6..=14).contains(&r[2]),
        "G3 right pixel mismatch: {r:?}"
    );
    println!("PASS G3: IMAGE_SAMPLE_L + IMAGE_LOAD + IMAGE_STORE compute filter (L={l:?}, R={r:?})");
    Ok(())
}

// ─── G4: Hardware VK_KHR_ray_query (IMAGE_BVH8_INTERSECT_RAY) ─────────

fn spv_g4_ray_query() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_query");
    b.capability(Capability::Shader);
    b.capability(Capability::RayQueryKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let f32_t = b.type_float(32, None);
    let u32_t = b.type_int(32, 0);
    let v2f = b.type_vector(f32_t, 2);
    let v3f = b.type_vector(f32_t, 3);
    let v3u = b.type_vector(u32_t, 3);
    let v4u = b.type_vector(u32_t, 4);
    let as_t = b.type_acceleration_structure_khr();
    let rq_t = b.type_ray_query_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let p_rq = b.type_pointer(None, StorageClass::Private, rq_t);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let rq_prim = b.variable(p_rq, None, StorageClass::Private, None);
    let rq_shad = b.variable(p_rq, None, StorageClass::Private, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let arr = b.type_runtime_array(v4u);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_blk = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_v4u = b.type_pointer(None, StorageClass::StorageBuffer, v4u);
    let ssbo_rays = b.variable(p_blk, None, StorageClass::StorageBuffer, None);
    let ssbo_out = b.variable(p_blk, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_rays, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_rays, Decoration::Binding, [Operand::LiteralBit32(1)]);
    b.decorate(ssbo_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_out, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c8 = b.constant_bit32(u32_t, 8);
    let c16 = b.constant_bit32(u32_t, 16);
    let cmask = b.constant_bit32(u32_t, 0xff);
    let c_true = b.constant_true(bool_t);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 20.0f32.to_bits());
    let dir_prim = b.constant_composite(v3f, [cf0, cf0, cfn1]);
    let dir_shad = b.constant_composite(v3f, [cf0, cf0, cf1]);
    let c_z_shad = b.constant_bit32(f32_t, 0.05f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let idx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let pr = b.access_chain(p_v4u, None, ssbo_rays, [c0, idx]).unwrap();
    let ray_u = b.load(v4u, None, pr, None, []).unwrap();
    let rx_u = b.composite_extract(u32_t, None, ray_u, [0]).unwrap();
    let ry_u = b.composite_extract(u32_t, None, ray_u, [1]).unwrap();
    let rz_u = b.composite_extract(u32_t, None, ray_u, [2]).unwrap();
    let ox = b.bitcast(f32_t, None, rx_u).unwrap();
    let oy = b.bitcast(f32_t, None, ry_u).unwrap();
    let oz = b.bitcast(f32_t, None, rz_u).unwrap();
    let orig = b.composite_construct(v3f, None, [ox, oy, oz]).unwrap();

    b.ray_query_initialize_khr(rq_prim, accel, c0, cmask, orig, ctmin, dir_prim, ctmax).unwrap();
    let lh0 = b.id();
    let lb0 = b.id();
    let lc0 = b.id();
    let lm0 = b.id();
    b.branch(lh0).unwrap();
    b.begin_block(Some(lh0)).unwrap();
    let p0 = b.ray_query_proceed_khr(bool_t, None, rq_prim).unwrap();
    b.loop_merge(lm0, lc0, LoopControl::MAX_ITERATIONS, [Operand::LiteralBit32(64)]).unwrap();
    b.branch_conditional(p0, lb0, lm0, []).unwrap();
    b.begin_block(Some(lb0)).unwrap();
    b.ray_query_confirm_intersection_khr(rq_prim).unwrap();
    b.branch(lc0).unwrap();
    b.begin_block(Some(lc0)).unwrap();
    b.branch(lh0).unwrap();

    b.begin_block(Some(lm0)).unwrap();
    let p_type = b.ray_query_get_intersection_type_khr(u32_t, None, rq_prim, c_true).unwrap();
    let p_t = b.ray_query_get_intersection_tkhr(f32_t, None, rq_prim, c_true).unwrap();
    let p_bary = b.ray_query_get_intersection_barycentrics_khr(v2f, None, rq_prim, c_true).unwrap();
    let p_cidx = b.ray_query_get_intersection_instance_custom_index_khr(u32_t, None, rq_prim, c_true).unwrap();
    let p_prim_id = b.ray_query_get_intersection_primitive_index_khr(u32_t, None, rq_prim, c_true).unwrap();

    let sorig = b.composite_construct(v3f, None, [ox, oy, c_z_shad]).unwrap();
    b.ray_query_initialize_khr(rq_shad, accel, c0, cmask, sorig, ctmin, dir_shad, ctmax).unwrap();
    let lh1 = b.id();
    let lb1 = b.id();
    let lc1 = b.id();
    let lm1 = b.id();
    b.branch(lh1).unwrap();
    b.begin_block(Some(lh1)).unwrap();
    let p1 = b.ray_query_proceed_khr(bool_t, None, rq_shad).unwrap();
    b.loop_merge(lm1, lc1, LoopControl::MAX_ITERATIONS, [Operand::LiteralBit32(64)]).unwrap();
    b.branch_conditional(p1, lb1, lm1, []).unwrap();
    b.begin_block(Some(lb1)).unwrap();
    b.ray_query_confirm_intersection_khr(rq_shad).unwrap();
    b.branch(lc1).unwrap();
    b.begin_block(Some(lc1)).unwrap();
    b.branch(lh1).unwrap();

    b.begin_block(Some(lm1)).unwrap();
    let s_type = b.ray_query_get_intersection_type_khr(u32_t, None, rq_shad, c_true).unwrap();

    let s_sh = b.shift_left_logical(u32_t, None, s_type, c8).unwrap();
    let pid_sh = b.shift_left_logical(u32_t, None, p_prim_id, c16).unwrap();
    let ps = b.bitwise_or(u32_t, None, p_type, s_sh).unwrap();
    let meta = b.bitwise_or(u32_t, None, ps, pid_sh).unwrap();
    let t_u = b.bitcast(u32_t, None, p_t).unwrap();
    let bx = b.composite_extract(f32_t, None, p_bary, [0]).unwrap();
    let bx_u = b.bitcast(u32_t, None, bx).unwrap();
    let packed = b.composite_construct(v4u, None, [meta, t_u, bx_u, p_cidx]).unwrap();
    let po = b.access_chain(p_v4u, None, ssbo_out, [c0, idx]).unwrap();
    b.store(po, packed, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_as, rq_prim, rq_shad, ssbo_rays, ssbo_out, v_gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [4, 1, 1]);
    assemble(b)
}

fn run_g4(client: &mut GpuClient, backend: BackendId, fence: ResourceId, tl: &mut u64) -> Result<()> {
    let tris = [
        [[0.0f32, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
        [[0.0f32, 0.0, 0.0], [0.6, 0.0, 0.0], [0.0, 0.6, 0.0]],
    ];
    let id_xform = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    let occ_xform = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 2.0]];
    let instances = [(id_xform, 10), (occ_xform, 20 | (1 << 16))];
    let (tlas_id, _blas0, _blas0_va, _keep) =
        build_blas_and_tlas(client, fence, tl, &tris, &instances)?;

    let rays: [[f32; 4]; 4] = [
        [0.15, 0.15, 1.0, 0.0],
        [0.80, 0.20, 1.0, 0.0],
        [5.00, 5.00, 1.0, 0.0],
        [0.40, 0.40, 1.5, 0.0],
    ];
    let rays_bytes: Vec<u8> = rays
        .iter()
        .flat_map(|r| r.iter().flat_map(|f| f.to_le_bytes()))
        .collect();
    let rays_buf = alloc_buf(client, rays_bytes.len() as u64, BUF_USAGE_STORAGE_RW)?;
    client.write_buffer(rays_buf, 0, rays_bytes)?;
    let out_buf = alloc_buf(client, 4 * 16, BUF_USAGE_STORAGE_RW)?;

    let spv = spv_g4_ray_query();
    let sh = client.upload_shader(sha256(&spv), ShaderKind::SpirV, backend, spv)?;
    let pipe = client.create_pipeline(
        PipelineKind::Compute,
        vec![sh],
        postcard::to_stdvec(&Tier2ComputeStateBlob {
            local_size_x: 4,
            local_size_y: 1,
            local_size_z: 1,
            ..Default::default()
        })?,
    )?;

    let mut fb = client.frame_builder();
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_bind_descriptors(
        0,
        &[
            DescriptorWrite::acceleration_structure(0, tlas_id.raw()),
            DescriptorWrite::storage_buffer(1, rays_buf.raw(), 0, 0),
            DescriptorWrite::storage_buffer(2, out_buf.raw(), 0, 0),
        ],
    )?;
    fb.push_dispatch(DispatchCmd {
        group_count_x: 1,
        group_count_y: 1,
        group_count_z: 1,
    })?;

    *tl += 1;
    client.submit_frame(fence, fb, *tl)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "G4 fence timeout");

    let out = client.read_buffer(out_buf, 0, 4 * 16)?;
    let rd = |ray: usize| -> (u32, u32, u32, f32, f32, u32) {
        let b = ray * 16;
        let meta = u32::from_le_bytes(out[b..b + 4].try_into().unwrap());
        let ptype = meta & 0xff;
        let stype = (meta >> 8) & 0xff;
        let pid = (meta >> 16) & 0xffff;
        let t = f32::from_le_bytes(out[b + 4..b + 8].try_into().unwrap());
        let bu = f32::from_le_bytes(out[b + 8..b + 12].try_into().unwrap());
        let cidx = u32::from_le_bytes(out[b + 12..b + 16].try_into().unwrap());
        (ptype, stype, pid, t, bu, cidx)
    };

    let r0 = rd(0);
    let r1 = rd(1);
    let r2 = rd(2);
    let r3 = rd(3);
    ensure!(r0.0 == 1 && r0.1 == 1 && (r0.3 - 1.0).abs() < 1e-3 && r0.5 == 10, "G4 ray0 shadowed mismatch: {r0:?}");
    ensure!(r1.0 == 1 && r1.1 == 0 && (r1.3 - 1.0).abs() < 1e-3 && (r1.4 - 0.4).abs() < 1e-3 && r1.5 == 10, "G4 ray1 unshadowed mismatch: {r1:?}");
    ensure!(r2.0 == 0, "G4 ray2 miss mismatch: {r2:?}");
    ensure!(r3.0 == 1 && (r3.3 - 1.5).abs() < 1e-3 && (r3.4 - 0.2).abs() < 1e-3 && r3.2 == 0, "G4 ray3 bary/t mismatch: {r3:?}");
    println!("PASS G4: hardware VK_KHR_ray_query BVH8 BLAS+TLAS primary+shadow (r0={r0:?}, r1={r1:?}, r3={r3:?})");
    Ok(())
}

// ─── G5: Hardware VK_KHR_ray_tracing_pipeline (RayGen + ClosestHit + Miss + SBT) ───

fn spv_g5_raygen() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let v2i = b.type_vector(i32_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_t);
    let p_pay = b.type_pointer(None, StorageClass::RayPayloadKHR, v4f);
    let p_lid = b.type_pointer(None, StorageClass::Input, v3u);
    let p_lsz = b.type_pointer(None, StorageClass::Input, v3u);

    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    let v_pay = b.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    let v_lid = b.variable(p_lid, None, StorageClass::Input, None);
    let v_lsz = b.variable(p_lsz, None, StorageClass::Input, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(1)]);
    b.decorate(v_lid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchIdKHR)]);
    b.decorate(v_lsz, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchSizeKHR)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cmask = b.constant_bit32(u32_t, 0xff);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
    let c64f = b.constant_bit32(f32_t, 64.0f32.to_bits());
    let c2f = b.constant_bit32(f32_t, 2.0f32.to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 20.0f32.to_bits());
    let dir = b.constant_composite(v3f, [cf0, cf0, cfn1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let stor = b.load(img_t, None, v_img, None, []).unwrap();
    let lid = b.load(v3u, None, v_lid, None, []).unwrap();
    let _lsz = b.load(v3u, None, v_lsz, None, []).unwrap();
    let lx = b.composite_extract(u32_t, None, lid, [0]).unwrap();
    let ly = b.composite_extract(u32_t, None, lid, [1]).unwrap();
    let lxf = b.convert_u_to_f(f32_t, None, lx).unwrap();
    let lyf = b.convert_u_to_f(f32_t, None, ly).unwrap();
    let nx = b.f_div(f32_t, None, lxf, c64f).unwrap();
    let ny = b.f_div(f32_t, None, lyf, c64f).unwrap();
    let wx = b.f_mul(f32_t, None, nx, c2f).unwrap();
    let wy = b.f_mul(f32_t, None, ny, c2f).unwrap();
    let orig = b.composite_construct(v3f, None, [wx, wy, cf1]).unwrap();
    b.trace_ray_khr(accel, c0, cmask, c0, c0, c0, orig, ctmin, dir, ctmax, v_pay).unwrap();
    let col = b.load(v4f, None, v_pay, None, []).unwrap();
    let lxi = b.bitcast(i32_t, None, lx).unwrap();
    let lyi = b.bitcast(i32_t, None, ly).unwrap();
    let ixy = b.composite_construct(v2i, None, [lxi, lyi]).unwrap();
    b.image_write(stor, ixy, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::RayGenerationKHR, m, "main", [v_as, v_img, v_pay, v_lid, v_lsz]);
    assemble(b)
}

fn spv_g5_miss() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    let cz = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cb = b.constant_bit32(f32_t, 0.8f32.to_bits());
    let c1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let sky = b.constant_composite(v4f, [cz, cz, cb, c1]);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_pay, sky, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::MissKHR, m, "main", [v_pay]);
    assemble(b)
}

fn spv_g5_closest_hit() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
    let p_ha = b.type_pointer(None, StorageClass::HitAttributeKHR, v2f);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    let v_ha = b.variable(p_ha, None, StorageClass::HitAttributeKHR, None);
    let cz = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let c1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let ha = b.load(v2f, None, v_ha, None, []).unwrap();
    let bx = b.composite_extract(f32_t, None, ha, [0]).unwrap();
    let by = b.composite_extract(f32_t, None, ha, [1]).unwrap();
    let col = b.composite_construct(v4f, None, [bx, by, cz, c1]).unwrap();
    b.store(v_pay, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::ClosestHitKHR, m, "main", [v_pay, v_ha]);
    assemble(b)
}

fn run_g5(client: &mut GpuClient, backend: BackendId, fence: ResourceId, tl: &mut u64) -> Result<()> {
    const W: u32 = 64;
    const H: u32 = 64;
    let tris = [[[0.0f32, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]]];
    let id_xform = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    let (tlas_id, _, _, _keep) = build_blas_and_tlas(client, fence, tl, &tris, &[(id_xform, 1)])?;

    let rt_img = alloc_img(client, W, H, 37, 0x0b)?;
    let rb = alloc_buf(client, u64::from(W * H * 4), BUF_USAGE_TRANSFER_RW)?;

    let rg_spv = spv_g5_raygen();
    let ms_spv = spv_g5_miss();
    let ch_spv = spv_g5_closest_hit();
    let rg_sh = client.upload_shader(sha256(&rg_spv), ShaderKind::SpirV, backend, rg_spv)?;
    let ms_sh = client.upload_shader(sha256(&ms_spv), ShaderKind::SpirV, backend, ms_spv)?;
    let ch_sh = client.upload_shader(sha256(&ch_spv), ShaderKind::SpirV, backend, ch_spv)?;

    let rt_pipe = client.create_rt_pipeline(RtPipelineCreatePayload {
        pipeline_id: ResourceId(0),
        flags: 0,
        stages: vec![
            RtShaderStageDesc { stage: 0, shader_id: rg_sh, entry_point: "main".into(), spec_overrides: vec![] },
            RtShaderStageDesc { stage: 3, shader_id: ms_sh, entry_point: "main".into(), spec_overrides: vec![] },
            RtShaderStageDesc { stage: 2, shader_id: ch_sh, entry_point: "main".into(), spec_overrides: vec![] },
        ],
        groups: vec![
            RtShaderGroupDesc { group_type: 0, general_shader: 0, closest_hit_shader: u32::MAX, any_hit_shader: u32::MAX, intersection_shader: u32::MAX },
            RtShaderGroupDesc { group_type: 0, general_shader: 1, closest_hit_shader: u32::MAX, any_hit_shader: u32::MAX, intersection_shader: u32::MAX },
            RtShaderGroupDesc { group_type: 1, general_shader: u32::MAX, closest_hit_shader: 2, any_hit_shader: u32::MAX, intersection_shader: u32::MAX },
        ],
        max_ray_recursion_depth: 1,
        state_blob: vec![],
        robust_buffer_access: false,
    })?;

    let handles_resp = client.get_rt_shader_group_handles(rt_pipe, 0, 3)?;
    let hs = handles_resp.handle_size as usize;
    ensure!(hs == 32 && handles_resp.handles.len() == 96, "unexpected SBT handle size");
    let sbt_buf = alloc_buf(client, 4096, BUF_USAGE_SBT)?;
    let sbt_va = client.get_buffer_device_address(sbt_buf)?;
    let sbt_layout = SbtLayout::plan(
        sbt_va,
        SbtProperties::default(),
        &[SbtRecord::new(handles_resp.handles[0..hs].to_vec())],
        &[SbtRecord::new(handles_resp.handles[hs..2 * hs].to_vec())],
        &[SbtRecord::new(handles_resp.handles[2 * hs..3 * hs].to_vec())],
        &[],
    )
    .map_err(|e| anyhow::anyhow!("SbtLayout::plan failed: {e}"))?;
    let plan = sbt_layout
        .dispatch_plan(0, W, H, 1)
        .map_err(|e| anyhow::anyhow!("SbtLayout::dispatch_plan failed: {e}"))?;
    client.write_buffer(sbt_buf, 0, sbt_layout.bytes)?;

    let to_wire_reg = |r: atrium_rdna4_rt::SbtRegion| StridedDeviceAddressRegion {
        device_address: r.device_address,
        stride: r.stride,
        size: r.size,
    };

    let mut fb = client.frame_builder();
    fb.push(FrameOp::BindPipeline, &rt_pipe.raw().to_le_bytes())?;
    fb.push_bind_descriptors(
        0,
        &[
            DescriptorWrite::acceleration_structure(0, tlas_id.raw()),
            DescriptorWrite::storage_image(1, rt_img.raw()),
        ],
    )?;
    fb.push_trace_rays(&TraceRaysCmd {
        raygen: to_wire_reg(plan.raygen),
        miss: to_wire_reg(plan.miss),
        hit: to_wire_reg(plan.hit),
        callable: to_wire_reg(plan.callable),
        width: W,
        height: H,
        depth: 1,
    })?;
    push_barrier(&mut fb)?;
    push_copy_img_to_buf(&mut fb, rt_img, rb, W, H)?;

    *tl += 1;
    client.submit_frame(fence, fb, *tl)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "G5 fence timeout");

    let px = client.read_buffer(rb, 0, u64::from(W * H * 4))?;
    let at = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    };
    let hit_px = at(16, 16);
    let miss_px = at(48, 48);
    ensure!(
        (55..=75).contains(&hit_px[0]) && (55..=75).contains(&hit_px[1]) && hit_px[2] < 10,
        "G5 ClosestHit barycentric pixel mismatch: {hit_px:?}"
    );
    ensure!(
        miss_px[0] < 10 && miss_px[1] < 10 && (195..=215).contains(&miss_px[2]),
        "G5 Miss sky pixel mismatch: {miss_px:?}"
    );
    println!("PASS G5: hardware VK_KHR_ray_tracing_pipeline TraceRays+SBT (hit={hit_px:?}, miss={miss_px:?})");
    Ok(())
}

// ─── G6: Dynamic Rendering + Push Descriptors + ClearAttachments + CopyImage + BDA ───

fn spv_g6_ubo_tint_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let u32_t = b.type_int(32, 0);
    let v4 = b.type_vector(f32_t, 4);
    let st = b.type_struct([v4]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ubo = b.type_pointer(None, StorageClass::Uniform, st);
    let p_ubo_v4 = b.type_pointer(None, StorageClass::Uniform, v4);
    let v_ubo = b.variable(p_ubo, None, StorageClass::Uniform, None);
    b.decorate(v_ubo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ubo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_out = b.type_pointer(None, StorageClass::Output, v4);
    let out0 = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out0, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let ptr = b.access_chain(p_ubo_v4, None, v_ubo, [c0]).unwrap();
    let col = b.load(v4, None, ptr, None, []).unwrap();
    b.store(out0, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_ubo, out0]);
    b.execution_mode(m, ExecutionMode::OriginUpperLeft, []);
    assemble(b)
}

fn run_g6(client: &mut GpuClient, backend: BackendId, fence: ResourceId, tl: &mut u64) -> Result<()> {
    const W: u32 = 128;
    const H: u32 = 128;

    let canvas = alloc_img(client, W, H, 37, 0x11)?;
    let copy_dst = alloc_img(client, W, H, 37, 0x13)?;
    let rb = alloc_buf(client, u64::from(W * H * 4), BUF_USAGE_TRANSFER_RW)?;

    let ubo_green = alloc_buf(client, 16, BUF_USAGE_UBO)?;
    let ubo_red = alloc_buf(client, 16, BUF_USAGE_UBO)?;
    let green_va = client.get_buffer_device_address(ubo_green)?;
    let red_va = client.get_buffer_device_address(ubo_red)?;
    ensure!(green_va != 0 && red_va != 0 && green_va != red_va, "G6 invalid BDA {green_va:#x}/{red_va:#x}");
    client.write_buffer(
        ubo_green,
        0,
        [0.0f32, 1.0, 0.0, 1.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
    )?;
    client.write_buffer(
        ubo_red,
        0,
        [1.0f32, 0.0, 0.0, 1.0].iter().flat_map(|v| v.to_le_bytes()).collect(),
    )?;

    let verts: [[f32; 3]; 6] = [
        [-1.0, -1.0, 0.0],
        [3.0, -1.0, 0.0],
        [-1.0, 3.0, 0.0],
        [-0.2, -0.2, 0.0],
        [0.2, -0.2, 0.0],
        [0.0, 0.2, 0.0],
    ];
    let vb = alloc_buf(client, 6 * 12, BUF_USAGE_VERTEX)?;
    client.write_buffer(
        vb,
        0,
        verts.iter().flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes())).collect(),
    )?;

    let vs_spv = spv_g2_mrt_vs();
    let fs_spv = spv_g6_ubo_tint_fs();
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let fs_id = client.upload_shader(sha256(&fs_spv), ShaderKind::SpirV, backend, fs_spv)?;
    let gfx_state = Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc {
                binding: 0,
                stride: 12,
                per_instance: false,
            }],
            attributes: vec![VertexAttributeDesc {
                location: 0,
                binding: 0,
                format: VertexFormat::R32g32b32Sfloat,
                offset: 0,
            }],
        },
        sample_count: 1,
        ..Default::default()
    };
    let pipe = client.create_pipeline(
        PipelineKind::Graphics,
        vec![vs_id, fs_id],
        postcard::to_stdvec(&gfx_state)?,
    )?;

    let mut clear_val = [0u8; 16];
    for (i, &c) in [1.0f32, 0.5, 0.0, 1.0].iter().enumerate() {
        clear_val[i * 4..i * 4 + 4].copy_from_slice(&c.to_le_bytes());
    }

    let mut fb = client.frame_builder();
    push_words(&mut fb, FrameOp::BeginRenderPass, &[canvas.raw(), 0, 0])?;
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0,
        y: 0.0,
        width: W as f32,
        height: H as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    })?;
    push_words(&mut fb, FrameOp::SetScissor, &[0, 0, W, H])?;
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0,
        buffer_id: vb.raw(),
        offset: 0,
    })?;
    fb.push_bind_descriptors(0, &[DescriptorWrite::uniform_buffer(0, ubo_green.raw(), 0, 16)])?;
    fb.push_draw(DrawCmd {
        vertex_count: 3,
        instance_count: 1,
        first_vertex: 0,
        first_instance: 0,
    })?;
    fb.push_clear_attachments(&ClearAttachmentsCmd {
        attachments: vec![ClearAttachment {
            aspect_mask: 1,
            color_attachment: 0,
            clear_value: clear_val,
        }],
        rects: vec![ClearRect {
            x: 32,
            y: 32,
            width: 64,
            height: 64,
            base_array_layer: 0,
            layer_count: 1,
        }],
    })?;
    fb.push_bind_descriptors(0, &[DescriptorWrite::uniform_buffer(0, ubo_red.raw(), 0, 16)])?;
    fb.push_draw(DrawCmd {
        vertex_count: 3,
        instance_count: 1,
        first_vertex: 3,
        first_instance: 0,
    })?;
    fb.push(FrameOp::EndRenderPass, &[])?;

    fb.push_copy_image(&CopyImageCmd {
        src_image_id: canvas.raw(),
        dst_image_id: copy_dst.raw(),
        src_layout: 6,
        dst_layout: 7,
        regions: vec![ImageCopyRegion {
            src_subresource: ImageSubresourceLayers {
                aspect_mask: 1,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            src_offset: [0, 0, 0],
            dst_subresource: ImageSubresourceLayers {
                aspect_mask: 1,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            dst_offset: [0, 0, 0],
            extent: [W, H, 1],
        }],
    })?;
    push_copy_img_to_buf(&mut fb, copy_dst, rb, W, H)?;

    *tl += 1;
    client.submit_frame(fence, fb, *tl)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "G6 fence timeout");

    let px = client.read_buffer(rb, 0, u64::from(W * H * 4))?;
    let at = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2], px[i + 3]]
    };
    let green_px = at(10, 10);
    let orange_px = at(36, 36);
    let red_px = at(64, 64);
    ensure!(green_px == [0, 255, 0, 255], "G6 full-screen green mismatch: {green_px:?}");
    ensure!(orange_px == [255, 128, 0, 255], "G6 ClearAttachments orange mismatch: {orange_px:?}");
    ensure!(red_px == [255, 0, 0, 255], "G6 post-clear red triangle mismatch: {red_px:?}");
    println!("PASS G6: dynamic rendering + ClearAttachments + CopyImage + BDA ({green_va:#x}/{red_va:#x})");
    Ok(())
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let conn = Connection::connect(&args.socket).with_context(|| format!("connect {}", args.socket))?;
    let mut client = GpuClient::new(conn);
    let (caps, backend) = {
        let info = client.handshake(ClientKind::VulkanIcd)?;
        (info.caps, info.backend)
    };

    let required = HandshakeResponse::CAPS_FULL_GRAPHICS
        | HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS
        | HandshakeResponse::CAPS_RAY_QUERY
        | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE;
    ensure!(
        (caps & required) == required,
        "missing required Wave A caps: got {caps:#x}, need {required:#x}"
    );

    let fence = client.create_fence()?;
    let mut timeline = 0u64;

    type WorkloadFn = (&'static str, fn(&mut GpuClient, BackendId, ResourceId, &mut u64) -> Result<()>);
    let workloads: [WorkloadFn; 6] = [
        ("G1", run_g1),
        ("G2", run_g2),
        ("G3", run_g3),
        ("G4", run_g4),
        ("G5", run_g5),
        ("G6", run_g6),
    ];

    let mut total = 0usize;
    let mut failed = 0usize;
    for (name, f) in workloads {
        if let Some(ref only) = args.only {
            if name != only {
                continue;
            }
        }
        total += 1;
        if let Err(err) = f(&mut client, backend, fence, &mut timeline) {
            failed += 1;
            println!("FAIL {name}: {err:#}");
            while let Ok(Some(ev)) = client.recv_event(Some(std::time::Duration::from_millis(5))) {
                println!("  [event after {name}]: {ev:?}");
            }
        }
    }

    let passed = total - failed;
    if failed == 0 {
        println!("RDNA4_VULKAN_RT_GATE: {passed}/{total} ALL PASS");
        Ok(())
    } else {
        println!("RDNA4_VULKAN_RT_GATE: {passed}/{total} PASS ({failed} FAILED)");
        bail!("{failed} of {total} RDNA4 Vulkan/RT gate workloads failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_gir::build::build as gir_build;
    use atrium_gir::passes::optimize as gir_opt;
    use atrium_rdna4_compiler::{compile, compile_rt_uber_kernel_with_bounds, vertex_fetch, Options, RtHitGroup, RtPipelineDesc, RtSbtConfig};
    use atrium_spv_frontend::{translate_with_options, Options as SpvOpts};

    fn spv_to_gir(bytes: &[u8]) -> atrium_gir::Function {
        aqueduct_gpu_host::shader_validator::validate_spirv_with_options(
            bytes,
            &aqueduct_gpu_host::shader_validator::ValidatorOptions {
                allow_rt_pipeline: true,
                allow_ray_query: true,
                allow_bda: true,
                allow_descriptor_indexing: true,
                allow_shader_i64_f16: true,
                allow_msaa_4x: true,
                allow_i8_i16_dot: true,
                allow_terminate_invocation: true,
                allow_multiview_subpass: true,
            },
        )
        .expect("shader_validator rejected gate SPIR-V");
        let opts = SpvOpts {
            native_subgroups: true,
            builtin_blocks: true,
            ..SpvOpts::default()
        };
        let m = translate_with_options(bytes, &opts).expect("spv-frontend failed");
        let mut f = gir_build(&m, 0).expect("gir_build failed");
        gir_opt(&mut f);
        f
    }

    #[test]
    fn gate_shaders_validate_and_compile_to_gfx12() {
        // G1 VS + FS
        let g1_vs = spv_to_gir(&spv_g1_vs());
        let g1_fs = spv_to_gir(&spv_g1_fs());
        let g1_attrs = [
            vertex_fetch::VertexAttribute { location: 0, binding: 0, format: vertex_fetch::FORMAT_R32G32B32_SFLOAT, offset: 0, stride: 36, per_instance: false, divisor: 1 },
            vertex_fetch::VertexAttribute { location: 1, binding: 0, format: vertex_fetch::FORMAT_R32G32_SFLOAT, offset: 12, stride: 36, per_instance: false, divisor: 1 },
            vertex_fetch::VertexAttribute { location: 2, binding: 0, format: vertex_fetch::FORMAT_R32G32B32A32_SFLOAT, offset: 20, stride: 36, per_instance: false, divisor: 1 },
        ];
        assert!(!vertex_fetch::compile(&g1_vs, &g1_attrs).unwrap().code.is_empty());
        let g1_fs_bin = compile(&g1_fs).unwrap();
        assert!(!g1_fs_bin.code.is_empty());
        assert_eq!(g1_fs_bin.abi.images, vec![(0, 1)]);
        assert_eq!(g1_fs_bin.abi.samplers, vec![(0, 2)]);

        // G2 MRT VS/FS + Fill Compute
        let g2_vs = spv_to_gir(&spv_g2_mrt_vs());
        let g2_fs = spv_to_gir(&spv_g2_mrt_fs());
        let g2_comp = spv_to_gir(&spv_g2_fill_compute(64));
        assert!(!vertex_fetch::compile(&g2_vs, &[vertex_fetch::PACKED_POSITION]).unwrap().code.is_empty());
        assert!(!compile(&g2_fs).unwrap().code.is_empty());
        assert!(!compile(&g2_comp).unwrap().code.is_empty());

        // G3 Storage Image + Sample Compute
        let g3_1 = spv_to_gir(&spv_g3_sample_and_store());
        let g3_2 = spv_to_gir(&spv_g3_image_load_scale());
        assert!(!compile(&g3_1).unwrap().code.is_empty());
        assert!(!compile(&g3_2).unwrap().code.is_empty());

        // G4 Ray Query
        let g4 = spv_to_gir(&spv_g4_ray_query());
        let g4_bin = compile(&g4).unwrap();
        assert_eq!(g4_bin.abi.accel_structs, vec![(0, 0)]);

        // G5 RT Uber Kernel with SBT
        let rg = spv_to_gir(&spv_g5_raygen());
        let ms = spv_to_gir(&spv_g5_miss());
        let ch = spv_to_gir(&spv_g5_closest_hit());
        let rt_bin = compile_rt_uber_kernel_with_bounds(
            &RtPipelineDesc {
                raygen: &rg,
                miss: &[&ms],
                hit_groups: &[RtHitGroup { closest_hit: Some(&ch), any_hit: None, intersection: None }],
                callables: &[],
                sbt: RtSbtConfig { sbt_buffer: Some((0xFFFF, 0)), miss_offset: 64, miss_stride: 32, hit_offset: 128, hit_stride: 32, callable_offset: 0, callable_stride: 0, handle_size: 0, pipeline_ray_flags: 0, max_ray_recursion_depth: None },
            },
            &Options::default(),
            Some(4096),
        )
        .unwrap();
        assert!(!rt_bin.code.is_empty());

        // G6 UBO Tint FS
        let g6_fs = spv_to_gir(&spv_g6_ubo_tint_fs());
        assert!(!compile(&g6_fs).unwrap().code.is_empty());
    }
}
