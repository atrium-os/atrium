//! Target-agnostic `aqueduct-gpu` wire command decoders, render-pass/subresource
//! planners, slab tier selection, and checked memory helpers shared by Tier-3
//! GPU backends.

#![cfg_attr(not(any(target_os = "freebsd", test)), allow(dead_code))]

use aqueduct_gpu::frame::{
    CopyBufferCmd, CopyImageCmd, ImageSubresourceRangeWire, MAX_CLEAR_RANGES, MAX_COPY_REGIONS,
};
use aqueduct_gpu::ids::ResourceId;

pub(crate) const MAX_DESCRIPTOR_WRITES: usize = 64;
pub(crate) const DESCRIPTOR_WRITE_SIZE: usize = 36;
pub(crate) const MAX_PUSH_BYTES: usize = 256;

/// Maximum frame command buffer size supported by direct Tier-3 backends.
pub(crate) const DIRECT_MAX_FRAME_BYTES: u32 = 1 << 20;

/// Small/large VRAM & staging sub-allocation slab constants.
pub(crate) const VRAM_SLAB_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const VRAM_SLAB_MAX_ALLOC: u64 = 256 * 1024;
pub(crate) const STAGING_SLAB_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const STAGING_SLAB_MAX_ALLOC: u64 = 64 * 1024;
pub(crate) const LARGE_VRAM_SLAB_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const LARGE_VRAM_SLAB_MAX_ALLOC: u64 = 4 * 1024 * 1024;
pub(crate) const LARGE_STAGING_SLAB_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const LARGE_STAGING_SLAB_MAX_ALLOC: u64 = 4 * 1024 * 1024;

pub(crate) const MAX_INDIRECT_DRAWS: u32 = 65_536;
pub(crate) const MAX_DISPATCH_DIM: u32 = 65_535;
pub(crate) const MAX_DISPATCH_TOTAL_GROUPS: u64 = 1 << 24;
pub(crate) const MAX_RT_VARIANTS: usize = 64;

/// Round `val` up to a power-of-two `align`.
pub(crate) fn align_up(val: u64, align: u64) -> Option<u64> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    let mask = align - 1;
    val.checked_add(mask).map(|v| v & !mask)
}

/// Decoded `FrameOp::BindDescriptors` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DescriptorWrite {
    pub set: u32,
    pub binding: u32,
    pub dtype: u32,
    pub buffer_id: u32,
    pub image_id: u32,
    pub sampler_id: u32,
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
        let image_id = u32::from_le_bytes([rec[12], rec[13], rec[14], rec[15]]);
        let sampler_id = u32::from_le_bytes([rec[16], rec[17], rec[18], rec[19]]);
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
            image_id,
            sampler_id,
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

/// Queue of pending query writes committed on GPU submission.
#[derive(Debug, Default)]
pub(crate) struct PendingQueryWrites {
    entries: Vec<(ResourceId, u32)>,
}

impl PendingQueryWrites {
    pub fn push(&mut self, pool_id: ResourceId, query: u32) {
        self.entries.push((pool_id, query));
    }

    pub fn remove_range(&mut self, pool_id: ResourceId, first_query: u32, query_count: u32) {
        let end = first_query.saturating_add(query_count);
        self.entries
            .retain(|&(pid, q)| pid != pool_id || q < first_query || q >= end);
    }

    pub fn commit(&mut self, mut mark_written: impl FnMut(ResourceId, u32)) {
        for (pid, q) in self.entries.drain(..) {
            mark_written(pid, q);
        }
    }

    pub fn take_all(&mut self) -> Vec<(ResourceId, u32)> {
        std::mem::take(&mut self.entries)
    }
}

/// Compute target array-layer range for render-pass pre-clearing.
/// The layers a pass's load-op clear covers, as image layers: the view's
/// `base_layer` plus the view index (multiview), or plus 0 (single-layer
/// clear), or the pass's `pass_layers` from `base_layer` (else the views'
/// `view_layers`, else every layer from it). Refuses a pass or view index
/// past the views' layers, and a range past the image's.
pub(crate) fn rp_preclear_layer_range(
    multiview: bool,
    view_index: u32,
    base_layer: u32,
    pass_layers: Option<u32>,
    view_layers: Option<u32>,
    array_layers: u32,
    single_layer_clear: bool,
) -> Result<std::ops::Range<u32>, String> {
    let array_layers = array_layers.max(1);
    let avail = match view_layers {
        Some(n) => n,
        None => array_layers.checked_sub(base_layer).ok_or("view base layer past the image's layers")?,
    };
    if pass_layers.is_some_and(|n| n > avail) {
        return Err(format!("pass of {} layers through views of {avail}", pass_layers.unwrap_or(0)));
    }
    let (start, count) = if multiview {
        if view_index >= avail {
            return Err(format!("view index {view_index} past the views' {avail} layers"));
        }
        (base_layer.checked_add(view_index).ok_or("view layer overflows")?, 1)
    } else if single_layer_clear {
        (base_layer, 1)
    } else {
        (base_layer, pass_layers.unwrap_or(avail).max(1))
    };
    let end = start.checked_add(count).ok_or("pass layer range overflows")?;
    if end > array_layers || count == 0 {
        return Err(format!("pass layers {start}..{end} outside the image's {array_layers} layers"));
    }
    Ok(start..end)
}

