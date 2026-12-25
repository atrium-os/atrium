//! 6-workload bare-metal R9700 silicon gate through the Capsicum `rdna4-direct` broker.
//!
//! Workloads:
//!   1. Vector Add (16,384 f32s, 3 SSBOs, 256x64 threads) — bit-exact
//!   2. Cross-Submit Residency + Push Constants + NumWorkgroups — exact
//!   3. Workgroup LDS + OpControlBarrier + OpAtomicIAdd Reduction + GPU FillBuffer (4,096 u32s)
//!   4. UBO (StorageClass::Uniform) + OpMatrixTimesVector (mat4 * vec4, 256 vectors) — within 1e-5
//!   5. Descriptor-Table ABI (10 SSBOs -> descriptor_table == true, 256 u32s) — exact
//!   6. Direct Hardware Graphics Triangle (interpolated vertex color, 8x8 RGBA8 + clear + readback)

#![deny(clippy::undocumented_unsafe_blocks)]

use anyhow::{bail, ensure, Context, Result};
use aqueduct::Connection;
use aqueduct_gpu::frame::{
    BindDepthAttachmentCmd, DescriptorWrite, BindVertexBufCmd, DispatchCmd, DrawCmd, SetViewportCmd,
};
use aqueduct_gpu::opcodes::FrameOp;
use aqueduct_gpu::payloads::{
    BufferCreatePayload, ClientKind, ImageCreatePayload, MemoryUsage, SamplerCreatePayload,
};
use aqueduct_gpu::{
    FrameBuilder, PipelineKind, ResourceId, ShaderKind, Tier2CompareOp, Tier2ComputeStateBlob,
    Tier2DepthState, Tier2PipelineStateBlob, VertexAttributeDesc, VertexBindingDesc, VertexFormat,
    VertexInputState,
};
use aqueduct_gpu_client::GpuClient;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
    FunctionControl, MemoryModel, MemorySemantics, Scope, SelectionControl, StorageClass,
};
use sha2::{Digest, Sha256};
use std::os::unix::net::UnixStream;

const DEFAULT_SOCKET: &str = "/tmp/rdna4-broker.sock";
const BUFFER_USAGE_STORAGE_AND_TRANSFER: u32 = 0x83; // UNIFORM | STORAGE | VERTEX | TRANSFER_DST
const BUFFER_USAGE_UNIFORM: u32 = 0x10;
const BUFFER_USAGE_VERTEX: u32 = 0x80;
const DESCRIPTOR_TYPE_UNIFORM_BUFFER: u32 = 6;
const DESCRIPTOR_TYPE_STORAGE_BUFFER: u32 = 7;

fn parse_socket_arg() -> Result<String> {
    let mut args = std::env::args().skip(1);
    let mut socket = DEFAULT_SOCKET.to_string();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                socket = args.next().context("--socket requires a path")?;
            }
            "--help" | "-h" => {
                println!("usage: rdna4-direct-gate [--socket <path>]");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}"),
        }
    }
    Ok(socket)
}

