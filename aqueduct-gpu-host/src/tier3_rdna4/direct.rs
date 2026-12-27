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

#[allow(unused_imports)]
pub(crate) use crate::tier3_common::shader_meta::{
    build_fast_clear_fp16_ps_gir, build_fast_clear_gir, build_fast_clear_mrt_gir,
};
#[allow(unused_imports)]
pub(crate) use crate::tier3_common::wire_decode::{
    align_up, checked_mapped_read, checked_mapped_write, compute_mrt_remap, parse_bind_descriptors,
    parse_push_constants, rp_preclear_layer_range, validate_view_index_against_layers,
    DescriptorWrite, PendingQueryWrites, DIRECT_MAX_FRAME_BYTES, MAX_DESCRIPTOR_WRITES,
    MAX_PUSH_BYTES,
};

/// Pack descriptor table `[u64; N]` for `abi.buffers` in order.
#[cfg_attr(not(test), allow(dead_code))]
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
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_compute_user_sgprs(
    abi: &Abi,
    bindings: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
    groups: [u32; 3],
) -> Result<Vec<u32>, String> {
    build_compute_user_sgprs_with_push(abi, bindings, desc_table_va, push_va, &[], groups)
}

/// Pack user SGPR dwords (`<= 16`) for a compiled RDNA4 compute dispatch, supporting inline push constants.
pub(crate) fn build_compute_user_sgprs_with_push(
    abi: &Abi,
    bindings: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
    push_bytes: &[u8],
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
    if abi.inline_push_dwords > 0 {
        sgprs.extend(super::direct_wave_a::pack_inline_push_words(
            push_bytes,
            abi.inline_push_dwords,
        ));
    } else if abi.push {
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

/// Compute `(subresource_byte_offset, mip0_clear_bytes)` for one multiview layer's
/// pre-clear, bounded strictly by `bo_avail_bytes` (`bo.size() - va_offset`).
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) fn compute_multiview_preclear_span(
    layout: &super::direct_wave_a::ImageLayoutInfo,
    view_index: u32,
    array_layers: u32,
    bo_avail_bytes: u64,
    is_depth_stencil: bool,
) -> Result<(u64, u64), String> {
    let (sub_off, mip_pitch, _, mip_h) =
        super::direct_wave_a::image_subresource_offset(layout, 0, view_index, array_layers)?;
    let clear_bytes = if is_depth_stencil {
        // A depth layer's span is mip 0 only when the image has one mip.
        if layout.mip_offsets.len() > 1 {
            return Err("a depth layer's span covers more than mip 0".into());
        }
        layout.one_layer_bytes
    } else {
        u64::from(mip_pitch)
            .checked_mul(u64::from(mip_h))
            .ok_or("multiview clear byte span overflow")?
    };
    let end = sub_off
        .checked_add(clear_bytes)
        .ok_or("multiview clear end offset overflow")?;
    if end > bo_avail_bytes {
        return Err(format!(
            "multiview clear range {sub_off}..{end} exceeds BO available {bo_avail_bytes}"
        ));
    }
    Ok((sub_off, clear_bytes))
}

/// Compute `(per_layer_stencil_bytes, total_stencil_bytes)` for a layered `SW_64KB_2D`
/// 8-bit stencil plane bounded by `max_bytes`.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) fn compute_layered_stencil_layout(
    width: u32,
    height: u32,
    samples: u8,
    array_layers: u32,
    max_bytes: u64,
) -> Result<(u64, u64), String> {
    if array_layers == 0 {
        return Err("stencil array_layers must be >= 1".into());
    }
    let per_layer = graphics::DepthStencilFormat::sw_64kb_2d_msaa_stencil_bytes(
        width,
        height,
        samples,
    )
    .ok_or("stencil SW_64KB_2D size overflow")?;
    let total = per_layer
        .checked_mul(u64::from(array_layers))
        .ok_or("stencil total byte footprint overflow")?;
    if total > max_bytes {
        return Err(format!(
            "stencil footprint {total} exceeds max {max_bytes}"
        ));
    }
    Ok((per_layer, total))
}

/// Resolve `(byte_offset, per_layer_bytes)` for one array layer of a stencil BO.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
pub(crate) fn stencil_layer_offset(
    per_layer_bytes: u64,
    total_bytes: u64,
    view_index: u32,
    array_layers: u32,
) -> Result<(u64, u64), String> {
    if view_index >= array_layers {
        return Err(format!(
            "stencil layer {view_index} >= array_layers {array_layers}"
        ));
    }
    let off = u64::from(view_index)
        .checked_mul(per_layer_bytes)
        .ok_or("stencil layer offset overflow")?;
    let end = off
        .checked_add(per_layer_bytes)
        .ok_or("stencil layer end offset overflow")?;
    if end > total_bytes {
        return Err(format!(
            "stencil layer range {off}..{end} exceeds stencil_bytes {total_bytes}"
        ));
    }
    Ok((off, per_layer_bytes))
}

#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
fn pack_fast_clear_ps_bytes(
    color_words: &[[u32; 4]; 4],
    num_outputs: usize,
    fp16_mask: u8,
    single_ch_mask: u8,
    out: &mut [u8; MAX_PUSH_BYTES],
) {
    let mut off = 0usize;
    for (i, words) in color_words.iter().take(num_outputs).enumerate() {
        let bit = 1u8 << (i as u8);
        if (fp16_mask & bit) != 0 {
            let r = f32_to_f16(f32::from_bits(words[0]));
            let g = f32_to_f16(f32::from_bits(words[1]));
            let b = f32_to_f16(f32::from_bits(words[2]));
            let a = f32_to_f16(f32::from_bits(words[3]));
            let rg = u32::from(r) | (u32::from(g) << 16);
            let ba = u32::from(b) | (u32::from(a) << 16);
            out[off..off + 4].copy_from_slice(&rg.to_le_bytes());
            out[off + 4..off + 8].copy_from_slice(&ba.to_le_bytes());
            off += 8;
        } else if (single_ch_mask & bit) != 0 {
            out[off..off + 4].copy_from_slice(&words[0].to_le_bytes());
            off += 4;
        } else {
            for c_i in 0..4 {
                out[off + c_i * 4..off + (c_i + 1) * 4].copy_from_slice(&words[c_i].to_le_bytes());
            }
            off += 16;
        }
    }
}

fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x7f_ffff;
    if exp == 0xff {
        if frac != 0 {
            return sign | 0x7e00;
        }
        return sign | 0x7c00;
    }
    let exp16 = exp - 127 + 15;
    if exp16 >= 31 {
        return sign | 0x7c00;
    }
    if exp16 <= 0 {
        if exp16 < -10 {
            return sign;
        }
        let mant = (frac | 0x80_0000) >> (14 - exp16);
        return sign | (mant as u16);
    }
    sign | ((exp16 as u16) << 10) | ((frac >> 13) as u16)
}

fn f32_to_uf11(v: f32) -> u32 {
    if !v.is_finite() {
        return if v.is_sign_negative() { 0 } else if v.is_nan() { 0x7ff } else { 0x7c0 };
    }
    if v <= 0.0 {
        return 0;
    }
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mant = bits & 0x007f_ffff;
    if exp <= 0 {
        if exp < -5 {
            return 0;
        }
        let m = mant | 0x0080_0000;
        return (m >> (18 - exp)) & 0x3f;
    }
    if exp >= 31 {
        return 0x7bf;
    }
    ((exp as u32) << 6) | (mant >> 17)
}

fn f32_to_uf10(v: f32) -> u32 {
    if !v.is_finite() {
        return if v.is_sign_negative() { 0 } else if v.is_nan() { 0x3ff } else { 0x3e0 };
    }
    if v <= 0.0 {
        return 0;
    }
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mant = bits & 0x007f_ffff;
    if exp <= 0 {
        if exp < -4 {
            return 0;
        }
        let m = mant | 0x0080_0000;
        return (m >> (19 - exp)) & 0x1f;
    }
    if exp >= 31 {
        return 0x3df;
    }
    ((exp as u32) << 5) | (mant >> 18)
}

fn encode_color_pixel(kind: super::direct_wave_a::DirectImageKind, rgba: [f32; 4]) -> Vec<u8> {
    use super::direct_wave_a::DirectImageKind;
    use atrium_rdna4_cmd::graphics::ColorFormat;
    let clamp_u8 = |f: f32| (f.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
    let clamp_i8 = |f: f32| (f.clamp(-1.0, 1.0) * 127.0).round() as i8 as u8;
    let clamp_u8_int = |f: f32| f.round().clamp(0.0, 255.0) as u8;
    let clamp_i8_int = |f: f32| f.round().clamp(-128.0, 127.0) as i8 as u8;
    let clamp_u16 = |f: f32| (f.clamp(0.0, 1.0) * 65_535.0 + 0.5) as u16;
    let clamp_i16 = |f: f32| (f.clamp(-1.0, 1.0) * 32_767.0).round() as i16 as u16;
    let clamp_u16_int = |f: f32| f.round().clamp(0.0, 65_535.0) as u16;
    let clamp_i16_int = |f: f32| f.round().clamp(-32_768.0, 32_767.0) as i16 as u16;
    let clamp_u32_int = |f: f32| f.round().clamp(0.0, u32::MAX as f32) as u32;
    let clamp_i32_int = |f: f32| f.round().clamp(i32::MIN as f32, i32::MAX as f32) as i32;
    match kind {
        DirectImageKind::Color { cb_format, .. } => match cb_format {
            ColorFormat::Unused => Vec::new(),
            ColorFormat::R5G6B5Unorm => {
                let r5 = (rgba[0].clamp(0.0, 1.0) * 31.0 + 0.5) as u16 & 0x1f;
                let g6 = (rgba[1].clamp(0.0, 1.0) * 63.0 + 0.5) as u16 & 0x3f;
                let b5 = (rgba[2].clamp(0.0, 1.0) * 31.0 + 0.5) as u16 & 0x1f;
                ((r5 << 11) | (g6 << 5) | b5).to_le_bytes().to_vec()
            }
            ColorFormat::R8Unorm => vec![clamp_u8(rgba[0])],
            ColorFormat::R8Snorm => vec![clamp_i8(rgba[0])],
            ColorFormat::R8Uint => vec![clamp_u8_int(rgba[0])],
            ColorFormat::R8Sint => vec![clamp_i8_int(rgba[0])],
            ColorFormat::Rg8Unorm => vec![clamp_u8(rgba[0]), clamp_u8(rgba[1])],
            ColorFormat::Rg8Snorm => vec![clamp_i8(rgba[0]), clamp_i8(rgba[1])],
            ColorFormat::Rg8Uint => vec![clamp_u8_int(rgba[0]), clamp_u8_int(rgba[1])],
            ColorFormat::Rg8Sint => vec![clamp_i8_int(rgba[0]), clamp_i8_int(rgba[1])],
            ColorFormat::Rgba8Unorm | ColorFormat::Rgba8Srgb => rgba.map(clamp_u8).to_vec(),
            ColorFormat::Rgba8Snorm => rgba.map(clamp_i8).to_vec(),
            ColorFormat::Rgba8Uint => rgba.map(clamp_u8_int).to_vec(),
            ColorFormat::Rgba8Sint => rgba.map(clamp_i8_int).to_vec(),
            ColorFormat::Bgra8Unorm | ColorFormat::Bgra8Srgb => vec![
                clamp_u8(rgba[2]),
                clamp_u8(rgba[1]),
                clamp_u8(rgba[0]),
                clamp_u8(rgba[3]),
            ],
            ColorFormat::Rgb10A2Unorm => {
                let q10 = |c: f32| (c.clamp(0.0, 1.0) * 1023.0 + 0.5) as u32 & 0x3ff;
                let a2 = (rgba[3].clamp(0.0, 1.0) * 3.0 + 0.5) as u32 & 0x3;
                let packed =
                    q10(rgba[0]) | (q10(rgba[1]) << 10) | (q10(rgba[2]) << 20) | (a2 << 30);
                packed.to_le_bytes().to_vec()
            }
            ColorFormat::B10G11R11Ufloat => {
                let packed = f32_to_uf11(rgba[0])
                    | (f32_to_uf11(rgba[1]) << 11)
                    | (f32_to_uf10(rgba[2]) << 22);
                packed.to_le_bytes().to_vec()
            }
            ColorFormat::R16Unorm => clamp_u16(rgba[0]).to_le_bytes().to_vec(),
            ColorFormat::R16Snorm => clamp_i16(rgba[0]).to_le_bytes().to_vec(),
            ColorFormat::R16Uint => clamp_u16_int(rgba[0]).to_le_bytes().to_vec(),
            ColorFormat::R16Sint => clamp_i16_int(rgba[0]).to_le_bytes().to_vec(),
            ColorFormat::R16Sfloat => f32_to_f16(rgba[0]).to_le_bytes().to_vec(),
            ColorFormat::Rg16Unorm => [clamp_u16(rgba[0]), clamp_u16(rgba[1])]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            ColorFormat::Rg16Snorm => [clamp_i16(rgba[0]), clamp_i16(rgba[1])]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            ColorFormat::Rg16Uint => [clamp_u16_int(rgba[0]), clamp_u16_int(rgba[1])]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            ColorFormat::Rg16Sint => [clamp_i16_int(rgba[0]), clamp_i16_int(rgba[1])]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            ColorFormat::Rg16Sfloat => [f32_to_f16(rgba[0]), f32_to_f16(rgba[1])]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            ColorFormat::Rgba16Unorm => rgba
                .into_iter()
                .flat_map(|c| clamp_u16(c).to_le_bytes())
                .collect(),
            ColorFormat::Rgba16Snorm => rgba
                .into_iter()
                .flat_map(|c| clamp_i16(c).to_le_bytes())
                .collect(),
            ColorFormat::Rgba16Uint => rgba
                .into_iter()
                .flat_map(|c| clamp_u16_int(c).to_le_bytes())
                .collect(),
            ColorFormat::Rgba16Sint => rgba
                .into_iter()
                .flat_map(|c| clamp_i16_int(c).to_le_bytes())
                .collect(),
            ColorFormat::Rgba16F => rgba
                .iter()
                .flat_map(|&c| f32_to_f16(c).to_le_bytes())
                .collect(),
            ColorFormat::R32Uint => clamp_u32_int(rgba[0]).to_le_bytes().to_vec(),
            ColorFormat::R32Sint => clamp_i32_int(rgba[0]).to_le_bytes().to_vec(),
            ColorFormat::R32Sfloat => rgba[0].to_le_bytes().to_vec(),
            ColorFormat::Rg32Uint => [clamp_u32_int(rgba[0]), clamp_u32_int(rgba[1])]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            ColorFormat::Rg32Sint => [clamp_i32_int(rgba[0]), clamp_i32_int(rgba[1])]
                .into_iter()
                .flat_map(i32::to_le_bytes)
                .collect(),
            ColorFormat::Rg32Sfloat => [rgba[0], rgba[1]]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect(),
            ColorFormat::Rgba32Uint => rgba
                .into_iter()
                .flat_map(|c| clamp_u32_int(c).to_le_bytes())
                .collect(),
            ColorFormat::Rgba32Sint => rgba
                .into_iter()
                .flat_map(|c| clamp_i32_int(c).to_le_bytes())
                .collect(),
            ColorFormat::Rgba32F => rgba
                .iter()
                .flat_map(|&c| c.to_le_bytes())
                .collect(),
        },
        DirectImageKind::StorageOnly { desc_format, .. } => match desc_format {
            atrium_rdna4_cmd::descriptors::ImageFormat::R32Uint => {
                let v = rgba[0].round().clamp(0.0, u32::MAX as f32) as u32;
                v.to_le_bytes().to_vec()
            }
            _ => rgba[0].to_le_bytes().to_vec(),
        },
        DirectImageKind::DepthStencil {
            db_format: atrium_rdna4_cmd::graphics::DepthStencilFormat::D16Unorm,
            ..
        } => {
            let d16 = (rgba[0].clamp(0.0, 1.0) * 65_535.0 + 0.5) as u16;
            d16.to_le_bytes().to_vec()
        }
        DirectImageKind::DepthStencil {
            db_format: atrium_rdna4_cmd::graphics::DepthStencilFormat::D24UnormS8Uint,
            ..
        } => {
            let d24 = ((rgba[0].clamp(0.0, 1.0) * 16_777_215.0 + 0.5) as u32) & 0x00ff_ffff;
            d24.to_le_bytes().to_vec()
        }
        DirectImageKind::DepthStencil { .. } => rgba[0].to_le_bytes().to_vec(),
        DirectImageKind::BlockCompressed { .. } => Vec::new(),
    }
}

fn encode_clear_color_pixel(kind: super::direct_wave_a::DirectImageKind, clear_words: [u32; 4]) -> Vec<u8> {
    use super::direct_wave_a::DirectImageKind;
    use atrium_rdna4_cmd::{descriptors::ImageFormat, graphics::ColorFormat};
    let u32_words = clear_words;
    let i32_words = clear_words.map(|w| w as i32);
    match kind {
        DirectImageKind::Color { cb_format, .. } => match cb_format {
            ColorFormat::R8Uint => vec![u32_words[0] as u8],
            ColorFormat::R8Sint => vec![i32_words[0] as i8 as u8],
            ColorFormat::Rg8Uint => vec![u32_words[0] as u8, u32_words[1] as u8],
            ColorFormat::Rg8Sint => vec![i32_words[0] as i8 as u8, i32_words[1] as i8 as u8],
            ColorFormat::Rgba8Uint => u32_words.map(|v| v as u8).to_vec(),
            ColorFormat::Rgba8Sint => i32_words.map(|v| v as i8 as u8).to_vec(),
            ColorFormat::R16Uint => (u32_words[0] as u16).to_le_bytes().to_vec(),
            ColorFormat::R16Sint => (i32_words[0] as i16).to_le_bytes().to_vec(),
            ColorFormat::Rg16Uint => [u32_words[0] as u16, u32_words[1] as u16]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            ColorFormat::Rg16Sint => [i32_words[0] as i16, i32_words[1] as i16]
                .into_iter()
                .flat_map(i16::to_le_bytes)
                .collect(),
            ColorFormat::Rgba16Uint => u32_words
                .into_iter()
                .flat_map(|v| (v as u16).to_le_bytes())
                .collect(),
            ColorFormat::Rgba16Sint => i32_words
                .into_iter()
                .flat_map(|v| (v as i16).to_le_bytes())
                .collect(),
            ColorFormat::R32Uint => u32_words[0].to_le_bytes().to_vec(),
            ColorFormat::R32Sint => i32_words[0].to_le_bytes().to_vec(),
            ColorFormat::Rg32Uint => [u32_words[0], u32_words[1]]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            ColorFormat::Rg32Sint => [i32_words[0], i32_words[1]]
                .into_iter()
                .flat_map(i32::to_le_bytes)
                .collect(),
            ColorFormat::Rgba32Uint => u32_words
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            ColorFormat::Rgba32Sint => i32_words
                .into_iter()
                .flat_map(i32::to_le_bytes)
                .collect(),
            _ => encode_color_pixel(kind, clear_words.map(f32::from_bits)),
        },
        DirectImageKind::StorageOnly {
            desc_format: ImageFormat::R32Uint,
            ..
        } => u32_words[0].to_le_bytes().to_vec(),
        _ => encode_color_pixel(kind, clear_words.map(f32::from_bits)),
    }
}

/// The extent of a pass with no colour target. It holds the whole render
/// area, offset included, so clears and scissors clipped to it reach the
/// area's far edge.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
fn extent_without_color((ax, ay, aw, ah): (u32, u32, u32, u32)) -> Result<(u32, u32), String> {
    let w = ax.checked_add(aw).ok_or("BeginRenderPass renderArea overflows")?;
    let h = ay.checked_add(ah).ok_or("BeginRenderPass renderArea overflows")?;
    Ok((w, h))
}

/// Whether an attachment of `size` holds a pass of `extent`. A pass with no
/// colour target takes its extent from the client's render area
/// (`extent_without_color`); binding a depth or colour attachment smaller than
/// it is refused, so no clear, draw or DB surface reaches past the image.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
fn attachment_holds_extent(size: (u32, u32), extent: (u32, u32)) -> bool {
    size.0 >= extent.0 && size.1 >= extent.1
}

/// A gfx1036 switch that is on unless a test turns it off: `0` or `1` in
/// the environment decides; with anything else it is off only where the
/// executor's bundle holds the marker file.
#[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
fn on_unless_asked(value: Option<&str>, marker: bool) -> bool {
    match value {
        Some("0") => false,
        Some("1") => true,
        _ => !marker,
    }
}

#[cfg(target_os = "freebsd")]
mod hw {
    use super::{
        on_unless_asked,
        checked_mapped_read, checked_mapped_write, compute_layered_stencil_layout,
        compute_multiview_preclear_span, rp_preclear_layer_range, stencil_layer_offset,
        validate_view_index_against_layers,
        build_fast_clear_fp16_ps_gir, build_fast_clear_gir, build_fast_clear_mrt_gir,
        encode_clear_color_pixel, encode_color_pixel, pack_fast_clear_ps_bytes,
        PendingQueryWrites,
    };
    use super::super::direct_wave_a::{
        alloc_push_ring_offset, apply_color_write_enable_mask, apply_vs_bin_to_graphics_state,
        build_as_from_entry_with_pointers, build_detile_64kb_2d_8bpp_spv,
        build_detile_64kb_2d_spv, build_graphics_pipeline_state_dynamic_vs,
        build_graphics_pipeline_state_with_kill,
        build_blit_compute_spv, build_msaa4x_resolve_compute_spv, finite_reg, build_msaa4x_resolve_uint_compute_spv, gpu_blit_enabled, gpu_blit_push, gpu_blit_source_ok, gpu_blit_store_format, BLIT_PUSH_WORDS,
        build_ps_user_sgprs_with_push,
        build_retile_64kb_2d_8bpp_spv, build_retile_64kb_2d_spv, build_sampler_desc_from_payload,
        build_vs_user_sgprs_with_push, blend_blit_z_slices, choose_buffer_slab_tier,
        choose_rt_trace_rays_local_size, clip_clear_rect, compute_blit_z_sample,
        compute_image_footprint, convert_vertex_attributes, convert_vertex_input_and_divisors,
        copy_image_dst_extent, decode_ext_dyn_state3, decode_trace_rays_indirect2_cmd,
        decode_trace_rays_indirect_dims, effective_callable_sbt_size,
        estimate_as_build_sizes,
        charge_blit_budget, execute_blit_region_pixels_filtered, extract_static_depth_bias, gir_uses_kill_in_func,
        has_push_ring_space, image_subresource_offset, is_fast_graphics_target, map_vk_compare_op, map_vk_stencil_op,
        map_wire_index_type, pack_full_descriptor_table_with_arrays, pack_query_result_entry,
        pack_rt_handles, parse_begin_render_pass, parse_bind_color_attachments,
        pack_inline_push_words, parse_blit_regions, parse_buf_img_copy_regions, pipeline_barrier_needs_l1_acquire,
        ps_push_sgpr_offset, refit_as_from_entry_with_pointers, resolve_query_results,
        resolve_subresource_ranges, resolve_view_array_slice, retarget_bvh_header_va,
        rt_fast_traversal_enabled,
        rt_wave23_opt_enabled, rt_wave24_opt_enabled, rt_wave26_pipe_opt_enabled,
        rt_wave27_multibounce_opt_enabled, rt_wave31_bvh_spill_enabled, serialize_as_bytes,
        serialized_as_byte_size,
        should_use_query_pool_staging_slab, spirv_has_early_fragment_tests, spirv_writes_memory,
        stream_nt_opt_enabled, validate_copy_buffer,
        validate_copy_image_regions,
        validate_dispatch_base, validate_dispatch_groups, validate_draw_vertex_bounds,
        validate_indirect_draw_params, validate_resolve_image_cmd, validate_sbt_region,
        vk_format_to_image_kind, vs_push_sgpr_offset, wave28_large_slab_opt_enabled, direct_map_enabled,
        wave29_opt_enabled, wave30_mdi_opt_enabled,
        AccelDescSource, BlasLookupInfo, BoundDescriptors, BufferSlabTier, DirectImageKind,
        mask_unused_depth_stencil, DynamicGraphicsOverrides, ImageDescSource, ImageLayoutInfo,
        PreparedRtPipeline,
        SlabFreeList, LARGE_STAGING_SLAB_BYTES, LARGE_VRAM_SLAB_BYTES, MAX_IMAGE_BYTES,
        MAX_RT_VARIANTS, RT_HANDLE_SIZE, STAGING_SLAB_BYTES, VRAM_SLAB_BYTES,
    };
    use super::super::isa_cache;
    use super::super::BACKEND_ID;
    use super::{
        align_up, build_compute_user_sgprs, build_compute_user_sgprs_with_push,
        parse_bind_descriptors, parse_push_constants,
        plan_direct_graphics, validate_graphics_state, words_exact, DirectGraphicsPlan,
        GraphicsVertexMode, DIRECT_MAX_FRAME_BYTES, MAX_PUSH_BYTES,
    };
    use crate::backend::Backend;
    use crate::resources::ImageViewRecord;
    use aqueduct_gpu::{
        backends::BackendId,
        frame::{
            BeginQueryCmd, BindDepthAttachmentCmd, BindDescriptorArrayCmd, BindIndexBufCmd,
            BuildAccelerationStructuresCmd, ClearAttachmentsCmd, ClearColorImageCmd,
            ClearDepthStencilImageCmd, CopyAccelerationStructureCmd,
            CopyAccelerationStructureToMemoryCmd, CopyBufferCmd, CopyImageCmd,
            CopyQueryPoolResultsCmd, DispatchBaseCmd, DispatchCmd, DrawCmd, DrawIndexedCmd,
            DrawIndexedIndirectCmd, DrawIndexedIndirectCountCmd, DrawIndirectCountCmd,
            DrawMultiCmd, DrawMultiIndexedCmd, EndQueryCmd,
            FrameDecoder, ResetEventCmd, ResetQueryPoolCmd, ResolveImageCmd, SetBlendConstantsCmd,
            SetEventCmd, SetVertexInputCmd, SetViewIndexCmd, SetViewportCmd, TraceRaysCmd,
            TraceRaysIndirect2Cmd, TraceRaysIndirectCmd, UpdateBufferCmd,
            WaitEventsCmd, WriteAccelerationStructuresPropertiesCmd, WriteTimestampCmd,
            MAX_UPDATE_BUFFER_BYTES, MAX_WAIT_EVENTS,
        },
        ids::ResourceId,
        opcodes::FrameOp,
        payloads::{
            AccelerationStructureKind, AsBuildSizesPayload, AsBuildSizesResponse,
            AsCreatePayload, HandshakeResponse, ImageCreatePayload, ImageViewCreatePayload,
            QueryPoolResultsResponse, QueryType, RtPipelineCreatePayload, SamplerCreatePayload,
            WireImageViewType, MAX_QUERY_POOL_COUNT,
        },
        pipeline::{VertexAttributeDesc, VertexBindingDesc, VertexInputState},
        Tier2ComputeStateBlob, Tier2PipelineStateBlob,
    };
    use atrium_gir::build::build as gir_build;
    use atrium_gir::passes::optimize as gir_optimize;
    use atrium_gpu::amd::{
        enter_capsicum, Bo, Gpu, MappedBo, Syncobj, Vm, BO_CPU_ACCESS, BO_DCC, BO_VRAM,
        ENGINE_COMPUTE, ENGINE_GFX,
    };
    use atrium_rdna4_cmd::{
        descriptors::{
            ImageFormat as CmdImageFormat, ImageUsage, ImageViewType, MAX_ARRAY_LAYERS,
            SW_MODE_64KB_2D, SW_MODE_LINEAR,
        },
        dispatch_indirect as raw_dispatch_indirect, emit_dispatch_at as raw_emit_dispatch_at,
        emit_dispatch_direct_only,
        graphics::{
            draw, BlendAttachmentState, ColorAttachment, ColorFormat, CompareOp, CullMode,
            DepthBiasState,
            DepthStencilAttachment, DepthStencilFormat, DepthStencilState, Draw, FrontFace,
            GraphicsPipelineState, IndexType, PrimitiveTopology, RasterizerState,
            RenderPassBuilder, RenderPassDesc, Scissor, Viewport, COLOR_PITCH, DB_ALIGN_BYTES,
            OCCLUSION_SLOT_BYTES, RING_ALIGN, RING_BYTES,
        },
        Blob, Dispatch, IndirectDispatch, Scratch, MAX_SCRATCH_WAVES_PER_SE,
    };
    use atrium_rdna4_compiler::{
        compile_with as raw_compile_with, compile_with_fp16 as raw_compile_with_fp16,
        vertex_fetch, Abi, Binary, Options as CompilerOptions, RtSbtConfig,
    };
    use crate::tier3_rdna4::target;

    // The compiler and dispatch entry points, for this worker's GPU
    // (`target`): GFX12 as before, or GFX10.3 on the RDNA2 iGPU.

    fn targeted(o: &CompilerOptions) -> CompilerOptions {
        CompilerOptions { target: target::get(), ..o.clone() }
    }

    fn compile_rdna4(f: &atrium_gir::Function) -> Result<Binary, atrium_rdna4_compiler::Error> {
        raw_compile_with(f, &targeted(&CompilerOptions::default()))
    }

    fn compile_rdna4_with(
        f: &atrium_gir::Function,
        o: &CompilerOptions,
    ) -> Result<Binary, atrium_rdna4_compiler::Error> {
        raw_compile_with(f, &targeted(o))
    }

    fn compile_rdna4_with_fp16(
        f: &atrium_gir::Function,
        o: &CompilerOptions,
        mask: u8,
    ) -> Result<Binary, atrium_rdna4_compiler::Error> {
        raw_compile_with_fp16(f, &targeted(o), mask)
    }

    fn emit_dispatch_at(b: &mut Blob, d: &Dispatch, start: [u32; 3]) -> Result<(), String> {
        if target::is_gfx10() {
            return atrium_rdna4_cmd::gfx10::emit_dispatch_at(b, d, start)
                .map_err(|e| format!("gfx1036 dispatch refused: {}", e.0));
        }
        raw_emit_dispatch_at(b, d, start);
        Ok(())
    }

    fn dispatch_indirect(b: &mut Blob, d: &IndirectDispatch) -> Result<(), String> {
        target::require_gfx12("an indirect dispatch")?;
        raw_dispatch_indirect(b, d).map_err(|e| e.to_string())
    }
    use atrium_rdna4_rt::ACCEL_HEADER_BYTES;
    use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::mem::ManuallyDrop;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

    fn wgp_mode_enabled() -> bool {
        // GFX10.3 runs wave32 in CU mode (atrium_rdna4_cmd::gfx10).
        if target::is_gfx10() {
            return false;
        }
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_WGP_MODE")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn wave64_enabled() -> bool {
        // GFX10.3 runs wave32 in CU mode (atrium_rdna4_cmd::gfx10).
        if target::is_gfx10() {
            return false;
        }
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_WAVE64")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn gfx_fast_clear_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_GFX_FAST_CLEAR")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn dcc_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_DCC")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    /// Eligible gfx1036 depth images get a TC-compatible HTILE
    /// (`DirectTarget::htile`). `ATRIUM_RDNA2_HTILE=0` turns it off, for
    /// bisecting; a jailed executor gets no environment, so there it is on.
    fn rdna2_htile_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| !std::env::var("ATRIUM_RDNA2_HTILE").is_ok_and(|v| v == "0"))
    }

    /// HTILE allocations one executor (one client) reports on stderr; past
    /// this, one line says the rest go unreported.
    const HTILE_LOG_MAX: u32 = 16;

    fn depth_dcc_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_DEPTH_DCC")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn gfx_defer_flush_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_GFX_DEFER_FLUSH")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn ps_sched_tune_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_PS_SCHED_TUNE")
                .map(|v| v == "1")
                .unwrap_or(false)
        })
    }

    fn ps_wave64_enabled() -> bool {
        // gfx1036: wave64 pixel shaders where the compiler finds them safe
        // only with `ATRIUM_RDNA2_PS_WAVE64=1`: W3 gained 0.6% and Ludus's
        // passes measured 3-4% slower (overlapping ranges), so wave32 stays
        // the default though radv's is wave64.
        if target::is_gfx10() {
            static GFX10: OnceLock<bool> = OnceLock::new();
            return *GFX10.get_or_init(|| std::env::var("ATRIUM_RDNA2_PS_WAVE64").is_ok_and(|v| v == "1"));
        }
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_PS_WAVE64")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn gfx_rast_tune_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_GFX_RAST_TUNE")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn gfx_hoist_preamble_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_GFX_HOIST_PREAMBLE")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn gfx_binning_for_pass(active_colors: usize, inlined_compute: bool) -> bool {
        static OVERRIDE: OnceLock<Option<bool>> = OnceLock::new();
        if let Some(forced) = *OVERRIDE.get_or_init(|| match std::env::var("ATRIUM_RDNA4_GFX_BINNING") {
            Ok(v) if v == "1" => Some(true),
            Ok(v) if v == "0" => Some(false),
            _ => None,
        }) {
            return forced;
        }
        active_colors >= 2 || inlined_compute
    }

    fn gfx_bin_size_extend_override() -> Option<(u8, u8)> {
        static OVERRIDE: OnceLock<Option<(u8, u8)>> = OnceLock::new();
        *OVERRIDE.get_or_init(|| {
            let v = std::env::var("ATRIUM_RDNA4_BIN_EXTEND").ok()?;
            let b = v.as_bytes();
            if b.len() == 2 && (b'0'..=b'3').contains(&b[0]) && (b'0'..=b'3').contains(&b[1]) {
                Some((b[0] - b'0', b[1] - b'0'))
            } else {
                None
            }
        })
    }

    fn gfx_db_override() -> Option<u32> {
        static OVERRIDE: OnceLock<Option<u32>> = OnceLock::new();
        *OVERRIDE.get_or_init(|| match std::env::var("ATRIUM_RDNA4_DB_OVERRIDE").ok()?.as_str() {
            "0" => Some(0),
            "1" | "0x1000" => Some(1 << 12),
            _ => None,
        })
    }

    fn gfx_binner_states_override() -> Option<(u8, u8)> {
        static OVERRIDE: OnceLock<Option<(u8, u8)>> = OnceLock::new();
        *OVERRIDE.get_or_init(|| {
            let v = std::env::var("ATRIUM_RDNA4_BIN_STATES").ok()?;
            let (ctx_s, pers_s) = v.split_once(',')?;
            let ctx: u8 = ctx_s.trim().parse().ok()?;
            let pers: u8 = pers_s.trim().parse().ok()?;
            if ctx <= 7 && pers <= 31 {
                Some((ctx, pers))
            } else {
                None
            }
        })
    }

    fn parse_u32_env(var: &str) -> Option<u32> {
        let v = std::env::var(var).ok()?;
        let s = v.trim();
        if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            s.parse::<u32>().ok()
        }
    }

    fn gfx_binner_cntl2_override() -> Option<u32> {
        static OVERRIDE: OnceLock<Option<u32>> = OnceLock::new();
        *OVERRIDE.get_or_init(|| parse_u32_env("ATRIUM_RDNA4_BIN_CNTL2"))
    }

    fn gfx_fpovs_override() -> Option<u8> {
        static OVERRIDE: OnceLock<Option<u8>> = OnceLock::new();
        *OVERRIDE.get_or_init(|| {
            let v: u8 = std::env::var("ATRIUM_RDNA4_FPOVS").ok()?.trim().parse().ok()?;
            Some(v.min(63))
        })
    }

    fn gfx_ps_shader_ctrl_override() -> Option<u32> {
        static OVERRIDE: OnceLock<Option<u32>> = OnceLock::new();
        *OVERRIDE.get_or_init(|| parse_u32_env("ATRIUM_RDNA4_PS_SHADER_CTRL"))
    }

    fn gfx_early_z_force_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_EARLY_Z_FORCE")
                .map(|v| v == "1")
                .unwrap_or(false)
        })
    }

    /// Bring-up: with `RDNA4_DIRECT_DUMP=1`, print each submitted IB and
    /// each shader upload to stderr as `DUMP <kind> <tag> <hex dwords>`
    /// for offline decoding (the worker runs in capability mode, so it
    /// cannot open files of its own).
    fn debug_dump(kind: &str, tag: u64, dwords: &[u32]) {
        static ON: OnceLock<bool> = OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("RDNA4_DIRECT_DUMP").is_some()) {
            return;
        }
        let mut line = format!("DUMP {kind} {tag:x}");
        for w in dwords {
            line.push_str(&format!(" {w:08x}"));
        }
        eprintln!("{line}");
    }

    /// gfx1036 primitive batch binning as radv runs it (128x64 bins).
    /// `ATRIUM_RDNA2_BINNING=0` turns it off, for timing.
    fn rdna2_binning_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| !std::env::var("ATRIUM_RDNA2_BINNING").is_ok_and(|v| v == "0"))
    }

    /// gfx1036 gives a depth-only draw whose pixel shader discards export
    /// memory (`set_gfx10_kill_export`), on by default. Off is a test's
    /// negative control only: `ATRIUM_RDNA2_KILL_EXPORT=0`, or, for a jailed
    /// executor, which gets no environment, the file `no-kill-export` at its
    /// bundle's root (beside `bin/`). Said once on stderr, so a run shows
    /// which arm it measured.
    fn rdna2_kill_export_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            let marker = std::env::current_exe().ok()
                .and_then(|exe| Some(exe.parent()?.parent()?.join("no-kill-export")))
                .is_some_and(|mark| mark.is_file());
            let on = on_unless_asked(std::env::var("ATRIUM_RDNA2_KILL_EXPORT").ok().as_deref(), marker);
            eprintln!("rdna2 kill export: {}", if on { "on" } else { "OFF (test only)" });
            on
        })
    }

    /// gfx1036 depth-test diagnostics, off by default:
    /// `ATRIUM_RDNA2_DB_OVERRIDE=<u32>` is every pass's `DB_RENDER_OVERRIDE`
    /// (0x2a forces HiZ and HiS off), `ATRIUM_RDNA2_LATE_Z=1` makes every
    /// draw `LATE_Z`. A jailed executor gets no environment, so there both
    /// are off.
    fn rdna2_db_tests() -> (u32, bool) {
        static TESTS: OnceLock<(u32, bool)> = OnceLock::new();
        *TESTS.get_or_init(|| {
            let over = parse_u32_env("ATRIUM_RDNA2_DB_OVERRIDE").unwrap_or(0);
            let late = std::env::var("ATRIUM_RDNA2_LATE_Z").is_ok_and(|v| v == "1");
            if over != 0 || late {
                log::warn!("depth tests: DB_RENDER_OVERRIDE {over:#x}, late Z {late} (a diagnostic)");
            }
            (over, late)
        })
    }

    /// gfx1036 geometry-engine settings. Vertex reuse is off: with it,
    /// indexed draws of shared-corner meshes lose instances (the RDNA2
    /// spec, "Vertex reuse"). Diagnostics, all off by default:
    /// `ATRIUM_RDNA2_GE_EOI=1` (`GE_CNTL.BREAK_WAVE_AT_EOI`),
    /// `ATRIUM_RDNA2_REUSE_ON=1` (vertex reuse back on, to reproduce the
    /// fault), `ATRIUM_RDNA2_VS_W32=1` (`VS_W32_EN`, as radv).
    fn rdna2_ge_tests() -> (bool, bool, bool) {
        static TESTS: OnceLock<(bool, bool, bool)> = OnceLock::new();
        *TESTS.get_or_init(|| {
            let on = |k: &str| std::env::var(k).is_ok_and(|v| v == "1");
            let t = (on("ATRIUM_RDNA2_GE_EOI"), !on("ATRIUM_RDNA2_REUSE_ON"), on("ATRIUM_RDNA2_VS_W32"));
            if t.0 || !t.1 || t.2 {
                log::warn!("geometry engine: break wave at EOI {}, reuse off {}, VS_W32_EN {} (a diagnostic)", t.0, t.1, t.2);
            }
            t
        })
    }

    fn configure_rp_builder(b: &mut RenderPassBuilder, binning: bool, flush_wait_va: Option<u64>) -> Result<(), String> {
        b.set_gfx10(target::is_gfx10());
        b.set_gfx10_flush_wait_va(flush_wait_va).map_err(|e| e.to_string())?;
        b.set_gfx10_binning(target::is_gfx10() && rdna2_binning_enabled());
        if target::is_gfx10() {
            let (over, late) = rdna2_db_tests();
            b.set_gfx10_db_tests(over, late);
            b.set_gfx10_kill_export(rdna2_kill_export_enabled());
            let (eoi, reuse_off, vs_w32) = rdna2_ge_tests();
            b.set_gfx10_ge_tests(eoi, reuse_off, vs_w32);
        }
        b.set_rast_tune(gfx_rast_tune_enabled())
            .set_binning_enabled(binning)
            .set_draw_state_dedup(wave29_opt_enabled())
            .set_multi_draw_indirect(wave30_mdi_opt_enabled());
        if let Some((bx, by)) = gfx_bin_size_extend_override() {
            b.set_bin_size_extend(bx, by);
        }
        if let Some((ctx, pers)) = gfx_binner_states_override() {
            b.set_binner_states(ctx, pers);
        }
        if let Some(cntl2) = gfx_binner_cntl2_override() {
            b.set_binner_cntl_2(cntl2);
        }
        if let Some(fpovs) = gfx_fpovs_override() {
            b.set_fpovs_per_batch(fpovs);
        }
        if let Some(ctrl) = gfx_ps_shader_ctrl_override() {
            b.set_ps_shader_control(ctrl);
        }
        if gfx_early_z_force_enabled() {
            b.set_early_z_force(true);
        }
        if let Some(ov) = gfx_db_override() {
            b.set_depth_render_override(ov);
        }
        Ok(())
    }

    fn ring_shared_flush_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var("ATRIUM_RDNA4_RING_SHARED_FLUSH").map_or(true, |v| v != "0"))
    }

    /// `ATRIUM_RDNA4_RING_WRAP_LOG=1`: one line per ring wrap inside a render
    /// pass, naming the ring, the slot (or byte cursor) it wraps from, and
    /// whether compute work is still open beside the pass. The ring check reads
    /// it to show a wrap really happens while compute holds slots.
    fn ring_wrap_log(ring: &str, at: usize, compute_open: bool) {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        if *ENABLED.get_or_init(|| std::env::var("ATRIUM_RDNA4_RING_WRAP_LOG").is_ok_and(|v| v == "1")) {
            eprintln!("ring-wrap: {ring} at {at}, compute open {compute_open}");
        }
    }

    fn unified_comp_gfx_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_UNIFIED_COMP_GFX")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn comp_fastclear_overlap_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_COMP_FASTCLEAR_OVERLAP")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn inline_push_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_INLINE_PUSH")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    /// FP16 colour exports (EXP COMPR) and RB+ on gfx1036; on unless
    /// `ATRIUM_RDNA2_FP16_EXPORT=0` (for timing the 32-bit exports).
    fn gfx10_fp16_export_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var("ATRIUM_RDNA2_FP16_EXPORT").map(|v| v != "0").unwrap_or(true))
    }

    fn ps_fma_mix_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_PS_FMA_MIX")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn gfx_fast_draw_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_GFX_FAST_DRAW")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn gfx_fast_depth_clear_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_GFX_FAST_DEPTH_CLEAR")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn vram_dma_xfer_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_VRAM_DMA_XFER")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    fn fast_as_build_enabled() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            std::env::var("ATRIUM_RDNA4_FAST_AS_BUILD")
                .map(|v| v != "0")
                .unwrap_or(true)
        })
    }

    /// `ATRIUM_VK_PULL_PROF=1`: one `host-read-prof` line per buffer read, the
    /// time from the request to the bytes being ready to send. With the ICD's
    /// `pull-prof` it splits a read's round trip into this and the socket.
    struct HostReadProf(Option<(std::time::Instant, u64)>);

    impl HostReadProf {
        fn start(bytes: u64) -> Self {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            let on = *ON.get_or_init(|| std::env::var("ATRIUM_VK_PULL_PROF").is_ok_and(|v| v == "1"));
            HostReadProf(on.then(|| (std::time::Instant::now(), bytes)))
        }
    }

    impl Drop for HostReadProf {
        fn drop(&mut self) {
            if let Some((t, bytes)) = self.0 {
                eprintln!("host-read-prof: {bytes} B in {} us", t.elapsed().as_micros());
            }
        }
    }

    const FAST_CLEAR_PUSH_SLOTS: usize = 256;
    const FAST_CLEAR_PUSH_SLOT_BYTES: usize = 96;
    const FAST_CLEAR_PUSH_BYTES: u64 = (FAST_CLEAR_PUSH_SLOTS * FAST_CLEAR_PUSH_SLOT_BYTES) as u64;

    const MAX_BUFFERS: usize = 16384;
    const MAX_PIPELINES: usize = 1024;
    const MAX_TARGETS: usize = 512;
    const MAX_SAMPLERS: usize = 1024;
    const MAX_ACCEL_STRUCTS: usize = 8192;
    const MAX_QUERY_POOLS: usize = 1024;
    const MAX_BUFFER_BYTES: u64 = 2u64 << 30; // 2 GiB per BO
    const PAGE_SIZE: u64 = 4096;
    const PUSH_RING_SLOTS: usize = 1024;
    const PUSH_RING_BYTES: u64 = (PUSH_RING_SLOTS * MAX_PUSH_BYTES) as u64;
    const DESC_SLOT_BYTES: usize = 16384;
    const DESC_RING_SLOTS: usize = 256;
    const DESC_RING_BYTES: u64 = (DESC_RING_SLOTS * DESC_SLOT_BYTES) as u64;
    const DESC_SLAB_RING_BYTES: u64 = 2 * 1024 * 1024;
    const DESC_SLAB_RESERVE: usize = 512 * 1024;
    const VB_TABLE_SLOT_BYTES: usize = 256;
    const VB_TABLE_RING_SLOTS: usize = 256;
    const VB_TABLE_RING_BYTES: u64 = (VB_TABLE_RING_SLOTS * VB_TABLE_SLOT_BYTES) as u64;
    const UPDATE_UPLOAD_RING_BYTES: u64 = 1024 * 1024;
    const XFER_BO_BYTES: u64 = 256 * 1024;
    const BUFFER_SHADOW_MAX_BYTES: u64 = 256 * 1024;
    const DEFAULT_CMD_BO_BYTES: u64 = 128 * 1024;
    const SUBMIT_DEADLINE_NS: u32 = 0;
    const WAIT_TIMEOUT_MS: u32 = 5_000;

    struct BufferSlab {
        // Drop mapped view BEFORE destroying the underlying BO.
        mapped: Option<MappedBo>,
        bo: Bo<'static>,
        base_va: u64,
        free: SlabFreeList,
    }

    enum BufferBacking {
        Dedicated {
            // Drop mapped view BEFORE destroying the underlying BO.
            mapped: Option<MappedBo>,
            bo: Bo<'static>,
        },
        VramSlab {
            offset: u64,
            size: u64,
        },
        LargeVramSlab {
            offset: u64,
            size: u64,
        },
        StagingSlab {
            offset: u64,
            size: u64,
        },
        LargeStagingSlab {
            offset: u64,
            size: u64,
        },
        Shared {
            key: u64,
            rel_offset: u64,
        },
    }

    struct SharedBufferBacking {
        backing: BufferBacking,
        base_va: u64,
        refcount: usize,
    }

    struct BufferShadow {
        bytes: Vec<u8>,
        valid_end: usize,
    }

    struct DirectBuffer {
        backing: BufferBacking,
        base_va: u64,
        logical_size: u64,
        is_vram: bool,
        gpu_touched: bool,
        shadow: Option<BufferShadow>,
        /// True when CPU-mirrored `shadow` contains bytes from `CopyBuffer`
        /// that have not yet been DMA-copied to VRAM.
        shadow_dirty_for_gpu: bool,
    }

    struct TargetBoStorage {
        mapped: Option<MappedBo>,
        bo: Bo<'static>,
        gpu_va: u64,
        size: u64,
        va_offset: u64,
        dcc: bool,
    }

    /// A depth image's HTILE (gfx1036). Only images whose every reader and
    /// writer knows HTILE get one: usage within depth attachment, sampled,
    /// transient and input attachment; one sample, mip and layer; no stencil.
    /// It lives in its own BO, so an alias of the image's memory can only
    /// leave it stale, which Vulkan already makes undefined.
    struct TargetHtile {
        bo: Bo<'static>,
        mapped: MappedBo,
        va: u64,
        bytes: u64,
        /// The depth a fast-cleared tile holds (0.0 or 1.0), for
        /// `DB_DEPTH_CLEAR`.
        clear_depth: f32,
    }

    struct DirectTarget {
        storage: Arc<Mutex<TargetBoStorage>>,
        va_offset: u64,
        gpu_va: u64,
        width: u32,
        height: u32,
        depth: u32,
        samples: u8,
        mip_levels: u32,
        array_layers: u32,
        kind: DirectImageKind,
        pitch_bytes: u32,
        tiled_64kb: bool,
        /// The swizzle the image was allocated with; every descriptor,
        /// colour target and copy of it uses this value.
        sw_mode: u32,
        dcc: bool,
        logical_bytes: u64,
        layout: ImageLayoutInfo,
        stencil_mapped: Option<MappedBo>,
        stencil_bo: Option<Bo<'static>>,
        stencil_va_offset: u64,
        stencil_bytes: u64,
        stencil_one_layer_bytes: u64,
        share_fd: Option<OwnedFd>,
        present_count: u64,
        htile: Option<TargetHtile>,
    }

    impl DirectTarget {
        /// The extent of `mip` (each side shifted down, at least 1).
        fn mip_extent(&self, mip: u32) -> Result<(u32, u32), String> {
            usize::try_from(mip)
                .ok()
                .and_then(|m| self.layout.mip_extents.get(m).copied())
                .ok_or_else(|| format!("mip {mip} is past the image's {} mips", self.layout.mip_extents.len()))
        }

        fn htile_va(&self) -> Option<u64> {
            self.htile.as_ref().map(|h| h.va)
        }

        /// A layered gfx1036 tiled colour image (`SW_64KB_R_X`), whose views
        /// name their layers. Depth (`SW_64KB_Z_X`) and GFX12 images keep a
        /// layer as its own surface.
        fn layers_named(&self) -> bool {
            self.sw_mode == atrium_rdna4_cmd::descriptors::SW_MODE_GFX10_64KB_R_X && self.array_layers > 1
        }

        /// How a descriptor or colour target reaches `layer` of this image:
        /// `(va, base_array_layer, array_layers, bytes)`. A layered tiled
        /// image is addressed from its base with the layer named, since the
        /// swizzle XORs the slice index into the address; any other image's
        /// layer is its own surface at `layer * one_layer_bytes`.
        fn layer_view(&self, layer: u32) -> Result<(u64, u32, u32, u64), String> {
            if layer >= self.array_layers.max(1) {
                return Err(format!("layer {layer} is past the image's {} layers", self.array_layers));
            }
            if self.layers_named() {
                return Ok((self.gpu_va(), layer, self.array_layers, self.layout.total_bytes));
            }
            let off = u64::from(layer)
                .checked_mul(self.layout.one_layer_bytes)
                .ok_or("image layer offset overflow")?;
            let va = self.gpu_va().checked_add(off).ok_or("image layer VA overflow")?;
            Ok((va, 0, 1, self.layout.one_layer_bytes))
        }

        fn gpu_va(&self) -> u64 {
            self.gpu_va
        }

        fn stencil_gpu_va(&self) -> Option<u64> {
            self.stencil_bo
                .as_ref()
                .map(|b| b.gpu_va() + self.stencil_va_offset)
        }
    }

    const EXEC_SLAB_BYTES: u64 = 1024 * 1024;
    const EXEC_PREFETCH_GUARD_BYTES: u64 = PAGE_SIZE;
    const EXEC_ALIGN_BYTES: u64 = 256;

    struct ExecSlab {
        mapped: MappedBo,
        _bo: Bo<'static>,
        base_va: u64,
        size: u64,
        cursor: u64,
    }

    struct DirectComputePipeline {
        _code_bo: Option<Bo<'static>>,
        code_va: u64,
        abi: Abi,
        vgprs: u32,
        local_size: [u32; 3],
        lds_bytes: u32,
        scratch_dwords: u32,
        uses_barrier: bool,
        wave64_safe: bool,
    }

    struct CompiledFsVariant {
        _code_bo: Option<Bo<'static>>,
        ps_va: u64,
        ps_vgprs: u32,
        ps_lds_bytes: u32,
        ps_scratch: bool,
        ps_scratch_dwords: u32,
        ps_wave64_safe: bool,
    }

    struct CompiledVsVariant {
        _code_bo: Option<Bo<'static>>,
        vs_va: u64,
        vs_abi: Abi,
        vs_vgprs: u32,
        vs_lds_bytes: u32,
        vs_scratch: bool,
        vs_scratch_dwords: u32,
        vs_export_count: u8,
        varyings: Vec<atrium_rdna4_cmd::graphics::VaryingDesc>,
        vs_base_vertex_sgpr_offset: Option<u8>,
        vs_draw_index_sgpr_offset: Option<u8>,
        vs_view_index_sgpr_offset: Option<u8>,
    }

    impl CompiledVsVariant {
        fn apply_to_state(&self, state: &mut GraphicsPipelineState) {
            state.vs_va = self.vs_va;
            state.vs_vgprs = self.vs_vgprs;
            state.vs_lds_bytes = self.vs_lds_bytes;
            state.vs_scratch = self.vs_scratch;
            state.vs_export_count = self.vs_export_count;
            state.varyings = self.varyings.clone();
            state.vs_base_vertex_sgpr_offset = self.vs_base_vertex_sgpr_offset;
            state.vs_draw_index_sgpr_offset = self.vs_draw_index_sgpr_offset;
            state.vs_view_index_sgpr_offset = self.vs_view_index_sgpr_offset;
        }
    }

    struct FastClearPipeline {
        _vs_bo: Option<Bo<'static>>,
        _ps_bo: Option<Bo<'static>>,
        _ps_fp16_bo: Option<Bo<'static>>,
        vs_abi: Abi,
        ps_abi: Abi,
        ps_fp16_abi: Abi,
        ps_wave64_safe: bool,
        ps_fp16_va: u64,
        ps_fp16_vgprs: u32,
        ps_fp16_lds_bytes: u32,
        ps_fp16_scratch: bool,
        ps_fp16_wave64_safe: bool,
        base_state: GraphicsPipelineState,
    }

    struct DirectGraphicsPipeline {
        _vs_bo: Option<Bo<'static>>,
        vs_abi: Abi,
        ps_abi: Abi,
        vs_scratch_dwords: u32,
        vs_spirv: Vec<u8>,
        vs_spec_overrides: Vec<(u32, u32)>,
        vs_func: Option<atrium_gir::Function>,
        ps_primitive_id: bool,
        fs_ps_inputs: Vec<(u32, atrium_gir::Interp)>,
        fs_spirv: Vec<u8>,
        fs_spec_overrides: Vec<(u32, u32)>,
        fs_func: Option<atrium_gir::Function>,
        fs_f32_output_mask: u8,
        fs_output_comps: [u8; 8],
        fs_variants: HashMap<(u8, bool, bool, [u8; 4]), CompiledFsVariant>,
        vs_variants: HashMap<Vec<vertex_fetch::VertexAttribute>, CompiledVsVariant>,
        base_state: GraphicsPipelineState,
        static_depth_bias: Option<DepthBiasState>,
        legacy_mode: Option<GraphicsVertexMode>,
        vertex_attrs: Vec<vertex_fetch::VertexAttribute>,
        depth_attachment_unused: bool,
        stencil_attachment_unused: bool,
        color_write_enable_mask: u32,
        dynamic_vertex_input: bool,
        robust_buffer_access: bool,
    }

    struct DirectAs {
        kind: AccelerationStructureKind,
        buffer_id: ResourceId,
        offset: u64,
        size: u64,
        va: u64,
        last_built: Option<(u32, [f32; 3], [f32; 3])>,
        last_size_bytes: Option<u64>,
        last_built_is_tlas: bool,
        last_tlas_blas_vas: Vec<u64>,
    }

    type RtVariantKey = (u32, Option<u32>, u32, u32, u32, u32, u32, u32, [u32; 3]);

    struct CompiledRtVariant {
        _code_bo: Option<Bo<'static>>,
        code_va: u64,
        abi: Abi,
        vgprs: u32,
        local_size: [u32; 3],
        lds_bytes: u32,
        scratch_dwords: u32,
        uses_barrier: bool,
    }

    struct DirectRtPipeline {
        prepared: PreparedRtPipeline,
        variants: HashMap<RtVariantKey, CompiledRtVariant>,
    }

    enum QueryPoolBacking {
        Dedicated {
            mapped: Option<MappedBo>,
            bo: Bo<'static>,
        },
        StagingSlab {
            offset: u64,
            alloc_size: u64,
        },
    }

    struct DirectQueryPool {
        query_type: QueryType,
        query_count: u32,
        backing: QueryPoolBacking,
        gpu_va: u64,
        byte_len: usize,
        written: Vec<bool>,
    }

    struct DirectState {
        buffers: HashMap<ResourceId, DirectBuffer>,
        shared_buffer_backings: HashMap<u64, SharedBufferBacking>,
        next_shared_backing_key: u64,
        /// HTILE allocations reported so far (`HTILE_LOG_MAX`).
        htile_logged: u32,
        region_buffers: HashMap<ResourceId, Vec<(ResourceId, u64, u64)>>,
        /// Direct-map memory (`ATRIUM_VK_DIRECT_MAP=1`): a host-visible
        /// region's own exportable BO, as a shared backing (its key) that the
        /// region holds one reference on, and the region's size. Every buffer
        /// bound to the region aliases it; none is placed in a slab or gets a
        /// shadow, since the app's CPU writes would bypass both.
        direct_regions: HashMap<ResourceId, (u64, u64)>,
        targets: HashMap<ResourceId, DirectTarget>,
        shared_target_bos: HashMap<(ResourceId, u64), Weak<Mutex<TargetBoStorage>>>,
        image_views: HashMap<ResourceId, ImageViewRecord>,
        samplers: HashMap<ResourceId, [u32; 4]>,
        compute_pipelines: HashMap<ResourceId, DirectComputePipeline>,
        graphics_pipelines: HashMap<ResourceId, DirectGraphicsPipeline>,
        accel_structs: HashMap<ResourceId, DirectAs>,
        rt_pipelines: HashMap<ResourceId, DirectRtPipeline>,
        query_pools: HashMap<ResourceId, DirectQueryPool>,
        resolve_kernel: Option<DirectComputePipeline>,
        resolve_uint_kernel: Option<DirectComputePipeline>,
        /// Bumped each time a descriptor-table slot 0 is written, that is,
        /// each time the ring starts over: a table VA cached in an older
        /// epoch may hold someone else's table now.
        desc_ring_epoch: u64,
        blit_kernel: Option<DirectComputePipeline>,
        detile_kernel: Option<DirectComputePipeline>,
        retile_kernel: Option<DirectComputePipeline>,
        detile_8bpp_kernel: Option<DirectComputePipeline>,
        retile_8bpp_kernel: Option<DirectComputePipeline>,
        fast_clear_pipeline: Option<FastClearPipeline>,
        fast_clear_mrt_pipelines: HashMap<(usize, u8, u8), FastClearPipeline>,
        fast_clear_push_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        /// GFX10.3: the dword the CP writes and polls to wait for the CB and
        /// DB flush of a barrier in a pass (`set_gfx10_flush_wait_va`).
        /// Freed only when the state drops, after `submit_ib` has waited for
        /// every IB; one that timed out has lost the device, and the kernel
        /// resets its queue. Graphics IBs only: compute never emits the wait.
        flush_wait_bo: Option<Bo<'static>>,
        /// A graphics IB was submitted and its fence not yet seen: no pass
        /// may be built (see `gfx10_flush_wait_va`).
        gfx_unlanded: bool,
        fast_clear_slot: usize,
        tile_scratch_bo: Option<(Option<MappedBo>, Bo<'static>, u64)>,
        rings_bo: Option<(Bo<'static>, u64)>,
        scratch_bo: Option<(Bo<'static>, u32)>,
        push_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        desc_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        desc_slab_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        vb_table_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        sbt_coalesce_bo: Option<(Option<MappedBo>, Bo<'static>, u64)>,
        upload_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        xfer_bo: Option<(Option<MappedBo>, Bo<'static>)>,
        dirty_gpu_shadow_bufs: Vec<ResourceId>,
        vram_slab: Option<BufferSlab>,
        large_vram_slab: Option<BufferSlab>,
        staging_slab: Option<BufferSlab>,
        large_staging_slab: Option<BufferSlab>,
        cmd_bo: Option<(Option<MappedBo>, Bo<'static>, u64)>,
        exec_slab: Option<ExecSlab>,
        retired_exec_slabs: Vec<ExecSlab>,
        next_fence: u64,
        device_lost: bool,
        sync: ManuallyDrop<Syncobj<'static>>,
        vm: ManuallyDrop<Vm<'static>>,
        _gpu: Box<Gpu>,
    }

    impl Drop for DirectState {
        fn drop(&mut self) {
            self.buffers.clear();
            self.shared_buffer_backings.clear();
            self.region_buffers.clear();
            self.direct_regions.clear();
            self.targets.clear();
            self.shared_target_bos.clear();
            self.image_views.clear();
            self.samplers.clear();
            self.compute_pipelines.clear();
            self.graphics_pipelines.clear();
            self.accel_structs.clear();
            self.rt_pipelines.clear();
            self.query_pools.clear();
            self.resolve_kernel = None;
            self.resolve_uint_kernel = None;
            self.blit_kernel = None;
            self.detile_kernel = None;
            self.retile_kernel = None;
            self.detile_8bpp_kernel = None;
            self.retile_8bpp_kernel = None;
            self.fast_clear_pipeline = None;
            self.fast_clear_mrt_pipelines.clear();
            self.fast_clear_push_bo = None;
            self.flush_wait_bo = None;
            self.tile_scratch_bo = None;
            self.rings_bo = None;
            self.scratch_bo = None;
            self.push_bo = None;
            self.desc_bo = None;
            self.desc_slab_bo = None;
            self.vb_table_bo = None;
            self.sbt_coalesce_bo = None;
            self.upload_bo = None;
            self.xfer_bo = None;
            self.vram_slab = None;
            self.large_vram_slab = None;
            self.staging_slab = None;
            self.large_staging_slab = None;
            self.cmd_bo = None;
            self.exec_slab = None;
            self.retired_exec_slabs.clear();
            // SAFETY: all child `Bo<'static>` handles and their mappings have been
            // dropped above; `sync` and `vm` outlived every child BO and now drop
            // before the boxed `Gpu` handle.
            unsafe {
                ManuallyDrop::drop(&mut self.sync);
                ManuallyDrop::drop(&mut self.vm);
            }
        }
    }

    fn tiled_plane_desc_format(kind: DirectImageKind) -> Option<(CmdImageFormat, u32)> {
        match kind {
            DirectImageKind::Color { bpp: 4, .. } => Some((CmdImageFormat::R32Uint, 4)),
            DirectImageKind::Color { bpp: 8, .. } => Some((CmdImageFormat::Rg32Uint, 8)),
            DirectImageKind::DepthStencil { db_format, .. } => match db_format {
                DepthStencilFormat::D16Unorm => Some((CmdImageFormat::R16Uint, 2)),
                DepthStencilFormat::D32Sfloat
                | DepthStencilFormat::D32SfloatS8Uint
                | DepthStencilFormat::D24UnormS8Uint => Some((CmdImageFormat::R32Uint, 4)),
            },
            _ => None,
        }
    }

    impl DirectState {
        /// An attachment id as the client sent it: an image, or a view of
        /// one. A view gives its image, its base layer, its layer count and
        /// its mip; a view of a type that can't be drawn into, or of a depth
        /// mip other than 0, is refused by name. A colour view of a mip above
        /// 0 is drawn into that mip of a linear image.
        fn attachment_view(&self, raw: u32, role: &str) -> Result<(ResourceId, u32, Option<u32>, u32), String> {
            let id = ResourceId(raw);
            let Some(v) = self.image_views.get(&id) else {
                return Ok((id, 0, None, 0));
            };
            if !matches!(
                v.view_type,
                WireImageViewType::Tex2D | WireImageViewType::Tex2DArray | WireImageViewType::Cube
            ) {
                return Err(format!("{role} attachment view {raw} is not a 2D, 2D-array or cube view"));
            }
            let t = self
                .targets
                .get(&v.image_id)
                .ok_or_else(|| format!("{role} attachment view {raw} of unknown image {}", v.image_id.raw()))?;
            if v.base_array_layer.checked_add(v.layer_count).is_none_or(|e| e > t.array_layers.max(1)) {
                return Err(format!("{role} attachment view {raw} layers past its image's"));
            }
            let mip = v.base_mip_level;
            if mip != 0 {
                if role != "colour" {
                    return Err(format!(
                        "{role} attachment view {raw} starts at mip {mip}: drawing into a depth mip other than 0 is not supported"
                    ));
                }
                if mip >= t.mip_levels.max(1) {
                    return Err(format!("{role} attachment view {raw} starts at mip {mip}, past its image's"));
                }
                if !target::is_gfx10() {
                    return Err(format!(
                        "{role} attachment view {raw} starts at mip {mip}: drawing into a mip above 0 is done on gfx1036 only"
                    ));
                }
            }
            Ok((v.image_id, v.base_array_layer, Some(v.layer_count), mip))
        }

        /// An HTILE for a `width` x `height` depth image, every word
        /// expanded (the texels hold the depth). `None` when it can't be
        /// had: the image then goes without, as before.
        /// A host-side depth clear of `rect` on an image with HTILE, after
        /// the work before it has landed. `Ok(false)`: the image has none.
        fn htile_host_clear(
            &mut self,
            did: ResourceId,
            rect: (u32, u32, u32, u32),
            depth: f32,
            texel: &[u8],
        ) -> Result<bool, String> {
            use atrium_rdna4_cmd::descriptors::{gfx10_htile_clear_word, GFX10_HTILE_EXPANDED};
            let Some(t) = self.targets.get(&did) else { return Ok(false) };
            if t.htile.is_none() {
                return Ok(false);
            }
            if rect != (0, 0, t.width, t.height) {
                return Err(format!("depth image {}: a partial HTILE clear belongs to the DB", did.raw()));
            }
            let word = match gfx10_htile_clear_word(depth) {
                Some(word) => word,
                None => {
                    self.fill_target_layer_rect_bytes(did, 0, rect.0, rect.1, rect.2, rect.3, texel)?;
                    GFX10_HTILE_EXPANDED
                }
            };
            let h = self
                .targets
                .get_mut(&did)
                .and_then(|t| t.htile.as_mut())
                .ok_or("HTILE target vanished")?;
            let off = usize::try_from(h.va - h.bo.gpu_va()).map_err(|_| "HTILE offset")?;
            let end = off
                .checked_add(usize::try_from(h.bytes).map_err(|_| "HTILE size")?)
                .ok_or("HTILE range overflow")?;
            let words = h.mapped.as_mut_slice().get_mut(off..end).ok_or("HTILE outside its mapping")?;
            for w in words.chunks_exact_mut(4) {
                w.copy_from_slice(&word.to_le_bytes());
            }
            if word != GFX10_HTILE_EXPANDED {
                h.clear_depth = depth;
            }
            Ok(true)
        }

        fn alloc_htile(&self, width: u32, height: u32) -> Option<TargetHtile> {
            use atrium_rdna4_cmd::descriptors::{gfx10_htile_bytes, GFX10_HTILE_ALIGN, GFX10_HTILE_EXPANDED};
            // The host writes HTILE words through its mapping
            // (`htile_host_clear`), which the GPU sees only because the
            // kernel invalidates GL2 before every client IB.
            static ISOLATED: OnceLock<bool> = OnceLock::new();
            let isolated = *ISOLATED.get_or_init(|| {
                self.vm.gpu().caps().is_ok_and(|c| c.features & atrium_gpu::amd::FEAT_CACHE_ISOLATED != 0)
            });
            if !isolated {
                log::warn!("depth image {width}x{height}: no HTILE, the driver does not report FEAT_CACHE_ISOLATED");
                return None;
            }
            let bytes = gfx10_htile_bytes(width, height);
            let bo = self.vm.alloc(bytes.checked_add(GFX10_HTILE_ALIGN)?, BO_VRAM | BO_CPU_ACCESS).ok()?;
            let mut mapped = bo.mmap(true).ok()?;
            let va = align_up(bo.gpu_va(), GFX10_HTILE_ALIGN)?;
            let off = usize::try_from(va - bo.gpu_va()).ok()?;
            let end = off.checked_add(usize::try_from(bytes).ok()?)?;
            for w in mapped.as_mut_slice().get_mut(off..end)?.chunks_exact_mut(4) {
                w.copy_from_slice(&GFX10_HTILE_EXPANDED.to_le_bytes());
            }
            // SAFETY: cleared in `DirectState::drop` (with `targets`) before `vm`/`gpu`.
            let bo: Bo<'static> = unsafe { std::mem::transmute(bo) };
            log::info!("depth image {width}x{height}: HTILE of {bytes} bytes at {va:#x}");
            Some(TargetHtile { bo, mapped, va, bytes, clear_depth: 1.0 })
        }

        fn mark_query_written(&mut self, pool_id: ResourceId, query: u32) {
            if let Some(qp) = self.query_pools.get_mut(&pool_id) {
                if let Some(slot) = qp.written.get_mut(query as usize) {
                    *slot = true;
                }
            }
        }

        fn write_u64_query_slot(&mut self, pool_id: ResourceId, query: u32, val: u64) -> Result<(), String> {
            let DirectState {
                query_pools,
                staging_slab,
                ..
            } = self;
            let qp = query_pools
                .get_mut(&pool_id)
                .ok_or_else(|| format!("unknown query pool {}", pool_id.raw()))?;
            if query >= qp.query_count {
                return Err("write_u64_query_slot index out of bounds".into());
            }
            if qp.query_type == QueryType::Occlusion {
                return Err("write_u64_query_slot cannot write to Occlusion query pool".into());
            }
            let off = (query as usize) * 8;
            let bytes = val.to_le_bytes();
            match &mut qp.backing {
                QueryPoolBacking::Dedicated { mapped, bo } => {
                    if let Some(m) = mapped.as_mut() {
                        checked_mapped_write(m.as_mut_slice(), off, &bytes, "query pool u64 write")?;
                    } else {
                        bo.write(off as u64, &bytes)
                            .map_err(|e| format!("query pool u64 write failed: {e}"))?;
                    }
                }
                QueryPoolBacking::StagingSlab { offset, .. } => {
                    let s = staging_slab
                        .as_mut()
                        .ok_or("staging_slab missing for query pool")?;
                    let s_off = offset
                        .checked_add(off as u64)
                        .ok_or("query pool slab write offset overflow")?;
                    if let Some(m) = s.mapped.as_mut() {
                        let start = usize::try_from(s_off)
                            .map_err(|_| "query pool slab write offset overflow")?;
                        checked_mapped_write(m.as_mut_slice(), start, &bytes, "query pool slab u64 write")?;
                    } else {
                        s.bo.write(s_off, &bytes)
                            .map_err(|e| format!("query pool slab u64 write failed: {e}"))?;
                    }
                }
            }
            if let Some(slot) = qp.written.get_mut(query as usize) {
                *slot = true;
            }
            Ok(())
        }

        fn ensure_exec_slab(&mut self) -> Result<(), String> {
            if self.exec_slab.is_some() {
                return Ok(());
            }
            let bo = self
                .vm
                .alloc_exec(EXEC_SLAB_BYTES, BO_VRAM | BO_CPU_ACCESS)
                .map_err(|e| format!("exec slab alloc_exec failed: {e}"))?;
            let base_va = bo.gpu_va();
            if base_va & 0xff != 0 {
                return Err("exec slab VA not 256-byte aligned".into());
            }
            let mut mapped = bo
                .mmap(true)
                .map_err(|e| format!("exec slab mmap failed: {e}"))?;
            mapped.as_mut_slice().fill(0);
            // SAFETY: `DirectState::drop` clears pipelines and `exec_slab` (`mapped` before `_bo`)
            // prior to dropping `self.vm`/`self.gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            self.exec_slab = Some(ExecSlab {
                mapped,
                _bo: bo_static,
                base_va,
                size: EXEC_SLAB_BYTES,
                cursor: 0,
            });
            Ok(())
        }

        fn alloc_exec_code(&mut self, code: &[u32]) -> Result<(Option<Bo<'static>>, u64), String> {
            let r = self.alloc_exec_code_inner(code)?;
            debug_dump("code", r.1, code);
            Ok(r)
        }

        fn alloc_exec_code_inner(&mut self, code: &[u32]) -> Result<(Option<Bo<'static>>, u64), String> {
            let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
            if bytes.is_empty() {
                return Err("compiled shader binary is empty".into());
            }
            let aligned_len = align_up(bytes.len() as u64, EXEC_ALIGN_BYTES)
                .ok_or("shader code size overflow")?;
            let max_slab_alloc = EXEC_SLAB_BYTES.saturating_sub(EXEC_PREFETCH_GUARD_BYTES);
            if aligned_len <= max_slab_alloc {
                let need_new_slab = match self.exec_slab.as_ref() {
                    Some(slab) => {
                        let usable = slab.size.saturating_sub(EXEC_PREFETCH_GUARD_BYTES);
                        slab.cursor.checked_add(aligned_len).is_none_or(|end| end > usable)
                    }
                    None => true,
                };
                if need_new_slab {
                    if let Some(old) = self.exec_slab.take() {
                        self.retired_exec_slabs.push(old);
                    }
                    self.ensure_exec_slab()?;
                }
                if let Some(slab) = self.exec_slab.as_mut() {
                    let usable = slab.size.saturating_sub(EXEC_PREFETCH_GUARD_BYTES);
                    if let Some(end) = slab.cursor.checked_add(aligned_len) {
                        if end <= usable {
                            let start = slab.cursor as usize;
                            slab.mapped.as_mut_slice()[start..start + bytes.len()]
                                .copy_from_slice(&bytes);
                            let va = slab.base_va + slab.cursor;
                            slab.cursor = end;
                            return Ok((None, va));
                        }
                    }
                }
            }
            let padded_len = (bytes.len() as u64)
                .checked_add(EXEC_PREFETCH_GUARD_BYTES)
                .ok_or("shader code size overflow")?;
            let size = align_up(padded_len, PAGE_SIZE)
                .ok_or("shader code size overflow")?;
            let bo = self
                .vm
                .alloc_exec(size, BO_VRAM | BO_CPU_ACCESS)
                .map_err(|e| format!("alloc_exec failed: {e}"))?;
            {
                let mut m = bo
                    .mmap(true)
                    .map_err(|e| format!("shader mmap failed: {e}"))?;
                let slice = m.as_mut_slice();
                slice[..bytes.len()].copy_from_slice(&bytes);
                slice[bytes.len()..].fill(0);
            }
            let va = bo.gpu_va();
            if va & 0xff != 0 {
                return Err("shader BO VA not 256-byte aligned".into());
            }
            // SAFETY: `DirectState::drop` clears all pipelines before dropping `self.vm`/`self.gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            Ok((Some(bo_static), va))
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

        fn write_cmd_bo_dwords(&mut self, dwords: &[u32]) -> Result<(), String> {
            let needed = dwords
                .len()
                .checked_mul(4)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or("cmd buffer too large")?;
            self.ensure_cmd_bo(needed)?;
            let (mapped, bo, _) = self.cmd_bo.as_mut().expect("cmd_bo initialized");
            if let Some(m) = mapped.as_mut() {
                let dst = &mut m.as_mut_slice()[..needed as usize];
                for (chunk, &w) in dst.chunks_exact_mut(4).zip(dwords.iter()) {
                    chunk.copy_from_slice(&w.to_le_bytes());
                }
                Ok(())
            } else {
                let bytes: Vec<u8> = dwords.iter().flat_map(|w| w.to_le_bytes()).collect();
                bo.write(0, &bytes)
                    .map_err(|e| format!("cmd_bo write failed: {e}"))
            }
        }

        /// GFX10.3: the flush-wait dword's VA (made on first use); `None`
        /// on GFX12, which needs none. Asked for each new pass builder, so it
        /// also holds what the builder relies on: a pass end has no wait of
        /// its own on GFX10.3, because each pass is one IB (the builder takes
        /// one pass) whose fence is seen before the next pass is built.
        /// Batching passes needs the wait back at the pass end first.
        fn gfx10_flush_wait_va(&mut self) -> Result<Option<u64>, String> {
            if !target::is_gfx10() {
                return Ok(None);
            }
            if self.gfx_unlanded {
                return Err("a render pass was begun before the last graphics IB landed: its CB/DB flush is not waited for".into());
            }
            if self.flush_wait_bo.is_none() {
                let bo = self.vm.alloc(4096, BO_VRAM).map_err(|e| format!("flush-wait dword alloc failed: {e}"))?;
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.flush_wait_bo = Some(bo_static);
            }
            Ok(self.flush_wait_bo.as_ref().map(|b| b.gpu_va()))
        }

        fn ensure_fast_clear_push_bo(&mut self) -> Result<u64, String> {
            if self.fast_clear_push_bo.is_none() {
                let bo = self
                    .vm
                    .alloc_readonly(FAST_CLEAR_PUSH_BYTES, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("fast_clear_push_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.fast_clear_push_bo = Some((mapped, bo_static));
            }
            Ok(self
                .fast_clear_push_bo
                .as_ref()
                .expect("fast_clear_push_bo initialized")
                .1
                .gpu_va())
        }

        fn write_fast_clear_slot_bytes(
            &mut self,
            bytes: &[u8; FAST_CLEAR_PUSH_SLOT_BYTES],
        ) -> Result<u64, String> {
            let slot = self.fast_clear_slot;
            if slot >= FAST_CLEAR_PUSH_SLOTS {
                return Err("exceeded fast_clear_push_bo slot capacity".into());
            }
            self.fast_clear_slot = slot + 1;
            let base_va = self.ensure_fast_clear_push_bo()?;
            let off = slot * FAST_CLEAR_PUSH_SLOT_BYTES;
            let (mapped, bo) = self
                .fast_clear_push_bo
                .as_mut()
                .expect("fast_clear_push_bo initialized");
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[off..off + FAST_CLEAR_PUSH_SLOT_BYTES].copy_from_slice(bytes);
            } else {
                bo.write(off as u64, bytes)
                    .map_err(|e| format!("fast_clear_push_bo write failed: {e}"))?;
            }
            Ok(base_va + off as u64)
        }

        fn write_fast_clear_push_slot_bytes(
            &mut self,
            ps_bytes: &[u8; MAX_PUSH_BYTES],
            depth_clear: f32,
            mrt_mode: bool,
        ) -> Result<u64, String> {
            let mut bytes = [0u8; FAST_CLEAR_PUSH_SLOT_BYTES];
            bytes[..64].copy_from_slice(&ps_bytes[..64]);
            if mrt_mode {
                bytes[64..68].copy_from_slice(&depth_clear.to_le_bytes());
            } else {
                bytes[16..20].copy_from_slice(&depth_clear.to_le_bytes());
            }
            self.write_fast_clear_slot_bytes(&bytes)
        }

        fn build_fast_clear_pipeline_entry(
            &mut self,
            vs_func: &atrium_gir::Function,
            ps_func: &atrium_gir::Function,
            base_fp16_mask: u8,
            compile_fp16: bool,
        ) -> Result<FastClearPipeline, String> {
            let want_ps_wave64 = ps_wave64_enabled();
            let want_inline_push = inline_push_enabled();
            let vs_bin = compile_rdna4_with_fp16(
                vs_func,
                &CompilerOptions {
                    inline_push_constants: want_inline_push,
                    ..CompilerOptions::default()
                },
                0,
            )
            .map_err(|e| format!("fast clear VS compile failed: {e:?}"))?;
            let ps_opts = CompilerOptions {
                ps_wave64: want_ps_wave64,
                ps_fma_mix: false,
                inline_push_constants: want_inline_push,
                ..CompilerOptions::default()
            };
            let ps_bin = compile_rdna4_with_fp16(ps_func, &ps_opts, base_fp16_mask)
                .map_err(|e| format!("fast clear PS compile failed: {e:?}"))?;
            let (
                ps_fp16_bo,
                ps_fp16_va,
                ps_fp16_abi,
                ps_fp16_vgprs,
                ps_fp16_lds_bytes,
                ps_fp16_scratch,
                ps_fp16_wave64_safe,
            ) = if compile_fp16 {
                let fp16_ps_func = build_fast_clear_fp16_ps_gir();
                let ps_fp16_bin = compile_rdna4_with_fp16(&fp16_ps_func, &ps_opts, 1)
                    .map_err(|e| format!("fast clear FP16 PS compile failed: {e:?}"))?;
                let (bo, va) = self.alloc_exec_code(&ps_fp16_bin.code)?;
                (
                    bo,
                    va,
                    ps_fp16_bin.abi,
                    ps_fp16_bin.vgprs.max(1),
                    ps_fp16_bin.lds_bytes,
                    ps_fp16_bin.scratch_dwords > 0,
                    ps_fp16_bin.wave64_safe,
                )
            } else {
                (None, 0, ps_bin.abi.clone(), 1, 0, false, false)
            };
            let (vs_bo, vs_va) = self.alloc_exec_code(&vs_bin.code)?;
            let (ps_bo, ps_va) = self.alloc_exec_code(&ps_bin.code)?;
            let mut fast_clear_col_export_comps =
                [0u8; atrium_rdna4_cmd::graphics::MAX_COLOR_ATTACHMENTS];
            for &(tgt, mask) in &ps_bin.exports {
                if usize::from(tgt) < atrium_rdna4_cmd::graphics::MAX_COLOR_ATTACHMENTS && mask != 0
                {
                    fast_clear_col_export_comps[usize::from(tgt)] = mask.count_ones() as u8;
                }
            }
            let base_state = GraphicsPipelineState {
                vs_va,
                ps_va,
                vs_vgprs: vs_bin.vgprs.max(1),
                ps_vgprs: ps_bin.vgprs.max(1),
                vs_lds_bytes: vs_bin.lds_bytes,
                ps_lds_bytes: ps_bin.lds_bytes,
                vs_scratch: vs_bin.scratch_dwords > 0,
                ps_scratch: ps_bin.scratch_dwords > 0,
                scratch: None,
                vs_user_sgprs: Vec::new(),
                ps_user_sgprs: Vec::new(),
                vs_export_count: 0,
                varyings: Vec::new(),
                ps_input_ena: ps_bin.ps_input_ena,
                ps_writes_depth: false,
                ps_writes_sample_mask: false,
                ps_early_fragment_tests: false,
                ps_writes_memory: false,
                ps_uses_kill: false,
                ps_primitive_id: false,
                vs_base_vertex_sgpr_offset: Some(vs_bin.abi.attr_ring_sgprs()),
                vs_draw_index_sgpr_offset: None,
                vs_view_index_sgpr_offset: None,
                ps_view_index_sgpr_offset: None,
                topology: PrimitiveTopology::TriangleList,
                primitive_restart_enable: false,
                primitive_restart_index: u32::MAX,
                rasterizer: RasterizerState {
                    cull_mode: CullMode::None,
                    ..RasterizerState::default()
                },
                depth_stencil: DepthStencilState::default(),
                blend_attachments: Vec::new(),
                logic_op_enable: false,
                logic_op: atrium_rdna4_cmd::graphics::LogicOp::Copy,
                blend_constants: [0.0; 4],
                sample_count: 1,
                ps_fp16_export_mask: base_fp16_mask,
                ps_col_export_comps: fast_clear_col_export_comps,
                ps_wave32: !(want_ps_wave64 && ps_bin.wave64_safe),
                ps_sched_tune: ps_sched_tune_enabled(),
            };
            Ok(FastClearPipeline {
                _vs_bo: vs_bo,
                _ps_bo: ps_bo,
                _ps_fp16_bo: ps_fp16_bo,
                vs_abi: vs_bin.abi,
                ps_abi: ps_bin.abi,
                ps_fp16_abi,
                ps_wave64_safe: ps_bin.wave64_safe,
                ps_fp16_va,
                ps_fp16_vgprs,
                ps_fp16_lds_bytes,
                ps_fp16_scratch,
                ps_fp16_wave64_safe,
                base_state,
            })
        }

        fn ensure_fast_clear_pipeline(&mut self) -> Result<(), String> {
            if self.fast_clear_pipeline.is_some() {
                return Ok(());
            }
            // GFX10.3 has no 16-bit colour exports here yet (EXP COMPR).
            let (vs_func, ps_func) = build_fast_clear_gir();
            let entry = self.build_fast_clear_pipeline_entry(&vs_func, &ps_func, 0, !target::is_gfx10())?;
            self.fast_clear_pipeline = Some(entry);
            Ok(())
        }

        fn ensure_fast_clear_mrt_pipeline(
            &mut self,
            num_outputs: usize,
            fp16_mask: u8,
            single_ch_mask: u8,
        ) -> Result<(), String> {
            if !(2..=4).contains(&num_outputs) {
                return Err(format!("invalid MRT fast clear attachment count {num_outputs}"));
            }
            let key = (num_outputs, fp16_mask, single_ch_mask);
            if self.fast_clear_mrt_pipelines.contains_key(&key) {
                return Ok(());
            }
            let (vs_func, ps_func) = build_fast_clear_mrt_gir(num_outputs, fp16_mask, single_ch_mask);
            let entry =
                self.build_fast_clear_pipeline_entry(&vs_func, &ps_func, fp16_mask, false)?;
            self.fast_clear_mrt_pipelines.insert(key, entry);
            Ok(())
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

        fn write_push_bytes(
            &mut self,
            off: usize,
            data: &[u8; MAX_PUSH_BYTES],
            copy_len: usize,
        ) -> Result<u64, String> {
            let end = off
                .checked_add(copy_len)
                .filter(|&e| e <= PUSH_RING_BYTES as usize)
                .ok_or("exceeded per-frame push-constant ring capacity")?;
            let base_va = self.ensure_push_bo()?;
            let (mapped, bo) = self.push_bo.as_mut().expect("push_bo initialized");
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[off..end].copy_from_slice(&data[..copy_len]);
            } else {
                bo.write(off as u64, &data[..copy_len])
                    .map_err(|e| format!("push_bo write failed: {e}"))?;
            }
            Ok(base_va + off as u64)
        }

        fn ensure_upload_bo(&mut self) -> Result<u64, String> {
            if self.upload_bo.is_none() {
                let flags = if vram_dma_xfer_enabled() {
                    0
                } else {
                    BO_VRAM | BO_CPU_ACCESS
                };
                let bo = self
                    .vm
                    .alloc_readonly(UPDATE_UPLOAD_RING_BYTES, flags)
                    .map_err(|e| format!("upload_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.upload_bo = Some((mapped, bo_static));
            }
            Ok(self.upload_bo.as_ref().expect("upload_bo initialized").1.gpu_va())
        }

        fn ensure_xfer_bo(&mut self) -> Result<u64, String> {
            if self.xfer_bo.is_none() {
                let bo = self
                    .vm
                    .alloc(XFER_BO_BYTES, 0)
                    .map_err(|e| format!("xfer_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.xfer_bo = Some((mapped, bo_static));
            }
            Ok(self.xfer_bo.as_ref().expect("xfer_bo initialized").1.gpu_va())
        }

        fn ensure_vram_slab(&mut self) -> Result<(), String> {
            if self.vram_slab.is_none() {
                let bo = self
                    .vm
                    .alloc(VRAM_SLAB_BYTES, BO_VRAM)
                    .map_err(|e| format!("vram_slab alloc failed: {e}"))?;
                let base_va = bo.gpu_va();
                // SAFETY: `DirectState::drop` clears `buffers` and `vram_slab` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.vram_slab = Some(BufferSlab {
                    mapped: None,
                    bo: bo_static,
                    base_va,
                    free: SlabFreeList::new(VRAM_SLAB_BYTES),
                });
            }
            Ok(())
        }

        fn ensure_staging_slab(&mut self) -> Result<(), String> {
            if self.staging_slab.is_none() {
                let bo = self
                    .vm
                    .alloc(STAGING_SLAB_BYTES, 0)
                    .map_err(|e| format!("staging_slab alloc failed: {e}"))?;
                let base_va = bo.gpu_va();
                let mapped = bo.mmap(true).ok();
                // SAFETY: `DirectState::drop` clears `buffers` and `staging_slab` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.staging_slab = Some(BufferSlab {
                    mapped,
                    bo: bo_static,
                    base_va,
                    free: SlabFreeList::new(STAGING_SLAB_BYTES),
                });
            }
            Ok(())
        }

        fn ensure_large_vram_slab(&mut self) -> Result<(), String> {
            if self.large_vram_slab.is_none() {
                let bo = self
                    .vm
                    .alloc(LARGE_VRAM_SLAB_BYTES, BO_VRAM)
                    .map_err(|e| format!("large_vram_slab alloc failed: {e}"))?;
                let base_va = bo.gpu_va();
                // SAFETY: `DirectState::drop` clears `buffers` and `large_vram_slab` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.large_vram_slab = Some(BufferSlab {
                    mapped: None,
                    bo: bo_static,
                    base_va,
                    free: SlabFreeList::new(LARGE_VRAM_SLAB_BYTES),
                });
            }
            Ok(())
        }

        fn ensure_large_staging_slab(&mut self) -> Result<(), String> {
            if self.large_staging_slab.is_none() {
                let bo = self
                    .vm
                    .alloc(LARGE_STAGING_SLAB_BYTES, 0)
                    .map_err(|e| format!("large_staging_slab alloc failed: {e}"))?;
                let base_va = bo.gpu_va();
                let mapped = bo.mmap(true).ok();
                // SAFETY: `DirectState::drop` clears `buffers` and `large_staging_slab` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.large_staging_slab = Some(BufferSlab {
                    mapped,
                    bo: bo_static,
                    base_va,
                    free: SlabFreeList::new(LARGE_STAGING_SLAB_BYTES),
                });
            }
            Ok(())
        }

        fn staging_slab_ref(&self, is_large: bool) -> Option<&BufferSlab> {
            if is_large {
                self.large_staging_slab.as_ref()
            } else {
                self.staging_slab.as_ref()
            }
        }

        fn staging_slab_mut(&mut self, is_large: bool) -> Option<&mut BufferSlab> {
            if is_large {
                self.large_staging_slab.as_mut()
            } else {
                self.staging_slab.as_mut()
            }
        }

        fn mark_gpu_shader_ran(&mut self) {
            for buf in self.buffers.values_mut() {
                buf.gpu_touched = true;
                buf.shadow = None;
            }
        }

        fn update_buffer_shadow_range(
            buf: &mut DirectBuffer,
            start: usize,
            data: &[u8],
            logical_size: usize,
        ) {
            if data.is_empty() {
                return;
            }
            if !fast_as_build_enabled()
                || buf.gpu_touched
                || buf.logical_size > BUFFER_SHADOW_MAX_BYTES
                || start.saturating_add(data.len()) > logical_size
            {
                buf.shadow = None;
                return;
            }
            let end = start + data.len();
            match buf.shadow.as_mut() {
                Some(sh) => {
                    if start > sh.valid_end {
                        buf.shadow = None;
                        return;
                    }
                    let new_end = sh.valid_end.max(end);
                    if sh.bytes.len() < new_end {
                        sh.bytes.resize(new_end, 0);
                    }
                    sh.bytes[start..end].copy_from_slice(data);
                    sh.valid_end = new_end;
                }
                None => {
                    if start == 0 {
                        let mut bytes = vec![0u8; end];
                        bytes.copy_from_slice(data);
                        buf.shadow = Some(BufferShadow {
                            bytes,
                            valid_end: end,
                        });
                    }
                }
            }
        }

        fn try_read_shadow_copy_source(
            &self,
            src_id: ResourceId,
            offset: u64,
            len: usize,
        ) -> Option<Vec<u8>> {
            let start = usize::try_from(offset).ok()?;
            let end = start.checked_add(len)?;
            let buf = self.buffers.get(&src_id)?;
            if buf.gpu_touched || u64::try_from(end).ok()? > buf.logical_size {
                return None;
            }
            match &buf.backing {
                BufferBacking::Dedicated { mapped, bo } => {
                    if let Some(m) = mapped.as_ref() {
                        let mut out = vec![0u8; len];
                        m.copy_out(start, &mut out).then_some(out)
                    } else if !buf.is_vram {
                        let mut out = vec![0u8; len];
                        bo.read(offset, &mut out).ok()?;
                        Some(out)
                    } else if let Some(sh) = buf.shadow.as_ref().filter(|s| end <= s.valid_end) {
                        Some(sh.bytes[start..end].to_vec())
                    } else {
                        None
                    }
                }
                BufferBacking::StagingSlab { offset: slab_off, .. }
                | BufferBacking::LargeStagingSlab { offset: slab_off, .. } => {
                    let is_large = matches!(buf.backing, BufferBacking::LargeStagingSlab { .. });
                    let slab = self.staging_slab_ref(is_large)?;
                    let s_off = slab_off.checked_add(offset)?;
                    if let Some(m) = slab.mapped.as_ref() {
                        let m_start = usize::try_from(s_off).ok()?;
                        let mut out = vec![0u8; len];
                        m.copy_out(m_start, &mut out).then_some(out)
                    } else {
                        let mut out = vec![0u8; len];
                        slab.bo.read(s_off, &mut out).ok()?;
                        Some(out)
                    }
                }
                BufferBacking::VramSlab { .. } | BufferBacking::LargeVramSlab { .. } => buf
                    .shadow
                    .as_ref()
                    .filter(|s| end <= s.valid_end)
                    .map(|sh| sh.bytes[start..end].to_vec()),
                BufferBacking::Shared { .. } => None,
            }
        }

        fn stage_upload_bytes(&mut self, offset: usize, data: &[u8]) -> Result<u64, String> {
            let end = offset
                .checked_add(data.len())
                .ok_or("upload_bo offset overflow")?;
            if end > UPDATE_UPLOAD_RING_BYTES as usize {
                return Err("UpdateBuffer staging upload exceeds ring capacity".into());
            }
            let base_va = self.ensure_upload_bo()?;
            let (mapped, bo) = self.upload_bo.as_mut().expect("upload_bo initialized");
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[offset..end].copy_from_slice(data);
            } else {
                bo.write(offset as u64, data)
                    .map_err(|e| format!("upload_bo write failed: {e}"))?;
            }
            Ok(base_va + offset as u64)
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
                return Err(format!(
                    "descriptor table {} bytes exceeds {DESC_SLOT_BYTES}",
                    table.len()
                ));
            }
            let base_va = self.ensure_desc_bo()?;
            if slot == 0 {
                self.desc_ring_epoch = self.desc_ring_epoch.wrapping_add(1);
            }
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

        fn ensure_desc_slab_bo_fields(
            vm: &Vm<'static>,
            desc_slab_bo: &mut Option<(Option<MappedBo>, Bo<'static>)>,
        ) -> Result<u64, String> {
            if desc_slab_bo.is_none() {
                let bo = vm
                    .alloc_readonly(DESC_SLAB_RING_BYTES, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("desc_slab_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                *desc_slab_bo = Some((mapped, bo_static));
            }
            Ok(desc_slab_bo
                .as_ref()
                .expect("desc_slab_bo initialized")
                .1
                .gpu_va())
        }

        fn pack_descriptor_table(
            &mut self,
            abi: &Abi,
            bound: &BoundDescriptors,
            slab_cursor: &mut usize,
        ) -> Result<Vec<u8>, String> {
            let targets = &self.targets;
            let image_views = &self.image_views;
            let samplers = &self.samplers;
            let accel_structs = &self.accel_structs;
            let desc_slab_bo = &mut self.desc_slab_bo;
            let vm = &*self.vm;
            pack_full_descriptor_table_with_arrays(
                abi,
                bound,
                |id| Self::target_lookup_fields(targets, image_views, id),
                |id| {
                    samplers
                        .get(&ResourceId(id))
                        .copied()
                        .ok_or_else(|| format!("unknown native sampler {id}"))
                },
                |id| {
                    let a = accel_structs
                        .get(&ResourceId(id))
                        .ok_or_else(|| format!("unknown native acceleration structure {id}"))?;
                    Ok(AccelDescSource {
                        va: a.va,
                        size_bytes: a.size,
                    })
                },
                |slab| {
                    let aligned = align_up(slab.len() as u64, 64)
                        .ok_or("descriptor slab size overflow")?
                        as usize;
                    let off = *slab_cursor;
                    let end = off
                        .checked_add(aligned)
                        .ok_or("descriptor slab cursor overflow")?;
                    if end > DESC_SLAB_RING_BYTES as usize {
                        return Err("descriptor array slab exceeded per-frame ring capacity".into());
                    }
                    let base_va = Self::ensure_desc_slab_bo_fields(vm, desc_slab_bo)?;
                    let (mapped, bo) = desc_slab_bo.as_mut().expect("desc_slab_bo initialized");
                    if let Some(m) = mapped.as_mut() {
                        m.as_mut_slice()[off..off + slab.len()].copy_from_slice(slab);
                    } else {
                        bo.write(off as u64, slab)
                            .map_err(|e| format!("desc_slab_bo write failed: {e}"))?;
                    }
                    *slab_cursor = end;
                    Ok(base_va + off as u64)
                },
            )
        }

        fn ensure_vb_table_bo(&mut self) -> Result<u64, String> {
            if self.vb_table_bo.is_none() {
                let bo = self
                    .vm
                    .alloc_readonly(VB_TABLE_RING_BYTES, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("vb_table_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.vb_table_bo = Some((mapped, bo_static));
            }
            Ok(self
                .vb_table_bo
                .as_ref()
                .expect("vb_table_bo initialized")
                .1
                .gpu_va())
        }

        fn write_vb_table_slot(&mut self, slot: usize, vas: &[u64]) -> Result<u64, String> {
            if slot >= VB_TABLE_RING_SLOTS {
                return Err("exceeded per-frame vertex-table slot cap".into());
            }
            let byte_len = vas.len() * 8;
            if byte_len > VB_TABLE_SLOT_BYTES {
                return Err("vertex binding table exceeds slot size".into());
            }
            let base_va = self.ensure_vb_table_bo()?;
            let off = slot * VB_TABLE_SLOT_BYTES;
            let bytes: Vec<u8> = vas.iter().flat_map(|va| va.to_le_bytes()).collect();
            let (mapped, bo) = self.vb_table_bo.as_mut().expect("vb_table_bo initialized");
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[off..off + byte_len].copy_from_slice(&bytes);
            } else {
                bo.write(off as u64, &bytes)
                    .map_err(|e| format!("vb_table_bo write failed: {e}"))?;
            }
            Ok(base_va + off as u64)
        }

        fn write_coalesced_sbt(&mut self, bytes: &[u8]) -> Result<u64, String> {
            const MAX_COALESCED_SBT_BYTES: usize = 1024 * 1024;
            if bytes.is_empty() || bytes.len() > MAX_COALESCED_SBT_BYTES {
                return Err("coalesced SBT buffer size out of bounds".into());
            }
            let need = align_up(bytes.len() as u64, PAGE_SIZE)
                .ok_or("coalesced SBT align overflow")?;
            let need_realloc = self
                .sbt_coalesce_bo
                .as_ref()
                .is_none_or(|(_, _, cap)| *cap < need);
            if need_realloc {
                self.sbt_coalesce_bo = None;
                let bo = self
                    .vm
                    .alloc_readonly(need, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("sbt_coalesce_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.sbt_coalesce_bo = Some((mapped, bo_static, need));
            }
            let (mapped, bo, _) = self
                .sbt_coalesce_bo
                .as_mut()
                .expect("sbt_coalesce_bo initialized");
            if let Some(m) = mapped.as_mut() {
                checked_mapped_write(m.as_mut_slice(), 0, bytes, "sbt_coalesce_bo")?;
            } else {
                bo.write(0, bytes)
                    .map_err(|e| format!("sbt_coalesce_bo write failed: {e}"))?;
            }
            Ok(bo.gpu_va())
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
            let max_waves_by_mem =
                (128u64 * 1024 * 1024 / (4 * u64::from(wave_bytes))).clamp(1, u64::from(MAX_SCRATCH_WAVES_PER_SE)) as u32;
            let waves = MAX_SCRATCH_WAVES_PER_SE.min(max_waves_by_mem);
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
            let va = self
                .scratch_bo
                .as_ref()
                .expect("scratch_bo initialized")
                .0
                .gpu_va();
            Ok(Some(Scratch {
                va,
                wave_bytes,
                waves,
            }))
        }

        fn resolve_buffer_va(&self, id: u32, offset: u64) -> Result<(u64, u64), String> {
            let bid = ResourceId(id);
            let buf = self
                .buffers
                .get(&bid)
                .ok_or_else(|| format!("unknown native buffer {id}"))?;
            if offset > buf.logical_size {
                return Err(format!("offset {offset} exceeds buffer {id} size"));
            }
            let va = buf
                .base_va
                .checked_add(offset)
                .ok_or("buffer VA overflow")?;
            Ok((va, buf.logical_size - offset))
        }

        fn find_buffer_covering_va_with_size(
            &self,
            va: u64,
            size: u64,
        ) -> Result<(ResourceId, u64, u64, u64), String> {
            let req_end = va.checked_add(size).ok_or("VA range overflow")?;
            for (&id, buf) in &self.buffers {
                let base = buf.base_va;
                let end = base.saturating_add(buf.logical_size);
                if va >= base && req_end <= end {
                    return Ok((id, va - base, base, buf.logical_size));
                }
            }
            Err(format!("no resident buffer covers VA {va:#x}..{req_end:#x}"))
        }

        fn find_buffer_covering_va(
            &self,
            va: u64,
            size: u64,
        ) -> Result<(ResourceId, u64, u64), String> {
            let (id, off, base, _) = self.find_buffer_covering_va_with_size(va, size)?;
            Ok((id, off, base))
        }

        fn read_va_range(&mut self, va: u64, size: u64) -> Result<Vec<u8>, String> {
            let (id, off, _) = self.find_buffer_covering_va(va, size)?;
            self.read_buffer_range(id, off, size)
        }

        fn write_va_range(&mut self, va: u64, data: &[u8]) -> Result<(), String> {
            let (id, off, _) = self.find_buffer_covering_va(va, data.len() as u64)?;
            self.write_buffer_range(id, off, data)
        }

        fn dma_write_vram_sync(&mut self, dst_va: u64, data: &[u8]) -> Result<(), String> {
            let _xfer_va = self.ensure_xfer_bo()?;
            let xfer_va = self
                .xfer_bo
                .as_ref()
                .map(|(_, bo)| bo.gpu_va())
                .ok_or("xfer_bo missing")?;
            let max_chunk = XFER_BO_BYTES as usize;
            let mut done = 0usize;
            while done < data.len() {
                let chunk = (data.len() - done).min(max_chunk);
                let (mapped, bo) = self.xfer_bo.as_mut().expect("xfer_bo initialized");
                if let Some(m) = mapped.as_mut() {
                    m.as_mut_slice()[..chunk].copy_from_slice(&data[done..done + chunk]);
                } else {
                    bo.write(0, &data[done..done + chunk])
                        .map_err(|e| format!("xfer_bo write failed: {e}"))?;
                }
                let mut copy_blob = Blob::compute();
                copy_blob.acquire_all();
                copy_blob.dma_copy(dst_va + done as u64, xfer_va, chunk as u64);
                copy_blob.wb_l2();
                copy_blob.pad(8);
                self.submit_ib(&copy_blob.dw, ENGINE_COMPUTE, false)?;
                done += chunk;
            }
            Ok(())
        }

        fn flush_dirty_shadow_sync(&mut self, id: ResourceId) -> Result<(), String> {
            let flush_info = {
                let Some(buf) = self.buffers.get_mut(&id) else {
                    return Ok(());
                };
                if !buf.shadow_dirty_for_gpu {
                    return Ok(());
                }
                buf.shadow_dirty_for_gpu = false;
                buf.shadow
                    .as_ref()
                    .filter(|sh| sh.valid_end > 0)
                    .map(|sh| (buf.base_va, sh.bytes[..sh.valid_end].to_vec()))
            };
            self.dirty_gpu_shadow_bufs.retain(|&b| b != id);
            if let Some((base_va, bytes)) = flush_info {
                self.dma_write_vram_sync(base_va, &bytes)?;
            }
            Ok(())
        }

        fn write_buffer_range(
            &mut self,
            id: ResourceId,
            offset: u64,
            data: &[u8],
        ) -> Result<(), String> {
            if data.is_empty() {
                return Ok(());
            }
            let start = usize::try_from(offset).map_err(|_| "buffer offset overflow")?;
            let dirty_action = {
                let buf = self
                    .buffers
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown native buffer {}", id.raw()))?;
                let _end = offset
                    .checked_add(data.len() as u64)
                    .filter(|&e| e <= buf.logical_size)
                    .ok_or("native buffer write out of range")?;
                if buf.shadow_dirty_for_gpu {
                    let full_overwrite = offset == 0
                        && buf
                            .shadow
                            .as_ref()
                            .is_some_and(|sh| data.len() >= sh.valid_end);
                    if full_overwrite {
                        buf.shadow_dirty_for_gpu = false;
                        1u8
                    } else {
                        2u8
                    }
                } else {
                    0u8
                }
            };
            match dirty_action {
                1 => self.dirty_gpu_shadow_bufs.retain(|&b| b != id),
                2 => self.flush_dirty_shadow_sync(id)?,
                _ => {}
            }
            let (slab_off, dst_base) = {
                let DirectState {
                    buffers,
                    shared_buffer_backings,
                    ..
                } = self;
                let buf = buffers
                    .get_mut(&id)
                    .ok_or_else(|| format!("unknown native buffer {}", id.raw()))?;
                let logical = usize::try_from(buf.logical_size).unwrap_or(usize::MAX);
                if buf.is_vram && !matches!(buf.backing, BufferBacking::Shared { .. }) {
                    Self::update_buffer_shadow_range(buf, start, data, logical);
                }
                let is_vram = buf.is_vram;
                let base_va = buf.base_va;
                let (backing, eff_off) = match &mut buf.backing {
                    BufferBacking::Shared { key, rel_offset } => {
                        let rel = *rel_offset;
                        let shared = shared_buffer_backings
                            .get_mut(key)
                            .ok_or("shared buffer backing missing")?;
                        (&mut shared.backing, rel + offset)
                    }
                    other => (other, offset),
                };
                match backing {
                    BufferBacking::Dedicated { mapped, bo } => {
                        let eff_start = usize::try_from(eff_off).map_err(|_| "buffer offset overflow")?;
                        if let Some(m) = mapped.as_mut() {
                            m.as_mut_slice()[eff_start..eff_start + data.len()].copy_from_slice(data);
                            return Ok(());
                        }
                        if !is_vram {
                            return bo
                                .write(eff_off, data)
                                .map_err(|e| format!("bo.write failed: {e}"));
                        }
                        (None, base_va)
                    }
                    BufferBacking::StagingSlab { offset: slab_off, .. } => {
                        (Some((false, *slab_off + (eff_off - offset))), base_va)
                    }
                    BufferBacking::LargeStagingSlab { offset: slab_off, .. } => {
                        (Some((true, *slab_off + (eff_off - offset))), base_va)
                    }
                    BufferBacking::VramSlab { .. } | BufferBacking::LargeVramSlab { .. } => {
                        (None, base_va)
                    }
                    BufferBacking::Shared { .. } => {
                        return Err("nested shared buffer backing".into());
                    }
                }
            };
            if let Some((is_large, slab_base)) = slab_off {
                let s_off = slab_base
                    .checked_add(offset)
                    .ok_or("staging slab write offset overflow")?;
                let slab = self
                    .staging_slab_mut(is_large)
                    .ok_or("staging_slab missing for StagingSlab buffer")?;
                if let Some(m) = slab.mapped.as_mut() {
                    let s_idx = usize::try_from(s_off).map_err(|_| "staging slab offset overflow")?;
                    let e_idx = s_idx
                        .checked_add(data.len())
                        .filter(|&e| e <= m.as_slice().len())
                        .ok_or("staging slab write out of range")?;
                    m.as_mut_slice()[s_idx..e_idx].copy_from_slice(data);
                    return Ok(());
                }
                return slab
                    .bo
                    .write(s_off, data)
                    .map_err(|e| format!("staging_slab bo.write failed: {e}"));
            }
            let dst_va = dst_base
                .checked_add(offset)
                .ok_or("vram buffer write VA overflow")?;
            self.dma_write_vram_sync(dst_va, data)
        }

        fn read_buffer_range(&mut self, id: ResourceId, offset: u64, size: u64) -> Result<Vec<u8>, String> {
            let _prof = HostReadProf::start(size);
            let len = usize::try_from(size).map_err(|_| "buffer read length overflow")?;
            let start = usize::try_from(offset).map_err(|_| "buffer offset overflow")?;
            let need_dirty_flush = {
                let buf = self
                    .buffers
                    .get(&id)
                    .ok_or_else(|| format!("unknown native buffer {}", id.raw()))?;
                let _end = offset
                    .checked_add(size)
                    .filter(|&e| e <= buf.logical_size)
                    .ok_or("native buffer read out of range")?;
                if len == 0 {
                    return Ok(Vec::new());
                }
                if fast_as_build_enabled() && !buf.gpu_touched {
                    if let Some(sh) = buf.shadow.as_ref().filter(|s| start + len <= s.valid_end) {
                        return Ok(sh.bytes[start..start + len].to_vec());
                    }
                }
                buf.shadow_dirty_for_gpu
            };
            if need_dirty_flush {
                self.flush_dirty_shadow_sync(id)?;
            }
            let (slab_off, src_base) = {
                let buf = self
                    .buffers
                    .get(&id)
                    .ok_or_else(|| format!("unknown native buffer {}", id.raw()))?;
                let is_vram = buf.is_vram;
                let base_va = buf.base_va;
                let (backing, eff_off) = match &buf.backing {
                    BufferBacking::Shared { key, rel_offset } => {
                        let shared = self
                            .shared_buffer_backings
                            .get(key)
                            .ok_or("shared buffer backing missing")?;
                        (&shared.backing, *rel_offset + offset)
                    }
                    other => (other, offset),
                };
                match backing {
                    BufferBacking::Dedicated { mapped, bo } => {
                        let eff_start = usize::try_from(eff_off).map_err(|_| "buffer offset overflow")?;
                        if let Some(m) = mapped.as_ref() {
                            let mut out = vec![0u8; len];
                            if !m.copy_out(eff_start, &mut out) {
                                return Err("native buffer read past its mapping".into());
                            }
                            return Ok(out);
                        }
                        if !is_vram {
                            let mut out = vec![0u8; len];
                            bo.read(eff_off, &mut out)
                                .map_err(|e| format!("bo.read failed: {e}"))?;
                            return Ok(out);
                        }
                        (None, base_va)
                    }
                    BufferBacking::StagingSlab { offset: slab_off, .. } => {
                        (Some((false, *slab_off + (eff_off - offset))), base_va)
                    }
                    BufferBacking::LargeStagingSlab { offset: slab_off, .. } => {
                        (Some((true, *slab_off + (eff_off - offset))), base_va)
                    }
                    BufferBacking::VramSlab { .. } | BufferBacking::LargeVramSlab { .. } => {
                        (None, base_va)
                    }
                    BufferBacking::Shared { .. } => {
                        return Err("nested shared buffer backing".into());
                    }
                }
            };
            if let Some((is_large, slab_base)) = slab_off {
                let s_off = slab_base
                    .checked_add(offset)
                    .ok_or("staging slab read offset overflow")?;
                let slab = self
                    .staging_slab_ref(is_large)
                    .ok_or("staging_slab missing for StagingSlab buffer")?;
                let mut out = vec![0u8; len];
                if let Some(m) = slab.mapped.as_ref() {
                    let s_idx = usize::try_from(s_off).map_err(|_| "staging slab offset overflow")?;
                    if !m.copy_out(s_idx, &mut out) {
                        return Err("staging slab read out of range".into());
                    }
                    return Ok(out);
                }
                slab.bo
                    .read(s_off, &mut out)
                    .map_err(|e| format!("staging_slab bo.read failed: {e}"))?;
                return Ok(out);
            }
            let src_va = src_base
                .checked_add(offset)
                .ok_or("vram buffer read VA overflow")?;
            let xfer_va = self.ensure_xfer_bo()?;
            let max_chunk = XFER_BO_BYTES as usize;
            let mut out = vec![0u8; len];
            let mut done = 0usize;
            while done < len {
                let chunk = (len - done).min(max_chunk);
                let mut copy_blob = Blob::compute();
                copy_blob.acquire_all();
                copy_blob.dma_copy(xfer_va, src_va + done as u64, chunk as u64);
                copy_blob.wb_l2();
                copy_blob.pad(8);
                self.submit_ib(&copy_blob.dw, ENGINE_COMPUTE, false)?;
                let (mapped, bo) = self.xfer_bo.as_ref().expect("xfer_bo initialized");
                if let Some(m) = mapped.as_ref() {
                    out[done..done + chunk].copy_from_slice(&m.as_slice()[..chunk]);
                } else {
                    bo.read(0, &mut out[done..done + chunk])
                        .map_err(|e| format!("xfer_bo read failed: {e}"))?;
                }
                done += chunk;
            }
            Ok(out)
        }

        fn write_target_subrect(
            &mut self,
            id: ResourceId,
            dst_x: u32,
            dst_y: u32,
            w: u32,
            h: u32,
            src_row_pitch: u32,
            pixels: &[u8],
        ) -> Result<(), String> {
            self.write_target_subresource_rect(id, 0, 0, dst_x, dst_y, w, h, src_row_pitch, pixels)
        }

        #[allow(clippy::too_many_arguments)]
        fn write_target_subresource_rect(
            &mut self,
            id: ResourceId,
            mip_level: u32,
            array_layer: u32,
            dst_x: u32,
            dst_y: u32,
            w: u32,
            h: u32,
            src_row_pitch: u32,
            pixels: &[u8],
        ) -> Result<(), String> {
            let tiled_plane = {
                let t = self
                    .targets
                    .get(&id)
                    .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
                if t.samples != 1 {
                    return Err(format!(
                        "linear host upload on {}-sample MSAA target {} is unsupported",
                        t.samples,
                        id.raw()
                    ));
                }
                if t.tiled_64kb || t.dcc {
                    let Some((fmt, bpp)) = tiled_plane_desc_format(t.kind) else {
                        return Err(format!(
                            "tiled host upload on target {} format {:?} is unsupported",
                            id.raw(),
                            t.kind
                        ));
                    };
                    if mip_level >= t.mip_levels {
                        return Err(format!("mip_level {mip_level} >= mip_levels {}", t.mip_levels));
                    }
                    if array_layer >= t.array_layers {
                        return Err(format!(
                            "array_layer {array_layer} >= array_layers {}",
                            t.array_layers
                        ));
                    }
                    let (layer_va, base_layer, layers, surface_bytes) = t.layer_view(array_layer)?;
                    let (mip_w, mip_h) = t.mip_extent(mip_level)?;
                    Some((layer_va, t.width, t.height, fmt, bpp, surface_bytes, t.dcc, t.sw_mode, (mip_level, t.mip_levels.max(1), base_layer, layers), (mip_w, mip_h)))
                } else {
                    None
                }
            };
            if let Some((layer_va, t_w, t_h, fmt, bpp, surface_bytes, dcc, sw_mode, mip, (mip_w, mip_h))) = tiled_plane {
                if dst_x.checked_add(w).is_none_or(|e| e > mip_w)
                    || dst_y.checked_add(h).is_none_or(|e| e > mip_h)
                {
                    return Err("target write subrect out of bounds".into());
                }
                if w == 0 || h == 0 {
                    return Ok(());
                }
                let row_bytes = (w as usize)
                    .checked_mul(bpp as usize)
                    .ok_or("tiled target write row bytes overflow")?;
                let src_stride = if src_row_pitch == 0 {
                    row_bytes
                } else {
                    let s = src_row_pitch as usize;
                    if s < row_bytes {
                        return Err("source row pitch smaller than row bytes".into());
                    }
                    s
                };
                let need = (h as usize - 1)
                    .checked_mul(src_stride)
                    .and_then(|n| n.checked_add(row_bytes))
                    .ok_or("source pixel size overflow")?;
                if pixels.len() < need {
                    return Err(format!(
                        "target pixel upload too short ({} < {need})",
                        pixels.len()
                    ));
                }
                let mut tight = Vec::with_capacity(row_bytes * h as usize);
                for row in 0..h as usize {
                    let s0 = row * src_stride;
                    tight.extend_from_slice(&pixels[s0..s0 + row_bytes]);
                }
                return self.gpu_retile_write_tiled(
                    layer_va,
                    t_w,
                    t_h,
                    fmt,
                    bpp,
                    surface_bytes,
                    dcc,
                    sw_mode,
                    mip,
                    dst_x,
                    dst_y,
                    w,
                    h,
                    &tight,
                );
            }
            let t = self
                .targets
                .get_mut(&id)
                .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
            let (sub_off, dst_pitch_u32, mip_w, mip_h) = image_subresource_offset(
                &t.layout,
                mip_level,
                array_layer,
                t.depth.max(t.array_layers),
            )?;
            let base_off = t
                .va_offset
                .checked_add(sub_off)
                .ok_or("target write base offset overflow")?;
            if dst_x.checked_add(w).is_none_or(|e| e > mip_w)
                || dst_y.checked_add(h).is_none_or(|e| e > mip_h)
            {
                return Err("target write subrect out of bounds".into());
            }
            if w == 0 || h == 0 {
                return Ok(());
            }
            let (blk_w, blk_h) = t.kind.block_extent();
            let blk_bytes = t.kind.block_bytes();
            if (blk_w > 1 || blk_h > 1)
                && (dst_x % blk_w != 0
                    || dst_y % blk_h != 0
                    || (w % blk_w != 0 && dst_x + w != mip_w)
                    || (h % blk_h != 0 && dst_y + h != mip_h))
            {
                return Err("BC target write offset/extent must be block-aligned".into());
            }
            let w_blocks = w.div_ceil(blk_w);
            let h_blocks = h.div_ceil(blk_h);
            let row_bytes = (w_blocks as usize)
                .checked_mul(blk_bytes as usize)
                .ok_or("target row bytes overflow")?;
            let src_stride = if src_row_pitch == 0 {
                row_bytes
            } else {
                let s = src_row_pitch as usize;
                if s < row_bytes {
                    return Err("source row pitch smaller than row bytes".into());
                }
                s
            };
            let need = (h_blocks as usize - 1)
                .checked_mul(src_stride)
                .and_then(|n| n.checked_add(row_bytes))
                .ok_or("source pixel size overflow")?;
            if pixels.len() < need {
                return Err(format!(
                    "target pixel upload too short ({} < {need})",
                    pixels.len()
                ));
            }
            let dst_pitch = dst_pitch_u32 as u64;
            let dst_x_off = u64::from(dst_x / blk_w) * u64::from(blk_bytes);
            let dst_y_blk = u64::from(dst_y / blk_h);
            let mut guard = t
                .storage
                .lock()
                .map_err(|_| "target storage mutex poisoned".to_string())?;
            let stor = &mut *guard;
            if let Some(m) = stor.mapped.as_mut() {
                let dst = m.as_mut_slice();
                for row in 0..h_blocks as usize {
                    let s0 = row * src_stride;
                    let d0 = base_off
                        .checked_add((dst_y_blk + row as u64) * dst_pitch + dst_x_off)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or("target write offset overflow")?;
                    checked_mapped_write(dst, d0, &pixels[s0..s0 + row_bytes], "target write")?;
                }
            } else {
                for row in 0..h_blocks as usize {
                    let s0 = row * src_stride;
                    let d0 = base_off
                        .checked_add((dst_y_blk + row as u64) * dst_pitch + dst_x_off)
                        .ok_or("target bo.write offset overflow")?;
                    stor.bo.write(d0, &pixels[s0..s0 + row_bytes])
                        .map_err(|e| format!("target bo.write failed: {e}"))?;
                }
            }
            Ok(())
        }

        fn read_target_subrect(
            &mut self,
            id: ResourceId,
            src_x: u32,
            src_y: u32,
            w: u32,
            h: u32,
        ) -> Result<(u32, Vec<u8>), String> {
            self.read_target_subresource_rect(id, 0, 0, src_x, src_y, w, h)
        }

        fn read_target_subresource_rect(
            &mut self,
            id: ResourceId,
            mip_level: u32,
            array_layer: u32,
            src_x: u32,
            src_y: u32,
            w: u32,
            h: u32,
        ) -> Result<(u32, Vec<u8>), String> {
            let tiled_plane = {
                let t = self
                    .targets
                    .get(&id)
                    .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
                if t.samples != 1 {
                    return Err(format!(
                        "linear host readback on {}-sample MSAA target {} is unsupported",
                        t.samples,
                        id.raw()
                    ));
                }
                if t.tiled_64kb || t.dcc {
                    let Some((fmt, bpp)) = tiled_plane_desc_format(t.kind) else {
                        return Err(format!(
                            "tiled host readback on target {} format {:?} is unsupported",
                            id.raw(),
                            t.kind
                        ));
                    };
                    if mip_level >= t.mip_levels {
                        return Err(format!("mip_level {mip_level} >= mip_levels {}", t.mip_levels));
                    }
                    if array_layer >= t.array_layers {
                        return Err(format!(
                            "array_layer {array_layer} >= array_layers {}",
                            t.array_layers
                        ));
                    }
                    let (layer_va, base_layer, layers, surface_bytes) = t.layer_view(array_layer)?;
                    let (mip_w, mip_h) = t.mip_extent(mip_level)?;
                    Some((layer_va, t.width, t.height, fmt, bpp, surface_bytes, t.dcc, t.sw_mode, (mip_level, t.mip_levels.max(1), base_layer, layers), (mip_w, mip_h)))
                } else {
                    None
                }
            };
            if let Some((layer_va, t_w, t_h, fmt, bpp, surface_bytes, dcc, sw_mode, mip, (mip_w, mip_h))) = tiled_plane {
                if src_x.checked_add(w).is_none_or(|e| e > mip_w)
                    || src_y.checked_add(h).is_none_or(|e| e > mip_h)
                {
                    return Err("target read subrect out of bounds".into());
                }
                if w == 0 || h == 0 {
                    return Ok((bpp, Vec::new()));
                }
                let out = self.gpu_detile_read_tiled(
                    layer_va,
                    t_w,
                    t_h,
                    fmt,
                    bpp,
                    surface_bytes,
                    dcc,
                    sw_mode,
                    mip,
                    src_x,
                    src_y,
                    w,
                    h,
                )?;
                return Ok((bpp, out));
            }
            let t = self
                .targets
                .get(&id)
                .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
            let (sub_off, src_pitch_u32, mip_w, mip_h) = image_subresource_offset(
                &t.layout,
                mip_level,
                array_layer,
                t.depth.max(t.array_layers),
            )?;
            let base_off = t
                .va_offset
                .checked_add(sub_off)
                .ok_or("target read base offset overflow")?;
            if src_x.checked_add(w).is_none_or(|e| e > mip_w)
                || src_y.checked_add(h).is_none_or(|e| e > mip_h)
            {
                return Err("target read subrect out of bounds".into());
            }
            let (blk_w, blk_h) = t.kind.block_extent();
            let blk_bytes = t.kind.block_bytes();
            if (blk_w > 1 || blk_h > 1)
                && (src_x % blk_w != 0
                    || src_y % blk_h != 0
                    || (w % blk_w != 0 && src_x + w != mip_w)
                    || (h % blk_h != 0 && src_y + h != mip_h))
            {
                return Err("BC target read offset/extent must be block-aligned".into());
            }
            let w_blocks = w.div_ceil(blk_w);
            let h_blocks = h.div_ceil(blk_h);
            let row_bytes = (w_blocks as usize)
                .checked_mul(blk_bytes as usize)
                .ok_or("target read row bytes overflow")?;
            let total = row_bytes
                .checked_mul(h_blocks as usize)
                .ok_or("target read buffer overflow")?;
            let mut out = vec![0u8; total];
            if w == 0 || h == 0 {
                return Ok((blk_bytes, out));
            }
            let src_pitch = src_pitch_u32 as u64;
            let src_x_off = u64::from(src_x / blk_w) * u64::from(blk_bytes);
            let src_y_blk = u64::from(src_y / blk_h);
            let guard = t
                .storage
                .lock()
                .map_err(|_| "target storage mutex poisoned".to_string())?;
            if let Some(m) = guard.mapped.as_ref() {
                let src = m.as_slice();
                for row in 0..h_blocks as usize {
                    let s0 = base_off
                        .checked_add((src_y_blk + row as u64) * src_pitch + src_x_off)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or("target read offset overflow")?;
                    let d0 = row * row_bytes;
                    checked_mapped_read(src, s0, &mut out[d0..d0 + row_bytes], "target read")?;
                }
            } else {
                for row in 0..h_blocks as usize {
                    let s0 = base_off
                        .checked_add((src_y_blk + row as u64) * src_pitch + src_x_off)
                        .ok_or("target bo.read offset overflow")?;
                    let d0 = row * row_bytes;
                    guard.bo.read(s0, &mut out[d0..d0 + row_bytes])
                        .map_err(|e| format!("target bo.read failed: {e}"))?;
                }
            }
            Ok((blk_bytes, out))
        }

        #[allow(clippy::too_many_arguments)]
        fn fill_target_subresource_rect_bytes(
            &mut self,
            id: ResourceId,
            mip_level: u32,
            array_layer: u32,
            x: u32,
            y: u32,
            w: u32,
            h: u32,
            pixel: &[u8],
        ) -> Result<(), String> {
            if w == 0 || h == 0 {
                return Ok(());
            }
            let tiled_plane = {
                let t = self
                    .targets
                    .get(&id)
                    .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
                if t.samples != 1 {
                    return Err(format!(
                        "partial subresource clear on {}-sample MSAA target {} is unsupported",
                        t.samples,
                        id.raw()
                    ));
                }
                if t.tiled_64kb || t.dcc {
                    let Some((_, bpp)) = tiled_plane_desc_format(t.kind) else {
                        return Err(format!(
                            "tiled subresource clear on target {} format {:?} is unsupported",
                            id.raw(),
                            t.kind
                        ));
                    };
                    if mip_level >= t.mip_levels {
                        return Err(format!("mip_level {mip_level} >= mip_levels {}", t.mip_levels));
                    }
                    if array_layer >= t.array_layers {
                        return Err(format!(
                            "array_layer {array_layer} >= array_layers {}",
                            t.array_layers
                        ));
                    }
                    let layer_off = u64::from(array_layer)
                        .checked_mul(t.layout.one_layer_bytes)
                        .ok_or("tiled target clear layer offset overflow")?;
                    let layer_va = t
                        .gpu_va()
                        .checked_add(layer_off)
                        .ok_or("tiled target clear layer VA overflow")?;
                    let (mip_w, mip_h) = t.mip_extent(mip_level)?;
                    Some((layer_va, mip_w, mip_h, bpp, t.layout.one_layer_bytes, t.dcc, t.mip_levels))
                } else {
                    None
                }
            };
            if let Some((layer_va, t_w, t_h, bpp, layer_bytes, dcc, mip_levels)) = tiled_plane {
                if pixel.len() != bpp as usize {
                    return Err("clear pixel byte size mismatch".into());
                }
                if x.checked_add(w).is_none_or(|e| e > t_w)
                    || y.checked_add(h).is_none_or(|e| e > t_h)
                {
                    return Err("clear rect out of bounds".into());
                }
                // A fill of the layer's bytes covers every mip: only for a
                // whole one-mip image.
                if !dcc && x == 0 && y == 0 && w == t_w && h == t_h && mip_levels <= 1 {
                    let uniform_word = match bpp {
                        8 if pixel[..4] == pixel[4..8] => {
                            Some(u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]))
                        }
                        8 => None,
                        4 => Some(u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]])),
                        2 => Some(u32::from_le_bytes([pixel[0], pixel[1], pixel[0], pixel[1]])),
                        1 => Some(u32::from_le_bytes([pixel[0]; 4])),
                        _ => return Err("unsupported tiled clear bpp".into()),
                    };
                    if let Some(word) = uniform_word {
                        let mut blob = Blob::compute();
                        blob.acquire_all();
                        blob.dma_fill(layer_va, layer_bytes, word);
                        blob.acquire_all();
                        blob.pad(8);
                        return self.submit_ib(&blob.dw, ENGINE_COMPUTE, false);
                    }
                }
                let count = (w as usize)
                    .checked_mul(h as usize)
                    .ok_or("tiled clear pixel count overflow")?;
                let mut rect = Vec::with_capacity(count * pixel.len());
                for _ in 0..count {
                    rect.extend_from_slice(pixel);
                }
                return self.write_target_subresource_rect(
                    id, mip_level, array_layer, x, y, w, h, 0, &rect,
                );
            }
            let t = self
                .targets
                .get_mut(&id)
                .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
            let (sub_off, pitch_u32, mw, mh) = image_subresource_offset(
                &t.layout,
                mip_level,
                array_layer,
                t.depth.max(t.array_layers),
            )?;
            if x.checked_add(w).is_none_or(|e| e > mw)
                || y.checked_add(h).is_none_or(|e| e > mh)
            {
                return Err("clear rect out of bounds".into());
            }
            let bpp = t.kind.bytes_per_pixel() as usize;
            if pixel.len() != bpp {
                return Err("clear pixel byte size mismatch".into());
            }
            let mut row_buf = Vec::with_capacity((w as usize) * bpp);
            for _ in 0..w {
                row_buf.extend_from_slice(pixel);
            }
            let base_off = t
                .va_offset
                .checked_add(sub_off)
                .ok_or("subresource clear base offset overflow")?;
            let pitch = pitch_u32 as usize;
            let x_off = (x as usize) * bpp;
            let mut guard = t
                .storage
                .lock()
                .map_err(|_| "target storage mutex poisoned".to_string())?;
            let stor = &mut *guard;
            if let Some(m) = stor.mapped.as_mut() {
                let base = usize::try_from(base_off).map_err(|_| "target va_offset overflow")?;
                let dst = m.as_mut_slice();
                for row in 0..h as usize {
                    let row_off = (y as usize + row)
                        .checked_mul(pitch)
                        .and_then(|v| v.checked_add(x_off))
                        .ok_or("subresource clear row offset overflow")?;
                    let d0 = base
                        .checked_add(row_off)
                        .ok_or("subresource clear offset overflow")?;
                    checked_mapped_write(dst, d0, &row_buf, "subresource clear")?;
                }
            } else {
                for row in 0..h as usize {
                    let d0 = base_off + ((y as u64) + row as u64) * (pitch as u64) + x_off as u64;
                    stor.bo.write(d0, &row_buf)
                        .map_err(|e| format!("target clear write failed: {e}"))?;
                }
            }
            Ok(())
        }

        fn fill_target_rect_bytes(
            &mut self,
            id: ResourceId,
            x: u32,
            y: u32,
            w: u32,
            h: u32,
            pixel: &[u8],
        ) -> Result<(), String> {
            self.fill_target_layer_rect_bytes(id, 0, x, y, w, h, pixel)
        }

        fn fill_target_layer_rect_bytes(
            &mut self,
            id: ResourceId,
            array_layer: u32,
            x: u32,
            y: u32,
            w: u32,
            h: u32,
            pixel: &[u8],
        ) -> Result<(), String> {
            let route_tiled = {
                let t = self
                    .targets
                    .get(&id)
                    .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
                if array_layer >= t.array_layers {
                    return Err(format!(
                        "clear array_layer {array_layer} >= array_layers {}",
                        t.array_layers
                    ));
                }
                if x.checked_add(w).is_none_or(|e| e > t.width)
                    || y.checked_add(h).is_none_or(|e| e > t.height)
                {
                    return Err("clear rect out of bounds".into());
                }
                if w == 0 || h == 0 {
                    return Ok(());
                }
                let bpp = t.kind.bytes_per_pixel() as usize;
                if pixel.len() != bpp {
                    return Err("clear pixel byte size mismatch".into());
                }
                t.tiled_64kb && t.samples == 1 && tiled_plane_desc_format(t.kind).is_some()
            };
            if route_tiled {
                return self.fill_target_subresource_rect_bytes(
                    id,
                    0,
                    array_layer,
                    x,
                    y,
                    w,
                    h,
                    pixel,
                );
            }
            let t = self
                .targets
                .get_mut(&id)
                .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
            let bpp = t.kind.bytes_per_pixel() as usize;
            let mut row_buf = Vec::with_capacity((w as usize) * bpp);
            for _ in 0..w {
                row_buf.extend_from_slice(pixel);
            }
            let layer_off = if array_layer == 0 {
                0u64
            } else {
                u64::from(array_layer)
                    .checked_mul(t.layout.one_layer_bytes)
                    .ok_or("target clear layer offset overflow")?
            };
            let target_va_off = t
                .va_offset
                .checked_add(layer_off)
                .ok_or("target clear va_offset overflow")?;
            if ((matches!(t.kind, DirectImageKind::DepthStencil { .. }) && t.tiled_64kb) || t.samples == 4)
                && x == 0
                && y == 0
                && w == t.width
                && h == t.height
            {
                let layer_bytes = t.layout.one_layer_bytes;
                let total = usize::try_from(layer_bytes)
                    .map_err(|_| "depth/stencil fill size overflow")?;
                let base_off = usize::try_from(target_va_off)
                    .map_err(|_| "depth/stencil va_offset overflow")?;
                let end_off = base_off
                    .checked_add(total)
                    .ok_or("depth/stencil clear end offset overflow")?;
                let mut fill_chunk = Vec::with_capacity(4096);
                while fill_chunk.len() + bpp <= 4096 {
                    fill_chunk.extend_from_slice(pixel);
                }
                let mut guard = t
                    .storage
                    .lock()
                    .map_err(|_| "target storage mutex poisoned".to_string())?;
                let stor = &mut *guard;
                if let Some(m) = stor.mapped.as_mut() {
                    let dst = m
                        .as_mut_slice()
                        .get_mut(base_off..end_off)
                        .ok_or("depth/stencil clear exceeds mapped backing")?;
                    for px in dst.chunks_exact_mut(bpp) {
                        px.copy_from_slice(pixel);
                    }
                } else {
                    let mut written = 0u64;
                    while written < layer_bytes {
                        let rem = (layer_bytes - written) as usize;
                        let n = rem.min(fill_chunk.len());
                        let aligned_n = (n / bpp) * bpp;
                        stor.bo.write(target_va_off + written, &fill_chunk[..aligned_n])
                            .map_err(|e| format!("depth/stencil clear write failed: {e}"))?;
                        written += aligned_n as u64;
                    }
                }
                return Ok(());
            }
            if t.samples == 4 {
                return Err("partial clear on 4x MSAA SW_64KB_2D target is unsupported".into());
            }
            let pitch = t.pitch_bytes as usize;
            let x_off = (x as usize) * bpp;
            let mut guard = t
                .storage
                .lock()
                .map_err(|_| "target storage mutex poisoned".to_string())?;
            let stor = &mut *guard;
            if let Some(m) = stor.mapped.as_mut() {
                let base = usize::try_from(target_va_off)
                    .map_err(|_| "target va_offset overflow")?;
                let dst = m.as_mut_slice();
                for row in 0..h as usize {
                    let row_off = (y as usize + row)
                        .checked_mul(pitch)
                        .and_then(|v| v.checked_add(x_off))
                        .ok_or("target clear row offset overflow")?;
                    let d0 = base
                        .checked_add(row_off)
                        .ok_or("target clear offset overflow")?;
                    checked_mapped_write(dst, d0, &row_buf, "target clear")?;
                }
            } else {
                for row in 0..h as usize {
                    let d0 = target_va_off
                        + ((y as u64) + row as u64) * (pitch as u64)
                        + x_off as u64;
                    stor.bo.write(d0, &row_buf)
                        .map_err(|e| format!("target clear write failed: {e}"))?;
                }
            }
            Ok(())
        }

        fn fill_stencil_layer_rect(
            &mut self,
            id: ResourceId,
            array_layer: u32,
            x: u32,
            y: u32,
            w: u32,
            h: u32,
            stencil: u8,
        ) -> Result<(), String> {
            let info = {
                let t = self
                    .targets
                    .get(&id)
                    .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
                if array_layer >= t.array_layers {
                    return Err(format!(
                        "stencil clear array_layer {array_layer} >= array_layers {}",
                        t.array_layers
                    ));
                }
                if x.checked_add(w).is_none_or(|e| e > t.width)
                    || y.checked_add(h).is_none_or(|e| e > t.height)
                {
                    return Err("stencil clear rect out of bounds".into());
                }
                let Some(base_sva) = t.stencil_gpu_va() else {
                    return Ok(());
                };
                if w == 0 || h == 0 {
                    return Ok(());
                }
                let (layer_off, layer_bytes) = stencil_layer_offset(
                    t.stencil_one_layer_bytes,
                    t.stencil_bytes,
                    array_layer,
                    t.array_layers,
                )?;
                let layer_sva = base_sva
                    .checked_add(layer_off)
                    .ok_or("stencil layer VA overflow")?;
                (layer_sva, layer_bytes, t.width, t.height, t.samples)
            };
            let (layer_sva, layer_bytes, t_w, t_h, samples) = info;
            if x == 0 && y == 0 && w == t_w && h == t_h && layer_bytes >= 4 && layer_bytes % 4 == 0 {
                let word = u32::from_le_bytes([stencil; 4]);
                let mut blob = Blob::compute();
                blob.acquire_all();
                blob.dma_fill(layer_sva, layer_bytes, word);
                blob.acquire_all();
                blob.pad(8);
                return self.submit_ib(&blob.dw, ENGINE_COMPUTE, false);
            }
            if samples == 4 {
                return Err("partial stencil clear on 4x MSAA SW_64KB_2D target is unsupported".into());
            }
            let count = (w as usize)
                .checked_mul(h as usize)
                .ok_or("stencil partial clear size overflow")?;
            let tight = vec![stencil; count];
            self.gpu_retile_write_tiled(
                layer_sva,
                t_w,
                t_h,
                CmdImageFormat::R8Uint,
                1,
                layer_bytes,
                false,
                SW_MODE_64KB_2D,
                (0, 1, 0, 1),
                x,
                y,
                w,
                h,
                &tight,
            )
        }

        fn read_stencil_layer_rect(
            &mut self,
            id: ResourceId,
            array_layer: u32,
            x: u32,
            y: u32,
            w: u32,
            h: u32,
        ) -> Result<Vec<u8>, String> {
            let (layer_sva, layer_bytes, t_w, t_h) = {
                let t = self
                    .targets
                    .get(&id)
                    .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
                if t.samples != 1 {
                    return Err(format!(
                        "stencil readback on {}-sample MSAA target {} is unsupported",
                        t.samples,
                        id.raw()
                    ));
                }
                if array_layer >= t.array_layers {
                    return Err(format!(
                        "stencil read array_layer {array_layer} >= array_layers {}",
                        t.array_layers
                    ));
                }
                if x.checked_add(w).is_none_or(|e| e > t.width)
                    || y.checked_add(h).is_none_or(|e| e > t.height)
                {
                    return Err("stencil read subrect out of bounds".into());
                }
                if w == 0 || h == 0 {
                    return Ok(Vec::new());
                }
                let Some(base_sva) = t.stencil_gpu_va() else {
                    return Err(format!("target {} has no stencil backing", id.raw()));
                };
                let (layer_off, layer_bytes) = stencil_layer_offset(
                    t.stencil_one_layer_bytes,
                    t.stencil_bytes,
                    array_layer,
                    t.array_layers,
                )?;
                let layer_sva = base_sva
                    .checked_add(layer_off)
                    .ok_or("stencil layer VA overflow")?;
                (layer_sva, layer_bytes, t.width, t.height)
            };
            self.gpu_detile_read_tiled(
                layer_sva,
                t_w,
                t_h,
                CmdImageFormat::R8Uint,
                1,
                layer_bytes,
                false,
                SW_MODE_64KB_2D,
                (0, 1, 0, 1),
                x,
                y,
                w,
                h,
            )
        }

        #[allow(clippy::too_many_arguments)]
        fn write_stencil_layer_rect(
            &mut self,
            id: ResourceId,
            array_layer: u32,
            x: u32,
            y: u32,
            w: u32,
            h: u32,
            src_row_pitch: usize,
            data: &[u8],
        ) -> Result<(), String> {
            let (layer_sva, layer_bytes, t_w, t_h) = {
                let t = self
                    .targets
                    .get(&id)
                    .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
                if t.samples != 1 {
                    return Err(format!(
                        "stencil upload on {}-sample MSAA target {} is unsupported",
                        t.samples,
                        id.raw()
                    ));
                }
                if array_layer >= t.array_layers {
                    return Err(format!(
                        "stencil write array_layer {array_layer} >= array_layers {}",
                        t.array_layers
                    ));
                }
                if x.checked_add(w).is_none_or(|e| e > t.width)
                    || y.checked_add(h).is_none_or(|e| e > t.height)
                {
                    return Err("stencil write subrect out of bounds".into());
                }
                if w == 0 || h == 0 {
                    return Ok(());
                }
                let Some(base_sva) = t.stencil_gpu_va() else {
                    return Err(format!("target {} has no stencil backing", id.raw()));
                };
                let (layer_off, layer_bytes) = stencil_layer_offset(
                    t.stencil_one_layer_bytes,
                    t.stencil_bytes,
                    array_layer,
                    t.array_layers,
                )?;
                let layer_sva = base_sva
                    .checked_add(layer_off)
                    .ok_or("stencil layer VA overflow")?;
                (layer_sva, layer_bytes, t.width, t.height)
            };
            let row_bytes = w as usize;
            if src_row_pitch < row_bytes {
                return Err("stencil write src_row_pitch < width".into());
            }
            let min_src = (h as usize - 1)
                .checked_mul(src_row_pitch)
                .and_then(|v| v.checked_add(row_bytes))
                .ok_or("stencil write src span overflow")?;
            if data.len() < min_src {
                return Err("stencil write source shorter than declared region".into());
            }
            let mut tight = Vec::with_capacity(row_bytes * h as usize);
            for row in 0..h as usize {
                let s0 = row * src_row_pitch;
                tight.extend_from_slice(&data[s0..s0 + row_bytes]);
            }
            self.gpu_retile_write_tiled(
                layer_sva,
                t_w,
                t_h,
                CmdImageFormat::R8Uint,
                1,
                layer_bytes,
                false,
                SW_MODE_64KB_2D,
                (0, 1, 0, 1),
                x,
                y,
                w,
                h,
                &tight,
            )
        }

        fn fill_target_subresource_bytes(
            &mut self,
            id: ResourceId,
            mip_level: u32,
            array_layer: u32,
            pixel: &[u8],
        ) -> Result<(), String> {
            let t = self
                .targets
                .get_mut(&id)
                .ok_or_else(|| format!("unknown native target {}", id.raw()))?;
            if t.samples != 1 {
                return Err(format!(
                    "subresource CPU fill on {}-sample MSAA target {} is unsupported",
                    t.samples,
                    id.raw()
                ));
            }
            if t.tiled_64kb {
                return Err(format!("subresource CPU fill on tiled target {}: its texels are swizzled", id.raw()));
            }
            let (sub_off, dst_pitch_u32, mip_w, mip_h) = image_subresource_offset(
                &t.layout,
                mip_level,
                array_layer,
                t.depth.max(t.array_layers),
            )?;
            let bpp = t.kind.bytes_per_pixel() as usize;
            if pixel.len() != bpp {
                return Err("clear pixel byte size mismatch".into());
            }
            if mip_w == 0 || mip_h == 0 {
                return Ok(());
            }
            let row_bytes = (mip_w as usize)
                .checked_mul(bpp)
                .ok_or("subresource clear row bytes overflow")?;
            let mut row_buf = Vec::with_capacity(row_bytes);
            for _ in 0..mip_w {
                row_buf.extend_from_slice(pixel);
            }
            let base_off = t
                .va_offset
                .checked_add(sub_off)
                .ok_or("subresource clear base offset overflow")?;
            let pitch = u64::from(dst_pitch_u32);
            let mut guard = t
                .storage
                .lock()
                .map_err(|_| "target storage mutex poisoned".to_string())?;
            let stor = &mut *guard;
            if let Some(m) = stor.mapped.as_mut() {
                let dst = m.as_mut_slice();
                for row in 0..mip_h as u64 {
                    let d0 = base_off
                        .checked_add(row * pitch)
                        .and_then(|v| usize::try_from(v).ok())
                        .ok_or("subresource clear mapped offset overflow")?;
                    let d1 = d0
                        .checked_add(row_bytes)
                        .ok_or("subresource clear mapped end offset overflow")?;
                    let slice = dst
                        .get_mut(d0..d1)
                        .ok_or("subresource clear exceeds mapped backing")?;
                    slice.copy_from_slice(&row_buf);
                }
            } else {
                for row in 0..mip_h as u64 {
                    let d0 = base_off
                        .checked_add(row * pitch)
                        .ok_or("subresource clear bo.write offset overflow")?;
                    stor.bo.write(d0, &row_buf)
                        .map_err(|e| format!("subresource clear bo.write failed: {e}"))?;
                }
            }
            Ok(())
        }

        fn target_lookup(&self, id: u32) -> Result<ImageDescSource, String> {
            Self::target_lookup_fields(&self.targets, &self.image_views, id)
        }

        fn target_lookup_fields(
            targets: &HashMap<ResourceId, DirectTarget>,
            image_views: &HashMap<ResourceId, ImageViewRecord>,
            id: u32,
        ) -> Result<ImageDescSource, String> {
            let rid = ResourceId(id);
            if let Some(view) = image_views.get(&rid) {
                let t = targets
                    .get(&view.image_id)
                    .ok_or_else(|| format!("image view {id} references missing image {}", view.image_id.raw()))?;
                let kind = if view.format != 0 {
                    vk_format_to_image_kind(view.format)?
                } else {
                    t.kind
                };
                if !kind.view_fits_image(t.kind) {
                    return Err(format!(
                        "image view {id} format bpp mismatches backing image {}",
                        view.image_id.raw()
                    ));
                }
                let last_level = view
                    .base_mip_level
                    .checked_add(view.level_count.saturating_sub(1))
                    .filter(|&l| l < t.mip_levels && view.level_count >= 1)
                    .ok_or_else(|| format!("image view {id} mip range out of bounds"))?;
                if view.layer_count == 0
                    || view
                        .base_array_layer
                        .checked_add(view.layer_count)
                        .is_none_or(|e| e > t.array_layers)
                {
                    return Err(format!("image view {id} array layer range out of bounds"));
                }
                if let DirectImageKind::DepthStencil { has_stencil, .. } = kind {
                    if view.aspect_mask == 4 {
                        if !has_stencil {
                            return Err(format!(
                                "image view {id} stencil aspect requested for non-stencil image"
                            ));
                        }
                        let base_sva = t
                            .stencil_gpu_va()
                            .ok_or_else(|| format!("image view {id} missing stencil backing"))?;
                        let swizzle_override = crate::tier3_rdna4::direct_wave_a::compose_view_swizzle(
                            CmdImageFormat::R8Uint,
                            view.components,
                        );
                        if t.samples == 4 {
                            if view.view_type != WireImageViewType::Tex2D {
                                return Err(format!("4x MSAA image view {id} must be Tex2D"));
                            }
                            return Ok(ImageDescSource {
                                va: base_sva,
                                width: t.width,
                                height: t.height,
                                pitch_bytes: 0,
                                format: CmdImageFormat::R8Uint,
                                view_type: ImageViewType::Tex2DMsaa,
                                base_level: 0,
                                last_level: 0,
                                mip_levels: 1,
                                array_layers: 1,
                                base_array_layer: 0,
                                byte_size: Some(t.stencil_bytes),
                                allow_storage: false,
                                sw_mode: SW_MODE_64KB_2D,
                                samples: 4,
                                dcc: false,
                                swizzle_override,
                                htile_va: None,
                            });
                        }
                        let (va, view_type, array_layers, base_array_layer, slice_bytes) =
                            resolve_view_array_slice(
                                base_sva,
                                t.stencil_one_layer_bytes,
                                view.view_type,
                                view.base_array_layer,
                                view.layer_count,
                                1,
                            )?;
                        return Ok(ImageDescSource {
                            va,
                            width: t.width,
                            height: t.height,
                            pitch_bytes: 0,
                            format: CmdImageFormat::R8Uint,
                            view_type,
                            base_level: 0,
                            last_level: 0,
                            mip_levels: 1,
                            array_layers,
                            base_array_layer,
                            byte_size: Some(slice_bytes),
                            allow_storage: false,
                            sw_mode: SW_MODE_64KB_2D,
                            samples: t.samples,
                            dcc: false,
                            swizzle_override,
                            htile_va: None,
                        });
                    }
                }
                let format = super::resolve_view_desc_format(kind, view.aspect_mask)
                    .ok_or_else(|| format!("image view {id} format cannot be bound as sampled/storage image"))?;
                if t.samples == 4 {
                    if view.view_type != WireImageViewType::Tex2D {
                        return Err(format!("4x MSAA image view {id} must be Tex2D"));
                    }
                    return Ok(ImageDescSource {
                        va: t.gpu_va(),
                        width: t.width,
                        height: t.height,
                        pitch_bytes: 0,
                        format,
                        view_type: ImageViewType::Tex2DMsaa,
                        base_level: 0,
                        last_level: 0,
                        mip_levels: 1,
                        array_layers: 1,
                        base_array_layer: 0,
                        byte_size: Some(t.logical_bytes),
                        allow_storage: false,
                        sw_mode: SW_MODE_64KB_2D,
                        samples: 4,
                        dcc: t.dcc,
                        swizzle_override: crate::tier3_rdna4::direct_wave_a::compose_view_swizzle(
                            format,
                            view.components,
                        ),
                        htile_va: t.htile_va(),
                    });
                }
                if t.depth > 1 && view.view_type != WireImageViewType::Tex3D {
                    return Err(format!("3D image view {id} must use Tex3D"));
                }
                let allow_storage = matches!(
                    kind,
                    DirectImageKind::Color { .. } | DirectImageKind::StorageOnly { .. }
                );
                let (va, view_type, array_layers, base_array_layer, slice_bytes) = if t.layers_named() {
                    // A layered tiled image: its base, the view's layers
                    // named (BASE_ARRAY to the last layer), as radv makes
                    // them; the swizzle XORs the slice into the address.
                    let end = view
                        .base_array_layer
                        .checked_add(view.layer_count)
                        .filter(|&e| view.layer_count >= 1 && e <= t.array_layers)
                        .ok_or_else(|| format!("image view {id} layers past the image's {}", t.array_layers))?;
                    let view_type = match view.view_type {
                        WireImageViewType::Tex2D | WireImageViewType::Tex2DArray => ImageViewType::Tex2DArray,
                        // BASE_ARRAY counts layers: a cube may start at any.
                        WireImageViewType::Cube => ImageViewType::Cube,
                        _ => return Err(format!("image view {id} of a layered tiled image must be 2D, 2D array or cube")),
                    };
                    (t.gpu_va(), view_type, end, view.base_array_layer, t.layout.total_bytes)
                } else {
                    resolve_view_array_slice(
                        t.gpu_va(),
                        t.layout.one_layer_bytes,
                        view.view_type,
                        view.base_array_layer,
                        view.layer_count,
                        t.depth,
                    )?
                };
                let sw_mode = t.sw_mode;
                return Ok(ImageDescSource {
                    va,
                    width: t.width,
                    height: t.height,
                    pitch_bytes: if t.tiled_64kb { 0 } else { t.pitch_bytes },
                    format,
                    view_type,
                    base_level: view.base_mip_level,
                    last_level,
                    mip_levels: t.mip_levels,
                    array_layers,
                    base_array_layer,
                    byte_size: Some(slice_bytes),
                    allow_storage,
                    sw_mode,
                    samples: t.samples,
                    dcc: t.dcc,
                    swizzle_override: crate::tier3_rdna4::direct_wave_a::compose_view_swizzle(
                        format,
                        view.components,
                    ),
                    htile_va: t.htile_va(),
                });
            }
            let t = targets
                .get(&rid)
                .ok_or_else(|| format!("unknown native image {id}"))?;
            let format = t
                .kind
                .desc_format()
                .ok_or_else(|| format!("image {id} cannot be bound as sampled/storage image"))?;
            if t.samples == 4 {
                return Ok(ImageDescSource {
                    va: t.gpu_va(),
                    width: t.width,
                    height: t.height,
                    pitch_bytes: 0,
                    format,
                    view_type: ImageViewType::Tex2DMsaa,
                    base_level: 0,
                    last_level: 0,
                    mip_levels: 1,
                    array_layers: 1,
                    base_array_layer: 0,
                    byte_size: Some(t.logical_bytes),
                    allow_storage: false,
                    sw_mode: SW_MODE_64KB_2D,
                    samples: 4,
                    dcc: t.dcc,
                    swizzle_override: None,
                    htile_va: t.htile_va(),
                });
            }
            let allow_storage = matches!(
                t.kind,
                DirectImageKind::Color { .. } | DirectImageKind::StorageOnly { .. }
            );
            let (view_type, effective_layers) = if t.depth > 1 {
                (ImageViewType::Tex3D, t.depth)
            } else if t.array_layers > 1 {
                (ImageViewType::Tex2DArray, t.array_layers)
            } else {
                (ImageViewType::Tex2D, t.array_layers)
            };
            let sw_mode = t.sw_mode;
            Ok(ImageDescSource {
                va: t.gpu_va(),
                width: t.width,
                height: t.height,
                pitch_bytes: if t.tiled_64kb { 0 } else { t.pitch_bytes },
                format,
                view_type,
                base_level: 0,
                last_level: t.mip_levels.saturating_sub(1),
                mip_levels: t.mip_levels,
                array_layers: effective_layers,
                base_array_layer: 0,
                byte_size: Some(t.logical_bytes),
                allow_storage,
                sw_mode,
                samples: t.samples,
                dcc: t.dcc,
                swizzle_override: None,
                htile_va: t.htile_va(),
            })
        }

        fn sampler_lookup(&self, id: u32) -> Result<[u32; 4], String> {
            self.samplers
                .get(&ResourceId(id))
                .copied()
                .ok_or_else(|| format!("unknown native sampler {id}"))
        }

        fn accel_lookup(&self, id: u32) -> Result<AccelDescSource, String> {
            let a = self
                .accel_structs
                .get(&ResourceId(id))
                .ok_or_else(|| format!("unknown native acceleration structure {id}"))?;
            Ok(AccelDescSource {
                va: a.va,
                size_bytes: a.size,
            })
        }

        fn collect_blas_lookup(&self, exclude_as_id: ResourceId) -> Vec<(u64, BlasLookupInfo)> {
            self.accel_structs
                .iter()
                .filter_map(|(&id, a)| {
                    if id != exclude_as_id
                        && matches!(
                            a.kind,
                            AccelerationStructureKind::BottomLevel
                                | AccelerationStructureKind::Generic
                        )
                        && !a.last_built_is_tlas
                    {
                        let (root_node_ptr, aabb_min, aabb_max) = a.last_built?;
                        Some((
                            a.va,
                            BlasLookupInfo {
                                va: a.va,
                                root_node_ptr,
                                aabb_min,
                                aabb_max,
                            },
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        }

        /// How long a submission waits out the driver's EBUSY, and the
        /// pause between tries.
        const SUBMIT_BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(70);
        const SUBMIT_BUSY_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

        fn submit_ib(&mut self, dwords: &[u32], engine: u32, require_gfx: bool) -> Result<(), String> {
            if self.device_lost {
                return Err("RDNA4 direct device lost after prior GPU timeout".into());
            }
            if dwords.is_empty() {
                return Ok(());
            }
            debug_dump("ib", u64::from(engine), dwords);
            self.write_cmd_bo_dwords(dwords)?;
            let fence_val = self
                .next_fence
                .checked_add(1)
                .ok_or("direct syncobj timeline exhausted")?;
            self.next_fence = fence_val;
            let (_, cmd_bo, _) = self.cmd_bo.as_ref().expect("cmd_bo populated");
            let n_dwords = u32::try_from(dwords.len()).map_err(|_| "IB dword count overflow")?;
            // EBUSY is the driver holding this client back for a while (its
            // app or person caused a reset, or the device is recovering),
            // not a failure of this work: wait a little longer than the
            // driver's minute.
            crate::broker::wait_out_busy(Self::SUBMIT_BUSY_WAIT, Self::SUBMIT_BUSY_PAUSE, || {
                self.vm.submit_multi(
                    cmd_bo,
                    n_dwords,
                    engine,
                    require_gfx,
                    &[],
                    &[(&*self.sync, fence_val)],
                    SUBMIT_DEADLINE_NS,
                )
            })
            .map_err(|e| {
                // EUSERS: another client holds the device's one graphics
                // queue (gfx1036), which no wait here would end.
                if e.raw_os_error() == Some(libc::EUSERS) {
                    format!("vm.submit_multi failed: another client holds this GPU's graphics queue ({e})")
                } else {
                    format!("vm.submit_multi failed: {e}")
                }
            })?;
            if engine == ENGINE_GFX {
                self.gfx_unlanded = true;
            }
            if let Err(e) = self.sync.wait(fence_val, WAIT_TIMEOUT_MS) {
                self.device_lost = true;
                return Err(format!("sync.wait failed (device lost): {e}"));
            }
            if engine == ENGINE_GFX {
                self.gfx_unlanded = false;
            }
            Ok(())
        }

        fn ensure_resolve_kernel(
            &mut self,
        ) -> Result<(u64, Abi, u32, [u32; 3], u32, u32), String> {
            if self.resolve_kernel.is_none() {
                let spv = build_msaa4x_resolve_compute_spv();
                let func = compile_spirv_to_gir(&spv)?;
                let bin = compile_rdna4(&func)
                    .map_err(|e| format!("RDNA4 resolve compute compiler error: {e:?}"))?;
                let (code_bo, code_va) = self.alloc_exec_code(&bin.code)?;
                self.resolve_kernel = Some(DirectComputePipeline {
                    _code_bo: code_bo,
                    code_va,
                    abi: bin.abi,
                    vgprs: bin.vgprs.max(1),
                    local_size: bin.local_size,
                    lds_bytes: bin.lds_bytes,
                    scratch_dwords: bin.scratch_dwords,
                    uses_barrier: bin.uses_barrier,
                    wave64_safe: bin.wave64_safe,
                });
            }
            let p = self
                .resolve_kernel
                .as_ref()
                .expect("resolve_kernel initialized");
            Ok((
                p.code_va,
                p.abi.clone(),
                p.vgprs,
                p.local_size,
                p.lds_bytes,
                p.scratch_dwords,
            ))
        }

        fn ensure_resolve_uint_kernel(
            &mut self,
        ) -> Result<(u64, Abi, u32, [u32; 3], u32, u32), String> {
            if self.resolve_uint_kernel.is_none() {
                let spv = build_msaa4x_resolve_uint_compute_spv();
                self.resolve_uint_kernel = Some(self.compile_internal_compute_spv(&spv, "resolve_uint")?);
            }
            let p = self
                .resolve_uint_kernel
                .as_ref()
                .expect("resolve_uint_kernel initialized");
            Ok((
                p.code_va,
                p.abi.clone(),
                p.vgprs,
                p.local_size,
                p.lds_bytes,
                p.scratch_dwords,
            ))
        }

        fn ensure_blit_kernel(&mut self) -> Result<(u64, Abi, u32, [u32; 3], u32, u32), String> {
            if self.blit_kernel.is_none() {
                let spv = build_blit_compute_spv();
                self.blit_kernel = Some(self.compile_internal_compute_spv(&spv, "blit")?);
                log::info!("GPU blit kernel compiled: blits between float colour formats run on the GPU");
            }
            let p = self.blit_kernel.as_ref().expect("blit_kernel initialized");
            Ok((p.code_va, p.abi.clone(), p.vgprs, p.local_size, p.lds_bytes, p.scratch_dwords))
        }

        /// A one-mip, one-layer 2D descriptor of `id`'s (`mip`, `layer`)
        /// in `format`, for the GPU blit; with the mip's size.
        fn blit_image_desc(
            &self,
            id: ResourceId,
            mip: u32,
            layer: u32,
            format: CmdImageFormat,
            storage: bool,
        ) -> Result<(ImageDescSource, u32, u32), String> {
            let t = self.targets.get(&id).ok_or("Blit unknown image")?;
            if mip >= t.mip_levels || layer >= t.array_layers || t.samples != 1 || t.dcc || t.depth != 1 {
                return Err("GPU blit image subresource unsupported".into());
            }
            let (sub_off, mip_pitch, mip_w, mip_h) = image_subresource_offset(&t.layout, mip, layer, t.array_layers)?;
            let (va, w, h, pitch, level, levels, bytes, base_layer, layers) = if !t.tiled_64kb && mip > 0 {
                let va = t.gpu_va().checked_add(sub_off).ok_or("Blit mip VA overflow")?;
                let bytes = u64::from(mip_pitch).checked_mul(u64::from(mip_h)).ok_or("Blit mip bytes overflow")?;
                (va, mip_w, mip_h, mip_pitch, 0, 1, bytes, 0, 1)
            } else {
                let (va, base_layer, layers, bytes) = t.layer_view(layer)?;
                (va, t.width, t.height, if t.tiled_64kb { 0 } else { t.pitch_bytes }, mip, t.mip_levels, bytes, base_layer, layers)
            };
            Ok((
                ImageDescSource {
                    va,
                    width: w,
                    height: h,
                    pitch_bytes: pitch,
                    format,
                    view_type: if layers > 1 { ImageViewType::Tex2DArray } else { ImageViewType::Tex2D },
                    base_level: level,
                    last_level: level,
                    mip_levels: levels,
                    array_layers: layers,
                    base_array_layer: base_layer,
                    byte_size: Some(bytes),
                    allow_storage: storage,
                    sw_mode: t.sw_mode,
                    samples: 1,
                    dcc: false,
                    // The GPU blit takes float colour images only; HTILE is depth's.
                    htile_va: None,
                    swizzle_override: None,
                },
                mip_w,
                mip_h,
            ))
        }

        fn compile_internal_compute_spv(
            &mut self,
            spv: &[u8],
            label: &str,
        ) -> Result<DirectComputePipeline, String> {
            let func = compile_spirv_to_gir(spv)?;
            let bin = compile_rdna4(&func)
                .map_err(|e| format!("RDNA4 {label} compute compiler error: {e:?}"))?;
            let (code_bo, code_va) = self.alloc_exec_code(&bin.code)?;
            Ok(DirectComputePipeline {
                _code_bo: code_bo,
                code_va,
                abi: bin.abi,
                vgprs: bin.vgprs.max(1),
                local_size: bin.local_size,
                lds_bytes: bin.lds_bytes,
                scratch_dwords: bin.scratch_dwords,
                uses_barrier: bin.uses_barrier,
                wave64_safe: bin.wave64_safe,
            })
        }

        fn ensure_tile_scratch_bo(&mut self, pixel_bytes: u64) -> Result<u64, String> {
            const HEADER_BYTES: u64 = 4096;
            let need = align_up(
                HEADER_BYTES
                    .checked_add(pixel_bytes.max(4))
                    .ok_or("tile_scratch_bo size overflow")?,
                PAGE_SIZE,
            )
            .ok_or("tile_scratch_bo align overflow")?;
            let realloc = match &self.tile_scratch_bo {
                Some((_, _, cap)) => *cap < need,
                None => true,
            };
            if realloc {
                self.tile_scratch_bo = None;
                let bo = self
                    .vm
                    .alloc(need, BO_VRAM | BO_CPU_ACCESS)
                    .map_err(|e| format!("tile_scratch_bo alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                self.tile_scratch_bo = Some((mapped, bo_static, need));
            }
            Ok(self
                .tile_scratch_bo
                .as_ref()
                .expect("tile_scratch_bo initialized")
                .1
                .gpu_va())
        }

        fn write_tile_scratch(&mut self, offset: usize, data: &[u8]) -> Result<(), String> {
            let (mapped, bo, _) = self
                .tile_scratch_bo
                .as_mut()
                .ok_or("tile_scratch_bo not initialized")?;
            if let Some(m) = mapped.as_mut() {
                checked_mapped_write(m.as_mut_slice(), offset, data, "tile_scratch write")?;
            } else {
                bo.write(offset as u64, data)
                    .map_err(|e| format!("tile_scratch bo.write failed: {e}"))?;
            }
            Ok(())
        }

        fn read_tile_scratch(&self, offset: usize, out: &mut [u8]) -> Result<(), String> {
            let (mapped, bo, _) = self
                .tile_scratch_bo
                .as_ref()
                .ok_or("tile_scratch_bo not initialized")?;
            if let Some(m) = mapped.as_ref() {
                checked_mapped_read(m.as_slice(), offset, out, "tile_scratch read")?;
            } else {
                bo.read(offset as u64, out)
                    .map_err(|e| format!("tile_scratch bo.read failed: {e}"))?;
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn dispatch_tile_kernel_fmt(
            &mut self,
            detile: bool,
            img_va: u64,
            img_w: u32,
            img_h: u32,
            fmt: CmdImageFormat,
            bpp: u32,
            surface_bytes: u64,
            dcc: bool,
            sw_mode: u32,
            // (mip, mip count, layer, layer count): a tiled image's levels
            // and layers are placed by the hardware from mip 0's extent and
            // the counts.
            mip: (u32, u32, u32, u32),
            x: u32,
            y: u32,
            w: u32,
            h: u32,
        ) -> Result<(u64, usize), String> {
            const PUSH_OFF: usize = 0;
            const DESC_OFF: usize = 256;
            const PIX_OFF: usize = 4096;
            let slot_bytes = if bpp == 8 { 8u64 } else { 4u64 };
            let pixel_bytes = u64::from(w)
                .checked_mul(u64::from(h))
                .and_then(|n| n.checked_mul(slot_bytes))
                .ok_or("tiled rect byte size overflow")?;
            let base_va = self.ensure_tile_scratch_bo(pixel_bytes)?;
            let push_va = base_va + PUSH_OFF as u64;
            let desc_va = base_va + DESC_OFF as u64;
            let ssbo_va = base_va + PIX_OFF as u64;

            if bpp == 8 {
                if detile {
                    if self.detile_8bpp_kernel.is_none() {
                        let spv = build_detile_64kb_2d_8bpp_spv();
                        self.detile_8bpp_kernel =
                            Some(self.compile_internal_compute_spv(&spv, "detile_8bpp")?);
                    }
                } else if self.retile_8bpp_kernel.is_none() {
                    let spv = build_retile_64kb_2d_8bpp_spv();
                    self.retile_8bpp_kernel =
                        Some(self.compile_internal_compute_spv(&spv, "retile_8bpp")?);
                }
            } else if detile {
                if self.detile_kernel.is_none() {
                    let spv = build_detile_64kb_2d_spv();
                    self.detile_kernel = Some(self.compile_internal_compute_spv(&spv, "detile")?);
                }
            } else if self.retile_kernel.is_none() {
                let spv = build_retile_64kb_2d_spv();
                self.retile_kernel = Some(self.compile_internal_compute_spv(&spv, "retile")?);
            }

            let (code_va, abi, vgprs, local_size, lds_bytes, scratch_dwords) = {
                let p = match (detile, bpp == 8) {
                    (true, true) => self.detile_8bpp_kernel.as_ref().expect("detile_8bpp_kernel"),
                    (false, true) => self.retile_8bpp_kernel.as_ref().expect("retile_8bpp_kernel"),
                    (true, false) => self.detile_kernel.as_ref().expect("detile_kernel"),
                    (false, false) => self.retile_kernel.as_ref().expect("retile_kernel"),
                };
                (p.code_va, p.abi.clone(), p.vgprs, p.local_size, p.lds_bytes, p.scratch_dwords)
            };

            let mut push = [0u8; 64];
            for (idx, v) in [x, y, w, h].iter().enumerate() {
                push[idx * 4..(idx + 1) * 4].copy_from_slice(&v.to_le_bytes());
            }
            self.write_tile_scratch(PUSH_OFF, &push)?;

            let mut bound = BoundDescriptors::default();
            let ssbo_binding = if detile {
                bound.images.insert((0, 0), (1, ImageUsage::Sampled));
                (0, 1)
            } else {
                bound.images.insert((0, 1), (1, ImageUsage::Storage));
                (0, 0)
            };
            bound.buffers.insert(ssbo_binding, ssbo_va);
            let img_desc = ImageDescSource {
                va: img_va,
                width: img_w,
                height: img_h,
                pitch_bytes: 0,
                format: fmt,
                // One layer of a layered image is an array view from its
                // base, as radv makes it; the kernel's 2D access reads slice
                // BASE_ARRAY.
                view_type: if mip.3 > 1 { ImageViewType::Tex2DArray } else { ImageViewType::Tex2D },
                base_level: mip.0,
                last_level: mip.0,
                mip_levels: mip.1,
                array_layers: mip.3,
                base_array_layer: mip.2,
                byte_size: Some(surface_bytes),
                allow_storage: !detile,
                sw_mode,
                samples: 1,
                dcc,
                swizzle_override: None,
                htile_va: None,
            };
            let table = pack_full_descriptor_table_with_arrays(
                &abi,
                &bound,
                |k| match k {
                    1 => Ok(img_desc.clone()),
                    _ => Err("unexpected tile kernel image key".into()),
                },
                |_| Err("unexpected tile kernel sampler lookup".into()),
                |_| Err("unexpected tile kernel AS lookup".into()),
                |_| Err("unexpected tile kernel slab lookup".into()),
            )?;
            self.write_tile_scratch(DESC_OFF, &table)?;

            let mut bufs = HashMap::new();
            bufs.insert(ssbo_binding, ssbo_va);
            let groups = [w.div_ceil(8), h.div_ceil(8), 1];
            validate_dispatch_groups(groups, "tile_kernel")?;
            let user_sgprs = build_compute_user_sgprs(
                &abi,
                &bufs,
                Some(desc_va),
                Some(push_va),
                groups,
            )?;
            let scratch = self.ensure_scratch(scratch_dwords)?;
            let mut blob = Blob::compute();
            blob.acquire_all();
            emit_dispatch_at(
                &mut blob,
                &Dispatch {
                    shader_va: code_va,
                    vgprs,
                    user_sgprs,
                    threads: local_size,
                    groups,
                    wave32: true,
                    wgp_mode: false,
                    lds_bytes,
                    scratch,
                },
                [0; 3],
            )?;
            blob.cs_partial_flush();
            blob.acquire_all();
            blob.pad(8);
            self.submit_ib(&blob.dw, ENGINE_COMPUTE, false)?;
            Ok((pixel_bytes, PIX_OFF))
        }

        #[allow(clippy::too_many_arguments)]
        fn gpu_detile_read_tiled(
            &mut self,
            img_va: u64,
            img_w: u32,
            img_h: u32,
            fmt: CmdImageFormat,
            bpp: u32,
            surface_bytes: u64,
            dcc: bool,
            sw_mode: u32,
            mip: (u32, u32, u32, u32),
            src_x: u32,
            src_y: u32,
            w: u32,
            h: u32,
        ) -> Result<Vec<u8>, String> {
            let (pixel_bytes, pix_off) = self.dispatch_tile_kernel_fmt(
                true,
                img_va,
                img_w,
                img_h,
                fmt,
                bpp,
                surface_bytes,
                dcc,
                sw_mode,
                mip,
                src_x,
                src_y,
                w,
                h,
            )?;
            let mut raw = vec![0u8; pixel_bytes as usize];
            self.read_tile_scratch(pix_off, &mut raw)?;
            match bpp {
                8 | 4 => Ok(raw),
                2 => {
                    let mut out = Vec::with_capacity((w as usize) * (h as usize) * 2);
                    for c in raw.chunks_exact(4) {
                        out.extend_from_slice(&c[..2]);
                    }
                    Ok(out)
                }
                1 => {
                    let mut out = Vec::with_capacity((w as usize) * (h as usize));
                    for c in raw.chunks_exact(4) {
                        out.push(c[0]);
                    }
                    Ok(out)
                }
                _ => Err(format!("unsupported tiled detile bpp {bpp}")),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn gpu_retile_write_tiled(
            &mut self,
            img_va: u64,
            img_w: u32,
            img_h: u32,
            fmt: CmdImageFormat,
            bpp: u32,
            surface_bytes: u64,
            dcc: bool,
            sw_mode: u32,
            mip: (u32, u32, u32, u32),
            dst_x: u32,
            dst_y: u32,
            w: u32,
            h: u32,
            tight_pixels: &[u8],
        ) -> Result<(), String> {
            let count = (w as usize)
                .checked_mul(h as usize)
                .ok_or("tiled retile pixel count overflow")?;
            let need = count
                .checked_mul(bpp as usize)
                .ok_or("tiled retile byte size overflow")?;
            if tight_pixels.len() != need {
                return Err(format!(
                    "tiled retile pixel length mismatch ({} != {need})",
                    tight_pixels.len()
                ));
            }
            let slot_bytes = if bpp == 8 { 8usize } else { 4usize };
            let expanded_len = count
                .checked_mul(slot_bytes)
                .ok_or("tiled retile expanded byte size overflow")?;
            self.ensure_tile_scratch_bo(expanded_len as u64)?;
            match bpp {
                8 | 4 => self.write_tile_scratch(4096, tight_pixels)?,
                2 => {
                    let mut expanded = Vec::with_capacity(expanded_len);
                    for c in tight_pixels.chunks_exact(2) {
                        expanded.extend_from_slice(&[c[0], c[1], 0, 0]);
                    }
                    self.write_tile_scratch(4096, &expanded)?;
                }
                1 => {
                    let mut expanded = Vec::with_capacity(expanded_len);
                    for &b in tight_pixels {
                        expanded.extend_from_slice(&[b, 0, 0, 0]);
                    }
                    self.write_tile_scratch(4096, &expanded)?;
                }
                _ => return Err(format!("unsupported tiled retile bpp {bpp}")),
            }
            self.dispatch_tile_kernel_fmt(
                false,
                img_va,
                img_w,
                img_h,
                fmt,
                bpp,
                surface_bytes,
                dcc,
                sw_mode,
                mip,
                dst_x,
                dst_y,
                w,
                h,
            )?;
            Ok(())
        }
    }

    /// A `vkCmdCopyImage` between two multisampled images that copies the
    /// whole of each region's image: `Some((src_va, dst_va, bytes))`. `None`
    /// when either image is single-sampled (the ordinary path). Any other
    /// multisampled copy is refused (the driver records only whole ones).
    fn msaa_whole_copy(
        st: &DirectState,
        src_id: ResourceId,
        dst_id: ResourceId,
        cmd: &CopyImageCmd,
    ) -> Result<Option<(u64, u64, u64)>, String> {
        let s = st.targets.get(&src_id).ok_or("CopyImage unknown src image")?;
        let d = st.targets.get(&dst_id).ok_or("CopyImage unknown dst image")?;
        if s.samples == 1 && d.samples == 1 {
            return Ok(None);
        }
        // Colour only: a depth image's stencil plane is stored apart. No
        // FMASK or CMASK is ever allocated, so the footprint is the image.
        let same = matches!(s.kind, DirectImageKind::Color { .. })
            && matches!(d.kind, DirectImageKind::Color { .. })
            && s.samples == d.samples
            && s.width == d.width
            && s.height == d.height
            && s.kind.bytes_per_pixel() == d.kind.bytes_per_pixel()
            && s.sw_mode == d.sw_mode
            && !s.dcc
            && !d.dcc
            && s.layout.one_layer_bytes == d.layout.one_layer_bytes
            && s.array_layers == 1
            && d.array_layers == 1
            && s.mip_levels == 1
            && d.mip_levels == 1;
        let whole = !cmd.regions.is_empty()
            && cmd.regions.iter().all(|r| {
                r.src_offset == [0, 0, 0]
                    && r.dst_offset == [0, 0, 0]
                    && r.extent == [s.width, s.height, 1]
                    && r.src_subresource.layer_count == 1
                    && r.dst_subresource.layer_count == 1
                    && r.src_subresource.mip_level == 0
                    && r.dst_subresource.mip_level == 0
                    && r.src_subresource.base_array_layer == 0
                    && r.dst_subresource.base_array_layer == 0
            });
        if !same || !whole {
            return Err(format!(
                "CopyImage between {}x and {}x images is only offered whole, between images of one size and format",
                s.samples, d.samples
            ));
        }
        Ok(Some((s.gpu_va(), d.gpu_va(), s.layout.one_layer_bytes)))
    }

    fn compile_spirv_to_gir(spirv: &[u8]) -> Result<atrium_gir::Function, String> {
        compile_spirv_to_gir_with_spec(spirv, &[])
    }

    fn compile_spirv_to_gir_with_spec(
        spirv: &[u8],
        spec_overrides: &[(u32, u32)],
    ) -> Result<atrium_gir::Function, String> {
        let mut opts = SpvOptions {
            native_subgroups: true,
            builtin_blocks: true,
            ..SpvOptions::default()
        };
        for &(k, v) in spec_overrides {
            opts.spec_overrides.insert(k, v);
        }
        let module = translate_with_options(spirv, &opts)
            .map_err(|e| format!("SPIR-V frontend error: {e:?}"))?;
        let mut func =
            gir_build(&module, 0).map_err(|e| format!("GIR build error: {e:?}"))?;
        gir_optimize(&mut func);
        Ok(func)
    }

    type DirectPresentHook =
        Arc<dyn Fn(&Rdna4DirectBackend, ResourceId, u64, u64) + Send + Sync>;

    /// Direct-to-hardware RDNA4 backend for Capsicum-confined workers.
    pub struct Rdna4DirectBackend {
        state: Mutex<DirectState>,
        present_hook: Mutex<Option<DirectPresentHook>>,
    }

    struct CachedDrawPipeline {
        pipeline_id: ResourceId,
        vs_push_sgpr_offset: Option<u32>,
        ps_push_sgpr_offset: Option<u32>,
        vs_inline_push_dwords: u8,
        ps_inline_push_dwords: u8,
        inline_push_dirty: bool,
        vs_base_vertex_sgpr_offset: Option<u8>,
        last_base_vertex: u32,
        vb_bindings: Vec<u32>,
        vertex_attrs: Vec<vertex_fetch::VertexAttribute>,
        vertex_buffer_sizes: bool,
        last_verified_bounds: Option<(u32, u32, u32, u32, bool, i32)>,
    }

    #[derive(Debug, Clone)]
    struct PendingMrtRbClear {
        color_mask: u8,
        color_words: [[u32; 4]; 4],
        clear_depth: bool,
        depth_clear: f32,
    }

    struct ActiveRenderPass {
        color_ids: Vec<Option<ResourceId>>,
        depth_id: Option<ResourceId>,
        sample_count: u8,
        clear_f32: [f32; 4],
        clear_words: Option<[u32; 4]>,
        depth_clear: f32,
        stencil_clear: u8,
        preserve: bool,
        preserve_depth: bool,
        preserve_stencil: bool,
        single_layer_clear: bool,
        render_area: Option<(u32, u32, u32, u32)>,
        width: u32,
        height: u32,
        view_index: u32,
        multiview: bool,
        /// The image layer the colour attachments' views start at (every
        /// colour attachment of a pass must start at the same one), and the
        /// pass's own layer count when the client sent it.
        base_layer: u32,
        base_layer_set: bool,
        /// The layer the depth attachment's view starts at, when one is
        /// bound: it may differ from the colour attachments' (a cube face
        /// drawn with a one-layer depth buffer).
        depth_base_layer: Option<u32>,
        /// The mip the attachments' views start at (one per pass; 0 for a
        /// whole image).
        base_mip: u32,
        pass_layers: Option<u32>,
        /// The fewest layers any attachment's view has (None: every
        /// attachment is a whole image).
        view_layers: Option<u32>,
        rp_builder: Option<RenderPassBuilder>,
        pre_clears_applied: bool,
        pending_fast_clear: bool,
        pending_mrt_fast_clear: Option<PendingMrtRbClear>,
        viewport: Viewport,
        scissor: Scissor,
        dyn_state: DynamicGraphicsOverrides,
        dirty_pipeline: bool,
        desc_dirty: bool,
        vb_dirty: bool,
        cached_draw: Option<CachedDrawPipeline>,
        pending_queries: PendingQueryWrites,
        leading_timestamps: Vec<(u64, ResourceId, u32)>,
        /// The bound pixel shader's wave size (gfx1036), and how many draws
        /// of the pass ran wave32 and wave64.
        ps_wave64_now: bool,
        ps_wave_draws: [u32; 2],
        pass_began: bool,
    }

    impl ActiveRenderPass {
        /// The image layer this pass draws into now: the views' base layer
        /// plus the view index (0 outside multiview).
        fn layer(&self) -> Result<u32, String> {
            self.base_layer
                .checked_add(self.view_index)
                .ok_or_else(|| "attachment layer overflows".to_string())
        }

        /// The depth image layer this pass draws into now: the depth view's
        /// base layer plus the view index.
        fn depth_layer(&self) -> Result<u32, String> {
            self.depth_base()
                .checked_add(self.view_index)
                .ok_or_else(|| "depth attachment layer overflows".to_string())
        }

        /// The depth attachment view's base layer (the colour one's for a
        /// pass begun before the depth was bound, as before views could
        /// differ).
        fn depth_base(&self) -> u32 {
            self.depth_base_layer.unwrap_or(self.base_layer)
        }

        /// Every colour attachment of a pass starts at one layer; a second
        /// one starting elsewhere is refused (the executor offsets all
        /// colour attachments of a pass by one layer). The depth attachment
        /// keeps its own base layer. Every attachment starts at one mip.
        fn take_base_layer(&mut self, base: u32, view_layers: Option<u32>, mip: u32, depth: bool) -> Result<(), String> {
            if (self.base_layer_set || self.depth_base_layer.is_some()) && self.base_mip != mip {
                return Err(format!(
                    "attachments start at mips {} and {mip}: one mip per pass is supported",
                    self.base_mip
                ));
            }
            self.base_mip = mip;
            if let Some(n) = view_layers {
                self.view_layers = Some(self.view_layers.map_or(n, |m| m.min(n)));
            }
            if depth {
                self.depth_base_layer = Some(base);
                return Ok(());
            }
            if self.base_layer_set && self.base_layer != base {
                return Err(format!(
                    "attachments start at layers {} and {base}: one base layer per pass is supported",
                    self.base_layer
                ));
            }
            self.base_layer = base;
            self.base_layer_set = true;
            Ok(())
        }

        /// A ClearAttachments rect's layers, cut to the image. The client
        /// sends them as image layers (the view's base already added).
        fn clear_rect_layers(&self, base: u32, count: u32, array_layers: u32) -> std::ops::Range<u32> {
            let start = base.min(array_layers);
            let end = start.saturating_add(count.max(1)).min(array_layers);
            start..end
        }
    }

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
            target::set(target::for_isa(caps.isa_family)?)?;
            let gpu_box = Box::new(gpu);
            let vm = gpu_box
                .create_vm()
                .map_err(|e| format!("create_vm failed: {e}"))?;
            let sync = gpu_box
                .create_syncobj()
                .map_err(|e| format!("create_syncobj failed: {e}"))?;

            isa_cache::init_dirfd();
            if std::env::var("ATRIUM_GPU_CAPSICUM").ok().as_deref() == Some("1") {
                enter_capsicum(gpu_box.as_raw_fd())
                    .map_err(|e| format!("enter_capsicum failed: {e}"))?;
            }

            // SAFETY: `DirectState::drop` explicitly drops `sync` and `vm` only after
            // clearing every child `Bo<'static>` and before dropping `gpu_box`.
            let vm_static: Vm<'static> = unsafe { std::mem::transmute(vm) };
            // SAFETY: see above; `sync` is dropped before `gpu_box`.
            let sync_static: Syncobj<'static> = unsafe { std::mem::transmute(sync) };

            let mut state = DirectState {
                buffers: HashMap::new(),
                shared_buffer_backings: HashMap::new(),
                next_shared_backing_key: 1,
                htile_logged: 0,
                region_buffers: HashMap::new(),
                direct_regions: HashMap::new(),
                targets: HashMap::new(),
                shared_target_bos: HashMap::new(),
                image_views: HashMap::new(),
                samplers: HashMap::new(),
                compute_pipelines: HashMap::new(),
                graphics_pipelines: HashMap::new(),
                accel_structs: HashMap::new(),
                rt_pipelines: HashMap::new(),
                query_pools: HashMap::new(),
                resolve_kernel: None,
                resolve_uint_kernel: None,
                desc_ring_epoch: 0,
                blit_kernel: None,
                detile_kernel: None,
                retile_kernel: None,
                detile_8bpp_kernel: None,
                retile_8bpp_kernel: None,
                fast_clear_pipeline: None,
                fast_clear_mrt_pipelines: HashMap::new(),
                fast_clear_push_bo: None,
                flush_wait_bo: None,
                gfx_unlanded: false,
                fast_clear_slot: 0,
                tile_scratch_bo: None,
                rings_bo: None,
                scratch_bo: None,
                push_bo: None,
                desc_bo: None,
                desc_slab_bo: None,
                vb_table_bo: None,
                sbt_coalesce_bo: None,
                upload_bo: None,
                xfer_bo: None,
                dirty_gpu_shadow_bufs: Vec::new(),
                vram_slab: None,
                large_vram_slab: None,
                staging_slab: None,
                large_staging_slab: None,
                cmd_bo: None,
                exec_slab: None,
                retired_exec_slabs: Vec::new(),
                next_fence: 0,
                device_lost: false,
                sync: ManuallyDrop::new(sync_static),
                vm: ManuallyDrop::new(vm_static),
                _gpu: gpu_box,
            };
            state.ensure_exec_slab()?;
            if vram_dma_xfer_enabled() {
                state.ensure_xfer_bo()?;
                state.ensure_upload_bo()?;
                if fast_as_build_enabled() {
                    state.ensure_vram_slab()?;
                    state.ensure_staging_slab()?;
                    if wave28_large_slab_opt_enabled() && wave29_opt_enabled() {
                        let _ = state.ensure_large_vram_slab();
                        let _ = state.ensure_large_staging_slab();
                    }
                }
            }

            Ok(Self {
                state: Mutex::new(state),
                present_hook: Mutex::new(None),
            })
        }

        /// Install a live present callback invoked from `present()` with the presented target ID.
        pub fn set_present_hook<F>(&self, hook: F)
        where
            F: Fn(&Rdna4DirectBackend, ResourceId, u64, u64) + Send + Sync + 'static,
        {
            if let Ok(mut h) = self.present_hook.lock() {
                *h = Some(Arc::new(hook));
            }
        }

        /// Remove any previously installed present callback.
        pub fn clear_present_hook(&self) {
            if let Ok(mut h) = self.present_hook.lock() {
                *h = None;
            }
        }

        /// Read back tightly-packed row-major pixels from layer 0, mip 0 of a linear target.
        pub fn read_image_pixels(&self, image_id: ResourceId) -> Option<Vec<u8>> {
            let mut st = self.state().ok()?;
            let (w, h, samples, is_bc) = {
                let t = st.targets.get(&image_id)?;
                (t.width, t.height, t.samples, t.kind.is_bc())
            };
            if samples != 1 || is_bc {
                return None;
            }
            st.read_target_subrect(image_id, 0, 0, w, h)
                .ok()
                .map(|(_, px)| px)
        }

        fn state(&self) -> Result<MutexGuard<'_, DirectState>, String> {
            self.state
                .lock()
                .map_err(|_| "rdna4-direct state mutex poisoned".into())
        }

        fn execute_graphics_fast(
            &self,
            st: &mut DirectState,
            plan: &DirectGraphicsPlan,
        ) -> Result<(), String> {
            // Clear linear RGBA8 target (`COLOR_PITCH = 256` bytes/row) before draw.
            {
                let target = st
                    .targets
                    .get_mut(&plan.target_id)
                    .ok_or("missing native target")?;
                if !is_fast_graphics_target(
                    target.kind,
                    target.pitch_bytes,
                    COLOR_PITCH,
                    target.samples,
                ) {
                    return Err("fast graphics path requires Rgba8Unorm COLOR_PITCH target".into());
                }
                let mut clear_row = vec![0u8; plan.width as usize * 4];
                for px in clear_row.chunks_exact_mut(4) {
                    px.copy_from_slice(&plan.clear_rgba8);
                }
                let mut guard = target
                    .storage
                    .lock()
                    .map_err(|_| "target storage mutex poisoned".to_string())?;
                let stor = &mut *guard;
                if let Some(m) = stor.mapped.as_mut() {
                    let slice = m.as_mut_slice();
                    for row in 0..plan.height as usize {
                        let off = row * COLOR_PITCH as usize;
                        slice[off..off + clear_row.len()].copy_from_slice(&clear_row);
                    }
                } else {
                    for row in 0..plan.height {
                        stor.bo
                            .write(u64::from(row) * u64::from(COLOR_PITCH), &clear_row)
                            .map_err(|e| format!("target clear write failed: {e}"))?;
                    }
                }
            }

            let rings_va = st.ensure_rings_bo()?;
            let target_va = st
                .targets
                .get(&plan.target_id)
                .ok_or("missing target")?
                .gpu_va();
            let vertex_base_va = st
                .buffers
                .get(&plan.vertex_buffer_id)
                .ok_or("missing vertex buffer")?
                .base_va;
            let vertex_va = vertex_base_va
                .checked_add(plan.vertex_offset)
                .ok_or("vertex_va overflow")?;
            let pipe = st
                .graphics_pipelines
                .get(&plan.pipeline_id)
                .ok_or("missing graphics pipeline")?;
            let legacy_mode = pipe
                .legacy_mode
                .ok_or("graphics pipeline incompatible with fast-path draw")?;
            let draw_words = draw(&Draw {
                vs_va: pipe.base_state.vs_va,
                ps_va: pipe.base_state.ps_va,
                vs_vgprs: pipe.base_state.vs_vgprs,
                ps_vgprs: pipe.base_state.ps_vgprs,
                rings_va,
                target_va,
                vertex_va,
                interpolated: legacy_mode.interpolated(),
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

            let (_, packed) =
                st.read_target_subrect(plan.target_id, 0, 0, plan.width, plan.height)?;
            st.write_buffer_range(plan.readback_buffer_id, plan.readback_offset, &packed)?;
            Ok(())
        }

        fn can_use_fast_rb_clear(st: &DirectState, rp: &ActiveRenderPass) -> bool {
            if !gfx_fast_clear_enabled()
                || rp.preserve
                || rp.base_mip != 0
                || rp.color_ids.len() != 1
                || rp.multiview
                || rp.sample_count > 1
                || st.fast_clear_slot >= FAST_CLEAR_PUSH_SLOTS
                || !rp.clear_f32.iter().all(|c| c.is_finite())
            {
                return false;
            }
            if let Some((ax, ay, aw, ah)) = rp.render_area {
                if ax != 0 || ay != 0 || aw != rp.width || ah != rp.height {
                    return false;
                }
            }
            let Some(Some(cid0)) = rp.color_ids.first().copied() else {
                return false;
            };
            let Some(t) = st.targets.get(&cid0) else {
                return false;
            };
            if t.samples != 1 || t.array_layers > 1 || t.width != rp.width || t.height != rp.height {
                return false;
            }
            let color_ok = matches!(
                t.kind,
                DirectImageKind::Color {
                    cb_format: ColorFormat::Rgba8Unorm
                        | ColorFormat::Bgra8Unorm
                        | ColorFormat::Rgba16F
                        | ColorFormat::Rgba32F,
                    ..
                }
            );
            if !color_ok {
                return false;
            }
            if let Some(did) = rp.depth_id {
                if rp.preserve_depth
                    || !gfx_fast_depth_clear_enabled()
                    || !rp.depth_clear.is_finite()
                    || !(0.0..=1.0).contains(&rp.depth_clear)
                {
                    return false;
                }
                let Some(dt) = st.targets.get(&did) else {
                    return false;
                };
                if dt.samples != 1 || dt.array_layers > 1 || dt.width != rp.width || dt.height != rp.height {
                    return false;
                }
                if !matches!(
                    dt.kind,
                    DirectImageKind::DepthStencil {
                        db_format: DepthStencilFormat::D32Sfloat | DepthStencilFormat::D16Unorm,
                        has_stencil: false,
                        ..
                    }
                ) {
                    return false;
                }
            }
            true
        }

        fn mrt_fast_clear_format_supported(cb_format: ColorFormat) -> bool {
            !matches!(cb_format, ColorFormat::Rgba8Srgb | ColorFormat::Bgra8Srgb)
                && matches!(
                    cb_format,
                    ColorFormat::R8Unorm
                        | ColorFormat::R8Snorm
                        | ColorFormat::Rg8Unorm
                        | ColorFormat::Rg8Snorm
                        | ColorFormat::Rgba8Unorm
                        | ColorFormat::Rgba8Snorm
                        | ColorFormat::Bgra8Unorm
                        | ColorFormat::R16Unorm
                        | ColorFormat::R16Snorm
                        | ColorFormat::R16Sfloat
                        | ColorFormat::Rg16Unorm
                        | ColorFormat::Rg16Snorm
                        | ColorFormat::Rg16Sfloat
                        | ColorFormat::Rgba16Unorm
                        | ColorFormat::Rgba16Snorm
                        | ColorFormat::Rgba16F
                        | ColorFormat::R32Sfloat
                        | ColorFormat::Rg32Sfloat
                        | ColorFormat::Rgba32F
                        | ColorFormat::Rgb10A2Unorm
                        | ColorFormat::B10G11R11Ufloat
                        | ColorFormat::R5G6B5Unorm
                        | ColorFormat::R32Uint
                        | ColorFormat::R32Sint
                        | ColorFormat::Rg32Uint
                        | ColorFormat::Rg32Sint
                        | ColorFormat::Rgba32Uint
                        | ColorFormat::Rgba32Sint
                )
        }

        fn validate_fast_clear_words(cb_format: ColorFormat, words: [u32; 4]) -> bool {
            cb_format.is_integer() || words.iter().all(|&w| f32::from_bits(w).is_finite())
        }

        fn try_queue_mrt_fast_clear(
            st: &DirectState,
            rp: &mut ActiveRenderPass,
            cmd: &ClearAttachmentsCmd,
        ) -> Result<bool, String> {
            if !gfx_fast_clear_enabled()
                || rp.pass_began
                || rp.pre_clears_applied
                || rp.pending_fast_clear
                || rp.pending_mrt_fast_clear.is_some()
                || rp.multiview
                || rp.base_mip != 0
                || rp.sample_count > 1
                || !(2..=4).contains(&rp.color_ids.len())
                || st.fast_clear_slot >= FAST_CLEAR_PUSH_SLOTS
                || cmd.attachments.is_empty()
                || cmd.rects.len() != 1
            {
                return Ok(false);
            }
            let r = &cmd.rects[0];
            if r.base_array_layer != 0
                || r.layer_count.max(1) != 1
                || clip_clear_rect(r.x, r.y, r.width, r.height, rp.width, rp.height)
                    != Some((0, 0, rp.width, rp.height))
            {
                return Ok(false);
            }
            if let Some((ax, ay, aw, ah)) = rp.render_area {
                if ax != 0 || ay != 0 || aw != rp.width || ah != rp.height {
                    return Ok(false);
                }
            }
            let mut formats = [ColorFormat::Rgba8Unorm; 4];
            for (i, &cid_opt) in rp.color_ids.iter().enumerate() {
                let Some(cid) = cid_opt else {
                    return Ok(false);
                };
                let Some(t) = st.targets.get(&cid) else {
                    return Ok(false);
                };
                if t.samples != 1 || t.width != rp.width || t.height != rp.height {
                    return Ok(false);
                }
                let DirectImageKind::Color { cb_format, .. } = t.kind else {
                    return Ok(false);
                };
                if !Self::mrt_fast_clear_format_supported(cb_format) {
                    return Ok(false);
                }
                formats[i] = cb_format;
            }
            let mut color_mask = 0u8;
            let mut color_words = [[0u32; 4]; 4];
            let mut clear_depth = false;
            let mut depth_clear = rp.depth_clear;
            for att in &cmd.attachments {
                if (att.aspect_mask & 4) != 0 {
                    return Ok(false);
                }
                let rw = |o: usize| {
                    u32::from_le_bytes([
                        att.clear_value[o],
                        att.clear_value[o + 1],
                        att.clear_value[o + 2],
                        att.clear_value[o + 3],
                    ])
                };
                if (att.aspect_mask & 1) != 0 {
                    let idx = att.color_attachment as usize;
                    if idx >= rp.color_ids.len() {
                        return Ok(false);
                    }
                    let words = [rw(0), rw(4), rw(8), rw(12)];
                    if !Self::validate_fast_clear_words(formats[idx], words) {
                        return Ok(false);
                    }
                    color_mask |= 1u8 << (idx as u8);
                    color_words[idx] = words;
                }
                if (att.aspect_mask & 2) != 0 && rp.depth_id.is_some() {
                    depth_clear = f32::from_bits(rw(0));
                    clear_depth = true;
                }
            }
            if color_mask == 0 {
                return Ok(false);
            }
            if !rp.preserve {
                let pre_words = rp.clear_words.unwrap_or_else(|| rp.clear_f32.map(f32::to_bits));
                for (i, fmt) in formats.iter().enumerate().take(rp.color_ids.len()) {
                    let bit = 1u8 << (i as u8);
                    if (color_mask & bit) == 0 {
                        if !Self::validate_fast_clear_words(*fmt, pre_words) {
                            return Ok(false);
                        }
                        color_mask |= bit;
                        color_words[i] = pre_words;
                    }
                }
            }
            if !rp.preserve_depth && rp.depth_id.is_some() && !clear_depth {
                clear_depth = true;
                depth_clear = rp.depth_clear;
            }
            if let Some(did) = rp.depth_id {
                let Some(dt) = st.targets.get(&did) else {
                    return Ok(false);
                };
                if !rp.preserve_stencil && dt.stencil_gpu_va().is_some() {
                    return Ok(false);
                }
                if clear_depth {
                    if !gfx_fast_depth_clear_enabled()
                        || !depth_clear.is_finite()
                        || !(0.0..=1.0).contains(&depth_clear)
                        || dt.samples != 1
                        || dt.width != rp.width
                        || dt.height != rp.height
                    {
                        return Ok(false);
                    }
                    if !matches!(
                        dt.kind,
                        DirectImageKind::DepthStencil {
                            db_format: DepthStencilFormat::D32Sfloat | DepthStencilFormat::D16Unorm,
                            has_stencil: false,
                            ..
                        }
                    ) {
                        return Ok(false);
                    }
                }
            }
            rp.pre_clears_applied = true;
            rp.pending_mrt_fast_clear = Some(PendingMrtRbClear {
                color_mask,
                color_words,
                clear_depth,
                depth_clear,
            });
            Ok(true)
        }

        fn apply_rp_pre_clears(
            st: &mut DirectState,
            rp: &mut ActiveRenderPass,
            allow_fast_clear: bool,
        ) -> Result<(), String> {
            if rp.pre_clears_applied {
                return Ok(());
            }
            rp.pre_clears_applied = true;
            let need_color_clear = !rp.preserve && rp.color_ids.iter().any(Option::is_some);
            let need_depth_clear = !rp.preserve_depth && rp.depth_id.is_some();
            let need_stencil_clear = !rp.preserve_stencil
                && rp.depth_id.is_some_and(|did| {
                    st.targets
                        .get(&did)
                        .is_some_and(|t| t.stencil_gpu_va().is_some())
                });
            let need_any_clear = need_color_clear || need_depth_clear || need_stencil_clear;
            let fast_clear = allow_fast_clear && Self::can_use_fast_rb_clear(st, rp);
            let active_colors = rp.color_ids.iter().filter(|c| c.is_some()).count();
            if rp.rp_builder.is_none()
                && ((need_any_clear && !fast_clear) || !rp.leading_timestamps.is_empty())
            {
                let fw = st.gfx10_flush_wait_va()?;
                let mut builder = RenderPassBuilder::new();
                configure_rp_builder(&mut builder, gfx_binning_for_pass(active_colors, false), fw)?;
                rp.rp_builder = Some(builder);
            }
            if !rp.leading_timestamps.is_empty() && gfx_hoist_preamble_enabled() {
                let rings_va = st.ensure_rings_bo()?;
                if let Some(ref mut builder) = rp.rp_builder {
                    builder
                        .emit_preamble_and_rings(rings_va)
                        .map_err(|e| format!("rp.emit_preamble_and_rings failed: {e}"))?;
                }
            }
            if let Some(ref mut builder) = rp.rp_builder {
                for (va, pool_id, query) in rp.leading_timestamps.drain(..) {
                    builder
                        .write_timestamp(va)
                        .map_err(|e| format!("rp.write_timestamp(leading) failed: {e}"))?;
                    rp.pending_queries.push(pool_id, query);
                }
            }
            if !need_any_clear {
                return Ok(());
            }
            if fast_clear {
                rp.pending_fast_clear = true;
                return Ok(());
            }
            let Some((cx, cy, cw, ch)) = (match rp.render_area {
                Some((ax, ay, aw, ah)) => {
                    clip_clear_rect(ax as i32, ay as i32, aw, ah, rp.width, rp.height)
                }
                None => Some((0, 0, rp.width, rp.height)),
            }) else {
                return Ok(());
            };
            // The rect covers the pass's extent. A whole-image fill also needs
            // the image to be that size (an attachment may be larger than the
            // pass), and, unless it fills one layer's mip 0, one mip: else
            // the fill would reach texels outside the render area.
            let is_full_rect = cx == 0 && cy == 0 && cw == rp.width && ch == rp.height;
            let fills_whole = |t: &DirectTarget| {
                is_full_rect
                    && rp.base_mip == 0
                    && t.width == rp.width
                    && t.height == rp.height
                    && (t.array_layers > 1 || t.mip_levels <= 1)
            };
            if need_color_clear {
                for cid in rp.color_ids.iter().flatten().copied().collect::<Vec<_>>() {
                    let array_layers = st
                        .targets
                        .get(&cid)
                        .ok_or_else(|| format!("missing color attachment {}", cid.raw()))?
                        .array_layers
                        .max(1);
                    for clear_layer in rp_preclear_layer_range(rp.multiview, rp.view_index, rp.base_layer, rp.pass_layers, rp.view_layers, array_layers, rp.single_layer_clear)? {
                        let (kind, bo_va, logical_bytes, is_layered, is_dcc, whole) = {
                            let t = st
                                .targets
                                .get(&cid)
                                .ok_or_else(|| format!("missing color attachment {}", cid.raw()))?;
                            let whole = fills_whole(t);
                            if t.array_layers > 1 {
                                let bo_size = t
                                    .storage
                                    .lock()
                                    .map_err(|_| "target storage mutex poisoned".to_string())?
                                    .size;
                                let bo_avail = bo_size
                                    .checked_sub(t.va_offset)
                                    .ok_or("color target va_offset exceeds bo")?;
                                let (sub_off, mip0_bytes) = compute_multiview_preclear_span(
                                    &t.layout,
                                    clear_layer,
                                    t.array_layers,
                                    bo_avail,
                                    false,
                                )?;
                                let va = t
                                    .gpu_va()
                                    .checked_add(sub_off)
                                    .ok_or("multiview color clear VA overflow")?;
                                (t.kind, va, mip0_bytes, true, false, whole)
                            } else {
                                (t.kind, t.gpu_va(), t.logical_bytes, false, t.dcc, whole)
                            }
                        };
                        let pix = match rp.clear_words {
                            Some(words) => encode_clear_color_pixel(kind, words),
                            None => encode_color_pixel(kind, rp.clear_f32),
                        };
                        if !is_dcc
                            && whole
                            && pix.len() == 4
                            && logical_bytes >= 4
                            && (logical_bytes % 4 == 0)
                        {
                            let word = u32::from_le_bytes([pix[0], pix[1], pix[2], pix[3]]);
                            rp.rp_builder
                                .as_mut()
                                .expect("rp_builder initialized")
                                .dma_fill(bo_va, logical_bytes, word)
                                .map_err(|e| format!("rp.dma_fill(color) failed: {e}"))?;
                        } else if is_layered || rp.base_mip != 0 {
                            st.fill_target_subresource_rect_bytes(
                                cid,
                                rp.base_mip,
                                clear_layer,
                                cx,
                                cy,
                                cw,
                                ch,
                                &pix,
                            )?;
                        } else {
                            st.fill_target_rect_bytes(cid, cx, cy, cw, ch, &pix)?;
                        }
                    }
                }
            }
            if (need_depth_clear || need_stencil_clear) && rp.depth_id.is_some() {
                let did = rp.depth_id.expect("checked depth_id");
                let (db_fmt, d_layers, has_stencil) = {
                    let t = st
                        .targets
                        .get(&did)
                        .ok_or_else(|| format!("missing depth attachment {}", did.raw()))?;
                    let fmt = t
                        .kind
                        .depth_format()
                        .ok_or("bound depth attachment does not have a depth format")?;
                    (fmt, t.array_layers.max(1), t.stencil_gpu_va().is_some())
                };
                for d_layer in rp_preclear_layer_range(rp.multiview, rp.view_index, rp.depth_base(), rp.pass_layers, rp.view_layers, d_layers, rp.single_layer_clear)? {
                    let (z_va, z_bytes, z_dcc, s_va_bytes, whole) = {
                        let t = st
                            .targets
                            .get(&did)
                            .ok_or_else(|| format!("missing depth attachment {}", did.raw()))?;
                        // A layer's span holds all its mips (and a layered
                        // image's last span runs past mip 0), so a whole fill
                        // of a layer of depth or stencil needs a single mip.
                        let whole = fills_whole(t) && t.mip_levels <= 1;
                        let (z_va, z_bytes) = if !whole {
                            (t.gpu_va(), 0)
                        } else if t.array_layers > 1 {
                            let bo_size = t
                                .storage
                                .lock()
                                .map_err(|_| "target storage mutex poisoned".to_string())?
                                .size;
                            let bo_avail = bo_size
                                .checked_sub(t.va_offset)
                                .ok_or("depth target va_offset exceeds bo")?;
                            let (sub_off, z_layer_bytes) = compute_multiview_preclear_span(
                                &t.layout,
                                d_layer,
                                t.array_layers,
                                bo_avail,
                                true,
                            )?;
                            let va = t
                                .gpu_va()
                                .checked_add(sub_off)
                                .ok_or("multiview depth clear VA overflow")?;
                            (va, z_layer_bytes)
                        } else {
                            (t.gpu_va(), t.logical_bytes)
                        };
                        let s_info = if has_stencil {
                            t.stencil_gpu_va().map(|sva| {
                                if t.array_layers > 1 {
                                    stencil_layer_offset(
                                        t.stencil_one_layer_bytes,
                                        t.stencil_bytes,
                                        d_layer,
                                        t.array_layers,
                                    )
                                    .and_then(|(s_off, s_layer_bytes)| {
                                        sva.checked_add(s_off)
                                            .ok_or_else(|| "multiview stencil clear VA overflow".to_string())
                                            .map(|layer_sva| (layer_sva, s_layer_bytes))
                                    })
                                } else {
                                    Ok((sva, t.stencil_bytes))
                                }
                            }).transpose()?
                        } else {
                            None
                        };
                        (z_va, z_bytes, t.dcc, s_info, whole)
                    };
                    if need_depth_clear {
                        let z_word = match db_fmt {
                            atrium_rdna4_cmd::graphics::DepthStencilFormat::D32Sfloat
                            | atrium_rdna4_cmd::graphics::DepthStencilFormat::D32SfloatS8Uint => {
                                rp.depth_clear.to_bits()
                            }
                            atrium_rdna4_cmd::graphics::DepthStencilFormat::D24UnormS8Uint => {
                                ((rp.depth_clear.clamp(0.0, 1.0) * 16_777_215.0 + 0.5) as u32)
                                    & 0x00ff_ffff
                            }
                            atrium_rdna4_cmd::graphics::DepthStencilFormat::D16Unorm => {
                                let v = (rp.depth_clear.clamp(0.0, 1.0) * 65_535.0 + 0.5) as u32
                                    & 0xffff;
                                v | (v << 16)
                            }
                        };
                        let htile = st.targets.get(&did).and_then(|t| t.htile.as_ref()).map(|h| (h.va, h.bytes));
                        if let Some((htile_va, htile_bytes)) = htile {
                            use atrium_rdna4_cmd::descriptors::{gfx10_htile_clear_word, GFX10_HTILE_EXPANDED};
                            if !whole {
                                // Edge tiles may hold compressed data a fill
                                // can't see: the DB clears the rect instead.
                                // Its IB goes at once, so what this builder
                                // holds (compute merged ahead of the pass,
                                // which may read this image) goes first.
                                if let Some(b) = rp.rp_builder.take() {
                                    let mut blob = Blob::default();
                                    blob.dw = b.into_dwords().map_err(|e| format!("pre-clear flush: {e}"))?;
                                    blob.pad(8);
                                    st.submit_ib(&blob.dw, ENGINE_GFX, true)?;
                                    let fw = st.gfx10_flush_wait_va()?;
                                    let mut nb = RenderPassBuilder::new();
                                    configure_rp_builder(&mut nb, gfx_binning_for_pass(active_colors, false), fw)?;
                                    rp.rp_builder = Some(nb);
                                }
                                Self::htile_db_clear(st, did, (cx, cy, cw, ch), rp.depth_clear)?;
                            } else {
                                let builder = rp.rp_builder.as_mut().expect("rp_builder initialized");
                                match gfx10_htile_clear_word(rp.depth_clear) {
                                    // A fast clear: every tile says "cleared",
                                    // the texels are left alone.
                                    Some(word) => {
                                        builder
                                            .htile_fill(htile_va, htile_bytes, word)
                                            .map_err(|e| format!("rp.htile_fill failed: {e}"))?;
                                        if let Some(h) = st.targets.get_mut(&did).and_then(|t| t.htile.as_mut()) {
                                            h.clear_depth = rp.depth_clear;
                                        }
                                    }
                                    None => {
                                        builder
                                            .dma_fill(z_va, z_bytes, z_word)
                                            .map_err(|e| format!("rp.dma_fill(depth) failed: {e}"))?;
                                        builder
                                            .htile_fill(htile_va, htile_bytes, GFX10_HTILE_EXPANDED)
                                            .map_err(|e| format!("rp.htile_fill failed: {e}"))?;
                                    }
                                }
                            }
                        } else if !z_dcc && whole && z_bytes >= 4 {
                            rp.rp_builder
                                .as_mut()
                                .expect("rp_builder initialized")
                                .dma_fill(z_va, z_bytes, z_word)
                                .map_err(|e| format!("rp.dma_fill(depth) failed: {e}"))?;
                        } else {
                            let z_px: Vec<u8> = match db_fmt {
                                atrium_rdna4_cmd::graphics::DepthStencilFormat::D16Unorm => {
                                    (z_word as u16).to_le_bytes().to_vec()
                                }
                                _ => z_word.to_le_bytes().to_vec(),
                            };
                            st.fill_target_layer_rect_bytes(
                                did, d_layer, cx, cy, cw, ch, &z_px,
                            )?;
                        }
                    }
                    if need_stencil_clear {
                        if let Some((sva, sbytes)) = s_va_bytes {
                            if whole && sbytes >= 4 {
                                let s_word = u32::from_le_bytes([rp.stencil_clear; 4]);
                                rp.rp_builder
                                    .as_mut()
                                    .expect("rp_builder initialized")
                                    .dma_fill(sva, sbytes, s_word)
                                    .map_err(|e| format!("rp.dma_fill(stencil) failed: {e}"))?;
                            } else {
                                st.fill_stencil_layer_rect(
                                    did,
                                    d_layer,
                                    cx,
                                    cy,
                                    cw,
                                    ch,
                                    rp.stencil_clear,
                                )?;
                            }
                        }
                    }
                }
            }
            Ok(())
        }

        fn ensure_rp_builder_ready<'a>(
            st: &mut DirectState,
            rp: &'a mut ActiveRenderPass,
            comp_blob: &mut Blob,
            comp_has_work: &mut bool,
            comp_flushed: &mut bool,
            comp_wrote_image: &mut bool,
            pending_compute: &mut PendingQueryWrites,
        ) -> Result<&'a mut RenderPassBuilder, String> {
            let active_colors = rp.color_ids.iter().filter(|c| c.is_some()).count();
            let mut inlined_compute = false;
            let mut defer_comp_barrier_after_fast_clear = false;
            let mut defer_cs_flush = false;
            let mut defer_l1 = false;
            if *comp_has_work {
                let need_color_clear = !rp.preserve && rp.color_ids.iter().any(Option::is_some);
                let need_depth_clear = !rp.preserve_depth && rp.depth_id.is_some();
                let need_stencil_clear = !rp.preserve_stencil
                    && rp.depth_id.is_some_and(|did| {
                        st.targets
                            .get(&did)
                            .is_some_and(|t| t.stencil_gpu_va().is_some())
                    });
                let need_any_clear = need_color_clear || need_depth_clear || need_stencil_clear;
                let can_inline_compute = unified_comp_gfx_enabled()
                    && !rp.pass_began
                    && rp.rp_builder.is_none()
                    && (rp.pre_clears_applied
                        || !need_any_clear
                        || Self::can_use_fast_rb_clear(st, rp));
                if can_inline_compute {
                    inlined_compute = true;
                    let binning = gfx_binning_for_pass(active_colors, true);
                    let will_fast_clear = rp.pending_mrt_fast_clear.is_some()
                        || (!rp.pre_clears_applied && Self::can_use_fast_rb_clear(st, rp));
                    let overlap_fc = comp_fastclear_overlap_enabled()
                        && !*comp_wrote_image
                        && will_fast_clear;
                    let fw = st.gfx10_flush_wait_va()?;
                    let mut builder = RenderPassBuilder::new();
                    configure_rp_builder(&mut builder, binning, fw)?;
                    if gfx_hoist_preamble_enabled() {
                        let rings_va = st.ensure_rings_bo()?;
                        builder
                            .emit_preamble_and_rings(rings_va)
                            .map_err(|e| format!("rp.emit_preamble_and_rings failed: {e}"))?;
                    }
                    if overlap_fc {
                        let (stripped_flush, stripped_l1) = comp_blob.strip_trailing_cs_barrier();
                        defer_cs_flush = !*comp_flushed || stripped_flush;
                        defer_l1 = stripped_l1 || !comp_blob.ends_with_acquire_l1();
                        defer_comp_barrier_after_fast_clear = true;
                    }
                    builder
                        .append_compute_blob(&comp_blob.dw)
                        .map_err(|e| format!("rp.append_compute_blob failed: {e}"))?;
                    if !overlap_fc {
                        let need_l1 = !comp_blob.ends_with_acquire_l1();
                        builder
                            .compute_to_gfx_barrier(!*comp_flushed, need_l1)
                            .map_err(|e| format!("rp.compute_to_gfx_barrier failed: {e}"))?;
                    }
                    for (pid, q) in pending_compute.take_all() {
                        rp.pending_queries.push(pid, q);
                    }
                    *comp_blob = Blob::compute();
                    comp_blob.acquire_all();
                    *comp_has_work = false;
                    *comp_flushed = false;
                    *comp_wrote_image = false;
                    rp.rp_builder = Some(builder);
                } else {
                    comp_blob.pad(8);
                    st.submit_ib(&comp_blob.dw, ENGINE_COMPUTE, false)?;
                    pending_compute.commit(|pid, q| st.mark_query_written(pid, q));
                    *comp_blob = Blob::compute();
                    comp_blob.acquire_all();
                    *comp_has_work = false;
                    *comp_flushed = false;
                    *comp_wrote_image = false;
                }
            }
            Self::apply_rp_pre_clears(st, rp, true)?;
            if !rp.pass_began {
                let rings_va = st.ensure_rings_bo()?;
                let pass_samples = if rp.sample_count == 0 {
                    1
                } else {
                    rp.sample_count
                };
                let (_, active_slots) = super::compute_mrt_remap(&rp.color_ids);
                let mut color_atts = Vec::with_capacity(active_slots.len());
                for orig in active_slots {
                    let Some(cid) = rp.color_ids[orig] else {
                        continue;
                    };
                    let t = st
                        .targets
                        .get(&cid)
                        .ok_or_else(|| format!("unknown color attachment {}", cid.raw()))?;
                    if t.samples != pass_samples {
                        return Err(format!(
                            "color attachment {} sample count {} != render pass {}",
                            cid.raw(),
                            t.samples,
                            pass_samples
                        ));
                    }
                    let fmt = match t.kind {
                        DirectImageKind::Color { cb_format, .. } => cb_format,
                        _ => {
                            return Err(format!(
                                "image {} cannot be used as color attachment",
                                cid.raw()
                            ))
                        }
                    };
                    let layer = rp.layer()?;
                    let mip = rp.base_mip;
                    let (att_va, att_w, att_h, mip_pitch) = if t.tiled_64kb && (t.mip_levels > 1 || t.layers_named()) {
                        // A tiled image's mips and layers: the CB takes the
                        // image's address, mip 0's extent and the counts,
                        // and places the level and layer itself. SLICE_MAX is
                        // the layer too: no shader can choose another (the
                        // driver offers no geometry shaders or
                        // shaderOutputLayer), and a multiview pass draws
                        // each view's layer apart.
                        if layer >= t.array_layers {
                            return Err(format!("colour attachment {} layer {layer} is past its {}", cid.raw(), t.array_layers));
                        }
                        (t.gpu_va(), t.width, t.height, 0)
                    } else if mip != 0 {
                        // A linear image's mip: its own rows, at its own
                        // offset, the level's extent as laid out (each side
                        // shifted down, rounded up). The gfx10 CB has no
                        // pitch register and takes the pitch from that width,
                        // which must then give the level's pitch; the GFX12
                        // one takes any 256-byte multiple.
                        if t.tiled_64kb {
                            return Err(format!("colour attachment {} mip {mip} of a one-mip tiled image", cid.raw()));
                        }
                        let (sub_off, w, h, pitch) = super::super::direct_wave_a::gfx10_colour_mip_rows(
                            &t.layout,
                            t.width,
                            t.height,
                            mip,
                            layer,
                            t.array_layers.max(1),
                            fmt.bytes_per_pixel(),
                        )
                        .map_err(|e| format!("colour attachment {} {e}", cid.raw()))?;
                        let va = t.gpu_va().checked_add(sub_off).ok_or("colour mip attachment VA overflow")?;
                        if va & 0xff != 0 {
                            return Err(format!("colour attachment {} mip {mip} is not 256-byte aligned", cid.raw()));
                        }
                        (va, w, h, pitch)
                    } else if layer != 0 && t.array_layers > 1 {
                        let (sub_off, _, _, _) =
                            image_subresource_offset(&t.layout, 0, layer, t.array_layers)?;
                        (
                            t.gpu_va()
                                .checked_add(sub_off)
                                .ok_or("multiview color attachment VA overflow")?,
                            t.width,
                            t.height,
                            0,
                        )
                    } else {
                        (t.gpu_va(), t.width, t.height, 0)
                    };
                    // The gfx1036 CB writes a tiled colour target as
                    // SW_64KB_R_X: the image must have been allocated so.
                    if target::is_gfx10()
                        && t.tiled_64kb
                        && t.sw_mode != atrium_rdna4_cmd::descriptors::SW_MODE_GFX10_64KB_R_X
                    {
                        return Err(format!(
                            "colour attachment {} is tiled with swizzle {}, not SW_64KB_R_X",
                            cid.raw(),
                            t.sw_mode
                        ));
                    }
                    color_atts.push(ColorAttachment {
                        va: att_va,
                        width: att_w,
                        height: att_h,
                        pitch_bytes: if t.tiled_64kb { 0 } else if mip != 0 { mip_pitch } else { t.pitch_bytes },
                        format: fmt,
                        sample_count: t.samples,
                        tiled_64kb: t.tiled_64kb,
                        dcc: t.dcc,
                        mip_level: if t.tiled_64kb { mip } else { 0 },
                        mip_levels: if t.tiled_64kb { t.mip_levels.max(1) } else { 1 },
                        layer: if t.layers_named() { layer } else { 0 },
                        layers: if t.layers_named() { t.array_layers } else { 1 },
                    });
                }
                let depth_att = if let Some(did) = rp.depth_id {
                    let t = st
                        .targets
                        .get(&did)
                        .ok_or_else(|| format!("unknown depth attachment {}", did.raw()))?;
                    if t.samples != pass_samples {
                        return Err(format!(
                            "depth attachment {} sample count {} != render pass {}",
                            did.raw(),
                            t.samples,
                            pass_samples
                        ));
                    }
                    let fmt = t
                        .kind
                        .depth_format()
                        .ok_or_else(|| format!("image {} is not a depth image", did.raw()))?;
                    if !t.tiled_64kb {
                        return Err(format!(
                            "depth attachment {} must be SW_64KB_2D tiled (single-mip or DEPTH_STENCIL_ATTACHMENT)",
                            did.raw()
                        ));
                    }
                    let layer = rp.depth_layer()?;
                    let z_va = if layer != 0 && t.array_layers > 1 {
                        let (sub_off, _, _, _) =
                            image_subresource_offset(&t.layout, 0, layer, t.array_layers)?;
                        t.gpu_va()
                            .checked_add(sub_off)
                            .ok_or("multiview depth attachment VA overflow")?
                    } else {
                        t.gpu_va()
                    };
                    let s_va = if let Some(base_sva) = t.stencil_gpu_va() {
                        if layer != 0 && t.array_layers > 1 {
                            let (s_off, _) = stencil_layer_offset(
                                t.stencil_one_layer_bytes,
                                t.stencil_bytes,
                                layer,
                                t.array_layers,
                            )?;
                            Some(
                                base_sva
                                    .checked_add(s_off)
                                    .ok_or("multiview stencil attachment VA overflow")?,
                            )
                        } else {
                            Some(base_sva)
                        }
                    } else {
                        None
                    };
                    Some(DepthStencilAttachment {
                        z_read_va: z_va,
                        z_write_va: z_va,
                        stencil_read_va: s_va,
                        stencil_write_va: s_va,
                        width: t.width,
                        height: t.height,
                        format: fmt,
                        sample_count: t.samples,
                    })
                } else {
                    None
                };

                let binning = gfx_binning_for_pass(active_colors, inlined_compute);
                let fw = st.gfx10_flush_wait_va()?;
                let builder = rp.rp_builder.get_or_insert_with(RenderPassBuilder::new);
                configure_rp_builder(builder, binning, fw)?;
                if !rp.leading_timestamps.is_empty() && gfx_hoist_preamble_enabled() {
                    builder
                        .emit_preamble_and_rings(rings_va)
                        .map_err(|e| format!("rp.emit_preamble_and_rings(leading) failed: {e}"))?;
                }
                for (va, pool_id, query) in rp.leading_timestamps.drain(..) {
                    builder
                        .write_timestamp(va)
                        .map_err(|e| format!("rp.write_timestamp(leading) failed: {e}"))?;
                    rp.pending_queries.push(pool_id, query);
                }
                let depth_htile = rp.depth_id.and_then(|did| st.targets.get(&did)).and_then(|t| {
                    t.htile.as_ref().map(|h| atrium_rdna4_cmd::graphics::DepthHtile {
                        va: h.va,
                        clear_depth: h.clear_depth,
                        decompress: false,
                    })
                });
                builder
                    .set_depth_htile(depth_htile)
                    .map_err(|e| format!("set_depth_htile failed: {e}"))?;
                builder
                    .begin_render_pass(&RenderPassDesc {
                        rings_va,
                        width: rp.width,
                        height: rp.height,
                        color_attachments: color_atts,
                        depth_stencil: depth_att,
                        sample_count: pass_samples,
                    })
                    .map_err(|e| format!("begin_render_pass failed: {e}"))?;
                let mut full_vp_emitted = false;
                let fast_clear_req = if rp.pending_fast_clear {
                    rp.pending_fast_clear = false;
                    let use_fp16_clear =
                        rp.color_ids.first().and_then(|c| c.as_ref()).is_some_and(|cid| {
                            st.targets.get(cid).is_some_and(|t| {
                                matches!(
                                    t.kind,
                                    DirectImageKind::Color { cb_format, .. }
                                        if !target::is_gfx10() && cb_format.prefers_fp16_export()
                                )
                            })
                        });
                    let mut vs_fc_push_bytes = [0u8; MAX_PUSH_BYTES];
                    vs_fc_push_bytes[16..20].copy_from_slice(&rp.depth_clear.to_le_bytes());
                    let mut ps_fc_push_bytes = [0u8; MAX_PUSH_BYTES];
                    if use_fp16_clear {
                        let cw = [rp.clear_f32.map(f32::to_bits), [0; 4], [0; 4], [0; 4]];
                        pack_fast_clear_ps_bytes(&cw, 1, 1, 0, &mut ps_fc_push_bytes);
                    } else {
                        for (i, c) in rp.clear_f32.iter().enumerate() {
                            ps_fc_push_bytes[i * 4..(i + 1) * 4].copy_from_slice(&c.to_le_bytes());
                        }
                    }
                    st.ensure_fast_clear_pipeline()?;
                    let (need_push_slot, state, vs_abi, ps_abi, safe) = {
                        let fc = st
                            .fast_clear_pipeline
                            .as_ref()
                            .expect("fast_clear_pipeline initialized");
                        let mut s = fc.base_state.clone();
                        let (ps_abi_sel, safe) = if use_fp16_clear {
                            s.ps_va = fc.ps_fp16_va;
                            s.ps_vgprs = fc.ps_fp16_vgprs;
                            s.ps_lds_bytes = fc.ps_fp16_lds_bytes;
                            s.ps_scratch = fc.ps_fp16_scratch;
                            s.ps_fp16_export_mask = 1;
                            (fc.ps_fp16_abi.clone(), fc.ps_fp16_wave64_safe)
                        } else {
                            (fc.ps_abi.clone(), fc.ps_wave64_safe)
                        };
                        let need_slot = fc.vs_abi.inline_push_dwords == 0
                            || ps_abi_sel.inline_push_dwords == 0;
                        (need_slot, s, fc.vs_abi.clone(), ps_abi_sel, safe)
                    };
                    let clear_push_va = if need_push_slot {
                        Some(st.write_fast_clear_push_slot_bytes(
                            &ps_fc_push_bytes,
                            rp.depth_clear,
                            false,
                        )?)
                    } else {
                        None
                    };
                    Some((
                        clear_push_va,
                        clear_push_va,
                        vs_fc_push_bytes,
                        ps_fc_push_bytes,
                        state,
                        vs_abi,
                        ps_abi,
                        safe,
                        rp.depth_id.is_some(),
                    ))
                } else if let Some(mrt_clear) = rp.pending_mrt_fast_clear.take() {
                    let num_outputs = rp.color_ids.len();
                    let mut vs_fc_push_bytes = [0u8; MAX_PUSH_BYTES];
                    vs_fc_push_bytes[..4].copy_from_slice(&mrt_clear.depth_clear.to_le_bytes());
                    let mut fp16_mask = 0u8;
                    let mut single_ch_mask = 0u8;
                    for (i, cid_opt) in rp.color_ids.iter().enumerate().take(4) {
                        if let Some(cid) = cid_opt {
                            if let Some(t) = st.targets.get(cid) {
                                if let DirectImageKind::Color { cb_format, .. } = t.kind {
                                    let bit = 1u8 << (i as u8);
                                    if !target::is_gfx10() && cb_format.prefers_fp16_export() {
                                        fp16_mask |= bit;
                                    } else if matches!(
                                        cb_format,
                                        ColorFormat::R32Uint
                                            | ColorFormat::R32Sint
                                            | ColorFormat::R32Sfloat
                                    ) {
                                        single_ch_mask |= bit;
                                    }
                                }
                            }
                        }
                    }
                    let mut ps_fc_push_bytes = [0u8; MAX_PUSH_BYTES];
                    pack_fast_clear_ps_bytes(
                        &mrt_clear.color_words,
                        num_outputs,
                        fp16_mask,
                        single_ch_mask,
                        &mut ps_fc_push_bytes,
                    );
                    st.ensure_fast_clear_mrt_pipeline(num_outputs, fp16_mask, single_ch_mask)?;
                    let (need_push_slot, state, vs_abi, ps_abi, safe) = {
                        let fc = st
                            .fast_clear_mrt_pipelines
                            .get(&(num_outputs, fp16_mask, single_ch_mask))
                            .expect("fast_clear_mrt_pipeline initialized");
                        let need_slot = fc.vs_abi.inline_push_dwords == 0
                            || fc.ps_abi.inline_push_dwords == 0;
                        let mut s = fc.base_state.clone();
                        let all_mask = (1u8 << num_outputs) - 1;
                        if mrt_clear.color_mask != all_mask {
                            s.blend_attachments = (0..num_outputs)
                                .map(|i| BlendAttachmentState {
                                    color_write_mask: if (mrt_clear.color_mask & (1u8 << (i as u8))) != 0 {
                                        0xf
                                    } else {
                                        0
                                    },
                                    ..BlendAttachmentState::default()
                                })
                                .collect();
                        }
                        (need_slot, s, fc.vs_abi.clone(), fc.ps_abi.clone(), fc.ps_wave64_safe)
                    };
                    let (vs_clear_push_va, ps_clear_push_va) = if need_push_slot {
                        let base_va = st.write_fast_clear_push_slot_bytes(
                            &ps_fc_push_bytes,
                            mrt_clear.depth_clear,
                            true,
                        )?;
                        (Some(base_va + 64), Some(base_va))
                    } else {
                        (None, None)
                    };
                    Some((
                        vs_clear_push_va,
                        ps_clear_push_va,
                        vs_fc_push_bytes,
                        ps_fc_push_bytes,
                        state,
                        vs_abi,
                        ps_abi,
                        safe,
                        mrt_clear.clear_depth,
                    ))
                } else {
                    None
                };
                if let Some((vs_clear_push_va, ps_clear_push_va, vs_fc_push_bytes, ps_fc_push_bytes, mut clear_state, vs_abi, ps_abi, ps_wave64_safe, clear_depth)) =
                    fast_clear_req
                {
                    clear_state.ps_wave32 = !(ps_wave64_enabled() && ps_wave64_safe);
                    clear_state.ps_sched_tune = ps_sched_tune_enabled();
                    clear_state.vs_user_sgprs = build_vs_user_sgprs_with_push(
                        &vs_abi,
                        rings_va,
                        0,
                        0,
                        rp.view_index,
                        &HashMap::new(),
                        None,
                        vs_clear_push_va,
                        &vs_fc_push_bytes,
                        None,
                    )?;
                    clear_state.ps_user_sgprs = build_ps_user_sgprs_with_push(
                        &ps_abi,
                        rp.view_index,
                        &HashMap::new(),
                        None,
                        ps_clear_push_va,
                        &ps_fc_push_bytes,
                    )?;
                    if clear_depth {
                        clear_state.depth_stencil.depth_test_enable = true;
                        clear_state.depth_stencil.depth_write_enable = true;
                        clear_state.depth_stencil.depth_compare_op = CompareOp::Always;
                    }
                    builder
                        .set_pipeline(&clear_state)
                        .map_err(|e| format!("fast clear set_pipeline failed: {e}"))?;
                    builder
                        .draw(3, 1, 0, 0)
                        .map_err(|e| format!("fast clear draw failed: {e}"))?;
                    if defer_comp_barrier_after_fast_clear {
                        builder
                            .compute_to_gfx_barrier_in_pass(defer_cs_flush, defer_l1)
                            .map_err(|e| format!("rp.compute_to_gfx_barrier_in_pass failed: {e}"))?;
                        defer_comp_barrier_after_fast_clear = false;
                    }
                    full_vp_emitted = true;
                }
                if defer_comp_barrier_after_fast_clear {
                    builder
                        .compute_to_gfx_barrier_in_pass(defer_cs_flush, defer_l1)
                        .map_err(|e| format!("rp.compute_to_gfx_barrier_in_pass(fallback) failed: {e}"))?;
                }
                let full_vp = Viewport::full(rp.width, rp.height);
                let full_sc = Scissor::full(rp.width, rp.height);
                if !(full_vp_emitted
                    && wave29_opt_enabled()
                    && rp.viewport == full_vp
                    && rp.scissor == full_sc)
                {
                    builder
                        .set_viewport_scissor(rp.viewport, rp.scissor)
                        .map_err(|e| format!("set_viewport_scissor failed: {e}"))?;
                }
                rp.pass_began = true;
                rp.dirty_pipeline = true;
                rp.cached_draw = None;
            }
            Ok(rp.rp_builder.as_mut().expect("rp_builder initialized"))
        }

        fn finish_rp_builder(
            rp: &mut ActiveRenderPass,
        ) -> Result<Option<(RenderPassBuilder, PendingQueryWrites)>, String> {
            if let Some(mut builder) = rp.rp_builder.take() {
                if rp.pass_began {
                    if gfx_defer_flush_enabled() {
                        builder
                            .end_render_pass_deferred_flush()
                            .map_err(|e| format!("end_render_pass_deferred_flush failed: {e}"))?;
                    } else {
                        builder
                            .end_render_pass()
                            .map_err(|e| format!("end_render_pass failed: {e}"))?;
                    }
                }
                rp.pass_began = false;
                rp.pending_fast_clear = false;
                rp.pending_mrt_fast_clear = None;
                rp.dirty_pipeline = true;
                rp.desc_dirty = true;
                rp.vb_dirty = true;
                rp.cached_draw = None;
                rp.preserve = true;
                let pq = std::mem::take(&mut rp.pending_queries);
                Ok(Some((builder, pq)))
            } else {
                Ok(None)
            }
        }

        /// Clear `rect` of a depth image that has HTILE to `depth` through
        /// the DB, as radv clears part of one: a depth-only pass drawing the
        /// fast-clear triangle with the test `ALWAYS`, writes on and the
        /// scissor on `rect`, submitted at once. The DB keeps the HTILE in
        /// step with the texels, which a host fill of a rect can't (tiles at
        /// its edge may hold compressed data). The caller has submitted
        /// everything before it; this returns once the clear has landed.
        fn htile_db_clear(
            st: &mut DirectState,
            did: ResourceId,
            rect: (u32, u32, u32, u32),
            depth: f32,
        ) -> Result<(), String> {
            let (depth_att, htile, (w, h)) = {
                let t = st.targets.get(&did).ok_or("HTILE clear: missing depth target")?;
                let h = t.htile.as_ref().ok_or("HTILE clear: the image has no HTILE")?;
                let format = t.kind.depth_format().ok_or("HTILE clear: not a depth image")?;
                (
                    DepthStencilAttachment {
                        z_read_va: t.gpu_va(),
                        z_write_va: t.gpu_va(),
                        stencil_read_va: None,
                        stencil_write_va: None,
                        width: t.width,
                        height: t.height,
                        format,
                        sample_count: 1,
                    },
                    atrium_rdna4_cmd::graphics::DepthHtile { va: h.va, clear_depth: h.clear_depth, decompress: false },
                    (t.width, t.height),
                )
            };
            let (x, y, cw, ch) = rect;
            if cw == 0 || ch == 0 || x.checked_add(cw).is_none_or(|e| e > w) || y.checked_add(ch).is_none_or(|e| e > h) {
                return Err("HTILE clear: the rect is outside the image".into());
            }
            if !depth.is_finite() {
                return Err("HTILE clear: the depth is not finite".into());
            }
            let rings_va = st.ensure_rings_bo()?;
            st.ensure_fast_clear_pipeline()?;
            let (mut state, vs_abi, ps_abi) = {
                let fc = st.fast_clear_pipeline.as_ref().ok_or("fast clear pipeline missing")?;
                (fc.base_state.clone(), fc.vs_abi.clone(), fc.ps_abi.clone())
            };
            let mut vs_push = [0u8; MAX_PUSH_BYTES];
            vs_push[16..20].copy_from_slice(&depth.clamp(0.0, 1.0).to_le_bytes());
            let ps_push = [0u8; MAX_PUSH_BYTES];
            // Both callers have submitted everything before this, so no
            // unsubmitted work holds a fast-clear slot: start at 0, and the
            // slots are free again once the clear has landed. However many
            // clears a frame makes, none runs out of slots.
            st.fast_clear_slot = 0;
            let push_va = if vs_abi.inline_push_dwords == 0 || ps_abi.inline_push_dwords == 0 {
                Some(st.write_fast_clear_push_slot_bytes(&ps_push, depth.clamp(0.0, 1.0), false)?)
            } else {
                None
            };
            state.vs_user_sgprs = build_vs_user_sgprs_with_push(
                &vs_abi,
                rings_va,
                0,
                0,
                0,
                &HashMap::new(),
                None,
                push_va,
                &vs_push,
                None,
            )?;
            state.ps_user_sgprs =
                build_ps_user_sgprs_with_push(&ps_abi, 0, &HashMap::new(), None, push_va, &ps_push)?;
            // No colour target: the PS's export goes nowhere.
            state.blend_attachments = Vec::new();
            state.depth_stencil.depth_test_enable = true;
            state.depth_stencil.depth_write_enable = true;
            state.depth_stencil.depth_compare_op = CompareOp::Always;
            let fw = st.gfx10_flush_wait_va()?;
            let mut b = RenderPassBuilder::new();
            configure_rp_builder(&mut b, gfx_binning_for_pass(0, false), fw)?;
            b.set_depth_htile(Some(htile)).map_err(|e| format!("HTILE clear: {e}"))?;
            b.begin_render_pass(&RenderPassDesc {
                rings_va,
                width: w,
                height: h,
                color_attachments: Vec::new(),
                depth_stencil: Some(depth_att),
                sample_count: 1,
            })
            .map_err(|e| format!("HTILE clear: begin_render_pass failed: {e}"))?;
            b.set_pipeline(&state).map_err(|e| format!("HTILE clear: set_pipeline failed: {e}"))?;
            b.set_viewport_scissor(Viewport::full(w, h), Scissor { x, y, width: cw, height: ch })
                .map_err(|e| format!("HTILE clear: set_viewport_scissor failed: {e}"))?;
            b.draw(3, 1, 0, 0).map_err(|e| format!("HTILE clear: draw failed: {e}"))?;
            b.end_render_pass().map_err(|e| format!("HTILE clear: end_render_pass failed: {e}"))?;
            let mut blob = Blob::default();
            blob.dw = b.into_dwords().map_err(|e| format!("HTILE clear: {e}"))?;
            blob.pad(8);
            st.submit_ib(&blob.dw, ENGINE_GFX, true)?;
            st.fast_clear_slot = 0;
            log::debug!("depth image {}: HTILE clear of {cw}x{ch} at ({x}, {y}) to {depth} through the DB", did.raw());
            Ok(())
        }

        fn flush_rp_builder(st: &mut DirectState, rp: &mut ActiveRenderPass) -> Result<(), String> {
            if let Some((builder, mut pq)) = Self::finish_rp_builder(rp)? {
                let dw = builder
                    .into_dwords()
                    .map_err(|e| format!("render pass finish failed: {e}"))?;
                let mut gfx_blob = Blob::default();
                gfx_blob.dw = dw;
                gfx_blob.pad(8);
                st.submit_ib(&gfx_blob.dw, ENGINE_GFX, true)?;
                st.fast_clear_slot = 0;
                pq.commit(|pid, q| st.mark_query_written(pid, q));
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        fn prepare_draw_pipeline(
            st: &mut DirectState,
            rp: &mut ActiveRenderPass,
            bound_graphics: Option<ResourceId>,
            bound_desc: &BoundDescriptors,
            push_data: &[u8; MAX_PUSH_BYTES],
            push_high_water: usize,
            push_dirty: &mut bool,
            last_push_va: &mut Option<u64>,
            push_slot: &mut usize,
            push_cursor: &mut usize,
            desc_slot: &mut usize,
            desc_slab_cursor: &mut usize,
            vb_table_slot: &mut usize,
            bound_vbs: &HashMap<u32, (u64, u64)>,
            bound_ib_type: Option<IndexType>,
            base_vertex: u32,
            base_instance: u32,
            draw_bounds: Option<(u32, u32, bool, i32)>,
            comp_blob: &mut Blob,
            comp_has_work: &mut bool,
            comp_flushed: &mut bool,
            comp_wrote_image: &mut bool,
            pending_compute: &mut PendingQueryWrites,
        ) -> Result<(), String> {
            let gid = bound_graphics.ok_or("Draw without bound graphics pipeline")?;
            if gfx_fast_draw_enabled()
                && !rp.dirty_pipeline
                && !rp.desc_dirty
                && !rp.vb_dirty
                && rp.pass_began
                && rp.rp_builder.is_some()
            {
                let cached_hit = rp
                    .cached_draw
                    .as_ref()
                    .filter(|c| c.pipeline_id == gid)
                    .map(|c| {
                        (
                            c.vs_push_sgpr_offset,
                            c.ps_push_sgpr_offset,
                            c.vs_inline_push_dwords,
                            c.ps_inline_push_dwords,
                            c.inline_push_dirty,
                            c.vs_base_vertex_sgpr_offset,
                            c.last_base_vertex,
                            c.last_verified_bounds,
                        )
                    });
                if let Some((
                    vs_push_off,
                    ps_push_off,
                    vs_inline_dwords,
                    ps_inline_dwords,
                    inline_dirty,
                    base_off_opt,
                    last_bv,
                    last_bounds,
                )) = cached_hit
                {
                    if let Some((vtx_count, inst_count, indexed, vertex_offset)) = draw_bounds {
                        let bounds_key = (
                            base_vertex,
                            vtx_count,
                            base_instance,
                            inst_count,
                            indexed,
                            vertex_offset,
                        );
                        if !(wave29_opt_enabled() && last_bounds == Some(bounds_key)) {
                            let cached_ref = rp.cached_draw.as_ref().expect("checked cached_draw");
                            if cached_ref.vertex_buffer_sizes {
                                for &b in &cached_ref.vb_bindings {
                                    if !bound_vbs.contains_key(&b) {
                                        return Err(format!("missing bound vertex buffer for binding {b}"));
                                    }
                                }
                            } else {
                                validate_draw_vertex_bounds(
                                    &cached_ref.vertex_attrs,
                                    &cached_ref.vb_bindings,
                                    bound_vbs,
                                    base_vertex,
                                    vtx_count,
                                    base_instance,
                                    inst_count,
                                    indexed,
                                    vertex_offset,
                                )?;
                            }
                            if let Some(ref mut c) = rp.cached_draw {
                                c.last_verified_bounds = Some(bounds_key);
                            }
                        }
                    }
                    let vs_needs_ring = vs_push_off.is_some() && vs_inline_dwords == 0;
                    let ps_needs_ring = ps_push_off.is_some() && ps_inline_dwords == 0;
                    let need_push_ring = vs_needs_ring || ps_needs_ring;
                    let ring_stale = need_push_ring && (*push_dirty || last_push_va.is_none());
                    let inline_stale =
                        inline_dirty && (vs_inline_dwords > 0 || ps_inline_dwords > 0);
                    let dense_push = wave29_opt_enabled();
                    let can_emit_push_in_place = !ring_stale
                        || has_push_ring_space(
                            *push_cursor,
                            *push_slot,
                            push_high_water,
                            dense_push,
                            MAX_PUSH_BYTES,
                            PUSH_RING_BYTES as usize,
                        );
                    if can_emit_push_in_place {
                        let new_push_va = if ring_stale {
                            let (off, n) = alloc_push_ring_offset(
                                push_cursor,
                                push_slot,
                                push_high_water,
                                dense_push,
                                MAX_PUSH_BYTES,
                                PUSH_RING_BYTES as usize,
                            )
                            .ok_or("push ring allocation failed despite capacity check")?;
                            let va = st.write_push_bytes(off, push_data, n)?;
                            *push_dirty = false;
                            *last_push_va = Some(va);
                            Some(va)
                        } else {
                            None
                        };
                        let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                        if let Some(va) = new_push_va {
                            let pair = [va as u32, (va >> 32) as u32];
                            if vs_needs_ring {
                                if let Some(off) = vs_push_off {
                                    builder
                                        .set_vs_user_sgprs(off, &pair)
                                        .map_err(|e| format!("fast set_vs_user_sgprs(push) failed: {e}"))?;
                                }
                            }
                            if ps_needs_ring {
                                if let Some(off) = ps_push_off {
                                    builder
                                        .set_ps_user_sgprs(off, &pair)
                                        .map_err(|e| format!("fast set_ps_user_sgprs(push) failed: {e}"))?;
                                }
                            }
                        }
                        if inline_stale {
                            if vs_inline_dwords > 0 {
                                if let Some(off) = vs_push_off {
                                    let words = pack_inline_push_words(push_data, vs_inline_dwords);
                                    builder
                                        .set_vs_user_sgprs(off, &words)
                                        .map_err(|e| format!("fast set_vs_user_sgprs(inline push) failed: {e}"))?;
                                }
                            }
                            if ps_inline_dwords > 0 {
                                if let Some(off) = ps_push_off {
                                    let words = pack_inline_push_words(push_data, ps_inline_dwords);
                                    builder
                                        .set_ps_user_sgprs(off, &words)
                                        .map_err(|e| format!("fast set_ps_user_sgprs(inline push) failed: {e}"))?;
                                }
                            }
                        }
                        if let Some(base_off) = base_off_opt {
                            if base_vertex != last_bv {
                                builder
                                    .set_vs_user_sgprs(u32::from(base_off), &[base_vertex])
                                    .map_err(|e| format!("fast set_vs_user_sgprs(base_vertex) failed: {e}"))?;
                                if let Some(ref mut c) = rp.cached_draw {
                                    c.last_base_vertex = base_vertex;
                                }
                            }
                        }
                        if inline_stale {
                            if let Some(ref mut c) = rp.cached_draw {
                                c.inline_push_dirty = false;
                            }
                        }
                        return Ok(());
                    }
                }
            }
            let (
                mut vs_abi,
                ps_abi,
                mut vs_scratch_dwords,
                fs_f32_output_mask,
                fs_output_comps,
                mut gfx_state,
                static_depth_bias,
                mut vertex_attrs,
                depth_unused,
                stencil_unused,
                static_cwe_mask,
                dynamic_vertex_input,
            ) = {
                let p = st
                    .graphics_pipelines
                    .get(&gid)
                    .ok_or("bound graphics pipeline disappeared")?;
                (
                    p.vs_abi.clone(),
                    p.ps_abi.clone(),
                    p.vs_scratch_dwords,
                    p.fs_f32_output_mask,
                    p.fs_output_comps,
                    p.base_state.clone(),
                    p.static_depth_bias,
                    p.vertex_attrs.clone(),
                    p.depth_attachment_unused,
                    p.stencil_attachment_unused,
                    p.color_write_enable_mask,
                    p.dynamic_vertex_input,
                )
            };
            if dynamic_vertex_input || !rp.dyn_state.vb_strides.is_empty() {
                let mut active_attrs = if dynamic_vertex_input {
                    rp.dyn_state.vertex_input.clone().unwrap_or_default()
                } else {
                    vertex_attrs.clone()
                };
                for &(binding, stride) in &rp.dyn_state.vb_strides {
                    for attr in &mut active_attrs {
                        if u32::from(attr.binding) == binding {
                            attr.stride = stride;
                        }
                    }
                }
                let cached_vs = {
                    let p = st
                        .graphics_pipelines
                        .get(&gid)
                        .ok_or("bound graphics pipeline disappeared")?;
                    p.vs_variants.get(&active_attrs).map(|v| {
                        v.apply_to_state(&mut gfx_state);
                        (v.vs_abi.clone(), v.vs_scratch_dwords)
                    })
                };
                match cached_vs {
                    Some((v_abi, v_scratch)) => {
                        vs_abi = v_abi;
                        vs_scratch_dwords = v_scratch;
                    }
                    None => {
                    let (vs_spirv, vs_spec_overrides, cached_vs_func, fs_ps_inputs, ps_primitive_id, robust_buffer_access) = {
                        let p = st
                            .graphics_pipelines
                            .get(&gid)
                            .ok_or("bound graphics pipeline disappeared")?;
                        (
                            p.vs_spirv.clone(),
                            p.vs_spec_overrides.clone(),
                            p.vs_func.clone(),
                            p.fs_ps_inputs.clone(),
                            p.ps_primitive_id,
                            p.robust_buffer_access,
                        )
                    };
                    let want_w31_spill = rt_wave31_bvh_spill_enabled();
                    let want_inline_push = inline_push_enabled();
                    let (vs_bin, _) = compile_or_lookup_vs(
                        &vs_spirv,
                        &vs_spec_overrides,
                        cached_vs_func.as_ref(),
                        &active_attrs,
                        ps_primitive_id,
                        want_w31_spill,
                        want_inline_push,
                        robust_buffer_access,
                    )?;
                        let (vs_bo, vs_va) = st.alloc_exec_code(&vs_bin.code)?;
                        apply_vs_bin_to_graphics_state(
                            &mut gfx_state,
                            vs_va,
                            &vs_bin,
                            &fs_ps_inputs,
                        )?;
                        vs_abi = vs_bin.abi.clone();
                        vs_scratch_dwords = vs_bin.scratch_dwords;
                        if let Some(p) = st.graphics_pipelines.get_mut(&gid) {
                            p.vs_variants.insert(
                                active_attrs.clone(),
                                CompiledVsVariant {
                                    _code_bo: vs_bo,
                                    vs_va,
                                    vs_abi: vs_bin.abi,
                                    vs_vgprs: gfx_state.vs_vgprs,
                                    vs_lds_bytes: gfx_state.vs_lds_bytes,
                                    vs_scratch: gfx_state.vs_scratch,
                                    vs_scratch_dwords: vs_bin.scratch_dwords,
                                    vs_export_count: gfx_state.vs_export_count,
                                    varyings: gfx_state.varyings.clone(),
                                    vs_base_vertex_sgpr_offset: gfx_state.vs_base_vertex_sgpr_offset,
                                    vs_draw_index_sgpr_offset: gfx_state.vs_draw_index_sgpr_offset,
                                    vs_view_index_sgpr_offset: gfx_state.vs_view_index_sgpr_offset,
                                },
                            );
                        }
                    }
                }
                vertex_attrs = active_attrs;
            }
            let (mrt_remap, active_slots) = super::compute_mrt_remap(&rp.color_ids);
            let mut fp16_mask = 0u8;
            let mut ps_col_export_comps = [0u8; atrium_rdna4_cmd::graphics::MAX_COLOR_ATTACHMENTS];
            for (phys, &orig) in active_slots.iter().enumerate() {
                ps_col_export_comps[phys] = fs_output_comps.get(orig).copied().unwrap_or(0);
                if let Some(cid) = rp.color_ids[orig] {
                    if let Some(t) = st.targets.get(&cid) {
                        if let DirectImageKind::Color { cb_format, .. } = t.kind {
                            if cb_format.prefers_fp16_export()
                                && (fs_f32_output_mask & (1u8 << (orig as u8))) != 0
                                && (!target::is_gfx10() || gfx10_fp16_export_enabled())
                            {
                                fp16_mask |= 1u8 << (phys as u8);
                            }
                        }
                    }
                }
            }
            rp.dyn_state.apply_blend_overrides(&mut gfx_state.blend_attachments);
            let cwe_mask = rp.dyn_state.color_write_enable_mask.unwrap_or(static_cwe_mask);
            apply_color_write_enable_mask(
                &mut gfx_state.blend_attachments,
                rp.color_ids.len(),
                cwe_mask,
            );
            if mrt_remap != [0, 1, 2, 3] {
                gfx_state.blend_attachments = super::compact_blend_attachments(
                    &gfx_state.blend_attachments,
                    &active_slots,
                );
            }
            let want_ps_wave64 = ps_wave64_enabled();
            let want_ps_fma_mix = ps_fma_mix_enabled() && fp16_mask != 0 && !target::is_gfx10();
            let cached_variant = {
                let p = st
                    .graphics_pipelines
                    .get(&gid)
                    .ok_or("bound graphics pipeline disappeared")?;
                p.fs_variants
                    .get(&(fp16_mask, want_ps_wave64, want_ps_fma_mix, mrt_remap))
                    .map(|v| (v.ps_va, v.ps_vgprs, v.ps_lds_bytes, v.ps_scratch, v.ps_scratch_dwords, v.ps_wave64_safe))
            };
            let (ps_va, ps_vgprs, ps_lds_bytes, ps_scratch, ps_scratch_dwords, ps_wave64_safe) = match cached_variant {
                Some(v) => v,
                None => {
                    let (cached_fs_func, fs_spirv, fs_spec_overrides, robust_buffer_access) = {
                        let p = st
                            .graphics_pipelines
                            .get(&gid)
                            .ok_or("bound graphics pipeline disappeared")?;
                        (
                            p.fs_func.clone(),
                            p.fs_spirv.clone(),
                            p.fs_spec_overrides.clone(),
                            p.robust_buffer_access,
                        )
                    };
                    let want_w31_spill = rt_wave31_bvh_spill_enabled();
                    let want_inline_push = inline_push_enabled();
                    let fs_spec_key = encode_spec_overrides_key(&fs_spec_overrides);
                    let fs_key = isa_cache::compute_cache_key(
                        b"graphics-fs-v14",
                        &[
                            &fs_spirv,
                            &fs_spec_key,
                            &[
                                fp16_mask,
                                u8::from(want_ps_wave64),
                                u8::from(want_ps_fma_mix),
                                u8::from(want_w31_spill),
                                u8::from(want_inline_push),
                                u8::from(robust_buffer_access),
                            ],
                            &mrt_remap,
                        ],
                    );
                    let fs_bin = if let Some(hit) = isa_cache::lookup(&fs_key) {
                        hit.binary
                    } else {
                        let fs_func = match cached_fs_func {
                            Some(f) => f,
                            None => compile_spirv_to_gir_with_spec(&fs_spirv, &fs_spec_overrides)?,
                        };
                        let bin = compile_rdna4_with_fp16(
                            &fs_func,
                            &CompilerOptions {
                                ps_wave64: want_ps_wave64,
                                ps_fma_mix: want_ps_fma_mix,
                                rt_wave31_bvh_spill: want_w31_spill,
                                inline_push_constants: want_inline_push,
                                mrt_remap,
                                robust_buffer_access,
                                ..CompilerOptions::default()
                            },
                            fp16_mask,
                        )
                        .map_err(|e| format!("RDNA4 fragment FP16 variant compiler error: {e:?}"))?;
                        if let Some(p) = st.graphics_pipelines.get_mut(&gid) {
                            if p.fs_func.is_none() {
                                p.fs_func = Some(fs_func);
                            }
                        }
                        isa_cache::store(fs_key, &bin, 0, 0, false);
                        bin
                    };
                    let (fs_bo, ps_va) = st.alloc_exec_code(&fs_bin.code)?;
                    let ps_vgprs = fs_bin.vgprs.max(1);
                    let ps_lds_bytes = fs_bin.lds_bytes;
                    let ps_scratch = fs_bin.scratch_dwords > 0;
                    let ps_scratch_dwords = fs_bin.scratch_dwords;
                    let ps_wave64_safe = fs_bin.wave64_safe;
                    if let Some(p) = st.graphics_pipelines.get_mut(&gid) {
                        p.fs_variants.insert(
                            (fp16_mask, want_ps_wave64, want_ps_fma_mix, mrt_remap),
                            CompiledFsVariant {
                                _code_bo: fs_bo,
                                ps_va,
                                ps_vgprs,
                                ps_lds_bytes,
                                ps_scratch,
                                ps_scratch_dwords,
                                ps_wave64_safe,
                            },
                        );
                    }
                    (ps_va, ps_vgprs, ps_lds_bytes, ps_scratch, ps_scratch_dwords, ps_wave64_safe)
                }
            };
            gfx_state.ps_va = ps_va;
            gfx_state.ps_vgprs = ps_vgprs;
            gfx_state.ps_lds_bytes = ps_lds_bytes;
            gfx_state.ps_scratch = ps_scratch;
            gfx_state.ps_fp16_export_mask = fp16_mask;
            log::debug!("pixel shader colour exports: fp16 mask {fp16_mask:#x}, gfx10 {}", target::is_gfx10());
            gfx_state.ps_col_export_comps = ps_col_export_comps;
            gfx_state.ps_wave32 = !(want_ps_wave64 && ps_wave64_safe);
            rp.ps_wave64_now = !gfx_state.ps_wave32;
            if target::is_gfx10() && !gfx_state.ps_wave32 {
                // The first few, so a run shows wave64 was used.
                static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                    log::info!("gfx1036 pixel shader {ps_va:#x}: wave64, {ps_vgprs} VGPRs");
                }
            }
            gfx_state.ps_sched_tune = ps_sched_tune_enabled();
            let max_scratch_dwords = vs_scratch_dwords.max(ps_scratch_dwords);
            if max_scratch_dwords > 0 {
                // Flush pending compute/graphics IBs before potentially reallocating `scratch_bo`.
                let _ = Self::ensure_rp_builder_ready(
                    st,
                    rp,
                    comp_blob,
                    comp_has_work,
                    comp_flushed,
                    comp_wrote_image,
                    pending_compute,
                )?;
                let wave_bytes = Scratch::wave_bytes(max_scratch_dwords, 32);
                let waves = MAX_SCRATCH_WAVES_PER_SE.min(64);
                let need_cap = u32::try_from(u64::from(wave_bytes) * u64::from(waves) * 4)
                    .map_err(|_| "scratch > 4 GiB")?;
                if st.scratch_bo.as_ref().is_some_and(|(_, cap)| *cap < need_cap) {
                    Self::flush_rp_builder(st, rp)?;
                }
                gfx_state.scratch = st.ensure_scratch(max_scratch_dwords)?;
            } else {
                gfx_state.scratch = None;
            }
            // The open compute stream and this render pass share the
            // descriptor-table, slab and push rings, and a wrap below flushes
            // only the pass. Move open compute work into the pass (or submit
            // it) first, so every stream that references ring slots is in the
            // one a wrap submits, in recorded order (compute before the draw).
            // Compute work is never recorded while a pass is open (a dispatch
            // or internal compute op flushes the pass first), so the reverse
            // cannot arise. (`ATRIUM_RDNA4_RING_SHARED_FLUSH=0` turns this
            // off, only as the negative control of the check that proves it.)
            if *comp_has_work && ring_shared_flush_enabled() {
                let _ = Self::ensure_rp_builder_ready(
                    st,
                    rp,
                    comp_blob,
                    comp_has_work,
                    comp_flushed,
                    comp_wrote_image,
                    pending_compute,
                )?;
            }
            let rings_va = st.ensure_rings_bo()?;

            let need_push = (vs_abi.push && vs_abi.inline_push_dwords == 0)
                || (ps_abi.push && ps_abi.inline_push_dwords == 0);
            let push_va = if need_push {
                if *push_dirty || last_push_va.is_none() {
                    let dense_push = wave29_opt_enabled();
                    let (off, n) = match alloc_push_ring_offset(
                        push_cursor,
                        push_slot,
                        push_high_water,
                        dense_push,
                        MAX_PUSH_BYTES,
                        PUSH_RING_BYTES as usize,
                    ) {
                        Some(pair) => pair,
                        None => {
                            ring_wrap_log("push", *push_slot, *comp_has_work);
                            Self::flush_rp_builder(st, rp)?;
                            *push_slot = 0;
                            *push_cursor = 0;
                            alloc_push_ring_offset(
                                push_cursor,
                                push_slot,
                                push_high_water,
                                dense_push,
                                MAX_PUSH_BYTES,
                                PUSH_RING_BYTES as usize,
                            )
                            .ok_or("push ring capacity too small for single push upload")?
                        }
                    };
                    let va = st.write_push_bytes(off, push_data, n)?;
                    *push_dirty = false;
                    *last_push_va = Some(va);
                    Some(va)
                } else {
                    *last_push_va
                }
            } else {
                *last_push_va
            };

            if *desc_slab_cursor + DESC_SLAB_RESERVE > DESC_SLAB_RING_BYTES as usize {
                ring_wrap_log("slab", *desc_slab_cursor, *comp_has_work);
                Self::flush_rp_builder(st, rp)?;
                *desc_slab_cursor = 0;
            }

            let vs_desc_va = if vs_abi.descriptor_table {
                let table = st.pack_descriptor_table(&vs_abi, bound_desc, desc_slab_cursor)?;
                if *desc_slot >= DESC_RING_SLOTS {
                    ring_wrap_log("desc", *desc_slot, *comp_has_work);
                    Self::flush_rp_builder(st, rp)?;
                    *desc_slot = 0;
                }
                let va = st.write_desc_slot(*desc_slot, &table)?;
                *desc_slot += 1;
                Some(va)
            } else {
                None
            };

            let ps_desc_va = if ps_abi.descriptor_table {
                let table = st.pack_descriptor_table(&ps_abi, bound_desc, desc_slab_cursor)?;
                if *desc_slot >= DESC_RING_SLOTS {
                    ring_wrap_log("desc", *desc_slot, *comp_has_work);
                    Self::flush_rp_builder(st, rp)?;
                    *desc_slot = 0;
                }
                let va = st.write_desc_slot(*desc_slot, &table)?;
                *desc_slot += 1;
                Some(va)
            } else {
                None
            };

            let vb_bindings = vs_abi.vertex_bindings();
            if let Some((vtx_count, inst_count, indexed, vertex_offset)) = draw_bounds {
                if !vs_abi.vertex_buffer_sizes {
                    validate_draw_vertex_bounds(
                        &vertex_attrs,
                        &vb_bindings,
                        bound_vbs,
                        base_vertex,
                        vtx_count,
                        base_instance,
                        inst_count,
                        indexed,
                        vertex_offset,
                    )?;
                }
            }
            let vb_va = if vb_bindings.is_empty() {
                None
            } else if vb_bindings.len() == 1 && !vs_abi.vertex_buffer_sizes {
                let b = vb_bindings[0];
                let (va, _) = bound_vbs
                    .get(&b)
                    .copied()
                    .ok_or_else(|| format!("missing bound vertex buffer for binding {b}"))?;
                Some(va)
            } else {
                let mut words = Vec::with_capacity(
                    vb_bindings.len() * if vs_abi.vertex_buffer_sizes { 2 } else { 1 },
                );
                for &b in &vb_bindings {
                    let (va, rem) = bound_vbs
                        .get(&b)
                        .copied()
                        .ok_or_else(|| format!("missing bound vertex buffer for binding {b}"))?;
                    words.push(va);
                    if vs_abi.vertex_buffer_sizes {
                        words.push(rem.min(u64::from(u32::MAX)));
                    }
                }
                if *vb_table_slot >= VB_TABLE_RING_SLOTS {
                    ring_wrap_log("vb-table", *vb_table_slot, *comp_has_work);
                    Self::flush_rp_builder(st, rp)?;
                    *vb_table_slot = 0;
                }
                let va = st.write_vb_table_slot(*vb_table_slot, &words)?;
                *vb_table_slot += 1;
                Some(va)
            };

            let vs_sgprs = build_vs_user_sgprs_with_push(
                &vs_abi,
                rings_va,
                base_vertex,
                base_instance,
                rp.view_index,
                &bound_desc.buffers,
                vs_desc_va,
                push_va,
                push_data,
                vb_va,
            )?;
            let ps_sgprs = build_ps_user_sgprs_with_push(
                &ps_abi,
                rp.view_index,
                &bound_desc.buffers,
                ps_desc_va,
                push_va,
                push_data,
            )?;

            rp.dyn_state.apply_to(&mut gfx_state, static_depth_bias);
            mask_unused_depth_stencil(&mut gfx_state, depth_unused, stencil_unused);
            gfx_state.primitive_restart_index = match bound_ib_type {
                Some(IndexType::U8) => 0xff,
                Some(IndexType::U16) => 0xffff,
                _ => 0xffff_ffff,
            };
            let pass_samples = if rp.sample_count == 0 {
                1
            } else {
                rp.sample_count
            };
            if gfx_state.sample_count != pass_samples {
                return Err(format!(
                    "pipeline sample_count {} != render pass sample_count {pass_samples}",
                    gfx_state.sample_count
                ));
            }
            gfx_state.vs_user_sgprs = vs_sgprs;
            gfx_state.ps_user_sgprs = ps_sgprs;
            let base_vtx_off = gfx_state.vs_base_vertex_sgpr_offset;
            let cached_draw = CachedDrawPipeline {
                pipeline_id: gid,
                vs_push_sgpr_offset: vs_push_sgpr_offset(&vs_abi),
                ps_push_sgpr_offset: ps_push_sgpr_offset(&ps_abi),
                vs_inline_push_dwords: vs_abi.inline_push_dwords,
                ps_inline_push_dwords: ps_abi.inline_push_dwords,
                inline_push_dirty: false,
                vs_base_vertex_sgpr_offset: base_vtx_off,
                last_base_vertex: base_vertex,
                vb_bindings,
                vertex_attrs,
                vertex_buffer_sizes: vs_abi.vertex_buffer_sizes,
                last_verified_bounds: draw_bounds.map(|(vc, ic, idx, vo)| {
                    (base_vertex, vc, base_instance, ic, idx, vo)
                }),
            };

            let builder = Self::ensure_rp_builder_ready(
                st,
                rp,
                comp_blob,
                comp_has_work,
                comp_flushed,
                comp_wrote_image,
                pending_compute,
            )?;
            builder
                .set_pipeline(&gfx_state)
                .map_err(|e| format!("set_pipeline failed: {e}"))?;
            rp.dirty_pipeline = false;
            rp.desc_dirty = false;
            rp.vb_dirty = false;
            rp.cached_draw = Some(cached_draw);
            Ok(())
        }

        fn execute_wave_a_frame(&self, st: &mut DirectState, commands: &[u8]) -> Result<(), String> {
            let mut decoder = FrameDecoder::new(commands);
            let mut comp_blob = Blob::compute();
            comp_blob.acquire_all();
            let mut comp_has_work = false;
            let mut comp_flushed = false;
            let mut comp_wrote_image = false;
            // CPU blit work this submit (direct_wave_a::charge_blit_budget).
            let mut blit_texels: u64 = 0;
            type ComputeStateKey = (u64, u32, Vec<u32>, [u32; 3], u32, Option<(u64, u32, u32)>, bool, bool);
            let mut last_compute_state: Option<ComputeStateKey> = None;
            let mut pending_compute_queries = PendingQueryWrites::default();

            let flush_compute = |st: &mut DirectState,
                                 blob: &mut Blob,
                                 has_work: &mut bool,
                                 flushed: &mut bool,
                                 wrote_image: &mut bool,
                                 pending: &mut PendingQueryWrites|
             -> Result<(), String> {
                if *has_work {
                    if !*flushed {
                        blob.cs_partial_flush();
                    }
                    blob.wb_l2();
                    blob.pad(8);
                    st.submit_ib(&blob.dw, ENGINE_COMPUTE, false)?;
                    pending.commit(|pid, q| st.mark_query_written(pid, q));
                    *blob = Blob::compute();
                    blob.acquire_all();
                    *has_work = false;
                    *flushed = false;
                    *wrote_image = false;
                }
                Ok(())
            };

            let flush_dirty_gpu_shadows = |st: &mut DirectState,
                                           blob: &mut Blob,
                                           has_work: &mut bool,
                                           flushed: &mut bool,
                                           wrote_image: &mut bool,
                                           pending: &mut PendingQueryWrites,
                                           cursor: &mut usize,
                                           last_state: &mut Option<ComputeStateKey>|
             -> Result<(), String> {
                if st.dirty_gpu_shadow_bufs.is_empty() {
                    return Ok(());
                }
                let ids = std::mem::take(&mut st.dirty_gpu_shadow_bufs);
                let mut emitted = false;
                for bid in ids {
                    let Some(buf) = st.buffers.get_mut(&bid) else {
                        continue;
                    };
                    if !buf.shadow_dirty_for_gpu {
                        continue;
                    }
                    buf.shadow_dirty_for_gpu = false;
                    let base_va = buf.base_va;
                    let Some(bytes) = buf
                        .shadow
                        .as_ref()
                        .filter(|sh| sh.valid_end > 0)
                        .map(|sh| sh.bytes[..sh.valid_end].to_vec())
                    else {
                        continue;
                    };
                    let aligned_len = bytes.len().next_multiple_of(256);
                    if *cursor + aligned_len > UPDATE_UPLOAD_RING_BYTES as usize {
                        flush_compute(st, blob, has_work, flushed, wrote_image, pending)?;
                        *cursor = 0;
                    }
                    let src_va = st.stage_upload_bytes(*cursor, &bytes)?;
                    *cursor += aligned_len;
                    blob.dma_copy(base_va, src_va, bytes.len() as u64);
                    blob.acquire_all();
                    *has_work = true;
                    *flushed = false;
                    emitted = true;
                }
                if emitted {
                    *last_state = None;
                    blob.cs_partial_flush();
                    blob.acquire_l1();
                    *flushed = true;
                }
                Ok(())
            };

            let mut bound_compute: Option<ResourceId> = None;
            let mut bound_graphics: Option<ResourceId> = None;
            let mut bound_rt: Option<ResourceId> = None;
            let mut bound_desc = BoundDescriptors::default();
            let mut desc_dirty = true;
            let mut last_compute_desc_table: Option<(ResourceId, u64, u64)> = None;
            let mut push_data = [0u8; MAX_PUSH_BYTES];
            let mut push_high_water: usize = 0;
            let mut push_dirty = true;
            let mut last_push_va: Option<u64> = None;
            let mut push_slot: usize = 0;
            let mut push_cursor: usize = 0;
            let mut desc_slot: usize = 0;
            let mut desc_slab_cursor: usize = 0;
            let mut vb_table_slot: usize = 0;
            let mut upload_cursor: usize = 0;
            let mut last_dyn_state = DynamicGraphicsOverrides::default();
            let mut last_viewport: Option<Viewport> = None;
            let mut last_scissor: Option<Scissor> = None;
            let mut bound_vbs: HashMap<u32, (u64, u64)> = HashMap::new();
            let mut bound_ib: Option<(u64, u64, IndexType)> = None;
            let mut active_rp: Option<ActiveRenderPass> = None;
            let mut deferred_ts: Vec<(u64, ResourceId, u32)> = Vec::new();
            let mut trailing_gfx: Option<(RenderPassBuilder, PendingQueryWrites)> = None;

            let drain_deferred_ts_to_compute = |comp_blob: &mut Blob,
                                                comp_has_work: &mut bool,
                                                comp_flushed: &mut bool,
                                                pending_compute: &mut PendingQueryWrites,
                                                deferred: &mut Vec<(u64, ResourceId, u32)>|
             -> Result<(), String> {
                for (va, pid, q) in deferred.drain(..) {
                    if *comp_has_work && !*comp_flushed {
                        comp_blob.cs_partial_flush();
                        *comp_flushed = true;
                    }
                    comp_blob
                        .write_timestamp(va, false)
                        .map_err(|e| format!("compute write_timestamp failed: {e}"))?;
                    *comp_has_work = true;
                    pending_compute.push(pid, q);
                }
                Ok(())
            };

            let flush_trailing_gfx =
                |st: &mut DirectState,
                 trailing: &mut Option<(RenderPassBuilder, PendingQueryWrites)>|
                 -> Result<(), String> {
                    if let Some((builder, mut pq)) = trailing.take() {
                        let dw = builder
                            .into_dwords()
                            .map_err(|e| format!("trailing gfx render pass finish failed: {e}"))?;
                        let mut gfx_blob = Blob::default();
                        gfx_blob.dw = dw;
                        gfx_blob.pad(8);
                        st.submit_ib(&gfx_blob.dw, ENGINE_GFX, true)?;
                        st.fast_clear_slot = 0;
                        pq.commit(|pid, q| st.mark_query_written(pid, q));
                    }
                    Ok(())
                };

            while let Some((op, body)) = decoder.next().map_err(|e| e.to_string())? {
                if !matches!(
                    op,
                    FrameOp::HostSplit
                        | FrameOp::PipelineBarrier
                        | FrameOp::WriteTimestamp
                        | FrameOp::BeginRenderPass
                        | FrameOp::BindPipeline
                        | FrameOp::BindDescriptors
                        | FrameOp::BindDescriptorArray
                        | FrameOp::PushConstants
                        | FrameOp::TraceRays
                        | FrameOp::TraceRaysIndirect
                        | FrameOp::TraceRaysIndirect2
                ) && !deferred_ts.is_empty()
                {
                    drain_deferred_ts_to_compute(
                        &mut comp_blob,
                        &mut comp_has_work,
                        &mut comp_flushed,
                        &mut pending_compute_queries,
                        &mut deferred_ts,
                    )?;
                }
                // The three ops exempt here take no descriptor, slab or push
                // ring slot, so an unsubmitted pass never shares the ring.
                if !matches!(
                    op,
                    FrameOp::HostSplit | FrameOp::PipelineBarrier | FrameOp::WriteTimestamp
                ) && trailing_gfx.is_some()
                {
                    flush_trailing_gfx(st, &mut trailing_gfx)?;
                }
                match op {
                    FrameOp::HostSplit => {
                        if !body.is_empty() && body.len() != 4 {
                            return Err("HostSplit invalid body length".into());
                        }
                    }
                    FrameOp::PipelineBarrier => {
                        let (src_stage, dst_stage) = match body.len() {
                            12 => {
                                let w = words_exact::<3>(body, "PipelineBarrier")?;
                                (w[0], w[1])
                            }
                            20 => {
                                let w = words_exact::<5>(body, "PipelineBarrier")?;
                                (w[0], w[1])
                            }
                            n => {
                                return Err(format!(
                                    "PipelineBarrier: expected 12 or 20 bytes, got {n}"
                                ));
                            }
                        };
                        // Inside a pass (a subpass self-dependency) on
                        // gfx1036: the earlier draws' pixels finish and land
                        // before the later draws read, across bins; from the
                        // fragment tests or the colour output (or a stage
                        // mask that holds them), the CB and DB too.
                        if target::is_gfx10() {
                            if let Some(rb) = active_rp.as_mut().and_then(|rp| rp.rp_builder.as_mut()) {
                                const ATTACHMENT_STAGES: u32 = 0x100 | 0x200 | 0x400 | 0x8000 | 0x1_0000;
                                rb.gfx10_in_pass_barrier(src_stage & ATTACHMENT_STAGES != 0)
                                    .map_err(|e| format!("in-pass barrier: {e}"))?;
                            }
                        }
                        if comp_has_work {
                            comp_blob.cs_partial_flush();
                            if pipeline_barrier_needs_l1_acquire(dst_stage, stream_nt_opt_enabled()) {
                                comp_blob.acquire_l1();
                            }
                            comp_flushed = true;
                        }
                    }
                    FrameOp::BindPipeline => {
                        let [raw] = words_exact::<1>(body, "BindPipeline")?;
                        let pid = ResourceId(raw);
                        if active_rp.is_some() {
                            if !st.graphics_pipelines.contains_key(&pid) {
                                return Err(format!("unknown graphics pipeline {raw}"));
                            }
                            bound_graphics = Some(pid);
                            if let Some(ref mut rp) = active_rp {
                                rp.dirty_pipeline = true;
                            }
                        } else if st.compute_pipelines.contains_key(&pid) {
                            bound_compute = Some(pid);
                        } else if st.rt_pipelines.contains_key(&pid) {
                            bound_rt = Some(pid);
                        } else if st.graphics_pipelines.contains_key(&pid) {
                            bound_graphics = Some(pid);
                        } else {
                            return Err(format!("unknown pipeline {raw}"));
                        }
                    }
                    FrameOp::BindDescriptors => {
                        for dw in parse_bind_descriptors(body)? {
                            let wire = aqueduct_gpu::frame::DescriptorWrite {
                                binding: dw.binding,
                                descriptor_type: dw.dtype,
                                buffer_id: dw.buffer_id,
                                image_id: dw.image_id,
                                sampler_id: dw.sampler_id,
                                offset: dw.offset,
                                range: dw.range,
                            };
                            bound_desc.apply_write(dw.set, &wire, |bid, off| {
                                st.resolve_buffer_va(bid, off)
                            })?;
                        }
                        desc_dirty = true;
                        last_compute_desc_table = None;
                        if let Some(ref mut rp) = active_rp {
                            rp.desc_dirty = true;
                        }
                    }
                    FrameOp::BindDescriptorArray => {
                        let cmd = BindDescriptorArrayCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        bound_desc.apply_array_write(
                            cmd.set,
                            cmd.binding,
                            cmd.first_array_element,
                            &cmd.entries,
                            |bid, off| st.resolve_buffer_va(bid, off),
                        )?;
                        desc_dirty = true;
                        last_compute_desc_table = None;
                        if let Some(ref mut rp) = active_rp {
                            rp.desc_dirty = true;
                        }
                    }
                    FrameOp::PushConstants => {
                        let (offset, payload) = parse_push_constants(body)?;
                        push_data[offset..offset + payload.len()].copy_from_slice(payload);
                        push_high_water = push_high_water.max(offset + payload.len());
                        push_dirty = true;
                        if let Some(ref mut rp) = active_rp {
                            if let Some(ref mut c) = rp.cached_draw {
                                c.inline_push_dirty = true;
                            }
                        }
                    }
                    FrameOp::BeginRenderPass => {
                        if active_rp.is_some() {
                            return Err("nested BeginRenderPass not supported".into());
                        }
                        if trailing_gfx.is_some() {
                            return Err("BeginRenderPass before the last pass was submitted".into());
                        }
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        if comp_has_work && !deferred_ts.is_empty() {
                            drain_deferred_ts_to_compute(
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut pending_compute_queries,
                                &mut deferred_ts,
                            )?;
                        }
                        if !(unified_comp_gfx_enabled() && comp_has_work) {
                            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        }
                        let parsed = parse_begin_render_pass(body)?;
                        let mut target_base = None;
                        let mut target_view_layers = None;
                        let mut target_mip = 0;
                        let (color_ids, sample_count, width, height) = if parsed.target_image_id != 0 {
                            let (tid, base, vl, mip) = st.attachment_view(parsed.target_image_id, "colour")?;
                            target_base = Some(base);
                            target_view_layers = vl;
                            target_mip = mip;
                            let t = st
                                .targets
                                .get(&tid)
                                .ok_or("unknown render pass target image")?;
                            if t.kind.color_format().is_none() {
                                return Err(
                                    "BeginRenderPass target image is not a color attachment".into(),
                                );
                            }
                            let (tw, th) = t.mip_extent(mip)?;
                            if let Some((ax, ay, aw, ah)) = parsed.area {
                                if ax.checked_add(aw).is_none_or(|e| e > tw)
                                    || ay.checked_add(ah).is_none_or(|e| e > th)
                                {
                                    return Err(
                                        "BeginRenderPass renderArea exceeds target dimensions"
                                            .into(),
                                    );
                                }
                            }
                            (vec![Some(tid)], t.samples, tw, th)
                        } else if let Some(area) = parsed.area {
                            let (w, h) = super::extent_without_color(area)?;
                            (Vec::new(), 0, w, h)
                        } else {
                            return Err("BeginRenderPass has neither target image nor area".into());
                        };
                        if !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
                            return Err("BeginRenderPass extent out of 1..=4096 range".into());
                        }
                        active_rp = Some(ActiveRenderPass {
                            ps_wave64_now: false,
                            ps_wave_draws: [0; 2],
                            color_ids,
                            depth_id: None,
                            sample_count,
                            clear_f32: parsed.clear_f32,
                            clear_words: parsed.clear_words,
                            depth_clear: 1.0,
                            stencil_clear: parsed.stencil_clear,
                            preserve: parsed.preserve,
                            preserve_depth: parsed.preserve_depth,
                            preserve_stencil: parsed.preserve_stencil,
                            single_layer_clear: parsed.single_layer_clear,
                            render_area: parsed.area,
                            width,
                            height,
                            view_index: 0,
                            multiview: false,
                            base_layer: target_base.unwrap_or(0),
                            base_layer_set: target_base.is_some(),
                            depth_base_layer: None,
                            base_mip: target_mip,
                            pass_layers: parsed.layer_count,
                            view_layers: target_view_layers,
                            rp_builder: None,
                            pre_clears_applied: false,
                            pending_fast_clear: false,
                            pending_mrt_fast_clear: None,
                            viewport: last_viewport.unwrap_or_else(|| Viewport::full(width, height)),
                            scissor: last_scissor.unwrap_or_else(|| Scissor::full(width, height)),
                            dyn_state: last_dyn_state.clone(),
                            dirty_pipeline: true,
                            desc_dirty: true,
                            vb_dirty: true,
                            cached_draw: None,
                            pending_queries: PendingQueryWrites::default(),
                            leading_timestamps: std::mem::take(&mut deferred_ts),
                            pass_began: false,
                        });
                    }
                    FrameOp::BindColorAttachments => {
                        let rp = active_rp
                            .as_mut()
                            .ok_or("BindColorAttachments outside render pass")?;
                        if rp.rp_builder.is_some() {
                            return Err("BindColorAttachments after first draw".into());
                        }
                        if rp.color_ids.is_empty() {
                            // Slot 0 was VK_ATTACHMENT_UNUSED (`target_image_id == 0`).
                            rp.color_ids.push(None);
                        }
                        for raw in parse_bind_color_attachments(body)? {
                            if rp.color_ids.len() >= 4 {
                                return Err("total color attachments exceeds 4".into());
                            }
                            if raw == 0 {
                                rp.color_ids.push(None);
                                continue;
                            }
                            let (id, base, vl, mip) = st.attachment_view(raw, "colour")?;
                            rp.take_base_layer(base, vl, mip, false)?;
                            let t = st
                                .targets
                                .get(&id)
                                .ok_or_else(|| format!("unknown MRT color attachment {raw}"))?;
                            if t.kind.color_format().is_none() {
                                return Err(format!(
                                    "color attachment {raw} does not have a color format"
                                ));
                            }
                            let (tw, th) = t.mip_extent(mip)?;
                            if !super::attachment_holds_extent((tw, th), (rp.width, rp.height)) {
                                return Err(format!(
                                    "color attachment {raw} ({tw}x{th} at mip {mip}) smaller than render pass ({}x{})",
                                    rp.width, rp.height
                                ));
                            }
                            if rp.sample_count == 0 {
                                rp.sample_count = t.samples;
                            } else if t.samples != rp.sample_count {
                                return Err(format!(
                                    "MRT color attachment {raw} sample count {} != render pass {}",
                                    t.samples, rp.sample_count
                                ));
                            }
                            rp.color_ids.push(Some(id));
                        }
                    }
                    FrameOp::BindDepthAttachment => {
                        let rp = active_rp
                            .as_mut()
                            .ok_or("BindDepthAttachment outside render pass")?;
                        if rp.rp_builder.is_some() {
                            return Err("BindDepthAttachment after first draw".into());
                        }
                        let cmd =
                            BindDepthAttachmentCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let (did, base, vl, mip) = st.attachment_view(cmd.image_id, "depth")?;
                        rp.take_base_layer(base, vl, mip, true)?;
                        let t = st
                            .targets
                            .get(&did)
                            .ok_or_else(|| format!("unknown depth attachment {}", cmd.image_id))?;
                        if t.kind.depth_format().is_none() {
                            return Err(format!(
                                "depth attachment {} does not have a depth format",
                                cmd.image_id
                            ));
                        }
                        if !super::attachment_holds_extent((t.width, t.height), (rp.width, rp.height)) {
                            return Err(format!(
                                "depth attachment {} ({}x{}) smaller than render pass ({}x{})",
                                cmd.image_id, t.width, t.height, rp.width, rp.height
                            ));
                        }
                        if rp.sample_count == 0 {
                            rp.sample_count = t.samples;
                        } else if t.samples != rp.sample_count {
                            return Err(format!(
                                "depth attachment {} sample count {} != render pass {}",
                                cmd.image_id, t.samples, rp.sample_count
                            ));
                        }
                        if !t.tiled_64kb {
                            return Err(format!(
                                "depth attachment {} must be SW_64KB_2D tiled (single-mip or DEPTH_STENCIL_ATTACHMENT)",
                                cmd.image_id
                            ));
                        }
                        rp.depth_id = Some(did);
                        rp.depth_clear = cmd.clear_value;
                    }
                    FrameOp::BindVertexBuf => {
                        let [binding, buf_id, off_lo, off_hi] =
                            words_exact::<4>(body, "BindVertexBuf")?;
                        let offset = u64::from(off_lo) | (u64::from(off_hi) << 32);
                        let (va, rem) = st.resolve_buffer_va(buf_id, offset)?;
                        bound_vbs.insert(binding, (va, rem));
                        if let Some(ref mut rp) = active_rp {
                            rp.vb_dirty = true;
                        }
                    }
                    FrameOp::BindIndexBuf => {
                        let cmd = BindIndexBufCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let (va, rem) = st.resolve_buffer_va(cmd.buffer_id, cmd.offset)?;
                        let new_ty = map_wire_index_type(cmd.index_type);
                        if bound_ib.map(|(_, _, t)| t) != Some(new_ty) {
                            if let Some(ref mut rp) = active_rp {
                                rp.dirty_pipeline = true;
                            }
                        }
                        bound_ib = Some((va, rem, new_ty));
                    }
                    FrameOp::SetViewport => {
                        let vp_cmd = SetViewportCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let vp = Viewport {
                            x: vp_cmd.x,
                            y: vp_cmd.y,
                            width: vp_cmd.width,
                            height: vp_cmd.height,
                            min_depth: vp_cmd.min_depth,
                            max_depth: vp_cmd.max_depth,
                        };
                        last_viewport = Some(vp);
                        if let Some(ref mut rp) = active_rp {
                            rp.viewport = vp;
                            if let Some(ref mut b) = rp.rp_builder {
                                b.set_viewport_scissor(rp.viewport, rp.scissor)
                                    .map_err(|e| format!("set_viewport_scissor failed: {e}"))?;
                            }
                        }
                    }
                    FrameOp::SetScissor => {
                        let [sx, sy, sw, sh] = words_exact::<4>(body, "SetScissor")?;
                        let sc = Scissor {
                            x: sx,
                            y: sy,
                            width: sw,
                            height: sh,
                        };
                        last_scissor = Some(sc);
                        if let Some(ref mut rp) = active_rp {
                            rp.scissor = sc;
                            if let Some(ref mut b) = rp.rp_builder {
                                b.set_viewport_scissor(rp.viewport, rp.scissor)
                                    .map_err(|e| format!("set_viewport_scissor failed: {e}"))?;
                            }
                        }
                    }
                    FrameOp::SetCullMode => {
                        let [raw] = words_exact::<1>(body, "SetCullMode")?;
                        let cm = match raw {
                            0 => CullMode::None,
                            1 => CullMode::Front,
                            2 => CullMode::Back,
                            3 => CullMode::FrontAndBack,
                            _ => return Err(format!("invalid VkCullModeFlags {raw}")),
                        };
                        last_dyn_state.cull_mode = Some(cm);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.cull_mode = Some(cm);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetFrontFace => {
                        let [raw] = words_exact::<1>(body, "SetFrontFace")?;
                        let ff = match raw {
                            0 => FrontFace::CounterClockwise,
                            1 => FrontFace::Clockwise,
                            _ => return Err(format!("invalid VkFrontFace {raw}")),
                        };
                        last_dyn_state.front_face = Some(ff);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.front_face = Some(ff);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetPrimitiveTopology => {
                        let [raw] = words_exact::<1>(body, "SetPrimitiveTopology")?;
                        let top = match raw {
                            0 => PrimitiveTopology::PointList,
                            1 => PrimitiveTopology::LineList,
                            2 => PrimitiveTopology::LineStrip,
                            3 => PrimitiveTopology::TriangleList,
                            4 => PrimitiveTopology::TriangleStrip,
                            5 => PrimitiveTopology::TriangleFan,
                            _ => return Err(format!("unsupported VkPrimitiveTopology {raw}")),
                        };
                        last_dyn_state.topology = Some(top);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.topology = Some(top);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetDepthTestEnable => {
                        let [raw] = words_exact::<1>(body, "SetDepthTestEnable")?;
                        last_dyn_state.depth_test_enable = Some(raw != 0);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.depth_test_enable = Some(raw != 0);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetDepthWriteEnable => {
                        let [raw] = words_exact::<1>(body, "SetDepthWriteEnable")?;
                        last_dyn_state.depth_write_enable = Some(raw != 0);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.depth_write_enable = Some(raw != 0);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetDepthCompareOp => {
                        let [raw] = words_exact::<1>(body, "SetDepthCompareOp")?;
                        let cmp = map_vk_compare_op(raw)?;
                        last_dyn_state.depth_compare_op = Some(cmp);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.depth_compare_op = Some(cmp);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetDepthBoundsTestEnable => {
                        let [raw] = words_exact::<1>(body, "SetDepthBoundsTestEnable")?;
                        last_dyn_state.depth_bounds_test_enable = Some(raw != 0);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.depth_bounds_test_enable = Some(raw != 0);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetDepthBounds => {
                        let [min_b, max_b] = words_exact::<2>(body, "SetDepthBounds")?;
                        let min_f = f32::from_bits(min_b);
                        let max_f = f32::from_bits(max_b);
                        if !min_f.is_finite() || !max_f.is_finite() {
                            return Err("SetDepthBounds values must be finite".into());
                        }
                        last_dyn_state.depth_bounds = Some((min_f, max_f));
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.depth_bounds = Some((min_f, max_f));
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetRasterizerDiscardEnable => {
                        let [raw] = words_exact::<1>(body, "SetRasterizerDiscardEnable")?;
                        last_dyn_state.rasterizer_discard_enable = Some(raw != 0);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.rasterizer_discard_enable = Some(raw != 0);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetStencilTestEnable => {
                        let [raw] = words_exact::<1>(body, "SetStencilTestEnable")?;
                        last_dyn_state.stencil_test_enable = Some(raw != 0);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.stencil_test_enable = Some(raw != 0);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetStencilOp => {
                        let [mask, fail, pass, dfail, cmp] =
                            words_exact::<5>(body, "SetStencilOp")?;
                        let ops = (
                            map_vk_stencil_op(fail)?,
                            map_vk_stencil_op(pass)?,
                            map_vk_stencil_op(dfail)?,
                            map_vk_compare_op(cmp)?,
                        );
                        if mask & 1 != 0 {
                            last_dyn_state.stencil_front_op = Some(ops);
                        }
                        if mask & 2 != 0 {
                            last_dyn_state.stencil_back_op = Some(ops);
                        }
                        if let Some(ref mut rp) = active_rp {
                            if mask & 1 != 0 {
                                rp.dyn_state.stencil_front_op = Some(ops);
                            }
                            if mask & 2 != 0 {
                                rp.dyn_state.stencil_back_op = Some(ops);
                            }
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetStencilCompareMask => {
                        let [face, val] = words_exact::<2>(body, "SetStencilCompareMask")?;
                        let m = (val & 0xff) as u8;
                        let prev_last = last_dyn_state.stencil_compare_mask.unwrap_or((None, None));
                        last_dyn_state.stencil_compare_mask = Some((
                            if face & 1 != 0 { Some(m) } else { prev_last.0 },
                            if face & 2 != 0 { Some(m) } else { prev_last.1 },
                        ));
                        if let Some(ref mut rp) = active_rp {
                            let prev = rp.dyn_state.stencil_compare_mask.unwrap_or((None, None));
                            rp.dyn_state.stencil_compare_mask = Some((
                                if face & 1 != 0 { Some(m) } else { prev.0 },
                                if face & 2 != 0 { Some(m) } else { prev.1 },
                            ));
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetStencilWriteMask => {
                        let [face, val] = words_exact::<2>(body, "SetStencilWriteMask")?;
                        let m = (val & 0xff) as u8;
                        let prev_last = last_dyn_state.stencil_write_mask.unwrap_or((None, None));
                        last_dyn_state.stencil_write_mask = Some((
                            if face & 1 != 0 { Some(m) } else { prev_last.0 },
                            if face & 2 != 0 { Some(m) } else { prev_last.1 },
                        ));
                        if let Some(ref mut rp) = active_rp {
                            let prev = rp.dyn_state.stencil_write_mask.unwrap_or((None, None));
                            rp.dyn_state.stencil_write_mask = Some((
                                if face & 1 != 0 { Some(m) } else { prev.0 },
                                if face & 2 != 0 { Some(m) } else { prev.1 },
                            ));
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetStencilReference => {
                        let [face, val] = words_exact::<2>(body, "SetStencilReference")?;
                        let r = (val & 0xff) as u8;
                        let prev_last = last_dyn_state.stencil_reference.unwrap_or((None, None));
                        last_dyn_state.stencil_reference = Some((
                            if face & 1 != 0 { Some(r) } else { prev_last.0 },
                            if face & 2 != 0 { Some(r) } else { prev_last.1 },
                        ));
                        if let Some(ref mut rp) = active_rp {
                            let prev = rp.dyn_state.stencil_reference.unwrap_or((None, None));
                            rp.dyn_state.stencil_reference = Some((
                                if face & 1 != 0 { Some(r) } else { prev.0 },
                                if face & 2 != 0 { Some(r) } else { prev.1 },
                            ));
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetDepthBiasEnable => {
                        let [raw] = words_exact::<1>(body, "SetDepthBiasEnable")?;
                        last_dyn_state.depth_bias_enable = Some(raw != 0);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.depth_bias_enable = Some(raw != 0);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetDepthBias => {
                        let (c, cl, s, flags) = if body.len() == 16 {
                            let [c, cl, s, f] = words_exact::<4>(body, "SetDepthBias")?;
                            (c, cl, s, f)
                        } else {
                            let [c, cl, s] = words_exact::<3>(body, "SetDepthBias")?;
                            (c, cl, s, 0)
                        };
                        let constant_factor = finite_reg(f32::from_bits(c));
                        let clamp = finite_reg(f32::from_bits(cl));
                        let slope_factor = finite_reg(f32::from_bits(s));
                        let representation = match flags & 0x3 {
                            0 => atrium_rdna4_cmd::graphics::DepthBiasRepresentation::LeastRepresentableValueFormat,
                            1 => atrium_rdna4_cmd::graphics::DepthBiasRepresentation::LeastRepresentableValueForceUnorm,
                            2 => atrium_rdna4_cmd::graphics::DepthBiasRepresentation::Float,
                            other => return Err(format!("invalid SetDepthBias representation {other}")),
                        };
                        let db = DepthBiasState {
                            constant_factor,
                            clamp,
                            slope_factor,
                            representation,
                            exact: (flags & 0x4) != 0,
                        };
                        last_dyn_state.depth_bias = Some(db);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.depth_bias = Some(db);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetPrimitiveRestartEnable => {
                        let [raw] = words_exact::<1>(body, "SetPrimitiveRestartEnable")?;
                        last_dyn_state.primitive_restart_enable = Some(raw != 0);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.primitive_restart_enable = Some(raw != 0);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetColorWriteEnable => {
                        let [mask] = words_exact::<1>(body, "SetColorWriteEnable")?;
                        last_dyn_state.color_write_enable_mask = Some(mask);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.color_write_enable_mask = Some(mask);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetVertexInput => {
                        let cmd = SetVertexInputCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let vi = VertexInputState {
                            bindings: cmd
                                .bindings
                                .iter()
                                .map(|b| VertexBindingDesc {
                                    binding: b.binding,
                                    stride: b.stride,
                                    per_instance: b.per_instance,
                                })
                                .collect(),
                            attributes: cmd
                                .attributes
                                .iter()
                                .map(|a| VertexAttributeDesc {
                                    location: a.location,
                                    binding: a.binding,
                                    format: a.format,
                                    offset: a.offset,
                                })
                                .collect(),
                        };
                        let divisors: Vec<(u32, u32)> = cmd
                            .bindings
                            .iter()
                            .filter(|b| b.per_instance)
                            .map(|b| (b.binding, b.divisor))
                            .collect();
                        let attrs = convert_vertex_input_and_divisors(&vi, &divisors)?;
                        last_dyn_state.vertex_input = Some(attrs.clone());
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.vertex_input = Some(attrs);
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetExtDynState3 => {
                        decode_ext_dyn_state3(body, &mut last_dyn_state)?;
                        if let Some(ref mut rp) = active_rp {
                            decode_ext_dyn_state3(body, &mut rp.dyn_state)?;
                            rp.dirty_pipeline = true;
                        }
                    }
                    FrameOp::SetBlendConstants => {
                        let cmd =
                            SetBlendConstantsCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let cmd = SetBlendConstantsCmd { constants: cmd.constants.map(finite_reg) };
                        last_dyn_state.blend_constants = Some(cmd.constants);
                        if let Some(ref mut rp) = active_rp {
                            rp.dyn_state.blend_constants = Some(cmd.constants);
                            if let Some(ref mut b) = rp.rp_builder {
                                b.set_blend_constants(cmd.constants)
                                    .map_err(|e| format!("set_blend_constants failed: {e}"))?;
                            }
                        }
                    }
                    FrameOp::ClearAttachments => {
                        let cmd =
                            ClearAttachmentsCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let rp = active_rp
                            .as_mut()
                            .ok_or("ClearAttachments outside render pass")?;
                        if !Self::try_queue_mrt_fast_clear(st, rp, &cmd)? {
                            if rp.pending_fast_clear || rp.pending_mrt_fast_clear.is_some() {
                                Self::ensure_rp_builder_ready(
                                    st,
                                    rp,
                                    &mut comp_blob,
                                    &mut comp_has_work,
                                    &mut comp_flushed,
                                    &mut comp_wrote_image,
                                    &mut pending_compute_queries,
                                )?;
                            }
                            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                            Self::apply_rp_pre_clears(st, rp, false)?;
                            Self::flush_rp_builder(st, rp)?;

                            for att in &cmd.attachments {
                            let rw = |o: usize| {
                                u32::from_le_bytes([
                                    att.clear_value[o],
                                    att.clear_value[o + 1],
                                    att.clear_value[o + 2],
                                    att.clear_value[o + 3],
                                ])
                            };
                            let rf = |o: usize| f32::from_bits(rw(o));
                            for r in &cmd.rects {
                                let Some((x0, y0, w, h)) =
                                    clip_clear_rect(r.x, r.y, r.width, r.height, rp.width, rp.height)
                                else {
                                    continue;
                                };
                                if (att.aspect_mask & 1) != 0 {
                                    let idx = att.color_attachment as usize;
                                    if let Some(&Some(cid)) = rp.color_ids.get(idx) {
                                        let (kind, array_layers) = {
                                            let t = st
                                                .targets
                                                .get(&cid)
                                                .ok_or("ClearAttachments missing color target")?;
                                            (t.kind, t.array_layers)
                                        };
                                        let pix = encode_clear_color_pixel(
                                            kind,
                                            [rw(0), rw(4), rw(8), rw(12)],
                                        );
                                        if rp.multiview && array_layers > 1 {
                                            st.fill_target_subresource_rect_bytes(
                                                cid,
                                                rp.base_mip,
                                                rp.layer()?,
                                                x0,
                                                y0,
                                                w,
                                                h,
                                                &pix,
                                            )?;
                                        } else if rp.base_mip != 0 {
                                            for layer in rp.clear_rect_layers(r.base_array_layer, r.layer_count, array_layers) {
                                                st.fill_target_subresource_rect_bytes(
                                                    cid, rp.base_mip, layer, x0, y0, w, h, &pix,
                                                )?;
                                            }
                                        } else {
                                            for layer in rp.clear_rect_layers(r.base_array_layer, r.layer_count, array_layers) {
                                                st.fill_target_layer_rect_bytes(
                                                    cid, layer, x0, y0, w, h, &pix,
                                                )?;
                                            }
                                        }
                                    }
                                }
                                if (att.aspect_mask & (2 | 4)) != 0 {
                                    if let Some(did) = rp.depth_id {
                                        let (db_fmt, d_array_layers) = {
                                            let t = st
                                                .targets
                                                .get(&did)
                                                .ok_or("ClearAttachments missing depth target")?;
                                            let fmt = t
                                                .kind
                                                .depth_format()
                                                .ok_or("ClearAttachments invalid depth target")?;
                                            (fmt, t.array_layers)
                                        };
                                        let (d_start_layer, d_end_layer) =
                                            if rp.multiview && d_array_layers > 1 {
                                                let l = rp.depth_layer()?;
                                                (l, l + 1)
                                            } else {
                                                let lr = rp.clear_rect_layers(r.base_array_layer, r.layer_count, d_array_layers);
                                                (lr.start, lr.end)
                                            };
                                        if (att.aspect_mask & 2) != 0 {
                                            let z = rf(0);
                                            let z_bytes: Vec<u8> = match db_fmt {
                                                atrium_rdna4_cmd::graphics::DepthStencilFormat::D16Unorm => {
                                                    let d16 = (z.clamp(0.0, 1.0) * 65_535.0 + 0.5) as u16;
                                                    d16.to_le_bytes().to_vec()
                                                }
                                                atrium_rdna4_cmd::graphics::DepthStencilFormat::D24UnormS8Uint => {
                                                    let w = ((z.clamp(0.0, 1.0) * 16_777_215.0 + 0.5) as u32) & 0x00ff_ffff;
                                                    w.to_le_bytes().to_vec()
                                                }
                                                _ => z.to_bits().to_le_bytes().to_vec(),
                                            };
                                            let partial_htile = st.targets.get(&did).is_some_and(|t| {
                                                t.htile.is_some() && (x0, y0, w, h) != (0, 0, t.width, t.height)
                                            });
                                            if partial_htile {
                                                Self::htile_db_clear(st, did, (x0, y0, w, h), z)?;
                                            } else if !st.htile_host_clear(did, (x0, y0, w, h), z, &z_bytes)? {
                                                for d_layer in d_start_layer..d_end_layer {
                                                    st.fill_target_layer_rect_bytes(
                                                        did,
                                                        d_layer,
                                                        x0,
                                                        y0,
                                                        w,
                                                        h,
                                                        &z_bytes,
                                                    )?;
                                                }
                                            }
                                        }
                                        if (att.aspect_mask & 4) != 0 {
                                            let s = (u32::from_le_bytes([
                                                att.clear_value[4],
                                                att.clear_value[5],
                                                att.clear_value[6],
                                                att.clear_value[7],
                                            ]) & 0xff)
                                                as u8;
                                            for d_layer in d_start_layer..d_end_layer {
                                                st.fill_stencil_layer_rect(
                                                    did, d_layer, x0, y0, w, h, s,
                                                )?;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        }
                    }
                    FrameOp::Draw => {
                        let cmd = DrawCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        st.mark_gpu_shader_ran();
                        let rp = active_rp
                            .as_mut()
                            .ok_or("Draw outside active render pass")?;
                        Self::prepare_draw_pipeline(
                            st,
                            rp,
                            bound_graphics,
                            &bound_desc,
                            &push_data,
                            push_high_water,
                            &mut push_dirty,
                            &mut last_push_va,
                            &mut push_slot,
                            &mut push_cursor,
                            &mut desc_slot,
                            &mut desc_slab_cursor,
                            &mut vb_table_slot,
                            &bound_vbs,
                            bound_ib.map(|(_, _, t)| t),
                            cmd.first_vertex,
                            cmd.first_instance,
                            Some((cmd.vertex_count, cmd.instance_count, false, 0)),
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        rp.ps_wave_draws[usize::from(rp.ps_wave64_now)] += 1;
                        let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                        builder
                            .draw(
                                cmd.vertex_count,
                                cmd.instance_count,
                                cmd.first_vertex,
                                cmd.first_instance,
                            )
                            .map_err(|e| format!("rp.draw failed: {e}"))?;
                    }
                    FrameOp::DrawIndexed => {
                        let cmd = DrawIndexedCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        st.mark_gpu_shader_ran();
                        let (ib_va, ib_rem, index_type) =
                            bound_ib.ok_or("DrawIndexed without BindIndexBuf")?;
                        let elem_bytes = match index_type {
                            IndexType::U8 => 1u64,
                            IndexType::U16 => 2u64,
                            IndexType::U32 => 4u64,
                        };
                        let start_off = u64::from(cmd.first_index) * elem_bytes;
                        let need_end = start_off
                            .checked_add(u64::from(cmd.index_count) * elem_bytes)
                            .ok_or("DrawIndexed index range overflow")?;
                        if need_end > ib_rem {
                            return Err("DrawIndexed range exceeds bound index buffer".into());
                        }
                        let max_idx_cnt = ((ib_rem - start_off) / elem_bytes) as u32;
                        let slice_va = ib_va
                            .checked_add(start_off)
                            .ok_or("DrawIndexed index VA overflow")?;

                        let rp = active_rp
                            .as_mut()
                            .ok_or("DrawIndexed outside active render pass")?;
                        Self::prepare_draw_pipeline(
                            st,
                            rp,
                            bound_graphics,
                            &bound_desc,
                            &push_data,
                            push_high_water,
                            &mut push_dirty,
                            &mut last_push_va,
                            &mut push_slot,
                            &mut push_cursor,
                            &mut desc_slot,
                            &mut desc_slab_cursor,
                            &mut vb_table_slot,
                            &bound_vbs,
                            Some(index_type),
                            cmd.vertex_offset as u32,
                            cmd.first_instance,
                            Some((cmd.index_count, cmd.instance_count, true, cmd.vertex_offset)),
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        rp.ps_wave_draws[usize::from(rp.ps_wave64_now)] += 1;
                        let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                        builder
                            .draw_indexed(
                                slice_va,
                                index_type,
                                cmd.index_count,
                                max_idx_cnt,
                                cmd.instance_count,
                                cmd.first_instance,
                            )
                            .map_err(|e| format!("rp.draw_indexed failed: {e}"))?;
                    }
                    FrameOp::DrawIndirect => {
                        if body.len() != 24 {
                            return Err(format!("DrawIndirect length {} != 24", body.len()));
                        }
                        st.mark_gpu_shader_ran();
                        let buf_id = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
                        let off = u64::from_le_bytes([
                            body[8], body[9], body[10], body[11], body[12], body[13], body[14],
                            body[15],
                        ]);
                        let draw_count =
                            u32::from_le_bytes([body[16], body[17], body[18], body[19]]);
                        let stride =
                            u32::from_le_bytes([body[20], body[21], body[22], body[23]]);
                        let (ind_va, ind_rem) = st.resolve_buffer_va(buf_id, off)?;
                        validate_indirect_draw_params(
                            off,
                            draw_count,
                            stride,
                            16,
                            ind_rem,
                            "DrawIndirect",
                        )?;
                        let rp = active_rp
                            .as_mut()
                            .ok_or("DrawIndirect outside active render pass")?;
                        Self::prepare_draw_pipeline(
                            st,
                            rp,
                            bound_graphics,
                            &bound_desc,
                            &push_data,
                            push_high_water,
                            &mut push_dirty,
                            &mut last_push_va,
                            &mut push_slot,
                            &mut push_cursor,
                            &mut desc_slot,
                            &mut desc_slab_cursor,
                            &mut vb_table_slot,
                            &bound_vbs,
                            bound_ib.map(|(_, _, t)| t),
                            0,
                            0,
                            None,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                        builder
                            .draw_indirect(ind_va, draw_count, stride)
                            .map_err(|e| format!("rp.draw_indirect failed: {e}"))?;
                    }
                    FrameOp::DrawIndexedIndirect => {
                        let cmd = DrawIndexedIndirectCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        st.mark_gpu_shader_ran();
                        let (ib_va, ib_rem, index_type) =
                            bound_ib.ok_or("DrawIndexedIndirect without BindIndexBuf")?;
                        let elem_bytes = match index_type {
                            IndexType::U8 => 1u64,
                            IndexType::U16 => 2u64,
                            IndexType::U32 => 4u64,
                        };
                        let max_idx_cnt = (ib_rem / elem_bytes) as u32;
                        let (ind_va, ind_rem) =
                            st.resolve_buffer_va(cmd.buffer_id, cmd.offset)?;
                        validate_indirect_draw_params(
                            cmd.offset,
                            cmd.draw_count,
                            cmd.stride,
                            20,
                            ind_rem,
                            "DrawIndexedIndirect",
                        )?;
                        let rp = active_rp
                            .as_mut()
                            .ok_or("DrawIndexedIndirect outside active render pass")?;
                        Self::prepare_draw_pipeline(
                            st,
                            rp,
                            bound_graphics,
                            &bound_desc,
                            &push_data,
                            push_high_water,
                            &mut push_dirty,
                            &mut last_push_va,
                            &mut push_slot,
                            &mut push_cursor,
                            &mut desc_slot,
                            &mut desc_slab_cursor,
                            &mut vb_table_slot,
                            &bound_vbs,
                            Some(index_type),
                            0,
                            0,
                            None,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                        builder
                            .draw_indexed_indirect(
                                ib_va,
                                index_type,
                                max_idx_cnt,
                                ind_va,
                                cmd.draw_count,
                                cmd.stride,
                            )
                            .map_err(|e| format!("rp.draw_indexed_indirect failed: {e}"))?;
                    }
                    FrameOp::DrawIndirectCount => {
                        let cmd =
                            DrawIndirectCountCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        st.mark_gpu_shader_ran();
                        if cmd.stride < 16 || cmd.stride % 4 != 0 {
                            return Err("DrawIndirectCount invalid stride".into());
                        }
                        if (cmd.count_offset & 3) != 0 {
                            return Err("DrawIndirectCount count_offset not 4-byte aligned".into());
                        }
                        let (ind_va, ind_rem) =
                            st.resolve_buffer_va(cmd.buffer_id, cmd.offset)?;
                        validate_indirect_draw_params(
                            cmd.offset,
                            cmd.max_draw_count,
                            cmd.stride,
                            16,
                            ind_rem,
                            "DrawIndirectCount",
                        )?;
                        let (count_va, count_rem) =
                            st.resolve_buffer_va(cmd.count_buffer_id, cmd.count_offset)?;
                        if count_rem < 4 {
                            return Err("DrawIndirectCount count buffer range < 4 bytes".into());
                        }
                        let rp = active_rp
                            .as_mut()
                            .ok_or("DrawIndirectCount outside active render pass")?;
                        Self::prepare_draw_pipeline(
                            st,
                            rp,
                            bound_graphics,
                            &bound_desc,
                            &push_data,
                            push_high_water,
                            &mut push_dirty,
                            &mut last_push_va,
                            &mut push_slot,
                            &mut push_cursor,
                            &mut desc_slot,
                            &mut desc_slab_cursor,
                            &mut vb_table_slot,
                            &bound_vbs,
                            bound_ib.map(|(_, _, t)| t),
                            0,
                            0,
                            None,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                        builder
                            .draw_indirect_count(ind_va, count_va, cmd.max_draw_count, cmd.stride)
                            .map_err(|e| format!("rp.draw_indirect_count failed: {e}"))?;
                    }
                    FrameOp::DrawIndexedIndirectCount => {
                        let cmd = DrawIndexedIndirectCountCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        st.mark_gpu_shader_ran();
                        if cmd.stride < 20 || cmd.stride % 4 != 0 {
                            return Err("DrawIndexedIndirectCount invalid stride".into());
                        }
                        if (cmd.count_offset & 3) != 0 {
                            return Err(
                                "DrawIndexedIndirectCount count_offset not 4-byte aligned".into()
                            );
                        }
                        let (ib_va, ib_rem, index_type) =
                            bound_ib.ok_or("DrawIndexedIndirectCount without BindIndexBuf")?;
                        let elem_bytes = match index_type {
                            IndexType::U8 => 1u64,
                            IndexType::U16 => 2u64,
                            IndexType::U32 => 4u64,
                        };
                        let max_idx_cnt = (ib_rem / elem_bytes) as u32;
                        let (ind_va, ind_rem) =
                            st.resolve_buffer_va(cmd.buffer_id, cmd.offset)?;
                        validate_indirect_draw_params(
                            cmd.offset,
                            cmd.max_draw_count,
                            cmd.stride,
                            20,
                            ind_rem,
                            "DrawIndexedIndirectCount",
                        )?;
                        let (count_va, count_rem) =
                            st.resolve_buffer_va(cmd.count_buffer_id, cmd.count_offset)?;
                        if count_rem < 4 {
                            return Err(
                                "DrawIndexedIndirectCount count buffer range < 4 bytes".into()
                            );
                        }
                        let rp = active_rp
                            .as_mut()
                            .ok_or("DrawIndexedIndirectCount outside active render pass")?;
                        Self::prepare_draw_pipeline(
                            st,
                            rp,
                            bound_graphics,
                            &bound_desc,
                            &push_data,
                            push_high_water,
                            &mut push_dirty,
                            &mut last_push_va,
                            &mut push_slot,
                            &mut push_cursor,
                            &mut desc_slot,
                            &mut desc_slab_cursor,
                            &mut vb_table_slot,
                            &bound_vbs,
                            Some(index_type),
                            0,
                            0,
                            None,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                        builder
                            .draw_indexed_indirect_count(
                                ib_va,
                                index_type,
                                max_idx_cnt,
                                ind_va,
                                count_va,
                                cmd.max_draw_count,
                                cmd.stride,
                            )
                            .map_err(|e| format!("rp.draw_indexed_indirect_count failed: {e}"))?;
                    }
                    FrameOp::DrawMulti => {
                        let cmd = DrawMultiCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let rp = active_rp
                            .as_mut()
                            .ok_or("DrawMulti outside active render pass")?;
                        if cmd.draws.is_empty() || cmd.instance_count == 0 {
                            continue;
                        }
                        st.mark_gpu_shader_ran();
                        for (draw_idx, item) in cmd.draws.iter().enumerate() {
                            if item.vertex_count == 0 {
                                continue;
                            }
                            Self::prepare_draw_pipeline(
                                st,
                                rp,
                                bound_graphics,
                                &bound_desc,
                                &push_data,
                                push_high_water,
                                &mut push_dirty,
                                &mut last_push_va,
                                &mut push_slot,
                                &mut push_cursor,
                                &mut desc_slot,
                                &mut desc_slab_cursor,
                                &mut vb_table_slot,
                                &bound_vbs,
                                bound_ib.map(|(_, _, t)| t),
                                item.first_vertex,
                                cmd.first_instance,
                                Some((item.vertex_count, cmd.instance_count, false, 0)),
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut comp_wrote_image,
                                &mut pending_compute_queries,
                            )?;
                            let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                            builder
                                .draw_with_id(
                                    item.vertex_count,
                                    cmd.instance_count,
                                    item.first_vertex,
                                    cmd.first_instance,
                                    draw_idx as u32,
                                )
                                .map_err(|e| format!("rp.draw_with_id failed: {e}"))?;
                        }
                    }
                    FrameOp::DrawMultiIndexed => {
                        let cmd = DrawMultiIndexedCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let rp = active_rp
                            .as_mut()
                            .ok_or("DrawMultiIndexed outside active render pass")?;
                        if cmd.draws.is_empty() || cmd.instance_count == 0 {
                            continue;
                        }
                        let (ib_va, ib_rem, index_type) =
                            bound_ib.ok_or("DrawMultiIndexed without BindIndexBuf")?;
                        let elem_bytes = match index_type {
                            IndexType::U8 => 1u64,
                            IndexType::U16 => 2u64,
                            IndexType::U32 => 4u64,
                        };
                        st.mark_gpu_shader_ran();
                        for (draw_idx, item) in cmd.draws.iter().enumerate() {
                            if item.index_count == 0 {
                                continue;
                            }
                            let start_off = u64::from(item.first_index) * elem_bytes;
                            let need_end = start_off
                                .checked_add(u64::from(item.index_count) * elem_bytes)
                                .ok_or("DrawMultiIndexed index range overflow")?;
                            if need_end > ib_rem {
                                return Err("DrawMultiIndexed range exceeds bound index buffer".into());
                            }
                            let max_idx_cnt = ((ib_rem - start_off) / elem_bytes) as u32;
                            let slice_va = ib_va
                                .checked_add(start_off)
                                .ok_or("DrawMultiIndexed index VA overflow")?;
                            Self::prepare_draw_pipeline(
                                st,
                                rp,
                                bound_graphics,
                                &bound_desc,
                                &push_data,
                                push_high_water,
                                &mut push_dirty,
                                &mut last_push_va,
                                &mut push_slot,
                                &mut push_cursor,
                                &mut desc_slot,
                                &mut desc_slab_cursor,
                                &mut vb_table_slot,
                                &bound_vbs,
                                Some(index_type),
                                item.vertex_offset as u32,
                                cmd.first_instance,
                                Some((item.index_count, cmd.instance_count, true, item.vertex_offset)),
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut comp_wrote_image,
                                &mut pending_compute_queries,
                            )?;
                            let builder = rp.rp_builder.as_mut().expect("rp_builder active");
                            builder
                                .draw_indexed_with_id(
                                    slice_va,
                                    index_type,
                                    item.index_count,
                                    max_idx_cnt,
                                    cmd.instance_count,
                                    cmd.first_instance,
                                    draw_idx as u32,
                                )
                                .map_err(|e| format!("rp.draw_indexed_with_id failed: {e}"))?;
                        }
                    }
                    FrameOp::EndRenderPass => {
                        if !body.is_empty() {
                            return Err("EndRenderPass non-empty body".into());
                        }
                        let mut rp = active_rp.take().ok_or("EndRenderPass without active pass")?;
                        if target::is_gfx10() && rp.ps_wave_draws[0] > 0 && rp.ps_wave_draws[1] > 0 {
                            // The first few passes that mix wave sizes, so a run shows them.
                            static MIXED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                            if MIXED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
                                log::info!(
                                    "gfx1036 pass with mixed pixel-shader waves: {} wave32 and {} wave64 draws",
                                    rp.ps_wave_draws[0],
                                    rp.ps_wave_draws[1]
                                );
                            }
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        if rp.pending_mrt_fast_clear.is_some() {
                            Self::ensure_rp_builder_ready(
                                st,
                                &mut rp,
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut comp_wrote_image,
                                &mut pending_compute_queries,
                            )?;
                        }
                        Self::apply_rp_pre_clears(st, &mut rp, false)?;
                        if let Some(built) = Self::finish_rp_builder(&mut rp)? {
                            trailing_gfx = Some(built);
                        }
                    }
                    FrameOp::SetViewIndex => {
                        let cmd = SetViewIndexCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let rp = active_rp
                            .as_mut()
                            .ok_or("SetViewIndex outside active render pass")?;
                        for &cid in rp.color_ids.iter().flatten() {
                            let t = st
                                .targets
                                .get(&cid)
                                .ok_or("SetViewIndex missing color attachment")?;
                            validate_view_index_against_layers(
                                rp.base_layer.saturating_add(cmd.view_index),
                                t.array_layers,
                                "color",
                                cid,
                            )?;
                        }
                        if let Some(did) = rp.depth_id {
                            let t = st
                                .targets
                                .get(&did)
                                .ok_or("SetViewIndex missing depth attachment")?;
                            validate_view_index_against_layers(
                                rp.depth_base().saturating_add(cmd.view_index),
                                t.array_layers,
                                "depth",
                                did,
                            )?;
                        }
                        if rp.view_layers.is_some_and(|n| cmd.view_index >= n) {
                            return Err(format!(
                                "SetViewIndex {} past the attachments' views of {} layers",
                                cmd.view_index,
                                rp.view_layers.unwrap_or(0)
                            ));
                        }
                        let view_changed = rp.view_index != cmd.view_index;
                        if view_changed && rp.rp_builder.is_some() {
                            Self::flush_rp_builder(st, rp)?;
                            rp.pre_clears_applied = false;
                        }
                        rp.view_index = cmd.view_index;
                        rp.multiview = true;
                        if let Some(ref mut builder) = rp.rp_builder {
                            builder
                                .set_view_index(cmd.view_index)
                                .map_err(|e| format!("rp.set_view_index failed: {e}"))?;
                        }
                    }
                    FrameOp::SetEvent => {
                        if active_rp.is_some() {
                            return Err("SetEvent inside active render pass".into());
                        }
                        let _cmd = SetEventCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        comp_blob.acquire_all();
                    }
                    FrameOp::ResetEvent => {
                        if active_rp.is_some() {
                            return Err("ResetEvent inside active render pass".into());
                        }
                        let _cmd = ResetEventCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                    }
                    FrameOp::WaitEvents => {
                        let cmd = WaitEventsCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        if cmd.event_ids.is_empty() || cmd.event_ids.len() > MAX_WAIT_EVENTS {
                            return Err("WaitEvents event count out of bounds".into());
                        }
                        if let Some(ref mut rp) = active_rp {
                            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                            Self::apply_rp_pre_clears(st, rp, false)?;
                            Self::flush_rp_builder(st, rp)?;
                        } else {
                            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                            comp_blob.acquire_all();
                        }
                    }
                    FrameOp::Dispatch | FrameOp::DispatchIndirect | FrameOp::DispatchBase => {
                        if active_rp.is_some() {
                            return Err("compute dispatch inside active render pass".into());
                        }
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        st.mark_gpu_shader_ran();
                        let pid = bound_compute.ok_or("Dispatch without bound compute pipeline")?;
                        let (
                            code_va,
                            abi,
                            vgprs,
                            local_size,
                            lds_bytes,
                            scratch_dwords,
                            uses_barrier,
                            wave64_safe,
                        ) = {
                            let p = st
                                .compute_pipelines
                                .get(&pid)
                                .ok_or("bound compute pipeline disappeared")?;
                            (
                                p.code_va,
                                p.abi.clone(),
                                p.vgprs,
                                p.local_size,
                                p.lds_bytes,
                                p.scratch_dwords,
                                p.uses_barrier,
                                p.wave64_safe,
                            )
                        };
                        let use_wave32 = !(wave64_enabled() && wave64_safe);
                        let use_wgp = wgp_mode_enabled()
                            && !uses_barrier
                            && (lds_bytes == 0 || (rt_wave24_opt_enabled() && lds_bytes <= 65_536));
                        let push_va = if abi.push && abi.inline_push_dwords == 0 {
                            if push_dirty || last_push_va.is_none() {
                                let dense_push = wave29_opt_enabled();
                                let (off, n) = match alloc_push_ring_offset(
                                    &mut push_cursor,
                                    &mut push_slot,
                                    push_high_water,
                                    dense_push,
                                    MAX_PUSH_BYTES,
                                    PUSH_RING_BYTES as usize,
                                ) {
                                    Some(pair) => pair,
                                    None => {
                                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                        push_slot = 0;
                                        push_cursor = 0;
                                        alloc_push_ring_offset(
                                            &mut push_cursor,
                                            &mut push_slot,
                                            push_high_water,
                                            dense_push,
                                            MAX_PUSH_BYTES,
                                            PUSH_RING_BYTES as usize,
                                        )
                                        .ok_or("push ring capacity too small for compute dispatch")?
                                    }
                                };
                                let va = st.write_push_bytes(off, &push_data, n)?;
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
                            if let Some(cached_va) = last_compute_desc_table
                                .filter(|&(cached_pid, _, epoch)| {
                                    !desc_dirty && comp_has_work && cached_pid == pid && epoch == st.desc_ring_epoch
                                })
                                .map(|(_, va, _)| va)
                            {
                                Some(cached_va)
                            } else {
                                if desc_slab_cursor + DESC_SLAB_RESERVE > DESC_SLAB_RING_BYTES as usize {
                                    flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                    desc_slab_cursor = 0;
                                }
                                let table = st.pack_descriptor_table(
                                    &abi,
                                    &bound_desc,
                                    &mut desc_slab_cursor,
                                )?;
                                if desc_slot >= DESC_RING_SLOTS {
                                    flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                    desc_slot = 0;
                                }
                                let va = st.write_desc_slot(desc_slot, &table)?;
                                desc_slot += 1;
                                desc_dirty = false;
                                last_compute_desc_table = Some((pid, va, st.desc_ring_epoch));
                                Some(va)
                            }
                        } else {
                            None
                        };
                        let scratch = st.ensure_scratch(scratch_dwords)?;
                        if op == FrameOp::Dispatch {
                            let cmd = DispatchCmd::from_bytes(body).map_err(|e| e.to_string())?;
                            let groups = [cmd.group_count_x, cmd.group_count_y, cmd.group_count_z];
                            validate_dispatch_groups(groups, "Dispatch")?;
                            let user_sgprs = build_compute_user_sgprs_with_push(
                                &abi,
                                &bound_desc.buffers,
                                desc_table_va,
                                push_va,
                                &push_data,
                                groups,
                            )?;
                            let scratch_key = scratch.map(|s| (s.va, s.wave_bytes, s.waves));
                            let state_key: ComputeStateKey = (
                                code_va,
                                vgprs,
                                user_sgprs.clone(),
                                local_size,
                                lds_bytes,
                                scratch_key,
                                use_wave32,
                                use_wgp,
                            );
                            if comp_has_work
                                && last_compute_state.as_ref().is_some_and(|prev| *prev == state_key)
                            {
                                emit_dispatch_direct_only(&mut comp_blob, groups, [0; 3], use_wave32);
                            } else {
                                emit_dispatch_at(
                                    &mut comp_blob,
                                    &Dispatch {
                                        shader_va: code_va,
                                        vgprs,
                                        user_sgprs,
                                        threads: local_size,
                                        groups,
                                        wave32: use_wave32,
                                        wgp_mode: use_wgp,
                                        lds_bytes,
                                        scratch,
                                    },
                                    [0; 3],
                                )?;
                            }
                            last_compute_state = Some(state_key);
                            if abi.descriptor_table
                                || !bound_desc.images.is_empty()
                                || !bound_desc.texel_buffers.is_empty()
                                || !bound_desc.descriptor_arrays.is_empty()
                            {
                                comp_wrote_image = true;
                            }
                            comp_has_work = true;
                            comp_flushed = false;
                        } else if op == FrameOp::DispatchBase {
                            let cmd =
                                DispatchBaseCmd::from_bytes(body).map_err(|e| e.to_string())?;
                            let base = [cmd.base_x, cmd.base_y, cmd.base_z];
                            let groups = [cmd.group_x, cmd.group_y, cmd.group_z];
                            validate_dispatch_base(base, groups)?;
                            if !groups.contains(&0) {
                                let user_sgprs = build_compute_user_sgprs_with_push(
                                    &abi,
                                    &bound_desc.buffers,
                                    desc_table_va,
                                    push_va,
                                    &push_data,
                                    groups,
                                )?;
                                emit_dispatch_at(
                                    &mut comp_blob,
                                    &Dispatch {
                                        shader_va: code_va,
                                        vgprs,
                                        user_sgprs,
                                        threads: local_size,
                                        groups,
                                        wave32: use_wave32,
                                        wgp_mode: use_wgp,
                                        lds_bytes,
                                        scratch,
                                    },
                                    base,
                                )?;
                                comp_blob.cs_partial_flush();
                                comp_blob.acquire_l1();
                                last_compute_state = None;
                                if abi.descriptor_table
                                    || !bound_desc.images.is_empty()
                                    || !bound_desc.texel_buffers.is_empty()
                                    || !bound_desc.descriptor_arrays.is_empty()
                                {
                                    comp_wrote_image = true;
                                }
                                comp_has_work = true;
                                comp_flushed = false;
                            }
                        } else {
                            if body.len() != 16 {
                                return Err(format!(
                                    "DispatchIndirect length {} != 16",
                                    body.len()
                                ));
                            }
                            let bid = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
                            let off = u64::from_le_bytes([
                                body[8], body[9], body[10], body[11], body[12], body[13], body[14],
                                body[15],
                            ]);
                            let (ind_va, ind_rem) = st.resolve_buffer_va(bid, off)?;
                            if off % 4 != 0 || ind_rem < 12 {
                                return Err(
                                    "DispatchIndirect offset unaligned or range < 12 bytes".into(),
                                );
                            }
                            let user_sgprs = build_compute_user_sgprs_with_push(
                                &abi,
                                &bound_desc.buffers,
                                desc_table_va,
                                push_va,
                                &push_data,
                                [0; 3],
                            )?;
                            dispatch_indirect(
                                &mut comp_blob,
                                &IndirectDispatch {
                                    shader_va: code_va,
                                    indirect_va: ind_va,
                                    vgprs,
                                    user_sgprs,
                                    threads: local_size,
                                    wave32: use_wave32,
                                    wgp_mode: use_wgp,
                                    lds_bytes,
                                    scratch,
                                },
                            )
                            .map_err(|e| format!("dispatch_indirect failed: {e}"))?;
                            last_compute_state = None;
                            if abi.descriptor_table
                                || !bound_desc.images.is_empty()
                                || !bound_desc.texel_buffers.is_empty()
                                || !bound_desc.descriptor_arrays.is_empty()
                            {
                                comp_wrote_image = true;
                            }
                            comp_has_work = true;
                            comp_flushed = false;
                        }
                    }
                    FrameOp::FillBuffer => {
                        if active_rp.is_some() {
                            return Err("FillBuffer inside active render pass".into());
                        }
                        if body.len() != 28 {
                            return Err(format!("FillBuffer length {} != 28", body.len()));
                        }
                        let bid =
                            ResourceId(u32::from_le_bytes([body[0], body[1], body[2], body[3]]));
                        let off = u64::from_le_bytes([
                            body[8], body[9], body[10], body[11], body[12], body[13], body[14],
                            body[15],
                        ]);
                        let sz = u64::from_le_bytes([
                            body[16], body[17], body[18], body[19], body[20], body[21], body[22],
                            body[23],
                        ]);
                        let word = u32::from_le_bytes([body[24], body[25], body[26], body[27]]);
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        let (dst_va, bytes) = {
                            let buf = st
                                .buffers
                                .get_mut(&bid)
                                .ok_or_else(|| format!("FillBuffer: unknown buffer {}", bid.raw()))?;
                            buf.shadow = None;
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
                            let va = buf
                                .base_va
                                .checked_add(off)
                                .ok_or("FillBuffer VA overflow")?;
                            (va, bytes)
                        };
                        if bytes > 0 {
                            if comp_has_work {
                                comp_blob.acquire_all();
                            }
                            comp_blob.dma_fill(dst_va, bytes, word);
                            comp_blob.acquire_all();
                            comp_has_work = true;
                            comp_flushed = false;
                        }
                    }
                    FrameOp::UpdateBuffer => {
                        if active_rp.is_some() {
                            return Err("UpdateBuffer inside active render pass".into());
                        }
                        let cmd = UpdateBufferCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        if cmd.offset % 4 != 0
                            || !(1..=MAX_UPDATE_BUFFER_BYTES).contains(&cmd.data.len())
                            || cmd.data.len() % 4 != 0
                        {
                            return Err("UpdateBuffer invalid offset/length alignment".into());
                        }
                        let bid = ResourceId(cmd.buffer_id);
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        let dst_va = {
                            let buf = st
                                .buffers
                                .get_mut(&bid)
                                .ok_or_else(|| format!("UpdateBuffer: unknown buffer {}", bid.raw()))?;
                            buf.shadow = None;
                            let end = cmd
                                .offset
                                .checked_add(cmd.data.len() as u64)
                                .ok_or("UpdateBuffer range overflow")?;
                            if end > buf.logical_size {
                                return Err("UpdateBuffer exceeds buffer bounds".into());
                            }
                            buf.base_va
                                .checked_add(cmd.offset)
                                .ok_or("UpdateBuffer dst VA overflow")?
                        };
                        let aligned_len = (cmd.data.len() as u64).next_multiple_of(64) as usize;
                        if upload_cursor + aligned_len > UPDATE_UPLOAD_RING_BYTES as usize {
                            flush_compute(
                                st,
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut comp_wrote_image,
                                &mut pending_compute_queries,
                            )?;
                            upload_cursor = 0;
                        }
                        let src_va = st.stage_upload_bytes(upload_cursor, &cmd.data)?;
                        upload_cursor += aligned_len;
                        comp_blob.dma_copy(dst_va, src_va, cmd.data.len() as u64);
                        comp_blob.acquire_all();
                        comp_has_work = true;
                        comp_flushed = false;
                    }
                    FrameOp::ClearColorImage => {
                        if active_rp.is_some() {
                            return Err("ClearColorImage inside active render pass".into());
                        }
                        let cmd =
                            ClearColorImageCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let iid = ResourceId(cmd.image_id);
                        let (kind, samples, tiled_64kb, dcc, width, height, mip_levels, depth, array_layers, base_va, logical_bytes, layout) = {
                            let t = st
                                .targets
                                .get(&iid)
                                .ok_or_else(|| format!("ClearColorImage: unknown image {}", cmd.image_id))?;
                            if !matches!(
                                t.kind,
                                DirectImageKind::Color { .. }
                                    | DirectImageKind::StorageOnly {
                                        desc_format: CmdImageFormat::R32Uint,
                                        ..
                                    }
                            ) {
                                return Err(format!(
                                    "ClearColorImage: image {} does not have a color format",
                                    cmd.image_id
                                ));
                            }
                            (
                                t.kind,
                                t.samples,
                                t.tiled_64kb,
                                t.dcc,
                                t.width,
                                t.height,
                                t.mip_levels,
                                t.depth,
                                t.depth.max(t.array_layers),
                                t.gpu_va(),
                                t.logical_bytes,
                                t.layout.clone(),
                            )
                        };
                        let is_3d = depth > 1;
                        let resolved = resolve_subresource_ranges(
                            &cmd.ranges,
                            mip_levels,
                            if is_3d { 1 } else { array_layers },
                            1,
                            1,
                            "ClearColorImage",
                        )?;
                        let pix = encode_clear_color_pixel(kind, cmd.clear_words);
                        let dma_word = match pix.len() {
                            1 => Some(u32::from_le_bytes([pix[0]; 4])),
                            2 => Some(u32::from_le_bytes([pix[0], pix[1], pix[0], pix[1]])),
                            4 => Some(u32::from_le_bytes([pix[0], pix[1], pix[2], pix[3]])),
                            8 | 16 => {
                                let w0 = u32::from_le_bytes([pix[0], pix[1], pix[2], pix[3]]);
                                if pix.chunks_exact(4).all(|c| {
                                    u32::from_le_bytes([c[0], c[1], c[2], c[3]]) == w0
                                }) {
                                    Some(w0)
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        // (gfx1036 tiles colour SW_64KB_R_X only, so a
                        // layered one there names its layers.)
                        if tiled_64kb && (mip_levels > 1 || (array_layers > 1 && target::is_gfx10())) {
                            // A tiled image's mips and layers are placed by
                            // the hardware: each is cleared through its own
                            // view (a whole layer of one mip by a fill).
                            flush_compute(
                                st,
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut comp_wrote_image,
                                &mut pending_compute_queries,
                            )?;
                            for r in &resolved {
                                for mip in r.base_mip..r.mip_end {
                                    let &(mw, mh) = layout
                                        .mip_extents
                                        .get(mip as usize)
                                        .ok_or("ClearColorImage mip past the image's")?;
                                    for layer in r.base_layer..r.layer_end {
                                        st.fill_target_subresource_rect_bytes(iid, mip, layer, 0, 0, mw, mh, &pix)?;
                                    }
                                }
                            }
                        } else if let Some(word) = if dcc { None } else { dma_word } {
                            if samples == 4 || tiled_64kb {
                                if logical_bytes >= 4 && logical_bytes % 4 == 0 {
                                    comp_blob.acquire_all();
                                    comp_blob.dma_fill(base_va, logical_bytes, word);
                                    comp_blob.acquire_all();
                                    comp_has_work = true;
                                    comp_flushed = false;
                                    comp_wrote_image = true;
                                }
                            } else {
                                for r in &resolved {
                                    let (layer_start, layer_end) = if is_3d {
                                        (0, depth)
                                    } else {
                                        (r.base_layer, r.layer_end)
                                    };
                                    for mip in r.base_mip..r.mip_end {
                                        for layer in layer_start..layer_end {
                                            let (sub_off, mip_pitch, _, mip_h) =
                                                image_subresource_offset(
                                                    &layout,
                                                    mip,
                                                    layer,
                                                    array_layers,
                                                )?;
                                            let sub_bytes = u64::from(mip_pitch)
                                                .checked_mul(u64::from(mip_h))
                                                .ok_or("ClearColorImage subresource bytes overflow")?;
                                            let sub_va = base_va
                                                .checked_add(sub_off)
                                                .ok_or("ClearColorImage subresource VA overflow")?;
                                            if sub_bytes >= 4 && sub_bytes % 4 == 0 {
                                                if comp_blob.dw.len() >= 16_384 {
                                                    flush_compute(
                                                        st,
                                                        &mut comp_blob,
                                                        &mut comp_has_work,
                                                        &mut comp_flushed,
                                                        &mut comp_wrote_image,
                                                        &mut pending_compute_queries,
                                                    )?;
                                                }
                                                comp_blob.acquire_all();
                                                comp_blob.dma_fill(sub_va, sub_bytes, word);
                                                comp_blob.acquire_all();
                                                comp_has_work = true;
                                                comp_flushed = false;
                                                comp_wrote_image = true;
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            flush_compute(
                                st,
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut comp_wrote_image,
                                &mut pending_compute_queries,
                            )?;
                            if samples == 4 || tiled_64kb {
                                st.fill_target_rect_bytes(iid, 0, 0, width, height, &pix)?;
                            } else {
                                for r in &resolved {
                                    let (layer_start, layer_end) = if is_3d {
                                        (0, depth)
                                    } else {
                                        (r.base_layer, r.layer_end)
                                    };
                                    for mip in r.base_mip..r.mip_end {
                                        for layer in layer_start..layer_end {
                                            st.fill_target_subresource_bytes(iid, mip, layer, &pix)?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    FrameOp::ClearDepthStencilImage => {
                        if active_rp.is_some() {
                            return Err("ClearDepthStencilImage inside active render pass".into());
                        }
                        let cmd = ClearDepthStencilImageCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        if !cmd.depth.is_finite() {
                            return Err("ClearDepthStencilImage depth must be finite".into());
                        }
                        if (cmd.aspect_mask & !(2 | 4)) != 0 {
                            return Err(format!(
                                "ClearDepthStencilImage invalid aspect_mask {:#x}",
                                cmd.aspect_mask
                            ));
                        }
                        let iid = ResourceId(cmd.image_id);
                        let (
                            db_format,
                            has_stencil,
                            mip_levels,
                            array_layers,
                            base_va,
                            one_layer_bytes,
                            stencil_va,
                            stencil_bytes,
                            stencil_one_layer_bytes,
                        ) = {
                            let t = st.targets.get(&iid).ok_or_else(|| {
                                format!("ClearDepthStencilImage: unknown image {}", cmd.image_id)
                            })?;
                            let DirectImageKind::DepthStencil {
                                db_format,
                                has_stencil,
                                ..
                            } = t.kind
                            else {
                                return Err(format!(
                                    "ClearDepthStencilImage: image {} does not have a depth/stencil format",
                                    cmd.image_id
                                ));
                            };
                            (
                                db_format,
                                has_stencil,
                                t.mip_levels,
                                t.depth.max(t.array_layers),
                                t.gpu_va(),
                                t.layout.one_layer_bytes,
                                t.stencil_gpu_va(),
                                t.stencil_bytes,
                                t.stencil_one_layer_bytes,
                            )
                        };
                        let resolved = resolve_subresource_ranges(
                            &cmd.ranges,
                            mip_levels,
                            array_layers,
                            2 | 4,
                            cmd.aspect_mask,
                            "ClearDepthStencilImage",
                        )?;
                        let z_word = match db_format {
                            DepthStencilFormat::D32Sfloat
                            | DepthStencilFormat::D32SfloatS8Uint => cmd.depth.to_bits(),
                            DepthStencilFormat::D24UnormS8Uint => {
                                ((cmd.depth.clamp(0.0, 1.0) * 16_777_215.0 + 0.5) as u32)
                                    & 0x00ff_ffff
                            }
                            DepthStencilFormat::D16Unorm => {
                                let v = (cmd.depth.clamp(0.0, 1.0) * 65_535.0 + 0.5) as u32 & 0xffff;
                                v | (v << 16)
                            }
                        };
                        let s_word = u32::from_le_bytes([(cmd.stencil & 0xff) as u8; 4]);
                        for r in &resolved {
                            if (r.aspect_mask & 4) != 0 && !has_stencil {
                                return Err(
                                    "ClearDepthStencilImage STENCIL aspect on format without stencil"
                                        .into(),
                                );
                            }
                            if (r.aspect_mask & 2) != 0 {
                                for layer in r.base_layer..r.layer_end {
                                    let layer_off = u64::from(layer)
                                        .checked_mul(one_layer_bytes)
                                        .ok_or("ClearDepthStencilImage Z offset overflow")?;
                                    let z_va = base_va
                                        .checked_add(layer_off)
                                        .ok_or("ClearDepthStencilImage Z VA overflow")?;
                                    if one_layer_bytes >= 4 && one_layer_bytes % 4 == 0 {
                                        if comp_blob.dw.len() >= 16_384 {
                                            flush_compute(
                                                st,
                                                &mut comp_blob,
                                                &mut comp_has_work,
                                                &mut comp_flushed,
                                                &mut comp_wrote_image,
                                                &mut pending_compute_queries,
                                            )?;
                                        }
                                        comp_blob.dma_fill(z_va, one_layer_bytes, z_word);
                                        comp_blob.acquire_all();
                                        comp_has_work = true;
                                        comp_flushed = false;
                                        comp_wrote_image = true;
                                    }
                                }
                            }
                            if (r.aspect_mask & 4) != 0 {
                                if let Some(sva) = stencil_va {
                                    for layer in r.base_layer..r.layer_end {
                                        let (s_off, s_layer_bytes) = stencil_layer_offset(
                                            stencil_one_layer_bytes,
                                            stencil_bytes,
                                            layer,
                                            array_layers,
                                        )?;
                                        let layer_sva = sva
                                            .checked_add(s_off)
                                            .ok_or("ClearDepthStencilImage stencil VA overflow")?;
                                        if s_layer_bytes >= 4 && s_layer_bytes % 4 == 0 {
                                            if comp_blob.dw.len() >= 16_384 {
                                                flush_compute(
                                                    st,
                                                    &mut comp_blob,
                                                    &mut comp_has_work,
                                                    &mut comp_flushed,
                                                    &mut comp_wrote_image,
                                                    &mut pending_compute_queries,
                                                )?;
                                            }
                                            comp_blob.dma_fill(layer_sva, s_layer_bytes, s_word);
                                            comp_blob.acquire_all();
                                            comp_has_work = true;
                                            comp_flushed = false;
                                            comp_wrote_image = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    FrameOp::CopyBuffer => {
                        if active_rp.is_some() {
                            return Err("CopyBuffer inside active render pass".into());
                        }
                        let cmd = CopyBufferCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        validate_copy_buffer(&cmd, |id| {
                            st.buffers.get(&ResourceId(id)).map(|b| b.logical_size)
                        })?;
                        let src_id = ResourceId(cmd.src_buffer_id);
                        let dst_id = ResourceId(cmd.dst_buffer_id);
                        let src_base = st
                            .buffers
                            .get(&src_id)
                            .ok_or("CopyBuffer unknown src")?
                            .base_va;
                        let dst_base = st
                            .buffers
                            .get(&dst_id)
                            .ok_or("CopyBuffer unknown dst")?
                            .base_va;
                        let can_shadow = fast_as_build_enabled()
                            && src_id != dst_id
                            && st.buffers.get(&dst_id).is_some_and(|d| {
                                d.is_vram && !d.gpu_touched && d.logical_size <= BUFFER_SHADOW_MAX_BYTES
                            });
                        let mut mirrored: Option<Vec<(usize, Vec<u8>)>> = if can_shadow {
                            let mut slices = Vec::with_capacity(cmd.regions.len());
                            let mut ok = true;
                            for r in &cmd.regions {
                                if r.size == 0 {
                                    continue;
                                }
                                let Ok(dst_off) = usize::try_from(r.dst_offset) else {
                                    ok = false;
                                    break;
                                };
                                let Ok(sz_usize) = usize::try_from(r.size) else {
                                    ok = false;
                                    break;
                                };
                                if let Some(bytes) =
                                    st.try_read_shadow_copy_source(src_id, r.src_offset, sz_usize)
                                {
                                    slices.push((dst_off, bytes));
                                } else {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok { Some(slices) } else { None }
                        } else {
                            None
                        };
                        let can_defer_dma = mirrored.as_ref().is_some_and(|slices| {
                            !slices.is_empty()
                                && rt_wave23_opt_enabled()
                                && st.buffers.get(&dst_id).is_some_and(|d| {
                                    let logical =
                                        usize::try_from(d.logical_size).unwrap_or(usize::MAX);
                                    let mut proj_end =
                                        d.shadow.as_ref().map_or(0, |s| s.valid_end);
                                    slices.iter().all(|(off, bytes)| {
                                        if bytes.is_empty() {
                                            return true;
                                        }
                                        let ok = *off <= proj_end
                                            && off
                                                .checked_add(bytes.len())
                                                .is_some_and(|e| e <= logical);
                                        if ok {
                                            proj_end = proj_end.max(*off + bytes.len());
                                        }
                                        ok
                                    })
                                })
                        });
                        if can_defer_dma {
                            if let Some(slices) = mirrored.take() {
                                if let Some(dst_buf) = st.buffers.get_mut(&dst_id) {
                                    let logical =
                                        usize::try_from(dst_buf.logical_size).unwrap_or(usize::MAX);
                                    for (dst_off, bytes) in slices {
                                        DirectState::update_buffer_shadow_range(
                                            dst_buf, dst_off, &bytes, logical,
                                        );
                                    }
                                    if !dst_buf.shadow_dirty_for_gpu {
                                        dst_buf.shadow_dirty_for_gpu = true;
                                        st.dirty_gpu_shadow_bufs.push(dst_id);
                                    }
                                }
                            }
                        } else {
                            flush_dirty_gpu_shadows(
                                st,
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut comp_wrote_image,
                                &mut pending_compute_queries,
                                &mut upload_cursor,
                                &mut last_compute_state,
                            )?;
                            if let Some(slices) = mirrored.take() {
                                if let Some(dst_buf) = st.buffers.get_mut(&dst_id) {
                                    let logical =
                                        usize::try_from(dst_buf.logical_size).unwrap_or(usize::MAX);
                                    for (dst_off, bytes) in slices {
                                        DirectState::update_buffer_shadow_range(
                                            dst_buf, dst_off, &bytes, logical,
                                        );
                                    }
                                }
                            } else if let Some(dst_buf) = st.buffers.get_mut(&dst_id) {
                                dst_buf.shadow = None;
                                dst_buf.gpu_touched = true;
                            }
                            if comp_has_work && !comp_flushed {
                                comp_blob.cs_partial_flush();
                                comp_flushed = true;
                            }
                            for r in &cmd.regions {
                                if r.size == 0 {
                                    continue;
                                }
                                let sva = src_base
                                    .checked_add(r.src_offset)
                                    .ok_or("CopyBuffer src VA overflow")?;
                                let dva = dst_base
                                    .checked_add(r.dst_offset)
                                    .ok_or("CopyBuffer dst VA overflow")?;
                                comp_blob.acquire_all();
                                comp_blob.dma_copy(dva, sva, r.size);
                                comp_blob.acquire_all();
                                comp_has_work = true;
                                comp_flushed = false;
                            }
                        }
                    }
                    FrameOp::CopyBufToImg => {
                        if active_rp.is_some() {
                            return Err("CopyBufToImg inside active render pass".into());
                        }
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let (buf_id, img_id, regions) =
                            parse_buf_img_copy_regions(body, "CopyBufToImg")?;
                        let img = ResourceId(img_id);
                        let (blk_w, blk_h, blk_bytes, mip_levels, array_layers, depth, has_stencil, layout) = {
                            let t = st
                                .targets
                                .get(&img)
                                .ok_or_else(|| format!("CopyBufToImg unknown image {img_id}"))?;
                            if t.samples != 1 {
                                return Err(format!(
                                    "CopyBufToImg target {img_id} must be single-sampled (got {}x)",
                                    t.samples
                                ));
                            }
                            let (bw, bh) = t.kind.block_extent();
                            (
                                bw,
                                bh,
                                t.kind.block_bytes(),
                                t.mip_levels,
                                t.array_layers,
                                t.depth,
                                t.stencil_bo.is_some(),
                                t.layout.clone(),
                            )
                        };
                        let effective_slices = depth.max(array_layers);
                        for r in &regions {
                            if depth > 1 {
                                if r.mip_level >= mip_levels
                                    || r.base_array_layer != 0
                                    || r.layer_count != 1
                                    || r.img_z.checked_add(r.extent_d).is_none_or(|e| e > depth)
                                {
                                    return Err("CopyBufToImg 3D subresource out of bounds".into());
                                }
                            } else if r.mip_level >= mip_levels
                                || r.base_array_layer
                                    .checked_add(r.layer_count)
                                    .is_none_or(|e| e > array_layers)
                                || r.img_z != 0
                                || r.extent_d > 1
                            {
                                return Err("CopyBufToImg subresource out of bounds".into());
                            }
                            if r.extent_w == 0 || r.extent_h == 0 || r.extent_d == 0 {
                                continue;
                            }
                            if r.buffer_row_length != 0 && r.buffer_row_length < r.extent_w {
                                return Err(
                                    "CopyBufToImg buffer_row_length < extent_w".into(),
                                );
                            }
                            if r.buffer_image_height != 0 && r.buffer_image_height < r.extent_h {
                                return Err(
                                    "CopyBufToImg buffer_image_height < extent_h".into(),
                                );
                            }
                            let is_stencil = r.aspect_mask == 4;
                            let (reg_blk_w, reg_blk_h, reg_blk_bytes) = if is_stencil {
                                if !has_stencil {
                                    return Err("CopyBufToImg STENCIL aspect on target without stencil".into());
                                }
                                if r.mip_level != 0 {
                                    return Err("CopyBufToImg STENCIL mip_level must be 0".into());
                                }
                                (1u32, 1u32, 1u32)
                            } else {
                                let base_slice = if depth > 1 { r.img_z } else { r.base_array_layer };
                                let _ = image_subresource_offset(
                                    &layout,
                                    r.mip_level,
                                    base_slice,
                                    effective_slices,
                                )?;
                                (blk_w, blk_h, blk_bytes)
                            };
                            let row_pitch_px = if r.buffer_row_length == 0 {
                                r.extent_w
                            } else {
                                r.buffer_row_length
                            };
                            let img_h_px = if r.buffer_image_height == 0 {
                                r.extent_h
                            } else {
                                r.buffer_image_height
                            };
                            let row_pitch_blocks = row_pitch_px.div_ceil(reg_blk_w);
                            let cols_blocks = r.extent_w.div_ceil(reg_blk_w);
                            let rows_blocks = r.extent_h.div_ceil(reg_blk_h);
                            let img_h_blocks = img_h_px.div_ceil(reg_blk_h);
                            let row_pitch_bytes = row_pitch_blocks
                                .checked_mul(reg_blk_bytes)
                                .ok_or("CopyBufToImg row pitch overflow")?;
                            let span = (u64::from(rows_blocks - 1))
                                .checked_mul(u64::from(row_pitch_bytes))
                                .and_then(|n| {
                                    n.checked_add(
                                        u64::from(cols_blocks)
                                            .checked_mul(u64::from(reg_blk_bytes))
                                            .unwrap_or(u64::MAX),
                                    )
                                })
                                .ok_or("CopyBufToImg byte span overflow")?;
                            let layer_stride = u64::from(row_pitch_bytes)
                                .checked_mul(u64::from(img_h_blocks))
                                .ok_or("CopyBufToImg layer stride overflow")?;
                            let slice_count = if depth > 1 { r.extent_d } else { r.layer_count };
                            let base_slice = if depth > 1 { r.img_z } else { r.base_array_layer };
                            for slice_off in 0..slice_count {
                                let buf_off = r
                                    .buffer_offset
                                    .checked_add(u64::from(slice_off).checked_mul(layer_stride).ok_or("CopyBufToImg layer offset overflow")?)
                                    .ok_or("CopyBufToImg buffer offset overflow")?;
                                let data =
                                    st.read_buffer_range(ResourceId(buf_id), buf_off, span)?;
                                if is_stencil {
                                    st.write_stencil_layer_rect(
                                        img,
                                        base_slice + slice_off,
                                        r.img_x,
                                        r.img_y,
                                        r.extent_w,
                                        r.extent_h,
                                        row_pitch_bytes as usize,
                                        &data,
                                    )?;
                                } else {
                                    st.write_target_subresource_rect(
                                        img,
                                        r.mip_level,
                                        base_slice + slice_off,
                                        r.img_x,
                                        r.img_y,
                                        r.extent_w,
                                        r.extent_h,
                                        row_pitch_bytes,
                                        &data,
                                    )?;
                                }
                            }
                        }
                    }
                    FrameOp::CopyImgToBuf => {
                        if active_rp.is_some() {
                            return Err("CopyImgToBuf inside active render pass".into());
                        }
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let (img_id, buf_id, regions) =
                            parse_buf_img_copy_regions(body, "CopyImgToBuf")?;
                        let img = ResourceId(img_id);
                        let (blk_w, blk_h, blk_bytes, mip_levels, array_layers, depth, has_stencil) = {
                            let t = st
                                .targets
                                .get(&img)
                                .ok_or_else(|| format!("CopyImgToBuf unknown image {img_id}"))?;
                            if t.samples != 1 {
                                return Err(format!(
                                    "CopyImgToBuf source {img_id} must be single-sampled (got {}x)",
                                    t.samples
                                ));
                            }
                            let (bw, bh) = t.kind.block_extent();
                            (
                                bw,
                                bh,
                                t.kind.block_bytes(),
                                t.mip_levels,
                                t.array_layers,
                                t.depth,
                                t.stencil_bo.is_some(),
                            )
                        };
                        for r in &regions {
                            if depth > 1 {
                                if r.mip_level >= mip_levels
                                    || r.base_array_layer != 0
                                    || r.layer_count != 1
                                    || r.img_z.checked_add(r.extent_d).is_none_or(|e| e > depth)
                                {
                                    return Err("CopyImgToBuf 3D subresource out of bounds".into());
                                }
                            } else if r.mip_level >= mip_levels
                                || r.base_array_layer
                                    .checked_add(r.layer_count)
                                    .is_none_or(|e| e > array_layers)
                                || r.img_z != 0
                                || r.extent_d > 1
                            {
                                return Err("CopyImgToBuf subresource out of bounds".into());
                            }
                            if r.extent_w == 0 || r.extent_h == 0 || r.extent_d == 0 {
                                continue;
                            }
                            if r.buffer_row_length != 0 && r.buffer_row_length < r.extent_w {
                                return Err(
                                    "CopyImgToBuf buffer_row_length < extent_w".into(),
                                );
                            }
                            if r.buffer_image_height != 0 && r.buffer_image_height < r.extent_h {
                                return Err(
                                    "CopyImgToBuf buffer_image_height < extent_h".into(),
                                );
                            }
                            let is_stencil = r.aspect_mask == 4;
                            let (reg_blk_w, reg_blk_h, reg_blk_bytes) = if is_stencil {
                                if !has_stencil {
                                    return Err("CopyImgToBuf STENCIL aspect on source without stencil".into());
                                }
                                if r.mip_level != 0 {
                                    return Err("CopyImgToBuf STENCIL mip_level must be 0".into());
                                }
                                (1u32, 1u32, 1u32)
                            } else {
                                (blk_w, blk_h, blk_bytes)
                            };
                            let row_pitch_px = if r.buffer_row_length == 0 {
                                r.extent_w
                            } else {
                                r.buffer_row_length
                            };
                            let img_h_px = if r.buffer_image_height == 0 {
                                r.extent_h
                            } else {
                                r.buffer_image_height
                            };
                            let row_pitch_blocks = row_pitch_px.div_ceil(reg_blk_w);
                            let cols_blocks = r.extent_w.div_ceil(reg_blk_w);
                            let rows_blocks = r.extent_h.div_ceil(reg_blk_h);
                            let img_h_blocks = img_h_px.div_ceil(reg_blk_h);
                            let layer_stride = u64::from(row_pitch_blocks)
                                .checked_mul(u64::from(img_h_blocks))
                                .and_then(|b| b.checked_mul(u64::from(reg_blk_bytes)))
                                .ok_or("CopyImgToBuf layer stride overflow")?;
                            let slice_count = if depth > 1 { r.extent_d } else { r.layer_count };
                            let base_slice = if depth > 1 { r.img_z } else { r.base_array_layer };
                            for slice_off in 0..slice_count {
                                let layer_buf_off = r
                                    .buffer_offset
                                    .checked_add(u64::from(slice_off).checked_mul(layer_stride).ok_or("CopyImgToBuf layer offset overflow")?)
                                    .ok_or("CopyImgToBuf buffer offset overflow")?;
                                let pixels = if is_stencil {
                                    st.read_stencil_layer_rect(
                                        img,
                                        base_slice + slice_off,
                                        r.img_x,
                                        r.img_y,
                                        r.extent_w,
                                        r.extent_h,
                                    )?
                                } else {
                                    st.read_target_subresource_rect(
                                        img,
                                        r.mip_level,
                                        base_slice + slice_off,
                                        r.img_x,
                                        r.img_y,
                                        r.extent_w,
                                        r.extent_h,
                                    )?.1
                                };
                                if r.buffer_row_length == 0 || row_pitch_blocks == cols_blocks {
                                    st.write_buffer_range(
                                        ResourceId(buf_id),
                                        layer_buf_off,
                                        &pixels,
                                    )?;
                                } else {
                                    let tight = (cols_blocks as usize) * (reg_blk_bytes as usize);
                                    let dst_stride = u64::from(row_pitch_blocks) * u64::from(reg_blk_bytes);
                                    for row in 0..rows_blocks as usize {
                                        let off = layer_buf_off
                                            .checked_add((row as u64) * dst_stride)
                                            .ok_or("CopyImgToBuf offset overflow")?;
                                        st.write_buffer_range(
                                            ResourceId(buf_id),
                                            off,
                                            &pixels[row * tight..(row + 1) * tight],
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                    FrameOp::CopyImage => {
                        if active_rp.is_some() {
                            return Err("CopyImage inside active render pass".into());
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let cmd = CopyImageCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let src_id = ResourceId(cmd.src_image_id);
                        let dst_id = ResourceId(cmd.dst_image_id);
                        if let Some((src_va, dst_va, bytes)) = msaa_whole_copy(st, src_id, dst_id, &cmd)? {
                            // Two multisampled images of one size, format
                            // and layout, copied whole (the only MSAA copy
                            // the driver records): the footprint byte for byte.
                            comp_blob.dma_copy(dst_va, src_va, bytes);
                            comp_has_work = true;
                            comp_flushed = false;
                            comp_wrote_image = true;
                            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                            continue;
                        }
                        let (src_kind, src_bpp, src_mips, src_layers, src_depth, src_layout) = {
                            let t = st.targets.get(&src_id).ok_or("CopyImage unknown src image")?;
                            if t.samples != 1 {
                                return Err(format!(
                                    "CopyImage src {} must be single-sampled (got {}x)",
                                    cmd.src_image_id, t.samples
                                ));
                            }
                            (t.kind, t.kind.block_bytes(), t.mip_levels, t.array_layers, t.depth, t.layout.clone())
                        };
                        let (dst_kind, dst_bpp, dst_mips, dst_layers, dst_depth, dst_layout) = {
                            let t = st.targets.get(&dst_id).ok_or("CopyImage unknown dst image")?;
                            if t.samples != 1 {
                                return Err(format!(
                                    "CopyImage dst {} must be single-sampled (got {}x)",
                                    cmd.dst_image_id, t.samples
                                ));
                            }
                            (t.kind, t.kind.block_bytes(), t.mip_levels, t.array_layers, t.depth, t.layout.clone())
                        };
                        let src_blk = src_kind.block_extent();
                        let dst_blk = dst_kind.block_extent();
                        validate_copy_image_regions(
                            &cmd,
                            src_bpp,
                            src_blk,
                            src_mips,
                            src_layers,
                            src_depth,
                            &src_layout,
                            dst_bpp,
                            dst_blk,
                            dst_mips,
                            dst_layers,
                            dst_depth,
                            &dst_layout,
                        )?;
                        let src_effective = src_depth.max(src_layers);
                        let dst_effective = dst_depth.max(dst_layers);
                        for r in &cmd.regions {
                            let w = r.extent[0];
                            let h = r.extent[1];
                            let slice_count = if src_depth > 1 {
                                r.extent[2]
                            } else {
                                r.src_subresource.layer_count
                            };
                            let src_base = if src_depth > 1 {
                                r.src_offset[2] as u32
                            } else {
                                r.src_subresource.base_array_layer
                            };
                            let dst_base = if dst_depth > 1 {
                                r.dst_offset[2] as u32
                            } else {
                                r.dst_subresource.base_array_layer
                            };
                            let (_, _, src_mw, src_mh) = image_subresource_offset(
                                &src_layout,
                                r.src_subresource.mip_level,
                                src_base,
                                src_effective,
                            )?;
                            let (_, _, dst_mw, dst_mh) = image_subresource_offset(
                                &dst_layout,
                                r.dst_subresource.mip_level,
                                dst_base,
                                dst_effective,
                            )?;
                            let (dst_w, dst_h) = copy_image_dst_extent(
                                src_blk,
                                dst_blk,
                                src_mw,
                                src_mh,
                                dst_mw,
                                dst_mh,
                                r.src_offset[0] as u32,
                                r.src_offset[1] as u32,
                                r.dst_offset[0] as u32,
                                r.dst_offset[1] as u32,
                                w,
                                h,
                            )?;
                            for slice_off in 0..slice_count {
                                let (_, pixels) = st.read_target_subresource_rect(
                                    src_id,
                                    r.src_subresource.mip_level,
                                    src_base + slice_off,
                                    r.src_offset[0] as u32,
                                    r.src_offset[1] as u32,
                                    w,
                                    h,
                                )?;
                                st.write_target_subresource_rect(
                                    dst_id,
                                    r.dst_subresource.mip_level,
                                    dst_base + slice_off,
                                    r.dst_offset[0] as u32,
                                    r.dst_offset[1] as u32,
                                    dst_w,
                                    dst_h,
                                    0,
                                    &pixels,
                                )?;
                            }
                        }
                    }
                    FrameOp::Blit => {
                        if active_rp.is_some() {
                            return Err("Blit inside active render pass".into());
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let (src_id_raw, dst_id_raw, filter, regions) = parse_blit_regions(body)?;
                        let src_id = ResourceId(src_id_raw);
                        let dst_id = ResourceId(dst_id_raw);
                        let (src_kind, sbpp, src_mips, src_layers, src_depth, src_layout) = {
                            let t = st.targets.get(&src_id).ok_or("Blit unknown src")?;
                            if t.samples != 1 {
                                return Err(format!(
                                    "Blit src {src_id_raw} must be single-sampled (got {}x)",
                                    t.samples
                                ));
                            }
                            (
                                t.kind,
                                t.kind.bytes_per_pixel() as usize,
                                t.mip_levels,
                                t.array_layers,
                                t.depth,
                                t.layout.clone(),
                            )
                        };
                        let (dst_kind, dbpp, dst_mips, dst_layers, dst_depth, dst_layout) = {
                            let t = st.targets.get(&dst_id).ok_or("Blit unknown dst")?;
                            if t.samples != 1 {
                                return Err(format!(
                                    "Blit dst {dst_id_raw} must be single-sampled (got {}x)",
                                    t.samples
                                ));
                            }
                            (
                                t.kind,
                                t.kind.bytes_per_pixel() as usize,
                                t.mip_levels,
                                t.array_layers,
                                t.depth,
                                t.layout.clone(),
                            )
                        };
                        if src_kind.is_bc() || dst_kind.is_bc() {
                            return Err("Blit does not support block-compressed formats".into());
                        }
                        // Any pair Vulkan allows converts (direct_wave_a::blit_conversion).
                        let _ = sbpp;
                        crate::tier3_rdna4::direct_wave_a::blit_conversion(src_kind, dst_kind)?;
                        let src_effective = src_depth.max(src_layers);
                        let dst_effective = dst_depth.max(dst_layers);
                        for reg in &regions {
                            if reg.src_mip >= src_mips || reg.dst_mip >= dst_mips {
                                return Err("Blit mip_level out of bounds".into());
                            }
                            if reg
                                .src_base_layer
                                .checked_add(reg.src_layer_count)
                                .is_none_or(|e| e > src_layers)
                                || reg
                                    .dst_base_layer
                                    .checked_add(reg.dst_layer_count)
                                    .is_none_or(|e| e > dst_layers)
                            {
                                return Err("Blit array layer out of bounds".into());
                            }
                            let [sz0, sz1] = reg.src_z_bounds;
                            let [dz0, dz1] = reg.dst_z_bounds;
                            if sz0.max(sz1) > src_depth as i32 || dz0.max(dz1) > dst_depth as i32 {
                                return Err("Blit Z bound out of range".into());
                            }
                            if src_depth > 1 && (reg.src_base_layer != 0 || reg.src_layer_count != 1) {
                                return Err("Blit 3D src must use layer 0 count 1".into());
                            }
                            if dst_depth > 1 && (reg.dst_base_layer != 0 || reg.dst_layer_count != 1) {
                                return Err("Blit 3D dst must use layer 0 count 1".into());
                            }
                            let src_base_slice = if src_depth > 1 { 0 } else { reg.src_base_layer };
                            let dst_base_slice = if dst_depth > 1 { 0 } else { reg.dst_base_layer };
                            let (_, _, sw, sh) = image_subresource_offset(
                                &src_layout,
                                reg.src_mip,
                                src_base_slice,
                                src_effective,
                            )?;
                            let (_, _, dw_img, dh_img) = image_subresource_offset(
                                &dst_layout,
                                reg.dst_mip,
                                dst_base_slice,
                                dst_effective,
                            )?;
                            if src_depth > 1 || dst_depth > 1 {
                                let dz_min = dz0.min(dz1) as u32;
                                let dz_max = dz0.max(dz1) as u32;
                                if dz_min == dz_max || sz0 == sz1 {
                                    continue;
                                }
                                // Each destination slice reads one or two
                                // whole source slices (a 2D source once).
                                let src_reads = if src_depth == 1 { 1 } else { 2 * u64::from(dz_max - dz_min) };
                                charge_blit_budget(&mut blit_texels, sw, sh, src_reads, reg, dw_img, dh_img, u64::from(dz_max - dz_min), filter)?;
                                let cached_2d_src = if src_depth == 1 {
                                    Some(
                                        st.read_target_subresource_rect(
                                            src_id,
                                            reg.src_mip,
                                            reg.src_base_layer,
                                            0,
                                            0,
                                            sw,
                                            sh,
                                        )?
                                        .1,
                                    )
                                } else {
                                    None
                                };
                                for dst_z in dz_min..dz_max {
                                    let out = if let Some(full_src) = cached_2d_src.as_ref() {
                                        execute_blit_region_pixels_filtered(
                                            full_src,
                                            sw,
                                            sh,
                                            dw_img,
                                            dh_img,
                                            dbpp,
                                            reg,
                                            Some(src_kind),
                                            Some(dst_kind),
                                            filter,
                                        )?
                                    } else {
                                        let (z0, z1, tz) = compute_blit_z_sample(
                                            dst_z,
                                            reg.src_z_bounds,
                                            reg.dst_z_bounds,
                                            src_depth,
                                            filter,
                                        );
                                        let (_, slice0_src) = st.read_target_subresource_rect(
                                            src_id, reg.src_mip, z0, 0, 0, sw, sh,
                                        )?;
                                        let Some((dx0, dy0, dw, dh, buf0)) =
                                            execute_blit_region_pixels_filtered(
                                                &slice0_src,
                                                sw,
                                                sh,
                                                dw_img,
                                                dh_img,
                                                dbpp,
                                                reg,
                                                Some(src_kind),
                                                Some(dst_kind),
                                                filter,
                                            )?
                                        else {
                                            continue;
                                        };
                                        if z1 != z0 && tz > 0.0 {
                                            let (_, slice1_src) = st.read_target_subresource_rect(
                                                src_id, reg.src_mip, z1, 0, 0, sw, sh,
                                            )?;
                                            if let Some((_, _, _, _, buf1)) =
                                                execute_blit_region_pixels_filtered(
                                                    &slice1_src,
                                                    sw,
                                                    sh,
                                                    dw_img,
                                                    dh_img,
                                                    dbpp,
                                                    reg,
                                                    Some(src_kind),
                                                    Some(dst_kind),
                                                    filter,
                                                )?
                                            {
                                                let blended = blend_blit_z_slices(
                                                    &buf0, &buf1, tz, dbpp, dst_kind,
                                                )?;
                                                Some((dx0, dy0, dw, dh, blended))
                                            } else {
                                                Some((dx0, dy0, dw, dh, buf0))
                                            }
                                        } else {
                                            Some((dx0, dy0, dw, dh, buf0))
                                        }
                                    };
                                    let Some((dx0, dy0, dw, dh, dst_buf)) = out else {
                                        continue;
                                    };
                                    let dst_slice = if dst_depth > 1 { dst_z } else { reg.dst_base_layer };
                                    st.write_target_subresource_rect(
                                        dst_id, reg.dst_mip, dst_slice, dx0, dy0, dw, dh, 0, &dst_buf,
                                    )?;
                                }
                            } else {
                                if sz0 > sz1 || dz0 > dz1 || sz1 > 1 || dz1 > 1 {
                                    return Err("Blit 3D Z slice out of range for 2D image".into());
                                }
                                if reg.src_layer_count != reg.dst_layer_count {
                                    return Err("Blit src and dst layer counts differ".into());
                                }
                                let n = u64::from(reg.src_layer_count);
                                charge_blit_budget(&mut blit_texels, sw, sh, n, reg, dw_img, dh_img, n, filter)?;
                                let gpu_store = gpu_blit_store_format(dst_kind).filter(|_| {
                                    gpu_blit_enabled()
                                        && gpu_blit_source_ok(src_kind, dst_kind)
                                        && [src_id, dst_id].iter().all(|id| st.targets.get(id).is_some_and(|t| !t.dcc && t.samples == 1))
                                });
                                if let (Some((store_fmt, encode)), Some(src_fmt)) = (gpu_store, src_kind.desc_format()) {
                                    let Some(push) = gpu_blit_push(reg, sw, sh, dw_img, dh_img, filter, encode) else {
                                        continue;
                                    };
                                    let (code_va, abi, vgprs, local_size, lds_bytes, scratch_dwords) = st.ensure_blit_kernel()?;
                                    log::info!("blit path=gpu src={src_kind:?} dst={dst_kind:?} layers={}", reg.src_layer_count);
                                    for layer_off in 0..reg.src_layer_count {
                                        let src_layer = reg.src_base_layer.checked_add(layer_off).ok_or("Blit src layer overflow")?;
                                        let dst_layer = reg.dst_base_layer.checked_add(layer_off).ok_or("Blit dst layer overflow")?;
                                        let (src_desc, _, _) = st.blit_image_desc(src_id, reg.src_mip, src_layer, src_fmt, false)?;
                                        let (dst_desc, _, _) = st.blit_image_desc(dst_id, reg.dst_mip, dst_layer, store_fmt, true)?;
                                        let mut bound = BoundDescriptors::default();
                                        bound.images.insert((0, 0), (1, ImageUsage::Sampled));
                                        bound.images.insert((0, 1), (2, ImageUsage::Storage));
                                        let table = pack_full_descriptor_table_with_arrays(
                                            &abi,
                                            &bound,
                                            |k| match k {
                                                1 => Ok(src_desc.clone()),
                                                2 => Ok(dst_desc.clone()),
                                                _ => Err("unexpected Blit image key".into()),
                                            },
                                            |_| Err("unexpected Blit sampler lookup".into()),
                                            |_| Err("unexpected Blit AS lookup".into()),
                                            |_| Err("unexpected Blit slab lookup".into()),
                                        )?;
                                        if desc_slot >= DESC_RING_SLOTS {
                                            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                            desc_slot = 0;
                                        }
                                        let desc_table_va = st.write_desc_slot(desc_slot, &table)?;
                                        desc_slot += 1;
                                        let scratch = st.ensure_scratch(scratch_dwords)?;
                                        let push_len = 4 * BLIT_PUSH_WORDS;
                                        let (off, pn) = match alloc_push_ring_offset(&mut push_cursor, &mut push_slot, push_len, wave29_opt_enabled(), MAX_PUSH_BYTES, PUSH_RING_BYTES as usize) {
                                            Some(pair) => pair,
                                            None => {
                                                flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                                push_slot = 0;
                                                push_cursor = 0;
                                                alloc_push_ring_offset(&mut push_cursor, &mut push_slot, push_len, wave29_opt_enabled(), MAX_PUSH_BYTES, PUSH_RING_BYTES as usize)
                                                    .ok_or("push ring capacity too small for Blit")?
                                            }
                                        };
                                        let mut push_bytes = [0u8; MAX_PUSH_BYTES];
                                        for (i, w) in push.iter().enumerate() {
                                            push_bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
                                        }
                                        let push_va = st.write_push_bytes(off, &push_bytes, pn)?;
                                        push_dirty = true;
                                        last_push_va = None;
                                        let groups = [push[2].div_ceil(8), push[3].div_ceil(8), 1];
                                        validate_dispatch_groups(groups, "Blit")?;
                                        let user_sgprs = build_compute_user_sgprs(&abi, &HashMap::new(), Some(desc_table_va), Some(push_va), groups)?;
                                        emit_dispatch_at(
                                            &mut comp_blob,
                                            &Dispatch {
                                                shader_va: code_va,
                                                vgprs,
                                                user_sgprs,
                                                threads: local_size,
                                                groups,
                                                wave32: true,
                                                wgp_mode: false,
                                                lds_bytes,
                                                scratch,
                                            },
                                            [0; 3],
                                        )?;
                                        last_compute_state = None;
                                        // The ring may have wrapped above, so the
                                        // client's cached table slot may be ours now.
                                        last_compute_desc_table = None;
                                        comp_has_work = true;
                                        comp_flushed = false;
                                        comp_wrote_image = true;
                                    }
                                    comp_blob.cs_partial_flush();
                                    comp_blob.acquire_l1();
                                    comp_flushed = true;
                                    continue;
                                }
                                log::info!("blit path=cpu src={src_kind:?} dst={dst_kind:?} layers={}", reg.src_layer_count);
                                for layer_off in 0..reg.src_layer_count {
                                    let src_layer = reg.src_base_layer.checked_add(layer_off).ok_or("Blit src layer overflow")?;
                                    let dst_layer = reg.dst_base_layer.checked_add(layer_off).ok_or("Blit dst layer overflow")?;
                                    let (_, full_src) = st.read_target_subresource_rect(
                                        src_id, reg.src_mip, src_layer, 0, 0, sw, sh,
                                    )?;
                                    let Some((dx0, dy0, dw, dh, dst_buf)) =
                                        execute_blit_region_pixels_filtered(
                                            &full_src,
                                            sw,
                                            sh,
                                            dw_img,
                                            dh_img,
                                            dbpp,
                                            reg,
                                            Some(src_kind),
                                            Some(dst_kind),
                                            filter,
                                        )?
                                    else {
                                        continue;
                                    };
                                    st.write_target_subresource_rect(
                                        dst_id, reg.dst_mip, dst_layer, dx0, dy0, dw, dh, 0, &dst_buf,
                                    )?;
                                }
                            }
                        }
                    }
                    FrameOp::ResolveImage => {
                        if active_rp.is_some() {
                            return Err("ResolveImage inside active render pass".into());
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let cmd = ResolveImageCmd::from_bytes(body).map_err(|e| e.to_string())?;

                        let (src_target_id, src_layer) = if let Some(v) = st.image_views.get(&ResourceId(cmd.src_image_id)) {
                            if !matches!(v.view_type, WireImageViewType::Tex2D | WireImageViewType::Tex2DArray) {
                                return Err("ResolveImage src view must be Tex2D or Tex2DArray".into());
                            }
                            (v.image_id, v.base_array_layer)
                        } else {
                            (ResourceId(cmd.src_image_id), 0)
                        };
                        let (dst_target_id, dst_mip, dst_layer, dst_view_fmt) =
                            if let Some(v) = st.image_views.get(&ResourceId(cmd.dst_image_id)) {
                                if !matches!(v.view_type, WireImageViewType::Tex2D | WireImageViewType::Tex2DArray) {
                                    return Err("ResolveImage dst view must be Tex2D or Tex2DArray".into());
                                }
                                (v.image_id, v.base_mip_level, v.base_array_layer, v.format)
                            } else {
                                (ResourceId(cmd.dst_image_id), 0, 0, 0)
                            };

                        let src_desc = {
                            let t = st
                                .targets
                                .get(&src_target_id)
                                .ok_or_else(|| format!("ResolveImage unknown src {}", cmd.src_image_id))?;
                            if src_layer >= t.array_layers {
                                return Err(format!(
                                    "ResolveImage src layer {src_layer} >= array_layers {}",
                                    t.array_layers
                                ));
                            }
                            let fmt = t
                                .kind
                                .desc_format()
                                .ok_or("ResolveImage src has no descriptor format")?;
                            let layer_off = u64::from(src_layer)
                                .checked_mul(t.layout.one_layer_bytes)
                                .ok_or("ResolveImage src layer offset overflow")?;
                            let src_va = t
                                .gpu_va()
                                .checked_add(layer_off)
                                .ok_or("ResolveImage src layer VA overflow")?;
                            (
                                t.kind,
                                t.samples,
                                t.width,
                                t.height,
                                ImageDescSource {
                                    va: src_va,
                                    width: t.width,
                                    height: t.height,
                                    pitch_bytes: 0,
                                    format: fmt,
                                    view_type: ImageViewType::Tex2DMsaa,
                                    base_level: 0,
                                    last_level: 0,
                                    mip_levels: 1,
                                    array_layers: 1,
                                    base_array_layer: 0,
                                    byte_size: Some(t.layout.one_layer_bytes),
                                    allow_storage: false,
                                    sw_mode: SW_MODE_64KB_2D,
                                    samples: t.samples,
                                    dcc: t.dcc,
                                    swizzle_override: None,
                                    htile_va: None,
                                },
                            )
                        };
                        let dst_desc = {
                            let t = st
                                .targets
                                .get(&dst_target_id)
                                .ok_or_else(|| format!("ResolveImage unknown dst {}", cmd.dst_image_id))?;
                            let dst_kind = if dst_view_fmt != 0 {
                                vk_format_to_image_kind(dst_view_fmt)?
                            } else {
                                t.kind
                            };
                            if dst_kind.bytes_per_pixel() != t.kind.bytes_per_pixel() {
                                return Err("ResolveImage dst view bpp mismatches backing image".into());
                            }
                            let fmt = dst_kind
                                .desc_format()
                                .ok_or("ResolveImage dst has no descriptor format")?;
                            let (sub_off, mip_pitch, mip_w, mip_h) = image_subresource_offset(
                                &t.layout,
                                dst_mip,
                                dst_layer,
                                t.array_layers,
                            )?;
                            let (dst_va, desc_w, desc_h, desc_pitch, desc_base_level, desc_last_level, desc_mip_levels, desc_bytes) =
                                if !t.tiled_64kb && dst_mip > 0 {
                                    let mip_va = t
                                        .gpu_va()
                                        .checked_add(sub_off)
                                        .ok_or("ResolveImage dst mip VA overflow")?;
                                    let mip_bytes = u64::from(mip_pitch)
                                        .checked_mul(u64::from(mip_h))
                                        .ok_or("ResolveImage dst mip bytes overflow")?;
                                    (mip_va, mip_w, mip_h, mip_pitch, 0u32, 0u32, 1u32, mip_bytes)
                                } else {
                                    if t.layers_named() {
                                        return Err("ResolveImage into a layered tiled image is not implemented".into());
                                    }
                                    let layer_off = u64::from(dst_layer)
                                        .checked_mul(t.layout.one_layer_bytes)
                                        .ok_or("ResolveImage dst layer offset overflow")?;
                                    let layer_va = t
                                        .gpu_va()
                                        .checked_add(layer_off)
                                        .ok_or("ResolveImage dst layer VA overflow")?;
                                    (
                                        layer_va,
                                        t.width,
                                        t.height,
                                        if t.tiled_64kb { 0 } else { t.pitch_bytes },
                                        dst_mip,
                                        dst_mip,
                                        t.mip_levels,
                                        t.layout.one_layer_bytes,
                                    )
                                };
                            (
                                dst_kind,
                                t.samples,
                                mip_w,
                                mip_h,
                                ImageDescSource {
                                    va: dst_va,
                                    width: desc_w,
                                    height: desc_h,
                                    pitch_bytes: desc_pitch,
                                    format: fmt,
                                    view_type: ImageViewType::Tex2D,
                                    base_level: desc_base_level,
                                    last_level: desc_last_level,
                                    mip_levels: desc_mip_levels,
                                    array_layers: 1,
                                    base_array_layer: 0,
                                    byte_size: Some(desc_bytes),
                                    allow_storage: matches!(
                                        dst_kind,
                                        DirectImageKind::Color { .. } | DirectImageKind::StorageOnly { .. }
                                    ),
                                    sw_mode: t.sw_mode,
                                    samples: t.samples,
                                    dcc: t.dcc,
                                    swizzle_override: None,
                                    htile_va: None,
                                },
                            )
                        };
                        validate_resolve_image_cmd(
                            &cmd,
                            src_desc.0,
                            src_desc.1,
                            src_desc.2,
                            src_desc.3,
                            dst_desc.0,
                            dst_desc.1,
                            dst_desc.2,
                            dst_desc.3,
                        )?;

                        if !cmd.regions.is_empty() {
                            let (code_va, abi, vgprs, local_size, lds_bytes, scratch_dwords) =
                                if dst_desc.0.is_integer_color() {
                                    st.ensure_resolve_uint_kernel()?
                                } else {
                                    st.ensure_resolve_kernel()?
                                };
                            let mut resolve_bound = BoundDescriptors::default();
                            resolve_bound.images.insert((0, 0), (1, ImageUsage::Sampled));
                            resolve_bound.images.insert((0, 1), (2, ImageUsage::Storage));
                            let src_img_src = src_desc.4;
                            let dst_img_src = dst_desc.4;
                            let table = pack_full_descriptor_table_with_arrays(
                                &abi,
                                &resolve_bound,
                                |img_key| match img_key {
                                    1 => Ok(src_img_src.clone()),
                                    2 => Ok(dst_img_src.clone()),
                                    _ => Err("unexpected ResolveImage image key".into()),
                                },
                                |_| Err("unexpected ResolveImage sampler lookup".into()),
                                |_| Err("unexpected ResolveImage AS lookup".into()),
                                |_| Err("unexpected ResolveImage slab lookup".into()),
                            )?;
                            if desc_slot >= DESC_RING_SLOTS {
                                flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                desc_slot = 0;
                            }
                            let desc_table_va = st.write_desc_slot(desc_slot, &table)?;
                            desc_slot += 1;
                            let scratch = st.ensure_scratch(scratch_dwords)?;
                            let empty_bufs = HashMap::new();

                            for r in &cmd.regions {
                                let dense_push = wave29_opt_enabled();
                                let (off, n) = match alloc_push_ring_offset(
                                    &mut push_cursor,
                                    &mut push_slot,
                                    24,
                                    dense_push,
                                    MAX_PUSH_BYTES,
                                    PUSH_RING_BYTES as usize,
                                ) {
                                    Some(pair) => pair,
                                    None => {
                                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                        push_slot = 0;
                                        push_cursor = 0;
                                        alloc_push_ring_offset(
                                            &mut push_cursor,
                                            &mut push_slot,
                                            24,
                                            dense_push,
                                            MAX_PUSH_BYTES,
                                            PUSH_RING_BYTES as usize,
                                        )
                                        .ok_or("push ring capacity too small for ResolveImage")?
                                    }
                                };
                                let mut resolve_push = [0u8; MAX_PUSH_BYTES];
                                let words = [
                                    r.src_x,
                                    r.src_y,
                                    r.dst_x,
                                    r.dst_y,
                                    i32::try_from(r.width).map_err(|_| "ResolveImage width exceeds i32")?,
                                    i32::try_from(r.height).map_err(|_| "ResolveImage height exceeds i32")?,
                                ];
                                for (idx, w) in words.iter().enumerate() {
                                    resolve_push[idx * 4..(idx + 1) * 4]
                                        .copy_from_slice(&w.to_le_bytes());
                                }
                                let region_push_va = st.write_push_bytes(off, &resolve_push, n)?;
                                push_dirty = true;
                                last_push_va = None;

                                let groups = [r.width.div_ceil(8), r.height.div_ceil(8), 1];
                                validate_dispatch_groups(groups, "ResolveImage")?;
                                let user_sgprs = build_compute_user_sgprs(
                                    &abi,
                                    &empty_bufs,
                                    Some(desc_table_va),
                                    Some(region_push_va),
                                    groups,
                                )?;
                                emit_dispatch_at(
                                    &mut comp_blob,
                                    &Dispatch {
                                        shader_va: code_va,
                                        vgprs,
                                        user_sgprs,
                                        threads: local_size,
                                        groups,
                                        wave32: true,
                                        wgp_mode: false,
                                        lds_bytes,
                                        scratch,
                                    },
                                    [0; 3],
                                )?;
                                last_compute_state = None;
                                last_compute_desc_table = None;
                                comp_has_work = true;
                                comp_flushed = false;
                                comp_wrote_image = true;
                            }
                            if comp_has_work {
                                comp_blob.cs_partial_flush();
                                comp_blob.acquire_l1();
                                comp_flushed = true;
                            }
                        }
                    }
                    FrameOp::BuildAccelerationStructures => {
                        if active_rp.is_some() {
                            return Err("BuildAccelerationStructures inside render pass".into());
                        }
                        let cmd = BuildAccelerationStructuresCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        for entry in &cmd.entries {
                            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                            let as_id = ResourceId(entry.dst_as_id);
                            let (expected_kind, dst_va, dst_size, dst_buf_id, dst_off, last_size) = {
                                let rec = st
                                    .accel_structs
                                    .get(&as_id)
                                    .ok_or_else(|| {
                                        format!("unknown target AS {}", entry.dst_as_id)
                                    })?;
                                (
                                    rec.kind,
                                    rec.va,
                                    rec.size,
                                    rec.buffer_id,
                                    rec.offset,
                                    rec.last_size_bytes,
                                )
                            };
                            let blas_lookup =
                                if entry.as_kind == AccelerationStructureKind::TopLevel as u32 {
                                    st.collect_blas_lookup(as_id)
                                } else {
                                    Vec::new()
                                };
                            let lookup_fn = |va: u64| -> Option<BlasLookupInfo> {
                                blas_lookup.iter().find(|(bva, _)| *bva == va).map(|(_, info)| *info)
                            };
                            let write_built_bytes = |st: &mut DirectState,
                                                     comp_blob: &mut Blob,
                                                     comp_has_work: &mut bool,
                                                     comp_flushed: &mut bool,
                                                     comp_wrote_image: &mut bool,
                                                     pending_compute_queries: &mut PendingQueryWrites,
                                                     upload_cursor: &mut usize,
                                                     last_compute_state: &mut Option<ComputeStateKey>,
                                                     bytes: &[u8]|
                             -> Result<(), String> {
                                let can_batch_vram_dma = !bytes.is_empty()
                                    && (bytes.len() as u64) <= UPDATE_UPLOAD_RING_BYTES
                                    && st.buffers.get(&dst_buf_id).is_some_and(|b| b.is_vram);
                                if can_batch_vram_dma {
                                    if st.buffers.get(&dst_buf_id).is_some_and(|b| b.shadow_dirty_for_gpu) {
                                        flush_dirty_gpu_shadows(
                                            st,
                                            comp_blob,
                                            comp_has_work,
                                            comp_flushed,
                                            comp_wrote_image,
                                            pending_compute_queries,
                                            upload_cursor,
                                            last_compute_state,
                                        )?;
                                    }
                                    if let Some(dst_buf) = st.buffers.get_mut(&dst_buf_id) {
                                        dst_buf.shadow = None;
                                    }
                                    let aligned_len = bytes.len().next_multiple_of(256);
                                    if *upload_cursor + aligned_len > UPDATE_UPLOAD_RING_BYTES as usize {
                                        flush_compute(
                                            st,
                                            comp_blob,
                                            comp_has_work,
                                            comp_flushed,
                                            comp_wrote_image,
                                            pending_compute_queries,
                                        )?;
                                        *upload_cursor = 0;
                                    }
                                    let src_va = st.stage_upload_bytes(*upload_cursor, bytes)?;
                                    *upload_cursor += aligned_len;
                                    comp_blob.dma_copy(dst_va, src_va, bytes.len() as u64);
                                    comp_blob.acquire_all();
                                    *comp_has_work = true;
                                    *comp_flushed = false;
                                    Ok(())
                                } else {
                                    st.write_buffer_range(dst_buf_id, dst_off, bytes)
                                }
                            };
                            match entry.mode {
                                0 => {
                                    let (built, blas_vas) = build_as_from_entry_with_pointers(
                                        entry,
                                        expected_kind,
                                        dst_va,
                                        dst_size,
                                        |va, sz| st.read_va_range(va, sz),
                                        lookup_fn,
                                    )?;
                                    write_built_bytes(
                                        st,
                                        &mut comp_blob,
                                        &mut comp_has_work,
                                        &mut comp_flushed,
                                        &mut comp_wrote_image,
                                        &mut pending_compute_queries,
                                        &mut upload_cursor,
                                        &mut last_compute_state,
                                        &built.bytes,
                                    )?;
                                    if let Some(rec) = st.accel_structs.get_mut(&as_id) {
                                        rec.last_built = Some((
                                            built.root_node_ptr,
                                            built.header.aabb_min,
                                            built.header.aabb_max,
                                        ));
                                        rec.last_size_bytes = Some(built.header.size_bytes);
                                        rec.last_built_is_tlas = entry.as_kind == AccelerationStructureKind::TopLevel as u32;
                                        rec.last_tlas_blas_vas = blas_vas;
                                    }
                                }
                                1 => {
                                    let src_id = if entry.src_as_id != 0 {
                                        ResourceId(entry.src_as_id)
                                    } else {
                                        as_id
                                    };
                                    let (src_buf_id, src_off, src_last_size) = if src_id == as_id {
                                        (dst_buf_id, dst_off, last_size)
                                    } else {
                                        let src_rec = st.accel_structs.get(&src_id).ok_or_else(|| {
                                            format!("unknown source AS {} for Update", entry.src_as_id)
                                        })?;
                                        (src_rec.buffer_id, src_rec.offset, src_rec.last_size_bytes)
                                    };
                                    let bvh_len = src_last_size.ok_or_else(|| {
                                        format!(
                                            "AS {} cannot be refitted before initial build",
                                            src_id.raw()
                                        )
                                    })?;
                                    if bvh_len < ACCEL_HEADER_BYTES as u64 {
                                        return Err("AS refit source BVH size invalid".into());
                                    }
                                    let mut bvh_bytes =
                                        st.read_buffer_range(src_buf_id, src_off, bvh_len)?;
                                    let mut refit_entry = entry.clone();
                                    if refit_entry.src_as_id == 0 {
                                        refit_entry.src_as_id = src_id.raw();
                                    }
                                    let refit_res = (bvh_len <= dst_size)
                                        .then(|| {
                                            refit_as_from_entry_with_pointers(
                                                &refit_entry,
                                                expected_kind,
                                                &mut bvh_bytes,
                                                |va, sz| st.read_va_range(va, sz),
                                                lookup_fn,
                                            )
                                            .and_then(|(hdr_pre, blas_vas)| {
                                                let hdr = retarget_bvh_header_va(&mut bvh_bytes, dst_va)
                                                    .unwrap_or(hdr_pre);
                                                Ok((hdr, blas_vas))
                                            })
                                        })
                                        .transpose();
                                    match refit_res {
                                        Ok(Some((hdr, blas_vas))) => {
                                            write_built_bytes(
                                                st,
                                                &mut comp_blob,
                                                &mut comp_has_work,
                                                &mut comp_flushed,
                                                &mut comp_wrote_image,
                                                &mut pending_compute_queries,
                                                &mut upload_cursor,
                                                &mut last_compute_state,
                                                &bvh_bytes,
                                            )?;
                                            if let Some(rec) = st.accel_structs.get_mut(&as_id) {
                                                rec.last_built = Some((
                                                    hdr.root_node_ptr,
                                                    hdr.aabb_min,
                                                    hdr.aabb_max,
                                                ));
                                                rec.last_size_bytes = Some(hdr.size_bytes);
                                                rec.last_built_is_tlas = entry.as_kind == AccelerationStructureKind::TopLevel as u32;
                                                rec.last_tlas_blas_vas = blas_vas;
                                            }
                                        }
                                        _ => {
                                            // Fall back to fresh rebuild into dst when source was empty,
                                            // destination buffer is smaller, or topology/inactive set changed.
                                            let mut rebuild_entry = entry.clone();
                                            rebuild_entry.mode = 0;
                                            let (built, blas_vas) = build_as_from_entry_with_pointers(
                                                &rebuild_entry,
                                                expected_kind,
                                                dst_va,
                                                dst_size,
                                                |va, sz| st.read_va_range(va, sz),
                                                lookup_fn,
                                            )?;
                                            write_built_bytes(
                                                st,
                                                &mut comp_blob,
                                                &mut comp_has_work,
                                                &mut comp_flushed,
                                                &mut comp_wrote_image,
                                                &mut pending_compute_queries,
                                                &mut upload_cursor,
                                                &mut last_compute_state,
                                                &built.bytes,
                                            )?;
                                            if let Some(rec) = st.accel_structs.get_mut(&as_id) {
                                                rec.last_built = Some((
                                                    built.root_node_ptr,
                                                    built.header.aabb_min,
                                                    built.header.aabb_max,
                                                ));
                                                rec.last_size_bytes = Some(built.header.size_bytes);
                                                rec.last_built_is_tlas = entry.as_kind == AccelerationStructureKind::TopLevel as u32;
                                                rec.last_tlas_blas_vas = blas_vas;
                                            }
                                        }
                                    }
                                }
                                other => {
                                    return Err(format!(
                                        "unsupported AS build mode {other} (expected Build=0 or Update=1)"
                                    ));
                                }
                            }
                        }
                    }
                    FrameOp::CopyAccelerationStructure => {
                        if active_rp.is_some() {
                            return Err("CopyAccelerationStructure inside render pass".into());
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let cmd = CopyAccelerationStructureCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        if cmd.mode != 0 && cmd.mode != 1 {
                            return Err(format!("unsupported CopyAccelerationStructure mode {}", cmd.mode));
                        }
                        let src_id = ResourceId(cmd.src_as_id);
                        let dst_id = ResourceId(cmd.dst_as_id);
                        let (src_kind, src_buf_id, src_off, src_last_size, src_is_tlas, src_blas_vas) = {
                            let rec = st.accel_structs.get(&src_id).ok_or_else(|| {
                                format!("unknown source AS {} in CopyAccelerationStructure", cmd.src_as_id)
                            })?;
                            (
                                rec.kind,
                                rec.buffer_id,
                                rec.offset,
                                rec.last_size_bytes,
                                rec.last_built_is_tlas,
                                rec.last_tlas_blas_vas.clone(),
                            )
                        };
                        let (dst_kind, dst_va, dst_size, dst_buf_id, dst_off) = {
                            let rec = st.accel_structs.get(&dst_id).ok_or_else(|| {
                                format!("unknown dst AS {} in CopyAccelerationStructure", cmd.dst_as_id)
                            })?;
                            (rec.kind, rec.va, rec.size, rec.buffer_id, rec.offset)
                        };
                        if src_kind != dst_kind
                            && src_kind != AccelerationStructureKind::Generic
                            && dst_kind != AccelerationStructureKind::Generic
                        {
                            return Err("CopyAccelerationStructure source and destination AS kinds mismatch".into());
                        }
                        let bvh_len = src_last_size.ok_or_else(|| {
                            format!("source AS {} has not been built before copy", cmd.src_as_id)
                        })?;
                        if bvh_len < ACCEL_HEADER_BYTES as u64 || bvh_len > dst_size {
                            return Err("CopyAccelerationStructure source BVH size exceeds dst capacity".into());
                        }
                        let mut bvh_bytes = st.read_buffer_range(src_buf_id, src_off, bvh_len)?;
                        let hdr = retarget_bvh_header_va(&mut bvh_bytes, dst_va)?;
                        st.write_buffer_range(dst_buf_id, dst_off, &bvh_bytes)?;
                        if let Some(rec) = st.accel_structs.get_mut(&dst_id) {
                            rec.last_built = Some((hdr.root_node_ptr, hdr.aabb_min, hdr.aabb_max));
                            rec.last_size_bytes = Some(hdr.size_bytes);
                            rec.last_built_is_tlas = src_is_tlas;
                            rec.last_tlas_blas_vas = src_blas_vas;
                        }
                    }
                    FrameOp::CopyAccelerationStructureToMemory => {
                        if active_rp.is_some() {
                            return Err("CopyAccelerationStructureToMemory inside render pass".into());
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let cmd = CopyAccelerationStructureToMemoryCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        if cmd.mode != 2 {
                            return Err(format!(
                                "unsupported CopyAccelerationStructureToMemory mode {} (expected Serialize=2)",
                                cmd.mode
                            ));
                        }
                        if cmd.dst_device_address == 0 || (cmd.dst_device_address & 15) != 0 {
                            return Err("CopyAccelerationStructureToMemory dst VA must be non-null and 16B-aligned".into());
                        }
                        let src_id = ResourceId(cmd.src_as_id);
                        let (src_buf_id, src_off, src_last_size, src_blas_vas) = {
                            let rec = st.accel_structs.get(&src_id).ok_or_else(|| {
                                format!("unknown source AS {} in CopyAccelerationStructureToMemory", cmd.src_as_id)
                            })?;
                            (
                                rec.buffer_id,
                                rec.offset,
                                rec.last_size_bytes,
                                rec.last_tlas_blas_vas.clone(),
                            )
                        };
                        let bvh_len = src_last_size.ok_or_else(|| {
                            format!("source AS {} has not been built before serialize", cmd.src_as_id)
                        })?;
                        if bvh_len < ACCEL_HEADER_BYTES as u64 {
                            return Err("CopyAccelerationStructureToMemory source BVH size invalid".into());
                        }
                        let bvh_bytes = st.read_buffer_range(src_buf_id, src_off, bvh_len)?;
                        let serialized = serialize_as_bytes(&bvh_bytes, &src_blas_vas);
                        st.write_va_range(cmd.dst_device_address, &serialized)?;
                    }
                    FrameOp::WriteAccelerationStructuresProperties => {
                        if active_rp.is_some() {
                            return Err("WriteAccelerationStructuresProperties inside render pass".into());
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let cmd = WriteAccelerationStructuresPropertiesCmd::from_bytes(body)
                            .map_err(|e| e.to_string())?;
                        let qtype = QueryType::from_u32(cmd.query_type).ok_or_else(|| {
                            format!("unknown query type {} in WriteAccelerationStructuresProperties", cmd.query_type)
                        })?;
                        if !matches!(
                            qtype,
                            QueryType::AccelerationStructureCompactedSize
                                | QueryType::AccelerationStructureSerializationSize
                                | QueryType::AccelerationStructureSize
                                | QueryType::AccelerationStructureSerializationBottomLevelPointers
                        ) {
                            return Err("WriteAccelerationStructuresProperties requires AS query type".into());
                        }
                        let pool_id = ResourceId(cmd.query_pool_id);
                        {
                            let qp = st.query_pools.get(&pool_id).ok_or_else(|| {
                                format!("unknown query pool {}", cmd.query_pool_id)
                            })?;
                            if qp.query_type != qtype {
                                return Err("WriteAccelerationStructuresProperties query pool type mismatch".into());
                            }
                            let count_u32 = u32::try_from(cmd.as_ids.len())
                                .map_err(|_| "AS query count overflow")?;
                            if cmd.first_query.checked_add(count_u32).is_none_or(|e| e > qp.query_count) {
                                return Err("WriteAccelerationStructuresProperties query range out of bounds".into());
                            }
                        }
                        for (i, &raw_as_id) in cmd.as_ids.iter().enumerate() {
                            let val = {
                                let rec = st.accel_structs.get(&ResourceId(raw_as_id)).ok_or_else(|| {
                                    format!("unknown AS {raw_as_id} in WriteAccelerationStructuresProperties")
                                })?;
                                let bvh_len = rec
                                    .last_size_bytes
                                    .unwrap_or(rec.size)
                                    .max(ACCEL_HEADER_BYTES as u64);
                                match qtype {
                                    QueryType::AccelerationStructureSerializationBottomLevelPointers => {
                                        rec.last_tlas_blas_vas.len() as u64
                                    }
                                    QueryType::AccelerationStructureSerializationSize => {
                                        serialized_as_byte_size(
                                            bvh_len,
                                            rec.last_tlas_blas_vas.len(),
                                        )
                                    }
                                    _ => bvh_len,
                                }
                            };
                            st.write_u64_query_slot(pool_id, cmd.first_query + i as u32, val)?;
                        }
                    }
                    FrameOp::TraceRays
                    | FrameOp::TraceRaysIndirect
                    | FrameOp::TraceRaysIndirect2 => {
                        if active_rp.is_some() {
                            return Err("TraceRays inside active render pass".into());
                        }
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        let cmd = match op {
                            FrameOp::TraceRays => TraceRaysCmd::from_bytes(body)
                                .map_err(|e| e.to_string())?,
                            FrameOp::TraceRaysIndirect => {
                                let ind = TraceRaysIndirectCmd::from_bytes(body)
                                    .map_err(|e| e.to_string())?;
                                if ind.indirect_device_address == 0
                                    || (ind.indirect_device_address & 3) != 0
                                {
                                    return Err(
                                        "TraceRaysIndirect requires 4B-aligned non-null indirect address"
                                            .into(),
                                    );
                                }
                                flush_compute(
                                    st,
                                    &mut comp_blob,
                                    &mut comp_has_work,
                                    &mut comp_flushed,
                                    &mut comp_wrote_image,
                                    &mut pending_compute_queries,
                                )?;
                                let raw = st.read_va_range(ind.indirect_device_address, 12)?;
                                let (width, height, depth) = decode_trace_rays_indirect_dims(&raw)?;
                                TraceRaysCmd {
                                    raygen: ind.raygen,
                                    miss: ind.miss,
                                    hit: ind.hit,
                                    callable: ind.callable,
                                    width,
                                    height,
                                    depth,
                                }
                            }
                            FrameOp::TraceRaysIndirect2 => {
                                let ind = TraceRaysIndirect2Cmd::from_bytes(body)
                                    .map_err(|e| e.to_string())?;
                                if ind.indirect_device_address == 0
                                    || (ind.indirect_device_address & 3) != 0
                                {
                                    return Err(
                                        "TraceRaysIndirect2 requires 4B-aligned non-null indirect address"
                                            .into(),
                                    );
                                }
                                flush_compute(
                                    st,
                                    &mut comp_blob,
                                    &mut comp_has_work,
                                    &mut comp_flushed,
                                    &mut comp_wrote_image,
                                    &mut pending_compute_queries,
                                )?;
                                let raw = st.read_va_range(ind.indirect_device_address, 104)?;
                                decode_trace_rays_indirect2_cmd(&raw)?
                            }
                            _ => unreachable!(),
                        };
                        let pid = bound_rt.ok_or("TraceRays without bound RT pipeline")?;
                        st.mark_gpu_shader_ran();

                        if cmd.width == 0 || cmd.height == 0 || cmd.depth == 0 {
                            drain_deferred_ts_to_compute(
                                &mut comp_blob,
                                &mut comp_has_work,
                                &mut comp_flushed,
                                &mut pending_compute_queries,
                                &mut deferred_ts,
                            )?;
                            continue;
                        }
                        if cmd.raygen.device_address == 0
                            || cmd.raygen.size < 4
                            || (cmd.raygen.device_address & 3) != 0
                            || (cmd.raygen.stride != 0 && cmd.raygen.stride != cmd.raygen.size)
                        {
                            return Err(
                                "TraceRays requires aligned non-null raygen SBT region with size >= 4"
                                    .into(),
                            );
                        }
                        flush_compute(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        let b4 = st.read_va_range(cmd.raygen.device_address, 4)?;
                        let raygen_idx = u32::from_le_bytes([b4[0], b4[1], b4[2], b4[3]]);

                        let normalize_single_sbt =
                            |rgn: aqueduct_gpu::StridedDeviceAddressRegion| {
                                if rgn.device_address != 0
                                    && rgn.size >= u64::from(RT_HANDLE_SIZE)
                                    && rgn.stride > rgn.size
                                {
                                    let end_va = st
                                        .find_buffer_covering_va_with_size(
                                            rgn.device_address,
                                            rgn.size,
                                        )
                                        .ok()
                                        .map(|(_, _, base, sz)| base + sz);
                                    let (eff_stride, eff_size) =
                                        super::super::direct_wave_a::normalize_single_record_sbt_region(
                                            rgn.device_address,
                                            rgn.stride,
                                            rgn.size,
                                            u64::from(RT_HANDLE_SIZE),
                                            end_va,
                                        );
                                    aqueduct_gpu::StridedDeviceAddressRegion {
                                        stride: eff_stride,
                                        size: eff_size,
                                        ..rgn
                                    }
                                } else {
                                    rgn
                                }
                            };
                        let eff_miss = normalize_single_sbt(cmd.miss);
                        let eff_hit = normalize_single_sbt(cmd.hit);
                        let has_miss = validate_sbt_region(
                            "Miss",
                            eff_miss.device_address,
                            eff_miss.stride,
                            eff_miss.size,
                        )?;
                        let has_hit = validate_sbt_region(
                            "HitGroup",
                            eff_hit.device_address,
                            eff_hit.stride,
                            eff_hit.size,
                        )?;
                        let (eff_callable_stride, eff_callable_size) =
                            if cmd.callable.device_address != 0
                                && cmd.callable.size >= u64::from(RT_HANDLE_SIZE)
                                && cmd.callable.stride > cmd.callable.size
                            {
                                let end_va = st
                                    .find_buffer_covering_va_with_size(
                                        cmd.callable.device_address,
                                        cmd.callable.size,
                                    )
                                    .ok()
                                    .map(|(_, _, base, sz)| base + sz);
                                let sz = effective_callable_sbt_size(
                                    cmd.callable.device_address,
                                    cmd.callable.stride,
                                    cmd.callable.size,
                                    u64::from(RT_HANDLE_SIZE),
                                    end_va,
                                    1024 * 1024,
                                );
                                if sz > cmd.callable.size {
                                    (cmd.callable.stride, sz)
                                } else {
                                    super::super::direct_wave_a::normalize_single_record_sbt_region(
                                        cmd.callable.device_address,
                                        cmd.callable.stride,
                                        cmd.callable.size,
                                        u64::from(RT_HANDLE_SIZE),
                                        end_va,
                                    )
                                }
                            } else {
                                (cmd.callable.stride, cmd.callable.size)
                            };
                        let eff_callable = aqueduct_gpu::StridedDeviceAddressRegion {
                            stride: eff_callable_stride,
                            size: eff_callable_size,
                            ..cmd.callable
                        };
                        let has_callable = validate_sbt_region(
                            "Callable",
                            eff_callable.device_address,
                            eff_callable.stride,
                            eff_callable.size,
                        )?;

                        let mut non_zero_regions = Vec::new();
                        if has_miss {
                            non_zero_regions.push(eff_miss);
                        }
                        if has_hit {
                            non_zero_regions.push(eff_hit);
                        }
                        if has_callable {
                            non_zero_regions.push(eff_callable);
                        }

                        let (sbt_base_va, sbt_buf_size, sbt_cfg) =
                            if let Some(first) = non_zero_regions.first() {
                                let (_, _, base_va, buf_size) = st
                                    .find_buffer_covering_va_with_size(
                                        first.device_address,
                                        first.size,
                                    )?;
                                let miss_base = if has_miss {
                                    Some(st.find_buffer_covering_va_with_size(
                                        eff_miss.device_address,
                                        eff_miss.size,
                                    )?)
                                } else {
                                    None
                                };
                                let hit_base = if has_hit {
                                    Some(st.find_buffer_covering_va_with_size(
                                        eff_hit.device_address,
                                        eff_hit.size,
                                    )?)
                                } else {
                                    None
                                };
                                let call_base = if has_callable {
                                    Some(st.find_buffer_covering_va_with_size(
                                        eff_callable.device_address,
                                        eff_callable.size,
                                    )?)
                                } else {
                                    None
                                };
                                let all_same_bo = miss_base.is_none_or(|b| b.2 == base_va)
                                    && hit_base.is_none_or(|b| b.2 == base_va)
                                    && call_base.is_none_or(|b| b.2 == base_va);

                                let mut cfg = RtSbtConfig {
                                    sbt_buffer: Some((0xFFFF, 0)),
                                    miss_offset: 0,
                                    miss_stride: 0,
                                    hit_offset: 0,
                                    hit_stride: 0,
                                    callable_offset: 0,
                                    callable_stride: 0,
                                    handle_size: RT_HANDLE_SIZE,
                                    pipeline_ray_flags: 0,
                                    max_ray_recursion_depth: None,
                                };
                                if all_same_bo {
                                    let buf_bytes_u32 = u32::try_from(buf_size)
                                        .map_err(|_| "SBT buffer exceeds 4 GiB")?;
                                    if has_miss {
                                        cfg.miss_offset =
                                            u32::try_from(eff_miss.device_address - base_va)
                                                .map_err(|_| "SBT miss offset overflow")?;
                                        cfg.miss_stride = u32::try_from(eff_miss.stride)
                                            .map_err(|_| "SBT miss stride overflow")?;
                                    }
                                    if has_hit {
                                        cfg.hit_offset =
                                            u32::try_from(eff_hit.device_address - base_va)
                                                .map_err(|_| "SBT hit offset overflow")?;
                                        cfg.hit_stride = u32::try_from(eff_hit.stride)
                                            .map_err(|_| "SBT hit stride overflow")?;
                                    }
                                    if has_callable {
                                        cfg.callable_offset =
                                            u32::try_from(eff_callable.device_address - base_va)
                                                .map_err(|_| "SBT callable offset overflow")?;
                                        cfg.callable_stride = u32::try_from(eff_callable.stride)
                                            .map_err(|_| "SBT callable stride overflow")?;
                                    }
                                    (Some(base_va), Some(buf_bytes_u32), cfg)
                                } else {
                                    flush_compute(
                                        st,
                                        &mut comp_blob,
                                        &mut comp_has_work,
                                        &mut comp_flushed,
                                        &mut comp_wrote_image,
                                        &mut pending_compute_queries,
                                    )?;
                                    const MAX_COALESCED_SBT_BYTES: usize = 1024 * 1024;
                                    let mut packed: Vec<u8> = Vec::new();
                                    let mut append_region = |device_address: u64, size: u64| -> Result<u32, String> {
                                        let pad = packed.len().next_multiple_of(64);
                                        if pad > MAX_COALESCED_SBT_BYTES {
                                            return Err("coalesced SBT exceeds 1 MiB".into());
                                        }
                                        packed.resize(pad, 0);
                                        let off = u32::try_from(packed.len())
                                            .map_err(|_| "coalesced SBT offset overflow")?;
                                        let data = st.read_va_range(device_address, size)?;
                                        if packed.len().saturating_add(data.len()) > MAX_COALESCED_SBT_BYTES {
                                            return Err("coalesced SBT exceeds 1 MiB".into());
                                        }
                                        packed.extend_from_slice(&data);
                                        Ok(off)
                                    };
                                    if has_miss {
                                        cfg.miss_offset = append_region(eff_miss.device_address, eff_miss.size)?;
                                        cfg.miss_stride = u32::try_from(eff_miss.stride)
                                            .map_err(|_| "SBT miss stride overflow")?;
                                    }
                                    if has_hit {
                                        cfg.hit_offset = append_region(eff_hit.device_address, eff_hit.size)?;
                                        cfg.hit_stride = u32::try_from(eff_hit.stride)
                                            .map_err(|_| "SBT hit stride overflow")?;
                                    }
                                    if has_callable {
                                        cfg.callable_offset = append_region(eff_callable.device_address, eff_callable.size)?;
                                        cfg.callable_stride = u32::try_from(eff_callable.stride)
                                            .map_err(|_| "SBT callable stride overflow")?;
                                    }
                                    let packed_u32 = u32::try_from(packed.len())
                                        .map_err(|_| "coalesced SBT length overflow")?;
                                    let coalesced_va = st.write_coalesced_sbt(&packed)?;
                                    (Some(coalesced_va), Some(packed_u32), cfg)
                                }
                            } else {
                                (None, None, RtSbtConfig::default())
                            };

                        if cmd.width == 0 || cmd.height == 0 || cmd.depth == 0 {
                            unreachable!("zero-dimension trace rays short-circuited earlier");
                        }
                        if u64::from(cmd.width)
                            .checked_mul(u64::from(cmd.height))
                            .and_then(|n| n.checked_mul(u64::from(cmd.depth)))
                            .is_none_or(|n| n > super::super::direct_wave_a::MAX_DISPATCH_TOTAL_GROUPS)
                        {
                            return Err("TraceRays dispatch dimensions exceed maximum".into());
                        }

                        let want_w26 = rt_wave26_pipe_opt_enabled();
                        let target_ls = choose_rt_trace_rays_local_size(
                            cmd.width,
                            cmd.height,
                            want_w26,
                        );
                        let key: RtVariantKey = (
                            raygen_idx,
                            sbt_buf_size,
                            sbt_cfg.miss_offset,
                            sbt_cfg.miss_stride,
                            sbt_cfg.hit_offset,
                            sbt_cfg.hit_stride,
                            sbt_cfg.callable_offset,
                            sbt_cfg.callable_stride,
                            target_ls,
                        );

                        let (need_compile, variant_count) = {
                            let rt_pipe = st
                                .rt_pipelines
                                .get(&pid)
                                .ok_or("bound RT pipeline missing")?;
                            (!rt_pipe.variants.contains_key(&key), rt_pipe.variants.len())
                        };
                        if need_compile {
                            if variant_count >= MAX_RT_VARIANTS {
                                return Err(format!(
                                    "RT pipeline variant cache exceeds cap {MAX_RT_VARIANTS}"
                                ));
                            }
                            let bin = st
                                .rt_pipelines
                                .get(&pid)
                                .ok_or("bound RT pipeline missing")?
                                .prepared
                                .compile_variant_with_local_size(
                                    raygen_idx as usize,
                                    sbt_cfg,
                                    sbt_buf_size,
                                    target_ls,
                                )?;
                            let (code_bo, code_va) = st.alloc_exec_code(&bin.code)?;
                            let variant = CompiledRtVariant {
                                _code_bo: code_bo,
                                code_va,
                                abi: bin.abi,
                                vgprs: bin.vgprs.max(1),
                                local_size: bin.local_size,
                                lds_bytes: bin.lds_bytes,
                                scratch_dwords: bin.scratch_dwords,
                                uses_barrier: bin.uses_barrier,
                            };
                            st.rt_pipelines
                                .get_mut(&pid)
                                .ok_or("bound RT pipeline disappeared")?
                                .variants
                                .insert(key, variant);
                        }

                        let (code_va, abi, vgprs, local_size, lds_bytes, scratch_dwords, uses_barrier) = {
                            let v = st
                                .rt_pipelines
                                .get(&pid)
                                .and_then(|p| p.variants.get(&key))
                                .ok_or("compiled RT variant missing")?;
                            (
                                v.code_va,
                                v.abi.clone(),
                                v.vgprs,
                                v.local_size,
                                v.lds_bytes,
                                v.scratch_dwords,
                                v.uses_barrier,
                            )
                        };

                        let mut rt_bound = bound_desc.clone();
                        if let Some(base_va) = sbt_base_va {
                            rt_bound.buffers.insert((0xFFFF, 0), base_va);
                        }

                        let gx = cmd.width.div_ceil(local_size[0].max(1));
                        let gy = cmd.height.div_ceil(local_size[1].max(1));
                        let gz = cmd.depth.div_ceil(local_size[2].max(1));
                        if gx == 0 || gy == 0 || gz == 0 {
                            continue;
                        }
                        validate_dispatch_groups([gx, gy, gz], "TraceRays")?;

                        let push_va = if abi.push && abi.inline_push_dwords == 0 {
                            if push_dirty || last_push_va.is_none() {
                                let dense_push = wave29_opt_enabled();
                                let (off, n) = match alloc_push_ring_offset(
                                    &mut push_cursor,
                                    &mut push_slot,
                                    push_high_water,
                                    dense_push,
                                    MAX_PUSH_BYTES,
                                    PUSH_RING_BYTES as usize,
                                ) {
                                    Some(pair) => pair,
                                    None => {
                                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                        push_slot = 0;
                                        push_cursor = 0;
                                        alloc_push_ring_offset(
                                            &mut push_cursor,
                                            &mut push_slot,
                                            push_high_water,
                                            dense_push,
                                            MAX_PUSH_BYTES,
                                            PUSH_RING_BYTES as usize,
                                        )
                                        .ok_or("push ring capacity too small for compute dispatch")?
                                    }
                                };
                                let va = st.write_push_bytes(off, &push_data, n)?;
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
                            if desc_slab_cursor + DESC_SLAB_RESERVE > DESC_SLAB_RING_BYTES as usize {
                                flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                desc_slab_cursor = 0;
                            }
                            let table = st.pack_descriptor_table(
                                &abi,
                                &rt_bound,
                                &mut desc_slab_cursor,
                            )?;
                            if desc_slot >= DESC_RING_SLOTS {
                                flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                                desc_slot = 0;
                            }
                            let va = st.write_desc_slot(desc_slot, &table)?;
                            desc_slot += 1;
                            Some(va)
                        } else {
                            None
                        };
                        let groups = [gx, gy, gz];
                        let user_sgprs = build_compute_user_sgprs(
                            &abi,
                            &rt_bound.buffers,
                            desc_table_va,
                            push_va,
                            groups,
                        )?;
                        let scratch = st.ensure_scratch(scratch_dwords)?;
                        drain_deferred_ts_to_compute(
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut pending_compute_queries,
                            &mut deferred_ts,
                        )?;
                        let use_wgp = want_w26
                            && wgp_mode_enabled()
                            && !uses_barrier
                            && (lds_bytes == 0 || (rt_wave24_opt_enabled() && lds_bytes <= 65_536));
                        emit_dispatch_at(
                            &mut comp_blob,
                            &Dispatch {
                                shader_va: code_va,
                                vgprs,
                                user_sgprs,
                                threads: local_size,
                                groups,
                                wave32: true,
                                wgp_mode: use_wgp,
                                lds_bytes,
                                scratch,
                            },
                            [0; 3],
                        )?;
                        last_compute_state = None;
                        // The ring may have wrapped above (see ResolveImage).
                        last_compute_desc_table = None;
                        comp_has_work = true;
                        comp_flushed = false;
                        comp_wrote_image = true;
                    }
                    FrameOp::ResetQueryPool => {
                        if active_rp.is_some() {
                            return Err("ResetQueryPool inside active render pass".into());
                        }
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let cmd = ResetQueryPoolCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        pending_compute_queries.remove_range(
                            ResourceId(cmd.pool_id),
                            cmd.first_query,
                            cmd.query_count,
                        );
                        Self::reset_query_pool_state(
                            st,
                            ResourceId(cmd.pool_id),
                            cmd.first_query,
                            cmd.query_count,
                        )?;
                    }
                    FrameOp::WriteTimestamp => {
                        let cmd = WriteTimestampCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let pool_id = ResourceId(cmd.pool_id);
                        let slot_va = {
                            let qp = st
                                .query_pools
                                .get(&pool_id)
                                .ok_or_else(|| format!("unknown query pool {}", cmd.pool_id))?;
                            if qp.query_type != QueryType::Timestamp {
                                return Err("WriteTimestamp requires Timestamp query pool".into());
                            }
                            if cmd.query >= qp.query_count {
                                return Err("WriteTimestamp query index out of bounds".into());
                            }
                            qp.gpu_va + u64::from(cmd.query) * 8
                        };
                        if let Some(rp) = active_rp.as_mut() {
                            if !rp.pass_began && rp.rp_builder.is_none() {
                                rp.leading_timestamps.push((slot_va, pool_id, cmd.query));
                            } else {
                                let builder = Self::ensure_rp_builder_ready(
                                    st,
                                    rp,
                                    &mut comp_blob,
                                    &mut comp_has_work,
                                    &mut comp_flushed,
                                    &mut comp_wrote_image,
                                    &mut pending_compute_queries,
                                )?;
                                builder
                                    .write_timestamp(slot_va)
                                    .map_err(|e| format!("rp.write_timestamp failed: {e}"))?;
                                rp.pending_queries.push(pool_id, cmd.query);
                            }
                        } else if !comp_has_work {
                            if let Some((ref mut builder, ref mut pq)) = trailing_gfx {
                                builder
                                    .write_timestamp(slot_va)
                                    .map_err(|e| format!("trailing_gfx.write_timestamp failed: {e}"))?;
                                pq.push(pool_id, cmd.query);
                            } else {
                                deferred_ts.push((slot_va, pool_id, cmd.query));
                            }
                        } else {
                            if !comp_flushed {
                                comp_blob.cs_partial_flush();
                                comp_flushed = true;
                            }
                            comp_blob
                                .write_timestamp(slot_va, false)
                                .map_err(|e| format!("compute write_timestamp failed: {e}"))?;
                            comp_has_work = true;
                            pending_compute_queries.push(pool_id, cmd.query);
                        }
                    }
                    FrameOp::BeginQuery => {
                        let cmd = BeginQueryCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let slot_va = {
                            let qp = st
                                .query_pools
                                .get(&ResourceId(cmd.pool_id))
                                .ok_or_else(|| format!("unknown query pool {}", cmd.pool_id))?;
                            if qp.query_type != QueryType::Occlusion {
                                return Err("BeginQuery requires Occlusion query pool".into());
                            }
                            if cmd.query >= qp.query_count {
                                return Err("BeginQuery query index out of bounds".into());
                            }
                            qp.gpu_va + u64::from(cmd.query) * u64::from(OCCLUSION_SLOT_BYTES)
                        };
                        let rp = active_rp
                            .as_mut()
                            .ok_or("BeginQuery outside active render pass")?;
                        let builder = Self::ensure_rp_builder_ready(
                            st,
                            rp,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        builder
                            .begin_occlusion_query(slot_va, (cmd.flags & 1) != 0)
                            .map_err(|e| format!("rp.begin_occlusion_query failed: {e}"))?;
                    }
                    FrameOp::EndQuery => {
                        let cmd = EndQueryCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let pool_id = ResourceId(cmd.pool_id);
                        let slot_va = {
                            let qp = st
                                .query_pools
                                .get(&pool_id)
                                .ok_or_else(|| format!("unknown query pool {}", cmd.pool_id))?;
                            if qp.query_type != QueryType::Occlusion {
                                return Err("EndQuery requires Occlusion query pool".into());
                            }
                            if cmd.query >= qp.query_count {
                                return Err("EndQuery query index out of bounds".into());
                            }
                            qp.gpu_va + u64::from(cmd.query) * u64::from(OCCLUSION_SLOT_BYTES)
                        };
                        let rp = active_rp
                            .as_mut()
                            .ok_or("EndQuery outside active render pass")?;
                        let builder = Self::ensure_rp_builder_ready(
                            st,
                            rp,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                        )?;
                        builder
                            .end_occlusion_query(slot_va)
                            .map_err(|e| format!("rp.end_occlusion_query failed: {e}"))?;
                        rp.pending_queries.push(pool_id, cmd.query);
                    }
                    FrameOp::CopyQueryPoolResults => {
                        if active_rp.is_some() {
                            return Err("CopyQueryPoolResults inside active render pass".into());
                        }
                        flush_dirty_gpu_shadows(
                            st,
                            &mut comp_blob,
                            &mut comp_has_work,
                            &mut comp_flushed,
                            &mut comp_wrote_image,
                            &mut pending_compute_queries,
                            &mut upload_cursor,
                            &mut last_compute_state,
                        )?;
                        flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
                        let cmd =
                            CopyQueryPoolResultsCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        let (_ready, values, availability) = Self::read_query_pool_results_state(
                            st,
                            ResourceId(cmd.pool_id),
                            cmd.first_query,
                            cmd.query_count,
                        )?;
                        let dst_id = ResourceId(cmd.dst_buffer_id);
                        let elem_bytes = if (cmd.flags & 1) != 0 { 8usize } else { 4usize };
                        let with_avail = (cmd.flags & 4) != 0;
                        let entry_bytes = elem_bytes * (1 + usize::from(with_avail));
                        if cmd.query_count > 1 && cmd.stride < entry_bytes as u64 {
                            return Err(
                                "CopyQueryPoolResults stride smaller than encoded entry size"
                                    .into(),
                            );
                        }
                        if cmd.query_count > 0 {
                            let dst_size = st
                                .buffers
                                .get(&dst_id)
                                .ok_or_else(|| format!("unknown dst buffer {}", cmd.dst_buffer_id))?
                                .logical_size;
                            let last_off = cmd
                                .dst_offset
                                .checked_add(
                                    u64::from(cmd.query_count - 1)
                                        .checked_mul(cmd.stride)
                                        .ok_or("CopyQueryPoolResults offset overflow")?,
                                )
                                .and_then(|o| o.checked_add(entry_bytes as u64))
                                .ok_or("CopyQueryPoolResults end overflow")?;
                            if last_off > dst_size {
                                return Err("CopyQueryPoolResults exceeds dst buffer bounds".into());
                            }
                            for idx in 0..cmd.query_count as usize {
                                let off = cmd.dst_offset + (idx as u64) * cmd.stride;
                                let packed = pack_query_result_entry(
                                    values[idx],
                                    availability[idx],
                                    cmd.flags,
                                );
                                st.write_buffer_range(dst_id, off, &packed)?;
                            }
                        }
                    }
                    #[allow(unreachable_patterns)]
                    other => {
                        return Err(format!("unsupported frame op {other:?} on RDNA4 direct backend"));
                    }
                }
            }

            if active_rp.is_some() {
                return Err("frame ended without closing active render pass".into());
            }
            flush_trailing_gfx(st, &mut trailing_gfx)?;
            drain_deferred_ts_to_compute(
                &mut comp_blob,
                &mut comp_has_work,
                &mut comp_flushed,
                &mut pending_compute_queries,
                &mut deferred_ts,
            )?;
            flush_compute(st, &mut comp_blob, &mut comp_has_work, &mut comp_flushed, &mut comp_wrote_image, &mut pending_compute_queries)?;
            Ok(())
        }
    }

    fn encode_spec_overrides_key(spec_overrides: &[(u32, u32)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(spec_overrides.len() * 8);
        for &(k, v) in spec_overrides {
            out.extend_from_slice(&k.to_le_bytes());
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn compile_or_lookup_vs(
        vs_spirv: &[u8],
        vs_spec_overrides: &[(u32, u32)],
        cached_vs_func: Option<&atrium_gir::Function>,
        attrs: &[vertex_fetch::VertexAttribute],
        ps_primitive_id: bool,
        want_w31_spill: bool,
        want_inline_push: bool,
        robust_buffer_access: bool,
    ) -> Result<(Binary, usize), String> {
        let mut attr_key = Vec::with_capacity(attrs.len() * 21);
        for a in attrs {
            attr_key.extend_from_slice(&a.location.to_le_bytes());
            attr_key.extend_from_slice(&a.binding.to_le_bytes());
            attr_key.extend_from_slice(&a.format.to_le_bytes());
            attr_key.extend_from_slice(&a.offset.to_le_bytes());
            attr_key.extend_from_slice(&a.stride.to_le_bytes());
            attr_key.push(u8::from(a.per_instance));
            attr_key.extend_from_slice(&a.divisor.to_le_bytes());
        }
        let spec_key = encode_spec_overrides_key(vs_spec_overrides);
        let vs_key = isa_cache::compute_cache_key(
            b"graphics-vs-v10",
            &[
                vs_spirv,
                &spec_key,
                &attr_key,
                &[
                    u8::from(ps_primitive_id),
                    u8::from(want_w31_spill),
                    u8::from(want_inline_push),
                    u8::from(robust_buffer_access),
                ],
            ],
        );
        if let Some(hit) = isa_cache::lookup(&vs_key) {
            return Ok((hit.binary, hit.extra_u32 as usize));
        }
        let owned_func;
        let vs_func = match cached_vs_func {
            Some(f) => f,
            None => {
                owned_func = compile_spirv_to_gir_with_spec(vs_spirv, vs_spec_overrides)?;
                if owned_func.stage != atrium_gir::Stage::Vertex {
                    return Err(format!(
                        "graphics pipeline VS shader has stage {:?}, expected Vertex",
                        owned_func.stage
                    ));
                }
                &owned_func
            }
        };
        let vs_input_len = vs_func.inputs.len();
        let vs_bin = vertex_fetch::compile_with_prim_export(
            vs_func,
            attrs,
            ps_primitive_id,
            &targeted(&CompilerOptions {
                rt_wave31_bvh_spill: want_w31_spill,
                inline_push_constants: want_inline_push,
                robust_buffer_access,
                ..CompilerOptions::default()
            }),
        )
        .map_err(|e| format!("RDNA4 vertex compiler error: {e:?}"))?;
        isa_cache::store(vs_key, &vs_bin, vs_input_len as u32, 0, false);
        Ok((vs_bin, vs_input_len))
    }

    impl Rdna4DirectBackend {
        /// Everything the direct backend can offer; `target::offered_caps`
        /// trims it to what this worker's GPU generation honours.
        const ALL_CAPS: u64 = HandshakeResponse::CAPS_COMPUTE
                | HandshakeResponse::CAPS_SPIRV_UPLOAD
                | HandshakeResponse::CAPS_CHECKED_COMPUTE
                | HandshakeResponse::CAPS_CHECKED_GRAPHICS
                | HandshakeResponse::CAPS_VERTEX_COLOR
                | HandshakeResponse::CAPS_SHARE_SURFACE
                | HandshakeResponse::CAPS_FULL_GRAPHICS
                | HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS
                | HandshakeResponse::CAPS_RAY_QUERY
                | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE
                | HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
                | HandshakeResponse::CAPS_GPU_QUERIES
                | HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT
                | HandshakeResponse::CAPS_MSAA_4X
                | HandshakeResponse::CAPS_TIMELINE_SEMAPHORE
                | HandshakeResponse::CAPS_SHADER_I64_F16
                | HandshakeResponse::CAPS_SHADER_I8_I16_DOT
                | HandshakeResponse::CAPS_EXTENDED_CMDS
                | HandshakeResponse::CAPS_BC_FORMATS
                | HandshakeResponse::CAPS_MULTIVIEW_SUBPASS;
    }

    impl Backend for Rdna4DirectBackend {
        fn identity(&self) -> BackendId {
            target::backend_id()
        }

        fn caps(&self) -> u64 {
            target::offered_caps(Self::ALL_CAPS, target::get())
        }

        fn max_frame_bytes(&self) -> u32 {
            DIRECT_MAX_FRAME_BYTES
        }

        fn max_fences_inflight(&self) -> u32 {
            1
        }

        fn profile(&self) -> aqueduct_gpu::BackendProfile {
            aqueduct_gpu::BackendProfile::for_backend(target::backend_id(), true)
        }

        fn allocate_memory(&self, _size: u64, _mem_type_index: u8) -> [u8; 32] {
            [0; 32]
        }

        fn buffer_create_checked(&self, id: ResourceId, size: u64) -> Result<(), String> {
            self.buffer_create_checked_with_usage(
                id,
                size,
                aqueduct_gpu::payloads::MemoryUsage::BufferBacking as u8,
            )
        }

        fn buffer_create_checked_in_region(
            &self,
            id: ResourceId,
            size: u64,
            backing_region: ResourceId,
            region_offset: u64,
            _region_size: u64,
            memory_usage: u8,
        ) -> Result<(), String> {
            let end = region_offset
                .checked_add(size)
                .ok_or("buffer region range overflow")?;
            {
                let mut st = self.state()?;
                if let Some(&(key, region_size)) = st.direct_regions.get(&backing_region) {
                    if size == 0
                        || end > region_size
                        || st.buffers.len() >= MAX_BUFFERS
                        || st.buffers.contains_key(&id)
                    {
                        return Err("invalid native buffer id, size, or quota".into());
                    }
                    let shared = st
                        .shared_buffer_backings
                        .get_mut(&key)
                        .ok_or("direct-map memory backing missing")?;
                    let base_va = shared
                        .base_va
                        .checked_add(region_offset)
                        .ok_or("direct-map buffer VA overflow")?;
                    shared.refcount += 1;
                    st.buffers.insert(
                        id,
                        DirectBuffer {
                            backing: BufferBacking::Shared { key, rel_offset: region_offset },
                            base_va,
                            logical_size: size,
                            is_vram: false,
                            // The app writes this memory directly: never shadowed.
                            gpu_touched: true,
                            shadow: None,
                            shadow_dirty_for_gpu: false,
                        },
                    );
                    st.region_buffers
                        .entry(backing_region)
                        .or_default()
                        .push((id, region_offset, size));
                    return Ok(());
                }
            }
            let existing = {
                let st = self.state()?;
                if size == 0
                    || size > MAX_BUFFER_BYTES
                    || st.buffers.len() >= MAX_BUFFERS
                    || st.buffers.contains_key(&id)
                {
                    return Err("invalid native buffer id, size, or quota".into());
                }
                st.region_buffers.get(&backing_region).and_then(|list| {
                    list.iter().find_map(|&(other_id, other_off, other_sz)| {
                        let other_end = other_off.saturating_add(other_sz);
                        if other_off < end && region_offset < other_end {
                            Some((other_id, other_off, other_sz))
                        } else {
                            None
                        }
                    })
                })
            };
            if let Some((other_id, other_off, other_sz)) = existing {
                if other_off > region_offset || end > other_off.saturating_add(other_sz) {
                    return Err("partially overlapping buffer aliasing exceeds existing buffer extent".into());
                }
                let diff = region_offset - other_off;
                let mut st = self.state()?;
                let need_flush = st
                    .buffers
                    .get(&other_id)
                    .is_some_and(|b| b.shadow_dirty_for_gpu);
                if need_flush {
                    st.flush_dirty_shadow_sync(other_id)?;
                }
                let DirectState {
                    buffers,
                    shared_buffer_backings,
                    next_shared_backing_key,
                    region_buffers,
                    ..
                } = &mut *st;
                let (key, new_rel, shared_base_va, is_vram) = {
                    let other_buf = buffers
                        .get_mut(&other_id)
                        .ok_or("aliasing source buffer missing")?;
                    let is_vram = other_buf.is_vram;
                    match &other_buf.backing {
                        BufferBacking::Shared { key, rel_offset } => {
                            let k = *key;
                            let r = *rel_offset;
                            let shared = shared_buffer_backings
                                .get_mut(&k)
                                .ok_or("shared buffer backing missing")?;
                            shared.refcount += 1;
                            (k, r + diff, shared.base_va, is_vram)
                        }
                        _ => {
                            let k = *next_shared_backing_key;
                            *next_shared_backing_key += 1;
                            let orig_va = other_buf.base_va;
                            other_buf.shadow = None;
                            other_buf.shadow_dirty_for_gpu = false;
                            other_buf.gpu_touched = true;
                            let orig_backing = std::mem::replace(
                                &mut other_buf.backing,
                                BufferBacking::Shared { key: k, rel_offset: 0 },
                            );
                            shared_buffer_backings.insert(
                                k,
                                SharedBufferBacking {
                                    backing: orig_backing,
                                    base_va: orig_va,
                                    refcount: 2,
                                },
                            );
                            (k, diff, orig_va, is_vram)
                        }
                    }
                };
                let new_va = shared_base_va
                    .checked_add(new_rel)
                    .ok_or("shared buffer VA overflow")?;
                buffers.insert(
                    id,
                    DirectBuffer {
                        backing: BufferBacking::Shared {
                            key,
                            rel_offset: new_rel,
                        },
                        base_va: new_va,
                        logical_size: size,
                        is_vram,
                        gpu_touched: true,
                        shadow: None,
                        shadow_dirty_for_gpu: false,
                    },
                );
                region_buffers
                    .entry(backing_region)
                    .or_default()
                    .push((id, region_offset, size));
                return Ok(());
            }
            self.buffer_create_checked_with_usage(id, size, memory_usage)?;
            if let Ok(mut st) = self.state() {
                st.region_buffers
                    .entry(backing_region)
                    .or_default()
                    .push((id, region_offset, size));
            }
            Ok(())
        }

        fn buffer_create_checked_with_usage(
            &self,
            id: ResourceId,
            size: u64,
            memory_usage: u8,
        ) -> Result<(), String> {
            let mut st = self.state()?;
            if size == 0
                || size > MAX_BUFFER_BYTES
                || st.buffers.len() >= MAX_BUFFERS
                || st.buffers.contains_key(&id)
            {
                return Err("invalid native buffer id, size, or quota".into());
            }
            let is_staging = memory_usage == aqueduct_gpu::payloads::MemoryUsage::Staging as u8;
            let use_slabs = vram_dma_xfer_enabled() && fast_as_build_enabled();
            let slab_tier = choose_buffer_slab_tier(
                is_staging,
                size,
                use_slabs,
                wave28_large_slab_opt_enabled(),
            );
            if is_staging {
                match slab_tier {
                    BufferSlabTier::Small => {
                        st.ensure_staging_slab()?;
                        let slab_alloc = size.next_multiple_of(256);
                        let sub = st.staging_slab.as_mut().and_then(|s| {
                            s.free.alloc(slab_alloc, 256).map(|off| (off, s.base_va + off))
                        });
                        if let Some((offset, base_va)) = sub {
                            st.buffers.insert(
                                id,
                                DirectBuffer {
                                    backing: BufferBacking::StagingSlab {
                                        offset,
                                        size: slab_alloc,
                                    },
                                    base_va,
                                    logical_size: size,
                                    is_vram: false,
                                    gpu_touched: false,
                                    shadow: None,
                                    shadow_dirty_for_gpu: false,
                                },
                            );
                            return Ok(());
                        }
                    }
                    BufferSlabTier::Large => {
                        if st.ensure_large_staging_slab().is_ok() {
                            let slab_alloc = size.next_multiple_of(4096);
                            let sub = st.large_staging_slab.as_mut().and_then(|s| {
                                s.free.alloc(slab_alloc, 4096).map(|off| (off, s.base_va + off))
                            });
                            if let Some((offset, base_va)) = sub {
                                st.buffers.insert(
                                    id,
                                    DirectBuffer {
                                        backing: BufferBacking::LargeStagingSlab {
                                            offset,
                                            size: slab_alloc,
                                        },
                                        base_va,
                                        logical_size: size,
                                        is_vram: false,
                                        gpu_touched: false,
                                        shadow: None,
                                        shadow_dirty_for_gpu: false,
                                    },
                                );
                                return Ok(());
                            }
                        }
                    }
                    BufferSlabTier::Dedicated => {}
                }
                let alloc_size =
                    align_up(size.max(PAGE_SIZE), PAGE_SIZE).ok_or("buffer size overflow")?;
                let bo = st
                    .vm
                    .alloc(alloc_size, 0)
                    .map_err(|e| format!("staging buffer vm.alloc failed: {e}"))?;
                let base_va = bo.gpu_va();
                let mapped = bo.mmap(true).ok();
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                st.buffers.insert(
                    id,
                    DirectBuffer {
                        backing: BufferBacking::Dedicated { mapped, bo: bo_static },
                        base_va,
                        logical_size: size,
                        is_vram: false,
                        gpu_touched: false,
                        shadow: None,
                        shadow_dirty_for_gpu: false,
                    },
                );
                return Ok(());
            }

            match slab_tier {
                BufferSlabTier::Small => {
                    st.ensure_vram_slab()?;
                    let slab_alloc = size.next_multiple_of(256);
                    let sub = st.vram_slab.as_mut().and_then(|s| {
                        s.free.alloc(slab_alloc, 256).map(|off| (off, s.base_va + off))
                    });
                    if let Some((offset, base_va)) = sub {
                        st.buffers.insert(
                            id,
                            DirectBuffer {
                                backing: BufferBacking::VramSlab {
                                    offset,
                                    size: slab_alloc,
                                },
                                base_va,
                                logical_size: size,
                                is_vram: true,
                                gpu_touched: false,
                                shadow: None,
                                shadow_dirty_for_gpu: false,
                            },
                        );
                        return Ok(());
                    }
                }
                BufferSlabTier::Large => {
                    if st.ensure_large_vram_slab().is_ok() {
                        let slab_alloc = size.next_multiple_of(4096);
                        let sub = st.large_vram_slab.as_mut().and_then(|s| {
                            s.free.alloc(slab_alloc, 4096).map(|off| (off, s.base_va + off))
                        });
                        if let Some((offset, base_va)) = sub {
                            st.buffers.insert(
                                id,
                                DirectBuffer {
                                    backing: BufferBacking::LargeVramSlab {
                                        offset,
                                        size: slab_alloc,
                                    },
                                    base_va,
                                    logical_size: size,
                                    is_vram: true,
                                    gpu_touched: false,
                                    shadow: None,
                                    shadow_dirty_for_gpu: false,
                                },
                            );
                            return Ok(());
                        }
                    }
                }
                BufferSlabTier::Dedicated => {}
            }

            let alloc_size =
                align_up(size.max(PAGE_SIZE), PAGE_SIZE).ok_or("buffer size overflow")?;
            let (bo, mapped) = if vram_dma_xfer_enabled() {
                // Pure device-local VRAM BO (`BO_VRAM` without `BO_CPU_ACCESS`),
                // skipping BAR0 fictitious registration and cdev pager mmap.
                let bo = st
                    .vm
                    .alloc(alloc_size, BO_VRAM)
                    .map_err(|e| format!("vram buffer vm.alloc failed: {e}"))?;
                (bo, None)
            } else {
                // Legacy path: CPU-visible BAR0 VRAM BO with mmap.
                let bo = st
                    .vm
                    .alloc(alloc_size, BO_VRAM | BO_CPU_ACCESS)
                    .or_else(|_| st.vm.alloc(alloc_size, BO_VRAM))
                    .map_err(|e| format!("vram buffer vm.alloc failed: {e}"))?;
                let mapped = bo.mmap(true).ok();
                (bo, mapped)
            };
            let base_va = bo.gpu_va();
            // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            st.buffers.insert(
                id,
                DirectBuffer {
                    backing: BufferBacking::Dedicated { mapped, bo: bo_static },
                    base_va,
                    logical_size: size,
                    is_vram: true,
                    gpu_touched: false,
                    shadow: None,
                    shadow_dirty_for_gpu: false,
                },
            );
            Ok(())
        }

        fn memory_region_created(&self, region: ResourceId, size: u64, usage: u8) -> Result<(), String> {
            if !direct_map_enabled()
                || usage != aqueduct_gpu::payloads::MemoryUsage::Staging as u8
            {
                return Ok(());
            }
            if size == 0 || size > MAX_BUFFER_BYTES {
                return Err("direct-map memory size out of range".into());
            }
            let mut st = self.state()?;
            // Coherence without a flush rests on the kernel's GL2 upkeep.
            if !st.vm.gpu().caps().is_ok_and(|c| c.features & atrium_gpu::amd::FEAT_CACHE_ISOLATED != 0) {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("direct-map: the driver does not report FEAT_CACHE_ISOLATED; host-visible memory uses the copy path"));
                return Ok(());
            }
            if st.direct_regions.contains_key(&region) || st.direct_regions.len() >= MAX_BUFFERS {
                return Err("direct-map memory id or quota".into());
            }
            let alloc_size = align_up(size.max(PAGE_SIZE), PAGE_SIZE).ok_or("memory size overflow")?;
            // Its own exportable BO, never a slab: executor data (query
            // results, rings, descriptors) never shares a page with it.
            let bo = match st.vm.alloc(alloc_size, atrium_gpu::amd::BO_EXPORTABLE) {
                Ok(bo) => bo,
                Err(e) => {
                    // An older module, or no export: today's copy path.
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| eprintln!("direct-map: an exportable BO was refused ({e}); host-visible memory uses the copy path"));
                    return Ok(());
                }
            };
            let base_va = bo.gpu_va();
            let mapped = bo.mmap(true).ok();
            // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            let key = st.next_shared_backing_key;
            st.next_shared_backing_key += 1;
            st.shared_buffer_backings.insert(
                key,
                SharedBufferBacking {
                    backing: BufferBacking::Dedicated { mapped, bo: bo_static },
                    base_va,
                    refcount: 1,
                },
            );
            st.direct_regions.insert(region, (key, size));
            Ok(())
        }

        fn memory_region_map_fd(&self, region: ResourceId) -> Result<Option<(std::os::fd::OwnedFd, u64)>, String> {
            let st = self.state()?;
            let Some(&(key, _)) = st.direct_regions.get(&region) else { return Ok(None) };
            let shared = st.shared_buffer_backings.get(&key).ok_or("direct-map memory backing missing")?;
            let BufferBacking::Dedicated { bo, .. } = &shared.backing else {
                return Err("direct-map memory is not a BO of its own".into());
            };
            let fd = bo.export_map().map_err(|e| format!("BO_EXPORT_MAP failed: {e}"))?;
            Ok(Some((fd, bo.size())))
        }

        fn memory_region_destroyed(&self, region: ResourceId) {
            if let Ok(mut st) = self.state() {
                let Some((key, _)) = st.direct_regions.remove(&region) else { return };
                let release = st.shared_buffer_backings.get_mut(&key).is_some_and(|shared| {
                    shared.refcount = shared.refcount.saturating_sub(1);
                    shared.refcount == 0
                });
                if release {
                    st.shared_buffer_backings.remove(&key);
                }
            }
        }

        fn buffer_destroyed(&self, id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.accel_structs.retain(|_, a| a.buffer_id != id);
                st.dirty_gpu_shadow_bufs.retain(|&b| b != id);
                st.region_buffers.retain(|_, list| {
                    list.retain(|(bid, _, _)| *bid != id);
                    !list.is_empty()
                });
                if let Some(buf) = st.buffers.remove(&id) {
                    let direct_backing = match buf.backing {
                        BufferBacking::Shared { key, .. } => {
                            let release = if let Some(shared) = st.shared_buffer_backings.get_mut(&key) {
                                shared.refcount = shared.refcount.saturating_sub(1);
                                shared.refcount == 0
                            } else {
                                false
                            };
                            if release {
                                st.shared_buffer_backings.remove(&key).map(|s| s.backing)
                            } else {
                                None
                            }
                        }
                        other => Some(other),
                    };
                    if let Some(backing) = direct_backing {
                        match backing {
                            BufferBacking::Dedicated { .. } | BufferBacking::Shared { .. } => {}
                            BufferBacking::VramSlab { offset, size } => {
                                if let Some(slab) = st.vram_slab.as_mut() {
                                    slab.free.free(offset, size);
                                }
                            }
                            BufferBacking::LargeVramSlab { offset, size } => {
                                if let Some(slab) = st.large_vram_slab.as_mut() {
                                    slab.free.free(offset, size);
                                }
                            }
                            BufferBacking::StagingSlab { offset, size } => {
                                if let Some(slab) = st.staging_slab.as_mut() {
                                    slab.free.free(offset, size);
                                }
                            }
                            BufferBacking::LargeStagingSlab { offset, size } => {
                                if let Some(slab) = st.large_staging_slab.as_mut() {
                                    slab.free.free(offset, size);
                                }
                            }
                        }
                    }
                }
            }
        }

        fn buffer_write_bytes(&self, id: ResourceId, offset: u64, data: &[u8]) -> Result<(), String> {
            let mut st = self.state()?;
            st.write_buffer_range(id, offset, data)
        }

        fn buffer_read_bytes(
            &self,
            id: ResourceId,
            offset: u64,
            size: u64,
        ) -> Result<Vec<u8>, String> {
            if size > u64::from(aqueduct::MAX_PAYLOAD - 6) {
                return Err("native read exceeds wire response limit".into());
            }
            let mut st = self.state()?;
            st.read_buffer_range(id, offset, size)
        }

        fn buffer_device_address(&self, buffer_id: ResourceId) -> Result<u64, String> {
            let st = self.state()?;
            let buf = st
                .buffers
                .get(&buffer_id)
                .ok_or_else(|| format!("unknown buffer {}", buffer_id.raw()))?;
            Ok(buf.base_va)
        }

        fn image_create_full(
            &self,
            id: ResourceId,
            req: &ImageCreatePayload,
        ) -> Result<(), String> {
            let mut st = self.state()?;
            if !(1..=MAX_ARRAY_LAYERS).contains(&req.depth)
                || !(1..=14).contains(&req.mip_levels)
                || !(1..=256).contains(&req.array_layers)
                || !(1..=4096).contains(&req.width)
                || !(1..=4096).contains(&req.height)
                || (req.is_3d() && (req.array_layers != 1 || req.mip_levels != 1 || req.samples > 1))
                || st.targets.len() >= MAX_TARGETS
                || st.targets.contains_key(&id)
                || st.image_views.contains_key(&id)
            {
                return Err("invalid native image dimensions, mip/layer count, id, or quota".into());
            }
            let footprint = compute_image_footprint(req)?;
            let kind = footprint.kind;
            let samples = footprint.samples;
            let pitch_bytes = footprint.pitch_bytes;
            let tiled_64kb = footprint.tiled_64kb;
            let footprint_sw_mode = footprint.sw_mode;
            log::debug!(
                "image {} {}x{} format {} usage {:#x}: swizzle {}",
                id.raw(),
                req.width,
                req.height,
                req.format,
                req.usage,
                footprint_sw_mode
            );
            if tiled_64kb && (req.mip_levels > 1 || req.array_layers > 1) {
                log::info!(
                    "image {} {}x{} with {} mips and {} layers: tiled, swizzle {}, {} bytes a layer",
                    id.raw(),
                    req.width,
                    req.height,
                    req.mip_levels,
                    req.array_layers,
                    footprint_sw_mode,
                    footprint.layout.one_layer_bytes
                );
            }
            let layout = footprint.layout;
            let logical_bytes = layout.total_bytes;
            let alloc_sz = footprint.alloc_bytes;
            let needs_64kb_align =
                tiled_64kb || matches!(kind, DirectImageKind::DepthStencil { .. }) || samples == 4;
            let bo_alloc_sz = if needs_64kb_align {
                alloc_sz
                    .checked_add(DB_ALIGN_BYTES)
                    .ok_or("SW_64KB_2D BO align overflow")?
            } else {
                alloc_sz
            };
            // gfx1036 has no colour DCC yet.
            let want_color_dcc = dcc_enabled()
                && !target::is_gfx10()
                && tiled_64kb
                && samples == 1
                && matches!(kind, DirectImageKind::Color { .. });
            // Pure depth-attachment-only D32/D16 targets (usage == DEPTH_STENCIL_ATTACHMENT_BIT = 0x20,
            // single mip/layer, 1x): never sampled/copied as linear, DB uses SW_64KB_2D + PTE_DCC.
            let want_depth_dcc = depth_dcc_enabled()
                && samples == 1
                && req.mip_levels == 1
                && req.array_layers == 1
                && req.usage == 0x20
                && matches!(
                    kind,
                    DirectImageKind::DepthStencil {
                        db_format: DepthStencilFormat::D32Sfloat | DepthStencilFormat::D16Unorm,
                        has_stencil: false,
                        ..
                    }
                );
            let want_dcc = want_color_dcc || want_depth_dcc;
            let reused = if req.backing_region.raw() != 0 {
                st.shared_target_bos
                    .get(&(req.backing_region, req.region_offset))
                    .and_then(|w| w.upgrade())
                    .and_then(|arc| {
                        let g = arc.lock().ok()?;
                        if g.size >= bo_alloc_sz
                            && g.dcc == want_dcc
                            && (!needs_64kb_align || (g.gpu_va + g.va_offset) % DB_ALIGN_BYTES == 0)
                        {
                            Some((arc.clone(), g.va_offset, g.gpu_va + g.va_offset, g.dcc))
                        } else {
                            None
                        }
                    })
            } else {
                None
            };
            let (storage, va_offset, gpu_va, dcc) = if let Some(hit) = reused {
                hit
            } else {
                let (bo, mapped, dcc) = if want_dcc {
                    match st.vm.alloc(bo_alloc_sz, BO_VRAM | BO_DCC) {
                        Ok(bo) => (bo, None, true),
                        Err(e)
                            if matches!(
                                e.raw_os_error(),
                                Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
                            ) =>
                        {
                            let bo = st
                                .vm
                                .alloc(bo_alloc_sz, BO_VRAM | BO_CPU_ACCESS)
                                .map_err(|e| format!("image vm.alloc failed: {e}"))?;
                            let mapped = bo.mmap(true).ok();
                            (bo, mapped, false)
                        }
                        Err(e) => return Err(format!("image vm.alloc(BO_DCC) failed: {e}")),
                    }
                } else {
                    let bo = st
                        .vm
                        .alloc(bo_alloc_sz, BO_VRAM | BO_CPU_ACCESS)
                        .map_err(|e| format!("image vm.alloc failed: {e}"))?;
                    let mapped = bo.mmap(true).ok();
                    (bo, mapped, false)
                };
                let bo_va = bo.gpu_va();
                let bo_size = bo.size();
                let va_offset = if needs_64kb_align {
                    let aligned = align_up(bo_va, DB_ALIGN_BYTES).ok_or("DB VA alignment overflow")?;
                    aligned - bo_va
                } else {
                    0
                };
                // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
                let arc = Arc::new(Mutex::new(TargetBoStorage {
                    mapped,
                    bo: bo_static,
                    gpu_va: bo_va,
                    size: bo_size,
                    va_offset,
                    dcc,
                }));
                if req.backing_region.raw() != 0 {
                    if st.shared_target_bos.len() > 256 {
                        st.shared_target_bos.retain(|_, w| w.strong_count() > 0);
                    }
                    st.shared_target_bos
                        .insert((req.backing_region, req.region_offset), Arc::downgrade(&arc));
                }
                (arc, va_offset, bo_va + va_offset, dcc)
            };

            let (
                stencil_mapped,
                stencil_bo,
                stencil_va_offset,
                stencil_bytes,
                stencil_one_layer_bytes,
            ) = match kind {
                DirectImageKind::DepthStencil {
                    has_stencil: true, ..
                } => {
                    let (s_layer_bytes, s_bytes) = compute_layered_stencil_layout(
                        req.width,
                        req.height,
                        samples,
                        req.array_layers,
                        MAX_IMAGE_BYTES,
                    )?;
                    let s_alloc = s_bytes
                        .checked_add(DB_ALIGN_BYTES)
                        .and_then(|n| align_up(n, PAGE_SIZE))
                        .ok_or("stencil alloc overflow")?;
                    let sbo = st
                        .vm
                        .alloc(s_alloc, BO_VRAM | BO_CPU_ACCESS)
                        .map_err(|e| format!("stencil vm.alloc failed: {e}"))?;
                    let sm = sbo.mmap(true).ok();
                    let s_base = sbo.gpu_va();
                    let s_aligned = align_up(s_base, DB_ALIGN_BYTES)
                        .ok_or("stencil DB VA alignment overflow")?;
                    let s_off = s_aligned - s_base;
                    // SAFETY: cleared in `DirectState::drop` before `vm`/`gpu`.
                    let sbo_static: Bo<'static> = unsafe { std::mem::transmute(sbo) };
                    (sm, Some(sbo_static), s_off, s_bytes, s_layer_bytes)
                }
                _ => (None, None, 0, 0, 0),
            };

            let htile_eligible = target::is_gfx10()
                && rdna2_htile_enabled()
                && tiled_64kb
                && !dcc
                && samples == 1
                && req.mip_levels == 1
                && req.array_layers == 1
                && req.depth == 1
                // radv gives images under 8x8 pixels none.
                && u64::from(req.width) * u64::from(req.height) >= 64
                && req.usage & 0x20 != 0
                && req.usage & !(0x20 | 0x04 | 0x40 | 0x80) == 0
                && matches!(
                    kind,
                    DirectImageKind::DepthStencil {
                        db_format: DepthStencilFormat::D32Sfloat | DepthStencilFormat::D16Unorm,
                        has_stencil: false,
                        ..
                    }
                );
            let htile = if htile_eligible {
                st.alloc_htile(req.width, req.height)
            } else {
                None
            };
            if let Some(h) = &htile {
                // stderr, not the log: a jailed executor's log level is the
                // broker's, and this line is what shows HTILE was in use.
                if st.htile_logged < HTILE_LOG_MAX {
                    let fmt = match kind {
                        DirectImageKind::DepthStencil { db_format, .. } => format!("{db_format:?}"),
                        _ => "?".into(),
                    };
                    eprintln!("htile: depth image {}x{} {fmt}, {} bytes", req.width, req.height, h.bytes);
                } else if st.htile_logged == HTILE_LOG_MAX {
                    eprintln!("htile: further HTILE allocations of this client not reported");
                }
                st.htile_logged = st.htile_logged.saturating_add(1);
            }
            // A gfx1036 depth layer (SW_64KB_Z_X) is its own surface, reached
            // by moving the VA: nothing names a depth slice. That holds only
            // while each layer is whole 64 KiB blocks.
            debug_assert!(
                !(target::is_gfx10() && tiled_64kb && matches!(kind, DirectImageKind::DepthStencil { .. }))
                    || (layout.one_layer_bytes % 65_536 == 0 && stencil_one_layer_bytes % 65_536 == 0),
                "a gfx1036 depth layer is not 64 KiB aligned"
            );
            st.targets.insert(
                id,
                DirectTarget {
                    storage,
                    va_offset,
                    gpu_va,
                    width: req.width,
                    height: req.height,
                    depth: req.depth,
                    samples,
                    mip_levels: req.mip_levels,
                    array_layers: req.array_layers,
                    kind,
                    pitch_bytes,
                    tiled_64kb,
                    sw_mode: footprint_sw_mode,
                    dcc,
                    logical_bytes,
                    layout,
                    stencil_mapped,
                    stencil_bo,
                    stencil_va_offset,
                    stencil_bytes,
                    stencil_one_layer_bytes,
                    share_fd: None,
                    present_count: 0,
                    htile,
                },
            );
            Ok(())
        }

        fn image_view_create(&self, req: &ImageViewCreatePayload) -> Result<(), String> {
            let mut st = self.state()?;
            if st.image_views.len() >= MAX_TARGETS * 4
                || st.image_views.contains_key(&req.view_id)
                || st.targets.contains_key(&req.view_id)
            {
                return Err("image view id already exists or quota exceeded".into());
            }
            let t = st
                .targets
                .get(&req.image_id)
                .ok_or_else(|| format!("unknown backing image {}", req.image_id.raw()))?;
            if req.level_count == 0
                || req.layer_count == 0
                || req
                    .base_mip_level
                    .checked_add(req.level_count)
                    .is_none_or(|e| e > t.mip_levels)
                || req
                    .base_array_layer
                    .checked_add(req.layer_count)
                    .is_none_or(|e| e > t.array_layers)
            {
                return Err("image view subresource range out of bounds".into());
            }
            if req.view_type == WireImageViewType::Tex1D
                && (t.height != 1 || t.depth != 1 || req.layer_count != 1)
            {
                return Err("1D image view requires height == 1, depth == 1, and layer_count == 1".into());
            }
            if req.view_type == WireImageViewType::Tex1DArray && (t.height != 1 || t.depth != 1) {
                return Err("1D array image view requires height == 1 and depth == 1".into());
            }
            if req.view_type == WireImageViewType::Cube
                && (t.array_layers < 6 || req.layer_count < 6 || req.layer_count % 6 != 0)
            {
                return Err("Cube image view requires multiple-of-6 array layers".into());
            }
            if req.format != 0 {
                let vk = vk_format_to_image_kind(req.format)?;
                if !vk.view_fits_image(t.kind) {
                    return Err("image view format bpp or block extent incompatible with backing image".into());
                }
                if vk.desc_format().is_none() && vk.depth_format().is_none() {
                    return Err("image view format unsupported".into());
                }
            }
            st.image_views.insert(
                req.view_id,
                ImageViewRecord {
                    image_id: req.image_id,
                    view_type: req.view_type,
                    format: req.format,
                    base_mip_level: req.base_mip_level,
                    level_count: req.level_count,
                    base_array_layer: req.base_array_layer,
                    layer_count: req.layer_count,
                    components: req.components,
                    aspect_mask: req.aspect_mask,
                },
            );
            Ok(())
        }

        fn image_view_destroyed(&self, view_id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.image_views.remove(&view_id);
            }
        }

        fn image_create_checked(&self, id: ResourceId, width: u32, height: u32) -> Result<(), String> {
            self.image_create_full(
                id,
                &ImageCreatePayload {
                    image_id: id,
                    backing_region: ResourceId(0),
                    region_offset: 0,
                    format: 37, // VK_FORMAT_R8G8B8A8_UNORM
                    width,
                    height,
                    depth: 1,
                    mip_levels: 1,
                    array_layers: 1,
                    samples: 1,
                    usage: 0x10 | 0x02 | 0x01,
                },
            )
        }

        fn image_destroyed(&self, id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.targets.remove(&id);
                st.image_views.retain(|_, v| v.image_id != id);
            }
        }

        fn depth_image_destroyed(&self, id: ResourceId) {
            self.image_destroyed(id);
        }

        fn image_write_pixels(
            &self,
            image_id: ResourceId,
            row_pitch: u32,
            pixels: &[u8],
        ) -> Result<(), String> {
            let mut st = self.state()?;
            let (w, h) = {
                let t = st
                    .targets
                    .get(&image_id)
                    .ok_or_else(|| format!("unknown image {}", image_id.raw()))?;
                (t.width, t.height)
            };
            st.write_target_subrect(image_id, 0, 0, w, h, row_pitch, pixels)
        }

        fn image_write_region_pixels(
            &self,
            image_id: ResourceId,
            dst_x: u32,
            dst_y: u32,
            width: u32,
            height: u32,
            row_pitch: u32,
            pixels: &[u8],
        ) -> Result<(), String> {
            let mut st = self.state()?;
            st.write_target_subrect(image_id, dst_x, dst_y, width, height, row_pitch, pixels)
        }

        fn sampler_create_checked(
            &self,
            id: ResourceId,
            req: &SamplerCreatePayload,
        ) -> Result<(), String> {
            let mut st = self.state()?;
            if st.samplers.len() >= MAX_SAMPLERS || st.samplers.contains_key(&id) {
                return Err("sampler id already exists or quota exceeded".into());
            }
            let desc = build_sampler_desc_from_payload(req)?;
            st.samplers.insert(id, desc);
            Ok(())
        }

        fn sampler_destroyed(&self, sampler_id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.samplers.remove(&sampler_id);
            }
        }

        fn as_build_sizes(&self, req: &AsBuildSizesPayload) -> Result<AsBuildSizesResponse, String> {
            estimate_as_build_sizes(req)
        }

        fn as_create(&self, req: &AsCreatePayload) -> Result<u64, String> {
            let mut st = self.state()?;
            if st.accel_structs.len() >= MAX_ACCEL_STRUCTS || st.accel_structs.contains_key(&req.as_id) {
                return Err("AS id already exists or quota exceeded".into());
            }
            if req.size < 128 {
                return Err("AS size too small".into());
            }
            let (va, rem) = st.resolve_buffer_va(req.buffer_id.raw(), req.offset)?;
            if va & 0xff != 0 {
                return Err("AS buffer offset must result in 256-byte aligned VA".into());
            }
            if req.size > rem {
                return Err("AS range exceeds backing buffer size".into());
            }
            let new_end = va.checked_add(req.size).ok_or("AS VA range overflow")?;
            if st.accel_structs.values().any(|a| {
                let a_end = a.va.saturating_add(a.size);
                a.va < new_end && va < a_end
            }) {
                return Err("AS range overlaps existing acceleration structure".into());
            }
            st.accel_structs.insert(
                req.as_id,
                DirectAs {
                    kind: req.kind,
                    buffer_id: req.buffer_id,
                    offset: req.offset,
                    size: req.size,
                    va,
                    last_built: None,
                    last_size_bytes: None,
                    last_built_is_tlas: false,
                    last_tlas_blas_vas: Vec::new(),
                },
            );
            Ok(va)
        }

        fn as_destroyed(&self, as_id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.accel_structs.remove(&as_id);
            }
        }

        fn register_compute_pipeline(
            &self,
            id: ResourceId,
            spirv: &[u8],
            state: &Tier2ComputeStateBlob,
        ) -> Result<(), String> {
            let mut st = self.state()?;
            if st.compute_pipelines.len() >= MAX_PIPELINES
                || st.compute_pipelines.contains_key(&id)
            {
                return Err("compute pipeline id or quota".into());
            }
            let mut spec_key = Vec::with_capacity(state.spec_overrides.len() * 8);
            for &(k, v) in &state.spec_overrides {
                spec_key.extend_from_slice(&k.to_le_bytes());
                spec_key.extend_from_slice(&v.to_le_bytes());
            }
            let want_fast_rt = rt_fast_traversal_enabled();
            let want_w23 = rt_wave23_opt_enabled();
            let want_w24 = rt_wave24_opt_enabled();
            let want_w27 = rt_wave27_multibounce_opt_enabled();
            let want_w31_spill = rt_wave31_bvh_spill_enabled();
            let want_stream_nt = stream_nt_opt_enabled();
            let want_inline_push = inline_push_enabled();
            let key = isa_cache::compute_cache_key(
                b"compute-v11",
                &[
                    spirv,
                    &spec_key,
                    &[
                        u8::from(want_fast_rt),
                        u8::from(want_w23),
                        u8::from(want_w24),
                        u8::from(want_w27),
                        u8::from(want_stream_nt),
                        u8::from(want_w31_spill),
                        u8::from(want_inline_push),
                        u8::from(state.robust_buffer_access),
                    ],
                ],
            );
            let bin: Binary = if let Some(hit) = isa_cache::lookup(&key) {
                hit.binary
            } else {
                let func = compile_spirv_to_gir_with_spec(spirv, &state.spec_overrides)?;
                if func.stage != atrium_gir::Stage::Compute {
                    return Err(format!(
                        "compute pipeline shader has stage {:?}, expected Compute",
                        func.stage
                    ));
                }
                let bin = compile_rdna4_with(
                    &func,
                    &CompilerOptions {
                        rt_fast_traversal: want_fast_rt,
                        rt_wave23_opt: want_w23,
                        rt_wave24_opt: want_w24,
                        rt_wave27_opt: want_w27,
                        stream_nt_opt: want_stream_nt,
                        rt_wave31_bvh_spill: want_w31_spill,
                        inline_push_constants: want_inline_push,
                        robust_buffer_access: state.robust_buffer_access,
                        ..CompilerOptions::default()
                    },
                )
                .map_err(|e| format!("RDNA4 compute compiler error: {e:?}"))?;
                isa_cache::store(key, &bin, 0, 0, false);
                bin
            };
            let (code_bo, code_va) = st.alloc_exec_code(&bin.code)?;
            st.compute_pipelines.insert(
                id,
                DirectComputePipeline {
                    _code_bo: code_bo,
                    code_va,
                    abi: bin.abi,
                    vgprs: bin.vgprs.max(1),
                    local_size: bin.local_size,
                    lds_bytes: bin.lds_bytes,
                    scratch_dwords: bin.scratch_dwords,
                    uses_barrier: bin.uses_barrier,
                    wave64_safe: bin.wave64_safe,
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
            let attrs = if state.dynamic_vertex_input {
                Vec::new()
            } else {
                convert_vertex_attributes(state)?
            };
            let want_ps_wave64 = ps_wave64_enabled();
            let want_w31_spill = rt_wave31_bvh_spill_enabled();
            let want_inline_push = inline_push_enabled();
            let default_mrt_remap = [0u8, 1, 2, 3];
            let fs_spec_key = encode_spec_overrides_key(&state.fs_spec_overrides);
            let fs_key = isa_cache::compute_cache_key(
                b"graphics-fs-v14",
                &[
                    fs,
                    &fs_spec_key,
                    &[
                        0u8,
                        u8::from(want_ps_wave64),
                        0u8,
                        u8::from(want_w31_spill),
                        u8::from(want_inline_push),
                        u8::from(state.robust_buffer_access),
                    ],
                    &default_mrt_remap,
                ],
            );
            let (fs_bin, mut fs_func, fs_f32_output_mask, ps_uses_kill) =
                if let Some(hit) = isa_cache::lookup(&fs_key) {
                    (hit.binary, None, hit.extra_u8, hit.extra_bool)
                } else {
                    let fs_func = compile_spirv_to_gir_with_spec(fs, &state.fs_spec_overrides)?;
                    if fs_func.stage != atrium_gir::Stage::Fragment {
                        return Err(format!(
                            "graphics pipeline FS shader has stage {:?}, expected Fragment",
                            fs_func.stage
                        ));
                    }
                    let fs_bin = compile_rdna4_with_fp16(
                        &fs_func,
                        &CompilerOptions {
                            ps_wave64: want_ps_wave64,
                            ps_fma_mix: false,
                            rt_wave31_bvh_spill: want_w31_spill,
                            inline_push_constants: want_inline_push,
                            robust_buffer_access: state.robust_buffer_access,
                            ..CompilerOptions::default()
                        },
                        0,
                    )
                    .map_err(|e| format!("RDNA4 fragment compiler error: {e:?}"))?;
                    let mut mask = 0xffu8;
                    for out in &fs_func.outputs {
                        if let atrium_gir::OutputKind::Location(loc) = out.kind {
                            if loc < 8 && out.ty.scalar() != atrium_gir::Scalar::F32 {
                                mask &= !(1u8 << (loc as u8));
                            }
                        }
                    }
                    let uses_kill = gir_uses_kill_in_func(&fs_func);
                    isa_cache::store(fs_key, &fs_bin, 0, mask, uses_kill);
                    (fs_bin, Some(fs_func), mask, uses_kill)
                };
            let mut fs_output_comps = [0u8; 8];
            for &(tgt, mask) in &fs_bin.exports {
                if (tgt as usize) < 8 && mask != 0 {
                    fs_output_comps[tgt as usize] = mask.count_ones() as u8;
                }
            }
            let _ = &mut fs_func;
            let (fs_bo, ps_va) = st.alloc_exec_code(&fs_bin.code)?;
            let static_depth_bias = extract_static_depth_bias(state)?;
            let ps_primitive_id = fs_bin.ps_primitive_id;
            let fs_ps_inputs = fs_bin.ps_inputs.clone();
            let (vs_bo, vs_abi, vs_scratch_dwords, vs_func, legacy_mode, mut base_state) =
                if state.dynamic_vertex_input {
                    let vf = compile_spirv_to_gir_with_spec(vs, &state.vs_spec_overrides)?;
                    if vf.stage != atrium_gir::Stage::Vertex {
                        return Err(format!(
                            "graphics pipeline VS shader has stage {:?}, expected Vertex",
                            vf.stage
                        ));
                    }
                    let bs = build_graphics_pipeline_state_dynamic_vs(
                        ps_va,
                        &fs_bin,
                        ps_uses_kill,
                        state,
                    )?;
                    (None, Abi::for_function(&vf), 0u32, Some(vf), None, bs)
                } else {
                    let (vs_bin, vs_input_len) = compile_or_lookup_vs(
                        vs,
                        &state.vs_spec_overrides,
                        None,
                        &attrs,
                        ps_primitive_id,
                        want_w31_spill,
                        want_inline_push,
                        state.robust_buffer_access,
                    )?;
                    let lm = validate_graphics_state(state, vs_input_len).ok();
                    let (vbo, vva) = st.alloc_exec_code(&vs_bin.code)?;
                    let bs = build_graphics_pipeline_state_with_kill(
                        vva,
                        ps_va,
                        &vs_bin,
                        &fs_bin,
                        ps_uses_kill,
                        state,
                    )?;
                    (vbo, vs_bin.abi, vs_bin.scratch_dwords, None, lm, bs)
                };
            base_state.ps_early_fragment_tests = spirv_has_early_fragment_tests(fs);
            base_state.ps_writes_memory = spirv_writes_memory(fs);
            let mut fs_variants = HashMap::new();
            fs_variants.insert(
                (0, want_ps_wave64, false, default_mrt_remap),
                CompiledFsVariant {
                    _code_bo: fs_bo,
                    ps_va,
                    ps_vgprs: base_state.ps_vgprs,
                    ps_lds_bytes: base_state.ps_lds_bytes,
                    ps_scratch: base_state.ps_scratch,
                    ps_scratch_dwords: fs_bin.scratch_dwords,
                    ps_wave64_safe: fs_bin.wave64_safe,
                },
            );
            st.graphics_pipelines.insert(
                id,
                DirectGraphicsPipeline {
                    _vs_bo: vs_bo,
                    vs_abi,
                    ps_abi: fs_bin.abi,
                    vs_scratch_dwords,
                    vs_spirv: vs.to_vec(),
                    vs_spec_overrides: state.vs_spec_overrides.clone(),
                    vs_func,
                    ps_primitive_id,
                    fs_ps_inputs,
                    fs_spirv: fs.to_vec(),
                    fs_spec_overrides: state.fs_spec_overrides.clone(),
                    fs_func,
                    fs_f32_output_mask,
                    fs_output_comps,
                    fs_variants,
                    vs_variants: HashMap::new(),
                    base_state,
                    static_depth_bias,
                    legacy_mode,
                    vertex_attrs: attrs,
                    depth_attachment_unused: state.depth_attachment_unused,
                    stencil_attachment_unused: state.stencil_attachment_unused,
                    color_write_enable_mask: state.color_write_enable_mask,
                    dynamic_vertex_input: state.dynamic_vertex_input,
                    robust_buffer_access: state.robust_buffer_access,
                },
            );
            Ok(())
        }

        fn rt_pipeline_create(
            &self,
            req: &RtPipelineCreatePayload,
            stage_spirvs: &[Vec<u8>],
        ) -> Result<(), String> {
            let mut st = self.state()?;
            if st.rt_pipelines.len() >= MAX_PIPELINES
                || st.rt_pipelines.contains_key(&req.pipeline_id)
            {
                return Err("RT pipeline id already exists or quota exceeded".into());
            }
            let prepared = PreparedRtPipeline::from_payload(req, stage_spirvs)?;
            // Eagerly compile default variant (raygen 0, direct indices) to reject broken shaders early.
            let default_bin = prepared.compile_variant_with_bounds(0, RtSbtConfig::default(), None)?;
            let (code_bo, code_va) = st.alloc_exec_code(&default_bin.code)?;
            let mut variants = HashMap::new();
            variants.insert(
                (0, None, 0, 0, 0, 0, 0, 0, [1, 1, 1]),
                CompiledRtVariant {
                    _code_bo: code_bo,
                    code_va,
                    abi: default_bin.abi,
                    vgprs: default_bin.vgprs.max(1),
                    local_size: default_bin.local_size,
                    lds_bytes: default_bin.lds_bytes,
                    scratch_dwords: default_bin.scratch_dwords,
                    uses_barrier: default_bin.uses_barrier,
                },
            );
            st.rt_pipelines.insert(
                req.pipeline_id,
                DirectRtPipeline { prepared, variants },
            );
            Ok(())
        }

        fn rt_shader_group_handles(
            &self,
            pipeline_id: ResourceId,
            first_group: u32,
            group_count: u32,
        ) -> Result<(Vec<u8>, u32), String> {
            let st = self.state()?;
            let rt = st
                .rt_pipelines
                .get(&pipeline_id)
                .ok_or_else(|| format!("unknown RT pipeline {}", pipeline_id.raw()))?;
            pack_rt_handles(
                pipeline_id.raw(),
                &rt.prepared.group_handles,
                first_group,
                group_count,
            )
        }

        fn pipeline_destroyed(&self, id: ResourceId) {
            if let Ok(mut st) = self.state() {
                st.compute_pipelines.remove(&id);
                st.graphics_pipelines.remove(&id);
                st.rt_pipelines.remove(&id);
            }
        }

        fn share_surface_token(&self, image_id: ResourceId, purpose: &str) -> Result<[u8; 32], String> {
            let mut st = self.state()?;
            let t = st
                .targets
                .get_mut(&image_id)
                .ok_or_else(|| format!("unknown share image {}", image_id.raw()))?;
            // A gfx1036 image is tiled only when its client marked it
            // device-private; sharing one would hand out a layout the reader
            // takes for linear.
            if target::is_gfx10() && t.sw_mode != SW_MODE_LINEAR {
                return Err(format!(
                    "image {} is tiled (swizzle {}) and cannot be shared",
                    image_id.raw(),
                    t.sw_mode
                ));
            }
            if t.share_fd.is_none() {
                let guard = t
                    .storage
                    .lock()
                    .map_err(|_| "target storage mutex poisoned".to_string())?;
                match guard.bo.export_share() {
                    Ok(fd) => t.share_fd = Some(fd),
                    Err(e)
                        if matches!(
                            e.raw_os_error(),
                            Some(libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP)
                        ) => {}
                    Err(e) => return Err(format!("Bo::export_share failed: {e}")),
                }
            }
            let mut hasher = Sha256::new();
            hasher.update(b"atrium-rdna4-share-v1");
            hasher.update(image_id.raw().to_le_bytes());
            hasher.update(t.width.to_le_bytes());
            hasher.update(t.height.to_le_bytes());
            hasher.update(t.pitch_bytes.to_le_bytes());
            hasher.update(t.present_count.to_le_bytes());
            hasher.update([u8::from(t.share_fd.is_some())]);
            hasher.update(purpose.as_bytes());
            Ok(hasher.finalize().into())
        }

        fn present(&self, image_id: ResourceId, surface_id: u64, frame_id: u64) {
            if let Ok(mut st) = self.state() {
                if let Some(t) = st.targets.get_mut(&image_id) {
                    // A presented image goes to another process, which
                    // takes it for linear: a tiled one is not presented,
                    // whatever bits its client set.
                    if target::is_gfx10() && t.sw_mode != SW_MODE_LINEAR {
                        log::warn!(
                            "present of image {} refused: it is tiled (swizzle {})",
                            image_id.raw(),
                            t.sw_mode
                        );
                        return;
                    }
                    t.present_count = t.present_count.saturating_add(1);
                }
            }
            let hook = self
                .present_hook
                .lock()
                .ok()
                .and_then(|h| h.as_ref().map(Arc::clone));
            if let Some(hook) = hook {
                hook(self, image_id, surface_id, frame_id);
            }
        }

        fn submit_frame_checked(
            &self,
            _fence: ResourceId,
            _timeline: u64,
            commands: &[u8],
        ) -> Result<bool, String> {
            if commands.len() > DIRECT_MAX_FRAME_BYTES as usize {
                return Err("native frame exceeds limit".into());
            }
            let mut st = self.state()?;
            if st.device_lost {
                return Err("RDNA4 direct device lost after prior GPU timeout".into());
            }
            // The fast path's prototype draw emits GFX12 state only.
            let maybe_fast_gfx = !target::is_gfx10()
                && commands.len() >= 2
                && u16::from_le_bytes([commands[0], commands[1]]) == FrameOp::BeginRenderPass.as_u16();
            if maybe_fast_gfx {
                if let Ok(plan) = plan_direct_graphics(
                    commands,
                    |id| {
                        st.targets.get(&id).and_then(|t| {
                            is_fast_graphics_target(t.kind, t.pitch_bytes, COLOR_PITCH, t.samples)
                                .then_some((t.width, t.height))
                        })
                    },
                    |id| {
                        st.graphics_pipelines
                            .get(&id)
                            .and_then(|p| p.legacy_mode.map(|m| m.stride()))
                    },
                    |id| st.buffers.get(&id).map(|b| b.logical_size),
                ) {
                    self.execute_graphics_fast(&mut st, &plan)?;
                    return Ok(true);
                }
            }
            self.execute_wave_a_frame(&mut st, commands)?;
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

        fn create_query_pool(
            &self,
            id: ResourceId,
            query_type: QueryType,
            query_count: u32,
        ) -> Result<(), String> {
            if query_count == 0 || query_count > MAX_QUERY_POOL_COUNT {
                return Err(format!(
                    "query_count {query_count} out of range 1..={MAX_QUERY_POOL_COUNT}"
                ));
            }
            let slot_bytes = match query_type {
                QueryType::Timestamp
                | QueryType::AccelerationStructureCompactedSize
                | QueryType::AccelerationStructureSerializationSize
                | QueryType::AccelerationStructureSize
                | QueryType::AccelerationStructureSerializationBottomLevelPointers => 8usize,
                QueryType::Occlusion => OCCLUSION_SLOT_BYTES as usize,
            };
            let byte_len = (query_count as usize)
                .checked_mul(slot_bytes)
                .ok_or("query pool byte size overflow")?;
            let alloc_size = align_up((byte_len as u64).max(PAGE_SIZE), PAGE_SIZE)
                .ok_or("query pool aligned size overflow")?;
            let mut st = self.state()?;
            if st.query_pools.len() >= MAX_QUERY_POOLS {
                return Err("exceeded max query pools".into());
            }
            if st.query_pools.contains_key(&id) {
                return Err(format!("duplicate query pool {}", id.raw()));
            }
            // Query pools MUST be in system/GTT memory (`flags = 0`, NOT `BO_VRAM`)
            // so `bo.read()` / CPU mmap works cleanly on FreeBSD `atrium_gpu_amd`.
            let use_slabs = vram_dma_xfer_enabled() && fast_as_build_enabled();
            if should_use_query_pool_staging_slab(
                use_slabs,
                alloc_size,
                wave28_large_slab_opt_enabled(),
            ) && st.ensure_staging_slab().is_ok()
            {
                let sub = st.staging_slab.as_mut().and_then(|s| {
                    s.free
                        .alloc(alloc_size, PAGE_SIZE)
                        .map(|off| (off, s.base_va + off))
                });
                if let Some((offset, gpu_va)) = sub {
                    if byte_len > 0 {
                        let s = st.staging_slab.as_mut().unwrap();
                        if let Some(m) = s.mapped.as_mut() {
                            let start = usize::try_from(offset)
                                .map_err(|_| "query pool slab offset overflow")?;
                            let end = start
                                .checked_add(byte_len)
                                .filter(|&e| e <= m.as_slice().len())
                                .ok_or("query pool slab init out of range")?;
                            m.as_mut_slice()[start..end].fill(0);
                        } else {
                            let zeros = vec![0u8; byte_len];
                            s.bo.write(offset, &zeros)
                                .map_err(|e| format!("query pool slab zero init failed: {e}"))?;
                        }
                    }
                    st.query_pools.insert(
                        id,
                        DirectQueryPool {
                            query_type,
                            query_count,
                            backing: QueryPoolBacking::StagingSlab { offset, alloc_size },
                            gpu_va,
                            byte_len,
                            written: vec![false; query_count as usize],
                        },
                    );
                    return Ok(());
                }
            }
            let bo = st
                .vm
                .alloc(alloc_size, 0)
                .map_err(|e| format!("query pool GTT alloc failed: {e}"))?;
            let mut mapped = bo.mmap(true).ok();
            let zeros = vec![0u8; byte_len];
            if let Some(m) = mapped.as_mut() {
                m.as_mut_slice()[..byte_len].fill(0);
            } else {
                bo.write(0, &zeros)
                    .map_err(|e| format!("query pool zero init failed: {e}"))?;
            }
            let gpu_va = bo.gpu_va();
            // SAFETY: `DirectState::drop` clears `query_pools` before dropping `vm`/`gpu`.
            let bo_static: Bo<'static> = unsafe { std::mem::transmute(bo) };
            st.query_pools.insert(
                id,
                DirectQueryPool {
                    query_type,
                    query_count,
                    backing: QueryPoolBacking::Dedicated { mapped, bo: bo_static },
                    gpu_va,
                    byte_len,
                    written: vec![false; query_count as usize],
                },
            );
            Ok(())
        }

        fn destroy_query_pool(&self, id: ResourceId) {
            if let Ok(mut st) = self.state() {
                if let Some(qp) = st.query_pools.remove(&id) {
                    if let QueryPoolBacking::StagingSlab { offset, alloc_size } = qp.backing {
                        if let Some(s) = st.staging_slab.as_mut() {
                            s.free.free(offset, alloc_size);
                        }
                    }
                }
            }
        }

        fn reset_query_pool(
            &self,
            id: ResourceId,
            first_query: u32,
            query_count: u32,
        ) -> Result<(), String> {
            let mut st = self.state()?;
            Self::reset_query_pool_state(&mut st, id, first_query, query_count)
        }

        fn get_query_pool_results(
            &self,
            id: ResourceId,
            first_query: u32,
            query_count: u32,
            _flags: u32,
        ) -> Result<QueryPoolResultsResponse, String> {
            let st = self.state()?;
            let (ready, values, availability) =
                Self::read_query_pool_results_state(&st, id, first_query, query_count)?;
            Ok(QueryPoolResultsResponse {
                ready,
                values,
                availability,
            })
        }
    }

    impl Rdna4DirectBackend {
        fn reset_query_pool_state(
            st: &mut DirectState,
            id: ResourceId,
            first_query: u32,
            query_count: u32,
        ) -> Result<(), String> {
            let DirectState {
                query_pools,
                staging_slab,
                ..
            } = st;
            let qp = query_pools
                .get_mut(&id)
                .ok_or_else(|| format!("unknown query pool {}", id.raw()))?;
            let end = first_query
                .checked_add(query_count)
                .filter(|&e| e <= qp.query_count)
                .ok_or("reset_query_pool range out of bounds")?;
            let slot_bytes = match qp.query_type {
                QueryType::Timestamp
                | QueryType::AccelerationStructureCompactedSize
                | QueryType::AccelerationStructureSerializationSize
                | QueryType::AccelerationStructureSize
                | QueryType::AccelerationStructureSerializationBottomLevelPointers => 8usize,
                QueryType::Occlusion => OCCLUSION_SLOT_BYTES as usize,
            };
            let byte_off = (first_query as usize) * slot_bytes;
            let byte_len = (query_count as usize) * slot_bytes;
            if byte_len > 0 {
                match &mut qp.backing {
                    QueryPoolBacking::Dedicated { mapped, bo } => {
                        if let Some(m) = mapped.as_mut() {
                            m.as_mut_slice()[byte_off..byte_off + byte_len].fill(0);
                        } else {
                            let zeros = vec![0u8; byte_len];
                            bo.write(byte_off as u64, &zeros)
                                .map_err(|e| format!("query pool zero reset failed: {e}"))?;
                        }
                    }
                    QueryPoolBacking::StagingSlab { offset, .. } => {
                        let s = staging_slab
                            .as_mut()
                            .ok_or("staging_slab missing for query pool")?;
                        let s_off = offset
                            .checked_add(byte_off as u64)
                            .ok_or("query pool slab reset offset overflow")?;
                        if let Some(m) = s.mapped.as_mut() {
                            let start = usize::try_from(s_off)
                                .map_err(|_| "query pool slab offset overflow")?;
                            let e = start
                                .checked_add(byte_len)
                                .filter(|&e| e <= m.as_slice().len())
                                .ok_or("query pool slab reset out of range")?;
                            m.as_mut_slice()[start..e].fill(0);
                        } else {
                            let zeros = vec![0u8; byte_len];
                            s.bo.write(s_off, &zeros)
                                .map_err(|e| format!("query pool slab zero reset failed: {e}"))?;
                        }
                    }
                }
            }
            qp.written[first_query as usize..end as usize].fill(false);
            Ok(())
        }

        fn read_query_pool_results_state(
            st: &DirectState,
            id: ResourceId,
            first_query: u32,
            query_count: u32,
        ) -> Result<(bool, Vec<u64>, Vec<u64>), String> {
            let qp = st
                .query_pools
                .get(&id)
                .ok_or_else(|| format!("unknown query pool {}", id.raw()))?;
            let _end = first_query
                .checked_add(query_count)
                .filter(|&e| e <= qp.query_count)
                .ok_or("query results range out of bounds")?;
            let mut raw = vec![0u8; qp.byte_len];
            if qp.byte_len > 0 {
                match &qp.backing {
                    QueryPoolBacking::Dedicated { mapped, bo } => {
                        if let Some(m) = mapped.as_ref() {
                            raw.copy_from_slice(&m.as_slice()[..qp.byte_len]);
                        } else {
                            bo.read(0, &mut raw)
                                .map_err(|e| format!("query pool read failed: {e}"))?;
                        }
                    }
                    QueryPoolBacking::StagingSlab { offset, .. } => {
                        let s = st
                            .staging_slab
                            .as_ref()
                            .ok_or("staging_slab missing for query pool")?;
                        if let Some(m) = s.mapped.as_ref() {
                            let start = usize::try_from(*offset)
                                .map_err(|_| "query pool slab offset overflow")?;
                            let end = start
                                .checked_add(qp.byte_len)
                                .filter(|&e| e <= m.as_slice().len())
                                .ok_or("query pool slab read out of range")?;
                            raw.copy_from_slice(&m.as_slice()[start..end]);
                        } else {
                            s.bo.read(*offset, &mut raw)
                                .map_err(|e| format!("query pool slab read failed: {e}"))?;
                        }
                    }
                }
            }
            resolve_query_results(qp.query_type, &raw, &qp.written, first_query, query_count)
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

    /// On by default; only `0` or the marker turns it off.
    #[test]
    fn a_gfx1036_test_switch_is_off_only_when_asked() {
        assert!(on_unless_asked(None, false));
        assert!(on_unless_asked(Some(""), false));
        assert!(on_unless_asked(Some("1"), true));
        assert!(!on_unless_asked(Some("0"), false));
        assert!(!on_unless_asked(None, true));
    }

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
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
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

    #[test]
    fn wave_a_parses_descriptors_images_and_render_pass_variants() {
        use super::super::direct_wave_a::*;
        use aqueduct_gpu::frame::{DescriptorWrite as WireDw, FrameBuilder};

        // Combined image-sampler + AS parsing in parse_bind_descriptors
        let mut fb = FrameBuilder::new(512);
        fb.push_bind_descriptors(
            1,
            &[
                WireDw::combined_image_sampler(0, 77, 88),
                WireDw::acceleration_structure(1, 99),
            ],
        )
        .unwrap();
        let mut dec = FrameDecoder::new(fb.as_bytes());
        let (_, body) = dec.next().unwrap().unwrap();
        let parsed = parse_bind_descriptors(body).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!((parsed[0].image_id, parsed[0].sampler_id), (77, 88));
        assert_eq!(parsed[1].buffer_id, 99);

        // BeginRenderPass 8B, 12B, 44B
        let mut b8 = Vec::new();
        b8.extend_from_slice(&5u32.to_le_bytes());
        b8.extend_from_slice(&[10, 20, 30, 255]);
        let p8 = parse_begin_render_pass(&b8).unwrap();
        assert_eq!(p8.target_image_id, 5);
        assert_eq!(p8.clear_rgba8, [10, 20, 30, 255]);
        assert!(!p8.preserve);

        let mut b12 = b8.clone();
        b12.extend_from_slice(&1u32.to_le_bytes());
        let p12 = parse_begin_render_pass(&b12).unwrap();
        assert!(p12.preserve);

        assert!(parse_begin_render_pass(&[0u8; 7]).is_err());

        // Hostile BindColorAttachments count > 3 must error.
        let bad_mrt = [4u32.to_le_bytes()].concat();
        assert!(parse_bind_color_attachments(&bad_mrt).is_err());
    }

    #[test]
    fn wave_a_packs_full_descriptor_table_and_gfx_user_sgprs() {
        use super::super::direct_wave_a::*;
        use atrium_rdna4_cmd::descriptors::{ImageFormat, ImageUsage};

        let mut f = atrium_gir::Function {
            name: "ps".into(),
            stage: Stage::Fragment,
            local_size: [1, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![(0, 0)],
            push_bytes: 16,
            workgroup_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let mut abi = Abi::for_function(&f);
        abi.images.push((0, 1));
        abi.samplers.push((0, 1));
        abi.accel_structs.push((0, 2));
        abi.descriptor_table = true;

        let mut bound = BoundDescriptors::default();
        bound.buffers.insert((0, 0), 0x1_0000_2000);
        bound.images.insert((0, 1), (10, ImageUsage::Sampled));
        bound.samplers.insert((0, 1), 20);
        bound.accels.insert((0, 2), 30);

        let table = pack_full_descriptor_table(
            &abi,
            &bound,
            |img_id| {
                assert_eq!(img_id, 10);
                Ok(ImageDescSource {
                    va: 0x2_0000_4000,
                    width: 64,
                    height: 64,
                    pitch_bytes: 256,
                    format: ImageFormat::Rgba8Unorm,
                    view_type: atrium_rdna4_cmd::descriptors::ImageViewType::Tex2D,
                    base_level: 0,
                    last_level: 0,
                    mip_levels: 1,
                    array_layers: 1,
                    base_array_layer: 0,
                    byte_size: None,
                    allow_storage: true,
                    sw_mode: atrium_rdna4_cmd::descriptors::SW_MODE_LINEAR,
                    samples: 1,
                    dcc: false,
                    swizzle_override: None,
                    htile_va: None,
                })
            },
            |samp_id| {
                assert_eq!(samp_id, 20);
                build_sampler_desc_from_payload(&aqueduct_gpu::payloads::SamplerCreatePayload {
                    sampler_id: ResourceId(20),
                    mag_filter: 1,
                    min_filter: 1,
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
                })
            },
            |as_id| {
                assert_eq!(as_id, 30);
                Ok(AccelDescSource {
                    va: 0x3_0000_8000,
                    size_bytes: 4096,
                })
            },
        )
        .unwrap();
        assert_eq!(table.len(), abi.desc_table_bytes() as usize);
        assert_eq!(
            u64::from_le_bytes(table[0..8].try_into().unwrap()),
            0x1_0000_2000
        );

        let ps_sgprs = build_ps_user_sgprs(
            &abi,
            0,
            &bound.buffers,
            Some(0x4_0000_1000),
            Some(0x5_0000_2000),
        )
        .unwrap();
        assert_eq!(
            ps_sgprs,
            vec![0x0000_1000, 4, 0x0000_2000, 5]
        );

        // VS attr_ring_descriptor stride = 16 * vs_params
        f.stage = Stage::Vertex;
        f.inputs.push(atrium_gir::Input {
            location: 0,
            ty: atrium_gir::Ty::F32,
            interp: atrium_gir::Interp::Smooth,
        });
        let mut vs_abi = Abi::for_function(&f);
        vs_abi.vs_params = 2;
        let vs_sgprs = build_vs_user_sgprs(
            &vs_abi,
            0x8_0000_0000,
            3,
            1,
            0,
            &bound.buffers,
            None,
            Some(0x5_0000_2000),
            Some(0x9_0000_4000),
        )
        .unwrap();
        let expected_ring = attr_ring_descriptor(0x8_0000_0000, 2);
        assert_eq!(&vs_sgprs[0..4], &expected_ring);
        assert_eq!(&vs_sgprs[4..6], &[3, 1]);
    }

    #[test]
    fn wave_a_bvh8_blas_tlas_and_rt_uber_linking() {
        use super::super::direct_wave_a::*;
        use aqueduct_gpu::frame::{
            BuildAsEntry, BuildAsGeometry, BuildAsRangeInfo,
        };
        use aqueduct_gpu::payloads::{
            AccelerationStructureKind, AsBuildGeometryDesc, AsBuildSizesPayload,
            RtPipelineCreatePayload, RtShaderGroupDesc, RtShaderStageDesc,
        };
        use rspirv::binary::Assemble;
        use rspirv::dr::Builder;
        use rspirv::spirv::{
            AddressingModel, Capability, ExecutionModel, MemoryModel, StorageClass, Word,
        };

        // 1. AS build sizes + BVH8 BLAS & TLAS build
        let sz_req = AsBuildSizesPayload {
            kind: AccelerationStructureKind::BottomLevel,
            build_flags: 0,
            build_type: 1,
            geometries: vec![AsBuildGeometryDesc {
                geometry_type: 0,
                flags: 1,
                max_primitive_count: 2,
                max_vertex: 3,
                vertex_format: 106,
                index_type: u32::MAX,
            }],
        };
        let sz = estimate_as_build_sizes(&sz_req).unwrap();
        assert!(sz.acceleration_structure_size >= 4096);

        let verts: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let vb_bytes: Vec<u8> = verts
            .iter()
            .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
            .collect();
        let vb_va = 0x1_0000_0000u64;
        let blas_va = 0x2_0000_0000u64;
        let blas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::BottomLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 1,
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 0,
                flags: 1,
                vertex_format: 106,
                stride_or_array_of_pointers: 12,
                max_vertex: 2,
                data_address: vb_va,
                index_type: u32::MAX,
                index_address: 0,
                transform_address: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };
        let blas = build_as_from_entry(
            &blas_entry,
            AccelerationStructureKind::BottomLevel,
            blas_va,
            sz.acceleration_structure_size,
            |va, len| {
                let off = (va - vb_va) as usize;
                Ok(vb_bytes[off..off + len as usize].to_vec())
            },
            |_| None,
        )
        .unwrap();
        assert!(!blas.bytes.is_empty());

        // Instance pointing at BLAS -> build TLAS
        let mut inst_bytes = [0u8; 64];
        // identity 3x4 row-major
        for (i, val) in [1.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0]
            .iter()
            .enumerate()
        {
            inst_bytes[i * 4..i * 4 + 4].copy_from_slice(&val.to_le_bytes());
        }
        // custom_index=7 | mask=0xff<<24
        inst_bytes[48..52].copy_from_slice(&(7u32 | (0xffu32 << 24)).to_le_bytes());
        inst_bytes[56..64].copy_from_slice(&blas_va.to_le_bytes());
        let inst_va = 0x1_0010_0000u64;
        let tlas_va = 0x3_0000_0000u64;
        let tlas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::TopLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 2,
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 2,
                flags: 0,
                vertex_format: 0,
                stride_or_array_of_pointers: 0,
                max_vertex: 0,
                data_address: inst_va,
                index_type: 0,
                index_address: 0,
                transform_address: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };
        let tlas = build_as_from_entry(
            &tlas_entry,
            AccelerationStructureKind::TopLevel,
            tlas_va,
            16384,
            |va, len| {
                let off = (va - inst_va) as usize;
                Ok(inst_bytes[off..off + len as usize].to_vec())
            },
            |va| {
                (va == blas_va).then_some(BlasLookupInfo {
                    va: blas_va,
                    root_node_ptr: blas.root_node_ptr,
                    aabb_min: blas.header.aabb_min,
                    aabb_max: blas.header.aabb_max,
                })
            },
        )
        .unwrap();
        assert!(!tlas.bytes.is_empty());

        // 2. Minimal RayGen + Miss + ClosestHit SPIR-V -> PreparedRtPipeline + uber compile
        let build_rt_noop = |model: ExecutionModel| -> Vec<u8> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.capability(Capability::RayTracingKHR);
            b.extension("SPV_KHR_ray_tracing");
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void_ty = b.type_void();
            let fn_ty = b.type_function(void_ty, vec![]);
            let func = b.begin_function(void_ty, None, rspirv::spirv::FunctionControl::NONE, fn_ty).unwrap();
            let _ = b.begin_block(None).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(model, func, "main", &[] as &[Word]);
            let _ = StorageClass::Function;
            b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
        };
        let rg = build_rt_noop(ExecutionModel::RayGenerationKHR);
        let miss = build_rt_noop(ExecutionModel::MissKHR);
        let ch = build_rt_noop(ExecutionModel::ClosestHitKHR);
        let isect = build_rt_noop(ExecutionModel::IntersectionKHR);

        let rt_req = RtPipelineCreatePayload {
            pipeline_id: ResourceId(55),
            flags: 0,
            stages: vec![
                RtShaderStageDesc { stage: 0, shader_id: ResourceId(1), entry_point: "main".into(), spec_overrides: vec![] },
                RtShaderStageDesc { stage: 3, shader_id: ResourceId(2), entry_point: "main".into(), spec_overrides: vec![] },
                RtShaderStageDesc { stage: 2, shader_id: ResourceId(3), entry_point: "main".into(), spec_overrides: vec![] },
                RtShaderStageDesc { stage: 4, shader_id: ResourceId(4), entry_point: "main".into(), spec_overrides: vec![] },
            ],
            groups: vec![
                RtShaderGroupDesc { group_type: 0, general_shader: 0, closest_hit_shader: u32::MAX, any_hit_shader: u32::MAX, intersection_shader: u32::MAX },
                RtShaderGroupDesc { group_type: 0, general_shader: 1, closest_hit_shader: u32::MAX, any_hit_shader: u32::MAX, intersection_shader: u32::MAX },
                RtShaderGroupDesc { group_type: 1, general_shader: u32::MAX, closest_hit_shader: 2, any_hit_shader: u32::MAX, intersection_shader: u32::MAX },
                RtShaderGroupDesc { group_type: 2, general_shader: u32::MAX, closest_hit_shader: u32::MAX, any_hit_shader: u32::MAX, intersection_shader: 3 },
            ],
            max_ray_recursion_depth: 1,
            state_blob: vec![],
            robust_buffer_access: false,
        };
        let prep = PreparedRtPipeline::from_payload(&rt_req, &[rg, miss, ch, isect]).unwrap();
        let bin = prep.compile_variant(0, atrium_rdna4_compiler::RtSbtConfig::default()).unwrap();
        assert!(!bin.code.is_empty());
        let (handles, stride) = pack_rt_handles(55, &prep.group_handles, 0, 4).unwrap();
        assert_eq!(stride, 32);
        assert_eq!(handles.len(), 128);
    }

    #[test]
    fn security_regression_blit_clamps_dst_and_negative_src() {
        use super::super::direct_wave_a::{execute_blit_region_pixels, ImageBlitRegion};
        // 4x4 RGBA8 source
        let mut src = vec![0u8; 4 * 4 * 4];
        src[0..4].copy_from_slice(&[10, 20, 30, 40]);
        src[15 * 4..15 * 4 + 4].copy_from_slice(&[1, 2, 3, 4]);

        // Hostile dst_bounds [0, 0, i32::MAX, i32::MAX] must clamp to dst (4x4), never OOM.
        let huge_dst = ImageBlitRegion {
            src_bounds: [0, 0, 4, 4],
            dst_bounds: [0, 0, i32::MAX, i32::MAX],
            ..Default::default()
        };
        let (dx0, dy0, dw, dh, out) =
            execute_blit_region_pixels(&src, 4, 4, 4, 4, 4, &huge_dst)
                .unwrap()
                .unwrap();
        assert_eq!((dx0, dy0, dw, dh, out.len()), (0, 0, 4, 4, 64));

        // Negative src_bounds [-10, -10, -5, -5] must clamp to 0 (not wrap to u32::MAX -> sw).
        let neg_src = ImageBlitRegion {
            src_bounds: [-10, -10, -5, -5],
            dst_bounds: [0, 0, 2, 2],
            ..Default::default()
        };
        let (_, _, _, _, neg_out) =
            execute_blit_region_pixels(&src, 4, 4, 4, 4, 4, &neg_src)
                .unwrap()
                .unwrap();
        assert_eq!(&neg_out[0..4], &[10, 20, 30, 40]);
        assert_eq!(&neg_out[12..16], &[10, 20, 30, 40]);
    }

    #[test]
    fn security_regression_depth_stencil_excluded_from_fast_graphics() {
        use super::super::direct_wave_a::{is_fast_graphics_target, vk_format_to_image_kind};
        let d32 = vk_format_to_image_kind(126).unwrap();
        let rgba8 = vk_format_to_image_kind(37).unwrap();
        let bgra8 = vk_format_to_image_kind(44).unwrap();
        assert!(!is_fast_graphics_target(d32, 128, 256, 1));
        assert!(!is_fast_graphics_target(d32, 256, 256, 1));
        assert!(!is_fast_graphics_target(bgra8, 256, 256, 1));
        assert!(!is_fast_graphics_target(rgba8, 512, 256, 1));
        assert!(!is_fast_graphics_target(rgba8, 256, 256, 4));
        assert!(is_fast_graphics_target(rgba8, 256, 256, 1));
    }

    #[test]
    fn security_regression_as_build_validates_max_vertex_mode_kind_index_type_and_sparse() {
        use super::super::direct_wave_a::build_as_from_entry;
        use aqueduct_gpu::frame::{BuildAsEntry, BuildAsGeometry, BuildAsRangeInfo};
        use aqueduct_gpu::payloads::AccelerationStructureKind;

        let vb_va = 0x1_0000_0000u64;
        let ib_va = 0x2_0000_0000u64;
        let blas_va = 0x3_0000_0000u64;
        let base_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::BottomLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 1,
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 0,
                flags: 1,
                vertex_format: 106,
                stride_or_array_of_pointers: 12,
                max_vertex: 2,
                data_address: vb_va,
                index_type: 1, // UINT32
                index_address: ib_va,
                transform_address: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };

        // 1. mode != 0 rejected
        let mut bad_mode = base_entry.clone();
        bad_mode.mode = 1;
        assert!(build_as_from_entry(
            &bad_mode,
            AccelerationStructureKind::BottomLevel,
            blas_va,
            16384,
            |_, _| Ok(vec![0; 12]),
            |_| None,
        )
        .is_err());

        // 2. as_kind mismatch rejected
        assert!(build_as_from_entry(
            &base_entry,
            AccelerationStructureKind::TopLevel,
            blas_va,
            16384,
            |_, _| Ok(vec![0; 12]),
            |_| None,
        )
        .is_err());

        // 3. unknown index_type rejected
        let mut bad_it = base_entry.clone();
        bad_it.geometries[0].index_type = 99;
        assert!(build_as_from_entry(
            &bad_it,
            AccelerationStructureKind::BottomLevel,
            blas_va,
            16384,
            |_, _| Ok(vec![0; 12]),
            |_| None,
        )
        .is_err());

        // 4. idx > max_vertex rejected & first_vertex overflow rejected
        let oob_ib: Vec<u8> = [0u32, 1, 3].into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(build_as_from_entry(
            &base_entry,
            AccelerationStructureKind::BottomLevel,
            blas_va,
            16384,
            |va, _| {
                if va == ib_va { Ok(oob_ib.clone()) } else { Ok(vec![0; 36]) }
            },
            |_| None,
        )
        .is_err());

        let mut ovf_entry = base_entry.clone();
        ovf_entry.ranges[0].first_vertex = u32::MAX;
        let small_ib: Vec<u8> = [0u32, 1, 2].into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(build_as_from_entry(
            &ovf_entry,
            AccelerationStructureKind::BottomLevel,
            blas_va,
            16384,
            |va, _| {
                if va == ib_va { Ok(small_ib.clone()) } else { Ok(vec![0; 36]) }
            },
            |_| None,
        )
        .is_err());

        // 5. Sparse index (e.g. 100_000_000 with max_vertex=100_000_000) only reads 12B per unique vertex, NOT 1.2 GiB!
        let mut sparse = base_entry;
        sparse.geometries[0].max_vertex = 100_000_000;
        let sparse_ib: Vec<u8> = [0u32, 1, 100_000_000]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let max_read = std::cell::Cell::new(0u64);
        let built = build_as_from_entry(
            &sparse,
            AccelerationStructureKind::BottomLevel,
            blas_va,
            16384,
            |va, len| {
                max_read.set(max_read.get().max(len));
                if va == ib_va {
                    Ok(sparse_ib.clone())
                } else if va == vb_va {
                    Ok([0.0f32, 0.0, 0.0].into_iter().flat_map(f32::to_le_bytes).collect())
                } else if va == vb_va + 12 {
                    Ok([1.0f32, 0.0, 0.0].into_iter().flat_map(f32::to_le_bytes).collect())
                } else if va == vb_va + 100_000_000 * 12 {
                    Ok([0.0f32, 1.0, 0.0].into_iter().flat_map(f32::to_le_bytes).collect())
                } else {
                    Err(format!("unexpected sparse read {va:#x} len={len}"))
                }
            },
            |_| None,
        )
        .unwrap();
        assert!(!built.bytes.is_empty());
        assert_eq!(max_read.get(), 12);
    }

    #[test]
    fn security_regression_indirect_dispatch_sbt_and_silent_fallbacks() {
        use super::super::direct_wave_a::*;
        use aqueduct_gpu::payloads::{
            RtPipelineCreatePayload, RtShaderGroupDesc, RtShaderStageDesc, SamplerCreatePayload,
        };
        use aqueduct_gpu::{Tier2BlendState, Tier2PipelineStateBlob, Tier2PrimitiveTopology};
        use atrium_rdna4_compiler::{vertex_fetch, Binary};
        use rspirv::binary::Assemble;
        use rspirv::dr::Builder;
        use rspirv::spirv::{AddressingModel, Capability, ExecutionModel, MemoryModel, Word};

        // Indirect stride == 0 with draw_count > 1 must fail.
        assert!(validate_indirect_draw_params(0, 2, 0, 16, 4096, "DrawIndirect").is_err());
        assert!(validate_indirect_draw_params(2, 1, 16, 16, 4096, "DrawIndirect").is_err());
        assert!(validate_indirect_draw_params(0, 70_000, 16, 16, u64::MAX, "DrawIndirect").is_err());
        assert!(validate_indirect_draw_params(0, 1, 0, 16, 16, "DrawIndirect").is_ok());

        // Dispatch bounds
        assert!(validate_dispatch_groups([65_536, 1, 1], "Dispatch").is_err());
        assert!(validate_dispatch_groups([65_535, 65_535, 1], "Dispatch").is_err());
        assert!(validate_dispatch_groups([64, 64, 1], "Dispatch").is_ok());

        // SBT validation
        assert!(validate_sbt_region("Miss", 0, 32, 32).is_err());
        assert_eq!(validate_sbt_region("Miss", 0x1000, 0, 32), Ok(true));
        assert!(validate_sbt_region("Miss", 0x1000, 2, 32).is_err());
        assert!(validate_sbt_region("Miss", 0x1000, 64, 32).is_err());
        assert!(validate_sbt_region("Miss", 0x1000, 0, 2).is_err());
        assert!(validate_sbt_region("Miss", 0x1002, 32, 32).is_err());
        assert_eq!(validate_sbt_region("Miss", 0x1000, 32, 0), Ok(false));
        assert_eq!(validate_sbt_region("Miss", 0, 0, 0), Ok(false));

        // Wave 29: multi-record Callable SBT normalization when size == handle_size (< stride).
        let eff = super::super::direct_wave_a::effective_callable_sbt_size(
            0x2000,
            64,
            32,
            32,
            Some(0x2080),
            1024 * 1024,
        );
        assert_eq!(eff, 128);
        assert_eq!(validate_sbt_region("Callable", 0x2000, 64, eff), Ok(true));
        let undersized = super::super::direct_wave_a::effective_callable_sbt_size(
            0x2000,
            64,
            32,
            32,
            Some(0x2020),
            1024 * 1024,
        );
        assert_eq!(undersized, 32);
        assert!(validate_sbt_region("Callable", 0x2000, 64, undersized).is_err());

        // Wave 35: single-record Miss/Hit/Callable SBT normalization when size >= handle_size (< stride).
        use super::super::direct_wave_a::normalize_single_record_sbt_region;
        assert_eq!(
            normalize_single_record_sbt_region(0x2000, 64, 32, 32, Some(0x2040)),
            (64, 64)
        );
        assert_eq!(validate_sbt_region("Miss", 0x2000, 64, 64), Ok(true));
        assert_eq!(
            normalize_single_record_sbt_region(0x2000, 64, 32, 32, Some(0x2020)),
            (0, 32)
        );
        assert_eq!(validate_sbt_region("Miss", 0x2000, 0, 32), Ok(true));
        assert_eq!(
            normalize_single_record_sbt_region(0x2000, 64, 16, 32, Some(0x2040)),
            (64, 16)
        );
        assert!(validate_sbt_region("Miss", 0x2000, 64, 16).is_err());
        assert_eq!(
            normalize_single_record_sbt_region(0x2000, 64, 32, 32, None),
            (64, 32)
        );
        assert!(validate_sbt_region("Miss", 0x2000, 64, 32).is_err());

        // Sampler rejects unknown filter, address, mip, anisotropy > 1, compare_enable != 0
        let base_samp = SamplerCreatePayload {
            sampler_id: ResourceId(1),
            min_filter: 0,
            mag_filter: 0,
            mip_filter: 0,
            address_modes: [2, 2, 2],
            max_anisotropy: 1.0,
            min_lod: 0.0,
            max_lod: 1.0,
            compare_enable: 0,
            compare_op: 0,
            lod_bias: 0.0,
            border_color: 0,
            unnormalized_coords: 0,
            non_seamless_cube_map: false,
        };
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { min_filter: 9, ..base_samp.clone() }).is_err());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { address_modes: [9, 0, 0], ..base_samp.clone() }).is_err());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { mip_filter: 9, ..base_samp.clone() }).is_err());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { compare_enable: 1, compare_op: 3, ..base_samp.clone() }).is_ok());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { compare_enable: 1, compare_op: 9, ..base_samp.clone() }).is_err());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { max_anisotropy: 4.0, ..base_samp.clone() }).is_ok());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { max_anisotropy: 17.0, ..base_samp.clone() }).is_err());
        // Infinite LOD bounds are legal and clamp; NaN is refused.
        assert_eq!(
            build_sampler_desc_from_payload(&SamplerCreatePayload { min_lod: f32::NEG_INFINITY, max_lod: f32::INFINITY, ..base_samp.clone() }),
            build_sampler_desc_from_payload(&SamplerCreatePayload { min_lod: 0.0, max_lod: 17.0, ..base_samp.clone() }),
        );
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { min_lod: 0.0, max_lod: f32::INFINITY, ..base_samp.clone() }).is_ok());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { min_lod: f32::NAN, ..base_samp.clone() }).is_err());
        assert!(build_sampler_desc_from_payload(&SamplerCreatePayload { max_lod: f32::NAN, ..base_samp.clone() }).is_err());
        let white_border = build_sampler_desc_from_payload(&SamplerCreatePayload {
            address_modes: [3, 3, 3],
            border_color: 5,
            ..base_samp
        })
        .unwrap();
        assert_eq!(white_border[0] & 0x1ff, 6 | (6 << 3) | (6 << 6));
        assert_eq!(white_border[3] >> 30, 2);

        // Blit rejects unknown filter, mip != 0, layer != 1
        let mut blit = vec![0u8; 24 + 80];
        blit[16..20].copy_from_slice(&2u32.to_le_bytes()); // bad filter
        blit[20..24].copy_from_slice(&1u32.to_le_bytes());
        assert!(parse_blit_regions(&blit).is_err());
        blit[16..20].copy_from_slice(&0u32.to_le_bytes()); // valid filter, but layer_count == 0
        assert!(parse_blit_regions(&blit).is_err());

        // CopyBufToImg / CopyImgToBuf preserves aspect_mask (e.g. STENCIL_BIT = 4).
        let mut cpy = vec![0u8; 16 + 56];
        cpy[0..4].copy_from_slice(&1u32.to_le_bytes());
        cpy[4..8].copy_from_slice(&2u32.to_le_bytes());
        cpy[12..16].copy_from_slice(&1u32.to_le_bytes());
        cpy[16 + 16..16 + 20].copy_from_slice(&4u32.to_le_bytes()); // STENCIL
        cpy[16 + 28..16 + 32].copy_from_slice(&1u32.to_le_bytes()); // layer_count = 1
        cpy[16 + 44..16 + 48].copy_from_slice(&16u32.to_le_bytes()); // extent_w
        cpy[16 + 48..16 + 52].copy_from_slice(&16u32.to_le_bytes()); // extent_h
        cpy[16 + 52..16 + 56].copy_from_slice(&1u32.to_le_bytes()); // extent_d
        let (_, _, parsed_cpy) = parse_buf_img_copy_regions(&cpy, "CopyImgToBuf").unwrap();
        assert_eq!(parsed_cpy[0].aspect_mask, 4);

        // Missing SPIR-V entry point & mismatched RT stage rejected
        let spv_rg = {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.capability(Capability::RayTracingKHR);
            b.extension("SPV_KHR_ray_tracing");
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void_ty = b.type_void();
            let fn_ty = b.type_function(void_ty, vec![]);
            let f = b.begin_function(void_ty, None, rspirv::spirv::FunctionControl::NONE, fn_ty).unwrap();
            let _ = b.begin_block(None).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::RayGenerationKHR, f, "main", &[] as &[Word]);
            b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        assert!(compile_spirv_stage_to_gir(&spv_rg, "nonexistent_ep", &[]).is_err());
        let bad_stage_req = RtPipelineCreatePayload {
            pipeline_id: ResourceId(1),
            flags: 0,
            stages: vec![RtShaderStageDesc {
                stage: 3, // claims Miss, but SPIR-V is RayGenerationKHR
                shader_id: ResourceId(2),
                entry_point: "main".into(),
                spec_overrides: vec![],
            }],
            groups: vec![RtShaderGroupDesc {
                group_type: 0,
                general_shader: 0,
                closest_hit_shader: u32::MAX,
                any_hit_shader: u32::MAX,
                intersection_shader: u32::MAX,
            }],
            max_ray_recursion_depth: 1,
            state_blob: vec![],
            robust_buffer_access: false,
        };
        assert!(PreparedRtPipeline::from_payload(&bad_stage_req, &[spv_rg]).is_err());

        // Compute pipeline compilation applies spec_overrides to BuiltIn WorkgroupSize.
        let spv_cs = {
            let mut b = rspirv::dr::Builder::new();
            b.capability(rspirv::spirv::Capability::Shader);
            b.memory_model(rspirv::spirv::AddressingModel::Logical, rspirv::spirv::MemoryModel::GLSL450);
            let void_ty = b.type_void();
            let u32_ty = b.type_int(32, 0);
            let v3_ty = b.type_vector(u32_ty, 3);
            let sx = b.spec_constant_bit32(u32_ty, 1);
            let sy = b.spec_constant_bit32(u32_ty, 1);
            let sz = b.spec_constant_bit32(u32_ty, 1);
            b.decorate(sx, rspirv::spirv::Decoration::SpecId, [rspirv::dr::Operand::LiteralBit32(0)]);
            b.decorate(sy, rspirv::spirv::Decoration::SpecId, [rspirv::dr::Operand::LiteralBit32(1)]);
            b.decorate(sz, rspirv::spirv::Decoration::SpecId, [rspirv::dr::Operand::LiteralBit32(2)]);
            let wg = b.spec_constant_composite(v3_ty, [sx, sy, sz]);
            b.decorate(wg, rspirv::spirv::Decoration::BuiltIn, [rspirv::dr::Operand::BuiltIn(rspirv::spirv::BuiltIn::WorkgroupSize)]);
            let fn_ty = b.type_function(void_ty, vec![]);
            let f = b.begin_function(void_ty, None, rspirv::spirv::FunctionControl::NONE, fn_ty).unwrap();
            let _ = b.begin_block(None).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(rspirv::spirv::ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
            b.execution_mode(f, rspirv::spirv::ExecutionMode::LocalSize, [1, 1, 1]);
            b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        let cs_func = compile_spirv_stage_to_gir(&spv_cs, "main", &[(0, 64), (1, 1), (2, 1)]).unwrap();
        let cs_bin = atrium_rdna4_compiler::compile(&cs_func).unwrap();
        assert_eq!(cs_bin.local_size, [64, 1, 1]);

        // > 4 blend attachments & TriangleFan rejected
        let dummy_vs = atrium_gir::Function {
            name: "vs".into(),
            stage: Stage::Vertex,
            local_size: [1, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let dummy_fs = atrium_gir::Function {
            name: "fs".into(),
            stage: Stage::Fragment,
            ..dummy_vs.clone()
        };
        let dummy_bin = Binary {
            code: vec![0xBF810000],
            abi: Abi::for_function(&dummy_fs),
            vgprs: 1,
            sgprs: 2,
            local_size: [1, 1, 1],
            lds_bytes: 0,
            scratch_dwords: 0,
            uses_barrier: false,
            wave64_safe: false,
            vs_params: vec![],
            ps_inputs: vec![],
            ps_input_ena: 0,
            exports: vec![],
            ps_primitive_id: false,
            gs_prim_export: false,
        };
        let mut bad_blend = Tier2PipelineStateBlob::default();
        bad_blend.blend = Some(Tier2BlendState::default());
        bad_blend.blend_extra = vec![Tier2BlendState::default(); 4]; // total = 5 > 4
        assert!(build_graphics_pipeline_state(0x1000, 0x2000, &dummy_bin, &dummy_bin, &dummy_fs, &bad_blend).is_err());

        let mut fan_topo = Tier2PipelineStateBlob::default();
        fan_topo.topology = Tier2PrimitiveTopology::TriangleFan;
        let fan_state = build_graphics_pipeline_state(0x1000, 0x2000, &dummy_bin, &dummy_bin, &dummy_fs, &fan_topo).unwrap();
        assert_eq!(fan_state.topology, atrium_rdna4_cmd::graphics::PrimitiveTopology::TriangleFan);

        // ClearAttachments negative rect clipping
        assert_eq!(clip_clear_rect(-3, -2, 5, 6, 10, 10), Some((0, 0, 2, 4)));
        assert_eq!(clip_clear_rect(-10, 0, 5, 5, 10, 10), None);

        // Draw vertex buffer bounds (stride == 0 OOB attr + per-instance OOB)
        let stride0_attr = vec![vertex_fetch::VertexAttribute {
            location: 0,
            binding: 0,
            format: vertex_fetch::FORMAT_R32G32B32_SFLOAT,
            offset: 16,
            stride: 0,
            per_instance: false,
            divisor: 1,
        }];
        let mut bound_vbs = HashMap::new();
        bound_vbs.insert(0u32, (0x1000_0000, 16u64)); // only 16 bytes, attr needs 16 + 12 = 28!
        assert!(validate_draw_vertex_bounds(
            &stride0_attr,
            &[0],
            &bound_vbs,
            0,
            3,
            0,
            1,
            false,
            0
        )
        .is_err());

        let inst_attr = vec![vertex_fetch::VertexAttribute {
            location: 0,
            binding: 0,
            format: vertex_fetch::FORMAT_R32G32B32_SFLOAT,
            offset: 0,
            stride: 16,
            per_instance: true,
            divisor: 1,
        }];
        assert!(validate_draw_vertex_bounds(
            &inst_attr,
            &[0],
            &bound_vbs,
            0,
            3,
            1,
            2,
            false,
            0
        )
        .is_err());
    }

    #[test]
    fn wave5b_formats_views_refit_and_prim_id_smoke() {
        use super::super::direct_wave_a::{
            build_as_from_entry, build_graphics_pipeline_state, build_sampler_desc_from_payload,
            build_vs_user_sgprs, compute_image_footprint, compute_image_layout,
            convert_vertex_attributes, image_subresource_offset, pack_full_descriptor_table,
            refit_as_from_entry, vk_format_to_image_kind, BlasLookupInfo, BoundDescriptors,
            ImageDescSource,
        };
        use aqueduct_gpu::frame::{BuildAsEntry, BuildAsGeometry, BuildAsRangeInfo};
        use aqueduct_gpu::payloads::{AccelerationStructureKind, SamplerCreatePayload};
        use aqueduct_gpu::{
            Tier2PipelineStateBlob, Tier2PolygonMode, Tier2PrimitiveTopology, Tier2RasterState,
            VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
        };
        use atrium_rdna4_cmd::descriptors::{
            ImageFormat, ImageUsage, ImageViewType, SW_MODE_64KB_2D, SW_MODE_LINEAR,
        };
        use atrium_rdna4_cmd::graphics::{
            ColorFormat, DepthStencilFormat, PolygonMode, PrimitiveTopology,
        };
        use atrium_rdna4_compiler::{compile, vertex_fetch, Abi, Options as CompilerOptions};

        // 1. Extended formats & sampled depth
        assert_eq!(vk_format_to_image_kind(9).unwrap().color_format(), Some(ColorFormat::R8Unorm));
        assert_eq!(vk_format_to_image_kind(16).unwrap().color_format(), Some(ColorFormat::Rg8Unorm));
        assert_eq!(vk_format_to_image_kind(50).unwrap().color_format(), Some(ColorFormat::Bgra8Srgb));
        assert_eq!(vk_format_to_image_kind(64).unwrap().color_format(), Some(ColorFormat::Rgb10A2Unorm));
        assert_eq!(vk_format_to_image_kind(124).unwrap().desc_format(), Some(ImageFormat::D16Unorm));
        assert_eq!(vk_format_to_image_kind(126).unwrap().desc_format(), Some(ImageFormat::D32Sfloat));

        // 1b. Depth/stencil footprint uses exact GFX12 SW_64KB_2D tile sizes.
        let d16_fp = compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: aqueduct_gpu::ResourceId(0),
            backing_region: aqueduct_gpu::ResourceId(1),
            region_offset: 0,
            format: 124, // D16_UNORM
            width: 32,
            height: 32,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x20,
        })
        .unwrap();
        assert_eq!(d16_fp.pitch_bytes, 256);
        assert_eq!(d16_fp.layout.total_bytes, 65_536);
        assert_eq!(d16_fp.alloc_bytes, 65_536);

        let d32_64_fp = compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: aqueduct_gpu::ResourceId(0),
            backing_region: aqueduct_gpu::ResourceId(1),
            region_offset: 0,
            format: 126, // D32_SFLOAT
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x20,
        })
        .unwrap();
        assert_eq!(d32_64_fp.layout.total_bytes, 65_536);
        assert_eq!(d32_64_fp.alloc_bytes, 65_536);

        let d32_256_fp = compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: aqueduct_gpu::ResourceId(0),
            backing_region: aqueduct_gpu::ResourceId(1),
            region_offset: 0,
            format: 126, // D32_SFLOAT
            width: 256,
            height: 256,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x20,
        })
        .unwrap();
        assert_eq!(d32_256_fp.layout.total_bytes, 262_144);
        assert_eq!(d32_256_fp.alloc_bytes, 262_144);

        let d32s8_fp = compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: aqueduct_gpu::ResourceId(0),
            backing_region: aqueduct_gpu::ResourceId(1),
            region_offset: 0,
            format: 130, // D32_SFLOAT_S8_UINT
            width: 32,
            height: 32,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x20,
        })
        .unwrap();
        assert_eq!(d32s8_fp.layout.total_bytes, 65_536);
        assert_eq!(d32s8_fp.alloc_bytes, 65_536);
        assert_eq!(DepthStencilFormat::sw_64kb_2d_stencil_bytes(32, 32), Some(65_536));

        // 2. Multi-mip + Cube layout matches GFX12 128B-row / 256B-slice reverse linear mip order
        let layout = compute_image_layout(16, 16, 4, 4, 6, 128).unwrap();
        assert_eq!(layout.mip_offsets, vec![3584, 1536, 512, 0]);
        let (off_l1_m1, pitch_m1, mw, mh) = image_subresource_offset(&layout, 1, 1, 6).unwrap();
        assert_eq!((mw, mh, pitch_m1), (8, 8, 128));
        assert_eq!(off_l1_m1, layout.one_layer_bytes + 1536);
        assert!(compute_image_layout(4096, 4096, 16, 1, 2, 4096 * 16).is_err());

        // 3. Sampler compare + anisotropy + Cube descriptor packing
        let mut bound = BoundDescriptors::default();
        bound.images.insert((0, 0), (1, ImageUsage::Sampled));
        bound.samplers.insert((0, 0), 2);
        let fs_func = atrium_gir::Function {
            name: "cube_fs".into(),
            stage: atrium_gir::Stage::Fragment,
            local_size: [1, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let mut abi = Abi::for_function(&fs_func);
        abi.images.push((0, 0));
        abi.samplers.push((0, 0));
        let table = pack_full_descriptor_table(
            &abi,
            &bound,
            |_| {
                Ok(ImageDescSource {
                    va: 0x1_0000_0000,
                    width: 16,
                    height: 16,
                    pitch_bytes: layout.mip_pitches[0],
                    format: ImageFormat::Rgba8Unorm,
                    view_type: ImageViewType::Cube,
                    base_level: 0,
                    last_level: 3,
                    mip_levels: 4,
                    array_layers: 6,
                    base_array_layer: 0,
                    byte_size: Some(layout.total_bytes),
                    allow_storage: false,
                    sw_mode: SW_MODE_LINEAR,
                    samples: 1,
                    dcc: false,
                    swizzle_override: None,
                    htile_va: None,
                })
            },
            |_| {
                build_sampler_desc_from_payload(&SamplerCreatePayload {
                    sampler_id: ResourceId(2),
                    min_filter: 1,
                    mag_filter: 1,
                    mip_filter: 1,
                    address_modes: [2, 2, 2],
                    max_anisotropy: 8.0,
                    min_lod: 0.0,
                    max_lod: 3.0,
                    compare_enable: 1,
                    compare_op: 1,
                    lod_bias: 0.0,
                    border_color: 0,
                    unnormalized_coords: 0,
                    non_seamless_cube_map: false,
                })
            },
            |_| Err("unused".into()),
        )
        .unwrap();
        assert!(!table.is_empty());

        // 3b. Sampled D32_SFLOAT uses SW_MODE_64KB_2D and SQ_IMG_RSRC_WORD4 = 0.
        let mut d32_bound = BoundDescriptors::default();
        d32_bound.images.insert((0, 0), (5, ImageUsage::Sampled));
        let mut d32_abi = Abi::for_function(&fs_func);
        d32_abi.images.push((0, 0));
        let d32_table = pack_full_descriptor_table(
            &d32_abi,
            &d32_bound,
            |_| {
                Ok(ImageDescSource {
                    va: 0x1_0000_0000,
                    width: 64,
                    height: 64,
                    pitch_bytes: 256,
                    format: ImageFormat::D32Sfloat,
                    view_type: ImageViewType::Tex2D,
                    base_level: 0,
                    last_level: 0,
                    mip_levels: 1,
                    array_layers: 1,
                    base_array_layer: 0,
                    byte_size: Some(65_536),
                    allow_storage: false,
                    sw_mode: SW_MODE_64KB_2D,
                    samples: 1,
                    dcc: false,
                    swizzle_override: None,
                    htile_va: None,
                })
            },
            |_| Err("unused".into()),
            |_| Err("unused".into()),
        )
        .unwrap();
        let img_w3 = u32::from_le_bytes(d32_table[12..16].try_into().unwrap());
        let img_w4 = u32::from_le_bytes(d32_table[16..20].try_into().unwrap());
        assert_eq!((img_w3 >> 20) & 0x1f, SW_MODE_64KB_2D);
        assert_eq!(img_w4, 0);

        // 4. PolygonMode + TriangleFan + A2B10G10R10_UNORM + PrimitiveId export
        let state = Tier2PipelineStateBlob {
            vertex_input: VertexInputState {
                bindings: vec![VertexBindingDesc {
                    binding: 0,
                    stride: 16,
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
                        format: VertexFormat::A2b10g10r10Unorm,
                        offset: 12,
                    },
                ],
            },
            topology: Tier2PrimitiveTopology::TriangleFan,
            raster: Some(Tier2RasterState {
                polygon_mode: Tier2PolygonMode::Line,
                ..Default::default()
            }),
            ..Default::default()
        };
        let attrs = convert_vertex_attributes(&state).unwrap();
        assert_eq!(attrs[1].format, vertex_fetch::FORMAT_A2B10G10R10_UNORM);
        let vs_spv = {
            use rspirv::dr::Builder;
            use rspirv::spirv::{BuiltIn, Capability, Decoration, ExecutionModel, MemoryModel, AddressingModel, StorageClass};
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v4_t = b.type_vector(f32_t, 4);
            let ptr_in = b.type_pointer(None, StorageClass::Input, v4_t);
            let ptr_out = b.type_pointer(None, StorageClass::Output, v4_t);
            let v_in = b.variable(ptr_in, None, StorageClass::Input, None);
            b.decorate(v_in, Decoration::Location, [0u32.into()]);
            let v_pos = b.variable(ptr_out, None, StorageClass::Output, None);
            b.decorate(v_pos, Decoration::BuiltIn, [(BuiltIn::Position as u32).into()]);
            let fn_t = b.type_function(void, []);
            let func = b.begin_function(void, None, rspirv::spirv::FunctionControl::NONE, fn_t).unwrap();
            let _ = b.begin_block(None).unwrap();
            let val = b.load(v4_t, None, v_in, None, []).unwrap();
            b.store(v_pos, val, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Vertex, func, "main", [v_in, v_pos]);
            let words = rspirv::binary::Assemble::assemble(&b.module());
            words.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        let spv_ir = atrium_spv_frontend::translate_with_options(
            &vs_spv,
            &atrium_spv_frontend::Options::default(),
        )
        .unwrap();
        let vs_func = atrium_gir::build::build(&spv_ir, 0).unwrap();
        let vs_bin = vertex_fetch::compile_with_prim_export(
            &vs_func,
            &attrs[..1],
            true,
            &CompilerOptions::default(),
        )
        .unwrap();
        assert!(vs_bin.gs_prim_export);
        assert_eq!(vs_bin.abi.attr_ring_sgprs(), 4);
        let sgprs = build_vs_user_sgprs(
            &vs_bin.abi,
            0x2000_0000,
            0,
            0,
            0,
            &HashMap::new(),
            None,
            None,
            Some(0x3000_0000),
        )
        .unwrap();
        assert!(sgprs.len() >= 8);
        let mut fs_bin = compile(&fs_func).unwrap();
        fs_bin.ps_primitive_id = true;
        let pipe_state =
            build_graphics_pipeline_state(0x1000, 0x2000, &vs_bin, &fs_bin, &fs_func, &state)
                .unwrap();
        assert!(pipe_state.ps_primitive_id);
        assert_eq!(pipe_state.topology, PrimitiveTopology::TriangleFan);
        assert_eq!(pipe_state.rasterizer.polygon_mode, PolygonMode::Line);

        // 5. BLAS + TLAS MODE_UPDATE_KHR in-place refit
        let mut vb_bytes = Vec::new();
        for f in [0.0f32, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 1.0, 1.0] {
            vb_bytes.extend_from_slice(&f.to_le_bytes());
        }
        let vb_va = 0x1_0000_0000u64;
        let blas_va = 0x2_0000_0000u64;
        let mut blas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::BottomLevel as u32,
            flags: 0x04,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 10,
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 0,
                flags: 1,
                vertex_format: 106,
                stride_or_array_of_pointers: 12,
                max_vertex: 2,
                data_address: vb_va,
                index_type: u32::MAX,
                index_address: 0,
                transform_address: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };
        let mut blas = build_as_from_entry(
            &blas_entry,
            AccelerationStructureKind::BottomLevel,
            blas_va,
            16384,
            |va, len| {
                let o = (va - vb_va) as usize;
                Ok(vb_bytes[o..o + len as usize].to_vec())
            },
            |_| None,
        )
        .unwrap();

        // Refit BLAS with shifted triangle vertices (+0.5 on X)
        vb_bytes[0..4].copy_from_slice(&0.5f32.to_le_bytes());
        vb_bytes[12..16].copy_from_slice(&1.5f32.to_le_bytes());
        vb_bytes[24..28].copy_from_slice(&0.5f32.to_le_bytes());
        blas_entry.mode = 1;
        blas_entry.src_as_id = 10;
        let refit_blas_hdr = refit_as_from_entry(
            &blas_entry,
            AccelerationStructureKind::BottomLevel,
            &mut blas.bytes,
            |va, len| {
                let o = (va - vb_va) as usize;
                Ok(vb_bytes[o..o + len as usize].to_vec())
            },
            |_| None,
        )
        .unwrap();
        assert!((refit_blas_hdr.aabb_min[0] - 0.5).abs() < 1e-5);

        // Build TLAS then refit TLAS with translated instance
        let mut inst_bytes = [0u8; 64];
        for (i, val) in [1.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0]
            .iter()
            .enumerate()
        {
            inst_bytes[i * 4..i * 4 + 4].copy_from_slice(&val.to_le_bytes());
        }
        inst_bytes[48..52].copy_from_slice(&(0xffu32 << 24).to_le_bytes());
        inst_bytes[56..64].copy_from_slice(&blas_va.to_le_bytes());
        let inst_va = 0x1_0010_0000u64;
        let tlas_va = 0x3_0000_0000u64;
        let mut tlas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::TopLevel as u32,
            flags: 0x04,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 20,
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 2,
                flags: 0,
                vertex_format: 0,
                stride_or_array_of_pointers: 0,
                max_vertex: 0,
                data_address: inst_va,
                index_type: 0,
                index_address: 0,
                transform_address: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };
        let lookup = |va: u64| {
            (va == blas_va).then_some(BlasLookupInfo {
                va: blas_va,
                root_node_ptr: refit_blas_hdr.root_node_ptr,
                aabb_min: refit_blas_hdr.aabb_min,
                aabb_max: refit_blas_hdr.aabb_max,
            })
        };
        let mut tlas = build_as_from_entry(
            &tlas_entry,
            AccelerationStructureKind::TopLevel,
            tlas_va,
            16384,
            |va, len| {
                let o = (va - inst_va) as usize;
                Ok(inst_bytes[o..o + len as usize].to_vec())
            },
            lookup,
        )
        .unwrap();
        // Translate instance X by +3.0 and update in-place
        inst_bytes[12..16].copy_from_slice(&3.0f32.to_le_bytes());
        tlas_entry.mode = 1;
        tlas_entry.src_as_id = 20;
        let refit_tlas_hdr = refit_as_from_entry(
            &tlas_entry,
            AccelerationStructureKind::TopLevel,
            &mut tlas.bytes,
            |va, len| {
                let o = (va - inst_va) as usize;
                Ok(inst_bytes[o..o + len as usize].to_vec())
            },
            lookup,
        )
        .unwrap();
        assert!((refit_tlas_hdr.aabb_min[0] - 3.5).abs() < 1e-4);

        // Wave 29: out-of-place TLAS update (src != dst) and header VA retargeting.
        tlas_entry.dst_as_id = 21;
        let out_of_place_dst_va = 0x4_0000_0000u64;
        let out_hdr = refit_as_from_entry(
            &tlas_entry,
            AccelerationStructureKind::TopLevel,
            &mut tlas.bytes,
            |va, len| {
                let o = (va - inst_va) as usize;
                Ok(inst_bytes[o..o + len as usize].to_vec())
            },
            lookup,
        )
        .unwrap();
        assert_eq!(out_hdr.self_va, tlas_va);
        let retargeted = super::super::direct_wave_a::retarget_bvh_header_va(
            &mut tlas.bytes,
            out_of_place_dst_va,
        )
        .unwrap();
        assert_eq!(retargeted.self_va, out_of_place_dst_va);

        // Wave 29: AS compacted size query resolution reads 8-byte u64 slots.
        let as_qbytes = (tlas.bytes.len() as u64).to_le_bytes();
        let (ready, vals, avail) = super::super::direct_wave_a::resolve_query_results(
            aqueduct_gpu::payloads::QueryType::AccelerationStructureCompactedSize,
            &as_qbytes,
            &[true],
            0,
            1,
        )
        .unwrap();
        assert!(ready);
        assert_eq!(vals, vec![tlas.bytes.len() as u64]);
        assert_eq!(avail, vec![1]);
    }

    #[test]
    fn wave29_inactive_triangles_and_instances_build_empty_bvh() {
        use super::super::direct_wave_a::build_as_from_entry;
        use aqueduct_gpu::{
            frame::{BuildAsEntry, BuildAsGeometry, BuildAsRangeInfo},
            payloads::AccelerationStructureKind,
        };
        use atrium_rdna4_rt::INVALID_NODE;

        let vb_va = 0x1_0000_0000u64;
        let nan_x = f32::from_bits(0x7fff_ffff);
        let vtx = [nan_x, 0.0f32, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let vb_bytes: Vec<u8> = vtx.iter().flat_map(|f| f.to_le_bytes()).collect();
        let blas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::BottomLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 1,
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 0,
                flags: 1,
                vertex_format: 106,
                stride_or_array_of_pointers: 12,
                max_vertex: 2,
                data_address: vb_va,
                index_type: u32::MAX,
                index_address: 0,
                transform_address: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };
        let empty_blas = build_as_from_entry(
            &blas_entry,
            AccelerationStructureKind::BottomLevel,
            0x2_0000_0000,
            4096,
            |va, len| {
                let o = (va - vb_va) as usize;
                Ok(vb_bytes[o..o + len as usize].to_vec())
            },
            |_| None,
        )
        .unwrap();
        assert_eq!(empty_blas.root_node_ptr, INVALID_NODE);

        let inst_va = 0x1_0010_0000u64;
        let inst_bytes = [0u8; 64]; // blas_va == 0, mask == 0 => inactive instance
        let tlas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::TopLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 2,
            scratch_address: 0,
            geometries: vec![BuildAsGeometry {
                geometry_type: 2,
                flags: 0,
                vertex_format: 0,
                stride_or_array_of_pointers: 0,
                max_vertex: 0,
                data_address: inst_va,
                index_type: 0,
                index_address: 0,
                transform_address: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };
        let empty_tlas = build_as_from_entry(
            &tlas_entry,
            AccelerationStructureKind::TopLevel,
            0x3_0000_0000,
            4096,
            |va, len| {
                let o = (va - inst_va) as usize;
                Ok(inst_bytes[o..o + len as usize].to_vec())
            },
            |_| None,
        )
        .unwrap();
        assert_eq!(empty_tlas.root_node_ptr, INVALID_NODE);
    }

    #[test]
    fn wave5_security_view_layer_clamp_and_copy_image_atomic_prevalidation() {
        use super::super::direct_wave_a::{
            compute_image_layout, resolve_view_array_slice, validate_copy_image_regions,
        };
        use aqueduct_gpu::frame::{CopyImageCmd, ImageCopyRegion, ImageSubresourceLayers};
        use aqueduct_gpu::payloads::WireImageViewType;
        use atrium_rdna4_cmd::descriptors::{
            build_image_descriptor, ImageDescParams, ImageFormat, ImageUsage, ImageViewType,
        };

        // 1. LOW-1: Tex2DArray and Cube sub-range views rebase VA and clamp array_layers to layer_count.
        let layout = compute_image_layout(16, 16, 4, 2, 10, 256).unwrap();
        let base_va = 0x1_0000_0000u64;
        let (arr_va, arr_ty, arr_layers, arr_base, arr_sz) =
            resolve_view_array_slice(base_va, layout.one_layer_bytes, WireImageViewType::Tex2DArray, 2, 3, 1)
                .unwrap();
        assert_eq!(arr_ty, ImageViewType::Tex2DArray);
        assert_eq!(arr_va, base_va + 2 * layout.one_layer_bytes);
        assert_eq!(arr_layers, 3);
        assert_eq!(arr_base, 0);
        assert_eq!(arr_sz, 3 * layout.one_layer_bytes);
        let desc_arr = build_image_descriptor(&ImageDescParams {
            va: arr_va,
            width: 16,
            height: 16,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: layout.mip_pitches[0],
            usage: ImageUsage::Sampled,
            view_type: arr_ty,
            base_level: 0,
            last_level: 1,
            mip_levels: 2,
            array_layers: arr_layers,
            base_array_layer: arr_base,
            byte_size: Some(arr_sz),
            sw_mode: atrium_rdna4_cmd::descriptors::SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        })
        .unwrap();
        // SQ_IMG_RSRC_WORD4: DEPTH = layer_count - 1 = 2, BASE_ARRAY = 0
        assert_eq!(desc_arr[4] & 0x3fff, 2);
        assert_eq!((desc_arr[4] >> 16) & 0x3fff, 0);

        // Cube view starting at base_array_layer = 1 on a 10-layer backing image works and clamps to 6 layers.
        let (cube_va, cube_ty, cube_layers, cube_base, cube_sz) =
            resolve_view_array_slice(base_va, layout.one_layer_bytes, WireImageViewType::Cube, 1, 6, 1)
                .unwrap();
        let (d3_va, d3_ty, d3_layers, d3_base, d3_sz) =
            resolve_view_array_slice(base_va, layout.one_layer_bytes, WireImageViewType::Tex3D, 0, 1, 4)
                .unwrap();
        assert_eq!(d3_ty, ImageViewType::Tex3D);
        assert_eq!(d3_va, base_va);
        assert_eq!(d3_layers, 4);
        assert_eq!(d3_base, 0);
        assert_eq!(d3_sz, 4 * layout.one_layer_bytes);
        assert_eq!(cube_ty, ImageViewType::Cube);
        assert_eq!(cube_va, base_va + layout.one_layer_bytes);
        assert_eq!(cube_layers, 6);
        assert_eq!(cube_base, 0);
        let desc_cube = build_image_descriptor(&ImageDescParams {
            va: cube_va,
            width: 16,
            height: 16,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: layout.mip_pitches[0],
            usage: ImageUsage::Sampled,
            view_type: cube_ty,
            base_level: 0,
            last_level: 1,
            mip_levels: 2,
            array_layers: cube_layers,
            base_array_layer: cube_base,
            byte_size: Some(cube_sz),
            sw_mode: atrium_rdna4_cmd::descriptors::SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        })
        .unwrap();
        assert_eq!(desc_cube[4] & 0x3fff, 5);
        assert_eq!((desc_cube[4] >> 16) & 0x3fff, 0);

        // 2. LOW-2: CopyImage pre-validation rejects batch atomically when second region is out of bounds.
        let img_layout = compute_image_layout(16, 16, 4, 1, 2, 256).unwrap();
        let valid_reg = ImageCopyRegion {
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
            extent: [8, 8, 1],
        };
        let bad_second_reg = ImageCopyRegion {
            dst_offset: [12, 0, 0],
            extent: [8, 8, 1], // 12 + 8 = 20 > 16
            ..valid_reg.clone()
        };
        let cmd = CopyImageCmd {
            src_image_id: 1,
            dst_image_id: 2,
            src_layout: 0,
            dst_layout: 0,
            regions: vec![valid_reg, bad_second_reg],
        };
        let err = validate_copy_image_regions(
            &cmd,
            4,
            (1, 1),
            1,
            2,
            1,
            &img_layout,
            4,
            (1, 1),
            1,
            2,
            1,
            &img_layout,
        )
        .unwrap_err();
        assert!(err.contains("extent out of bounds"));

        // 3. D32_SFLOAT_S8_UINT attachment view allowed vs descriptor lookup; 12B & 20B PipelineBarrier
        let d32s8 = super::super::direct_wave_a::vk_format_to_image_kind(130).unwrap();
        assert!(d32s8.desc_format().is_none() && d32s8.depth_format().is_some());
        assert!(words_exact::<3>(&[0u8; 12], "PipelineBarrier").is_ok());
        assert!(words_exact::<5>(&[0u8; 20], "PipelineBarrier").is_ok());
        assert!(words_exact::<5>(&[0u8; 8], "PipelineBarrier").is_err());
    }

    #[test]
    fn phase6b_descriptor_array_draw_index_blit_and_query_packing() {
        use super::super::direct_wave_a::{
            build_vs_user_sgprs, execute_blit_region_pixels_filtered,
            pack_full_descriptor_table_with_arrays, pack_query_result_entry, resolve_query_results,
            BoundDescriptors, DirectImageKind, ImageBlitRegion, MAX_DESCRIPTOR_ARRAY_SLOTS,
        };
        use aqueduct_gpu::frame::{
            DescriptorWrite, DESCRIPTOR_TYPE_SAMPLER, DESCRIPTOR_TYPE_SAMPLED_IMAGE,
            DESCRIPTOR_TYPE_STORAGE_BUFFER,
        };
        use aqueduct_gpu::payloads::QueryType;
        use atrium_gir::{DescriptorArrayDecl, DescriptorArrayKind, Stage};
        use atrium_rdna4_cmd::descriptors::{ImageFormat, ImageViewType, SW_MODE_LINEAR};
        use atrium_rdna4_cmd::graphics::{ColorFormat, OCCLUSION_SLOT_BYTES};
        use atrium_rdna4_compiler::Abi;

        // 1. Descriptor arrays: sparse partially-bound write, slab layout & 16B header.
        let mut bound = BoundDescriptors::default();
        let writes = vec![DescriptorWrite {
            binding: 1,
            descriptor_type: DESCRIPTOR_TYPE_STORAGE_BUFFER,
            buffer_id: 7,
            image_id: 0,
            sampler_id: 0,
            offset: 64,
            range: 128,
        }];
        bound
            .apply_array_write(0, 1, 2, &writes, |bid, off| {
                Ok((0x1_0000_0000 * u64::from(bid) + off, 4096))
            })
            .unwrap();
        assert_eq!(bound.total_array_entries, 3);
        let oob = bound.apply_array_write(
            0,
            1,
            MAX_DESCRIPTOR_ARRAY_SLOTS as u32,
            &writes,
            |_, _| Ok((0, 0)),
        );
        assert!(oob.is_err());
        let bad_type = bound.apply_array_write(
            0,
            2,
            0,
            &[DescriptorWrite {
                binding: 2,
                descriptor_type: DESCRIPTOR_TYPE_SAMPLER,
                buffer_id: 0,
                image_id: 0,
                sampler_id: 0,
                offset: 0,
                range: 0,
            }],
            |_, _| Ok((0, 0)),
        );
        assert!(bad_type.is_err());

        // Add sampled image array slot to verify 32B SQ_IMG_RSRC packing.
        bound
            .apply_array_write(
                0,
                3,
                0,
                &[DescriptorWrite {
                    binding: 3,
                    descriptor_type: DESCRIPTOR_TYPE_SAMPLED_IMAGE,
                    buffer_id: 0,
                    image_id: 11,
                    sampler_id: 0,
                    offset: 0,
                    range: 0,
                }],
                |_, _| Ok((0, 0)),
            )
            .unwrap();

        let f = atrium_gir::Function {
            name: "arr".into(),
            stage: Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![
                DescriptorArrayDecl {
                    set: 0,
                    binding: 1,
                    kind: DescriptorArrayKind::Buffer,
                    max_count: Some(8),
                },
                DescriptorArrayDecl {
                    set: 0,
                    binding: 3,
                    kind: DescriptorArrayKind::SampledImage,
                    max_count: None,
                },
            ],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let abi = Abi::for_function(&f);
        assert!(abi.descriptor_table);
        let mut slabs: Vec<Vec<u8>> = Vec::new();
        let table = pack_full_descriptor_table_with_arrays(
            &abi,
            &bound,
            |_img| {
                Ok(super::super::direct_wave_a::ImageDescSource {
                    va: 0x3_0000_0000,
                    width: 4,
                    height: 4,
                    pitch_bytes: 256,
                    format: ImageFormat::Rgba8Unorm,
                    view_type: ImageViewType::Tex2D,
                    base_level: 0,
                    last_level: 0,
                    mip_levels: 1,
                    array_layers: 1,
                    base_array_layer: 0,
                    byte_size: Some(4096),
                    allow_storage: false,
                    sw_mode: SW_MODE_LINEAR,
                    samples: 1,
                    dcc: false,
                    swizzle_override: None,
                    htile_va: None,
                })
            },
            |_| Ok([0; 4]),
            |_| unreachable!(),
            |slab| {
                let va = 0x5_0000_0000 + (slabs.len() as u64) * 0x10000;
                slabs.push(slab.to_vec());
                Ok(va)
            },
        )
        .unwrap();
        assert_eq!(table.len(), abi.desc_table_bytes() as usize);
        assert_eq!(slabs.len(), 2);
        assert_eq!(slabs[0].len(), 3 * 8);
        assert_eq!(u64::from_le_bytes(slabs[0][0..8].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(slabs[0][8..16].try_into().unwrap()), 0);
        assert_eq!(
            u64::from_le_bytes(slabs[0][16..24].try_into().unwrap()),
            0x7_0000_0000 + 64
        );
        assert_eq!(slabs[1].len(), 32);
        assert_ne!(slabs[1], vec![0u8; 32]);
        let hdr0 = abi.desc_array_offset(0) as usize;
        assert_eq!(u64::from_le_bytes(table[hdr0..hdr0 + 8].try_into().unwrap()), 0x5_0000_0000);
        assert_eq!(u32::from_le_bytes(table[hdr0 + 8..hdr0 + 12].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(table[hdr0 + 12..hdr0 + 16].try_into().unwrap()), 8);

        // 2. VS draw_index user SGPR slot immediately follows BaseInstance.
        let vs_func = atrium_gir::Function {
            name: "vs_drawid".into(),
            stage: Stage::Vertex,
            local_size: [1, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let mut vs_abi = Abi::for_function(&vs_func);
        vs_abi.draw_index = true;
        vs_abi.push = true;
        let sgprs = build_vs_user_sgprs(
            &vs_abi,
            0x1_0000_0000,
            5,
            9,
            0,
            &HashMap::new(),
            None,
            Some(0x2_0000_0000),
            None,
        )
        .unwrap();
        assert_eq!(sgprs[0], 5);
        assert_eq!(sgprs[1], 9);
        assert_eq!(sgprs[2], 0); // gl_DrawID initial slot
        assert_eq!(vs_abi.draw_index_sgpr().map(|s| s - vs_abi.user_base()), Some(2));

        // 3. Bilinear blit filter=1 averages 2x2 texels into 1x1 cleanly.
        let src_px = [
            0u8, 0, 0, 255, // (0,0)
            200, 0, 0, 255, // (1,0)
            0, 100, 0, 255, // (0,1)
            200, 100, 0, 255, // (1,1)
        ];
        let reg = ImageBlitRegion {
            src_mip: 0,
            src_base_layer: 0,
            src_layer_count: 1,
            src_bounds: [0, 0, 2, 2],
            dst_mip: 1,
            dst_base_layer: 0,
            dst_layer_count: 1,
            dst_bounds: [0, 0, 1, 1],
            src_z_bounds: [0, 1],
            dst_z_bounds: [0, 1],
        };
        let kind = DirectImageKind::Color {
            cb_format: ColorFormat::Rgba8Unorm,
            desc_format: ImageFormat::Rgba8Unorm,
            bpp: 4,
            is_srgb: false,
        };
        let (_, _, _, _, lin) = execute_blit_region_pixels_filtered(
            &src_px,
            2,
            2,
            1,
            1,
            4,
            &reg,
            Some(kind),
            Some(kind),
            1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(lin, vec![100, 50, 0, 255]);

        // 4. Query result resolution and packing (Timestamp + Occlusion + availability).
        let mut ts_raw = vec![0u8; 16];
        ts_raw[8..16].copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
        let (ready, vals, avails) =
            resolve_query_results(QueryType::Timestamp, &ts_raw, &[false, true], 0, 2).unwrap();
        assert!(!ready);
        assert_eq!(vals, vec![0, 0x1234_5678_9abc_def0]);
        assert_eq!(avails, vec![0, 1]);
        let packed = pack_query_result_entry(vals[1], avails[1], 1 | 4);
        assert_eq!(packed.len(), 16);
        assert_eq!(u64::from_le_bytes(packed[0..8].try_into().unwrap()), 0x1234_5678_9abc_def0);
        assert_eq!(u64::from_le_bytes(packed[8..16].try_into().unwrap()), 1);

        // Verify 4x4 2-mip linear image layout uses 128-byte GFX12 row pitch and 256-byte slice pitch per mip.
        let mip_layout = super::super::direct_wave_a::compute_image_layout(4, 4, 4, 2, 1, 128).unwrap();
        assert_eq!(mip_layout.mip_pitches, vec![128, 128]);
        assert_eq!(mip_layout.mip_offsets, vec![512, 0]);

        let mut occ_raw = vec![0u8; OCCLUSION_SLOT_BYTES as usize];
        occ_raw[0..8].copy_from_slice(&(10u64 | (1u64 << 63)).to_le_bytes());
        occ_raw[8..16].copy_from_slice(&(52u64 | (1u64 << 63)).to_le_bytes());
        let (occ_ready, occ_vals, occ_avail) =
            resolve_query_results(QueryType::Occlusion, &occ_raw, &[true], 0, 1).unwrap();
        assert!(occ_ready);
        assert_eq!(occ_vals, vec![42]);
        assert_eq!(occ_avail, vec![1]);
    }

    #[test]
    fn scalar_bind_descriptors_clears_stale_descriptor_array() {
        use super::super::direct_wave_a::{
            pack_full_descriptor_table_with_arrays, BoundDescriptors,
        };
        use aqueduct_gpu::frame::{DescriptorWrite, DESCRIPTOR_TYPE_STORAGE_BUFFER};
        use atrium_gir::{DescriptorArrayDecl, DescriptorArrayKind, Stage};
        use atrium_rdna4_compiler::Abi;

        let mut bound = BoundDescriptors::default();
        let arr_writes = vec![
            DescriptorWrite {
                binding: 1,
                descriptor_type: DESCRIPTOR_TYPE_STORAGE_BUFFER,
                buffer_id: 2,
                image_id: 0,
                sampler_id: 0,
                offset: 0,
                range: 64,
            },
            DescriptorWrite {
                binding: 1,
                descriptor_type: DESCRIPTOR_TYPE_STORAGE_BUFFER,
                buffer_id: 3,
                image_id: 0,
                sampler_id: 0,
                offset: 128,
                range: 64,
            },
        ];
        bound
            .apply_array_write(0, 1, 0, &arr_writes, |bid, off| {
                Ok((0x1_0000_0000 * u64::from(bid) + off, 4096))
            })
            .unwrap();
        assert_eq!(bound.descriptor_arrays.get(&(0, 1)).map(Vec::len), Some(2));
        assert_eq!(bound.total_array_entries, 2);

        // Draw 2 binds a single-element [0] scalar write at the same (set, binding).
        let scalar = DescriptorWrite {
            binding: 1,
            descriptor_type: DESCRIPTOR_TYPE_STORAGE_BUFFER,
            buffer_id: 9,
            image_id: 0,
            sampler_id: 0,
            offset: 256,
            range: 64,
        };
        bound
            .apply_write(0, &scalar, |bid, off| {
                Ok((0x1_0000_0000 * u64::from(bid) + off, 1024))
            })
            .unwrap();
        assert!(!bound.descriptor_arrays.contains_key(&(0, 1)));
        assert_eq!(bound.total_array_entries, 0);

        let f = atrium_gir::Function {
            name: "arr_override".into(),
            stage: Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![DescriptorArrayDecl {
                set: 0,
                binding: 1,
                kind: DescriptorArrayKind::Buffer,
                max_count: Some(4),
            }],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let abi = Abi::for_function(&f);
        let mut slabs: Vec<Vec<u8>> = Vec::new();
        let table = pack_full_descriptor_table_with_arrays(
            &abi,
            &bound,
            |_| unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
            |slab| {
                slabs.push(slab.to_vec());
                Ok(0x5_0000_0000)
            },
        )
        .unwrap();
        assert_eq!(slabs.len(), 1);
        assert_eq!(slabs[0].len(), 8);
        assert_eq!(
            u64::from_le_bytes(slabs[0][0..8].try_into().unwrap()),
            0x9_0000_0000 + 256
        );
        let hdr = abi.desc_array_offset(0) as usize;
        assert_eq!(u32::from_le_bytes(table[hdr + 8..hdr + 12].try_into().unwrap()), 1);
    }

    #[test]
    fn texel_buffer_scalar_and_array_pack_tex1d_rsrc() {
        use super::super::direct_wave_a::{
            pack_full_descriptor_table_with_arrays, BoundDescriptors,
        };
        use aqueduct_gpu::frame::{
            DescriptorWrite, DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER,
            DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER,
        };
        use atrium_gir::{DescriptorArrayDecl, DescriptorArrayKind, Stage};
        use atrium_rdna4_cmd::descriptors::SQ_RSRC_IMG_TYPE_1D;
        use atrium_rdna4_compiler::Abi;

        let mut bound = BoundDescriptors::default();
        let resolve = |bid: u32, off: u64| Ok((0x2_0000_0000 * u64::from(bid) + off, 4096 - off));

        // Scalar uniform texel buffer at (0, 0), VK_FORMAT_R32G32B32A32_SFLOAT = 109.
        bound
            .apply_write(
                0,
                &DescriptorWrite::uniform_texel_buffer(0, 1, 109, 256, 256),
                resolve,
            )
            .unwrap();
        // Array storage texel buffer at (0, 1)[0], VK_FORMAT_R8G8B8A8_UNORM = 37.
        bound
            .apply_array_write(
                0,
                1,
                0,
                &[DescriptorWrite::storage_texel_buffer(1, 2, 37, 0, 64)],
                resolve,
            )
            .unwrap();

        let f = atrium_gir::Function {
            name: "tb".into(),
            stage: Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![DescriptorArrayDecl {
                set: 0,
                binding: 1,
                kind: DescriptorArrayKind::StorageImage,
                max_count: Some(2),
            }],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let mut abi = Abi::for_function(&f);
        abi.images = vec![(0, 0)];
        let mut slabs = Vec::new();
        let table = pack_full_descriptor_table_with_arrays(
            &abi,
            &bound,
            |_| unreachable!("scalar texel buffer must not consult targets"),
            |_| unreachable!(),
            |_| unreachable!(),
            |slab| {
                slabs.push(slab.to_vec());
                Ok(0x9_0000_0000)
            },
        )
        .unwrap();
        assert_eq!(slabs.len(), 1);
        assert_eq!(slabs[0].len(), 32);

        let img_off = abi.desc_image_offset(0) as usize;
        let w3_scalar = u32::from_le_bytes(table[img_off + 12..img_off + 16].try_into().unwrap());
        let w4_scalar = u32::from_le_bytes(table[img_off + 16..img_off + 20].try_into().unwrap());
        assert_eq!(w3_scalar >> 28, SQ_RSRC_IMG_TYPE_1D);
        assert_eq!(w4_scalar, 0);

        let w3_arr = u32::from_le_bytes(slabs[0][12..16].try_into().unwrap());
        let w4_arr = u32::from_le_bytes(slabs[0][16..20].try_into().unwrap());
        assert_eq!(w3_arr >> 28, SQ_RSRC_IMG_TYPE_1D);
        assert_eq!(w4_arr, 0);

        // Uniform texel buffer must be rejected if bound into a StorageImage array slot.
        let mut bad = BoundDescriptors::default();
        bad.apply_array_write(
            0,
            1,
            0,
            &[DescriptorWrite {
                binding: 1,
                descriptor_type: DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER,
                buffer_id: 1,
                image_id: 109,
                sampler_id: 0,
                offset: 0,
                range: 64,
            }],
            resolve,
        )
        .unwrap();
        assert!(
            pack_full_descriptor_table_with_arrays(
                &abi,
                &bad,
                |_| unreachable!(),
                |_| unreachable!(),
                |_| unreachable!(),
                |_| Ok(0x9_0000_0000),
            )
            .is_err()
        );
        let _ = DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER;
    }

    #[test]
    fn pending_query_writes_commit_only_after_submit_succeeds() {
        use aqueduct_gpu::{EndQueryCmd, ResetQueryPoolCmd, WriteTimestampCmd};

        fn simulate_frame(
            commands: &[u8],
            written: &mut [bool],
            submit_succeeds: bool,
        ) -> Result<(), String> {
            let pool_id = ResourceId(1);
            let mut dec = FrameDecoder::new(commands);
            let mut pending_compute = PendingQueryWrites::default();
            let mut pending_gfx = PendingQueryWrites::default();
            let mut active_rp = false;

            while let Some((op, body)) = dec.next().map_err(|e| e.to_string())? {
                match op {
                    FrameOp::BeginRenderPass => {
                        if !submit_succeeds {
                            return Err("injected compute submit failure".into());
                        }
                        pending_compute.commit(|pid, q| {
                            if pid == pool_id {
                                written[q as usize] = true;
                            }
                        });
                        active_rp = true;
                    }
                    FrameOp::WriteTimestamp => {
                        let cmd = WriteTimestampCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        if active_rp {
                            pending_gfx.push(ResourceId(cmd.pool_id), cmd.query);
                        } else {
                            pending_compute.push(ResourceId(cmd.pool_id), cmd.query);
                        }
                    }
                    FrameOp::EndQuery => {
                        let cmd = EndQueryCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        if !active_rp {
                            return Err("EndQuery outside render pass".into());
                        }
                        pending_gfx.push(ResourceId(cmd.pool_id), cmd.query);
                    }
                    FrameOp::ResetQueryPool => {
                        let cmd = ResetQueryPoolCmd::from_bytes(body).map_err(|e| e.to_string())?;
                        pending_compute.remove_range(
                            ResourceId(cmd.pool_id),
                            cmd.first_query,
                            cmd.query_count,
                        );
                        let end = (cmd.first_query + cmd.query_count) as usize;
                        written[cmd.first_query as usize..end].fill(false);
                    }
                    FrameOp::EndRenderPass => {
                        if !active_rp {
                            return Err("EndRenderPass without active pass".into());
                        }
                        if !submit_succeeds {
                            return Err("injected gfx submit failure".into());
                        }
                        pending_gfx.commit(|pid, q| {
                            if pid == pool_id {
                                written[q as usize] = true;
                            }
                        });
                        active_rp = false;
                    }
                    _ => return Err("unexpected op".into()),
                }
            }
            if active_rp {
                return Err("frame ended without closing active render pass".into());
            }
            if !submit_succeeds {
                return Err("injected final compute submit failure".into());
            }
            pending_compute.commit(|pid, q| {
                if pid == pool_id {
                    written[q as usize] = true;
                }
            });
            Ok(())
        }

        // 1. Failed submit leaves qp.written = false for compute WriteTimestamp.
        let mut fb_fail_compute = FrameBuilder::new(256);
        fb_fail_compute
            .push_write_timestamp(WriteTimestampCmd {
                pool_id: 1,
                query: 0,
                stage: 1,
            })
            .unwrap();
        let mut written = [false; 4];
        assert!(simulate_frame(fb_fail_compute.as_bytes(), &mut written, false).is_err());
        assert_eq!(written, [false; 4]);

        // 2. Unclosed render pass leaves qp.written = false even if submit would succeed.
        let mut fb_unclosed = FrameBuilder::new(256);
        fb_unclosed.push(FrameOp::BeginRenderPass, &[0u8; 8]).unwrap();
        fb_unclosed
            .push_end_query(EndQueryCmd {
                pool_id: 1,
                query: 1,
            })
            .unwrap();
        assert!(simulate_frame(fb_unclosed.as_bytes(), &mut written, true).is_err());
        assert_eq!(written, [false; 4]);

        // 3. ResetQueryPool removes pending queries in range before commit; remaining commit on success.
        let mut fb_reset = FrameBuilder::new(256);
        fb_reset
            .push_write_timestamp(WriteTimestampCmd {
                pool_id: 1,
                query: 0,
                stage: 1,
            })
            .unwrap();
        fb_reset
            .push_write_timestamp(WriteTimestampCmd {
                pool_id: 1,
                query: 2,
                stage: 1,
            })
            .unwrap();
        fb_reset
            .push_reset_query_pool(ResetQueryPoolCmd {
                pool_id: 1,
                first_query: 0,
                query_count: 1,
            })
            .unwrap();
        assert!(simulate_frame(fb_reset.as_bytes(), &mut written, true).is_ok());
        assert_eq!(written, [false, false, true, false]);
    }

    #[test]
    fn cross_format_bilinear_blit_rgba8_to_bgra8_swaps_and_interpolates() {
        use super::super::direct_wave_a::{
            execute_blit_region_pixels_filtered, DirectImageKind, ImageBlitRegion,
        };
        use atrium_rdna4_cmd::descriptors::ImageFormat;
        use atrium_rdna4_cmd::graphics::ColorFormat;

        // 2x2 RGBA8 source: R averages to 150, G to 150, B to 60, A to 255.
        let src_rgba = [
            200u8, 100, 40, 255, // (0,0)
            100, 100, 40, 255, // (1,0)
            200, 200, 80, 255, // (0,1)
            100, 200, 80, 255, // (1,1)
        ];
        let reg = ImageBlitRegion {
            src_mip: 0,
            src_base_layer: 0,
            src_layer_count: 1,
            src_bounds: [0, 0, 2, 2],
            dst_mip: 0,
            dst_base_layer: 0,
            dst_layer_count: 1,
            dst_bounds: [0, 0, 1, 1],
            src_z_bounds: [0, 1],
            dst_z_bounds: [0, 1],
        };
        let rgba8 = DirectImageKind::Color {
            cb_format: ColorFormat::Rgba8Unorm,
            desc_format: ImageFormat::Rgba8Unorm,
            bpp: 4,
            is_srgb: false,
        };
        let bgra8 = DirectImageKind::Color {
            cb_format: ColorFormat::Bgra8Unorm,
            desc_format: ImageFormat::Bgra8Unorm,
            bpp: 4,
            is_srgb: false,
        };
        let (_, _, _, _, dst_bgra) = execute_blit_region_pixels_filtered(
            &src_rgba,
            2,
            2,
            1,
            1,
            4,
            &reg,
            Some(rgba8),
            Some(bgra8),
            1,
        )
        .unwrap()
        .unwrap();
        // BGRA8 memory order is [B, G, R, A].
        assert_eq!(dst_bgra, vec![60, 150, 150, 255]);

        // Reverse direction: 2x2 BGRA8 -> 1x1 RGBA8.
        let src_bgra = [
            40u8, 100, 200, 255, // (0,0): R=200, G=100, B=40
            40, 100, 100, 255, // (1,0): R=100, G=100, B=40
            80, 200, 200, 255, // (0,1): R=200, G=200, B=80
            80, 200, 100, 255, // (1,1): R=100, G=200, B=80
        ];
        let (_, _, _, _, dst_rgba) = execute_blit_region_pixels_filtered(
            &src_bgra,
            2,
            2,
            1,
            1,
            4,
            &reg,
            Some(bgra8),
            Some(rgba8),
            1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(dst_rgba, vec![150, 150, 60, 255]);
    }

    #[test]
    fn blit_converts_between_pixel_sizes() {
        use super::super::direct_wave_a::{blit_conversion, execute_blit_region_pixels_filtered, BlitConversion, ImageBlitRegion};
        let kind = |vk: u32| super::super::direct_wave_a::vk_format_to_image_kind(vk).unwrap();
        let (rgba32f, srgb8, rgba8u, rgba16u, rgba8s, d32) = (kind(109), kind(43), kind(41), kind(95), kind(42), kind(126));
        let reg = |s: i32, d: i32| ImageBlitRegion {
            src_mip: 0,
            src_base_layer: 0,
            src_layer_count: 1,
            src_bounds: [0, 0, s, s],
            dst_mip: 0,
            dst_base_layer: 0,
            dst_layer_count: 1,
            dst_bounds: [0, 0, d, d],
            src_z_bounds: [0, 1],
            dst_z_bounds: [0, 1],
        };
        // RGBA32F (16 bytes) to 8-bit sRGB (4 bytes), the game engine's
        // case: 1.0 and 0.0 exact, linear 0.5 to sRGB 188.
        let px: Vec<u8> = [1.0f32, 0.0, 0.5, 1.0].iter().flat_map(|f| f.to_le_bytes()).collect();
        for filter in [0, 1] {
            let (_, _, w, h, out) = execute_blit_region_pixels_filtered(
                &px, 1, 1, 1, 1, 4, &reg(1, 1), Some(rgba32f), Some(srgb8), filter,
            )
            .unwrap()
            .unwrap();
            assert_eq!((w, h), (1, 1));
            assert_eq!(out, vec![255, 0, 188, 255], "filter {filter}");
        }
        // A 2x downscale from 2x2 RGBA32F, filtered, into one sRGB texel.
        let px4: Vec<u8> = [[1.0f32, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], [1.0, 1.0, 1.0, 1.0]]
            .iter()
            .flatten()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let (_, _, _, _, out) = execute_blit_region_pixels_filtered(
            &px4, 2, 2, 1, 1, 4, &reg(2, 1), Some(rgba32f), Some(srgb8), 1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out, vec![188, 188, 188, 255], "the average of the four, 0.5 each");
        // Integers widen and narrow (saturating) within one signedness.
        let (_, _, _, _, wide) = execute_blit_region_pixels_filtered(
            &[1, 2, 255, 4], 1, 1, 1, 1, 8, &reg(1, 1), Some(rgba8u), Some(rgba16u), 0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(wide, vec![1, 0, 2, 0, 255, 0, 4, 0]);
        let (_, _, _, _, narrow) = execute_blit_region_pixels_filtered(
            &[0x34, 0x12, 9, 0, 0, 0, 0xff, 0xff], 1, 1, 1, 1, 4, &reg(1, 1), Some(rgba16u), Some(rgba8u), 0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(narrow, vec![255, 9, 0, 255]);
        // The pairs Vulkan forbids are refused, not copied as bytes.
        assert_eq!(blit_conversion(rgba32f, srgb8), Ok(BlitConversion::Float));
        assert!(blit_conversion(rgba8u, rgba8s).is_err());
        assert!(blit_conversion(rgba8u, srgb8).is_err());
        assert!(blit_conversion(d32, rgba32f).is_err());
        assert_eq!(blit_conversion(d32, d32), Ok(BlitConversion::Raw));
        // The per-submit budget: a 4K full-screen linear blit and an 8192²
        // mip chain fit; 16384² linear downscales fit twice, not three times.
        use super::super::direct_wave_a::{charge_blit_budget, BLIT_TEXEL_BUDGET};
        let mut used = 0;
        let r = |s: i32, d: i32| ImageBlitRegion { src_bounds: [0, 0, s, s], dst_bounds: [0, 0, d, d], ..reg(1, 1) };
        charge_blit_budget(&mut used, 3840, 2160, 1, &ImageBlitRegion { dst_bounds: [0, 0, 3840, 2160], ..r(1, 1) }, 3840, 2160, 1, 1).unwrap();
        let mut used = 0;
        let mut s = 8192;
        while s > 1 {
            charge_blit_budget(&mut used, s as u32, s as u32, 1, &r(s, s / 2), (s / 2) as u32, (s / 2) as u32, 1, 1).unwrap();
            s /= 2;
        }
        assert!(used < BLIT_TEXEL_BUDGET / 5, "{used}");
        let mut used = 0;
        // 2^29 each: the budget holds exactly two.
        charge_blit_budget(&mut used, 16384, 16384, 1, &r(16384, 8192), 8192, 8192, 1, 1).unwrap();
        charge_blit_budget(&mut used, 16384, 16384, 1, &r(16384, 8192), 8192, 8192, 1, 1).unwrap();
        charge_blit_budget(&mut used, 16384, 16384, 1, &r(16384, 8192), 8192, 8192, 1, 1).unwrap_err();
        // A destination rectangle outside the image costs nothing beyond its source read.
        let mut used = 0;
        charge_blit_budget(&mut used, 4, 4, 1, &ImageBlitRegion { dst_bounds: [-100, -100, 0, 0], ..r(4, 4) }, 4, 4, 1, 0).unwrap();
        assert_eq!(used, 16);
    }

    #[test]
    fn wave21_blit_3d_z_slices_and_copy_image_3d_validation() {
        use super::super::direct_wave_a::{
            blend_blit_z_slices, compute_blit_z_sample, compute_image_footprint,
            compute_image_layout, compute_image_layout_blocks_with_row_align,
            copy_image_dst_extent, execute_blit_region_pixels_filtered, parse_blit_regions,
            validate_copy_image_regions, DirectImageKind, ImageBlitRegion,
        };
        use aqueduct_gpu::frame::{CopyImageCmd, ImageCopyRegion, ImageSubresourceLayers};
        use atrium_rdna4_cmd::descriptors::ImageFormat;
        use atrium_rdna4_cmd::graphics::ColorFormat;

        // 1. parse_blit_regions accepts 3D Z bounds 0..8 and rejects negative Z bounds.
        let mut body = Vec::with_capacity(24 + 80);
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        // VkImageBlit (80 bytes)
        let mut reg = [0u8; 80];
        reg[0..4].copy_from_slice(&1u32.to_le_bytes()); // src aspect
        reg[12..16].copy_from_slice(&1u32.to_le_bytes()); // src layer_count
        reg[24..28].copy_from_slice(&0i32.to_le_bytes()); // src z0
        reg[28..32].copy_from_slice(&64i32.to_le_bytes()); // src x1
        reg[32..36].copy_from_slice(&64i32.to_le_bytes()); // src y1
        reg[36..40].copy_from_slice(&8i32.to_le_bytes()); // src z1
        reg[40..44].copy_from_slice(&1u32.to_le_bytes()); // dst aspect
        reg[52..56].copy_from_slice(&1u32.to_le_bytes()); // dst layer_count
        reg[64..68].copy_from_slice(&0i32.to_le_bytes()); // dst z0
        reg[68..72].copy_from_slice(&64i32.to_le_bytes()); // dst x1
        reg[72..76].copy_from_slice(&64i32.to_le_bytes()); // dst y1
        reg[76..80].copy_from_slice(&8i32.to_le_bytes()); // dst z1
        body.extend_from_slice(&reg);
        let (_, _, _, parsed) = parse_blit_regions(&body).unwrap();
        assert_eq!(parsed[0].src_z_bounds, [0, 8]);
        assert_eq!(parsed[0].dst_z_bounds, [0, 8]);

        let mut bad_body = body.clone();
        bad_body[24 + 24..24 + 28].copy_from_slice(&(-1i32).to_le_bytes());
        assert!(parse_blit_regions(&bad_body).is_err());

        // 2. compute_blit_z_sample + blend_blit_z_slices on R32Float (nearest + linear midpoint).
        assert_eq!(compute_blit_z_sample(5, [0, 8], [0, 8], 8, 0), (5, 5, 0.0));
        let (z0, z1, tz) = compute_blit_z_sample(2, [0, 4], [0, 8], 4, 1);
        assert_eq!((z0, z1), (0, 1));
        assert!((tz - 0.75).abs() < 1e-5);
        let r32f = DirectImageKind::Color {
            cb_format: ColorFormat::R32Sfloat,
            desc_format: ImageFormat::R32Float,
            bpp: 4,
            is_srgb: false,
        };
        let mut s0 = Vec::new();
        s0.extend_from_slice(&2.0f32.to_le_bytes());
        let mut s1 = Vec::new();
        s1.extend_from_slice(&6.0f32.to_le_bytes());
        let blended = blend_blit_z_slices(&s0, &s1, 0.75, 4, r32f).unwrap();
        let val = f32::from_le_bytes(blended[0..4].try_into().unwrap());
        assert!((val - 5.0).abs() < 1e-5);

        // 3. validate_copy_image_regions accepts 64x64x8 3D copy and rejects out-of-range Z extent.
        let layout_3d = compute_image_layout(64, 64, 4, 1, 8, 64).unwrap();
        let good_cmd = CopyImageCmd {
            src_image_id: 1,
            dst_image_id: 2,
            src_layout: 0,
            dst_layout: 0,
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
                extent: [64, 64, 8],
            }],
        };
        assert!(validate_copy_image_regions(
            &good_cmd, 4, (1, 1), 1, 1, 8, &layout_3d, 4, (1, 1), 1, 1, 8, &layout_3d,
        )
        .is_ok());

        let mut bad_cmd = good_cmd;
        bad_cmd.regions[0].dst_offset[2] = 1;
        let err = validate_copy_image_regions(
            &bad_cmd, 4, (1, 1), 1, 1, 8, &layout_3d, 4, (1, 1), 1, 1, 8, &layout_3d,
        )
        .unwrap_err();
        assert!(err.contains("3D dst slice"));

        // 4. Wave 42 Cause 1: compressed <-> uncompressed block-size-compatible CopyImage & 2D-array -> 3D.
        let bc1_layout = compute_image_layout_blocks_with_row_align(8, 8, 4, 4, 8, 1, 1, 256, 256).unwrap();
        let rgba16f_layout = compute_image_layout_blocks_with_row_align(2, 2, 1, 1, 8, 1, 1, 256, 256).unwrap();
        let bc1_to_rgba16f = CopyImageCmd {
            src_image_id: 1,
            dst_image_id: 2,
            src_layout: 0,
            dst_layout: 0,
            regions: vec![ImageCopyRegion {
                src_subresource: ImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                src_offset: [0, 0, 0],
                dst_subresource: ImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                dst_offset: [0, 0, 0],
                extent: [8, 8, 1],
            }],
        };
        assert!(validate_copy_image_regions(
            &bc1_to_rgba16f, 8, (4, 4), 1, 1, 1, &bc1_layout, 8, (1, 1), 1, 1, 1, &rgba16f_layout,
        ).is_ok());
        assert_eq!(copy_image_dst_extent((4, 4), (1, 1), 8, 8, 2, 2, 0, 0, 0, 0, 8, 8).unwrap(), (2, 2));

        let bc2_2d_arr = compute_image_layout_blocks_with_row_align(8, 8, 4, 4, 16, 1, 4, 256, 256).unwrap();
        let r32u4_3d = compute_image_layout_blocks_with_row_align(2, 2, 1, 1, 16, 1, 4, 256, 256).unwrap();
        let bc2_to_3d = CopyImageCmd {
            src_image_id: 1,
            dst_image_id: 2,
            src_layout: 0,
            dst_layout: 0,
            regions: vec![ImageCopyRegion {
                src_subresource: ImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 4 },
                src_offset: [0, 0, 0],
                dst_subresource: ImageSubresourceLayers { aspect_mask: 1, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                dst_offset: [0, 0, 0],
                extent: [8, 8, 4],
            }],
        };
        assert!(validate_copy_image_regions(
            &bc2_to_3d, 16, (4, 4), 1, 4, 1, &bc2_2d_arr, 16, (1, 1), 1, 1, 4, &r32u4_3d,
        ).is_ok());

        // Tail uncompressed 1x1 copy into 2x2 BC7 mip.
        assert_eq!(copy_image_dst_extent((1, 1), (4, 4), 2, 2, 2, 2, 0, 0, 0, 0, 1, 1).unwrap(), (2, 2));

        // 5. Wave 42 Cause 2: mirror_x linear + nearest BlitImage on R32_SFLOAT.
        let mut r32_src = Vec::with_capacity(16);
        for v in [1.0f32, 2.0, 3.0, 4.0] {
            r32_src.extend_from_slice(&v.to_le_bytes());
        }
        let mirror_reg = ImageBlitRegion {
            src_mip: 0,
            src_base_layer: 0,
            src_layer_count: 1,
            src_bounds: [4, 0, 0, 1],
            dst_mip: 0,
            dst_base_layer: 0,
            dst_layer_count: 1,
            dst_bounds: [0, 0, 4, 1],
            src_z_bounds: [0, 1],
            dst_z_bounds: [0, 1],
        };
        let (_, _, dw_lin, dh_lin, out_lin) = execute_blit_region_pixels_filtered(
            &r32_src, 4, 1, 4, 1, 4, &mirror_reg, Some(r32f), Some(r32f), 1,
        )
        .unwrap()
        .unwrap();
        assert_eq!((dw_lin, dh_lin), (4, 1));
        let got_lin: Vec<f32> = out_lin
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(got_lin, vec![4.0, 3.0, 2.0, 1.0]);
        let (_, _, _, _, out_near) = execute_blit_region_pixels_filtered(
            &r32_src, 4, 1, 4, 1, 4, &mirror_reg, Some(r32f), Some(r32f), 0,
        )
        .unwrap()
        .unwrap();
        let got_near: Vec<f32> = out_near
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(got_near, vec![4.0, 3.0, 2.0, 1.0]);

        // 6. Wave 42 Cause 3: multi-mip sampled-only D32_SFLOAT 2D array uses linear layout.
        let d32_arr_fp = compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: aqueduct_gpu::ids::ResourceId(1),
            backing_region: aqueduct_gpu::ids::ResourceId(1),
            region_offset: 0,
            format: 126, // D32_SFLOAT
            width: 32,
            height: 32,
            depth: 1,
            mip_levels: 4,
            array_layers: 4,
            samples: 1,
            usage: 0x04 | 0x02, // SAMPLED | TRANSFER_DST
        })
        .unwrap();
        assert!(!d32_arr_fp.tiled_64kb);
        assert_eq!(d32_arr_fp.layout.mip_offsets.len(), 4);
        // DepthStencil attachment with mip_levels > 1 still rejected.
        assert!(compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: aqueduct_gpu::ids::ResourceId(2),
            backing_region: aqueduct_gpu::ids::ResourceId(1),
            region_offset: 0,
            format: 126,
            width: 32,
            height: 32,
            depth: 1,
            mip_levels: 4,
            array_layers: 4,
            samples: 1,
            usage: 0x20, // DEPTH_STENCIL_ATTACHMENT
        })
        .is_err());

        // 7. Wave 43 Cause 2: linear BlitImage on R16Unorm bilinearly interpolates mipgen.
        let r16_unorm = DirectImageKind::Color {
            cb_format: ColorFormat::R16Unorm,
            desc_format: ImageFormat::R16Unorm,
            bpp: 2,
            is_srgb: false,
        };
        let r16_src: Vec<u8> = [0u16, 65_535u16, 0u16, 65_535u16]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let mipgen_reg = ImageBlitRegion {
            src_mip: 0,
            src_base_layer: 0,
            src_layer_count: 1,
            src_bounds: [0, 0, 4, 1],
            dst_mip: 1,
            dst_base_layer: 0,
            dst_layer_count: 1,
            dst_bounds: [0, 0, 2, 1],
            src_z_bounds: [0, 1],
            dst_z_bounds: [0, 1],
        };
        let (_, _, dw_r16, dh_r16, out_r16) = execute_blit_region_pixels_filtered(
            &r16_src, 4, 1, 2, 1, 2, &mipgen_reg, Some(r16_unorm), Some(r16_unorm), 1,
        )
        .unwrap()
        .unwrap();
        assert_eq!((dw_r16, dh_r16), (2, 1));
        let got_r16: Vec<u16> = out_r16
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert!(
            (32_000..=33_500).contains(&got_r16[0]) && (32_000..=33_500).contains(&got_r16[1]),
            "expected bilinear midpoints near 32768 for R16Unorm, got {got_r16:?}"
        );

        // 8. Wave 43 Cause 3 + Wave 44 Cluster 2: render pass pre-clear layer ranges.
        assert_eq!(rp_preclear_layer_range(true, 2, 0, None, None, 4, false), Ok(2..3));
        assert_eq!(rp_preclear_layer_range(false, 2, 0, None, None, 4, false), Ok(0..4));
        assert_eq!(rp_preclear_layer_range(false, 0, 0, None, None, 4, true), Ok(0..1));
        // A view of layer 2, of layers 1-2, or of layers 0-1, of a 4-layer image.
        assert_eq!(rp_preclear_layer_range(false, 0, 2, None, Some(1), 4, true), Ok(2..3));
        assert_eq!(rp_preclear_layer_range(false, 0, 1, Some(2), Some(2), 4, false), Ok(1..3));
        assert_eq!(rp_preclear_layer_range(false, 0, 1, None, Some(2), 4, false), Ok(1..3));
        assert_eq!(rp_preclear_layer_range(false, 0, 0, None, Some(2), 4, false), Ok(0..2));
        assert_eq!(rp_preclear_layer_range(true, 1, 2, None, Some(2), 4, false), Ok(3..4));
        assert_eq!(rp_preclear_layer_range(false, 0, 2, None, None, 4, false), Ok(2..4));
        // Past the views or the image, or overflowing: refused.
        assert!(rp_preclear_layer_range(false, 0, 0, Some(3), Some(2), 4, false).is_err());
        assert!(rp_preclear_layer_range(true, 2, 0, None, Some(2), 4, false).is_err());
        assert!(rp_preclear_layer_range(false, 0, 3, Some(2), None, 4, false).is_err());
        assert!(rp_preclear_layer_range(true, 2, 2, None, None, 4, false).is_err());
        assert!(rp_preclear_layer_range(false, 0, 5, None, None, 4, false).is_err());
        assert!(rp_preclear_layer_range(false, 0, 3, None, Some(2), 4, false).is_err());
        assert!(rp_preclear_layer_range(true, u32::MAX, 1, None, None, 4, false).is_err());
        assert!(rp_preclear_layer_range(false, 0, u32::MAX, Some(2), Some(2), 4, false).is_err());
    }

    #[test]
    fn wave22_slab_freelist_and_triangle_as_size_estimate() {
        use super::super::direct_wave_a::{estimate_as_build_sizes, SlabFreeList};
        use aqueduct_gpu::payloads::{
            AccelerationStructureKind, AsBuildGeometryDesc, AsBuildSizesPayload,
        };

        // 1. SlabFreeList: allocate, free, coalesce, and bounds checks.
        let mut freelist = SlabFreeList::new(1024);
        assert_eq!(freelist.alloc(0, 256), None);
        assert_eq!(freelist.alloc(256, 0), None);
        let a = freelist.alloc(256, 256).unwrap();
        let b = freelist.alloc(256, 256).unwrap();
        let c = freelist.alloc(512, 256).unwrap();
        assert_eq!((a, b, c), (0, 256, 512));
        assert_eq!(freelist.alloc(256, 256), None);
        freelist.free(a, 256);
        freelist.free(b, 256); // coalesces with `a` into 0..512
        let d = freelist.alloc(512, 256).unwrap();
        assert_eq!(d, 0);
        freelist.free(d, 512);
        freelist.free(c, 512); // coalesces back into 0..1024
        assert_eq!(freelist.alloc(1024, 256), Some(0));

        // 2. Tighter triangle BLAS estimate (< AABB/TLAS per-prim estimate), scratch == 4096.
        let tri_req = AsBuildSizesPayload {
            kind: AccelerationStructureKind::BottomLevel,
            build_flags: 0,
            build_type: 0,
            geometries: vec![AsBuildGeometryDesc {
                geometry_type: 0,
                flags: 1,
                max_primitive_count: 512,
                max_vertex: 1535,
                vertex_format: 106,
                index_type: u32::MAX,
            }],
        };
        let tri_sz = estimate_as_build_sizes(&tri_req).unwrap();
        assert_eq!(tri_sz.build_scratch_size, 4096);
        assert_eq!(tri_sz.update_scratch_size, 4096);
        assert_eq!(tri_sz.acceleration_structure_size, 66_560);

        let aabb_req = AsBuildSizesPayload {
            geometries: vec![AsBuildGeometryDesc {
                geometry_type: 1,
                ..tri_req.geometries[0]
            }],
            ..tri_req
        };
        let aabb_sz = estimate_as_build_sizes(&aabb_req).unwrap();
        assert!(aabb_sz.acceleration_structure_size > tri_sz.acceleration_structure_size);
    }

    #[test]
    fn wave12_tiled_1x_color_footprint_and_detile_retile_kernels_compile() {
        use super::super::direct_wave_a::{
            build_detile_64kb_2d_8bpp_spv, build_detile_64kb_2d_spv,
            build_retile_64kb_2d_8bpp_spv, build_retile_64kb_2d_spv, compute_image_footprint,
            pack_full_descriptor_table_with_arrays, BoundDescriptors, ImageDescSource,
        };
        use aqueduct_gpu::payloads::ImageCreatePayload;
        use aqueduct_gpu::ResourceId;
        use atrium_gir::build::build as gir_build;
        use atrium_gir::passes::optimize as gir_optimize;
        use atrium_rdna4_cmd::descriptors::{
            ImageFormat, ImageUsage, ImageViewType, SW_MODE_64KB_2D,
        };
        use atrium_rdna4_compiler::compile as compile_rdna4;
        use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};

        // 512x512 1x RGBA8 -> SW_MODE_64KB_2D (128x128 tiles * 64 KiB = 1 MiB)
        let fp512 = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(1),
            backing_region: ResourceId(1),
            region_offset: 0,
            format: 37,
            width: 512,
            height: 512,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x11,
        })
        .unwrap();
        assert!(fp512.tiled_64kb);
        assert_eq!(fp512.pitch_bytes, 0);
        assert_eq!(fp512.alloc_bytes, 1_048_576);

        // 64x64 1x RGBA8 stays linear (preserves 16 KiB min_alloc test contract)
        let fp64 = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(2),
            backing_region: ResourceId(2),
            region_offset: 0,
            format: 37,
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x11,
        })
        .unwrap();
        assert!(!fp64.tiled_64kb);
        assert_eq!(fp64.alloc_bytes, 16_384);

        for (label, spv, is_detile) in [
            ("detile", build_detile_64kb_2d_spv(), true),
            ("retile", build_retile_64kb_2d_spv(), false),
        ] {
            let module = translate_with_options(
                &spv,
                &SpvOptions {
                    native_subgroups: true,
                    builtin_blocks: true,
                    ..SpvOptions::default()
                },
            )
            .unwrap_or_else(|e| panic!("{label} translate failed: {e:?}"));
            let mut func = gir_build(&module, 0).unwrap();
            gir_optimize(&mut func);
            let bin = compile_rdna4(&func).unwrap_or_else(|e| panic!("{label} compile: {e:?}"));
            assert!(!bin.code.is_empty());
            assert!(bin.abi.push);
            assert!(bin.abi.descriptor_table);

            let mut bound = BoundDescriptors::default();
            if is_detile {
                bound.images.insert((0, 0), (1, ImageUsage::Sampled));
                bound.buffers.insert((0, 1), 0x3_0000_0000);
            } else {
                bound.images.insert((0, 1), (1, ImageUsage::Storage));
                bound.buffers.insert((0, 0), 0x3_0000_0000);
            }
            let table = pack_full_descriptor_table_with_arrays(
                &bin.abi,
                &bound,
                |_| {
                    Ok(ImageDescSource {
                        va: 0x2_0000_0000,
                        width: 512,
                        height: 512,
                        pitch_bytes: 0,
                        format: ImageFormat::R32Uint,
                        view_type: ImageViewType::Tex2D,
                        base_level: 0,
                        last_level: 0,
                        mip_levels: 1,
                        array_layers: 1,
                        base_array_layer: 0,
                        byte_size: Some(1_048_576),
                        allow_storage: !is_detile,
                        sw_mode: SW_MODE_64KB_2D,
                        samples: 1,
                        dcc: false,
                        swizzle_override: None,
                        htile_va: None,
                    })
                },
                |_| unreachable!(),
                |_| unreachable!(),
                |_| unreachable!(),
            )
            .unwrap();
            assert!(!table.is_empty());
        }

        // Wave 33: 1920x1080 1x R16G16B16A16_SFLOAT (8 bpp) -> SW_MODE_64KB_2D (128x64 tiles).
        let fp1080_8bpp = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(3),
            backing_region: ResourceId(3),
            region_offset: 0,
            format: 97,
            width: 1920,
            height: 1080,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x11,
        })
        .unwrap();
        assert!(fp1080_8bpp.tiled_64kb);
        assert_eq!(fp1080_8bpp.pitch_bytes, 0);
        assert_eq!(fp1080_8bpp.alloc_bytes, 16_711_680);

        for (label, spv, is_detile) in [
            ("detile_8bpp", build_detile_64kb_2d_8bpp_spv(), true),
            ("retile_8bpp", build_retile_64kb_2d_8bpp_spv(), false),
        ] {
            let module = translate_with_options(
                &spv,
                &SpvOptions {
                    native_subgroups: true,
                    builtin_blocks: true,
                    ..SpvOptions::default()
                },
            )
            .unwrap_or_else(|e| panic!("{label} translate failed: {e:?}"));
            let mut func = gir_build(&module, 0).unwrap();
            gir_optimize(&mut func);
            let bin = compile_rdna4(&func).unwrap_or_else(|e| panic!("{label} compile: {e:?}"));
            assert!(!bin.code.is_empty());
            assert!(bin.abi.push);
            assert!(bin.abi.descriptor_table);

            let mut bound = BoundDescriptors::default();
            if is_detile {
                bound.images.insert((0, 0), (1, ImageUsage::Sampled));
                bound.buffers.insert((0, 1), 0x3_0000_0000);
            } else {
                bound.images.insert((0, 1), (1, ImageUsage::Storage));
                bound.buffers.insert((0, 0), 0x3_0000_0000);
            }
            let table = pack_full_descriptor_table_with_arrays(
                &bin.abi,
                &bound,
                |_| {
                    Ok(ImageDescSource {
                        va: 0x2_0000_0000,
                        width: 1920,
                        height: 1080,
                        pitch_bytes: 0,
                        format: ImageFormat::Rg32Uint,
                        view_type: ImageViewType::Tex2D,
                        base_level: 0,
                        last_level: 0,
                        mip_levels: 1,
                        array_layers: 1,
                        base_array_layer: 0,
                        byte_size: Some(16_711_680),
                        allow_storage: !is_detile,
                        sw_mode: SW_MODE_64KB_2D,
                        samples: 1,
                        dcc: false,
                        swizzle_override: None,
                        htile_va: None,
                    })
                },
                |_| unreachable!(),
                |_| unreachable!(),
                |_| unreachable!(),
            )
            .unwrap();
            assert!(!table.is_empty());
        }
    }

    #[test]
    fn gpu_blit_kernel_matches_the_cpu_blit() {
        use super::super::direct_wave_a::{
            build_blit_compute_spv, execute_blit_region_pixels_filtered, gpu_blit_push, vk_format_to_image_kind,
            ImageBlitRegion,
        };
        use atrium_gir::build::build as gir_build;
        use atrium_gir::interp::{self, ImageData, Resources, PUSH};
        use atrium_gir::passes::optimize as gir_optimize;
        use atrium_rdna4_compiler::{compile_with, Options as CompilerOptions, Target};
        use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};
        let spv = build_blit_compute_spv();
        let opts = SpvOptions { native_subgroups: true, builtin_blocks: true, ..SpvOptions::default() };
        let module = translate_with_options(&spv, &opts).unwrap();
        let mut func = gir_build(&module, 0).unwrap();
        gir_optimize(&mut func);
        // It compiles for both targets.
        for target in [Target::default(), Target::Gfx1036] {
            let o = CompilerOptions { target, ..CompilerOptions::default() };
            assert!(!compile_with(&func, &o).unwrap().code.is_empty(), "{target:?}");
        }

        let (sw, sh) = (7u32, 5u32);
        let texel = |x: u32, y: u32| [x as f32 / 7.0, y as f32 / 5.0, ((x * 3 + y) % 7) as f32 / 7.0, 1.0];
        let src: Vec<[f32; 4]> = (0..sh).flat_map(|y| (0..sw).map(move |x| texel(x, y))).collect();
        let src_bytes: Vec<u8> = src.iter().flatten().flat_map(|f| f.to_le_bytes()).collect();
        let rgba32f = vk_format_to_image_kind(109).unwrap();
        let srgb8 = vk_format_to_image_kind(43).unwrap();
        let reg = |s: [i32; 4], d: [i32; 4]| ImageBlitRegion {
            src_mip: 0,
            src_base_layer: 0,
            src_layer_count: 1,
            src_bounds: s,
            dst_mip: 0,
            dst_base_layer: 0,
            dst_layer_count: 1,
            dst_bounds: d,
            src_z_bounds: [0, 1],
            dst_z_bounds: [0, 1],
        };
        // Downscale, upscale, mirrored, offset and clipped (past the
        // destination's edge), each nearest and linear, plain and sRGB.
        let (dw_img, dh_img) = (9u32, 6u32);
        let cases = [
            reg([0, 0, 7, 5], [0, 0, 3, 2]),
            reg([0, 0, 7, 5], [0, 0, 9, 6]),
            reg([7, 5, 0, 0], [0, 0, 9, 6]),
            reg([1, 2, 6, 4], [2, 1, 12, 8]),
        ];
        let mut checked = 0;
        for r in &cases {
            for filter in [0u32, 1] {
                for encode in [false, true] {
                    let push = gpu_blit_push(r, sw, sh, dw_img, dh_img, filter, encode).unwrap();
                    let mut res = Resources::default();
                    res.images.insert((0, 0), ImageData::new_2d(sw, sh, src.clone()));
                    res.images.insert((0, 1), ImageData::new_2d(dw_img, dh_img, vec![[-9.0; 4]; (dw_img * dh_img) as usize]));
                    res.buffers.insert(PUSH, push.iter().flat_map(|w| w.to_le_bytes()).collect());
                    let groups = [push[2].div_ceil(8), push[3].div_ceil(8), 1];
                    interp::run_with_resources(&func, groups, &mut res).unwrap();
                    let gpu = &res.images[&(0, 1)].texels;
                    let dk = if encode { srgb8 } else { rgba32f };
                    let dbpp = if encode { 4 } else { 16 };
                    let (dx0, dy0, w, h, cpu) = execute_blit_region_pixels_filtered(
                        &src_bytes, sw, sh, dw_img, dh_img, dbpp, r, Some(rgba32f), Some(dk), filter,
                    )
                    .unwrap()
                    .unwrap();
                    assert_eq!((dx0, dy0, w, h), (push[0], push[1], push[2], push[3]));
                    for y in 0..dh_img {
                        for x in 0..dw_img {
                            let g = gpu[(y * dw_img + x) as usize];
                            let inside = x >= dx0 && x < dx0 + w && y >= dy0 && y < dy0 + h;
                            if !inside {
                                assert_eq!(g, [-9.0; 4], "({x},{y}) outside the rectangle is untouched");
                                continue;
                            }
                            let i = ((y - dy0) * w + (x - dx0)) as usize;
                            for c in 0..4 {
                                let want = if encode {
                                    f32::from(cpu[i * 4 + c]) / 255.0
                                } else {
                                    f32::from_le_bytes(cpu[(i * 4 + c) * 4..(i * 4 + c) * 4 + 4].try_into().unwrap())
                                };
                                // sRGB: the hardware's 8-bit store rounds; the CPU rounded already.
                                let tol = if encode { 0.51 / 255.0 } else { 1e-5 };
                                assert!((g[c] - want).abs() <= tol, "{r:?} filter {filter} encode {encode} ({x},{y}) c{c}: {} vs {want}", g[c]);
                            }
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert!(checked > 200, "{checked}");
    }

    #[test]
    fn wave7_msaa_4x_footprint_pipeline_and_resolve_kernel_compile() {
        use super::super::direct_wave_a::{
            build_graphics_pipeline_state, build_msaa4x_resolve_compute_spv,
            compute_image_footprint, pack_full_descriptor_table_with_arrays,
            validate_resolve_image_cmd, vk_format_to_image_kind, BoundDescriptors,
            DirectImageKind, ImageDescSource,
        };
        use aqueduct_gpu::frame::{ResolveImageCmd, ResolveImageRegion};
        use aqueduct_gpu::payloads::ImageCreatePayload;
        use aqueduct_gpu::ResourceId;
        use atrium_gir::build::build as gir_build;
        use atrium_gir::passes::optimize as gir_optimize;
        use atrium_rdna4_cmd::descriptors::{
            ImageFormat, ImageUsage, ImageViewType, SW_MODE_64KB_2D, SW_MODE_LINEAR,
        };
        use atrium_rdna4_cmd::graphics::DepthStencilFormat;
        use atrium_rdna4_compiler::{compile as compile_rdna4, Abi, Binary};
        use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};

        // 1. 4x MSAA RGBA8 color + D32F depth SW_64KB_2D footprints.
        let msaa_rgba = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(1),
            backing_region: ResourceId(1),
            region_offset: 0,
            format: 37,
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 4,
            usage: 0x10 | 0x04,
        })
        .unwrap();
        assert_eq!(msaa_rgba.samples, 4);
        assert_eq!(msaa_rgba.pitch_bytes, 0);
        assert_eq!(msaa_rgba.layout.total_bytes, 65_536);

        let msaa_d32 = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(2),
            backing_region: ResourceId(2),
            region_offset: 0,
            format: 126,
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 4,
            usage: 0x20,
        })
        .unwrap();
        assert_eq!(msaa_d32.samples, 4);
        assert_eq!(
            msaa_d32.layout.total_bytes,
            DepthStencilFormat::D32Sfloat
                .sw_64kb_2d_msaa_z_bytes(64, 64, 4)
                .unwrap()
        );

        // Multi-mip MSAA & 8x MSAA rejected.
        assert!(compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(3),
            backing_region: ResourceId(3),
            region_offset: 0,
            format: 37,
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 2,
            array_layers: 1,
            samples: 4,
            usage: 0x10,
        })
        .is_err());
        assert!(compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(4),
            backing_region: ResourceId(4),
            region_offset: 0,
            format: 37,
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 8,
            usage: 0x10,
        })
        .is_err());

        // 2. Built-in 4x -> 1x resolve SPIR-V compiles cleanly through frontend -> GIR -> RDNA4.
        let spv = build_msaa4x_resolve_compute_spv();
        let module = translate_with_options(
            &spv,
            &SpvOptions {
                native_subgroups: true,
                builtin_blocks: true,
                ..SpvOptions::default()
            },
        )
        .unwrap();
        let mut func = gir_build(&module, 0).unwrap();
        gir_optimize(&mut func);
        let bin = compile_rdna4(&func).unwrap();
        assert!(!bin.code.is_empty());
        assert!(bin.abi.push);
        assert!(bin.abi.descriptor_table);

        // Descriptor table packs Tex2DMsaa (0,0) + Tex2D Storage (0,1).
        let mut bound = BoundDescriptors::default();
        bound.images.insert((0, 0), (1, ImageUsage::Sampled));
        bound.images.insert((0, 1), (2, ImageUsage::Storage));
        let table = pack_full_descriptor_table_with_arrays(
            &bin.abi,
            &bound,
            |k| match k {
                1 => Ok(ImageDescSource {
                    va: 0x2_0000_0000,
                    width: 64,
                    height: 64,
                    pitch_bytes: 0,
                    format: ImageFormat::Rgba8Unorm,
                    view_type: ImageViewType::Tex2DMsaa,
                    base_level: 0,
                    last_level: 0,
                    mip_levels: 1,
                    array_layers: 1,
                    base_array_layer: 0,
                    byte_size: Some(65_536),
                    allow_storage: false,
                    sw_mode: SW_MODE_64KB_2D,
                    samples: 4,
                    dcc: false,
                    swizzle_override: None,
                    htile_va: None,
                }),
                2 => Ok(ImageDescSource {
                    va: 0x3_0000_0000,
                    width: 64,
                    height: 64,
                    pitch_bytes: 256,
                    format: ImageFormat::Rgba8Unorm,
                    view_type: ImageViewType::Tex2D,
                    base_level: 0,
                    last_level: 0,
                    mip_levels: 1,
                    array_layers: 1,
                    base_array_layer: 0,
                    byte_size: Some(16_384),
                    allow_storage: true,
                    sw_mode: SW_MODE_LINEAR,
                    samples: 1,
                    dcc: false,
                    swizzle_override: None,
                    htile_va: None,
                }),
                _ => unreachable!(),
            },
            |_| unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(table.len(), 64);

        // 3. Graphics pipeline state accepts sample_count == 4 and rejects 2.
        let dummy_bin = Binary {
            code: vec![0xbf80_0000],
            vgprs: 4,
            sgprs: 8,
            lds_bytes: 0,
            scratch_dwords: 0,
            uses_barrier: false,
            wave64_safe: true,
            local_size: [1, 1, 1],
            abi: Abi::for_function(&func),
            vs_params: vec![],
            ps_inputs: vec![],
            ps_input_ena: 0,
            exports: vec![],
            ps_primitive_id: false,
            gs_prim_export: false,
        };
        let fs_dummy = atrium_gir::Function {
            name: "fs".into(),
            stage: atrium_gir::Stage::Fragment,
            local_size: [1, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let mut s4 = Tier2PipelineStateBlob::default();
        s4.sample_count = 4;
        let gps = build_graphics_pipeline_state(0x1000, 0x2000, &dummy_bin, &dummy_bin, &fs_dummy, &s4)
            .unwrap();
        assert_eq!(gps.sample_count, 4);
        let mut s2 = Tier2PipelineStateBlob::default();
        s2.sample_count = 2;
        assert!(build_graphics_pipeline_state(0x1000, 0x2000, &dummy_bin, &dummy_bin, &fs_dummy, &s2).is_err());

        // 4. ResolveImage validation rules.
        let rgba8: DirectImageKind = vk_format_to_image_kind(37).unwrap();
        let ok_cmd = ResolveImageCmd {
            src_image_id: 1,
            dst_image_id: 2,
            regions: vec![ResolveImageRegion {
                src_x: 0,
                src_y: 0,
                dst_x: 0,
                dst_y: 0,
                width: 64,
                height: 64,
                src_layer: 0,
                dst_layer: 0,
                layer_count: 1,
            }],
        };
        assert!(validate_resolve_image_cmd(&ok_cmd, rgba8, 4, 64, 64, rgba8, 1, 64, 64).is_ok());
        assert!(validate_resolve_image_cmd(&ok_cmd, rgba8, 1, 64, 64, rgba8, 1, 64, 64).is_err());
        assert!(validate_resolve_image_cmd(&ok_cmd, rgba8, 4, 64, 64, rgba8, 4, 64, 64).is_err());
        assert!(validate_resolve_image_cmd(&ok_cmd, rgba8, 4, 32, 64, rgba8, 1, 64, 64).is_err());

        // 5. Combined Int64 + Int64Atomics + Float16 + StorageBuffer16BitAccess SPIR-V validates and compiles to RDNA4.
        let l15_spv = {
            use rspirv::binary::Assemble;
            use rspirv::dr::{Builder, Operand};
            use rspirv::spirv::{
                AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
                FunctionControl, MemoryModel, MemorySemantics, Scope, StorageClass,
            };
            let mut b = Builder::new();
            b.set_version(1, 3);
            b.capability(Capability::Shader);
            b.capability(Capability::Int64);
            b.capability(Capability::Int64Atomics);
            b.capability(Capability::Float16);
            b.capability(Capability::StorageBuffer16BitAccess);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

            let void = b.type_void();
            let u32_t = b.type_int(32, 0);
            let u64_t = b.type_int(64, 0);
            let f16_t = b.type_float(16, None);
            let f32_t = b.type_float(32, None);
            let uvec3 = b.type_vector(u32_t, 3);

            let rarr_u64 = b.type_runtime_array(u64_t);
            b.decorate(rarr_u64, Decoration::ArrayStride, [Operand::LiteralBit32(8)]);
            let st_u64 = b.type_struct([rarr_u64]);
            b.decorate(st_u64, Decoration::Block, []);
            b.member_decorate(st_u64, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
            let p_st_u64 = b.type_pointer(None, StorageClass::StorageBuffer, st_u64);
            let p_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_t);
            let ssbo_u64 = b.variable(p_st_u64, None, StorageClass::StorageBuffer, None);
            b.decorate(ssbo_u64, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(ssbo_u64, Decoration::Binding, [Operand::LiteralBit32(0)]);

            let rarr_f16 = b.type_runtime_array(f16_t);
            b.decorate(rarr_f16, Decoration::ArrayStride, [Operand::LiteralBit32(2)]);
            let st_f16 = b.type_struct([rarr_f16]);
            b.decorate(st_f16, Decoration::Block, []);
            b.member_decorate(st_f16, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
            let p_st_f16 = b.type_pointer(None, StorageClass::StorageBuffer, st_f16);
            let p_f16 = b.type_pointer(None, StorageClass::StorageBuffer, f16_t);
            let ssbo_f16 = b.variable(p_st_f16, None, StorageClass::StorageBuffer, None);
            b.decorate(ssbo_f16, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(ssbo_f16, Decoration::Binding, [Operand::LiteralBit32(1)]);

            let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
            let gid = b.variable(p_in, None, StorageClass::Input, None);
            b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

            let c0 = b.constant_bit32(u32_t, 0);
            let c1 = b.constant_bit32(u32_t, 1);
            let c2 = b.constant_bit32(u32_t, 2);
            let c_add64 = b.constant_bit64(u64_t, 0x10);
            let c_hi64 = b.constant_bit64(u64_t, 5u64 << 32);
            let c_100 = b.constant_bit64(u64_t, 100);
            let c_7 = b.constant_bit64(u64_t, 7);
            let c_scope = b.constant_bit32(u32_t, Scope::Device as u32);
            let c_sem = b.constant_bit32(u32_t, MemorySemantics::empty().bits());
            let cf2 = b.constant_bit32(f32_t, 2.0f32.to_bits());
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            let g = b.load(uvec3, None, gid, None, []).unwrap();
            let gx = b.composite_extract(u32_t, None, g, [0]).unwrap();
            let gx64 = b.u_convert(u64_t, None, gx).unwrap();

            let p_sum = b.access_chain(p_u64, None, ssbo_u64, [c0, c0]).unwrap();
            let old_add = b.atomic_i_add(u64_t, None, p_sum, c_scope, c_sem, c_add64).unwrap();
            let out_idx = b.i_add(u32_t, None, gx, c2).unwrap();
            let p_trace = b.access_chain(p_u64, None, ssbo_u64, [c0, out_idx]).unwrap();
            b.store(p_trace, old_add, None, []).unwrap();

            let mul = b.i_mul(u64_t, None, gx64, c_100).unwrap();
            let lo = b.i_add(u64_t, None, mul, c_7).unwrap();
            let cand = b.bitwise_or(u64_t, None, c_hi64, lo).unwrap();
            let p_max = b.access_chain(p_u64, None, ssbo_u64, [c0, c1]).unwrap();
            let _ = b.atomic_u_max(u64_t, None, p_max, c_scope, c_sem, cand).unwrap();

            let pf = b.access_chain(p_f16, None, ssbo_f16, [c0, gx]).unwrap();
            let h = b.load(f16_t, None, pf, None, []).unwrap();
            let f = b.f_convert(f32_t, None, h).unwrap();
            let f2 = b.f_mul(f32_t, None, f, cf2).unwrap();
            let f3 = b.f_add(f32_t, None, f2, cf1).unwrap();
            let h_out = b.f_convert(f16_t, None, f3).unwrap();
            b.store(pf, h_out, None, []).unwrap();

            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::GLCompute, m, "main", [ssbo_u64, ssbo_f16, gid]);
            b.execution_mode(m, ExecutionMode::LocalSize, [4u32, 1, 1]);
            b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        let opts = crate::shader_validator::ValidatorOptions {
            allow_shader_i64_f16: true,
            ..crate::shader_validator::ValidatorOptions::default()
        };
        crate::shader_validator::validate_spirv_with_options(&l15_spv, &opts).unwrap();
        let l15_mod = translate_with_options(
            &l15_spv,
            &SpvOptions {
                native_subgroups: true,
                builtin_blocks: true,
                ..SpvOptions::default()
            },
        )
        .unwrap();
        let mut l15_gir = gir_build(&l15_mod, 0).unwrap();
        gir_optimize(&mut l15_gir);
        let l15_bin = compile_rdna4(&l15_gir).unwrap();
        assert!(!l15_bin.code.is_empty());
    }

    #[test]
    fn wave8_host_helpers_logic_op_blend_sampler_dispatch_base_and_clear_ranges() {
        use aqueduct_gpu::frame::ImageSubresourceRangeWire;
        use aqueduct_gpu::payloads::SamplerCreatePayload;
        use aqueduct_gpu::{
            Tier2BlendFactor, Tier2BlendOp, Tier2BlendState, Tier2LogicOp,
            Tier2PipelineStateBlob,
        };
        use atrium_rdna4_cmd::descriptors::{build_sampler_descriptor, SamplerAddressMode, SamplerDescParams};
        use atrium_rdna4_cmd::graphics::{BlendFactor, LogicOp, PolygonMode};
        use rspirv::binary::Assemble;
        use rspirv::dr::{Builder, Operand};
        use rspirv::spirv::{
            AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
            MemoryModel, StorageClass,
        };
        use crate::tier3_rdna4::direct_wave_a::{
            build_graphics_pipeline_state, build_sampler_desc_from_payload, decode_ext_dyn_state3,
            map_logic_op, resolve_subresource_ranges, validate_dispatch_base,
            DynamicGraphicsOverrides,
        };

        // 1. Sampler MirrorClampToEdge (VK 4 -> cmd 3).
        let samp = build_sampler_desc_from_payload(&SamplerCreatePayload {
            sampler_id: ResourceId(1),
            min_filter: 1,
            mag_filter: 1,
            mip_filter: 0,
            address_modes: [4, 4, 4],
            max_anisotropy: 1.0,
            min_lod: 0.0,
            max_lod: 1.0,
            compare_enable: 0,
            compare_op: 0,
            lod_bias: 0.0,
            border_color: 0,
            unnormalized_coords: 0,
            non_seamless_cube_map: false,
        })
        .unwrap();
        let expected_samp = build_sampler_descriptor(&SamplerDescParams {
            mag_filter: atrium_rdna4_cmd::descriptors::SamplerFilter::Linear,
            min_filter: atrium_rdna4_cmd::descriptors::SamplerFilter::Linear,
            mipmap_mode: atrium_rdna4_cmd::descriptors::SamplerMipmapMode::Nearest,
            address_mode_u: SamplerAddressMode::MirrorClampToEdge,
            address_mode_v: SamplerAddressMode::MirrorClampToEdge,
            address_mode_w: SamplerAddressMode::MirrorClampToEdge,
            max_lod: 1.0,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(samp, expected_samp);

        // 2. DynamicGraphicsOverrides blend_constants + LogicOp + ConstantColor mapping.
        let vs_spv = {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v4f = b.type_vector(f32_t, 4);
            let p_out = b.type_pointer(None, StorageClass::Output, v4f);
            let pos = b.variable(p_out, None, StorageClass::Output, None);
            b.decorate(pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
            let c0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
            let c1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let v = b.constant_composite(v4f, [c0, c0, c0, c1]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            b.store(pos, v, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Vertex, m, "main", [pos]);
            b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        let fs_spv = {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v4f = b.type_vector(f32_t, 4);
            let p_out = b.type_pointer(None, StorageClass::Output, v4f);
            let col = b.variable(p_out, None, StorageClass::Output, None);
            b.decorate(col, Decoration::Location, [Operand::LiteralBit32(0)]);
            let c1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let v = b.constant_composite(v4f, [c1, c1, c1, c1]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            b.store(col, v, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Fragment, m, "main", [col]);
            b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        let vs_func = {
            let m = atrium_spv_frontend::translate(&vs_spv).unwrap();
            let mut g = atrium_gir::build::build(&m, 0).unwrap();
            atrium_gir::passes::optimize(&mut g);
            g
        };
        let fs_func = {
            let m = atrium_spv_frontend::translate(&fs_spv).unwrap();
            let mut g = atrium_gir::build::build(&m, 0).unwrap();
            atrium_gir::passes::optimize(&mut g);
            g
        };
        let vs_bin = atrium_rdna4_compiler::compile(&vs_func).unwrap();
        let fs_bin = atrium_rdna4_compiler::compile(&fs_func).unwrap();
        let mut gfx_state = build_graphics_pipeline_state(
            0x1_0000,
            0x2_0000,
            &vs_bin,
            &fs_bin,
            &fs_func,
            &Tier2PipelineStateBlob {
                blend: Some(Tier2BlendState {
                    enable: true,
                    color_src: Tier2BlendFactor::ConstantColor,
                    color_dst: Tier2BlendFactor::OneMinusConstantColor,
                    alpha_src: Tier2BlendFactor::ConstantAlpha,
                    alpha_dst: Tier2BlendFactor::OneMinusConstantAlpha,
                    color_op: Tier2BlendOp::Add,
                    alpha_op: Tier2BlendOp::Add,
                    write_mask_rgba: [true; 4],
                }),
                logic_op_enable: true,
                logic_op: Tier2LogicOp::Xor,
                blend_constants: [0.1, 0.2, 0.3, 0.4],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(gfx_state.blend_constants, [0.1, 0.2, 0.3, 0.4]);
        // Vulkan puts no range on blend constants: a NaN or an infinity is
        // valid and reaches the register as 0 or the largest finite float.
        let odd = build_graphics_pipeline_state(
            0x1_0000,
            0x2_0000,
            &vs_bin,
            &fs_bin,
            &fs_func,
            &Tier2PipelineStateBlob {
                blend_constants: [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.0],
                ..Default::default()
            },
        )
        .expect("non-finite blend constants are valid Vulkan");
        assert_eq!(odd.blend_constants, [0.0, f32::MAX, -f32::MAX, 1.0]);
        assert!(gfx_state.logic_op_enable);
        assert_eq!(gfx_state.logic_op, LogicOp::Xor);
        assert_eq!(gfx_state.blend_attachments[0].src_color_blend_factor, BlendFactor::ConstantColor);
        assert_eq!(gfx_state.blend_attachments[0].dst_color_blend_factor, BlendFactor::OneMinusConstantColor);
        assert_eq!(gfx_state.blend_attachments[0].src_alpha_blend_factor, BlendFactor::ConstantAlpha);
        assert_eq!(gfx_state.blend_attachments[0].dst_alpha_blend_factor, BlendFactor::OneMinusConstantAlpha);
        assert_eq!(map_logic_op(Tier2LogicOp::Equivalent), LogicOp::Equivalent);

        let ov = DynamicGraphicsOverrides {
            blend_constants: Some([0.25, 0.5, 0.75, 1.0]),
            ..Default::default()
        };
        ov.apply_to(&mut gfx_state, None);
        assert_eq!(gfx_state.blend_constants, [0.25, 0.5, 0.75, 1.0]);

        // 2b. Wave 45: non_seamless_cube_map + decode_ext_dyn_state3 bounds & overrides.
        let nscm = build_sampler_desc_from_payload(&SamplerCreatePayload {
            sampler_id: ResourceId(2),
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
            non_seamless_cube_map: true,
        })
        .unwrap();
        assert_ne!(nscm[0] & (1 << 28), 0);

        let mut dyn3 = DynamicGraphicsOverrides::default();
        decode_ext_dyn_state3(
            &[aqueduct_gpu::opcodes::ext_dyn3::POLYGON_MODE, 1, 0, 0, 0],
            &mut dyn3,
        )
        .unwrap();
        decode_ext_dyn_state3(
            &[aqueduct_gpu::opcodes::ext_dyn3::LINE_RASTERIZATION_MODE, 1, 0, 0, 0],
            &mut dyn3,
        )
        .unwrap();
        let mut cwm_msg = vec![aqueduct_gpu::opcodes::ext_dyn3::COLOR_WRITE_MASK];
        cwm_msg.extend_from_slice(&0u32.to_le_bytes());
        cwm_msg.extend_from_slice(&1u32.to_le_bytes());
        cwm_msg.push(0x5);
        decode_ext_dyn_state3(&cwm_msg, &mut dyn3).unwrap();
        assert!(decode_ext_dyn_state3(&[aqueduct_gpu::opcodes::ext_dyn3::POLYGON_MODE, 9, 0, 0, 0], &mut dyn3).is_err());
        let mut oob_cwm = vec![aqueduct_gpu::opcodes::ext_dyn3::COLOR_WRITE_MASK];
        oob_cwm.extend_from_slice(&7u32.to_le_bytes());
        oob_cwm.extend_from_slice(&2u32.to_le_bytes());
        oob_cwm.extend_from_slice(&[0xf, 0xf]);
        assert!(decode_ext_dyn_state3(&oob_cwm, &mut dyn3).is_err());
        dyn3.apply_blend_overrides(&mut gfx_state.blend_attachments);
        dyn3.apply_to(&mut gfx_state, None);
        assert_eq!(gfx_state.rasterizer.polygon_mode, PolygonMode::Line);
        assert_eq!(gfx_state.rasterizer.line_rasterization_mode, 1);
        assert_eq!(gfx_state.blend_attachments[0].color_write_mask, 0x5);

        // 3. validate_dispatch_base & resolve_subresource_ranges bounds.
        assert!(validate_dispatch_base([2, 1, 0], [2, 2, 1]).is_ok());
        assert!(validate_dispatch_base([2, 1, 0], [0, 1, 1]).is_ok());
        assert!(validate_dispatch_base([65_536, 0, 0], [0, 1, 1]).is_err());
        assert!(validate_dispatch_base([u32::MAX, 0, 0], [1, 1, 1]).is_err());
        assert!(validate_dispatch_base([65_535, 0, 0], [1, 1, 1]).is_err());

        let ranges = resolve_subresource_ranges(
            &[ImageSubresourceRangeWire {
                aspect_mask: 1,
                base_mip_level: 1,
                level_count: u32::MAX,
                base_array_layer: 2,
                layer_count: u32::MAX,
            }],
            4,
            5,
            1,
            1,
            "ClearColorImage",
        )
        .unwrap();
        assert_eq!(ranges[0].base_mip, 1);
        assert_eq!(ranges[0].mip_end, 4);
        assert_eq!(ranges[0].base_layer, 2);
        assert_eq!(ranges[0].layer_end, 5);
        assert!(resolve_subresource_ranges(&[], 4, 5, 1, 1, "ClearColorImage").is_err());
    }

    #[test]
    fn wave9b_bc_formats_view_index_sgprs_and_input_attachment() {
        use super::super::direct_wave_a::*;
        use aqueduct_gpu::frame::DescriptorWrite;
        use aqueduct_gpu::payloads::{ImageCreatePayload, WireImageFormat};

        for &fmt in WireImageFormat::all() {
            let usage = if fmt.is_bc() { 0x04 } else { 0x04 | 0x02 };
            let fp = compute_image_footprint(&ImageCreatePayload {
                image_id: ResourceId(1),
                backing_region: ResourceId(1),
                region_offset: 0,
                format: fmt as u32,
                width: 13,
                height: 9,
                depth: 1,
                mip_levels: 1,
                array_layers: 1,
                samples: 1,
                usage,
            })
            .unwrap_or_else(|e| panic!("footprint failed for {fmt:?}: {e}"));
            if fmt.is_bc() {
                assert!(fp.kind.is_bc());
                assert_eq!(fp.pitch_bytes, 128); // ceil(13/4)=4 blocks * (8 or 16) <= 64 -> 128B row pitch
                assert_eq!(fp.layout.total_bytes, 256 * 3); // 256B slice pitch * ceil(9/4)=3 block rows
                for bad_usage in [0x08u32, 0x10, 0x20] {
                    assert!(compute_image_footprint(&ImageCreatePayload {
                        image_id: ResourceId(2),
                        backing_region: ResourceId(2),
                        region_offset: 0,
                        format: fmt as u32,
                        width: 8,
                        height: 8,
                        depth: 1,
                        mip_levels: 1,
                        array_layers: 1,
                        samples: 1,
                        usage: bad_usage,
                    })
                    .is_err());
                }
                assert!(compute_image_footprint(&ImageCreatePayload {
                    image_id: ResourceId(3),
                    backing_region: ResourceId(3),
                    region_offset: 0,
                    format: fmt as u32,
                    width: 8,
                    height: 8,
                    depth: 1,
                    mip_levels: 1,
                    array_layers: 1,
                    samples: 4,
                    usage: 0x04,
                })
                .is_err());
            }
        }

        // ViewIndex user SGPR order for VS + PS.
        let mut vs_func = atrium_gir::Function {
            name: "vs".into(),
            stage: Stage::Vertex,
            local_size: [1, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let mut vs_abi = Abi::for_function(&vs_func);
        vs_abi.draw_index = true;
        vs_abi.view_index = true;
        let vs_sgprs = build_vs_user_sgprs(
            &vs_abi,
            0x1_0000_0000,
            7,
            8,
            3,
            &HashMap::new(),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(vs_sgprs, vec![7, 8, 0, 3]);
        assert_eq!(vs_abi.view_index_sgpr().map(|s| s - vs_abi.user_base()), Some(3));

        vs_func.stage = Stage::Fragment;
        let mut ps_abi = Abi::for_function(&vs_func);
        ps_abi.view_index = true;
        ps_abi.push = true;
        let ps_sgprs = build_ps_user_sgprs(
            &ps_abi,
            5,
            &HashMap::new(),
            None,
            Some(0x2_0000_0000),
        )
        .unwrap();
        assert_eq!(ps_sgprs, vec![5, 0x0000_0000, 2]);
        assert_eq!(ps_abi.view_index_sgpr().map(|s| s - ps_abi.user_base()), Some(0));

        // VK_DESCRIPTOR_TYPE_INPUT_ATTACHMENT (10) maps cleanly.
        let mut bd = BoundDescriptors::default();
        bd.apply_write(
            0,
            &DescriptorWrite {
                binding: 2,
                descriptor_type: 10,
                buffer_id: 0,
                image_id: 42,
                sampler_id: 0,
                offset: 0,
                range: 0,
            },
            |_, _| Err("unused".into()),
        )
        .unwrap();
        assert_eq!(
            bd.images.get(&(0, 2)),
            Some(&(42, atrium_rdna4_cmd::descriptors::ImageUsage::Sampled))
        );
    }

    #[test]
    fn wave9_security_regressions_multiview_preclear_stencil_and_bounds() {
        // Finding 1: multiview pre-clear on mipmapped layered image must clear only mip 0's span,
        // never `one_layer_bytes` from `mip_offsets[0]` (which would overrun BO or next layer).
        let layout = super::super::direct_wave_a::compute_image_layout(64, 64, 4, 4, 2, 256).unwrap();
        assert!(layout.mip_offsets[0] > 0);
        let mip0_bytes = u64::from(layout.mip_pitches[0]) * 64;
        assert!(mip0_bytes < layout.one_layer_bytes);
        let bo_avail = layout.total_bytes;
        let (off0, len0) =
            super::compute_multiview_preclear_span(&layout, 0, 2, bo_avail, false).unwrap();
        assert_eq!(off0, layout.mip_offsets[0]);
        assert_eq!(len0, mip0_bytes);
        assert!(off0 + len0 <= layout.one_layer_bytes);
        let (off1, len1) =
            super::compute_multiview_preclear_span(&layout, 1, 2, bo_avail, false).unwrap();
        assert_eq!(off1, layout.one_layer_bytes + layout.mip_offsets[0]);
        assert_eq!(len1, mip0_bytes);
        assert_eq!(off1 + len1, bo_avail);
        // Tight BO boundary check must fail if BO is smaller than off1 + len1.
        assert!(
            super::compute_multiview_preclear_span(&layout, 1, 2, bo_avail - 1, false).is_err()
        );

        // Finding 2: layered DepthStencil stencil BO layout & per-layer offsets.
        let (per_layer_s, total_s) =
            super::compute_layered_stencil_layout(64, 64, 1, 3, 256 * 1024 * 1024).unwrap();
        assert_eq!(per_layer_s, 65_536);
        assert_eq!(total_s, 3 * 65_536);
        assert_eq!(
            super::stencil_layer_offset(per_layer_s, total_s, 2, 3).unwrap(),
            (2 * 65_536, 65_536)
        );
        assert!(super::stencil_layer_offset(per_layer_s, total_s, 3, 3).is_err());

        // Finding 3: SetViewIndex must reject view_index >= 1 even on single-layer targets.
        assert!(super::validate_view_index_against_layers(0, 1, "color", ResourceId(1)).is_ok());
        assert!(super::validate_view_index_against_layers(1, 1, "color", ResourceId(1)).is_err());
        assert!(super::validate_view_index_against_layers(2, 2, "depth", ResourceId(2)).is_err());

        // Finding 7: checked_mapped_{write,read} must reject out-of-bounds / overflow cleanly.
        let mut backing = vec![0u8; 16];
        assert!(super::checked_mapped_write(&mut backing, 12, &[1, 2, 3, 4], "w").is_ok());
        assert!(super::checked_mapped_write(&mut backing, 13, &[1, 2, 3, 4], "w").is_err());
        assert!(super::checked_mapped_write(&mut backing, usize::MAX - 1, &[1, 2], "w").is_err());
        let mut out = [0u8; 4];
        assert!(super::checked_mapped_read(&backing, 12, &mut out, "r").is_ok());
        assert_eq!(out, [1, 2, 3, 4]);
        assert!(super::checked_mapped_read(&backing, 13, &mut out, "r").is_err());
    }

    #[test]
    fn wave15_spv_compute_fma_compiles_unrolled_fmaak_scalar_loop() {
        use rspirv::binary::Assemble;
        use rspirv::dr::{Builder, Operand};
        use rspirv::spirv::{
            AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
            LoopControl, MemoryModel, StorageClass,
        };
        let mut b = Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let bool_t = b.type_bool();
        let u32_t = b.type_int(32, 0);
        let f32_t = b.type_float(32, None);
        let v3u = b.type_vector(u32_t, 3);
        let v4u = b.type_vector(u32_t, 4);

        let ubo_st = b.type_struct([v4u]);
        b.decorate(ubo_st, Decoration::Block, []);
        b.member_decorate(ubo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ubo = b.type_pointer(None, StorageClass::Uniform, ubo_st);
        let p_ubo_v4u = b.type_pointer(None, StorageClass::Uniform, v4u);
        let v_ubo = b.variable(p_ubo, None, StorageClass::Uniform, None);
        b.decorate(v_ubo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(v_ubo, Decoration::Binding, [Operand::LiteralBit32(0)]);

        let rarr = b.type_runtime_array(f32_t);
        b.decorate(rarr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
        let ssbo_st = b.type_struct([rarr]);
        b.decorate(ssbo_st, Decoration::Block, []);
        b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
        let p_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_t);

        let v_src = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
        b.decorate(v_src, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(v_src, Decoration::Binding, [Operand::LiteralBit32(1)]);

        let v_dst = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
        b.decorate(v_dst, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(v_dst, Decoration::Binding, [Operand::LiteralBit32(2)]);

        let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
        let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
        b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

        let c0 = b.constant_bit32(u32_t, 0);
        let c1 = b.constant_bit32(u32_t, 1);
        let c_scale = b.constant_bit32(f32_t, 1.0001f32.to_bits());
        let c_bias = b.constant_bit32(f32_t, 0.0002f32.to_bits());

        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        let entry_lbl = b.begin_block(None).unwrap();

        let gid = b.load(v3u, None, v_gid, None, []).unwrap();
        let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
        let pu = b.access_chain(p_ubo_v4u, None, v_ubo, [c0]).unwrap();
        let uval = b.load(v4u, None, pu, None, []).unwrap();
        let iters = b.composite_extract(u32_t, None, uval, [0]).unwrap();
        let p_in = b.access_chain(p_f32, None, v_src, [c0, gx]).unwrap();
        let x0 = b.load(f32_t, None, p_in, None, []).unwrap();

        let hdr_lbl = b.id();
        let body_lbl = b.id();
        let cont_lbl = b.id();
        let merge_lbl = b.id();

        b.branch(hdr_lbl).unwrap();
        b.begin_block(Some(hdr_lbl)).unwrap();
        let i_phi_id = b.id();
        let acc_phi_id = b.id();
        let i_next_id = b.id();
        let acc_next_id = b.id();
        b.phi(u32_t, Some(i_phi_id), [(c0, entry_lbl), (i_next_id, cont_lbl)]).unwrap();
        b.phi(f32_t, Some(acc_phi_id), [(x0, entry_lbl), (acc_next_id, cont_lbl)]).unwrap();
        let cond = b.u_less_than(bool_t, None, i_phi_id, iters).unwrap();
        b.loop_merge(merge_lbl, cont_lbl, LoopControl::NONE, []).unwrap();
        b.branch_conditional(cond, body_lbl, merge_lbl, []).unwrap();

        b.begin_block(Some(body_lbl)).unwrap();
        let prod = b.f_mul(f32_t, None, acc_phi_id, c_scale).unwrap();
        b.f_add(f32_t, Some(acc_next_id), prod, c_bias).unwrap();
        b.branch(cont_lbl).unwrap();

        b.begin_block(Some(cont_lbl)).unwrap();
        b.i_add(u32_t, Some(i_next_id), i_phi_id, c1).unwrap();
        b.branch(hdr_lbl).unwrap();

        b.begin_block(Some(merge_lbl)).unwrap();
        let p_out = b.access_chain(p_f32, None, v_dst, [c0, gx]).unwrap();
        b.store(p_out, acc_phi_id, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();

        b.entry_point(ExecutionModel::GLCompute, m, "main", [v_ubo, v_src, v_dst, v_gid]);
        b.execution_mode(m, rspirv::spirv::ExecutionMode::LocalSize, [64, 1, 1]);
        let spv: Vec<u8> = b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect();

        let module = atrium_spv_frontend::translate_with_options(
            &spv,
            &atrium_spv_frontend::Options {
                native_subgroups: true,
                builtin_blocks: true,
                ..atrium_spv_frontend::Options::default()
            },
        )
        .expect("translate_with_options");
        let mut func = atrium_gir::build::build(&module, 0).expect("gir_build");
        atrium_gir::passes::optimize(&mut func);
        let bin = atrium_rdna4_compiler::compile(&func).expect("compile_rdna4");
        let dis = atrium_rdna4_compiler::listing(&bin.code);
        assert!(dis.matches("V_FMAAK_F32").count() >= 8, "expected >= 8 V_FMAAK_F32 in:\n{dis}");
        assert!(!bin.uses_barrier, "expected !bin.uses_barrier");
        assert!(bin.vgprs <= 8, "expected <= 8 VGPRs, got {}:\n{dis}", bin.vgprs);
        assert!(dis.contains("S_MOV_B32"), "expected hoisted SGPR constant S_MOV_B32 in:\n{dis}");
        assert!(bin.wave64_safe, "expected bin.wave64_safe in (uses_barrier={} lds={} scratch={} local={:?}):\n{dis}", bin.uses_barrier, bin.lds_bytes, bin.scratch_dwords, bin.local_size);
        assert!(!dis.contains("V_MUL_F32"), "unexpected unfused V_MUL_F32 in:\n{dis}");
        assert!(dis.contains("S_CMP_LT_U32"), "expected scalar loop compare in:\n{dis}");
        assert!(dis.contains("S_CBRANCH_SCC1"), "expected scalar loop backedge in:\n{dis}");
        assert!(!dis.contains("S_WAIT_LOADCNT") || dis.find("S_WAIT_LOADCNT").unwrap() < dis.find("V_FMAAK_F32").unwrap());
    }

    #[test]
    fn fast_clear_gir_verifies_and_compiles_cleanly() {
        let (vs_func, ps_func) = build_fast_clear_gir();
        assert_eq!(vs_func.push_bytes, 20);
        atrium_gir::verify::verify(&vs_func).expect("fast clear VS GIR verify");
        atrium_gir::verify::verify(&ps_func).expect("fast clear PS GIR verify");

        let vs_bin = atrium_rdna4_compiler::compile(&vs_func).expect("fast clear VS compile");
        assert_eq!(vs_bin.abi.vs_params, 0);
        assert!(vs_bin.abi.push, "expected fast clear VS to use push constants");
        assert_eq!(vs_bin.exports, vec![(12, 0xf)]);
        let vs_dis = atrium_rdna4_compiler::listing(&vs_bin.code);
        assert!(!vs_dis.contains('<'), "undecodable VS words:\n{vs_dis}");
        assert!(vs_dis.contains("S_LOAD_B32"), "expected S_LOAD_B32 for depth clear:\n{vs_dis}");

        for fp16_mask in [0u8, 1u8] {
            let ps_bin = atrium_rdna4_compiler::compile_with_fp16(
                &ps_func,
                &atrium_rdna4_compiler::Options {
                    ps_wave64: true,
                    ..Default::default()
                },
                fp16_mask,
            )
            .expect("fast clear PS compile");
            assert!(ps_bin.wave64_safe, "expected fast clear PS (fp16={fp16_mask}) to be wave64_safe");
            assert!(ps_bin.abi.push, "expected fast clear PS to use push constants");
            let exp_en = if fp16_mask == 0 { 0xf } else { 0x3 };
            assert_eq!(ps_bin.exports, vec![(0, exp_en)]);
            let ps_dis = atrium_rdna4_compiler::listing(&ps_bin.code);
            assert!(!ps_dis.contains('<'), "undecodable PS words:\n{ps_dis}");
            assert!(ps_dis.contains("S_LOAD_B128"), "expected S_LOAD_B128:\n{ps_dis}");
            assert!(ps_dis.contains("EXPORT"), "missing EXPORT:\n{ps_dis}");
        }
    }

    #[test]
    fn fast_clear_mrt_gir_verifies_and_compiles_cleanly() {
        for num_outputs in 2..=4 {
            let (vs_func, ps_func) = build_fast_clear_mrt_gir(num_outputs, 0, 0);
            assert_eq!(vs_func.push_bytes, 4);
            assert_eq!(ps_func.push_bytes, (num_outputs as u32) * 16);
            atrium_gir::verify::verify(&vs_func).expect("fast clear MRT VS GIR verify");
            atrium_gir::verify::verify(&ps_func).expect("fast clear MRT PS GIR verify");

            let vs_bin = atrium_rdna4_compiler::compile(&vs_func).expect("fast clear MRT VS compile");
            assert_eq!(vs_bin.abi.vs_params, 0);
            assert!(vs_bin.abi.push, "expected fast clear MRT VS to use push constants");
            assert_eq!(vs_bin.exports, vec![(12, 0xf)]);
            let vs_dis = atrium_rdna4_compiler::listing(&vs_bin.code);
            assert!(!vs_dis.contains('<'), "undecodable VS words:\n{vs_dis}");
            assert!(vs_dis.contains("S_LOAD_B32"), "expected S_LOAD_B32 for depth clear:\n{vs_dis}");

            let ps_bin = atrium_rdna4_compiler::compile_with_fp16(
                &ps_func,
                &atrium_rdna4_compiler::Options {
                    ps_wave64: true,
                    ..Default::default()
                },
                0,
            )
            .expect("fast clear MRT PS compile");
            assert!(ps_bin.wave64_safe, "expected fast clear MRT PS (n={num_outputs}) to be wave64_safe");
            assert!(ps_bin.abi.push, "expected fast clear MRT PS to use push constants");
            let expected_exports: Vec<(u8, u8)> = (0..num_outputs as u8).map(|i| (i, 0xfu8)).collect();
            assert_eq!(ps_bin.exports, expected_exports);
            let ps_dis = atrium_rdna4_compiler::listing(&ps_bin.code);
            assert!(!ps_dis.contains('<'), "undecodable PS words:\n{ps_dis}");
            assert!(ps_dis.contains("S_LOAD_B128"), "expected S_LOAD_B128:\n{ps_dis}");
            assert!(ps_dis.contains("EXPORT"), "missing EXPORT:\n{ps_dis}");

            // Wave 36: with inline_push_constants enabled, both VS (1 dword) and PS
            // (up to 16 dwords) run cleanly via user SGPRs with zero S_LOAD.
            let inline_opts = atrium_rdna4_compiler::Options {
                inline_push_constants: true,
                ps_wave64: true,
                ..Default::default()
            };
            let vs_inline = atrium_rdna4_compiler::compile_with(&vs_func, &inline_opts)
                .expect("fast clear MRT VS inline compile");
            assert_eq!(vs_inline.abi.inline_push_dwords, 1);
            let vs_inline_dis = atrium_rdna4_compiler::listing(&vs_inline.code);
            assert!(!vs_inline_dis.contains("S_LOAD"), "unexpected VS S_LOAD:\n{vs_inline_dis}");

            let ps_inline = atrium_rdna4_compiler::compile_with_fp16(&ps_func, &inline_opts, 0)
                .expect("fast clear MRT PS inline compile");
            assert_eq!(ps_inline.abi.inline_push_dwords, (num_outputs * 4) as u8);
            assert!(ps_inline.wave64_safe);
            let ps_inline_dis = atrium_rdna4_compiler::listing(&ps_inline.code);
            assert!(!ps_inline_dis.contains("S_LOAD"), "unexpected PS S_LOAD:\n{ps_inline_dis}");
        }

        // Wave 36: pre-packed W14 MRT (MRT 0..2 FP16 pre-packed, MRT 3 scalar 1ch):
        // 28 B push = 7 inline SGPRs, zero V_CVT_PK_RTZ_F16_F32, zero S_LOAD.
        let (_, ps4_func) = build_fast_clear_mrt_gir(4, 0b0111, 0b1000);
        assert_eq!(ps4_func.push_bytes, 28);
        atrium_gir::verify::verify(&ps4_func).expect("W14 prepacked MRT4 PS GIR verify");
        let ps4_mixed = atrium_rdna4_compiler::compile_with_fp16(
            &ps4_func,
            &atrium_rdna4_compiler::Options {
                ps_wave64: true,
                inline_push_constants: true,
                ..Default::default()
            },
            0b0111,
        )
        .expect("fast clear MRT4 prepacked compile");
        assert!(ps4_mixed.wave64_safe);
        assert_eq!(ps4_mixed.abi.inline_push_dwords, 7);
        assert!(ps4_mixed.vgprs <= 8, "expected <= 8 vgprs (<= 2 Wave64 granules), got {}", ps4_mixed.vgprs);
        assert_eq!(ps4_mixed.exports, vec![(0, 0x3), (1, 0x3), (2, 0x3), (3, 0x1)]);
        let ps4_dis = atrium_rdna4_compiler::listing(&ps4_mixed.code);
        assert!(!ps4_dis.contains('<'), "undecodable mixed PS words:\n{ps4_dis}");
        assert!(!ps4_dis.contains("V_CVT_PK_RTZ_F16_F32"), "unexpected cvt_pk:\n{ps4_dis}");
        assert!(!ps4_dis.contains("S_LOAD"), "unexpected S_LOAD:\n{ps4_dis}");

        // Wave 36: single-target pre-packed FP16 fast clear (`8 B` = 2 inline SGPRs).
        let fp16_single = build_fast_clear_fp16_ps_gir();
        assert_eq!(fp16_single.push_bytes, 8);
        atrium_gir::verify::verify(&fp16_single).expect("single FP16 fast clear PS verify");
        let fp16_bin = atrium_rdna4_compiler::compile_with_fp16(
            &fp16_single,
            &atrium_rdna4_compiler::Options {
                ps_wave64: true,
                inline_push_constants: true,
                ..Default::default()
            },
            1,
        )
        .expect("single FP16 fast clear PS compile");
        assert!(fp16_bin.wave64_safe);
        assert_eq!(fp16_bin.abi.inline_push_dwords, 2);
        assert_eq!(fp16_bin.exports, vec![(0, 0x3)]);
        let fp16_dis = atrium_rdna4_compiler::listing(&fp16_bin.code);
        assert!(!fp16_dis.contains("V_CVT_PK_RTZ_F16_F32"), "unexpected cvt_pk:\n{fp16_dis}");
        assert!(!fp16_dis.contains("S_LOAD"), "unexpected S_LOAD:\n{fp16_dis}");
    }

    #[test]
    fn push_sgpr_offset_matches_build_user_sgprs() {
        use super::super::direct_wave_a::{
            build_ps_user_sgprs, build_vs_user_sgprs, ps_push_sgpr_offset, vs_push_sgpr_offset,
        };
        use atrium_rdna4_compiler::Abi;
        use std::collections::HashMap;

        let push_va = 0xdead_beef_cafe_1234u64;
        for &desc_table in &[false, true] {
            for &draw_idx in &[false, true] {
                for &view_idx in &[false, true] {
                    for &n_bufs in &[0usize, 1, 2] {
                        if desc_table && n_bufs > 0 {
                            continue;
                        }
                        let bufs: Vec<(u32, u32)> = (0..n_bufs).map(|i| (0, i as u32)).collect();
                        let mut buf_map = HashMap::new();
                        for (i, k) in bufs.iter().enumerate() {
                            buf_map.insert(*k, 0x1000_0000u64 + (i as u64) * 0x100);
                        }
                        let vs_abi = Abi::from_parts(
                            atrium_gir::Stage::Vertex,
                            bufs.clone(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            true,
                            false,
                            draw_idx,
                            view_idx,
                            desc_table,
                            2,
                            false,
                            Vec::new(),
                        );
                        let vs_sgprs = build_vs_user_sgprs(
                            &vs_abi,
                            0x2000_0000,
                            0,
                            0,
                            0,
                            &buf_map,
                            desc_table.then_some(0x3000_0000),
                            Some(push_va),
                            None,
                        )
                        .unwrap();
                        let off = vs_push_sgpr_offset(&vs_abi).unwrap() as usize;
                        assert_eq!(vs_sgprs[off], push_va as u32);
                        assert_eq!(vs_sgprs[off + 1], (push_va >> 32) as u32);

                        let ps_abi = Abi::from_parts(
                            atrium_gir::Stage::Fragment,
                            bufs,
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            Vec::new(),
                            true,
                            false,
                            false,
                            view_idx,
                            desc_table,
                            0,
                            false,
                            Vec::new(),
                        );
                        let ps_sgprs = build_ps_user_sgprs(
                            &ps_abi,
                            0,
                            &buf_map,
                            desc_table.then_some(0x4000_0000),
                            Some(push_va),
                        )
                        .unwrap();
                        let poff = ps_push_sgpr_offset(&ps_abi).unwrap() as usize;
                        assert_eq!(ps_sgprs[poff], push_va as u32);
                        assert_eq!(ps_sgprs[poff + 1], (push_va >> 32) as u32);
                    }
                }
            }
        }
    }

    #[test]
    fn wave34_inline_push_user_sgprs_pack_layout_and_offsets() {
        use super::super::direct_wave_a::{
            build_vs_user_sgprs_with_push, vs_push_sgpr_offset,
        };
        use atrium_rdna4_compiler::Abi;
        use std::collections::HashMap;

        let mut push_bytes = [0u8; 16];
        for (i, val) in [0x1122_3344u32, 0x5566_7788, 0x99aa_bbcc, 0xddee_ff00]
            .into_iter()
            .enumerate()
        {
            push_bytes[i * 4..i * 4 + 4].copy_from_slice(&val.to_le_bytes());
        }
        let vs_abi = Abi::from_parts(
            atrium_gir::Stage::Vertex,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            true,
            false,
            false,
            false,
            false,
            2,
            false,
            Vec::new(),
        )
        .with_inline_push_dwords(4);
        assert_eq!(vs_abi.push_user_sgprs_usize(), 4);
        let vs_sgprs = build_vs_user_sgprs_with_push(
            &vs_abi,
            0x2000_0000,
            0,
            0,
            0,
            &HashMap::new(),
            None,
            None,
            &push_bytes,
            None,
        )
        .unwrap();
        let off = vs_push_sgpr_offset(&vs_abi).unwrap() as usize;
        assert_eq!(
            &vs_sgprs[off..off + 4],
            &[0x1122_3344u32, 0x5566_7788, 0x99aa_bbcc, 0xddee_ff00]
        );

        let cs_abi = Abi::from_parts(
            atrium_gir::Stage::Compute,
            vec![(0, 0)],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            true,
            true,
            false,
            false,
            false,
            0,
            false,
            Vec::new(),
        )
        .with_inline_push_dwords(1);
        let mut cmap = HashMap::new();
        cmap.insert((0, 0), 0x8000_0000_1000u64);
        let cs_sgprs = build_compute_user_sgprs_with_push(
            &cs_abi,
            &cmap,
            None,
            None,
            &0x3f80_0000u32.to_le_bytes(),
            [7, 1, 1],
        )
        .unwrap();
        assert_eq!(cs_abi.push_sgpr(), Some(2));
        assert_eq!(cs_abi.num_workgroups_sgpr(), Some(3));
        assert_eq!(cs_sgprs, vec![0x1000, 0x8000, 0x3f80_0000, 7, 1, 1]);
    }

    #[test]
    fn wave35_fast_clear_compiles_with_inline_push_constants_and_zero_s_load() {
        let (vs_func, ps_func) = build_fast_clear_gir();
        let vs_bin = atrium_rdna4_compiler::compile_with_fp16(
            &vs_func,
            &atrium_rdna4_compiler::Options {
                inline_push_constants: true,
                ..Default::default()
            },
            0,
        )
        .expect("fast clear VS inline push compile");
        assert_eq!(vs_bin.abi.inline_push_dwords, 5);
        assert_eq!(vs_bin.abi.attr_ring_sgprs(), 0);
        assert_eq!(vs_bin.abi.user_sgprs(), 7);
        let vs_dis = atrium_rdna4_compiler::listing(&vs_bin.code);
        assert!(!vs_dis.contains("S_LOAD"), "expected zero SMEM S_LOAD in VS:\n{vs_dis}");

        for fp16_mask in [0u8, 1u8] {
            let ps_bin = atrium_rdna4_compiler::compile_with_fp16(
                &ps_func,
                &atrium_rdna4_compiler::Options {
                    ps_wave64: true,
                    inline_push_constants: true,
                    ..Default::default()
                },
                fp16_mask,
            )
            .expect("fast clear PS inline push compile");
            assert_eq!(ps_bin.abi.inline_push_dwords, 4);
            assert!(ps_bin.wave64_safe);
            assert_eq!(ps_bin.abi.user_sgprs(), 4);
            let ps_dis = atrium_rdna4_compiler::listing(&ps_bin.code);
            assert!(!ps_dis.contains("S_LOAD"), "expected zero SMEM S_LOAD in PS:\n{ps_dis}");
        }
    }

    #[test]
    fn clear_color_image_handles_integer_words_and_128x128_tiled_footprint() {
        use crate::tier3_rdna4::direct_wave_a::{compute_image_footprint, vk_format_to_image_kind};
        use aqueduct_gpu::ids::ResourceId;
        let rgba8_unorm = vk_format_to_image_kind(37).unwrap();
        assert_eq!(
            encode_clear_color_pixel(
                rgba8_unorm,
                [1.0f32.to_bits(), 0.0f32.to_bits(), 0.5f32.to_bits(), 1.0f32.to_bits()],
            ),
            vec![255, 0, 128, 255]
        );

        let r32_sint = vk_format_to_image_kind(99).unwrap();
        assert_eq!(
            encode_clear_color_pixel(r32_sint, [(-42i32) as u32, 0, 0, 0]),
            (-42i32).to_le_bytes().to_vec()
        );

        let rgba8_uint = vk_format_to_image_kind(41).unwrap();
        assert_eq!(
            encode_clear_color_pixel(rgba8_uint, [7, 255, 19, 250]),
            vec![7, 255, 19, 250]
        );

        let rgba32_uint = vk_format_to_image_kind(107).unwrap();
        assert_eq!(
            encode_clear_color_pixel(rgba32_uint, [1, 2, 3, 4]),
            [1u32, 2, 3, 4].into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        );

        let fp128 = compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: ResourceId(1),
            backing_region: ResourceId(0),
            region_offset: 0,
            format: 37, // VK_FORMAT_R8G8B8A8_UNORM
            width: 128,
            height: 128,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x1f,
        })
        .unwrap();
        assert!(fp128.tiled_64kb);
        assert_eq!(fp128.layout.mip_pitches, vec![0]);
        assert_eq!(fp128.layout.total_bytes, 65_536);
    }

    #[test]
    fn wave18e_aabb_blas_and_tlas_build_from_entry() {
        use crate::tier3_rdna4::direct_wave_a::{build_as_from_entry, BlasLookupInfo};
        use aqueduct_gpu::frame::{BuildAsEntry, BuildAsGeometry, BuildAsRangeInfo};
        use aqueduct_gpu::payloads::AccelerationStructureKind;
        use atrium_rdna4_rt::{AccelStructHeader, AccelStructKind, NodeType, QuantizedBvh8BoxNode, ACCEL_HEADER_BYTES, NODE_ALIGN_BYTES};

        // Two active AABBs and one inactive AABB (NaN minX) at VA 0x5000_0000 with stride 32.
        let mut aabb_buf = Vec::new();
        let push_aabb = |out: &mut Vec<u8>, min: [f32; 3], max: [f32; 3]| {
            for f in min.into_iter().chain(max) {
                out.extend_from_slice(&f.to_le_bytes());
            }
            out.extend_from_slice(&[0u8; 8]); // pad to stride=32
        };
        push_aabb(&mut aabb_buf, [0.0, 0.0, -1.0], [1.0, 1.0, 0.0]);
        push_aabb(&mut aabb_buf, [f32::NAN, 0.0, 0.0], [1.0, 1.0, 1.0]);
        push_aabb(&mut aabb_buf, [2.0, 0.0, -1.0], [3.0, 1.0, 0.0]);

        let blas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::BottomLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 1,
            scratch_address: 0x6000_0000,
            geometries: vec![BuildAsGeometry {
                geometry_type: 1, // AABBS
                flags: 0,         // non-opaque procedural
                vertex_format: 0,
                index_type: 0,
                data_address: 0x5000_0000,
                stride_or_array_of_pointers: 32,
                index_address: 0,
                transform_address: 0,
                max_vertex: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 3,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };

        let blas_va = 0x5100_0000u64;
        let built_blas = build_as_from_entry(
            &blas_entry,
            AccelerationStructureKind::Generic,
            blas_va,
            65536,
            |va, sz| {
                let off = (va - 0x5000_0000) as usize;
                Ok(aabb_buf[off..off + sz as usize].to_vec())
            },
            |_| None,
        )
        .unwrap();
        let bhdr = AccelStructHeader::from_bytes(&built_blas.bytes).unwrap();
        assert_eq!(bhdr.kind, AccelStructKind::BottomLevel);
        assert_eq!(bhdr.primitive_count, 2);
        assert_eq!(bhdr.aabb_min, [0.0, 0.0, -1.0]);
        assert_eq!(bhdr.aabb_max, [3.0, 1.0, 0.0]);
        let broot = QuantizedBvh8BoxNode::from_bytes(&built_blas.bytes[ACCEL_HEADER_BYTES..ACCEL_HEADER_BYTES + NODE_ALIGN_BYTES]).unwrap();
        assert_eq!(broot.child_count, 2);
        assert_eq!(broot.child_node_ptr(0).unwrap() & 0xf, NodeType::Procedural as u32);
        assert_eq!(broot.child_node_ptr(1).unwrap() & 0xf, NodeType::Procedural as u32);

        // Build a TLAS pointing at the procedural BLAS.
        let mut inst_bytes = [0u8; 64];
        let xf = [1.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        for (i, f) in xf.into_iter().enumerate() {
            inst_bytes[i * 4..(i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        inst_bytes[48..52].copy_from_slice(&((0xffu32 << 24) | 0u32).to_le_bytes());
        inst_bytes[52..56].copy_from_slice(&0u32.to_le_bytes());
        inst_bytes[56..64].copy_from_slice(&blas_va.to_le_bytes());

        let tlas_entry = BuildAsEntry {
            as_kind: AccelerationStructureKind::TopLevel as u32,
            flags: 0,
            mode: 0,
            src_as_id: 0,
            dst_as_id: 2,
            scratch_address: 0x6000_0000,
            geometries: vec![BuildAsGeometry {
                geometry_type: 2, // INSTANCES
                flags: 0,
                vertex_format: 0,
                index_type: 0,
                data_address: 0x5200_0000,
                stride_or_array_of_pointers: 0,
                index_address: 0,
                transform_address: 0,
                max_vertex: 0,
            }],
            ranges: vec![BuildAsRangeInfo {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }],
        };
        let built_tlas = build_as_from_entry(
            &tlas_entry,
            AccelerationStructureKind::TopLevel,
            0x5300_0000,
            65536,
            |va, sz| {
                let off = (va - 0x5200_0000) as usize;
                Ok(inst_bytes[off..off + sz as usize].to_vec())
            },
            |va| {
                (va == blas_va).then_some(BlasLookupInfo {
                    va: blas_va,
                    root_node_ptr: built_blas.root_node_ptr,
                    aabb_min: bhdr.aabb_min,
                    aabb_max: bhdr.aabb_max,
                })
            },
        )
        .unwrap();
        let thdr = AccelStructHeader::from_bytes(&built_tlas.bytes).unwrap();
        assert_eq!(thdr.kind, AccelStructKind::TopLevel);
        assert_eq!(thdr.primitive_count, 1);
    }

    #[test]
    fn wave18e_3d_linear_image_uses_gfx12_128b_row_pitch_and_256b_slice_pitch() {
        use super::super::direct_wave_a::{compute_image_footprint, image_subresource_offset};
        use aqueduct_gpu::{ids::ResourceId, payloads::ImageCreatePayload};

        let fp = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(1),
            backing_region: ResourceId(1),
            region_offset: 0,
            format: 98, // VK_FORMAT_R32_UINT
            width: 8,
            height: 8,
            depth: 2,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x08 | 0x01 | 0x02,
        })
        .unwrap();
        assert_eq!(fp.layout.mip_pitches, vec![128]);
        assert_eq!(fp.layout.one_layer_bytes, 2048);
        assert_eq!(fp.layout.total_bytes, 4096);
        assert_eq!(
            image_subresource_offset(&fp.layout, 0, 1, 2).unwrap(),
            (2048, 128, 8, 8)
        );
    }

    #[test]
    fn wave19a_dummy_fs_per_aspect_rp_raw_clears_and_d24_encode() {
        use super::super::direct_wave_a::parse_begin_render_pass;
        use atrium_rdna4_cmd::graphics::DepthStencilFormat;

        // 1. Dummy empty fragment shader SPIR-V compiles cleanly to GFX12 PS ISA.
        let dummy_fs_words: [u32; 32] = [
            0x0723_0203, 0x0001_0000, 0x0000_0000, 5, 0,
            0x0002_0011, 1,
            0x0003_000e, 0, 1,
            0x0005_000f, 4, 1, 0x6e69_616d, 0,
            0x0003_0010, 1, 7,
            0x0002_0013, 2,
            0x0003_0021, 3, 2,
            0x0005_0036, 2, 1, 0, 3,
            0x0002_00f8, 4,
            0x0001_00fd,
            0x0001_0038,
        ];
        let dummy_fs_bytes: Vec<u8> = dummy_fs_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let gir = super::super::direct_wave_a::compile_spirv_stage_to_gir(
            &dummy_fs_bytes,
            "main",
            &[],
        )
        .unwrap();
        let bin = atrium_rdna4_compiler::compile(&gir).unwrap();
        assert!(!bin.code.is_empty());

        // 2. 44-byte BeginRenderPass decodes per-aspect flags, stencil clear, raw clear_words, and area.
        let mut ext = [0u8; 44];
        ext[0..4].copy_from_slice(&3u32.to_le_bytes());
        let flags: u32 = 0x02 | 0x0100 | 0x0200 | 0x0400 | (9u32 << 16);
        ext[8..12].copy_from_slice(&flags.to_le_bytes());
        ext[12..16].copy_from_slice(&(-7i32).to_le_bytes());
        ext[28..32].copy_from_slice(&2u32.to_le_bytes());
        ext[32..36].copy_from_slice(&3u32.to_le_bytes());
        ext[36..40].copy_from_slice(&10u32.to_le_bytes());
        ext[40..44].copy_from_slice(&12u32.to_le_bytes());
        let parsed = parse_begin_render_pass(&ext).unwrap();
        assert!(!parsed.preserve);
        assert!(parsed.preserve_depth);
        assert!(!parsed.preserve_stencil);
        assert_eq!(parsed.stencil_clear, 9);
        assert_eq!(parsed.clear_words.unwrap()[0] as i32, -7);
        assert_eq!(parsed.area, Some((2, 3, 10, 12)));
        assert_eq!(parsed.layer_count, None);
        // The 48-byte form adds the pass's layer count; 0 and > 2048 refused.
        let mut ext48 = ext.to_vec();
        ext48.extend_from_slice(&2u32.to_le_bytes());
        assert_eq!(parse_begin_render_pass(&ext48).unwrap().layer_count, Some(2));
        assert_eq!(parse_begin_render_pass(&ext48).unwrap().area, Some((2, 3, 10, 12)));
        ext48[44..48].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_begin_render_pass(&ext48).is_err());
        ext48[44..48].copy_from_slice(&2049u32.to_le_bytes());
        assert!(parse_begin_render_pass(&ext48).is_err());
        assert!(parse_begin_render_pass(&ext48[..46]).is_err());
        // A depth-only pass's extent reaches the far edge of an offset area.
        assert_eq!(extent_without_color((37, 19, 666, 360)), Ok((703, 379)));
        assert!(extent_without_color((u32::MAX, 0, 1, 1)).is_err());
        // An area past the depth image is refused when the image is bound.
        let past = extent_without_color((37, 19, 1000, 600)).unwrap();
        assert!(!attachment_holds_extent((1000, 600), past));
        assert!(attachment_holds_extent((1000, 600), (703, 379)));
        assert!(!attachment_holds_extent((1000, 600), (1000, 601)));

        // 3. D24UnormS8Uint clear pixel encodes 24-bit unorm depth.
        let d24_kind = super::super::direct_wave_a::vk_format_to_image_kind(129).unwrap();
        let d24_half = super::encode_color_pixel(d24_kind, [0.5, 0.0, 0.0, 0.0]);
        assert_eq!(d24_half.len(), 4);
        assert_eq!(
            u32::from_le_bytes(d24_half.try_into().unwrap()),
            8_388_608
        );
        assert_eq!(d24_kind.depth_format(), Some(DepthStencilFormat::D24UnormS8Uint));

        // 4. R8Sint and R32G32B32A32Uint raw clear_words encoding.
        let r8s_kind = super::super::direct_wave_a::vk_format_to_image_kind(14).unwrap();
        assert_eq!(
            super::encode_clear_color_pixel(r8s_kind, [(-5i32) as u32, 0, 0, 0]),
            vec![(-5i8) as u8]
        );
        let rgba32u_kind = super::super::direct_wave_a::vk_format_to_image_kind(107).unwrap();
        let raw_u = super::encode_clear_color_pixel(rgba32u_kind, [1, 2, 3, 4]);
        assert_eq!(raw_u.len(), 16);
        assert_eq!(u32::from_le_bytes(raw_u[12..16].try_into().unwrap()), 4);

        // 5. GFX12 ADDR3_LINEAR 128B-row / 256B-slice layouts for 64x64 7-mip RGBA8 and 51x65 BC1.
        use super::super::direct_wave_a::compute_image_footprint;
        use aqueduct_gpu::{ids::ResourceId, payloads::ImageCreatePayload};
        let fp_mip = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(10),
            backing_region: ResourceId(1),
            region_offset: 0,
            format: 37, // VK_FORMAT_R8G8B8A8_UNORM
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 7,
            array_layers: 1,
            samples: 1,
            usage: 0x01 | 0x02,
        })
        .unwrap();
        assert_eq!(
            fp_mip.layout.mip_pitches,
            vec![256, 128, 128, 128, 128, 128, 128]
        );
        assert_eq!(
            fp_mip.layout.mip_offsets,
            vec![16128, 7936, 3840, 1792, 768, 256, 0]
        );

        let fp_bc1_1 = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(11),
            backing_region: ResourceId(1),
            region_offset: 0,
            format: 131, // VK_FORMAT_BC1_RGB_UNORM_BLOCK
            width: 51,
            height: 65,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage: 0x01 | 0x02,
        })
        .unwrap();
        assert_eq!(fp_bc1_1.pitch_bytes, 128);
        assert_eq!(fp_bc1_1.layout.mip_pitches, vec![128]);
        assert_eq!(fp_bc1_1.layout.total_bytes, 4352);

        let fp_bc1_2 = compute_image_footprint(&ImageCreatePayload {
            image_id: ResourceId(12),
            backing_region: ResourceId(1),
            region_offset: 0,
            format: 131,
            width: 51,
            height: 65,
            depth: 1,
            mip_levels: 2,
            array_layers: 1,
            samples: 1,
            usage: 0x01 | 0x02,
        })
        .unwrap();
        assert_eq!(fp_bc1_2.pitch_bytes, 128);
        assert_eq!(fp_bc1_2.layout.mip_pitches, vec![128, 128]);
        assert_eq!(fp_bc1_2.layout.mip_offsets, vec![2304, 0]);
        assert_eq!(fp_bc1_2.layout.total_bytes, 6656);

        let fp_bc1_7 = super::super::direct_wave_a::compute_image_layout_blocks(
            51, 65, 4, 4, 8, 7, 1, 128,
        )
        .unwrap();
        assert_eq!(fp_bc1_7.mip_offsets[0], 5376);
        assert_eq!(fp_bc1_7.mip_offsets[1], 3072);
        assert_eq!(fp_bc1_7.mip_pitches[0], 128);
        assert_eq!(fp_bc1_7.mip_pitches[1], 128);
        assert_eq!(fp_bc1_7.mip_extents[0], (51, 65));
        assert_eq!(fp_bc1_7.mip_extents[1], (25, 32));
        assert_eq!(fp_bc1_7.one_layer_bytes, 9728);
    }

    #[test]
    fn wave25_eds2_depth_bias_restore_and_scoped_pipeline_barrier() {
        use super::super::direct_wave_a::{
            extract_static_depth_bias, pipeline_barrier_needs_l1_acquire, DynamicGraphicsOverrides,
        };
        use aqueduct_gpu::{Tier2PipelineStateBlob, Tier2RasterState};
        use atrium_rdna4_cmd::graphics::GraphicsPipelineState;

        let static_blob = Tier2PipelineStateBlob {
            raster: Some(Tier2RasterState {
                depth_bias_enable: false,
                depth_bias_constant_factor: 2.5,
                depth_bias_clamp: 0.25,
                depth_bias_slope_factor: 1.5,
                ..Default::default()
            }),
            ..Default::default()
        };
        let static_bias = extract_static_depth_bias(&static_blob)
            .unwrap()
            .expect("static depth bias should be retained even when initially disabled");
        assert_eq!(static_bias.constant_factor, 2.5);
        assert_eq!(static_bias.clamp, 0.25);
        assert_eq!(static_bias.slope_factor, 1.5);

        let mut gfx_state = GraphicsPipelineState::default();
        let mut dyn_ov = DynamicGraphicsOverrides::default();
        dyn_ov.depth_bias_enable = Some(false);
        dyn_ov.apply_to(&mut gfx_state, Some(static_bias));
        assert!(gfx_state.depth_stencil.depth_bias.is_none());

        dyn_ov.depth_bias_enable = Some(true);
        dyn_ov.apply_to(&mut gfx_state, Some(static_bias));
        assert_eq!(gfx_state.depth_stencil.depth_bias, Some(static_bias));

        // Scoped PipelineBarrier L1 acquire gating:
        const TRANSFER: u32 = 0x0000_1000;
        const BOTTOM_OF_PIPE: u32 = 0x0000_2000;
        const HOST: u32 = 0x0000_4000;
        const COMPUTE_SHADER: u32 = 0x0000_0800;
        const ALL_COMMANDS: u32 = 0x0001_0000;
        assert!(!pipeline_barrier_needs_l1_acquire(TRANSFER, true));
        assert!(!pipeline_barrier_needs_l1_acquire(TRANSFER | HOST | BOTTOM_OF_PIPE, true));
        assert!(pipeline_barrier_needs_l1_acquire(TRANSFER, false));
        assert!(pipeline_barrier_needs_l1_acquire(0, true));
        assert!(pipeline_barrier_needs_l1_acquire(COMPUTE_SHADER, true));
        assert!(pipeline_barrier_needs_l1_acquire(ALL_COMMANDS, true));
    }

    #[test]
    fn wave29_descriptor_array_destroyed_unused_slots_leave_slab_zeroed() {
        use super::super::direct_wave_a::{
            pack_full_descriptor_table_with_arrays, BoundDescriptors, ImageDescSource,
        };
        use aqueduct_gpu::frame::{
            DESCRIPTOR_TYPE_SAMPLER, DESCRIPTOR_TYPE_STORAGE_BUFFER, DESCRIPTOR_TYPE_STORAGE_IMAGE,
        };
        use aqueduct_gpu::DescriptorWrite;
        use atrium_gir::{DescriptorArrayDecl, DescriptorArrayKind, Stage};
        use atrium_rdna4_cmd::descriptors::{
            ImageFormat, ImageViewType, SamplerDescParams, build_sampler_descriptor, SW_MODE_LINEAR,
        };
        use atrium_rdna4_compiler::Abi;

        let mut bound = BoundDescriptors::default();
        // Element 0 points to live buffer 10; element 1 points to destroyed buffer 99.
        bound
            .apply_array_write(
                0,
                0,
                0,
                &[
                    DescriptorWrite {
                        binding: 0,
                        descriptor_type: DESCRIPTOR_TYPE_STORAGE_BUFFER,
                        buffer_id: 10,
                        image_id: 0,
                        sampler_id: 0,
                        offset: 64,
                        range: 128,
                    },
                    DescriptorWrite {
                        binding: 0,
                        descriptor_type: DESCRIPTOR_TYPE_STORAGE_BUFFER,
                        buffer_id: 99,
                        image_id: 0,
                        sampler_id: 0,
                        offset: 0,
                        range: 128,
                    },
                ],
                |bid, off| match bid {
                    10 => Ok((0x2000_0000 + off, 4096)),
                    _ => Err(format!("missing buffer {bid}")),
                },
            )
            .expect("destroyed array buffer slot should become None");

        // Storage image array: slot 0 live (11), slot 1 destroyed (98).
        bound
            .apply_array_write(
                0,
                1,
                0,
                &[
                    DescriptorWrite {
                        binding: 1,
                        descriptor_type: DESCRIPTOR_TYPE_STORAGE_IMAGE,
                        buffer_id: 0,
                        image_id: 11,
                        sampler_id: 0,
                        offset: 0,
                        range: 0,
                    },
                    DescriptorWrite {
                        binding: 1,
                        descriptor_type: DESCRIPTOR_TYPE_STORAGE_IMAGE,
                        buffer_id: 0,
                        image_id: 98,
                        sampler_id: 0,
                        offset: 0,
                        range: 0,
                    },
                ],
                |_, _| Ok((0, 0)),
            )
            .unwrap();

        // Sampler array: slot 0 live (21), slot 1 destroyed (97).
        bound
            .apply_array_write(
                0,
                2,
                0,
                &[
                    DescriptorWrite {
                        binding: 2,
                        descriptor_type: DESCRIPTOR_TYPE_SAMPLER,
                        buffer_id: 0,
                        image_id: 0,
                        sampler_id: 21,
                        offset: 0,
                        range: 0,
                    },
                    DescriptorWrite {
                        binding: 2,
                        descriptor_type: DESCRIPTOR_TYPE_SAMPLER,
                        buffer_id: 0,
                        image_id: 0,
                        sampler_id: 97,
                        offset: 0,
                        range: 0,
                    },
                ],
                |_, _| Ok((0, 0)),
            )
            .unwrap();

        let f = atrium_gir::Function {
            name: "arr".into(),
            stage: Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![
                DescriptorArrayDecl {
                    set: 0,
                    binding: 0,
                    kind: DescriptorArrayKind::Buffer,
                    max_count: Some(2),
                },
                DescriptorArrayDecl {
                    set: 0,
                    binding: 1,
                    kind: DescriptorArrayKind::StorageImage,
                    max_count: Some(2),
                },
                DescriptorArrayDecl {
                    set: 0,
                    binding: 2,
                    kind: DescriptorArrayKind::Sampler,
                    max_count: Some(2),
                },
            ],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let abi = Abi::for_function(&f);

        let mut slabs: Vec<Vec<u8>> = Vec::new();
        let samp_desc = build_sampler_descriptor(&SamplerDescParams::default()).unwrap();
        let live_img = ImageDescSource {
            va: 0x3000_0000,
            width: 4,
            height: 4,
            pitch_bytes: 256,
            format: ImageFormat::Rgba8Unorm,
            view_type: ImageViewType::Tex2D,
            base_level: 0,
            last_level: 0,
            mip_levels: 1,
            array_layers: 1,
            base_array_layer: 0,
            byte_size: Some(256 * 4),
            allow_storage: true,
            sw_mode: SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        };
        let table = pack_full_descriptor_table_with_arrays(
            &abi,
            &bound,
            |iid| match iid {
                11 => Ok(live_img),
                _ => Err(format!("missing image {iid}")),
            },
            |sid| match sid {
                21 => Ok(samp_desc),
                _ => Err(format!("missing sampler {sid}")),
            },
            |aid| Err(format!("missing accel {aid}")),
            |bytes| {
                let va = 0x5000_0000 + (slabs.len() as u64) * 0x1000;
                slabs.push(bytes.to_vec());
                Ok(va)
            },
        )
        .expect("destroyed unused array elements must leave slab zeroed instead of erroring");
        assert!(!table.is_empty());
        assert_eq!(slabs.len(), 3);
        assert_eq!(u64::from_le_bytes(slabs[0][0..8].try_into().unwrap()), 0x2000_0040);
        assert_eq!(u64::from_le_bytes(slabs[0][8..16].try_into().unwrap()), 0);
        assert_ne!(&slabs[1][0..32], &[0u8; 32]);
        assert_eq!(&slabs[1][32..64], &[0u8; 32]);
        assert_eq!(&slabs[2][0..16], &bytemuck_like_u32_to_bytes(&samp_desc));
        assert_eq!(&slabs[2][16..32], &[0u8; 16]);

        // Acceleration structure array: slot 0 live (31 -> 0x4000_1200), slot 1 empty/destroyed (0).
        use aqueduct_gpu::DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR;
        use super::super::direct_wave_a::AccelDescSource;
        bound
            .apply_array_write(
                0,
                3,
                0,
                &[
                    DescriptorWrite {
                        binding: 3,
                        descriptor_type: DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR,
                        buffer_id: 31,
                        image_id: 0,
                        sampler_id: 0,
                        offset: 0,
                        range: 0,
                    },
                    DescriptorWrite {
                        binding: 3,
                        descriptor_type: DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR,
                        buffer_id: 99,
                        image_id: 0,
                        sampler_id: 0,
                        offset: 0,
                        range: 0,
                    },
                ],
                |_, _| Ok((0, 0)),
            )
            .unwrap();
        let mut f_as = f.clone();
        f_as.descriptor_arrays.push(DescriptorArrayDecl {
            set: 0,
            binding: 3,
            kind: DescriptorArrayKind::AccelerationStructure,
            max_count: Some(2),
        });
        let abi_as = Abi::for_function(&f_as);
        let mut slabs_as: Vec<Vec<u8>> = Vec::new();
        pack_full_descriptor_table_with_arrays(
            &abi_as,
            &bound,
            |iid| match iid {
                11 => Ok(live_img),
                _ => Err(format!("missing image {iid}")),
            },
            |sid| match sid {
                21 => Ok(samp_desc),
                _ => Err(format!("missing sampler {sid}")),
            },
            |aid| match aid {
                31 => Ok(AccelDescSource {
                    va: 0x4000_1200,
                    size_bytes: 4096,
                }),
                _ => Err(format!("missing accel {aid}")),
            },
            |bytes| {
                let va = 0x6000_0000 + (slabs_as.len() as u64) * 0x1000;
                slabs_as.push(bytes.to_vec());
                Ok(va)
            },
        )
        .expect("AS array slab packing with destroyed slot succeeds");
        assert_eq!(slabs_as.len(), 4);
        assert_eq!(u64::from_le_bytes(slabs_as[3][0..8].try_into().unwrap()), 0x4000_1200);
        assert_eq!(u64::from_le_bytes(slabs_as[3][8..16].try_into().unwrap()), 0);

        fn bytemuck_like_u32_to_bytes(d: &[u32; 4]) -> [u8; 16] {
            let mut out = [0u8; 16];
            for (i, w) in d.iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            out
        }
    }

    #[test]
    fn wave38_dcc_descriptor_word6_packing() {
        use super::super::direct_wave_a::{
            pack_full_descriptor_table_with_arrays, BoundDescriptors, ImageDescSource,
        };
        use atrium_gir::Stage;
        use atrium_rdna4_cmd::descriptors::{
            ImageFormat, ImageUsage, ImageViewType, SW_MODE_64KB_2D,
        };
        use atrium_rdna4_compiler::Abi;

        let func = atrium_gir::Function {
            name: "dcc_img".into(),
            stage: Stage::Compute,
            local_size: [64, 1, 1],
            inputs: vec![],
            outputs: vec![],
            types: vec![],
            privates: vec![],
            buffers: vec![],
            push_bytes: 0,
            workgroup_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: atrium_gir::Region::default(),
        };
        let mut abi = Abi::for_function(&func);
        abi.images.push((0, 0));
        abi.images.push((0, 1));
        abi.descriptor_table = true;

        let mut bound = BoundDescriptors::default();
        bound.images.insert((0, 0), (1, ImageUsage::Sampled));
        bound.images.insert((0, 1), (2, ImageUsage::Storage));

        let src = ImageDescSource {
            va: 0x2_0000_0000,
            width: 1920,
            height: 1080,
            pitch_bytes: 0,
            format: ImageFormat::R32Uint,
            view_type: ImageViewType::Tex2D,
            base_level: 0,
            last_level: 0,
            mip_levels: 1,
            array_layers: 1,
            base_array_layer: 0,
            byte_size: Some(16_711_680),
            allow_storage: true,
            sw_mode: SW_MODE_64KB_2D,
            samples: 1,
            dcc: true,
            swizzle_override: None,
            htile_va: None,
        };
        let table = pack_full_descriptor_table_with_arrays(
            &abi,
            &bound,
            |_| Ok(src),
            |_| unreachable!(),
            |_| unreachable!(),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(table.len(), 64);
        let w6_sampled = u32::from_le_bytes(table[24..28].try_into().unwrap());
        let w6_storage = u32::from_le_bytes(table[56..60].try_into().unwrap());
        assert_eq!(w6_sampled, 0x0024_8000);
        assert_eq!(w6_storage, 0x0034_8000);
    }

    #[test]
    fn wave39_divisor_bounds_and_unused_depth_stencil_masking() {
        use super::super::direct_wave_a::{convert_vertex_attributes, validate_draw_vertex_bounds};
        use aqueduct_gpu::{
            Tier2DepthState, Tier2PipelineStateBlob, Tier2StencilState, VertexAttributeDesc,
            VertexBindingDesc, VertexFormat, VertexInputState,
        };
        use atrium_rdna4_cmd::graphics::GraphicsPipelineState;

        let blob = Tier2PipelineStateBlob {
            vertex_input: VertexInputState {
                bindings: vec![
                    VertexBindingDesc { binding: 0, stride: 16, per_instance: true },
                    VertexBindingDesc { binding: 1, stride: 16, per_instance: true },
                ],
                attributes: vec![
                    VertexAttributeDesc { location: 0, binding: 0, format: VertexFormat::R32g32b32a32Sfloat, offset: 0 },
                    VertexAttributeDesc { location: 1, binding: 1, format: VertexFormat::R32g32b32a32Sfloat, offset: 0 },
                ],
            },
            binding_divisors: vec![(0, 0), (1, 3)],
            ..Default::default()
        };
        let attrs = convert_vertex_attributes(&blob).unwrap();
        assert_eq!(attrs[0].divisor, 0);
        assert_eq!(attrs[1].divisor, 3);

        let mut vbs = HashMap::new();
        // binding 0 (divisor=0, first_instance=2 -> needs elem 2 -> 48B)
        vbs.insert(0u32, (0x1000_0000, 48u64));
        // binding 1 (divisor=3, instance_count=7 -> eff_inst=(6/3)+1=3, first_instance=1 -> 4*16=64B)
        vbs.insert(1u32, (0x2000_0000, 64u64));
        assert!(validate_draw_vertex_bounds(&attrs, &[0, 1], &vbs, 0, 3, 2, 7, false, 0).is_err());
        // With binding 0 first_instance=1 (needs 32B <= 48B), binding 1 at first_instance=1 + count=7 (64B <= 64B) fits:
        assert!(validate_draw_vertex_bounds(&attrs, &[0, 1], &vbs, 0, 3, 1, 7, false, 0).is_ok());
        // Adding an 8th instance raises eff_inst to (7/3)+1=3 -> still fits, 10th -> (9/3)+1=4 -> OOB:
        assert!(validate_draw_vertex_bounds(&attrs, &[0, 1], &vbs, 0, 3, 1, 10, false, 0).is_err());

        let ds_blob = Tier2PipelineStateBlob {
            depth: Some(Tier2DepthState { test_enable: true, write_enable: true, bounds_test_enable: true, ..Default::default() }),
            stencil: Some(Tier2StencilState { test_enable: true, ..Default::default() }),
            depth_attachment_unused: true,
            stencil_attachment_unused: true,
            ..Default::default()
        };
        let mut gfx = GraphicsPipelineState {
            vs_va: 0x1000,
            ps_va: 0x2000,
            vs_vgprs: 4,
            ps_vgprs: 4,
            vs_lds_bytes: 0,
            ps_lds_bytes: 0,
            vs_scratch: false,
            ps_scratch: false,
            scratch: None,
            vs_user_sgprs: Vec::new(),
            ps_user_sgprs: Vec::new(),
            vs_export_count: 0,
            varyings: Vec::new(),
            ps_input_ena: 0,
            ps_writes_depth: false,
            ps_writes_sample_mask: false,
            ps_early_fragment_tests: false,
            ps_writes_memory: false,
            ps_uses_kill: false,
            ps_primitive_id: false,
            vs_base_vertex_sgpr_offset: Some(0),
            vs_draw_index_sgpr_offset: None,
            vs_view_index_sgpr_offset: None,
            ps_view_index_sgpr_offset: None,
            topology: atrium_rdna4_cmd::graphics::PrimitiveTopology::TriangleList,
            primitive_restart_enable: false,
            primitive_restart_index: u32::MAX,
            rasterizer: atrium_rdna4_cmd::graphics::RasterizerState::default(),
            depth_stencil: atrium_rdna4_cmd::graphics::DepthStencilState {
                depth_test_enable: ds_blob.depth.unwrap().test_enable,
                depth_write_enable: ds_blob.depth.unwrap().write_enable,
                depth_bounds_test_enable: ds_blob.depth.unwrap().bounds_test_enable,
                stencil_test_enable: ds_blob.stencil.unwrap().test_enable,
                ..Default::default()
            },
            blend_attachments: Vec::new(),
            blend_constants: [0.0; 4],
            logic_op_enable: false,
            logic_op: atrium_rdna4_cmd::graphics::LogicOp::Copy,
            sample_count: 1,
            ps_fp16_export_mask: 0,
            ps_col_export_comps: [0; atrium_rdna4_cmd::graphics::MAX_COLOR_ATTACHMENTS],
            ps_wave32: true,
            ps_sched_tune: false,
        };
        super::super::direct_wave_a::mask_unused_depth_stencil(
            &mut gfx,
            ds_blob.depth_attachment_unused,
            ds_blob.stencil_attachment_unused,
        );
        assert!(!gfx.depth_stencil.depth_test_enable);
        assert!(!gfx.depth_stencil.depth_write_enable);
        assert!(!gfx.depth_stencil.depth_bounds_test_enable);
        assert!(!gfx.depth_stencil.stencil_test_enable);
    }

    #[test]
    fn wave39_compute_mrt_remap_and_blend_compaction() {
        use super::{compact_blend_attachments, compute_mrt_remap};
        use atrium_rdna4_cmd::graphics::BlendAttachmentState;

        let id = |n: u32| Some(aqueduct_gpu::ids::ResourceId(n));
        assert_eq!(compute_mrt_remap(&[id(1), id(2)]), ([0, 1, 2, 3], vec![0, 1]));
        assert_eq!(
            compute_mrt_remap(&[id(1), None, id(3), None]),
            ([0, 0xff, 1, 0xff], vec![0, 2])
        );
        assert_eq!(
            compute_mrt_remap(&[None, id(2), None, id(4)]),
            ([0xff, 0, 0xff, 1], vec![1, 3])
        );
        assert_eq!(compute_mrt_remap(&[None, None]), ([0xff; 4], Vec::new()));

        let blend: Vec<BlendAttachmentState> = [0x1u8, 0x2, 0x4, 0x8]
            .into_iter()
            .map(|m| BlendAttachmentState { color_write_mask: m, ..Default::default() })
            .collect();
        let compacted = compact_blend_attachments(&blend, &[1, 3]);
        assert_eq!(compacted.len(), 2);
        assert_eq!(compacted[0].color_write_mask, 0x2);
        assert_eq!(compacted[1].color_write_mask, 0x8);
    }

    #[test]
    fn wave40_color_write_enable_before_sparse_mrt_compaction() {
        use super::{compact_blend_attachments, compute_mrt_remap};
        use super::super::direct_wave_a::apply_color_write_enable_mask;
        use atrium_rdna4_cmd::graphics::BlendAttachmentState;

        let id = |n: u32| Some(aqueduct_gpu::ids::ResourceId(n));
        let color_ids = [None, id(10), None, id(20)];
        let (_, active_slots) = compute_mrt_remap(&color_ids);
        let mut blend = vec![BlendAttachmentState { color_write_mask: 0xf, ..Default::default() }; 4];
        // Disable logical slot 1, keep logical slot 3 enabled.
        apply_color_write_enable_mask(&mut blend, color_ids.len(), 0b1000);
        let compacted = compact_blend_attachments(&blend, &active_slots);
        assert_eq!(compacted.len(), 2);
        assert_eq!(compacted[0].color_write_mask, 0x0);
        assert_eq!(compacted[1].color_write_mask, 0xf);
    }

    #[test]
    fn wave45_d32_s8_view_aspect_mask_selection() {
        use atrium_rdna4_cmd::descriptors::ImageFormat as CmdImageFormat;

        let kind = super::super::direct_wave_a::vk_format_to_image_kind(130)
            .expect("D32_SFLOAT_S8_UINT supported");
        assert_eq!(
            super::resolve_view_desc_format(kind, 0),
            Some(CmdImageFormat::D32Sfloat)
        );
        assert_eq!(
            super::resolve_view_desc_format(kind, 2),
            Some(CmdImageFormat::D32Sfloat)
        );
        assert_eq!(
            super::resolve_view_desc_format(kind, 4),
            Some(CmdImageFormat::R8Uint)
        );
    }
}

pub(crate) fn resolve_view_desc_format(
    kind: super::direct_wave_a::DirectImageKind,
    aspect_mask: u32,
) -> Option<atrium_rdna4_cmd::descriptors::ImageFormat> {
    use super::direct_wave_a::DirectImageKind;
    use atrium_rdna4_cmd::{descriptors::ImageFormat as CmdImageFormat, graphics::DepthStencilFormat};

    match (kind.desc_format(), kind) {
        (Some(f), _) => Some(f),
        (
            None,
            DirectImageKind::DepthStencil {
                db_format: DepthStencilFormat::D32SfloatS8Uint,
                has_stencil: true,
                ..
            },
        ) if aspect_mask == 4 => Some(CmdImageFormat::R8Uint),
        (
            None,
            DirectImageKind::DepthStencil {
                db_format: DepthStencilFormat::D32SfloatS8Uint,
                ..
            },
        ) if aspect_mask == 0 || (aspect_mask & 2) != 0 => Some(CmdImageFormat::D32Sfloat),
        _ => None,
    }
}

pub(crate) fn compact_blend_attachments(
    orig: &[atrium_rdna4_cmd::graphics::BlendAttachmentState],
    active_slots: &[usize],
) -> Vec<atrium_rdna4_cmd::graphics::BlendAttachmentState> {
    active_slots
        .iter()
        .map(|&idx| orig.get(idx).copied().unwrap_or_default())
        .collect()
}