/// Unconditionally validate `view_index < array_layers`.
pub(crate) fn validate_view_index_against_layers(
    view_index: u32,
    array_layers: u32,
    role: &str,
    id: ResourceId,
) -> Result<(), String> {
    if view_index >= array_layers {
        return Err(format!(
            "SetViewIndex {view_index} >= {role} attachment {} array_layers {array_layers}",
            id.raw()
        ));
    }
    Ok(())
}

/// Bounds-checked write into a CPU-mapped BO slice.
pub(crate) fn checked_mapped_write(
    dst: &mut [u8],
    offset: usize,
    src: &[u8],
    label: &str,
) -> Result<(), String> {
    let end = offset
        .checked_add(src.len())
        .ok_or_else(|| format!("{label} mapped end offset overflow"))?;
    let slice = dst
        .get_mut(offset..end)
        .ok_or_else(|| format!("{label} exceeds mapped backing"))?;
    slice.copy_from_slice(src);
    Ok(())
}

/// Bounds-checked read from a CPU-mapped BO slice.
pub(crate) fn checked_mapped_read(
    src: &[u8],
    offset: usize,
    dst: &mut [u8],
    label: &str,
) -> Result<(), String> {
    let end = offset
        .checked_add(dst.len())
        .ok_or_else(|| format!("{label} mapped end offset overflow"))?;
    let slice = src
        .get(offset..end)
        .ok_or_else(|| format!("{label} exceeds mapped backing"))?;
    dst.copy_from_slice(slice);
    Ok(())
}

/// Compact sparse logical MRT slots into contiguous physical export slots (`0..4`).
pub(crate) fn compute_mrt_remap(color_ids: &[Option<ResourceId>]) -> ([u8; 4], Vec<usize>) {
    if !color_ids.iter().any(Option::is_none) {
        return ([0, 1, 2, 3], (0..color_ids.len().min(4)).collect());
    }
    let mut remap = [0xffu8; 4];
    let mut active_slots = Vec::with_capacity(4);
    for (orig, cid_opt) in color_ids.iter().enumerate().take(4) {
        if cid_opt.is_some() {
            let phys = active_slots.len() as u8;
            remap[orig] = phys;
            active_slots.push(orig);
        }
    }
    (remap, active_slots)
}

/// Parse an opt-in boolean environment value defaulting to `true` unless `"0"`, `"false"`, or `"off"`.
pub(crate) fn parse_opt_env_flag(val: Option<&str>) -> bool {
    val.map(|v| {
        let s = v.trim();
        !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
    })
    .unwrap_or(true)
}

/// Decode `VkTraceRaysIndirectCommandKHR` (`width, height, depth`) from 12 little-endian bytes.
pub(crate) fn decode_trace_rays_indirect_dims(bytes: &[u8]) -> Result<(u32, u32, u32), String> {
    if bytes.len() < 12 {
        return Err(format!("TraceRaysIndirect command length {} < 12", bytes.len()));
    }
    let width = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    let height = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let depth = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    Ok((width, height, depth))
}

/// Decode `VkTraceRaysIndirectCommand2KHR` (104 bytes) into [`aqueduct_gpu::TraceRaysCmd`].
pub(crate) fn decode_trace_rays_indirect2_cmd(
    bytes: &[u8],
) -> Result<aqueduct_gpu::TraceRaysCmd, String> {
    if bytes.len() < 104 {
        return Err(format!("TraceRaysIndirect2 command length {} < 104", bytes.len()));
    }
    let u64_at = |off: usize| -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    };
    let u32_at = |off: usize| -> u32 {
        u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
    };
    let raygen_addr = u64_at(0);
    let raygen_size = u64_at(8);
    Ok(aqueduct_gpu::TraceRaysCmd {
        raygen: aqueduct_gpu::StridedDeviceAddressRegion {
            device_address: raygen_addr,
            stride: raygen_size,
            size: raygen_size,
        },
        miss: aqueduct_gpu::StridedDeviceAddressRegion {
            device_address: u64_at(16),
            size: u64_at(24),
            stride: u64_at(32),
        },
        hit: aqueduct_gpu::StridedDeviceAddressRegion {
            device_address: u64_at(40),
            size: u64_at(48),
            stride: u64_at(56),
        },
        callable: aqueduct_gpu::StridedDeviceAddressRegion {
            device_address: u64_at(64),
            size: u64_at(72),
            stride: u64_at(80),
        },
        width: u32_at(88),
        height: u32_at(92),
        depth: u32_at(96),
    })
}

/// Number of push-constant bytes to copy into a per-draw push slot.
pub(crate) fn effective_push_copy_len(copy_bytes: usize, compact: bool, max_push: usize) -> usize {
    if compact {
        copy_bytes.next_multiple_of(4).clamp(4, max_push)
    } else {
        max_push
    }
}