fn assemble_bytes(b: Builder) -> Vec<u8> {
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

fn push_descriptor_writes(
    fb: &mut FrameBuilder,
    writes: &[(u32, u32, ResourceId)],
) -> Result<()> {
    let mut body = Vec::with_capacity(8 + 36 * writes.len());
    body.extend_from_slice(&0u32.to_le_bytes()); // set = 0
    body.extend_from_slice(&(writes.len() as u32).to_le_bytes());
    for &(binding, dtype, buf_id) in writes {
        body.extend_from_slice(&binding.to_le_bytes());
        body.extend_from_slice(&dtype.to_le_bytes());
        body.extend_from_slice(&buf_id.raw().to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // image
        body.extend_from_slice(&0u32.to_le_bytes()); // sampler
        body.extend_from_slice(&0u64.to_le_bytes()); // offset
        body.extend_from_slice(&0u64.to_le_bytes()); // range
    }
    fb.push(FrameOp::BindDescriptors, &body)?;
    Ok(())
}

fn push_constants_f32(fb: &mut FrameBuilder, val: f32) -> Result<()> {
    let mut body = Vec::with_capacity(8);
    body.push(0x20); // VK_SHADER_STAGE_COMPUTE_BIT
    body.push(0); // offset = 0
    body.extend_from_slice(&0u16.to_le_bytes()); // reserved
    body.extend_from_slice(&val.to_le_bytes());
    fb.push(FrameOp::PushConstants, &body)?;
    Ok(())
}

fn push_fill_buffer(
    fb: &mut FrameBuilder,
    buf_id: ResourceId,
    offset: u64,
    size: u64,
    word: u32,
) -> Result<()> {
    let mut body = Vec::with_capacity(28);
    body.extend_from_slice(&buf_id.raw().to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&offset.to_le_bytes());
    body.extend_from_slice(&size.to_le_bytes());
    body.extend_from_slice(&word.to_le_bytes());
    fb.push(FrameOp::FillBuffer, &body)?;
    Ok(())
}

fn push_pipeline_barrier(fb: &mut FrameBuilder) -> Result<()> {
    let body = [0u8; 20];
    fb.push(FrameOp::PipelineBarrier, &body)?;
    Ok(())
}

fn alloc_buffer(
    client: &mut GpuClient,
    size: u64,
    usage_mem: MemoryUsage,
    usage_buf: u32,
) -> Result<(ResourceId, ResourceId)> {
    let mem = client.allocate_memory(size.max(4096), usage_mem)?;
    let buf = client.create_buffer(BufferCreatePayload {
        buffer_id: ResourceId(0),
        backing_region: mem.region_id,
        region_offset: 0,
        size,
        usage: usage_buf,
    })?;
    Ok((mem.region_id, buf))
}

fn upload_compute_pipeline(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    spirv: &[u8],
    local_size_x: u32,
) -> Result<(ResourceId, ResourceId)> {
    let sh = client.upload_shader(sha256(spirv), ShaderKind::SpirV, backend, spirv.to_vec())?;
    let blob = postcard::to_stdvec(&Tier2ComputeStateBlob {
        local_size_x,
        local_size_y: 1,
        local_size_z: 1,
        ..Default::default()
    })?;
    let pipe = client.create_pipeline(PipelineKind::Compute, vec![sh], blob)?;
    Ok((sh, pipe))
}

fn declare_ssbo_f32_runtime_array(
    b: &mut Builder,
    f32_ty: u32,
    binding: u32,
) -> (u32, u32) {
    let rta = b.type_runtime_array(f32_ty);
    b.decorate(rta, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([rta]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(var, Decoration::Binding, [Operand::LiteralBit32(binding)]);
    let ptr_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_ty);
    (var, ptr_f32)
}

fn declare_ssbo_u32_runtime_array(
    b: &mut Builder,
    u32_ty: u32,
    binding: u32,
) -> (u32, u32) {
    let rta = b.type_runtime_array(u32_ty);
    b.decorate(rta, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([rta]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(var, Decoration::Binding, [Operand::LiteralBit32(binding)]);
    let ptr_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    (var, ptr_u32)
}

// ─── Workload 1 SPIR-V: out[gid] = a[gid] + b[gid] ───────────────────

fn build_spv_vec_add(local_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let v3u32 = b.type_vector(u32_ty, 3);
    let fn_void = b.type_function(void, []);

    let (ssbo_a, ptr_f32) = declare_ssbo_f32_runtime_array(&mut b, f32_ty, 0);
    let (ssbo_b, _) = declare_ssbo_f32_runtime_array(&mut b, f32_ty, 1);
    let (ssbo_c, _) = declare_ssbo_f32_runtime_array(&mut b, f32_ty, 2);

    let ptr_gid = b.type_pointer(None, StorageClass::Input, v3u32);
    let gid_var = b.variable(ptr_gid, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u32, None, gid_var, None, []).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, [0]).unwrap();
    let pa = b.access_chain(ptr_f32, None, ssbo_a, [c0, idx]).unwrap();
    let pb = b.access_chain(ptr_f32, None, ssbo_b, [c0, idx]).unwrap();
    let pc = b.access_chain(ptr_f32, None, ssbo_c, [c0, idx]).unwrap();
    let va = b.load(f32_ty, None, pa, None, []).unwrap();
    let vb = b.load(f32_ty, None, pb, None, []).unwrap();
    let sum = b.f_add(f32_ty, None, va, vb).unwrap();
    b.store(pc, sum, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [ssbo_a, ssbo_b, ssbo_c, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [local_x, 1, 1]);
    assemble_bytes(b)
}

// ─── Workload 2 SPIR-V: Pass 1 (b = a * 2.0 + push), Pass 2 (c = b + nwg.x)

fn build_spv_residency_pass1(local_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let v3u32 = b.type_vector(u32_ty, 3);
    let fn_void = b.type_function(void, []);

    let (ssbo_a, ptr_f32) = declare_ssbo_f32_runtime_array(&mut b, f32_ty, 0);
    let (ssbo_b, _) = declare_ssbo_f32_runtime_array(&mut b, f32_ty, 1);

    let push_st = b.type_struct([f32_ty]);
    b.decorate(push_st, Decoration::Block, []);
    b.member_decorate(push_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_push_st = b.type_pointer(None, StorageClass::PushConstant, push_st);
    let ptr_push_f32 = b.type_pointer(None, StorageClass::PushConstant, f32_ty);
    let push_var = b.variable(ptr_push_st, None, StorageClass::PushConstant, None);

    let ptr_gid = b.type_pointer(None, StorageClass::Input, v3u32);
    let gid_var = b.variable(ptr_gid, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let c_two = b.constant_bit32(f32_ty, 2.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u32, None, gid_var, None, []).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, [0]).unwrap();
    let pa = b.access_chain(ptr_f32, None, ssbo_a, [c0, idx]).unwrap();
    let pb = b.access_chain(ptr_f32, None, ssbo_b, [c0, idx]).unwrap();
    let pp = b.access_chain(ptr_push_f32, None, push_var, [c0]).unwrap();
    let va = b.load(f32_ty, None, pa, None, []).unwrap();
    let scale = b.load(f32_ty, None, pp, None, []).unwrap();
    let mul = b.f_mul(f32_ty, None, va, c_two).unwrap();
    let res = b.f_add(f32_ty, None, mul, scale).unwrap();
    b.store(pb, res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", [ssbo_a, ssbo_b, push_var, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [local_x, 1, 1]);
    assemble_bytes(b)
}

fn build_spv_residency_pass2(local_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let v3u32 = b.type_vector(u32_ty, 3);
    let fn_void = b.type_function(void, []);

    let (ssbo_b, ptr_f32) = declare_ssbo_f32_runtime_array(&mut b, f32_ty, 0);
    let (ssbo_c, _) = declare_ssbo_f32_runtime_array(&mut b, f32_ty, 1);

    let ptr_in = b.type_pointer(None, StorageClass::Input, v3u32);
    let gid_var = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );
    let nwg_var = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(
        nwg_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::NumWorkgroups)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u32, None, gid_var, None, []).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, [0]).unwrap();
    let nwg = b.load(v3u32, None, nwg_var, None, []).unwrap();
    let nwg_x = b.composite_extract(u32_ty, None, nwg, [0]).unwrap();
    let nwg_f = b.convert_u_to_f(f32_ty, None, nwg_x).unwrap();
    let pb = b.access_chain(ptr_f32, None, ssbo_b, [c0, idx]).unwrap();
    let pc = b.access_chain(ptr_f32, None, ssbo_c, [c0, idx]).unwrap();
    let vb = b.load(f32_ty, None, pb, None, []).unwrap();
    let res = b.f_add(f32_ty, None, vb, nwg_f).unwrap();
    b.store(pc, res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        [ssbo_b, ssbo_c, gid_var, nwg_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_x, 1, 1]);
    assemble_bytes(b)
}

// ─── Workload 3 SPIR-V: LDS tree reduction + ControlBarrier + AtomicIAdd

fn build_spv_lds_reduction(local_x: u32) -> Vec<u8> {
    assert!(local_x.is_power_of_two());
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let v3u32 = b.type_vector(u32_ty, 3);
    let fn_void = b.type_function(void, []);

    let (ssbo_in, ptr_u32) = declare_ssbo_u32_runtime_array(&mut b, u32_ty, 0);
    let (ssbo_out, _) = declare_ssbo_u32_runtime_array(&mut b, u32_ty, 1);

    let c_len = b.constant_bit32(u32_ty, local_x);
    let arr_ty = b.type_array(u32_ty, c_len);
    let ptr_arr_wg = b.type_pointer(None, StorageClass::Workgroup, arr_ty);
    let ptr_u32_wg = b.type_pointer(None, StorageClass::Workgroup, u32_ty);
    let lds_var = b.variable(ptr_arr_wg, None, StorageClass::Workgroup, None);

    let ptr_in = b.type_pointer(None, StorageClass::Input, v3u32);
    let gid_var = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );
    let lid_var = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(
        lid_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::LocalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let c_wg = b.constant_bit32(u32_ty, Scope::Workgroup as u32);
    let c_dev = b.constant_bit32(u32_ty, Scope::Device as u32);
    let c_wg_sem = b.constant_bit32(
        u32_ty,
        (MemorySemantics::WORKGROUP_MEMORY | MemorySemantics::ACQUIRE_RELEASE).bits(),
    );
    let c_none_sem = b.constant_bit32(u32_ty, 0);

    let mut stride_consts = Vec::new();
    let mut s = local_x / 2;
    while s >= 1 {
        stride_consts.push((s, b.constant_bit32(u32_ty, s)));
        s /= 2;
    }

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u32, None, gid_var, None, []).unwrap();
    let gidx = b.composite_extract(u32_ty, None, gid, [0]).unwrap();
    let lid = b.load(v3u32, None, lid_var, None, []).unwrap();
    let lidx = b.composite_extract(u32_ty, None, lid, [0]).unwrap();

    let pin = b.access_chain(ptr_u32, None, ssbo_in, [c0, gidx]).unwrap();
    let inval = b.load(u32_ty, None, pin, None, []).unwrap();
    let plds = b.access_chain(ptr_u32_wg, None, lds_var, [lidx]).unwrap();
    b.store(plds, inval, None, []).unwrap();
    b.control_barrier(c_wg, c_wg, c_wg_sem).unwrap();

    for &(_, c_stride) in &stride_consts {
        let then_blk = b.id();
        let merge_blk = b.id();
        let cond = b.u_less_than(bool_ty, None, lidx, c_stride).unwrap();
        b.selection_merge(merge_blk, SelectionControl::NONE).unwrap();
        b.branch_conditional(cond, then_blk, merge_blk, []).unwrap();

        b.begin_block(Some(then_blk)).unwrap();
        let partner = b.i_add(u32_ty, None, lidx, c_stride).unwrap();
        let p_other = b.access_chain(ptr_u32_wg, None, lds_var, [partner]).unwrap();
        let v_self = b.load(u32_ty, None, plds, None, []).unwrap();
        let v_other = b.load(u32_ty, None, p_other, None, []).unwrap();
        let v_sum = b.i_add(u32_ty, None, v_self, v_other).unwrap();
        b.store(plds, v_sum, None, []).unwrap();
        b.branch(merge_blk).unwrap();

        b.begin_block(Some(merge_blk)).unwrap();
        b.control_barrier(c_wg, c_wg, c_wg_sem).unwrap();
    }

    let atomic_blk = b.id();
    let exit_blk = b.id();
    let is_zero = b.i_equal(bool_ty, None, lidx, c0).unwrap();
    b.selection_merge(exit_blk, SelectionControl::NONE).unwrap();
    b.branch_conditional(is_zero, atomic_blk, exit_blk, []).unwrap();

    b.begin_block(Some(atomic_blk)).unwrap();
    let p0_lds = b.access_chain(ptr_u32_wg, None, lds_var, [c0]).unwrap();
    let wg_sum = b.load(u32_ty, None, p0_lds, None, []).unwrap();
    let pout = b.access_chain(ptr_u32, None, ssbo_out, [c0, c0]).unwrap();
    let _old = b
        .atomic_i_add(u32_ty, None, pout, c_dev, c_none_sem, wg_sum)
        .unwrap();
    b.branch(exit_blk).unwrap();

    b.begin_block(Some(exit_blk)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        [ssbo_in, ssbo_out, lds_var, gid_var, lid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_x, 1, 1]);
    assemble_bytes(b)
}

// ─── Workload 4 SPIR-V: UBO mat4 * SSBO vec4 -> SSBO vec4 ─────────────

fn build_spv_ubo_mat4_vec4(local_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let v3u32 = b.type_vector(u32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let mat4 = b.type_matrix(vec4, 4);
    let fn_void = b.type_function(void, []);

    let ubo_st = b.type_struct([mat4]);
    b.decorate(ubo_st, Decoration::Block, []);
    b.member_decorate(ubo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(ubo_st, 0, Decoration::ColMajor, []);
    b.member_decorate(ubo_st, 0, Decoration::MatrixStride, [Operand::LiteralBit32(16)]);
    let ptr_ubo = b.type_pointer(None, StorageClass::Uniform, ubo_st);
    let ptr_ubo_mat4 = b.type_pointer(None, StorageClass::Uniform, mat4);
    let ubo_var = b.variable(ptr_ubo, None, StorageClass::Uniform, None);
    b.decorate(ubo_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ubo_var, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let rta_v4 = b.type_runtime_array(vec4);
    b.decorate(rta_v4, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let ssbo_st = b.type_struct([rta_v4]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_v4 = b.type_pointer(None, StorageClass::StorageBuffer, vec4);

    let ssbo_in = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_in, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_in, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let ssbo_out = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_out, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let ptr_gid = b.type_pointer(None, StorageClass::Input, v3u32);
    let gid_var = b.variable(ptr_gid, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u32, None, gid_var, None, []).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, [0]).unwrap();
    let p_mat = b.access_chain(ptr_ubo_mat4, None, ubo_var, [c0]).unwrap();
    let mat = b.load(mat4, None, p_mat, None, []).unwrap();
    let p_in = b.access_chain(ptr_ssbo_v4, None, ssbo_in, [c0, idx]).unwrap();
    let vin = b.load(vec4, None, p_in, None, []).unwrap();
    let res = b.matrix_times_vector(vec4, None, mat, vin).unwrap();
    let p_out = b.access_chain(ptr_ssbo_v4, None, ssbo_out, [c0, idx]).unwrap();
    b.store(p_out, res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        [ubo_var, ssbo_in, ssbo_out, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [local_x, 1, 1]);
    assemble_bytes(b)
}

// ─── Workload 5 SPIR-V: 10 SSBOs (descriptor-table ABI) ────────────────

fn build_spv_ten_ssbo_sum(local_x: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let v3u32 = b.type_vector(u32_ty, 3);
    let fn_void = b.type_function(void, []);

    let mut inputs = Vec::with_capacity(9);
    let mut ptr_u32 = 0;
    for binding in 0..9u32 {
        let (var, p) = declare_ssbo_u32_runtime_array(&mut b, u32_ty, binding);
        inputs.push(var);
        ptr_u32 = p;
    }
    let (out_var, _) = declare_ssbo_u32_runtime_array(&mut b, u32_ty, 9);

    let ptr_gid = b.type_pointer(None, StorageClass::Input, v3u32);
    let gid_var = b.variable(ptr_gid, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c0 = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u32, None, gid_var, None, []).unwrap();
    let idx = b.composite_extract(u32_ty, None, gid, [0]).unwrap();
    let mut acc = None;
    for &var in &inputs {
        let p = b.access_chain(ptr_u32, None, var, [c0, idx]).unwrap();
        let v = b.load(u32_ty, None, p, None, []).unwrap();
        acc = Some(match acc {
            None => v,
            Some(prev) => b.i_add(u32_ty, None, prev, v).unwrap(),
        });
    }
    let p_out = b.access_chain(ptr_u32, None, out_var, [c0, idx]).unwrap();
    b.store(p_out, acc.unwrap(), None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    let mut iface = inputs;
    iface.push(out_var);
    iface.push(gid_var);
    b.entry_point(ExecutionModel::GLCompute, main, "main", iface);
    b.execution_mode(main, ExecutionMode::LocalSize, [local_x, 1, 1]);
    assemble_bytes(b)
}

// ─── Workload 6 SPIR-V: Interpolated vertex-color graphics VS + FS ─────

fn build_spv_vertex_color_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec3 = b.type_vector(f32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, []);

    let per_vertex = b.type_struct([vec4]);
    b.member_decorate(
        per_vertex,
        0,
        Decoration::BuiltIn,
        [Operand::BuiltIn(BuiltIn::Position)],
    );
    b.member_decorate(per_vertex, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, []);

    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec3 = b.type_pointer(None, StorageClass::Input, vec3);
    let ptr_in_vec4 = b.type_pointer(None, StorageClass::Input, vec4);

    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    let in_col = b.variable(ptr_in_vec4, None, StorageClass::Input, None);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let out_col = b.variable(ptr_out_vec4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(i32_ty, 0);
    let c1f = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let pos = b.load(vec3, None, in_pos, None, []).unwrap();
    let x = b.composite_extract(f32_ty, None, pos, [0]).unwrap();
    let y = b.composite_extract(f32_ty, None, pos, [1]).unwrap();
    let z = b.composite_extract(f32_ty, None, pos, [2]).unwrap();
    let pos4 = b.composite_construct(vec4, None, [x, y, z, c1f]).unwrap();
    let dst = b.access_chain(ptr_out_vec4, None, pv_var, [c0]).unwrap();
    b.store(dst, pos4, None, []).unwrap();
    let rgba = b.load(vec4, None, in_col, None, []).unwrap();
    b.store(out_col, rgba, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Vertex,
        main,
        "main",
        [in_pos, pv_var, in_col, out_col],
    );
    assemble_bytes(b)
}

fn build_spv_vertex_color_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, []);

    let ptr_in = b.type_pointer(None, StorageClass::Input, vec4);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4);
    let in_col = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out_col = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let rgba = b.load(vec4, None, in_col, None, []).unwrap();
    b.store(out_col, rgba, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", [out_col, in_col]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    assemble_bytes(b)
}

/// A fragment shader that samples the `sampler2D` at (set 0, binding 0)
/// at `gl_FragCoord.xy / size`, so pixel (x, y) reads texel (x, y).
fn build_spv_sample_fragcoord_fs(size: f32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec2 = b.type_vector(f32_ty, 2);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, []);
    let image = b.type_image(f32_ty, rspirv::spirv::Dim::Dim2D, 0, 0, 0, 1, rspirv::spirv::ImageFormat::Unknown, None);
    let sampled = b.type_sampled_image(image);
    let ptr_uc = b.type_pointer(None, StorageClass::UniformConstant, sampled);
    let ptr_in = b.type_pointer(None, StorageClass::Input, vec4);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4);
    let tex = b.variable(ptr_uc, None, StorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding, [Operand::LiteralBit32(0)]);
    let frag = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(frag, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::FragCoord)]);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, [Operand::LiteralBit32(0)]);
    let inv = b.constant_bit32(f32_ty, (1.0 / size).to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let fc = b.load(vec4, None, frag, None, []).unwrap();
    let xy = b.vector_shuffle(vec2, None, fc, fc, [0, 1]).unwrap();
    let uv = b.vector_times_scalar(vec2, None, xy, inv).unwrap();
    let smp = b.load(sampled, None, tex, None, []).unwrap();
    let px = b.image_sample_implicit_lod(vec4, None, smp, uv, None, []).unwrap();
    b.store(out, px, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", [tex, frag, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    assemble_bytes(b)
}

/// A fragment shader with two outputs, as Ludus's: the vertex colour at
/// Location 0 and a constant `uvec2` at Location 1.
fn build_spv_two_targets_fs(id: [u32; 2]) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let vec4 = b.type_vector(f32_ty, 4);
    let uvec2 = b.type_vector(u32_ty, 2);
    let void_fn = b.type_function(void, []);
    let ptr_in = b.type_pointer(None, StorageClass::Input, vec4);
    let ptr_out4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_out2 = b.type_pointer(None, StorageClass::Output, uvec2);
    let in_col = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out_col = b.variable(ptr_out4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out_id = b.variable(ptr_out2, None, StorageClass::Output, None);
    b.decorate(out_id, Decoration::Location, [Operand::LiteralBit32(1)]);
    let c0 = b.constant_bit32(u32_ty, id[0]);
    let c1 = b.constant_bit32(u32_ty, id[1]);
    let idv = b.constant_composite(uvec2, [c0, c1]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let rgba = b.load(vec4, None, in_col, None, []).unwrap();
    b.store(out_col, rgba, None, []).unwrap();
    b.store(out_id, idv, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", [out_col, out_id, in_col]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, []);
    assemble_bytes(b)
}

// ─── Workloads 1..6 ───────────────────────────────────────────────────

fn run_w1_vector_add(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const N: usize = 16_384;
    const LOCAL: u32 = 256;
    let bytes = (N * 4) as u64;
    let (_, buf_a) = alloc_buffer(client, bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    let (_, buf_b) = alloc_buffer(client, bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    let (_, buf_c) = alloc_buffer(client, bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;

    let mut a_data = Vec::with_capacity(N * 4);
    let mut b_data = Vec::with_capacity(N * 4);
    for i in 0..N {
        let a = (i as f32) * 0.25 + 1.0;
        let bv = ((i % 97) as f32) * -0.5 + 3.0;
        a_data.extend_from_slice(&a.to_le_bytes());
        b_data.extend_from_slice(&bv.to_le_bytes());
    }
    client.write_buffer(buf_a, 0, a_data)?;
    client.write_buffer(buf_b, 0, b_data)?;

    let spv = build_spv_vec_add(LOCAL);
    let (_, pipe) = upload_compute_pipeline(client, backend, &spv, LOCAL)?;

    let mut fb = client.frame_builder();
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_bind_storage_buffers(&[(0, buf_a.raw()), (1, buf_b.raw()), (2, buf_c.raw())])?;
    fb.push_dispatch(DispatchCmd {
        group_count_x: (N as u32) / LOCAL,
        group_count_y: 1,
        group_count_z: 1,
    })?;

    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W1 fence timed out");

    let out = client.read_buffer(buf_c, 0, bytes)?;
    ensure!(out.len() == N * 4, "W1 readback len {} != {}", out.len(), N * 4);
    for i in 0..N {
        let a = (i as f32) * 0.25 + 1.0;
        let bv = ((i % 97) as f32) * -0.5 + 3.0;
        let expected = a + bv;
        let got_bits = u32::from_le_bytes(out[i * 4..i * 4 + 4].try_into()?);
        ensure!(
            got_bits == expected.to_bits(),
            "W1 mismatch at [{i}]: got {} ({got_bits:#010x}), expected {expected} ({:#010x})",
            f32::from_bits(got_bits),
            expected.to_bits()
        );
    }
    println!("PASS W1: vector add (16384 f32s, 256x64 threads, bit-exact)");
    Ok(())
}

fn run_w2_residency_push_nwg(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const N: usize = 256;
    const LOCAL: u32 = 64;
    const GROUPS: u32 = (N as u32) / LOCAL;
    const PUSH_VAL: f32 = 7.5;
    let bytes = (N * 4) as u64;

    let (_, buf_a) = alloc_buffer(client, bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    let (_, buf_b) = alloc_buffer(client, bytes, MemoryUsage::BufferBacking, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    let (_, buf_c) = alloc_buffer(client, bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;

    let mut a_data = Vec::with_capacity(N * 4);
    for i in 0..N {
        a_data.extend_from_slice(&(i as f32 * 0.5).to_le_bytes());
    }
    client.write_buffer(buf_a, 0, a_data)?;

    let (_, p1) = upload_compute_pipeline(client, backend, &build_spv_residency_pass1(LOCAL), LOCAL)?;
    let (_, p2) = upload_compute_pipeline(client, backend, &build_spv_residency_pass2(LOCAL), LOCAL)?;

    // Submit 1: a -> b (in device-resident buffer, never read back or re-uploaded)
    let mut fb1 = client.frame_builder();
    fb1.push(FrameOp::BindPipeline, &p1.raw().to_le_bytes())?;
    fb1.push_bind_storage_buffers(&[(0, buf_a.raw()), (1, buf_b.raw())])?;
    push_constants_f32(&mut fb1, PUSH_VAL)?;
    fb1.push_dispatch(DispatchCmd {
        group_count_x: GROUPS,
        group_count_y: 1,
        group_count_z: 1,
    })?;
    *timeline += 1;
    client.submit_frame(fence, fb1, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W2 submit 1 timed out");

    // Submit 2: b + f32(NumWorkgroups.x) -> c
    let mut fb2 = client.frame_builder();
    fb2.push(FrameOp::BindPipeline, &p2.raw().to_le_bytes())?;
    fb2.push_bind_storage_buffers(&[(0, buf_b.raw()), (1, buf_c.raw())])?;
    fb2.push_dispatch(DispatchCmd {
        group_count_x: GROUPS,
        group_count_y: 1,
        group_count_z: 1,
    })?;
    *timeline += 1;
    client.submit_frame(fence, fb2, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W2 submit 2 timed out");

    let out = client.read_buffer(buf_c, 0, bytes)?;
    for i in 0..N {
        let a = (i as f32) * 0.5;
        let expected = (a * 2.0 + PUSH_VAL) + (GROUPS as f32);
        let got_bits = u32::from_le_bytes(out[i * 4..i * 4 + 4].try_into()?);
        ensure!(
            got_bits == expected.to_bits(),
            "W2 mismatch at [{i}]: got {}, expected {expected}",
            f32::from_bits(got_bits)
        );
    }
    println!("PASS W2: cross-submit residency + push constants + NumWorkgroups");
    Ok(())
}

fn run_w3_lds_reduction_fill(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const N: usize = 4096;
    const LOCAL: u32 = 64;
    const GROUPS: u32 = (N as u32) / LOCAL;
    let in_bytes = (N * 4) as u64;

    let (_, buf_in) = alloc_buffer(client, in_bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    let (_, buf_out) = alloc_buffer(client, 64, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;

    let mut in_data = Vec::with_capacity(N * 4);
    let mut expected_sum: u32 = 0;
    for i in 0..N {
        let v = (i as u32 % 17) + 1;
        expected_sum = expected_sum.wrapping_add(v);
        in_data.extend_from_slice(&v.to_le_bytes());
    }
    client.write_buffer(buf_in, 0, in_data)?;
    // Poison output buffer with non-zero sentinel so GPU FillBuffer(0) must clear it before AtomicIAdd.
    client.write_buffer(buf_out, 0, 0xDEAD_BEEFu32.to_le_bytes().to_vec())?;

    let (_, pipe) = upload_compute_pipeline(client, backend, &build_spv_lds_reduction(LOCAL), LOCAL)?;

    let mut fb = client.frame_builder();
    push_fill_buffer(&mut fb, buf_out, 0, 64, 0)?;
    push_pipeline_barrier(&mut fb)?;
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_bind_storage_buffers(&[(0, buf_in.raw()), (1, buf_out.raw())])?;
    fb.push_dispatch(DispatchCmd {
        group_count_x: GROUPS,
        group_count_y: 1,
        group_count_z: 1,
    })?;

    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W3 fence timed out");

    let out = client.read_buffer(buf_out, 0, 4)?;
    let got = u32::from_le_bytes(out[0..4].try_into()?);
    ensure!(got == expected_sum, "W3 reduction sum got {got}, expected {expected_sum}");
    println!("PASS W3: GPU FillBuffer + LDS reduction + OpControlBarrier + OpAtomicIAdd (sum={got})");
    Ok(())
}

fn run_w4_ubo_mat4_vec4(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const N: usize = 256;
    const LOCAL: u32 = 64;
    let vec_bytes = (N * 16) as u64;

    // 4x4 column-major matrix (columns stored contiguously in UBO).
    let cols: [[f32; 4]; 4] = [
        [1.0, 0.5, -0.25, 0.0],
        [0.25, 2.0, 0.75, 0.0],
        [-0.5, 0.25, 1.5, 0.0],
        [3.0, -2.0, 1.0, 1.0],
    ];
    let mut ubo_data = Vec::with_capacity(64);
    for c in &cols {
        for &e in c {
            ubo_data.extend_from_slice(&e.to_le_bytes());
        }
    }
    let mut in_data = Vec::with_capacity(vec_bytes as usize);
    let mut in_vecs = Vec::with_capacity(N);
    for i in 0..N {
        let v = [
            (i as f32) * 0.1 - 5.0,
            ((i % 19) as f32) * 0.25,
            ((i % 7) as f32) * -0.5 + 1.5,
            1.0,
        ];
        in_vecs.push(v);
        for &e in &v {
            in_data.extend_from_slice(&e.to_le_bytes());
        }
    }

    let (_, buf_ubo) = alloc_buffer(client, 64, MemoryUsage::Staging, BUFFER_USAGE_UNIFORM | BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    let (_, buf_in) = alloc_buffer(client, vec_bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    let (_, buf_out) = alloc_buffer(client, vec_bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    client.write_buffer(buf_ubo, 0, ubo_data)?;
    client.write_buffer(buf_in, 0, in_data)?;

    let (_, pipe) = upload_compute_pipeline(client, backend, &build_spv_ubo_mat4_vec4(LOCAL), LOCAL)?;

    let mut fb = client.frame_builder();
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    push_descriptor_writes(
        &mut fb,
        &[
            (0, DESCRIPTOR_TYPE_UNIFORM_BUFFER, buf_ubo),
            (1, DESCRIPTOR_TYPE_STORAGE_BUFFER, buf_in),
            (2, DESCRIPTOR_TYPE_STORAGE_BUFFER, buf_out),
        ],
    )?;
    fb.push_dispatch(DispatchCmd {
        group_count_x: (N as u32) / LOCAL,
        group_count_y: 1,
        group_count_z: 1,
    })?;

    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W4 fence timed out");

    let out = client.read_buffer(buf_out, 0, vec_bytes)?;
    for (i, vin) in in_vecs.iter().enumerate() {
        for r in 0..4 {
            let expected = cols[0][r] * vin[0]
                + cols[1][r] * vin[1]
                + cols[2][r] * vin[2]
                + cols[3][r] * vin[3];
            let off = i * 16 + r * 4;
            let got = f32::from_le_bytes(out[off..off + 4].try_into()?);
            ensure!(
                (got - expected).abs() <= 1e-5,
                "W4 mismatch at [{i}][{r}]: got {got}, expected {expected}"
            );
        }
    }
    println!("PASS W4: UBO StorageClass::Uniform + OpMatrixTimesVector (256 mat4*vec4)");
    Ok(())
}

fn run_w5_descriptor_table_ten_buffers(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const N: usize = 256;
    const LOCAL: u32 = 64;
    let bytes = (N * 4) as u64;

    let mut in_bufs = Vec::with_capacity(9);
    let mut binds = Vec::with_capacity(10);
    let mut expected = vec![0u32; N];

    for b in 0..9u32 {
        let (_, bid) = alloc_buffer(client, bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
        let mut data = Vec::with_capacity(N * 4);
        for i in 0..N {
            let v = (b + 1) * 100 + (i as u32);
            expected[i] = expected[i].wrapping_add(v);
            data.extend_from_slice(&v.to_le_bytes());
        }
        client.write_buffer(bid, 0, data)?;
        in_bufs.push(bid);
        binds.push((b, bid.raw()));
    }
    let (_, out_buf) = alloc_buffer(client, bytes, MemoryUsage::Staging, BUFFER_USAGE_STORAGE_AND_TRANSFER)?;
    binds.push((9, out_buf.raw()));

    let (_, pipe) = upload_compute_pipeline(client, backend, &build_spv_ten_ssbo_sum(LOCAL), LOCAL)?;

    let mut fb = client.frame_builder();
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_bind_storage_buffers(&binds)?;
    fb.push_dispatch(DispatchCmd {
        group_count_x: (N as u32) / LOCAL,
        group_count_y: 1,
        group_count_z: 1,
    })?;

    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W5 fence timed out");

    let out = client.read_buffer(out_buf, 0, bytes)?;
    for (i, &exp) in expected.iter().enumerate() {
        let got = u32::from_le_bytes(out[i * 4..i * 4 + 4].try_into()?);
        ensure!(got == exp, "W5 mismatch at [{i}]: got {got}, expected {exp}");
    }
    println!("PASS W5: descriptor-table ABI with 10 SSBOs (9 inputs + 1 output)");
    Ok(())
}

fn run_w6_graphics_triangle(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const W: u32 = 8;
    const H: u32 = 8;
    let img_bytes = u64::from(W * H * 4);

    let img_mem = client.allocate_memory(img_bytes.max(16384), MemoryUsage::ImageBacking)?;
    let target = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: img_mem.region_id,
        region_offset: 0,
        format: 37, // VK_FORMAT_R8G8B8A8_UNORM
        width: W,
        height: H,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage: 0x11, // COLOR_ATTACHMENT | TRANSFER_SRC
        samples: 1,
    })?;

    // 3 vertices: Position (f32x3) + Color (f32x4) = 28 bytes each.
    // Corners near center cover (3,3)/(4,4), while pixel corners (0,0)/(7,0) stay clear blue.
    let vertices: [[f32; 7]; 3] = [
        [-0.6, -0.6, 0.0, 1.0, 0.0, 0.0, 1.0],
        [0.6, -0.6, 0.0, 0.0, 1.0, 0.0, 1.0],
        [0.0, 0.6, 0.0, 1.0, 1.0, 0.0, 1.0],
    ];
    let mut vbytes = Vec::with_capacity(3 * 28);
    for v in &vertices {
        for &f in v {
            vbytes.extend_from_slice(&f.to_le_bytes());
        }
    }
    let (_, vb) = alloc_buffer(client, vbytes.len() as u64, MemoryUsage::Staging, BUFFER_USAGE_VERTEX | 0x03)?;
    client.write_buffer(vb, 0, vbytes)?;
    let (_, rb) = alloc_buffer(client, img_bytes, MemoryUsage::Staging, 0x03)?;

    let vs_spv = build_spv_vertex_color_vs();
    let fs_spv = build_spv_vertex_color_fs();
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let fs_id = client.upload_shader(sha256(&fs_spv), ShaderKind::SpirV, backend, fs_spv)?;

    let gfx_state = Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc {
                binding: 0,
                stride: 28,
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
                    format: VertexFormat::R32g32b32a32Sfloat,
                    offset: 12,
                },
            ],
        },
        sample_count: 1,
        ..Default::default()
    };
    let pipe = client.create_pipeline(
        PipelineKind::Graphics,
        vec![vs_id, fs_id],
        postcard::to_stdvec(&gfx_state)?,
    )?;

    let push_words = |fb: &mut FrameBuilder, op: FrameOp, words: &[u32]| -> Result<()> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        fb.push(op, &bytes)?;
        Ok(())
    };
    let mut fb = client.frame_builder();
    let one = 1.0f32.to_bits();
    push_words(
        &mut fb,
        FrameOp::BeginRenderPass,
        &[target.raw(), 0, 0, 0, 0, one, one, 0, 0, W, H],
    )?;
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
    fb.push_draw(DrawCmd {
        vertex_count: 3,
        instance_count: 1,
        first_vertex: 0,
        first_instance: 0,
    })?;
    fb.push(FrameOp::EndRenderPass, &[])?;
    push_words(
        &mut fb,
        FrameOp::CopyImgToBuf,
        &[
            target.raw(),
            rb.raw(),
            6,
            1,
            0,
            0,
            0,
            0,
            1,
            0,
            0,
            1,
            0,
            0,
            0,
            W,
            H,
            1,
        ],
    )?;

    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W6 fence timed out");

    let px = client.read_buffer(rb, 0, img_bytes)?;
    ensure!(px.len() == img_bytes as usize, "W6 readback len mismatch");
    let mut clear_px = 0usize;
    let mut tri_px = 0usize;
    for chunk in px.chunks_exact(4) {
        if chunk == [0, 0, 255, 255] {
            clear_px += 1;
        } else if (chunk[0] > 0 || chunk[1] > 0) && chunk[2] < 32 && chunk[3] == 255 {
            tri_px += 1;
        }
    }
    ensure!(
        clear_px > 0 && tri_px > 0,
        "W6 unexpected image content: clear_px={clear_px}, tri_px={tri_px}, sample0={:?}, center={:?}",
        &px[0..4],
        &px[(4 * W as usize + 4) * 4..(4 * W as usize + 4) * 4 + 4]
    );
    println!("PASS W6: graphics triangle (8x8 RGBA8, clear_px={clear_px}, tri_px={tri_px})");
    Ok(())
}

/// W7: depth. Two triangles over the whole 8x8 target in one draw, the
/// near green one (z 0.25) first and the far red one (z 0.75) after it,
/// against a D32 depth target cleared to 1.0 with a LESS test that
/// writes. Every pixel must be green: red means no depth test, the clear
/// colour means the depth clear or the target is wrong.
fn run_w7_depth_test(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const W: u32 = 8;
    const H: u32 = 8;
    let img_bytes = u64::from(W * H * 4);
    let img_mem = client.allocate_memory(img_bytes.max(16384), MemoryUsage::ImageBacking)?;
    let target = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: img_mem.region_id,
        region_offset: 0,
        format: 37, // VK_FORMAT_R8G8B8A8_UNORM
        width: W,
        height: H,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage: 0x11, // COLOR_ATTACHMENT | TRANSFER_SRC
        samples: 1,
    })?;
    let depth_mem = client.allocate_memory(1 << 16, MemoryUsage::ImageBacking)?;
    let depth = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: depth_mem.region_id,
        region_offset: 0,
        format: 126, // VK_FORMAT_D32_SFLOAT
        width: W,
        height: H,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage: 0x20, // DEPTH_STENCIL_ATTACHMENT
        samples: 1,
    })?;

    let (near, far) = (0.25f32, 0.75f32);
    let big = |z: f32, r: f32, g: f32| -> [[f32; 7]; 3] {
        [
            [-1.0, -1.0, z, r, g, 0.0, 1.0],
            [3.0, -1.0, z, r, g, 0.0, 1.0],
            [-1.0, 3.0, z, r, g, 0.0, 1.0],
        ]
    };
    let mut vbytes = Vec::with_capacity(6 * 28);
    for v in big(near, 0.0, 1.0).iter().chain(big(far, 1.0, 0.0).iter()) {
        for &f in v {
            vbytes.extend_from_slice(&f.to_le_bytes());
        }
    }
    let (_, vb) = alloc_buffer(client, vbytes.len() as u64, MemoryUsage::Staging, BUFFER_USAGE_VERTEX | 0x03)?;
    client.write_buffer(vb, 0, vbytes)?;
    let (_, rb) = alloc_buffer(client, img_bytes, MemoryUsage::Staging, 0x03)?;

    let vs_spv = build_spv_vertex_color_vs();
    let fs_spv = build_spv_vertex_color_fs();
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let fs_id = client.upload_shader(sha256(&fs_spv), ShaderKind::SpirV, backend, fs_spv)?;
    let gfx_state = Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc { binding: 0, stride: 28, per_instance: false }],
            attributes: vec![
                VertexAttributeDesc { location: 0, binding: 0, format: VertexFormat::R32g32b32Sfloat, offset: 0 },
                VertexAttributeDesc { location: 1, binding: 0, format: VertexFormat::R32g32b32a32Sfloat, offset: 12 },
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
        sample_count: 1,
        ..Default::default()
    };
    let pipe = client.create_pipeline(
        PipelineKind::Graphics,
        vec![vs_id, fs_id],
        postcard::to_stdvec(&gfx_state)?,
    )?;

    let push_words = |fb: &mut FrameBuilder, op: FrameOp, words: &[u32]| -> Result<()> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        fb.push(op, &bytes)?;
        Ok(())
    };
    let mut fb = client.frame_builder();
    let one = 1.0f32.to_bits();
    push_words(&mut fb, FrameOp::BeginRenderPass, &[target.raw(), 0, 0, 0, 0, one, one, 0, 0, W, H])?;
    fb.push_bind_depth_attachment(BindDepthAttachmentCmd { image_id: depth.raw(), clear_value: 1.0 })?;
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
    fb.push_bind_vertex_buf(BindVertexBufCmd { binding: 0, buffer_id: vb.raw(), offset: 0 })?;
    fb.push_draw(DrawCmd { vertex_count: 6, instance_count: 1, first_vertex: 0, first_instance: 0 })?;
    fb.push(FrameOp::EndRenderPass, &[])?;
    push_words(
        &mut fb,
        FrameOp::CopyImgToBuf,
        &[target.raw(), rb.raw(), 6, 1, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, W, H, 1],
    )?;
    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W7 fence timed out");

    let px = client.read_buffer(rb, 0, img_bytes)?;
    ensure!(px.len() == img_bytes as usize, "W7 readback len mismatch");
    let green = px.chunks_exact(4).filter(|c| *c == [0, 255, 0, 255]).count();
    let red = px.chunks_exact(4).filter(|c| *c == [255, 0, 0, 255]).count();
    let clear = px.chunks_exact(4).filter(|c| *c == [0, 0, 255, 255]).count();
    ensure!(
        green == (W * H) as usize,
        "W7 depth test: green={green} red={red} clear={clear} of {}, sample0={:?}",
        W * H,
        &px[0..4]
    );
    println!("PASS W7: depth test (8x8, D32 cleared to 1.0, LESS: near wins over a later far triangle)");
    Ok(())
}

/// W8: a sampled texture. An 8x8 RGBA8 texture with a different value in
/// every texel, uploaded by CopyBufToImg and sampled with a nearest,
/// clamped sampler at pixel centres, must come back texel for texel: a
/// wrong base, pitch, format or swizzle in the image descriptor, or a
/// wrong sampler, moves or changes texels.
fn run_w8_sampled_texture(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const W: u32 = 8;
    const H: u32 = 8;
    let img_bytes = u64::from(W * H * 4);
    let make_image = |client: &mut GpuClient, usage: u32| -> Result<ResourceId> {
        let mem = client.allocate_memory(16384, MemoryUsage::ImageBacking)?;
        Ok(client.create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: mem.region_id,
            region_offset: 0,
            format: 37, // VK_FORMAT_R8G8B8A8_UNORM
            width: W,
            height: H,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage,
            samples: 1,
        })?)
    };
    let target = make_image(client, 0x11)?; // COLOR_ATTACHMENT | TRANSFER_SRC
    let tex = make_image(client, 0x06)?; // SAMPLED | TRANSFER_DST
    let texels: Vec<u8> = (0..H)
        .flat_map(|y| (0..W).flat_map(move |x| [(x * 32 + 7) as u8, (y * 32 + 3) as u8, (x * 8 + y) as u8, 255 - (x + y) as u8]))
        .collect();
    let (_, up) = alloc_buffer(client, img_bytes, MemoryUsage::Staging, 0x03)?;
    client.write_buffer(up, 0, texels.clone())?;
    let (_, rb) = alloc_buffer(client, img_bytes, MemoryUsage::Staging, 0x03)?;
    let sampler = client.create_sampler(SamplerCreatePayload {
        sampler_id: ResourceId(0),
        min_filter: 0,
        mag_filter: 0,
        mip_filter: 0,
        address_modes: [2, 2, 2], // CLAMP_TO_EDGE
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

    let mut vbytes = Vec::with_capacity(3 * 28);
    for v in [[-1.0f32, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0], [3.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0], [-1.0, 3.0, 0.0, 0.0, 0.0, 0.0, 1.0]] {
        for f in v {
            vbytes.extend_from_slice(&f.to_le_bytes());
        }
    }
    let (_, vb) = alloc_buffer(client, vbytes.len() as u64, MemoryUsage::Staging, BUFFER_USAGE_VERTEX | 0x03)?;
    client.write_buffer(vb, 0, vbytes)?;

    let vs_spv = build_spv_vertex_color_vs();
    let fs_spv = build_spv_sample_fragcoord_fs(W as f32);
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let fs_id = client.upload_shader(sha256(&fs_spv), ShaderKind::SpirV, backend, fs_spv)?;
    let gfx_state = Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc { binding: 0, stride: 28, per_instance: false }],
            attributes: vec![
                VertexAttributeDesc { location: 0, binding: 0, format: VertexFormat::R32g32b32Sfloat, offset: 0 },
                VertexAttributeDesc { location: 1, binding: 0, format: VertexFormat::R32g32b32a32Sfloat, offset: 12 },
            ],
        },
        sample_count: 1,
        ..Default::default()
    };
    let pipe = client.create_pipeline(
        PipelineKind::Graphics,
        vec![vs_id, fs_id],
        postcard::to_stdvec(&gfx_state)?,
    )?;

    let push_words = |fb: &mut FrameBuilder, op: FrameOp, words: &[u32]| -> Result<()> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        fb.push(op, &bytes)?;
        Ok(())
    };
    let mut fb = client.frame_builder();
    push_words(
        &mut fb,
        FrameOp::CopyBufToImg,
        &[up.raw(), tex.raw(), 7, 1, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, W, H, 1],
    )?;
    push_words(&mut fb, FrameOp::BeginRenderPass, &[target.raw(), 0, 0, 0, 0, 0, 0, 0, 0, W, H])?;
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_bind_descriptors(0, &[DescriptorWrite::combined_image_sampler(0, tex.raw(), sampler.raw())])?;
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0,
        y: 0.0,
        width: W as f32,
        height: H as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    })?;
    push_words(&mut fb, FrameOp::SetScissor, &[0, 0, W, H])?;
    fb.push_bind_vertex_buf(BindVertexBufCmd { binding: 0, buffer_id: vb.raw(), offset: 0 })?;
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 })?;
    fb.push(FrameOp::EndRenderPass, &[])?;
    push_words(
        &mut fb,
        FrameOp::CopyImgToBuf,
        &[target.raw(), rb.raw(), 6, 1, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, W, H, 1],
    )?;
    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W8 fence timed out");

    let px = client.read_buffer(rb, 0, img_bytes)?;
    ensure!(px.len() == img_bytes as usize, "W8 readback len mismatch");
    let wrong: Vec<usize> = (0..(W * H) as usize)
        .filter(|&i| px[i * 4..i * 4 + 4] != texels[i * 4..i * 4 + 4])
        .collect();
    ensure!(
        wrong.is_empty(),
        "W8 sampled texture: {} of {} pixels wrong; first at {} got {:?} want {:?}",
        wrong.len(),
        W * H,
        wrong[0],
        &px[wrong[0] * 4..wrong[0] * 4 + 4],
        &texels[wrong[0] * 4..wrong[0] * 4 + 4]
    );
    println!("PASS W8: sampled texture (8x8 RGBA8 through a combined image sampler, texel-exact)");
    Ok(())
}

