//! Direct-to-hardware RDNA4 backend for Capsicum-confined workers (Option 1).
//!
//! Unlike [`super::Rdna4Backend`] (which proxies over the `frescod` F6 socket),
//! `Rdna4DirectBackend` owns a per-app minted `/dev/atrium-gpu0` file descriptor
//! obtained via `ATRIUM_GPU_CLIENT_OPEN`, compiles SPIR-V directly through
//! `atrium-spv-frontend -> atrium-gir -> atrium-rdna4-compiler`, builds GFX12
//! PM4 streams via `atrium-rdna4-cmd`, and submits to the GPU via
//! `atrium_gpu::amd::Vm::submit_multi`.

#![cfg_attr(not(target_os = "freebsd"), allow(dead_code))]

use aqueduct_gpu::{
    frame::{BindVertexBufCmd, DrawCmd, FrameDecoder, SetViewportCmd},
    ids::ResourceId,
    opcodes::FrameOp,
    Tier2CullMode, Tier2PipelineStateBlob, Tier2PrimitiveTopology, VertexFormat,
};
use atrium_rdna4_cmd::graphics;
use atrium_rdna4_compiler::{vertex_fetch, Abi};
use std::collections::HashMap;

const MAX_DESCRIPTOR_WRITES: usize = 64;
const DESCRIPTOR_WRITE_SIZE: usize = 36;
const MAX_PUSH_BYTES: usize = 256;

/// Round `val` up to a power-of-two `align`.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) fn align_up(val: u64, align: u64) -> Option<u64> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    let mask = align - 1;
    val.checked_add(mask).map(|v| v & !mask)
}

/// Decoded `FrameOp::BindDescriptors` entry:
/// `(set, binding, dtype, buffer_id, offset, range)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DescriptorWrite {
    pub set: u32,
    pub binding: u32,
    pub dtype: u32,
    pub buffer_id: u32,
    pub offset: u64,
    pub range: u64,
}

/// Parse a bounded `FrameOp::BindDescriptors` body without panicking on hostile input.
pub(crate) fn parse_bind_descriptors(body: &[u8]) -> Result<Vec<DescriptorWrite>, String> {
    if body.len() < 8 {
        return Err("BindDescriptors body shorter than 8-byte header".into());
    }
    let set = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    let count = u32::from_le_bytes([body[4], body[5], body[6], body[7]]) as usize;
    if count > MAX_DESCRIPTOR_WRITES {
        return Err(format!(
            "BindDescriptors count {count} exceeds max {MAX_DESCRIPTOR_WRITES}"
        ));
    }
    let expected = 8 + count * DESCRIPTOR_WRITE_SIZE;
    if body.len() != expected {
        return Err(format!(
            "BindDescriptors length {} != expected {expected}",
            body.len()
        ));
    }
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let base = 8 + idx * DESCRIPTOR_WRITE_SIZE;
        let rec = &body[base..base + DESCRIPTOR_WRITE_SIZE];
        let binding = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]);
        let dtype = u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]);
        let buffer_id = u32::from_le_bytes([rec[8], rec[9], rec[10], rec[11]]);
        let offset = u64::from_le_bytes([
            rec[20], rec[21], rec[22], rec[23], rec[24], rec[25], rec[26], rec[27],
        ]);
        let range = u64::from_le_bytes([
            rec[28], rec[29], rec[30], rec[31], rec[32], rec[33], rec[34], rec[35],
        ]);
        out.push(DescriptorWrite {
            set,
            binding,
            dtype,
            buffer_id,
            offset,
            range,
        });
    }
    Ok(out)
}

/// Parse `FrameOp::PushConstants`: `{ stage_mask u8, offset u8, reserved u16, payload.. }`.
pub(crate) fn parse_push_constants(body: &[u8]) -> Result<(usize, &[u8]), String> {
    if body.len() < 4 {
        return Err(format!("PushConstants body too short ({} bytes)", body.len()));
    }
    let offset = body[1] as usize;
    let payload = &body[4..];
    let end = offset
        .checked_add(payload.len())
        .ok_or_else(|| "PushConstants offset overflow".to_string())?;
    if end > MAX_PUSH_BYTES {
        return Err(format!(
            "PushConstants range {offset}..{end} exceeds {MAX_PUSH_BYTES} bytes"
        ));
    }
    Ok((offset, payload))
}

/// Pack descriptor table `[u64; N]` for `abi.buffers` in order.
pub(crate) fn pack_descriptor_table(
    abi: &Abi,
    bindings: &HashMap<(u32, u32), u64>,
) -> Result<Vec<u8>, String> {
    let mut table = Vec::with_capacity(abi.buffers.len() * 8);
    for &(set, binding) in &abi.buffers {
        let va = bindings
            .get(&(set, binding))
            .copied()
            .ok_or_else(|| format!("missing buffer binding ({set}, {binding})"))?;
        table.extend_from_slice(&va.to_le_bytes());
    }
    Ok(table)
}

/// Pack user SGPR dwords (`<= 16`) for a compiled RDNA4 compute dispatch.
pub(crate) fn build_compute_user_sgprs(
    abi: &Abi,
    bindings: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
    groups: [u32; 3],
) -> Result<Vec<u32>, String> {
    let mut sgprs = Vec::with_capacity(abi.user_sgprs() as usize);
    if abi.descriptor_table {
        let va = desc_table_va
            .ok_or_else(|| "shader requires descriptor-table buffer pointer".to_string())?;
        sgprs.push(va as u32);
        sgprs.push((va >> 32) as u32);
    } else {
        for &(set, binding) in &abi.buffers {
            let va = bindings
                .get(&(set, binding))
                .copied()
                .ok_or_else(|| format!("missing buffer binding ({set}, {binding})"))?;
            sgprs.push(va as u32);
            sgprs.push((va >> 32) as u32);
        }
    }
    if abi.push {
        let va = push_va.ok_or_else(|| "shader requires push constants".to_string())?;
        sgprs.push(va as u32);
        sgprs.push((va >> 32) as u32);
    }
    if abi.num_workgroups {
        sgprs.extend_from_slice(&groups);
    }
    if sgprs.len() > 16 {
        return Err(format!(
            "compute user_sgprs len {} exceeds GFX12 ceiling 16",
            sgprs.len()
        ));
    }
    Ok(sgprs)
}

/// Validated vertex fetch profile inferred from pipeline state and VS inputs.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphicsVertexMode {
    Position,
    PositionColor,
}

impl GraphicsVertexMode {
    pub fn layout(self) -> vertex_fetch::Layout {
        match self {
            Self::Position => vertex_fetch::Layout::Position,
            Self::PositionColor => vertex_fetch::Layout::PositionColor,
        }
    }

    pub fn interpolated(self) -> bool {
        matches!(self, Self::PositionColor)
    }

    pub fn stride(self) -> u32 {
        self.layout().stride()
    }
}