/// Return true when the per-frame push-constant ring has enough capacity for `copy_bytes`.
pub(crate) fn has_push_ring_space(
    push_cursor: usize,
    push_slot: usize,
    copy_bytes: usize,
    dense: bool,
    max_push: usize,
    ring_bytes: usize,
) -> bool {
    if dense {
        let alloc_len = copy_bytes.next_multiple_of(16).clamp(16, max_push);
        push_cursor.checked_add(alloc_len).is_some_and(|e| e <= ring_bytes)
    } else {
        (push_slot + 1)
            .checked_mul(max_push)
            .is_some_and(|e| e <= ring_bytes)
    }
}

/// Allocate `(ring_byte_offset, copy_len)` inside the per-frame push-constant ring.
pub(crate) fn alloc_push_ring_offset(
    push_cursor: &mut usize,
    push_slot: &mut usize,
    copy_bytes: usize,
    dense: bool,
    max_push: usize,
    ring_bytes: usize,
) -> Option<(usize, usize)> {
    if dense {
        let alloc_len = copy_bytes.next_multiple_of(16).clamp(16, max_push);
        let end = push_cursor.checked_add(alloc_len)?;
        if end > ring_bytes {
            return None;
        }
        let off = *push_cursor;
        *push_cursor = end;
        *push_slot += 1;
        Some((off, effective_push_copy_len(copy_bytes, true, max_push)))
    } else {
        let off = push_slot.checked_mul(max_push)?;
        let end = off.checked_add(max_push)?;
        if end > ring_bytes {
            return None;
        }
        *push_slot += 1;
        Some((off, max_push))
    }
}

/// Slab allocation tier selected for a newly created native buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BufferSlabTier {
    Small,
    Large,
    Dedicated,
}

/// Choose whether a buffer uses the small slab, large slab, or a dedicated BO.
pub(crate) fn choose_buffer_slab_tier(
    is_staging: bool,
    size: u64,
    use_slabs: bool,
    large_slab_opt: bool,
) -> BufferSlabTier {
    if !use_slabs {
        return BufferSlabTier::Dedicated;
    }
    let (small_max, large_max) = if is_staging {
        (STAGING_SLAB_MAX_ALLOC, LARGE_STAGING_SLAB_MAX_ALLOC)
    } else {
        (VRAM_SLAB_MAX_ALLOC, LARGE_VRAM_SLAB_MAX_ALLOC)
    };
    if size <= small_max {
        BufferSlabTier::Small
    } else if large_slab_opt && size <= large_max {
        BufferSlabTier::Large
    } else {
        BufferSlabTier::Dedicated
    }
}

/// Return true when a GPU query pool should be sub-allocated out of the staging slab.
pub(crate) fn should_use_query_pool_staging_slab(
    use_slabs: bool,
    alloc_size: u64,
    large_slab_opt: bool,
) -> bool {
    use_slabs && large_slab_opt && alloc_size <= STAGING_SLAB_MAX_ALLOC
}

/// Choose a tile workgroup `local_size` for `VK_KHR_ray_tracing_pipeline` `TraceRays`.
pub(crate) fn choose_rt_trace_rays_local_size(
    width: u32,
    height: u32,
    enabled: bool,
) -> [u32; 3] {
    if !enabled {
        return [1, 1, 1];
    }
    if width >= 8 && height >= 8 && width % 8 == 0 && height % 8 == 0 {
        [8, 8, 1]
    } else if width >= 64 && width % 64 == 0 {
        [64, 1, 1]
    } else if width >= 32 && width % 32 == 0 {
        [32, 1, 1]
    } else {
        [1, 1, 1]
    }
}

/// Decoded `FrameOp::BeginRenderPass` body (supports 8B, 12B, and 44B variants).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParsedBeginRenderPass {
    pub target_image_id: u32,
    pub clear_rgba8: [u8; 4],
    pub clear_f32: [f32; 4],
    pub clear_words: Option<[u32; 4]>,
    pub preserve: bool,
    pub preserve_depth: bool,
    pub preserve_stencil: bool,
    pub single_layer_clear: bool,
    pub stencil_clear: u8,
    pub area: Option<(u32, u32, u32, u32)>,
    /// The pass's layer count (framebuffer layers, or `layerCount`), in the
    /// 48-byte form only.
    pub layer_count: Option<u32>,
}