/// W9: a depth target sampled as a texture, the way Ludus reads its
/// shadow map. Pass 1 draws a triangle at z 0.25 over the pixels with
/// x + y < 7 into a D32 target cleared to 1.0; pass 2 samples that target
/// at each pixel centre and writes the depth as red. Red must be 64 under
/// the triangle and 255 elsewhere (pixels on its edge are not checked).
fn run_w9_sampled_depth(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const W: u32 = 8;
    const H: u32 = 8;
    let img_bytes = u64::from(W * H * 4);
    let make_image = |client: &mut GpuClient, format: u32, usage: u32, bytes: u64| -> Result<ResourceId> {
        let mem = client.allocate_memory(bytes, MemoryUsage::ImageBacking)?;
        Ok(client.create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: mem.region_id,
            region_offset: 0,
            format,
            width: W,
            height: H,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage,
            samples: 1,
        })?)
    };
    let scratch = make_image(client, 37, 0x10, 16384)?;
    let target = make_image(client, 37, 0x11, 16384)?;
    // DEPTH_STENCIL_ATTACHMENT | SAMPLED, VK_FORMAT_D32_SFLOAT.
    let depth = make_image(client, 126, 0x24, 1 << 16)?;
    let (_, rb) = alloc_buffer(client, img_bytes, MemoryUsage::Staging, 0x03)?;
    let sampler = client.create_sampler(SamplerCreatePayload {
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

    let tri = |pts: [[f32; 3]; 3]| -> Vec<u8> {
        pts.iter()
            .flat_map(|p| [p[0], p[1], p[2], 0.0, 1.0, 0.0, 1.0])
            .flat_map(f32::to_le_bytes)
            .collect()
    };
    let near = tri([[-1.0, -1.0, 0.25], [1.0, -1.0, 0.25], [-1.0, 1.0, 0.25]]);
    let full = tri([[-1.0, -1.0, 0.0], [3.0, -1.0, 0.0], [-1.0, 3.0, 0.0]]);
    let (_, vb_near) = alloc_buffer(client, near.len() as u64, MemoryUsage::Staging, BUFFER_USAGE_VERTEX | 0x03)?;
    client.write_buffer(vb_near, 0, near)?;
    let (_, vb_full) = alloc_buffer(client, full.len() as u64, MemoryUsage::Staging, BUFFER_USAGE_VERTEX | 0x03)?;
    client.write_buffer(vb_full, 0, full)?;

    let vs_spv = build_spv_vertex_color_vs();
    let colour_fs = build_spv_vertex_color_fs();
    let sample_fs = build_spv_sample_fragcoord_fs(W as f32);
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let colour_id = client.upload_shader(sha256(&colour_fs), ShaderKind::SpirV, backend, colour_fs)?;
    let sample_id = client.upload_shader(sha256(&sample_fs), ShaderKind::SpirV, backend, sample_fs)?;
    let vertex_input = VertexInputState {
        bindings: vec![VertexBindingDesc { binding: 0, stride: 28, per_instance: false }],
        attributes: vec![
            VertexAttributeDesc { location: 0, binding: 0, format: VertexFormat::R32g32b32Sfloat, offset: 0 },
            VertexAttributeDesc { location: 1, binding: 0, format: VertexFormat::R32g32b32a32Sfloat, offset: 12 },
        ],
    };
    let depth_state = Tier2PipelineStateBlob {
        vertex_input: vertex_input.clone(),
        depth: Some(Tier2DepthState {
            test_enable: true,
            write_enable: true,
            compare_op: Tier2CompareOp::Less,
            bounds_test_enable: false,
            min_depth_bounds: 0.0,
            max_depth_bounds: 1.0,
        }),
        sample_count: 1,
        ..Default::default()
    };
    let sample_state = Tier2PipelineStateBlob { vertex_input, sample_count: 1, ..Default::default() };
    let pipe_depth = client.create_pipeline(PipelineKind::Graphics, vec![vs_id, colour_id], postcard::to_stdvec(&depth_state)?)?;
    let pipe_sample = client.create_pipeline(PipelineKind::Graphics, vec![vs_id, sample_id], postcard::to_stdvec(&sample_state)?)?;

    let push_words = |fb: &mut FrameBuilder, op: FrameOp, words: &[u32]| -> Result<()> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        fb.push(op, &bytes)?;
        Ok(())
    };
    let viewport = SetViewportCmd { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 };
    let mut fb = client.frame_builder();
    push_words(&mut fb, FrameOp::BeginRenderPass, &[scratch.raw(), 0, 0, 0, 0, 0, 0, 0, 0, W, H])?;
    fb.push_bind_depth_attachment(BindDepthAttachmentCmd { image_id: depth.raw(), clear_value: 1.0 })?;
    fb.push(FrameOp::BindPipeline, &pipe_depth.raw().to_le_bytes())?;
    fb.push_set_viewport(viewport)?;
    push_words(&mut fb, FrameOp::SetScissor, &[0, 0, W, H])?;
    fb.push_bind_vertex_buf(BindVertexBufCmd { binding: 0, buffer_id: vb_near.raw(), offset: 0 })?;
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 })?;
    fb.push(FrameOp::EndRenderPass, &[])?;
    push_words(&mut fb, FrameOp::BeginRenderPass, &[target.raw(), 0, 0, 0, 0, 0, 0, 0, 0, W, H])?;
    fb.push(FrameOp::BindPipeline, &pipe_sample.raw().to_le_bytes())?;
    fb.push_bind_descriptors(0, &[DescriptorWrite::combined_image_sampler(0, depth.raw(), sampler.raw())])?;
    fb.push_set_viewport(viewport)?;
    push_words(&mut fb, FrameOp::SetScissor, &[0, 0, W, H])?;
    fb.push_bind_vertex_buf(BindVertexBufCmd { binding: 0, buffer_id: vb_full.raw(), offset: 0 })?;
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 })?;
    fb.push(FrameOp::EndRenderPass, &[])?;
    push_words(
        &mut fb,
        FrameOp::CopyImgToBuf,
        &[target.raw(), rb.raw(), 6, 1, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, W, H, 1],
    )?;
    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W9 fence timed out");

    let px = client.read_buffer(rb, 0, img_bytes)?;
    ensure!(px.len() == img_bytes as usize, "W9 readback len mismatch");
    let reds: Vec<u8> = px.chunks_exact(4).map(|c| c[0]).collect();
    let mut bad = Vec::new();
    for y in 0..H {
        for x in 0..W {
            let want = match x + y {
                s if s < 7 => 64u8,
                7 => continue,
                _ => 255,
            };
            let got = reds[(y * W + x) as usize];
            if got.abs_diff(want) > 1 {
                bad.push((x, y, got, want));
            }
        }
    }
    ensure!(bad.is_empty(), "W9 sampled depth: {} pixels wrong, first (x, y, got, want) {:?}; reds {:?}", bad.len(), bad.first(), reds);
    println!("PASS W9: depth target sampled as a texture (D32 SW_64KB_Z_X, 0.25 under the triangle, 1.0 elsewhere)");
    Ok(())
}