/// Validate pipeline fixed-function state for the initial direct graphics path.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) fn validate_graphics_state(
    s: &Tier2PipelineStateBlob,
    vs_input_count: usize,
) -> Result<GraphicsVertexMode, String> {
    let [binding] = s.vertex_input.bindings.as_slice() else {
        return Err("one vertex binding required".into());
    };
    let mode = match vs_input_count {
        1 => GraphicsVertexMode::Position,
        2 => GraphicsVertexMode::PositionColor,
        n => {
            return Err(format!(
                "unsupported vertex shader input count {n} (expected 1 or 2)"
            ))
        }
    };
    let varying = mode.interpolated();
    let attrs = &s.vertex_input.attributes;
    let has_attribute = |location, offset, format| {
        attrs.iter().any(|a| {
            a.binding == 0 && a.location == location && a.offset == offset && a.format == format
        })
    };
    if binding.binding != 0
        || binding.per_instance
        || binding.stride != mode.stride()
        || attrs.len() != 1 + usize::from(varying)
        || !has_attribute(0, 0, VertexFormat::R32g32b32Sfloat)
        || (varying && !has_attribute(1, 12, VertexFormat::R32g32b32a32Sfloat))
        || s.topology != Tier2PrimitiveTopology::TriangleList
        || s.primitive_restart_enable
        || s.depth.is_some()
        || s.stencil.is_some()
        || s.raster.as_ref().is_some_and(|r| {
            r.cull_mode != Tier2CullMode::None || r.rasterizer_discard || r.depth_bias_enable
        })
        || s.blend
            .as_ref()
            .is_some_and(|b| b.enable || b.write_mask_rgba != [true; 4])
        || !s.blend_extra.is_empty()
        || s.fs_uses_implicit_lod
        || s.fs_uses_derivatives
        || s.fs_writes_depth
        || s.sample_count != 1
    {
        return Err("unsupported native fixed-function graphics state".into());
    }
    Ok(mode)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirectGraphicsPlan {
    pub target_id: ResourceId,
    pub pipeline_id: ResourceId,
    pub vertex_buffer_id: ResourceId,
    pub vertex_offset: u64,
    pub first_vertex: u32,
    pub vertex_count: u32,
    pub readback_buffer_id: ResourceId,
    pub readback_offset: u64,
    pub width: u32,
    pub height: u32,
    pub clear_rgba8: [u8; 4],
}

fn words_exact<const N: usize>(body: &[u8], name: &str) -> Result<[u32; N], String> {
    if body.len() != N * 4 {
        return Err(format!("{name}: expected {} bytes, got {}", N * 4, body.len()));
    }
    let mut out = [0u32; N];
    for (i, dst) in out.iter_mut().enumerate() {
        let off = i * 4;
        *dst = u32::from_le_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]);
    }
    Ok(out)
}

fn next_expected_op<'a>(d: &mut FrameDecoder<'a>, expected: FrameOp) -> Result<&'a [u8], String> {
    match d.next().map_err(|e| e.to_string())? {
        Some((op, body)) if op == expected => Ok(body),
        Some((op, _)) => Err(format!("expected {expected:?}, got {op:?}")),
        None => Err(format!("unexpected end of frame before {expected:?}")),
    }
}

/// Validate and decode the offscreen single-draw-and-readback graphics frame.
pub(crate) fn plan_direct_graphics(
    commands: &[u8],
    target_dims: impl Fn(ResourceId) -> Option<(u32, u32)>,
    pipeline_stride: impl Fn(ResourceId) -> Option<u32>,
    buffer_size: impl Fn(ResourceId) -> Option<u64>,
) -> Result<DirectGraphicsPlan, String> {
    use FrameOp::*;
    let mut d = FrameDecoder::new(commands);
    let [image, _, flags, r, g, b, a, x, y, width, height] =
        words_exact::<11>(next_expected_op(&mut d, BeginRenderPass)?, "BeginRenderPass")?;
    let target_id = ResourceId(image);
    let (tw, th) = target_dims(target_id).ok_or("unknown native target")?;
    let clear_f = [r, g, b, a].map(f32::from_bits);
    if flags != 0
        || x != 0
        || y != 0
        || width != tw
        || height != th
        || !(1..=64).contains(&width)
        || !(1..=64).contains(&height)
        || clear_f.iter().any(|&v| !(0.0..=1.0).contains(&v))
    {
        return Err("expected full target clear".into());
    }
    let clear_rgba8 = clear_f.map(|v| (v * 255.0 + 0.5) as u8);

    let [pipe_raw] = words_exact::<1>(next_expected_op(&mut d, BindPipeline)?, "BindPipeline")?;
    let pipeline_id = ResourceId(pipe_raw);
    let stride = pipeline_stride(pipeline_id).ok_or("unknown native graphics pipeline")?;

    let viewport = SetViewportCmd::from_bytes(next_expected_op(&mut d, SetViewport)?)
        .map_err(|e| e.to_string())?;
    let scissor = words_exact::<4>(next_expected_op(&mut d, SetScissor)?, "SetScissor")?;
    if viewport.x != 0.0
        || viewport.y != 0.0
        || viewport.width != width as f32
        || viewport.height != height as f32
        || viewport.min_depth != 0.0
        || viewport.max_depth != 1.0
        || scissor != [0, 0, width, height]
    {
        return Err("expected full viewport and scissor".into());
    }

    let vb = BindVertexBufCmd::from_bytes(next_expected_op(&mut d, BindVertexBuf)?)
        .map_err(|e| e.to_string())?;
    let vertex_buffer_id = ResourceId(vb.buffer_id);
    let vsz = buffer_size(vertex_buffer_id).ok_or("unknown vertex buffer")?;
    let draw = DrawCmd::from_bytes(next_expected_op(&mut d, Draw)?).map_err(|e| e.to_string())?;
    let vertex_bytes = (u64::from(draw.first_vertex) + u64::from(draw.vertex_count))
        .checked_mul(u64::from(stride))
        .ok_or("vertex byte count overflow")?;
    if vb.binding != 0
        || vb.offset % 4 != 0
        || draw.vertex_count != 3
        || draw.instance_count != 1
        || draw.first_instance != 0
        || vb
            .offset
            .checked_add(vertex_bytes)
            .is_none_or(|end| end > vsz)
    {
        return Err("invalid triangle vertex range".into());
    }
    if !next_expected_op(&mut d, EndRenderPass)?.is_empty() {
        return Err("invalid end render pass".into());
    }

    let [src, dst, layout, count, lo, hi, row, img_stride, aspect, mip, base, layers, cx, cy, cz, cw, ch, cdepth] =
        words_exact::<18>(next_expected_op(&mut d, CopyImgToBuf)?, "CopyImgToBuf")?;
    let readback_buffer_id = ResourceId(dst);
    let rsz = buffer_size(readback_buffer_id).ok_or("unknown readback buffer")?;
    let readback_offset = u64::from(lo) | (u64::from(hi) << 32);
    let copy_bytes = u64::from(width) * u64::from(height) * 4;
    if src != image
        || vertex_buffer_id == readback_buffer_id
        || [
            layout, count, row, img_stride, aspect, mip, base, layers, cx, cy, cz, cw, ch, cdepth,
        ] != [6, 1, 0, 0, 1, 0, 0, 1, 0, 0, 0, width, height, 1]
        || lo % 4 != 0
        || readback_offset
            .checked_add(copy_bytes)
            .is_none_or(|end| end > rsz)
    {
        return Err("invalid CopyImgToBuf parameters".into());
    }

    // Consume trailing PipelineBarrier if present (matches Tier-3 host stream).
    if let Some((op, body)) = d.next().map_err(|e| e.to_string())? {
        if op != PipelineBarrier {
            return Err(format!("unexpected trailing graphics op {op:?}"));
        }
        let _ = words_exact::<5>(body, "PipelineBarrier")?;
    }
    if d.remaining() != 0 {
        return Err("unexpected extra commands after graphics pass".into());
    }
    // Check linear target backing requirement for draw helper.
    let _ = graphics::COLOR_PITCH;

    Ok(DirectGraphicsPlan {
        target_id,
        pipeline_id,
        vertex_buffer_id,
        vertex_offset: vb.offset,
        first_vertex: draw.first_vertex,
        vertex_count: draw.vertex_count,
        readback_buffer_id,
        readback_offset,
        width,
        height,
        clear_rgba8,
    })
}