/// Parse `FrameOp::BeginRenderPass` wire payload (`8`, `12`, `44` or `48`
/// bytes; 48 is 44 plus the pass's layer count).
pub(crate) fn parse_begin_render_pass(body: &[u8]) -> Result<ParsedBeginRenderPass, String> {
    match body.len() {
        8 | 12 => {
            let tid = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            let rgba8 = [body[4], body[5], body[6], body[7]];
            let flags = if body.len() == 12 {
                u32::from_le_bytes([body[8], body[9], body[10], body[11]])
            } else {
                0
            };
            let clear_f32 = rgba8.map(|c| f32::from(c) / 255.0);
            let preserve = flags & 1 != 0;
            Ok(ParsedBeginRenderPass {
                target_image_id: tid,
                clear_rgba8: rgba8,
                clear_f32,
                clear_words: None,
                preserve,
                preserve_depth: preserve,
                preserve_stencil: preserve,
                single_layer_clear: flags & 0x2000 != 0,
                stencil_clear: 0,
                area: None,
                layer_count: None,
            })
        }
        44 | 48 => {
            let mut w = [0u32; 12];
            for (i, dst) in w.iter_mut().enumerate().take(body.len() / 4) {
                let o = i * 4;
                *dst = u32::from_le_bytes([body[o], body[o + 1], body[o + 2], body[o + 3]]);
            }
            let flags = w[2];
            let preserve = flags & 0x01 != 0;
            let explicit_aspects = flags & 0x0400 != 0;
            let preserve_depth = if explicit_aspects {
                flags & 0x02 != 0
            } else {
                preserve
            };
            let preserve_stencil = if explicit_aspects {
                flags & 0x04 != 0
            } else {
                preserve
            };
            let clear_words = (flags & 0x0100 != 0).then_some([w[3], w[4], w[5], w[6]]);
            let stencil_clear = if flags & 0x0200 != 0 {
                ((flags >> 16) & 0xff) as u8
            } else {
                0
            };
            let clear_f32 = [
                f32::from_bits(w[3]),
                f32::from_bits(w[4]),
                f32::from_bits(w[5]),
                f32::from_bits(w[6]),
            ];
            let clear_rgba8 = clear_f32.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            let area = if w[9] > 0 || w[10] > 0 || w[0] == 0 {
                Some((w[7], w[8], w[9], w[10]))
            } else {
                None
            };
            Ok(ParsedBeginRenderPass {
                target_image_id: w[0],
                clear_rgba8,
                clear_f32,
                clear_words,
                preserve,
                preserve_depth,
                preserve_stencil,
                single_layer_clear: flags & 0x2000 != 0,
                stencil_clear,
                area,
                layer_count: if body.len() == 48 {
                    if !(1..=2048).contains(&w[11]) {
                        return Err(format!("BeginRenderPass layer count {} out of 1..=2048", w[11]));
                    }
                    Some(w[11])
                } else {
                    None
                },
            })
        }
        n => Err(format!("BeginRenderPass unexpected body length {n}")),
    }
}

/// Parse `FrameOp::BindColorAttachments` extra MRT image IDs.
pub(crate) fn parse_bind_color_attachments(body: &[u8]) -> Result<Vec<u32>, String> {
    if body.len() < 4 {
        return Err("BindColorAttachments body shorter than 4 bytes".into());
    }
    let count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
    if count > 3 {
        return Err(format!(
            "BindColorAttachments count {count} exceeds max 3 extra MRTs"
        ));
    }
    if body.len() != 4 + count * 4 {
        return Err(format!(
            "BindColorAttachments length {} != {}",
            body.len(),
            4 + count * 4
        ));
    }
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let off = 4 + i * 4;
        ids.push(u32::from_le_bytes([
            body[off],
            body[off + 1],
            body[off + 2],
            body[off + 3],
        ]));
    }
    Ok(ids)
}

/// Decoded buffer↔image copy region.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BufferImageCopyRegion {
    pub buffer_offset: u64,
    pub buffer_row_length: u32,
    pub buffer_image_height: u32,
    pub aspect_mask: u32,
    pub mip_level: u32,
    pub base_array_layer: u32,
    pub layer_count: u32,
    pub img_x: u32,
    pub img_y: u32,
    pub img_z: u32,
    pub extent_w: u32,
    pub extent_h: u32,
    pub extent_d: u32,
}

/// Parse bounded `CopyBufToImg` / `CopyImgToBuf` regions.
pub(crate) fn parse_buf_img_copy_regions(
    body: &[u8],
    op_name: &str,
) -> Result<(u32, u32, Vec<BufferImageCopyRegion>), String> {
    if body.len() < 16 {
        return Err(format!("{op_name} body shorter than 16 bytes"));
    }
    let id0 = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    let id1 = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let count = u32::from_le_bytes([body[12], body[13], body[14], body[15]]) as usize;
    if count > MAX_COPY_REGIONS {
        return Err(format!(
            "{op_name} region_count {count} exceeds max {MAX_COPY_REGIONS}"
        ));
    }
    let expected = 16 + count * 56;
    if body.len() != expected {
        return Err(format!(
            "{op_name} length {} != expected {expected}",
            body.len()
        ));
    }
    let mut regions = Vec::with_capacity(count);
    for r in 0..count {
        let reg = &body[16 + r * 56..16 + (r + 1) * 56];
        let buffer_offset = u64::from_le_bytes([
            reg[0], reg[1], reg[2], reg[3], reg[4], reg[5], reg[6], reg[7],
        ]);
        let buffer_row_length = u32::from_le_bytes([reg[8], reg[9], reg[10], reg[11]]);
        let buffer_image_height = u32::from_le_bytes([reg[12], reg[13], reg[14], reg[15]]);
        let aspect_mask = u32::from_le_bytes([reg[16], reg[17], reg[18], reg[19]]);
        let mip_level = u32::from_le_bytes([reg[20], reg[21], reg[22], reg[23]]);
        let base_array_layer = u32::from_le_bytes([reg[24], reg[25], reg[26], reg[27]]);
        let layer_count = u32::from_le_bytes([reg[28], reg[29], reg[30], reg[31]]);
        let raw_x = i32::from_le_bytes([reg[32], reg[33], reg[34], reg[35]]);
        let raw_y = i32::from_le_bytes([reg[36], reg[37], reg[38], reg[39]]);
        let raw_z = i32::from_le_bytes([reg[40], reg[41], reg[42], reg[43]]);
        if raw_x < 0 || raw_y < 0 || raw_z < 0 {
            return Err(format!(
                "{op_name} unsupported negative image offset ({raw_x}, {raw_y}, {raw_z})"
            ));
        }
        let extent_w = u32::from_le_bytes([reg[44], reg[45], reg[46], reg[47]]);
        let extent_h = u32::from_le_bytes([reg[48], reg[49], reg[50], reg[51]]);
        let extent_d = u32::from_le_bytes([reg[52], reg[53], reg[54], reg[55]]);
        if layer_count == 0 {
            return Err(format!("{op_name} layer_count must be >= 1"));
        }
        regions.push(BufferImageCopyRegion {
            buffer_offset,
            buffer_row_length,
            buffer_image_height,
            aspect_mask,
            mip_level,
            base_array_layer,
            layer_count,
            img_x: raw_x as u32,
            img_y: raw_y as u32,
            img_z: raw_z as u32,
            extent_w,
            extent_h,
            extent_d,
        });
    }
    Ok((id0, id1, regions))
}