/// W10: two colour targets, the pair Ludus's main pass writes: an
/// R32G32B32A32_SFLOAT colour at Location 0 and an R32G32_UINT id at
/// Location 1. Every pixel
/// of both must hold what the shader wrote.
fn run_w10_two_targets(
    client: &mut GpuClient,
    backend: aqueduct_gpu::BackendId,
    fence: ResourceId,
    timeline: &mut u64,
) -> Result<()> {
    const W: u32 = 8;
    const H: u32 = 8;
    const ID: [u32; 2] = [0xdead_beef, 0x1234_5678];
    let make_image = |client: &mut GpuClient, format: u32| -> Result<ResourceId> {
        let mem = client.allocate_memory(16384, MemoryUsage::ImageBacking)?;
        Ok(client.create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: mem.region_id,
            region_offset: 0,
            format,
            width: W,
            height: H,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x11,
            samples: 1,
        })?)
    };
    let colour = make_image(client, 109)?; // R32G32B32A32_SFLOAT
    let ids = make_image(client, 101)?; // R32G32_UINT
    let (_, rb0) = alloc_buffer(client, u64::from(W * H * 16), MemoryUsage::Staging, 0x03)?;
    let (_, rb1) = alloc_buffer(client, u64::from(W * H * 8), MemoryUsage::Staging, 0x03)?;
    let vbytes: Vec<u8> = [[-1.0f32, -1.0], [3.0, -1.0], [-1.0, 3.0]]
        .iter()
        .flat_map(|p| [p[0], p[1], 0.0, 0.0, 1.0, 0.0, 1.0])
        .flat_map(f32::to_le_bytes)
        .collect();
    let (_, vb) = alloc_buffer(client, vbytes.len() as u64, MemoryUsage::Staging, BUFFER_USAGE_VERTEX | 0x03)?;
    client.write_buffer(vb, 0, vbytes)?;

    let vs_spv = build_spv_vertex_color_vs();
    let fs_spv = build_spv_two_targets_fs(ID);
    let vs_id = client.upload_shader(sha256(&vs_spv), ShaderKind::SpirV, backend, vs_spv)?;
    let fs_id = client.upload_shader(sha256(&fs_spv), ShaderKind::SpirV, backend, fs_spv)?;
    let gfx_state = Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc { binding: 0, stride: 28, per_instance: false }],
            attributes: vec![
                VertexAttributeDesc { location: 0, binding: 0, format: VertexFormat::R32g32b32Sfloat, offset: 0 },
                VertexAttributeDesc { location: 1, binding: 0, format: VertexFormat::R32g32b32a32Sfloat, offset: 12 },
            ],
        },
        sample_count: 1,
        ..Default::default()
    };
    let pipe = client.create_pipeline(PipelineKind::Graphics, vec![vs_id, fs_id], postcard::to_stdvec(&gfx_state)?)?;

    let push_words = |fb: &mut FrameBuilder, op: FrameOp, words: &[u32]| -> Result<()> {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        fb.push(op, &bytes)?;
        Ok(())
    };
    let mut fb = client.frame_builder();
    push_words(&mut fb, FrameOp::BeginRenderPass, &[colour.raw(), 0, 0, 0, 0, 0, 0, 0, 0, W, H])?;
    push_words(&mut fb, FrameOp::BindColorAttachments, &[1, ids.raw()])?;
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes())?;
    fb.push_set_viewport(SetViewportCmd { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 })?;
    push_words(&mut fb, FrameOp::SetScissor, &[0, 0, W, H])?;
    fb.push_bind_vertex_buf(BindVertexBufCmd { binding: 0, buffer_id: vb.raw(), offset: 0 })?;
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 })?;
    fb.push(FrameOp::EndRenderPass, &[])?;
    for (img, rb) in [(colour, rb0), (ids, rb1)] {
        push_words(
            &mut fb,
            FrameOp::CopyImgToBuf,
            &[img.raw(), rb.raw(), 6, 1, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, W, H, 1],
        )?;
    }
    *timeline += 1;
    client.submit_frame(fence, fb, *timeline)?;
    ensure!(client.wait_fence(fence, 5_000_000_000)?, "W10 fence timed out");

    let c = client.read_buffer(rb0, 0, u64::from(W * H * 16))?;
    let i = client.read_buffer(rb1, 0, u64::from(W * H * 8))?;
    let green_f: Vec<u8> = [0.0f32, 1.0, 0.0, 1.0].iter().flat_map(|f| f.to_le_bytes()).collect();
    let green = c.chunks_exact(16).filter(|p| *p == &green_f[..]).count();
    let want: Vec<u8> = ID.iter().flat_map(|v| v.to_le_bytes()).collect();
    let id_ok = i.chunks_exact(8).filter(|p| *p == &want[..]).count();
    ensure!(
        green == (W * H) as usize && id_ok == (W * H) as usize,
        "W10 two targets: colour {green}/{} green, id {id_ok}/{} right; first id texel {:02x?}",
        W * H,
        W * H,
        &i[0..8.min(i.len())]
    );
    println!("PASS W10: two colour targets (R32G32B32A32_SFLOAT + R32G32_UINT, every pixel of both)");
    Ok(())
}