#[cfg(target_os = "freebsd")]
mod hw {
    use super::*;
    use super::super::{frame, BACKEND_ID};
    use crate::backend::Backend;
    use aqueduct_gpu::{
        backends::BackendId, payloads::HandshakeResponse, Tier2ComputeStateBlob,
        Tier2PipelineStateBlob,
    };
    use atrium_gir::build::build as gir_build;
    use atrium_gir::passes::optimize as gir_optimize;
    use atrium_gpu::amd::{
        enter_capsicum, Bo, Gpu, MappedBo, Syncobj, Vm, BO_CPU_ACCESS, BO_VRAM, ENGINE_COMPUTE,
        ENGINE_GFX,
    };
    use atrium_rdna4_cmd::{
        emit_dispatch_at,
        graphics::{draw, Draw, RING_ALIGN, RING_BYTES},
        Blob, Dispatch, Scratch, MAX_SCRATCH_WAVES_PER_SE,
    };
    use atrium_rdna4_compiler::{compile as compile_rdna4, vertex_fetch, Binary};
    use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};
    use std::mem::ManuallyDrop;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::{Mutex, MutexGuard};

    const MAX_BUFFERS: usize = 4096;
    const MAX_PIPELINES: usize = 1024;
    const MAX_TARGETS: usize = 256;
    const MAX_BUFFER_BYTES: u64 = 2u64 << 30; // 2 GiB per BO
    const PAGE_SIZE: u64 = 4096;
    const PUSH_RING_SLOTS: usize = 16;
    const PUSH_RING_BYTES: u64 = (PUSH_RING_SLOTS * MAX_PUSH_BYTES) as u64;
    const DESC_SLOT_BYTES: usize = 4096;
    const DESC_RING_SLOTS: usize = 16;
    const DESC_RING_BYTES: u64 = (DESC_RING_SLOTS * DESC_SLOT_BYTES) as u64;
    const DEFAULT_CMD_BO_BYTES: u64 = 64 * 1024;
    const SUBMIT_DEADLINE_NS: u32 = 0;
    const WAIT_TIMEOUT_MS: u32 = 5_000;

    struct DirectBuffer {
        // Drop mapped view BEFORE destroying the underlying BO.
        mapped: Option<MappedBo>,
        bo: Bo<'static>,
        logical_size: u64,
    }

    struct DirectTarget {
        mapped: Option<MappedBo>,
        bo: Bo<'static>,
        width: u32,
        height: u32,
    }

    struct DirectComputePipeline {
        _code_bo: Bo<'static>,
        code_va: u64,
        abi: Abi,
        vgprs: u32,
        local_size: [u32; 3],
        lds_bytes: u32,
        scratch_dwords: u32,
    }

    struct DirectGraphicsPipeline {
        _vs_bo: Bo<'static>,
        _fs_bo: Bo<'static>,
        vs_va: u64,
        ps_va: u64,
        vs_vgprs: u32,
        ps_vgprs: u32,
        mode: GraphicsVertexMode,
    }

    struct DirectState {
        buffers: HashMap<ResourceId, DirectBuffer>,
        targets: HashMap<ResourceId, DirectTarget>,
        compute_pipelines: HashMap<ResourceId, DirectComputePipeline>,
        graphics_pipelines: HashMap<ResourceId, DirectGraphicsPipeline>,
        rings_bo: Option<(Bo<'static>, u64)>,
        scratch_bo: Option<(Bo<'static>, u32)>,
        push_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        desc_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        cmd_bo: Option<(Option<MappedBo>, Bo<'static>, u64)>,
        next_fence: u64,
        sync: ManuallyDrop<Syncobj<'static>>,
        vm: ManuallyDrop<Vm<'static>>,
        _gpu: Box<Gpu>,
    }

    impl Drop for DirectState {
        fn drop(&mut self) {
            self.buffers.clear();
            self.targets.clear();
            self.compute_pipelines.clear();
            self.graphics_pipelines.clear();
            self.rings_bo = None;
            self.scratch_bo = None;
            self.push_bo = None;
            self.desc_bo = None;
            self.cmd_bo = None;
            // SAFETY: all child `Bo<'static>` handles and their mappings have been
            // dropped above; `sync` and `vm` outlived every child BO and now drop
            // before the boxed `Gpu` handle.
            unsafe {
                ManuallyDrop::drop(&mut self.sync);
                ManuallyDrop::drop(&mut self.vm);
            }
        }
    }

    impl DirectState {
        fn alloc_exec_code(&self, code: &[u32]) -> Result<(Bo<'static>, u64), String> {
            let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
            if bytes.is_empty() {
                return Err("compiled shader binary is empty".into());
            }
            let size = align_up(bytes.len() as u64, PAGE_SIZE)
                .ok_or("shader code size overflow")?;
            let bo = self
                .vm
                .alloc_exec(size, BO_VRAM | BO_CPU_ACCESS)
                .map_err(|e| format!("alloc_exec failed: {e}"))?;
            {
                let mut m = bo
                    .mmap(true)
                    .map_err(|e| format!("shader mmap failed: {e}"))?;
                m.as_mut_slice()[..bytes.len()].copy_from_slice(&bytes);
            }
            let va = bo.gpu_va();
            if va & 0xff != 0 {
                return Err("shader BO VA not 256-byte aligned".into());
            }
            // SAFETY: `DirectState::drop` clears all pipelines before dropping `self.vm`/`self.gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            Ok((bo_static, va))
        }

        fn ensure_cmd_bo(&mut self, needed_bytes: u64) -> Result<(u64, u64), String> {
            let want = align_up(needed_bytes.max(DEFAULT_CMD_BO_BYTES), PAGE_SIZE)
                .ok_or("cmd_bo size overflow")?;
            let realloc = match &self.cmd_bo {
                Some((_, _, cap)) => *cap < want,
                None => true,
            };
            if realloc {
                self.cmd_bo = None;
                let bo = self
                    .vm
                    .alloc_exec(want, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("cmd_bo alloc_exec failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.cmd_bo = Some((mapped, bo_static, want));
            }
            let (_, bo, cap) = self.cmd_bo.as_ref().expect("cmd_bo initialized");
            Ok((bo.gpu_va(), *cap))
        }

        fn write_cmd_bo(&mut self, bytes: &[u8]) -> Result<(), String> {
            let needed = u64::try_from(bytes.len()).map_err(|_| "cmd buffer too large")?;
            self.ensure_cmd_bo(needed)?;
            let (mapped, bo, _) = self.cmd_bo.as_mut().expect("cmd_bo initialized");
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[..bytes.len()].copy_from_slice(bytes);
                Ok(())
            } else {
                bo.write(0, bytes)
                    .map_err(|e| format!("cmd_bo write failed: {e}"))
            }
        }

        fn ensure_push_bo(&mut self) -> Result<u64, String> {
            if self.push_bo.is_none() {
                let bo = self
                    .vm
                    .alloc_readonly(PUSH_RING_BYTES, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("push_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.push_bo = Some((mapped, bo_static));
            }
            Ok(self.push_bo.as_ref().expect("push_bo initialized").1.gpu_va())
        }

        fn write_push_slot(&mut self, slot: usize, data: &[u8; MAX_PUSH_BYTES]) -> Result<u64, String> {
            if slot >= PUSH_RING_SLOTS {
                return Err("exceeded per-frame push-constant slot cap".into());
            }
            let base_va = self.ensure_push_bo()?;
            let off = slot * MAX_PUSH_BYTES;
            let (mapped, bo) = self.push_bo.as_mut().expect("push_bo initialized");
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[off..off + MAX_PUSH_BYTES].copy_from_slice(data);
            } else {
                bo.write(off as u64, data)
                    .map_err(|e| format!("push_bo write failed: {e}"))?;
            }
            Ok(base_va + off as u64)
        }

        fn ensure_desc_bo(&mut self) -> Result<u64, String> {
            if self.desc_bo.is_none() {
                let bo = self
                    .vm
                    .alloc_readonly(DESC_RING_BYTES, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("desc_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.desc_bo = Some((mapped, bo_static));
            }
            Ok(self.desc_bo.as_ref().expect("desc_bo initialized").1.gpu_va())
        }

        fn write_desc_slot(&mut self, slot: usize, table: &[u8]) -> Result<u64, String> {
            if slot >= DESC_RING_SLOTS {
                return Err("exceeded per-frame descriptor-table slot cap".into());
            }
            if table.len() > DESC_SLOT_BYTES {
                return Err(format!("descriptor table {} bytes exceeds {DESC_SLOT_BYTES}", table.len()));
            }
            let base_va = self.ensure_desc_bo()?;
            let off = slot * DESC_SLOT_BYTES;
            let (mapped, bo) = self.desc_bo.as_mut().expect("desc_bo initialized");
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[off..off + table.len()].copy_from_slice(table);
            } else {
                bo.write(off as u64, table)
                    .map_err(|e| format!("desc_bo write failed: {e}"))?;
            }
            Ok(base_va + off as u64)
        }

        fn ensure_rings_bo(&mut self) -> Result<u64, String> {
            if let Some((_, va)) = self.rings_bo {
                return Ok(va);
            }
            let total = RING_BYTES
                .checked_add(RING_ALIGN)
                .ok_or("rings footprint overflow")?;
            let bo = self
                .vm
                .alloc(total, BO_VRAM)
                .map_err(|e| format!("rings_bo alloc failed: {e}"))?;
            let aligned_va =
                align_up(bo.gpu_va(), RING_ALIGN).ok_or("rings VA alignment overflow")?;
            // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            self.rings_bo = Some((bo_static, aligned_va));
            Ok(aligned_va)
        }

        fn ensure_scratch(&mut self, scratch_dwords: u32) -> Result<Option<Scratch>, String> {
            if scratch_dwords == 0 {
                return Ok(None);
            }
            let wave_bytes = Scratch::wave_bytes(scratch_dwords, 32);
            let waves = MAX_SCRATCH_WAVES_PER_SE.min(64);
            let per_se = u64::from(wave_bytes) * u64::from(waves);
            let total_bytes = per_se.checked_mul(4).ok_or("scratch size overflow")?;
            let total_u32 = u32::try_from(total_bytes).map_err(|_| "scratch > 4 GiB")?;
            let realloc = match &self.scratch_bo {
                Some((_, cap)) => *cap < total_u32,
                None => true,
            };
            if realloc {
                self.scratch_bo = None;
                let alloc_sz = align_up(total_bytes, PAGE_SIZE).ok_or("scratch align overflow")?;
                let bo = self
                    .vm
                    .alloc(alloc_sz, BO_VRAM)
                    .map_err(|e| format!("scratch_bo alloc failed: {e}"))?;
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.scratch_bo = Some((bo_static, total_u32));
            }
            let va = self.scratch_bo.as_ref().expect("scratch_bo initialized").0.gpu_va();
            Ok(Some(Scratch {
                va,
                wave_bytes,
                waves,
            }))
        }

        fn write_buffer_range(&mut self, id: ResourceId, offset: u64, data: &[u8]) -> Result<(), String> {
            let buf = self
                .buffers
                .get_mut(&id)
                .ok_or_else(|| format!("unknown native buffer {}", id.raw()))?;
            let start = usize::try_from(offset).map_err(|_| "buffer offset overflow")?;
            let end = offset
                .checked_add(data.len() as u64)
                .filter(|&e| e <= buf.logical_size)
                .ok_or("native buffer write out of range")?;
            let _ = end;
            if let Some(m) = buf.mapped.as_mut() {
                m.as_mut_slice()[start..start + data.len()].copy_from_slice(data);
                Ok(())
            } else {
                buf.bo
                    .write(offset, data)
                    .map_err(|e| format!("bo.write failed: {e}"))
            }
        }

        fn read_buffer_range(&self, id: ResourceId, offset: u64, size: u64) -> Result<Vec<u8>, String> {
            let buf = self
                .buffers
                .get(&id)
                .ok_or_else(|| format!("unknown native buffer {}", id.raw()))?;
            let len = usize::try_from(size).map_err(|_| "buffer read length overflow")?;
            let start = usize::try_from(offset).map_err(|_| "buffer offset overflow")?;
            let _end = offset
                .checked_add(size)
                .filter(|&e| e <= buf.logical_size)
                .ok_or("native buffer read out of range")?;
            if len == 0 {
                return Ok(Vec::new());
            }
            if let Some(m) = buf.mapped.as_ref() {
                Ok(m.as_slice()[start..start + len].to_vec())
            } else {
                let mut out = vec![0u8; len];
                buf.bo
                    .read(offset, &mut out)
                    .map_err(|e| format!("bo.read failed: {e}"))?;
                Ok(out)
            }
        }

        fn fill_buffer_words(
            &mut self,
            id: ResourceId,
            offset: u64,
            size: u64,
            word: u32,
        ) -> Result<(), String> {
            let buf = self
                .buffers
                .get_mut(&id)
                .ok_or_else(|| format!("FillBuffer: unknown buffer {}", id.raw()))?;
            if offset > buf.logical_size {
                return Err("FillBuffer: offset beyond buffer".into());
            }
            let end = if size == u64::MAX {
                buf.logical_size
            } else {
                offset
                    .checked_add(size)
                    .ok_or("FillBuffer: range overflow")?
                    .min(buf.logical_size)
            };
            let span_bytes = (end - offset) as usize;
            let count = span_bytes / 4;
            if count == 0 {
                return Ok(());
            }
            let pattern = word.to_le_bytes();
            let start = usize::try_from(offset).map_err(|_| "FillBuffer: offset overflow")?;
            if let Some(m) = buf.mapped.as_mut() {
                let slice = &mut m.as_mut_slice()[start..start + count * 4];
                for chunk in slice.chunks_exact_mut(4) {
                    chunk.copy_from_slice(&pattern);
                }
            } else {
                let mut bytes = Vec::with_capacity(count * 4);
                for _ in 0..count {
                    bytes.extend_from_slice(&pattern);
                }
                buf.bo
                    .write(offset, &bytes)
                    .map_err(|e| format!("FillBuffer bo.write failed: {e}"))?;
            }
            Ok(())
        }

        fn submit_ib(&mut self, dwords: &[u32], engine: u32, require_gfx: bool) -> Result<(), String> {
            if dwords.is_empty() {
                return Ok(());
            }
            let bytes: Vec<u8> = dwords.iter().flat_map(|w| w.to_le_bytes()).collect();
            self.write_cmd_bo(&bytes)?;
            let fence_val = self
                .next_fence
                .checked_add(1)
                .ok_or("direct syncobj timeline exhausted")?;
            self.next_fence = fence_val;
            let (_, cmd_bo, _) = self.cmd_bo.as_ref().expect("cmd_bo populated");
            let n_dwords = u32::try_from(dwords.len()).map_err(|_| "IB dword count overflow")?;
            self.vm
                .submit_multi(
                    cmd_bo,
                    n_dwords,
                    engine,
                    require_gfx,
                    &[],
                    &[(&*self.sync, fence_val)],
                    SUBMIT_DEADLINE_NS,
                )
                .map_err(|e| format!("vm.submit_multi failed: {e}"))?;
            self.sync
                .wait(fence_val, WAIT_TIMEOUT_MS)
                .map_err(|e| format!("sync.wait failed: {e}"))?;
            Ok(())
        }
    }

    fn compile_spirv_to_gir(spirv: &[u8]) -> Result<atrium_gir::Function, String> {
        let opts = SpvOptions {
            native_subgroups: true,
            builtin_blocks: true,
            ..SpvOptions::default()
        };
        let module = translate_with_options(spirv, &opts)
            .map_err(|e| format!("SPIR-V frontend error: {e:?}"))?;
        let mut func = gir_build(&module, 0)
            .map_err(|e| format!("GIR build error: {e:?}"))?;
        gir_optimize(&mut func);
        Ok(func)
    }

    /// Direct-to-hardware RDNA4 backend for Capsicum-confined workers.
    pub struct Rdna4DirectBackend(Mutex<DirectState>);

    impl Rdna4DirectBackend {
        /// Open from `ATRIUM_GPU_DEVICE_FD` (broker-minted ClientFile) or
        /// `/dev/atrium-gpu0`, create VM/syncobj, and enter Capsicum when
        /// `ATRIUM_GPU_CAPSICUM=1`.
        pub fn open_from_env() -> Result<Self, String> {
            let gpu = match std::env::var("ATRIUM_GPU_DEVICE_FD") {
                Ok(val) if !val.is_empty() => {
                    let raw: RawFd = val
                        .parse()
                        .map_err(|_| format!("invalid ATRIUM_GPU_DEVICE_FD={val:?}"))?;
                    if raw < 3 {
                        return Err(format!("ATRIUM_GPU_DEVICE_FD={raw} must be >= 3"));
                    }
                    // SAFETY: broker cleared FD_CLOEXEC and transferred ownership
                    // of a freshly minted GPU device descriptor >= 3 to this worker.
                    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
                    Gpu::from_owned_fd(owned)
                }
                _ => Gpu::open().map_err(|e| format!("Gpu::open failed: {e}"))?,
            };
            let caps = gpu
                .caps()
                .map_err(|e| format!("gpu.caps failed: {e}"))?;
            if caps.va_size == 0 {
                return Err("GPU reported zero VA size".into());
            }
            let gpu_box = Box::new(gpu);
            let vm = gpu_box
                .create_vm()
                .map_err(|e| format!("create_vm failed: {e}"))?;
            let sync = gpu_box
                .create_syncobj()
                .map_err(|e| format!("create_syncobj failed: {e}"))?;

            if std::env::var("ATRIUM_GPU_CAPSICUM").ok().as_deref() == Some("1") {
                enter_capsicum(gpu_box.as_raw_fd())
                    .map_err(|e| format!("enter_capsicum failed: {e}"))?;
            }

            // SAFETY: `DirectState::drop` explicitly drops `sync` and `vm` only after
            // clearing every child `Bo<'static>` and before dropping `gpu_box`.
            let vm_static: Vm<'static> = unsafe { std::mem::transmute(vm) };
            // SAFETY: see above; `sync` is dropped before `gpu_box`.
            let sync_static: Syncobj<'static> = unsafe { std::mem::transmute(sync) };

            Ok(Self(Mutex::new(DirectState {
                buffers: HashMap::new(),
                targets: HashMap::new(),
                compute_pipelines: HashMap::new(),
                graphics_pipelines: HashMap::new(),
                rings_bo: None,
                scratch_bo: None,
                push_bo: None,
                desc_bo: None,
                cmd_bo: None,
                next_fence: 0,
                sync: ManuallyDrop::new(sync_static),
                vm: ManuallyDrop::new(vm_static),
                _gpu: gpu_box,
            })))
        }

        fn state(&self) -> Result<MutexGuard<'_, DirectState>, String> {
            self.0
                .lock()
                .map_err(|_| "rdna4-direct state mutex poisoned".into())
        }

        fn execute_graphics(&self, st: &mut DirectState, commands: &[u8]) -> Result<(), String> {
            let plan = plan_direct_graphics(
                commands,
                |id| st.targets.get(&id).map(|t| (t.width, t.height)),
                |id| {
                    st.graphics_pipelines
                        .get(&id)
                        .map(|p| p.mode.stride())
                },
                |id| st.buffers.get(&id).map(|b| b.logical_size),
            )?;

            // Clear linear RGBA8 target (`COLOR_PITCH = 256` bytes/row) before draw.
            {
                let target = st
                    .targets
                    .get_mut(&plan.target_id)
                    .ok_or("missing native target")?;
                let mut clear_row = vec![0u8; plan.width as usize * 4];
                for px in clear_row.chunks_exact_mut(4) {
                    px.copy_from_slice(&plan.clear_rgba8);
                }
                if let Some(m) = target.mapped.as_mut() {
                    let slice = m.as_mut_slice();
                    for row in 0..plan.height as usize {
                        let off = row * graphics::COLOR_PITCH as usize;
                        slice[off..off + clear_row.len()].copy_from_slice(&clear_row);
                    }
                } else {
                    for row in 0..plan.height {
                        target
                            .bo
                            .write(u64::from(row) * u64::from(graphics::COLOR_PITCH), &clear_row)
                            .map_err(|e| format!("target clear write failed: {e}"))?;
                    }
                }
            }

            let rings_va = st.ensure_rings_bo()?;
            let target_va = st
                .targets
                .get(&plan.target_id)
                .ok_or("missing target")?
                .bo
                .gpu_va();
            let vertex_base_va = st
                .buffers
                .get(&plan.vertex_buffer_id)
                .ok_or("missing vertex buffer")?
                .bo
                .gpu_va();
            let vertex_va = vertex_base_va
                .checked_add(plan.vertex_offset)
                .ok_or("vertex_va overflow")?;
            let pipe = st
                .graphics_pipelines
                .get(&plan.pipeline_id)
                .ok_or("missing graphics pipeline")?;
            let draw_words = draw(&Draw {
                vs_va: pipe.vs_va,
                ps_va: pipe.ps_va,
                vs_vgprs: pipe.vs_vgprs,
                ps_vgprs: pipe.ps_vgprs,
                rings_va,
                target_va,
                vertex_va,
                interpolated: pipe.mode.interpolated(),
                first_vertex: plan.first_vertex,
                vertex_count: plan.vertex_count,
                width: plan.width,
                height: plan.height,
            })
            .map_err(|e| format!("graphics::draw failed: {e}"))?;

            let mut gfx_blob = Blob::default();
            gfx_blob.acquire_all();
            gfx_blob.dw.extend_from_slice(&draw_words);
            gfx_blob.pad(8);

            st.submit_ib(&gfx_blob.dw, ENGINE_GFX, true)?;

            // Read back tight RGBA8 rows from linear `COLOR_PITCH` target to readback buffer.
            let row_bytes = plan.width as usize * 4;
            let mut packed = vec![0u8; row_bytes * plan.height as usize];
            {
                let target = st
                    .targets
                    .get(&plan.target_id)
                    .ok_or("missing target after draw")?;
                if let Some(m) = target.mapped.as_ref() {
                    let slice = m.as_slice();
                    for row in 0..plan.height as usize {
                        let src_off = row * graphics::COLOR_PITCH as usize;
                        let dst_off = row * row_bytes;
                        packed[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&slice[src_off..src_off + row_bytes]);
                    }
                } else {
                    for row in 0..plan.height as usize {
                        let dst_off = row * row_bytes;
                        target
                            .bo
                            .read(
                                row as u64 * u64::from(graphics::COLOR_PITCH),
                                &mut packed[dst_off..dst_off + row_bytes],
                            )
                            .map_err(|e| format!("target readback failed: {e}"))?;
                    }
                }
            }
            st.write_buffer_range(plan.readback_buffer_id, plan.readback_offset, &packed)?;
            Ok(())
        }

        fn execute_compute(&self, st: &mut DirectState, commands: &[u8]) -> Result<(), String> {
            use aqueduct_gpu::frame::DispatchCmd;
            let mut decoder = FrameDecoder::new(commands);
            let mut bound_pipeline: Option<ResourceId> = None;
            let mut bindings: HashMap<(u32, u32), u64> = HashMap::new();
            let mut push_data = [0u8; MAX_PUSH_BYTES];
            let mut push_dirty = true;
            let mut push_slot: usize = 0;
            let mut last_push_va: Option<u64> = None;
            let mut desc_slot: usize = 0;

            let mut blob = Blob::compute();
            blob.acquire_all();
            let mut has_work = false;

            while let Some((op, body)) = decoder.next().map_err(|e| e.to_string())? {
                match op {
                    FrameOp::BindPipeline => {
                        let [raw] = words_exact::<1>(body, "BindPipeline")?;
                        let pid = ResourceId(raw);
                        if !st.compute_pipelines.contains_key(&pid) {
                            return Err(format!("unknown compute pipeline {raw}"));
                        }
                        bound_pipeline = Some(pid);
                    }
                    FrameOp::BindDescriptors => {
                        for dw in parse_bind_descriptors(body)? {
                            // STORAGE_BUFFER (7) / UNIFORM_BUFFER (6) bind buffer VA+offset.
                            if dw.buffer_id != 0 {
                                let bid = ResourceId(dw.buffer_id);
                                let buf = st
                                    .buffers
                                    .get(&bid)
                                    .ok_or_else(|| format!("unknown descriptor buffer {}", dw.buffer_id))?;
                                if dw.offset > buf.logical_size {
                                    return Err("descriptor offset beyond buffer".into());
                                }
                                let va = buf
                                    .bo
                                    .gpu_va()
                                    .checked_add(dw.offset)
                                    .ok_or("descriptor VA overflow")?;
                                bindings.insert((dw.set, dw.binding), va);
                            }
                        }
                    }
                    FrameOp::PushConstants => {
                        let (offset, payload) = parse_push_constants(body)?;
                        push_data[offset..offset + payload.len()].copy_from_slice(payload);
                        push_dirty = true;
                    }
                    FrameOp::Dispatch => {
                        let cmd = DispatchCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let pid = bound_pipeline.ok_or("Dispatch without BindPipeline")?;
                        let (
                            code_va,
                            abi,
                            vgprs,
                            local_size,
                            lds_bytes,
                            scratch_dwords,
                        ) = {
                            let pipe = st
                                .compute_pipelines
                                .get(&pid)
                                .ok_or("bound compute pipeline disappeared")?;
                            (
                                pipe.code_va,
                                pipe.abi.clone(),
                                pipe.vgprs,
                                pipe.local_size,
                                pipe.lds_bytes,
                                pipe.scratch_dwords,
                            )
                        };
                        let groups = [cmd.group_count_x, cmd.group_count_y, cmd.group_count_z];
                        let push_va = if abi.push {
                            if push_dirty || last_push_va.is_none() {
                                if push_slot >= PUSH_RING_SLOTS {
                                    // Flush accumulated dispatches before wrapping push ring.
                                    if has_work {
                                        blob.pad(8);
                                        st.submit_ib(&blob.dw, ENGINE_COMPUTE, false)?;
                                        blob = Blob::compute();
                                        blob.acquire_all();
                                        has_work = false;
                                    }
                                    push_slot = 0;
                                }
                                let va = st.write_push_slot(push_slot, &push_data)?;
                                push_slot += 1;
                                push_dirty = false;
                                last_push_va = Some(va);
                                Some(va)
                            } else {
                                last_push_va
                            }
                        } else {
                            None
                        };
                        let desc_table_va = if abi.descriptor_table {
                            let table = pack_descriptor_table(&abi, &bindings)?;
                            if desc_slot >= DESC_RING_SLOTS {
                                if has_work {
                                    blob.pad(8);
                                    st.submit_ib(&blob.dw, ENGINE_COMPUTE, false)?;
                                    blob = Blob::compute();
                                    blob.acquire_all();
                                    has_work = false;
                                }
                                desc_slot = 0;
                            }
                            let va = st.write_desc_slot(desc_slot, &table)?;
                            desc_slot += 1;
                            Some(va)
                        } else {
                            None
                        };
                        let user_sgprs = build_compute_user_sgprs(
                            &abi,
                            &bindings,
                            desc_table_va,
                            push_va,
                            groups,
                        )?;
                        let scratch = st.ensure_scratch(scratch_dwords)?;
                        emit_dispatch_at(
                            &mut blob,
                            &Dispatch {
                                shader_va: code_va,
                                vgprs,
                                user_sgprs,
                                threads: local_size,
                                groups,
                                wave32: true,
                                lds_bytes,
                                scratch,
                            },
                            [0; 3],
                        );
                        has_work = true;
                    }
                    FrameOp::PipelineBarrier => {
                        let _ = words_exact::<5>(body, "PipelineBarrier")?;
                        if has_work {
                            blob.cs_partial_flush();
                            blob.acquire_all();
                        }
                    }
                    FrameOp::FillBuffer => {
                        if body.len() != 28 {
                            return Err(format!("FillBuffer length {} != 28", body.len()));
                        }
                        let bid = ResourceId(u32::from_le_bytes([body[0], body[1], body[2], body[3]]));
                        let off = u64::from_le_bytes([
                            body[8], body[9], body[10], body[11], body[12], body[13], body[14],
                            body[15],
                        ]);
                        let sz = u64::from_le_bytes([
                            body[16], body[17], body[18], body[19], body[20], body[21], body[22],
                            body[23],
                        ]);
                        let word =
                            u32::from_le_bytes([body[24], body[25], body[26], body[27]]);
                        let dst_va_range = {
                            let buf = st
                                .buffers
                                .get(&bid)
                                .ok_or_else(|| format!("FillBuffer: unknown buffer {}", bid.raw()))?;
                            if off > buf.logical_size || off % 4 != 0 {
                                return Err("FillBuffer: invalid offset".into());
                            }
                            let end = if sz == u64::MAX {
                                buf.logical_size
                            } else {
                                off.checked_add(sz)
                                    .ok_or("FillBuffer: range overflow")?
                                    .min(buf.logical_size)
                            };
                            let bytes = (end - off) & !3u64;
                            let dst_va = buf
                                .bo
                                .gpu_va()
                                .checked_add(off)
                                .ok_or("FillBuffer VA overflow")?;
                            (dst_va, bytes)
                        };
                        if dst_va_range.1 > 0 {
                            blob.dma_fill(dst_va_range.0, dst_va_range.1, word);
                            blob.acquire_all();
                            has_work = true;
                        }
                    }
                    other => {
                        return Err(format!("unsupported compute frame op {other:?}"));
                    }
                }
            }

            if has_work {
                blob.pad(8);
                st.submit_ib(&blob.dw, ENGINE_COMPUTE, false)?;
            }
            Ok(())
        }
    }

    impl Backend for Rdna4DirectBackend {
        fn identity(&self) -> BackendId {
            BACKEND_ID
        }

        fn caps(&self) -> u64 {
            HandshakeResponse::CAPS_COMPUTE
                | HandshakeResponse::CAPS_SPIRV_UPLOAD
                | HandshakeResponse::CAPS_CHECKED_COMPUTE
                | HandshakeResponse::CAPS_CHECKED_GRAPHICS
                | HandshakeResponse::CAPS_VERTEX_COLOR
        }

        fn max_frame_bytes(&self) -> u32 {
            frame::MAX_FRAME
        }

        fn max_fences_inflight(&self) -> u32 {
            1
        }

        fn allocate_memory(&self, _size: u64, _mem_type_index: u8) -> [u8; 32] {
            [0; 32]
        }

        fn buffer_create_checked(&self, id: ResourceId, size: u64) -> Result<(), String> {
            let mut st = self.state()?;
            if size == 0 || size > MAX_BUFFER_BYTES || st.buffers.len() >= MAX_BUFFERS || st.buffers.contains_key(&id) {
                return Err("invalid native buffer id, size, or quota".into());
            }
            let alloc_size =
                align_up(size.max(PAGE_SIZE), PAGE_SIZE).ok_or("buffer size overflow")?;
            let bo = st
                .vm
                .alloc(alloc_size, BO_VRAM | BO_CPU_ACCESS)
                .map_err(|e| format!("buffer vm.alloc failed: {e}"))?;
            let mapped = bo.mmap(true).ok();
            // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            st.buffers.insert(
                id,
                DirectBuffer {
                    mapped,
                    bo: bo_static,
                    logical_size: size,
                },
            );
            Ok(())
        }

        fn buffer_destroyed(&self, id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.buffers.remove(&id);
            }
        }

        fn buffer_write_bytes(&self, id: ResourceId, offset: u64, data: &[u8]) -> Result<(), String> {
            let mut st = self.state()?;
            st.write_buffer_range(id, offset, data)
        }

        fn buffer_read_bytes(&self, id: ResourceId, offset: u64, size: u64) -> Result<Vec<u8>, String> {
            if size > u64::from(aqueduct::MAX_PAYLOAD - 6) {
                return Err("native read exceeds wire response limit".into());
            }
            let st = self.state()?;
            st.read_buffer_range(id, offset, size)
        }

        fn image_create_checked(&self, id: ResourceId, width: u32, height: u32) -> Result<(), String> {
            let mut st = self.state()?;
            if !(1..=64).contains(&width)
                || !(1..=64).contains(&height)
                || st.targets.len() >= MAX_TARGETS
                || st.targets.contains_key(&id)
            {
                return Err("invalid native target dimensions, id, or quota".into());
            }
            let _ = graphics::COLOR_PITCH;
            let size = align_up(u64::from(graphics::COLOR_PITCH) * 64, PAGE_SIZE)
                .ok_or("target size overflow")?;
            let bo = st
                .vm
                .alloc(size, BO_VRAM | BO_CPU_ACCESS)
                .map_err(|e| format!("target vm.alloc failed: {e}"))?;
            let mapped = bo.mmap(true).ok();
            // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            st.targets.insert(
                id,
                DirectTarget {
                    mapped,
                    bo: bo_static,
                    width,
                    height,
                },
            );
            Ok(())
        }

        fn image_destroyed(&self, id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.targets.remove(&id);
            }
        }

        fn register_compute_pipeline(
            &self,
            id: ResourceId,
            spirv: &[u8],
            _state: &Tier2ComputeStateBlob,
        ) -> Result<(), String> {
            let mut st = self.state()?;
            if st.compute_pipelines.len() >= MAX_PIPELINES
                || st.compute_pipelines.contains_key(&id)
            {
                return Err("compute pipeline id or quota".into());
            }
            let func = compile_spirv_to_gir(spirv)?;
            let bin: Binary = compile_rdna4(&func)
                .map_err(|e| format!("RDNA4 compute compiler error: {e:?}"))?;
            let (code_bo, code_va) = st.alloc_exec_code(&bin.code)?;
            st.compute_pipelines.insert(
                id,
                DirectComputePipeline {
                    _code_bo: code_bo,
                    code_va,
                    abi: bin.abi,
                    vgprs: bin.vgprs,
                    local_size: bin.local_size,
                    lds_bytes: bin.lds_bytes,
                    scratch_dwords: bin.scratch_dwords,
                },
            );
            Ok(())
        }

        fn register_graphics_pipeline(
            &self,
            id: ResourceId,
            vs: &[u8],
            fs: &[u8],
            state: &Tier2PipelineStateBlob,
        ) -> Result<(), String> {
            let mut st = self.state()?;
            if st.graphics_pipelines.len() >= MAX_PIPELINES
                || st.graphics_pipelines.contains_key(&id)
            {
                return Err("graphics pipeline id or quota".into());
            }
            let vs_func = compile_spirv_to_gir(vs)?;
            let fs_func = compile_spirv_to_gir(fs)?;
            let mode = validate_graphics_state(state, vs_func.inputs.len())?;
            let vs_bin = vertex_fetch::compile(&vs_func, mode.layout().attributes())
                .map_err(|e| format!("RDNA4 vertex compiler error: {e:?}"))?;
            let fs_bin = compile_rdna4(&fs_func)
                .map_err(|e| format!("RDNA4 fragment compiler error: {e:?}"))?;
            let (vs_bo, vs_va) = st.alloc_exec_code(&vs_bin.code)?;
            let (fs_bo, ps_va) = st.alloc_exec_code(&fs_bin.code)?;
            st.graphics_pipelines.insert(
                id,
                DirectGraphicsPipeline {
                    _vs_bo: vs_bo,
                    _fs_bo: fs_bo,
                    vs_va,
                    ps_va,
                    vs_vgprs: vs_bin.vgprs.max(1),
                    ps_vgprs: fs_bin.vgprs.max(1),
                    mode,
                },
            );
            Ok(())
        }

        fn pipeline_destroyed(&self, id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.compute_pipelines.remove(&id);
                st.graphics_pipelines.remove(&id);
            }
        }

        fn submit_frame_checked(
            &self,
            _fence: ResourceId,
            _timeline: u64,
            commands: &[u8],
        ) -> Result<bool, String> {
            if commands.len() > frame::MAX_FRAME as usize {
                return Err("native frame exceeds limit".into());
            }
            let mut st = self.state()?;
            let first = FrameDecoder::new(commands)
                .next()
                .map_err(|e| e.to_string())?;
            if matches!(first, Some((FrameOp::BeginRenderPass, _))) {
                self.execute_graphics(&mut st, commands)?;
            } else {
                self.execute_compute(&mut st, commands)?;
            }
            Ok(true)
        }

        fn submit_frame(
            &self,
            fence_id: ResourceId,
            timeline: u64,
            frame_buf: &[u8],
        ) -> bool {
            self.submit_frame_checked(fence_id, timeline, frame_buf)
                .unwrap_or(false)
        }
    }
}