/// Decoded image blit region.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ImageBlitRegion {
    pub src_mip: u32,
    pub src_base_layer: u32,
    pub src_layer_count: u32,
    pub dst_mip: u32,
    pub dst_base_layer: u32,
    pub dst_layer_count: u32,
    pub src_bounds: [i32; 4],
    pub dst_bounds: [i32; 4],
    pub src_z_bounds: [i32; 2],
    pub dst_z_bounds: [i32; 2],
}

/// Parse bounded `FrameOp::Blit` regions.
pub(crate) fn parse_blit_regions(
    body: &[u8],
) -> Result<(u32, u32, u32, Vec<ImageBlitRegion>), String> {
    if body.len() < 24 {
        return Err("Blit body shorter than 24 bytes".into());
    }
    let src_id = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    let dst_id = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let filter = u32::from_le_bytes([body[16], body[17], body[18], body[19]]);
    if filter > 1 {
        return Err(format!("unsupported Blit filter {filter}"));
    }
    let count = u32::from_le_bytes([body[20], body[21], body[22], body[23]]) as usize;
    if count > MAX_COPY_REGIONS {
        return Err(format!("Blit region_count {count} exceeds max {MAX_COPY_REGIONS}"));
    }
    let expected = 24 + count * 80;
    if body.len() != expected {
        return Err(format!("Blit length {} != expected {expected}", body.len()));
    }
    let rd_u32 = |s: &[u8], o: usize| u32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]]);
    let rd_i32 = |s: &[u8], o: usize| i32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]]);
    let mut regions = Vec::with_capacity(count);
    for i in 0..count {
        let r = &body[24 + i * 80..24 + (i + 1) * 80];
        let src_mip = rd_u32(r, 4);
        let src_base_layer = rd_u32(r, 8);
        let src_layer_count = rd_u32(r, 12);
        let src_z0 = rd_i32(r, 24);
        let src_z1 = rd_i32(r, 36);
        let dst_mip = rd_u32(r, 44);
        let dst_base_layer = rd_u32(r, 48);
        let dst_layer_count = rd_u32(r, 52);
        let dst_z0 = rd_i32(r, 64);
        let dst_z1 = rd_i32(r, 76);
        if src_layer_count == 0 || src_layer_count != dst_layer_count {
            return Err("Blit src/dst layer_count mismatch or zero".into());
        }
        if src_z0 < 0 || src_z1 < 0 || dst_z0 < 0 || dst_z1 < 0 {
            return Err("Blit negative Z bound".into());
        }
        regions.push(ImageBlitRegion {
            src_mip,
            src_base_layer,
            src_layer_count,
            dst_mip,
            dst_base_layer,
            dst_layer_count,
            src_bounds: [rd_i32(r, 16), rd_i32(r, 20), rd_i32(r, 28), rd_i32(r, 32)],
            dst_bounds: [rd_i32(r, 56), rd_i32(r, 60), rd_i32(r, 68), rd_i32(r, 72)],
            src_z_bounds: [src_z0, src_z1],
            dst_z_bounds: [dst_z0, dst_z1],
        });
    }
    Ok((src_id, dst_id, filter, regions))
}