fn main() -> Result<()> {
    let socket = parse_socket_arg()?;
    let stream = UnixStream::connect(&socket)
        .with_context(|| format!("connect rdna4 broker socket {socket}"))?;
    let mut client = GpuClient::new(Connection::wrap(stream)?);
    let hs = client.handshake(ClientKind::VulkanIcd)?;
    let backend = hs.backend;
    println!("connected to {} (backend={:?}, caps={:#x})", socket, backend, hs.caps);

    let fence = client.create_fence()?;
    let mut timeline = 0u64;

    run_w1_vector_add(&mut client, backend, fence, &mut timeline)?;
    run_w2_residency_push_nwg(&mut client, backend, fence, &mut timeline)?;
    run_w3_lds_reduction_fill(&mut client, backend, fence, &mut timeline)?;
    run_w4_ubo_mat4_vec4(&mut client, backend, fence, &mut timeline)?;
    run_w5_descriptor_table_ten_buffers(&mut client, backend, fence, &mut timeline)?;
    run_w6_graphics_triangle(&mut client, backend, fence, &mut timeline)?;
    run_w7_depth_test(&mut client, backend, fence, &mut timeline)?;
    run_w8_sampled_texture(&mut client, backend, fence, &mut timeline)?;
    run_w9_sampled_depth(&mut client, backend, fence, &mut timeline)?;
    run_w10_two_targets(&mut client, backend, fence, &mut timeline)?;

    println!("RDNA4_DIRECT_GATE: 10/10 ALL PASS");
    Ok(())
}