#[cfg(target_os = "freebsd")]
pub use hw::Rdna4DirectBackend;

#[cfg(test)]
mod tests {
    use super::*;
    use aqueduct_gpu::frame::FrameBuilder;
    use atrium_gir::Stage;

    #[test]
    fn parses_valid_and_rejects_malformed_descriptors() {
        let mut b = FrameBuilder::new(256);
        b.push_bind_storage_buffers(&[(0, 11), (2, 22)]).unwrap();
        let mut d = FrameDecoder::new(b.as_bytes());
        let (op, body) = d.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BindDescriptors);
        let parsed = parse_bind_descriptors(body).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!((parsed[0].binding, parsed[0].buffer_id), (0, 11));
        assert_eq!((parsed[1].binding, parsed[1].buffer_id), (2, 22));

        // Truncated header & wrong body length must error cleanly.
        assert!(parse_bind_descriptors(&[0; 4]).is_err());
        assert!(parse_bind_descriptors(&body[..body.len() - 1]).is_err());

        // Count above MAX_DESCRIPTOR_WRITES must be rejected.
        let mut bad = Vec::new();
        bad.extend_from_slice(&0u32.to_le_bytes());
        bad.extend_from_slice(&((MAX_DESCRIPTOR_WRITES as u32) + 1).to_le_bytes());
        assert!(parse_bind_descriptors(&bad).is_err());
    }

    #[test]
    fn parses_push_constants_bounds() {
        let mut body = vec![0x10u8, 8, 0, 0];
        body.extend_from_slice(&42u32.to_le_bytes());
        let (off, payload) = parse_push_constants(&body).unwrap();
        assert_eq!(off, 8);
        assert_eq!(payload, &42u32.to_le_bytes());

        assert!(parse_push_constants(&[0, 0, 0]).is_err());
        let mut overflow = vec![0u8, 250, 0, 0];
        overflow.extend_from_slice(&[1u8; 16]);
        assert!(parse_push_constants(&overflow).is_err());
    }

    #[test]
    fn builds_compute_user_sgprs_in_abi_order() {
        let f = atrium_gir::Function {
            name: "k".into(),
            stage: Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![(0, 0), (0, 3)],
            push_bytes: 16,
            workgroup_bytes: 0,
            body: atrium_gir::Region::default(),
        };
        let mut abi = Abi::for_function(&f);
        abi.num_workgroups = true;
        let mut map = HashMap::new();
        map.insert((0, 0), 0x1_0000_2000);
        map.insert((0, 3), 0x2_0000_4000);
        let sgprs =
            build_compute_user_sgprs(&abi, &map, None, Some(0x3_0000_8000), [8, 2, 1]).unwrap();
        assert_eq!(
            sgprs,
            vec![
                0x0000_2000,
                1,
                0x0000_4000,
                2,
                0x0000_8000,
                3,
                8,
                2,
                1,
            ]
        );

        // Descriptor-table mode (> 8 buffers): 2 SGPRs for table + 3 for NumWorkgroups.
        let mut f10 = f;
        f10.buffers = (0..10).map(|b| (0, b)).collect();
        f10.push_bytes = 0;
        let mut abi10 = Abi::for_function(&f10);
        abi10.num_workgroups = true;
        assert!(abi10.descriptor_table);
        let mut map10 = HashMap::new();
        for b in 0..10u32 {
            map10.insert((0, b), 0x1_0000_0000 + u64::from(b) * 0x1000);
        }
        let table = pack_descriptor_table(&abi10, &map10).unwrap();
        assert_eq!(table.len(), 80);
        assert_eq!(
            u64::from_le_bytes(table[72..80].try_into().unwrap()),
            0x1_0000_9000
        );
        let sgprs10 =
            build_compute_user_sgprs(&abi10, &map10, Some(0x5_0000_4000), None, [4, 1, 1])
                .unwrap();
        assert_eq!(sgprs10, vec![0x0000_4000, 5, 4, 1, 1]);
    }

    #[test]
    fn plans_valid_and_rejects_out_of_range_graphics_frame() {
        let one = 1.0f32.to_bits();
        let eight = 8.0f32.to_bits();
        let mut f = FrameBuilder::new(512);
        for (op, words) in [
            (FrameOp::BeginRenderPass, vec![10, 0, 0, one, 0, 0, one, 0, 0, 8, 8]),
            (FrameOp::BindPipeline, vec![11]),
            (FrameOp::SetViewport, vec![0, 0, eight, eight, 0, one]),
            (FrameOp::SetScissor, vec![0, 0, 8, 8]),
            (FrameOp::BindVertexBuf, vec![0, 12, 4, 0]),
            (FrameOp::Draw, vec![3, 1, 1, 0]),
            (FrameOp::EndRenderPass, vec![]),
            (
                FrameOp::CopyImgToBuf,
                vec![10, 13, 6, 1, 8, 0, 0, 0, 1, 0, 0, 1, 0, 0, 0, 8, 8, 1],
            ),
        ] {
            let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            f.push(op, &bytes).unwrap();
        }
        let plan = plan_direct_graphics(
            f.as_bytes(),
            |id| (id == ResourceId(10)).then_some((8, 8)),
            |id| (id == ResourceId(11)).then_some(28),
            |id| match id.raw() {
                12 => Some(116),
                13 => Some(264),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(plan.clear_rgba8, [255, 0, 0, 255]);
        assert_eq!(plan.first_vertex, 1);

        // Smaller vertex buffer must be rejected.
        assert!(plan_direct_graphics(
            f.as_bytes(),
            |id| (id == ResourceId(10)).then_some((8, 8)),
            |id| (id == ResourceId(11)).then_some(28),
            |id| match id.raw() {
                12 => Some(115),
                13 => Some(264),
                _ => None,
            },
        )
        .is_err());
    }
}