/// Map a destination 3D slice index `dst_z` into `(z0, z1, tz)` source slice indices and blend factor.
pub(crate) fn compute_blit_z_sample(
    dst_z: u32,
    src_z_bounds: [i32; 2],
    dst_z_bounds: [i32; 2],
    src_depth: u32,
    filter: u32,
) -> (u32, u32, f32) {
    let max_z = src_depth.saturating_sub(1);
    let dz_span = f64::from(dst_z_bounds[1] - dst_z_bounds[0]);
    if dz_span.abs() < f64::EPSILON {
        let z = (src_z_bounds[0].min(src_z_bounds[1]).max(0) as u32).min(max_z);
        return (z, z, 0.0);
    }
    let t = (f64::from(dst_z) + 0.5 - f64::from(dst_z_bounds[0])) / dz_span;
    let sz_coord = f64::from(src_z_bounds[0]) + t * f64::from(src_z_bounds[1] - src_z_bounds[0]);
    if filter == 1 {
        let fz = (sz_coord - 0.5).clamp(0.0, f64::from(max_z));
        let z0 = fz.floor() as u32;
        let z1 = (z0 + 1).min(max_z);
        (z0, z1, (fz - f64::from(z0)) as f32)
    } else {
        let z = sz_coord.floor().clamp(0.0, f64::from(max_z)) as u32;
        (z, z, 0.0)
    }
}

/// Pack one query result (and optional availability) into `VK_QUERY_RESULT_*` bytes.
pub(crate) fn pack_query_result_entry(value: u64, avail: u64, flags: u32) -> Vec<u8> {
    let is_64 = (flags & 1) != 0;
    let with_avail = (flags & 4) != 0;
    let elem = if is_64 { 8 } else { 4 };
    let mut out = Vec::with_capacity(elem * (1 + usize::from(with_avail)));
    if is_64 {
        out.extend_from_slice(&value.to_le_bytes());
        if with_avail {
            out.extend_from_slice(&avail.to_le_bytes());
        }
    } else {
        out.extend_from_slice(&(value as u32).to_le_bytes());
        if with_avail {
            out.extend_from_slice(&(avail as u32).to_le_bytes());
        }
    }
    out
}

/// Clip a `ClearAttachments` rectangle `(x, y, width, height)` to `[0, rp_w) x [0, rp_h)`.
pub(crate) fn clip_clear_rect(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    rp_w: u32,
    rp_h: u32,
) -> Option<(u32, u32, u32, u32)> {
    let x_end = i64::from(x) + i64::from(width);
    let y_end = i64::from(y) + i64::from(height);
    if x_end <= 0 || y_end <= 0 {
        return None;
    }
    let x0 = (x.max(0) as u32).min(rp_w);
    let y0 = (y.max(0) as u32).min(rp_h);
    let x1 = x_end.min(i64::from(rp_w)) as u32;
    let y1 = y_end.min(i64::from(rp_h)) as u32;
    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);
    if w == 0 || h == 0 {
        None
    } else {
        Some((x0, y0, w, h))
    }
}

/// Validate `DrawIndirect` / `DrawIndexedIndirect` buffer offset, count, stride, and range.
pub(crate) fn validate_indirect_draw_params(
    off: u64,
    draw_count: u32,
    stride: u32,
    min_stride: u32,
    ind_rem: u64,
    op_name: &str,
) -> Result<(), String> {
    if off % 4 != 0 {
        return Err(format!("{op_name} offset {off} not 4-byte aligned"));
    }
    if draw_count > MAX_INDIRECT_DRAWS {
        return Err(format!(
            "{op_name} draw_count {draw_count} exceeds max {MAX_INDIRECT_DRAWS}"
        ));
    }
    if draw_count > 1 && (stride < min_stride || stride % 4 != 0) {
        return Err(format!(
            "{op_name} stride {stride} invalid for multi-draw (need >= {min_stride} and % 4 == 0)"
        ));
    }
    if draw_count > 0 {
        let need = u64::from(draw_count - 1)
            .checked_mul(u64::from(stride))
            .and_then(|n| n.checked_add(u64::from(min_stride)))
            .ok_or_else(|| format!("{op_name} range overflow"))?;
        if need > ind_rem {
            return Err(format!("{op_name} range exceeds buffer"));
        }
    }
    Ok(())
}

/// Validate compute `Dispatch` / RT dispatch group counts.
pub(crate) fn validate_dispatch_groups(groups: [u32; 3], op_name: &str) -> Result<(), String> {
    if groups[0] > MAX_DISPATCH_DIM
        || groups[1] > MAX_DISPATCH_DIM
        || groups[2] > MAX_DISPATCH_DIM
    {
        return Err(format!(
            "{op_name} group counts {:?} exceed max {MAX_DISPATCH_DIM}",
            groups
        ));
    }
    let total = u64::from(groups[0])
        .checked_mul(u64::from(groups[1]))
        .and_then(|n| n.checked_mul(u64::from(groups[2])))
        .ok_or_else(|| format!("{op_name} total group count overflow"))?;
    if total > MAX_DISPATCH_TOTAL_GROUPS {
        return Err(format!(
            "{op_name} total group count {total} exceeds max {MAX_DISPATCH_TOTAL_GROUPS}"
        ));
    }
    Ok(())
}

/// Validate `DispatchBase` checked `base[i] + groups[i] <= MAX_DISPATCH_DIM`.
pub(crate) fn validate_dispatch_base(base: [u32; 3], groups: [u32; 3]) -> Result<(), String> {
    validate_dispatch_groups(groups, "DispatchBase")?;
    for i in 0..3 {
        let end = base[i]
            .checked_add(groups[i])
            .ok_or_else(|| format!("DispatchBase base[{i}] + groups[{i}] overflow"))?;
        if end > MAX_DISPATCH_DIM {
            return Err(format!(
                "DispatchBase end id {end} on axis {i} exceeds max {MAX_DISPATCH_DIM}"
            ));
        }
    }
    Ok(())
}

/// Resolved subresource range `(aspect_mask, base_mip..mip_end, base_layer..layer_end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedSubresourceRange {
    pub aspect_mask: u32,
    pub base_mip: u32,
    pub mip_end: u32,
    pub base_layer: u32,
    pub layer_end: u32,
}

/// Validate and resolve bounded image clear subresource ranges (`1..=MAX_CLEAR_RANGES`).
pub(crate) fn resolve_subresource_ranges(
    ranges: &[ImageSubresourceRangeWire],
    mip_levels: u32,
    array_layers: u32,
    allowed_aspects: u32,
    fallback_aspect: u32,
    op_name: &str,
) -> Result<Vec<ResolvedSubresourceRange>, String> {
    if ranges.is_empty() || ranges.len() > MAX_CLEAR_RANGES {
        return Err(format!(
            "{op_name} range count {} not in 1..={MAX_CLEAR_RANGES}",
            ranges.len()
        ));
    }
    let mut out = Vec::with_capacity(ranges.len());
    for r in ranges {
        let aspect = if r.aspect_mask == 0 {
            fallback_aspect
        } else {
            r.aspect_mask
        };
        if aspect == 0 || (aspect & !allowed_aspects) != 0 {
            return Err(format!(
                "{op_name} range invalid aspect_mask {aspect:#x} (allowed {allowed_aspects:#x})"
            ));
        }
        if r.base_mip_level >= mip_levels {
            return Err(format!(
                "{op_name} base_mip_level {} >= mip_levels {mip_levels}",
                r.base_mip_level
            ));
        }
        let mip_end = if r.level_count == u32::MAX {
            mip_levels
        } else if r.level_count == 0 {
            return Err(format!("{op_name} level_count must be > 0"));
        } else {
            r.base_mip_level
                .checked_add(r.level_count)
                .filter(|&e| e <= mip_levels)
                .ok_or_else(|| format!("{op_name} mip range exceeds mip_levels {mip_levels}"))?
        };
        if r.base_array_layer >= array_layers {
            return Err(format!(
                "{op_name} base_array_layer {} >= array_layers {array_layers}",
                r.base_array_layer
            ));
        }
        let layer_end = if r.layer_count == u32::MAX {
            array_layers
        } else if r.layer_count == 0 {
            return Err(format!("{op_name} layer_count must be > 0"));
        } else {
            r.base_array_layer
                .checked_add(r.layer_count)
                .filter(|&e| e <= array_layers)
                .ok_or_else(|| {
                    format!("{op_name} layer range exceeds array_layers {array_layers}")
                })?
        };
        out.push(ResolvedSubresourceRange {
            aspect_mask: aspect,
            base_mip: r.base_mip_level,
            mip_end,
            base_layer: r.base_array_layer,
            layer_end,
        });
    }
    Ok(out)
}

/// Validate one SBT region (`Miss`, `HitGroup`, or `Callable`) in `TraceRays`.
pub(crate) fn validate_sbt_region(
    name: &str,
    device_address: u64,
    stride: u64,
    size: u64,
) -> Result<bool, String> {
    if size == 0 {
        return Ok(false);
    }
    if device_address == 0 || size < 4 || (stride != 0 && (stride < 4 || size < stride)) {
        return Err(format!(
            "SBT {name} region must have non-zero VA, size >= 4, and stride == 0 or (stride >= 4 and size >= stride)"
        ));
    }
    if (device_address & 3) != 0 || (stride & 3) != 0 {
        return Err(format!(
            "SBT {name} region address ({device_address:#x}) and stride ({stride}) must be 4-byte aligned"
        ));
    }
    Ok(true)
}

/// Normalize a single-record SBT region when `stride > declared_size >= handle_size`.
pub(crate) fn normalize_single_record_sbt_region(
    device_address: u64,
    stride: u64,
    declared_size: u64,
    handle_size: u64,
    backing_end_va: Option<u64>,
) -> (u64, u64) {
    if device_address != 0
        && (device_address & 3) == 0
        && (stride & 3) == 0
        && declared_size >= handle_size
        && stride > declared_size
    {
        if let Some(end_va) = backing_end_va {
            let rem = end_va.saturating_sub(device_address);
            if rem >= stride {
                return (stride, stride);
            }
            if rem >= declared_size {
                return (0, declared_size);
            }
        }
    }
    (stride, declared_size)
}

/// Normalize the Callable SBT region size when `declared_size >= handle_size` (`< stride`).
pub(crate) fn effective_callable_sbt_size(
    device_address: u64,
    stride: u64,
    declared_size: u64,
    handle_size: u64,
    backing_end_va: Option<u64>,
    max_coalesced_bytes: u64,
) -> u64 {
    if device_address != 0 && declared_size >= handle_size && stride > declared_size {
        if let Some(end_va) = backing_end_va {
            let rem = end_va.saturating_sub(device_address);
            if rem >= stride {
                return rem.min(max_coalesced_bytes);
            }
        }
    }
    declared_size
}

/// Validate [`CopyBufferCmd`] bounds against resolved buffer byte sizes.
pub(crate) fn validate_copy_buffer(
    cmd: &CopyBufferCmd,
    buf_size: impl Fn(u32) -> Option<u64>,
) -> Result<(), String> {
    let src_sz = buf_size(cmd.src_buffer_id)
        .ok_or_else(|| format!("CopyBuffer: unknown src buffer {}", cmd.src_buffer_id))?;
    let dst_sz = buf_size(cmd.dst_buffer_id)
        .ok_or_else(|| format!("CopyBuffer: unknown dst buffer {}", cmd.dst_buffer_id))?;
    for r in &cmd.regions {
        if r.src_offset
            .checked_add(r.size)
            .is_none_or(|e| e > src_sz)
        {
            return Err("CopyBuffer src region out of bounds".into());
        }
        if r.dst_offset
            .checked_add(r.size)
            .is_none_or(|e| e > dst_sz)
        {
            return Err("CopyBuffer dst region out of bounds".into());
        }
    }
    Ok(())
}

/// Compute destination extent `(dst_w, dst_h)` for a `CopyImage` region.
#[allow(clippy::too_many_arguments)]
pub(crate) fn copy_image_dst_extent(
    src_blk: (u32, u32),
    dst_blk: (u32, u32),
    src_mip_w: u32,
    src_mip_h: u32,
    dst_mip_w: u32,
    dst_mip_h: u32,
    sx: u32,
    sy: u32,
    dx: u32,
    dy: u32,
    w: u32,
    h: u32,
) -> Result<(u32, u32), String> {
    if sx.checked_add(w).is_none_or(|e| e > src_mip_w)
        || sy.checked_add(h).is_none_or(|e| e > src_mip_h)
    {
        return Err("CopyImage extent out of bounds".into());
    }
    let (sbw, sbh) = src_blk;
    let (dbw, dbh) = dst_blk;
    if src_blk == dst_blk {
        if sbw > 1 || sbh > 1 {
            if sx % sbw != 0
                || sy % sbh != 0
                || (w % sbw != 0 && sx + w != src_mip_w)
                || (h % sbh != 0 && sy + h != src_mip_h)
                || dx % dbw != 0
                || dy % dbh != 0
                || (w % dbw != 0 && dx + w != dst_mip_w)
                || (h % dbh != 0 && dy + h != dst_mip_h)
            {
                return Err("CopyImage compressed offset/extent must be block-aligned".into());
            }
        }
        if dx.checked_add(w).is_none_or(|e| e > dst_mip_w)
            || dy.checked_add(h).is_none_or(|e| e > dst_mip_h)
        {
            return Err("CopyImage extent out of bounds".into());
        }
        Ok((w, h))
    } else if (sbw > 1 || sbh > 1) && dst_blk == (1, 1) {
        if sx % sbw != 0
            || sy % sbh != 0
            || (w % sbw != 0 && sx + w != src_mip_w)
            || (h % sbh != 0 && sy + h != src_mip_h)
        {
            return Err("CopyImage compressed src offset/extent must be block-aligned".into());
        }
        let dst_w = w.div_ceil(sbw);
        let dst_h = h.div_ceil(sbh);
        if dx.checked_add(dst_w).is_none_or(|e| e > dst_mip_w)
            || dy.checked_add(dst_h).is_none_or(|e| e > dst_mip_h)
        {
            return Err("CopyImage extent out of bounds".into());
        }
        Ok((dst_w, dst_h))
    } else if src_blk == (1, 1) && (dbw > 1 || dbh > 1) {
        if dx % dbw != 0 || dy % dbh != 0 {
            return Err("CopyImage compressed dst offset must be block-aligned".into());
        }
        let avail_w_blk = dst_mip_w
            .checked_sub(dx)
            .ok_or("CopyImage extent out of bounds")?
            .div_ceil(dbw);
        let avail_h_blk = dst_mip_h
            .checked_sub(dy)
            .ok_or("CopyImage extent out of bounds")?
            .div_ceil(dbh);
        if w > avail_w_blk || h > avail_h_blk {
            return Err("CopyImage extent out of bounds".into());
        }
        let dst_w = w
            .checked_mul(dbw)
            .ok_or("CopyImage extent overflow")?
            .min(dst_mip_w - dx);
        let dst_h = h
            .checked_mul(dbh)
            .ok_or("CopyImage extent overflow")?
            .min(dst_mip_h - dy);
        Ok((dst_w, dst_h))
    } else {
        Err("CopyImage incompatible image block extent".into())
    }
}

/// Validate a [`CopyImageCmd`] stub reference (re-exported for direct callers).
#[allow(dead_code)]
pub(crate) fn check_copy_image_non_empty(cmd: &CopyImageCmd) -> bool {
    !cmd.regions.is_empty()
}
