//! Shared GFX10.3 & GFX12 PM4 command and descriptor builder.
//!
//! Built directly on `atrium-rdna4-cmd` (zero Vulkan, zero compiler deps,
//! `#![forbid(unsafe_code)]`) and executed identically on both `--backend gpu`
//! and `--backend cpu` so host CI exercises real PM4 emission on every pass.

#![forbid(unsafe_code)]

use atrium_gpu_native_proto::{
    BlendMode, CompiledShader, PipelineCreateDesc, ShaderAbi, ShaderManifest, ShaderTarget,
    VaryingInterp as ProtoVaryingInterp,
};
use atrium_rdna4_cmd::descriptors::{
    build_image_descriptor, build_image_descriptor_gfx10, build_sampler_descriptor,
    build_sampler_descriptor_gfx10, gfx10_htile_clear_word, DescriptorTableBuilder,
    DescriptorTableLayout, ImageDescParams, ImageFormat, ImageUsage, ImageViewType,
    SamplerAddressMode, SamplerDescParams, SamplerFilter, SamplerMipmapMode,
    GFX12_LINEAR_ROW_ALIGN_BYTES, IMAGE_ALIGN_BYTES, SW_MODE_64KB_2D, SW_MODE_LINEAR,
};
use atrium_rdna4_cmd::graphics::{
    BlendAttachmentState, BlendFactor, BlendOp, ColorAttachment, ColorFormat, CompareOp, CullMode,
    DepthHtile, DepthStencilAttachment, DepthStencilFormat, DepthStencilState, FrontFace,
    GraphicsPipelineState, IndexType, PolygonMode, PrimitiveTopology, RasterizerState,
    RenderPassBuilder, RenderPassDesc, Scissor, VaryingDesc, VaryingInterp, Viewport,
    MAX_COLOR_ATTACHMENTS,
};
use atrium_rdna4_cmd::{gfx10, Blob, Dispatch, IndirectDispatch};

use crate::Kept;

/// Built-in GFX12 Null PS: `EXPORT tgt=0, en=0, done=1 ; S_ENDPGM`.
///
/// Required for depth-only / shadow passes where `PipelineCreateDesc::fragment`
/// is `None`, because `RenderPassBuilder::set_pipeline` mandates a valid
/// 256B-aligned `ps_va` and RDNA hardware requires a `DONE=1` export.
pub const NULL_PS_GFX12: [u32; 3] = [0xf800_0800, 0x0000_0000, 0xbfb0_0000];

/// Built-in GFX10.3 (`gfx1036`) Null PS:
/// `EXP tgt=9 (TGT_NULL), en=0, compr=0, done=1, vm=1 ; S_ENDPGM ; 64x S_CODE_END`.
pub const NULL_PS_GFX10: [u32; 67] = {
    let mut d = [0xbf9f_0000u32; 67]; // S_CODE_END
    d[0] = 0xf800_1890; // EXP tgt=9, done=1, vm=1
    d[1] = 0x0000_0000;
    d[2] = 0xbf81_0000; // S_ENDPGM
    d
};

/// Return the built-in Null PS machine code dwords for `target`.
pub const fn null_ps_dwords(target: ShaderTarget) -> &'static [u32] {
    match target {
        ShaderTarget::Gfx12 => &NULL_PS_GFX12,
        ShaderTarget::Gfx1036 => &NULL_PS_GFX10,
    }
}

/// Kind of hardware sub-pass being encoded into a `RenderPassBuilder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubpassKind {
    /// Forward-Z (`CompareOp::Less`, clear `1.0`) depth-only shadow pass.
    Shadow,
    /// Reverse-Z (`CompareOp::Greater`, clear `0.0`) depth-only scene pre-pass.
    DepthPrepass,
    /// Step 1.4 Reverse-Z Visibility Buffer raster pass (`Rg32Uint` MRT0 + `D32Sfloat`).
    VisBuf,
    /// Reverse-Z scene colour pass (`Kept::{All, Colour, Shown}`).
    ///
    /// `lean_shown_remapped` applies when `kept == Kept::Shown` and indicates
    /// the pass-level attachment list uses a single `[SHOWN]` slot (all
    /// non-blended draws export `SHOWN` at MRT0 via `[0xff, 0, 0xff, 0xff]`).
    SceneColour {
        kept: Kept,
        lean_shown_remapped: bool,
    },
    /// Full-screen sRGB presentation pass into `SHOWN` (`Rgba8Unorm`).
    Show,
}

/// Validate and compute pass-level `lean_shown_remapped` across all non-blended
/// draws in a `Kept::Shown` scene pass.
///
/// Returns `Ok(true)` iff `kept == Kept::Shown`, there is at least one
/// non-blended draw with a fragment shader, and EVERY non-blended draw uses
/// `mrt_remap == [0xff, 0, 0xff, 0xff]`. Returns `Err` if a single `Kept::Shown`
/// pass mixes lean `[0xff, 0, 0xff, 0xff]` and default non-blended fragment shaders.
pub fn resolve_lean_shown_remapped<'a, I>(
    kept: Kept,
    draws: I,
) -> Result<bool, &'static str>
where
    I: IntoIterator<Item = (&'a PipelineCreateDesc, Option<&'a CompiledShader>)>,
{
    if kept != Kept::Shown {
        return Ok(false);
    }
    let mut saw_lean = false;
    let mut saw_default = false;
    for (desc, fs) in draws {
        if desc.blend.is_some() {
            continue;
        }
        if let Some(frag) = fs {
            if frag.manifest.mrt_remap == [0xff, 0, 0xff, 0xff] {
                saw_lean = true;
            } else {
                saw_default = true;
            }
        }
    }
    if saw_lean && saw_default {
        return Err(
            "Kept::Shown pass cannot mix lean [0xff, 0, 0xff, 0xff] and default mrt_remap non-blended fragment shaders",
        );
    }
    Ok(saw_lean)
}

/// Linear mip-chain hardware byte layout (smallest-mip-first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinearMipLayout {
    /// Byte offset of each mip level `0..mip_levels` within the backing BO.
    pub mip_offsets: Vec<u64>,
    /// Row stride in bytes of each mip level `0..mip_levels`.
    pub mip_row_pitches: Vec<u32>,
    /// Logical `(width, height)` of each mip level `0..mip_levels`.
    pub mip_extents: Vec<(u32, u32)>,
    /// Total byte size of the mip chain.
    pub total_bytes: u64,
}

/// Compute the hardware linear mip-chain layout matching GFX10.3 / GFX12 addrlib.
///
/// Multi-mip linear chains are laid out **smallest-mip-first** (`level N-1` at
/// offset `0`, `level 0` at the highest offset) using `ShiftCeil` dimensions:
/// `hw_dim = ((dim - 1) >> level) + 1`.
pub fn compute_linear_mip_layout(
    width: u32,
    height: u32,
    bpp: u32,
    mip_levels: u32,
    gfx10: bool,
) -> Result<LinearMipLayout, &'static str> {
    if width == 0 || height == 0 || bpp == 0 || mip_levels == 0 {
        return Err("linear mip layout dimensions and bpp must be non-zero");
    }
    if mip_levels > 32 {
        return Err("mip_levels exceeds 32");
    }
    let levels_usize = mip_levels as usize;
    let mut mip_row_pitches = Vec::with_capacity(levels_usize);
    let mut mip_extents = Vec::with_capacity(levels_usize);
    let mut mip_slice_bytes = Vec::with_capacity(levels_usize);
    let mut mip_offsets = vec![0u64; levels_usize];

    if mip_levels == 1 {
        let row_pitch = width
            .checked_mul(bpp)
            .and_then(|b| b.checked_next_multiple_of(IMAGE_ALIGN_BYTES as u32))
            .ok_or("linear mip 0 row pitch overflow")?;
        let slice_pitch = u64::from(row_pitch)
            .checked_next_multiple_of(IMAGE_ALIGN_BYTES)
            .ok_or("linear mip 0 slice pitch overflow")?;
        let total = slice_pitch
            .checked_mul(u64::from(height))
            .ok_or("linear mip 0 total bytes overflow")?;
        mip_row_pitches.push(row_pitch);
        mip_extents.push((width, height));
        return Ok(LinearMipLayout {
            mip_offsets,
            mip_row_pitches,
            mip_extents,
            total_bytes: total,
        });
    }

    let row_align = if gfx10 {
        IMAGE_ALIGN_BYTES as u32
    } else {
        GFX12_LINEAR_ROW_ALIGN_BYTES as u32
    };

    for level in 0..mip_levels {
        let lw = (width >> level).max(1);
        let lh = (height >> level).max(1);
        let hw_lw = ((width - 1) >> level) + 1;
        let hw_lh = ((height - 1) >> level) + 1;
        let row_pitch = hw_lw
            .checked_mul(bpp)
            .and_then(|b| b.checked_next_multiple_of(row_align))
            .ok_or("linear mip row pitch overflow")?;
        let slice_pitch = u64::from(row_pitch)
            .checked_next_multiple_of(IMAGE_ALIGN_BYTES)
            .ok_or("linear mip slice pitch overflow")?;
        let level_bytes = slice_pitch
            .checked_mul(u64::from(hw_lh))
            .ok_or("linear mip level bytes overflow")?;
        mip_row_pitches.push(row_pitch);
        mip_extents.push((lw, lh));
        mip_slice_bytes.push(level_bytes);
    }

    let mut cursor = 0u64;
    for level in (0..levels_usize).rev() {
        mip_offsets[level] = cursor;
        cursor = cursor
            .checked_add(mip_slice_bytes[level])
            .ok_or("linear mip chain total bytes overflow")?;
    }

    Ok(LinearMipLayout {
        mip_offsets,
        mip_row_pitches,
        mip_extents,
        total_bytes: cursor,
    })
}

/// Scatter packed RGBA8 levels (`level 0, level 1, ...`) into a zeroed linear
/// mip-chain buffer arranged smallest-mip-first according to `layout`.
pub fn scatter_rgba8_mips(
    packed: &[u8],
    levels: &[(u32, u32)],
    layout: &LinearMipLayout,
    dst: &mut [u8],
) -> Result<(), &'static str> {
    if levels.len() != layout.mip_offsets.len() {
        return Err("mip level count mismatch during scatter");
    }
    if (dst.len() as u64) < layout.total_bytes {
        return Err("destination buffer smaller than linear mip layout");
    }
    dst.fill(0);

    let mut src_off: usize = 0;
    for (lvl, &(lw, lh)) in levels.iter().enumerate() {
        let row_bytes = (lw as usize)
            .checked_mul(4)
            .ok_or("mip row byte length overflow")?;
        let dst_base = usize::try_from(layout.mip_offsets[lvl])
            .map_err(|_| "mip offset overflow")?;
        let dst_pitch = layout.mip_row_pitches[lvl] as usize;
        for y in 0..(lh as usize) {
            let src_end = src_off
                .checked_add(row_bytes)
                .ok_or("packed mip offset overflow")?;
            let src_row = packed
                .get(src_off..src_end)
                .ok_or("packed mip data truncated")?;
            let dst_row_start = y
                .checked_mul(dst_pitch)
                .and_then(|o| dst_base.checked_add(o))
                .ok_or("destination mip row offset overflow")?;
            let dst_row_end = dst_row_start
                .checked_add(row_bytes)
                .ok_or("destination mip row end overflow")?;
            let dst_row = dst
                .get_mut(dst_row_start..dst_row_end)
                .ok_or("destination mip row out of bounds")?;
            dst_row.copy_from_slice(src_row);
            src_off = src_end;
        }
    }
    Ok(())
}

/// Build a GFX12 4-dword NGG attribute ring buffer descriptor for `rings_va`.
pub fn attr_ring_descriptor(rings_va: u64, slots: u8) -> [u32; 4] {
    let stride = 16u32 * u32::from(slots.max(1));
    [
        rings_va as u32,
        ((rings_va >> 32) as u32) | (stride << 16) | (3 << 30),
        u32::MAX,
        4 | (5 << 3) | (6 << 6) | (7 << 9) | (63 << 12) | (2 << 21) | (3 << 28),
    ]
}

/// Build an 8-dword `SQ_IMG_RSRC` descriptor dispatched by `target`.
pub fn build_target_image_descriptor(
    target: ShaderTarget,
    params: &ImageDescParams,
) -> Result<[u32; 8], &'static str> {
    match target {
        ShaderTarget::Gfx12 => build_image_descriptor(params),
        ShaderTarget::Gfx1036 => build_image_descriptor_gfx10(params),
    }
}

/// Build a 4-dword `SQ_IMG_SAMP` descriptor dispatched by `target`.
pub fn build_target_sampler_descriptor(
    target: ShaderTarget,
    params: &SamplerDescParams,
) -> Result<[u32; 4], &'static str> {
    let mut adjusted = *params;
    if target.is_gfx10() {
        adjusted.min_lod = adjusted.min_lod.clamp(0.0, 15.0);
        adjusted.max_lod = adjusted.max_lod.clamp(0.0, 15.0);
    }
    match target {
        ShaderTarget::Gfx12 => build_sampler_descriptor(&adjusted),
        ShaderTarget::Gfx1036 => build_sampler_descriptor_gfx10(&adjusted),
    }
}

/// Sampler parameters for material textures (`set 1, bindings 0..4` in scene/cut).
pub fn material_sampler_params(target: ShaderTarget, mip_levels: u32) -> SamplerDescParams {
    let max_lod = if mip_levels > 1 {
        ((mip_levels - 1) as f32).min(if target.is_gfx10() { 15.0 } else { 17.0 })
    } else {
        0.0
    };
    SamplerDescParams {
        mag_filter: SamplerFilter::Linear,
        min_filter: SamplerFilter::Linear,
        mipmap_mode: if mip_levels > 1 {
            SamplerMipmapMode::Linear
        } else {
            SamplerMipmapMode::None
        },
        address_mode_u: SamplerAddressMode::Repeat,
        address_mode_v: SamplerAddressMode::Repeat,
        address_mode_w: SamplerAddressMode::Repeat,
        min_lod: 0.0,
        max_lod,
        ..Default::default()
    }
}

/// Sampler parameters for shadow maps, `sorted` cells, and the 1:1 `show` pass.
pub fn nearest_clamp_sampler_params() -> SamplerDescParams {
    SamplerDescParams {
        mag_filter: SamplerFilter::Nearest,
        min_filter: SamplerFilter::Nearest,
        mipmap_mode: SamplerMipmapMode::None,
        address_mode_u: SamplerAddressMode::ClampToEdge,
        address_mode_v: SamplerAddressMode::ClampToEdge,
        address_mode_w: SamplerAddressMode::ClampToEdge,
        min_lod: 0.0,
        max_lod: 0.0,
        ..Default::default()
    }
}

/// Bilinear clamp-to-edge sampler parameters for dynamic-resolution `show` upscaling.
pub fn linear_clamp_sampler_params() -> SamplerDescParams {
    SamplerDescParams {
        mag_filter: SamplerFilter::Linear,
        min_filter: SamplerFilter::Linear,
        mipmap_mode: SamplerMipmapMode::None,
        address_mode_u: SamplerAddressMode::ClampToEdge,
        address_mode_v: SamplerAddressMode::ClampToEdge,
        address_mode_w: SamplerAddressMode::ClampToEdge,
        min_lod: 0.0,
        max_lod: 0.0,
        ..Default::default()
    }
}

/// Build an `ImageDescParams` for a linear RGBA8 texture (`plain` = UNORM, else SRGB).
pub fn rgba8_texture_image_params(
    va: u64,
    width: u32,
    height: u32,
    mip_levels: u32,
    plain: bool,
    byte_size: u64,
) -> ImageDescParams {
    ImageDescParams {
        va,
        width,
        height,
        format: if plain {
            ImageFormat::Rgba8Unorm
        } else {
            ImageFormat::Rgba8Srgb
        },
        // Multi-mip linear chains require natural pitch (`pitch_bytes = 0`).
        pitch_bytes: 0,
        usage: ImageUsage::Sampled,
        view_type: ImageViewType::Tex2D,
        base_level: 0,
        last_level: mip_levels.saturating_sub(1),
        mip_levels,
        array_layers: 1,
        base_array_layer: 0,
        byte_size: Some(byte_size),
        sw_mode: SW_MODE_LINEAR,
        samples: 1,
        dcc: false,
        swizzle_override: None,
        htile_va: None,
    }
}

/// Build an `ImageDescParams` for a sampled `D32Sfloat` shadow target (`SW_MODE_64KB_2D`).
pub fn shadow_image_params(
    va: u64,
    side: u32,
    byte_size: u64,
    htile_va: Option<u64>,
) -> ImageDescParams {
    ImageDescParams {
        va,
        width: side,
        height: side,
        format: ImageFormat::D32Sfloat,
        pitch_bytes: 0,
        usage: ImageUsage::Sampled,
        view_type: ImageViewType::Tex2D,
        base_level: 0,
        last_level: 0,
        mip_levels: 1,
        array_layers: 1,
        base_array_layer: 0,
        byte_size: Some(byte_size),
        sw_mode: SW_MODE_64KB_2D,
        samples: 1,
        dcc: false,
        swizzle_override: None,
        htile_va,
    }
}

/// Build an `ImageDescParams` for the linear `Rgba32F` `COLOUR` target sampled in `show`.
pub fn colour_target_image_params(
    va: u64,
    width: u32,
    height: u32,
    pitch_bytes: u32,
    byte_size: u64,
) -> ImageDescParams {
    ImageDescParams {
        va,
        width,
        height,
        format: ImageFormat::Rgba32F,
        pitch_bytes,
        usage: ImageUsage::Sampled,
        view_type: ImageViewType::Tex2D,
        base_level: 0,
        last_level: 0,
        mip_levels: 1,
        array_layers: 1,
        base_array_layer: 0,
        byte_size: Some(byte_size),
        sw_mode: SW_MODE_LINEAR,
        samples: 1,
        dcc: false,
        swizzle_override: None,
        htile_va: None,
    }
}

/// Build an `ImageDescParams` for a linear 2D storage image (`uimage2D`/`image2D`).
pub fn storage_image_params(
    va: u64,
    width: u32,
    height: u32,
    pitch_bytes: u32,
    format: ImageFormat,
    byte_size: u64,
) -> ImageDescParams {
    ImageDescParams {
        va,
        width,
        height,
        format,
        pitch_bytes,
        usage: ImageUsage::Storage,
        view_type: ImageViewType::Tex2D,
        base_level: 0,
        last_level: 0,
        mip_levels: 1,
        array_layers: 1,
        base_array_layer: 0,
        byte_size: Some(byte_size),
        sw_mode: SW_MODE_LINEAR,
        samples: 1,
        dcc: false,
        swizzle_override: None,
        htile_va: None,
    }
}

/// Resource resolver callbacks used to pack a shader's descriptor table.
pub struct DescriptorTableBindings<'a> {
    /// Resolve `(set, binding)` → `(buffer_va, buffer_size_bytes)`.
    pub buffer: &'a dyn Fn(u32, u32) -> Result<(u64, u32), &'static str>,
    /// Resolve `(set, binding)` → 8-dword `SQ_IMG_RSRC`.
    pub image: &'a dyn Fn(u32, u32) -> Result<[u32; 8], &'static str>,
    /// Resolve `(set, binding)` → 4-dword `SQ_IMG_SAMP`.
    pub sampler: &'a dyn Fn(u32, u32) -> Result<[u32; 4], &'static str>,
}

/// Pack a shader's descriptor table bytes according to `abi` (no bindless arrays).
pub fn build_descriptor_table(
    abi: &ShaderAbi,
    bindings: &DescriptorTableBindings<'_>,
) -> Result<Vec<u8>, &'static str> {
    build_descriptor_table_with_arrays(abi, bindings, &|_, _| {
        Err("shader declares descriptor_arrays without array resolver")
    })
}

/// Pack a shader's descriptor table bytes according to `abi`, including 16-byte
/// bindless descriptor-array headers `[base_va_lo, base_va_hi, count, stride]`
/// at `abi.try_desc_array_offset(idx)`.
pub fn build_descriptor_table_with_arrays(
    abi: &ShaderAbi,
    bindings: &DescriptorTableBindings<'_>,
    desc_array: &dyn Fn(u32, u32) -> Result<(u64, u32, u32), &'static str>,
) -> Result<Vec<u8>, &'static str> {
    let layout = DescriptorTableLayout::try_new(
        abi.buffers.len(),
        abi.images.len(),
        abi.samplers.len(),
        abi.accel_structs.len(),
    )?;
    let mut tb = DescriptorTableBuilder::try_new(layout)?;

    let mut buf_sizes = Vec::with_capacity(abi.buffers.len());
    for (idx, &(set, binding)) in abi.buffers.iter().enumerate() {
        let (va, sz) = (bindings.buffer)(set, binding)?;
        tb.set_buffer(idx, va)?;
        buf_sizes.push(sz);
    }
    for (idx, &(set, binding)) in abi.images.iter().enumerate() {
        let desc = (bindings.image)(set, binding)?;
        tb.set_image(idx, desc)?;
    }
    for (idx, &(set, binding)) in abi.samplers.iter().enumerate() {
        let desc = (bindings.sampler)(set, binding)?;
        tb.set_sampler(idx, desc)?;
    }

    let mut bytes = tb.into_bytes();
    let full_len = abi
        .try_desc_table_bytes()
        .map_err(|_| "descriptor table byte length overflow")? as usize;
    if bytes.len() < full_len {
        bytes.resize(full_len, 0);
    }
    for (idx, decl) in abi.descriptor_arrays.iter().enumerate() {
        let (base_va, count, stride) = desc_array(decl.set, decl.binding)?;
        let off = abi
            .try_desc_array_offset(idx)
            .map_err(|_| "descriptor array header offset overflow")? as usize;
        let end = off
            .checked_add(16)
            .ok_or("descriptor array header end overflow")?;
        let slot = bytes
            .get_mut(off..end)
            .ok_or("descriptor array header slot out of bounds")?;
        slot[0..4].copy_from_slice(&(base_va as u32).to_le_bytes());
        slot[4..8].copy_from_slice(&((base_va >> 32) as u32).to_le_bytes());
        slot[8..12].copy_from_slice(&count.to_le_bytes());
        slot[12..16].copy_from_slice(&stride.to_le_bytes());
    }
    if abi.buffer_sizes {
        for (idx, sz) in buf_sizes.iter().enumerate() {
            let off = abi
                .try_desc_buffer_size_offset(idx)
                .map_err(|_| "descriptor table buffer size offset overflow")?
                as usize;
            let end = off
                .checked_add(4)
                .ok_or("descriptor table buffer size end overflow")?;
            let slot = bytes
                .get_mut(off..end)
                .ok_or("descriptor table buffer size slot out of bounds")?;
            slot.copy_from_slice(&sz.to_le_bytes());
        }
    }
    Ok(bytes)
}

/// Inputs required to pack VS user SGPRs (`SPI_SHADER_USER_DATA_GS_0..15`).
pub struct VsUserSgprInputs<'a> {
    pub abi: &'a ShaderAbi,
    pub rings_va: u64,
    pub base_vertex: u32,
    pub base_instance: u32,
    pub desc_table_va: u64,
    pub direct_buffer_vas: &'a [u64],
    pub push_va: u64,
    pub push_bytes: &'a [u8],
    /// Direct vertex buffer VA (single binding without `vertex_buffer_sizes`)
    /// OR vertex-buffer table VA (multi-binding / `vertex_buffer_sizes`).
    pub vertex_ptr_va: u64,
}

/// Pack VS user SGPRs in exact `ShaderAbi` order (`<= 16` dwords).
pub fn pack_vs_user_sgprs(inp: &VsUserSgprInputs<'_>) -> Result<Vec<u32>, &'static str> {
    let mut sgprs = Vec::with_capacity(16);
    if inp.abi.attr_ring_sgprs() > 0 {
        let slots = inp
            .abi
            .vs_params
            .saturating_add(u8::from(inp.abi.gs_prim_export));
        sgprs.extend_from_slice(&attr_ring_descriptor(inp.rings_va, slots));
    }
    sgprs.push(inp.base_vertex);
    sgprs.push(inp.base_instance);
    if inp.abi.draw_index {
        sgprs.push(0);
    }
    if inp.abi.view_index {
        sgprs.push(0);
    }
    pack_resources_and_push(
        &mut sgprs,
        inp.abi,
        inp.desc_table_va,
        inp.direct_buffer_vas,
        inp.push_va,
        inp.push_bytes,
    )?;
    if !inp.abi.vertex_attributes.is_empty() {
        sgprs.push(inp.vertex_ptr_va as u32);
        sgprs.push((inp.vertex_ptr_va >> 32) as u32);
    }
    if sgprs.len() > 16 {
        return Err("VS user SGPRs exceed hardware limit of 16");
    }
    Ok(sgprs)
}

/// Inputs required to pack PS user SGPRs (`SPI_SHADER_USER_DATA_PS_0..15`).
pub struct PsUserSgprInputs<'a> {
    pub abi: &'a ShaderAbi,
    pub desc_table_va: u64,
    pub direct_buffer_vas: &'a [u64],
    pub push_va: u64,
    pub push_bytes: &'a [u8],
}

/// Pack PS user SGPRs in exact `ShaderAbi` order (`<= 16` dwords).
pub fn pack_ps_user_sgprs(inp: &PsUserSgprInputs<'_>) -> Result<Vec<u32>, &'static str> {
    let mut sgprs = Vec::with_capacity(16);
    if inp.abi.view_index {
        sgprs.push(0);
    }
    pack_resources_and_push(
        &mut sgprs,
        inp.abi,
        inp.desc_table_va,
        inp.direct_buffer_vas,
        inp.push_va,
        inp.push_bytes,
    )?;
    if sgprs.len() > 16 {
        return Err("PS user SGPRs exceed hardware limit of 16");
    }
    Ok(sgprs)
}

/// Inputs required to pack compute user SGPRs (`COMPUTE_USER_DATA_0..15`).
pub struct CsUserSgprInputs<'a> {
    pub abi: &'a ShaderAbi,
    pub desc_table_va: u64,
    pub direct_buffer_vas: &'a [u64],
    pub push_va: u64,
    pub push_bytes: &'a [u8],
    pub num_workgroups: [u32; 3],
}

/// Pack compute user SGPRs in exact `ShaderAbi` order (`<= 16` dwords).
pub fn pack_cs_user_sgprs(inp: &CsUserSgprInputs<'_>) -> Result<Vec<u32>, &'static str> {
    let mut sgprs = Vec::with_capacity(16);
    pack_resources_and_push(
        &mut sgprs,
        inp.abi,
        inp.desc_table_va,
        inp.direct_buffer_vas,
        inp.push_va,
        inp.push_bytes,
    )?;
    if inp.abi.num_workgroups {
        sgprs.extend_from_slice(&inp.num_workgroups);
    }
    if sgprs.len() > 16 {
        return Err("CS user SGPRs exceed hardware limit of 16");
    }
    Ok(sgprs)
}

fn pack_resources_and_push(
    sgprs: &mut Vec<u32>,
    abi: &ShaderAbi,
    desc_table_va: u64,
    direct_buffer_vas: &[u64],
    push_va: u64,
    push_bytes: &[u8],
) -> Result<(), &'static str> {
    if abi.descriptor_table {
        sgprs.push(desc_table_va as u32);
        sgprs.push((desc_table_va >> 32) as u32);
    } else {
        if direct_buffer_vas.len() != abi.buffers.len() {
            return Err("direct buffer VA count does not match ShaderAbi.buffers");
        }
        for &va in direct_buffer_vas {
            sgprs.push(va as u32);
            sgprs.push((va >> 32) as u32);
        }
    }

    if abi.inline_push_dwords > 0 {
        for i in 0..usize::from(abi.inline_push_dwords) {
            let mut word = [0u8; 4];
            let base = i * 4;
            for (b, slot) in word.iter_mut().enumerate() {
                if let Some(&byte) = push_bytes.get(base + b) {
                    *slot = byte;
                }
            }
            sgprs.push(u32::from_le_bytes(word));
        }
    } else if abi.push {
        sgprs.push(push_va as u32);
        sgprs.push((push_va >> 32) as u32);
    }
    Ok(())
}

/// Build Ludus blend attachment state for `mode` on attachment 0 (`COLOUR`).
pub fn ludus_blend_attachment(mode: BlendMode) -> BlendAttachmentState {
    match mode {
        BlendMode::Add => BlendAttachmentState {
            blend_enable: true,
            src_color_blend_factor: BlendFactor::One,
            dst_color_blend_factor: BlendFactor::One,
            color_blend_op: BlendOp::Add,
            src_alpha_blend_factor: BlendFactor::Zero,
            dst_alpha_blend_factor: BlendFactor::One,
            alpha_blend_op: BlendOp::Add,
            color_write_mask: 0xf,
        },
        BlendMode::Over => BlendAttachmentState {
            blend_enable: true,
            src_color_blend_factor: BlendFactor::One,
            dst_color_blend_factor: BlendFactor::OneMinusSrcAlpha,
            color_blend_op: BlendOp::Add,
            src_alpha_blend_factor: BlendFactor::Zero,
            dst_alpha_blend_factor: BlendFactor::One,
            alpha_blend_op: BlendOp::Add,
            color_write_mask: 0xf,
        },
    }
}

/// Attachment blend state that disables all channel writes (`color_write_mask = 0`).
pub fn masked_off_blend_attachment() -> BlendAttachmentState {
    BlendAttachmentState {
        blend_enable: false,
        color_write_mask: 0x0,
        ..Default::default()
    }
}

/// Map `CompiledShader` + `PipelineCreateDesc` → `GraphicsPipelineState`.
#[allow(clippy::too_many_arguments)]
pub fn build_graphics_pipeline_state(
    target: ShaderTarget,
    subpass: SubpassKind,
    desc: &PipelineCreateDesc,
    vs: &CompiledShader,
    fs: Option<&CompiledShader>,
    vs_va: u64,
    ps_va: u64,
    vs_user_sgprs: Vec<u32>,
    ps_user_sgprs: Vec<u32>,
) -> Result<GraphicsPipelineState, &'static str> {
    let varyings = build_varyings(&vs.manifest, fs.map(|f| &f.manifest))?;

    let is_shadow = !desc.depth_only && (desc.fragment.is_none() || desc.cut);
    let depth_stencil = if subpass == SubpassKind::VisBuf {
        DepthStencilState {
            depth_test_enable: true,
            depth_write_enable: true,
            depth_compare_op: CompareOp::Greater,
            ..Default::default()
        }
    } else if desc.show {
        DepthStencilState {
            depth_test_enable: false,
            depth_write_enable: false,
            depth_compare_op: CompareOp::Always,
            ..Default::default()
        }
    } else if is_shadow {
        DepthStencilState {
            depth_test_enable: true,
            depth_write_enable: true,
            depth_compare_op: CompareOp::Less,
            ..Default::default()
        }
    } else if desc.depth_only {
        DepthStencilState {
            depth_test_enable: true,
            depth_write_enable: true,
            depth_compare_op: CompareOp::Greater,
            ..Default::default()
        }
    } else if desc.depth_equal {
        DepthStencilState {
            depth_test_enable: true,
            depth_write_enable: false,
            depth_compare_op: CompareOp::Equal,
            ..Default::default()
        }
    } else {
        DepthStencilState {
            depth_test_enable: true,
            depth_write_enable: desc.blend.is_none(),
            depth_compare_op: CompareOp::Greater,
            ..Default::default()
        }
    };

    let blend_attachments = match subpass {
        SubpassKind::Shadow | SubpassKind::DepthPrepass => Vec::new(),
        SubpassKind::Show | SubpassKind::VisBuf => vec![BlendAttachmentState::default()],
        SubpassKind::SceneColour {
            kept,
            lean_shown_remapped,
        } => match kept {
            Kept::All => {
                if let Some(mode) = desc.blend {
                    vec![
                        ludus_blend_attachment(mode),
                        masked_off_blend_attachment(),
                        masked_off_blend_attachment(),
                    ]
                } else {
                    vec![
                        BlendAttachmentState::default(),
                        BlendAttachmentState::default(),
                        BlendAttachmentState::default(),
                    ]
                }
            }
            Kept::Colour => {
                if let Some(mode) = desc.blend {
                    vec![ludus_blend_attachment(mode)]
                } else {
                    vec![BlendAttachmentState::default()]
                }
            }
            Kept::Shown => {
                if desc.blend.is_some() {
                    // Blended draws write COLOUR only and must NEVER touch SHOWN.
                    if lean_shown_remapped {
                        vec![masked_off_blend_attachment()]
                    } else {
                        vec![
                            masked_off_blend_attachment(),
                            masked_off_blend_attachment(),
                        ]
                    }
                } else if lean_shown_remapped {
                    if fs.is_some_and(|f| f.manifest.mrt_remap != [0xff, 0, 0xff, 0xff]) {
                        return Err(
                            "Kept::Shown lean remapped pass requires mrt_remap [0xff, 0, 0xff, 0xff]",
                        );
                    }
                    vec![BlendAttachmentState::default()]
                } else {
                    if fs.is_some_and(|f| f.manifest.mrt_remap == [0xff, 0, 0xff, 0xff]) {
                        return Err(
                            "Kept::Shown default pass cannot mix lean mrt_remap [0xff, 0, 0xff, 0xff]",
                        );
                    }
                    // Default mrt_remap `[0, 1, 2, 3]` exports SHOWN at slot 1 while slot 0 is Unused.
                    vec![
                        masked_off_blend_attachment(),
                        BlendAttachmentState::default(),
                    ]
                }
            }
        },
    };

    let vs_base_vertex_sgpr_offset = Some(vs.manifest.abi.attr_ring_sgprs());
    let vs_draw_index_sgpr_offset = vs
        .manifest
        .abi
        .draw_index_sgpr()
        .map(|s| s.saturating_sub(vs.manifest.abi.user_base()));
    let vs_view_index_sgpr_offset = vs
        .manifest
        .abi
        .view_index_sgpr()
        .map(|s| s.saturating_sub(vs.manifest.abi.user_base()));
    let ps_view_index_sgpr_offset = fs.and_then(|f| {
        f.manifest
            .abi
            .view_index_sgpr()
            .map(|s| s.saturating_sub(f.manifest.abi.user_base()))
    });

    let ps_col_export_comps =
        fs.map_or([0u8; MAX_COLOR_ATTACHMENTS], |f| f.manifest.ps_col_export_comps);

    let _ = target; // ps_fp16_export_mask is always 0 on both GFX10.3 and GFX12.

    Ok(GraphicsPipelineState {
        vs_va,
        ps_va,
        vs_vgprs: vs.manifest.vgprs.max(1),
        ps_vgprs: fs.map_or(1, |f| f.manifest.vgprs.max(1)),
        vs_lds_bytes: vs.manifest.lds_bytes,
        ps_lds_bytes: fs.map_or(0, |f| f.manifest.lds_bytes),
        vs_scratch: vs.manifest.scratch_dwords > 0,
        ps_scratch: fs.is_some_and(|f| f.manifest.scratch_dwords > 0),
        scratch: None,
        vs_user_sgprs,
        ps_user_sgprs,
        vs_export_count: vs.manifest.abi.vs_params,
        varyings,
        ps_input_ena: fs.map_or(1 << 1, |f| f.manifest.ps_input_ena.max(1 << 1)),
        ps_writes_depth: fs.is_some_and(|f| f.manifest.ps_writes_depth),
        ps_writes_sample_mask: fs.is_some_and(|f| f.manifest.ps_writes_sample_mask),
        ps_early_fragment_tests: fs.is_some_and(|f| f.manifest.ps_early_fragment_tests),
        ps_writes_memory: fs.is_some_and(|f| f.manifest.ps_writes_memory),
        ps_uses_kill: fs.is_some_and(|f| f.manifest.ps_uses_kill),
        ps_primitive_id: fs.is_some_and(|f| f.manifest.ps_primitive_id),
        vs_base_vertex_sgpr_offset,
        vs_draw_index_sgpr_offset,
        vs_view_index_sgpr_offset,
        ps_view_index_sgpr_offset,
        topology: PrimitiveTopology::TriangleList,
        primitive_restart_enable: false,
        primitive_restart_index: u32::MAX,
        rasterizer: RasterizerState {
            cull_mode: CullMode::None,
            front_face: FrontFace::CounterClockwise,
            polygon_mode: PolygonMode::Fill,
            ..Default::default()
        },
        depth_stencil,
        blend_attachments,
        logic_op_enable: false,
        logic_op: atrium_rdna4_cmd::graphics::LogicOp::Copy,
        blend_constants: [0.0; 4],
        sample_count: 1,
        ps_fp16_export_mask: 0,
        ps_col_export_comps,
        ps_wave32: true,
        ps_sched_tune: false,
    })
}

fn build_varyings(
    vs: &ShaderManifest,
    fs: Option<&ShaderManifest>,
) -> Result<Vec<VaryingDesc>, &'static str> {
    let Some(fs) = fs else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(fs.ps_inputs.len());
    for &(loc, interp) in &fs.ps_inputs {
        let idx = vs
            .vs_params
            .iter()
            .position(|&p| p == loc)
            .ok_or("fragment ps_inputs location missing from vertex vs_params")?;
        let mapped = match interp {
            ProtoVaryingInterp::Smooth => VaryingInterp::Smooth,
            ProtoVaryingInterp::NoPerspective => VaryingInterp::NoPerspective,
            ProtoVaryingInterp::Flat => VaryingInterp::Flat,
        };
        out.push(VaryingDesc {
            vs_param_index: idx as u8,
            interp: mapped,
        });
    }
    Ok(out)
}

/// Pre-pass GPU clear operations issued before `begin_render_pass`.
#[derive(Debug, Clone)]
pub enum PreClearOp {
    /// CP `DMA_DATA` constant fill on a target BO.
    DmaFill { va: u64, bytes: u64, value: u32 },
    /// Expand a CPU-seeded prefix (`seed_bytes`) across `total_bytes` via
    /// non-overlapping CP `DMA_DATA` doubling copies (used for non-zero RGBA32F clears).
    DmaRepeatSeed {
        va: u64,
        seed_bytes: u64,
        total_bytes: u64,
    },
    /// GFX10.3 HTILE fast-clear fill (`htile_fill`).
    HtileFill { va: u64, bytes: u64, word: u32 },
}

/// Returns `true` when two [`GraphicsPipelineState`] values emit identical static
/// pipeline registers (everything except `vs_user_sgprs` and `ps_user_sgprs` values,
/// while still requiring identical SGPR slice lengths because `RSRC2` encodes
/// `USER_SGPR_COUNT`).
fn pipeline_static_eq(a: &GraphicsPipelineState, b: &GraphicsPipelineState) -> bool {
    // Exhaustive destructure guarantees any newly added field on GraphicsPipelineState
    // must be explicitly checked here.
    let GraphicsPipelineState {
        vs_va: a_vs_va,
        ps_va: a_ps_va,
        vs_vgprs: a_vs_vgprs,
        ps_vgprs: a_ps_vgprs,
        vs_lds_bytes: a_vs_lds_bytes,
        ps_lds_bytes: a_ps_lds_bytes,
        vs_scratch: a_vs_scratch,
        ps_scratch: a_ps_scratch,
        scratch: a_scratch,
        vs_user_sgprs: a_vs_sgprs,
        ps_user_sgprs: a_ps_sgprs,
        vs_export_count: a_vs_export_count,
        varyings: a_varyings,
        ps_input_ena: a_ps_input_ena,
        ps_writes_depth: a_ps_writes_depth,
        ps_writes_sample_mask: a_ps_writes_sample_mask,
        ps_early_fragment_tests: a_ps_early_fragment_tests,
        ps_writes_memory: a_ps_writes_memory,
        ps_uses_kill: a_ps_uses_kill,
        ps_primitive_id: a_ps_primitive_id,
        vs_base_vertex_sgpr_offset: a_vs_bv,
        vs_draw_index_sgpr_offset: a_vs_di,
        vs_view_index_sgpr_offset: a_vs_vi,
        ps_view_index_sgpr_offset: a_ps_vi,
        topology: a_topology,
        primitive_restart_enable: a_pr_en,
        primitive_restart_index: a_pr_idx,
        rasterizer: a_rast,
        depth_stencil: a_ds,
        blend_attachments: a_blend,
        logic_op_enable: a_logic_en,
        logic_op: a_logic_op,
        blend_constants: a_blend_c,
        sample_count: a_samples,
        ps_fp16_export_mask: a_fp16,
        ps_col_export_comps: a_col_comps,
        ps_wave32: a_wave32,
        ps_sched_tune: a_sched,
    } = a;
    let GraphicsPipelineState {
        vs_va: b_vs_va,
        ps_va: b_ps_va,
        vs_vgprs: b_vs_vgprs,
        ps_vgprs: b_ps_vgprs,
        vs_lds_bytes: b_vs_lds_bytes,
        ps_lds_bytes: b_ps_lds_bytes,
        vs_scratch: b_vs_scratch,
        ps_scratch: b_ps_scratch,
        scratch: b_scratch,
        vs_user_sgprs: b_vs_sgprs,
        ps_user_sgprs: b_ps_sgprs,
        vs_export_count: b_vs_export_count,
        varyings: b_varyings,
        ps_input_ena: b_ps_input_ena,
        ps_writes_depth: b_ps_writes_depth,
        ps_writes_sample_mask: b_ps_writes_sample_mask,
        ps_early_fragment_tests: b_ps_early_fragment_tests,
        ps_writes_memory: b_ps_writes_memory,
        ps_uses_kill: b_ps_uses_kill,
        ps_primitive_id: b_ps_primitive_id,
        vs_base_vertex_sgpr_offset: b_vs_bv,
        vs_draw_index_sgpr_offset: b_vs_di,
        vs_view_index_sgpr_offset: b_vs_vi,
        ps_view_index_sgpr_offset: b_ps_vi,
        topology: b_topology,
        primitive_restart_enable: b_pr_en,
        primitive_restart_index: b_pr_idx,
        rasterizer: b_rast,
        depth_stencil: b_ds,
        blend_attachments: b_blend,
        logic_op_enable: b_logic_en,
        logic_op: b_logic_op,
        blend_constants: b_blend_c,
        sample_count: b_samples,
        ps_fp16_export_mask: b_fp16,
        ps_col_export_comps: b_col_comps,
        ps_wave32: b_wave32,
        ps_sched_tune: b_sched,
    } = b;

    a_vs_va == b_vs_va
        && a_ps_va == b_ps_va
        && a_vs_vgprs == b_vs_vgprs
        && a_ps_vgprs == b_ps_vgprs
        && a_vs_lds_bytes == b_vs_lds_bytes
        && a_ps_lds_bytes == b_ps_lds_bytes
        && a_vs_scratch == b_vs_scratch
        && a_ps_scratch == b_ps_scratch
        && a_scratch == b_scratch
        && a_vs_sgprs.len() == b_vs_sgprs.len()
        && a_ps_sgprs.len() == b_ps_sgprs.len()
        && a_vs_export_count == b_vs_export_count
        && a_varyings == b_varyings
        && a_ps_input_ena == b_ps_input_ena
        && a_ps_writes_depth == b_ps_writes_depth
        && a_ps_writes_sample_mask == b_ps_writes_sample_mask
        && a_ps_early_fragment_tests == b_ps_early_fragment_tests
        && a_ps_writes_memory == b_ps_writes_memory
        && a_ps_uses_kill == b_ps_uses_kill
        && a_ps_primitive_id == b_ps_primitive_id
        && a_vs_bv == b_vs_bv
        && a_vs_di == b_vs_di
        && a_vs_vi == b_vs_vi
        && a_ps_vi == b_ps_vi
        && a_topology == b_topology
        && a_pr_en == b_pr_en
        && a_pr_idx == b_pr_idx
        && a_rast == b_rast
        && a_ds == b_ds
        && a_blend == b_blend
        && a_logic_en == b_logic_en
        && a_logic_op == b_logic_op
        && a_blend_c.map(f32::to_bits) == b_blend_c.map(f32::to_bits)
        && a_samples == b_samples
        && a_fp16 == b_fp16
        && a_col_comps == b_col_comps
        && a_wave32 == b_wave32
        && a_sched == b_sched
}

/// Single indexed or non-indexed draw command encoded into a sub-pass IB.
#[derive(Debug, Clone)]
pub struct EncodedDraw {
    pub pipeline: GraphicsPipelineState,
    pub index_va: u64,
    pub index_count: u32,
    pub max_index_count: u32,
    pub instance_count: u32,
    pub first_instance: u32,
    /// When `true`, emits `DRAW_INDEX_AUTO` with `vertex_count = index_count`
    /// (used by Step 1.4 VisBuf vertex-pulling draws).
    pub non_indexed: bool,
}

/// Complete specification for one sub-pass PM4 command buffer.
#[derive(Debug, Clone)]
pub struct SubpassPm4Spec {
    pub target: ShaderTarget,
    pub rings_va: u64,
    pub width: u32,
    pub height: u32,
    /// Optional dynamic render viewport/scissor inside `(width, height)`.
    /// When `None`, defaults to full `(width, height)`.
    pub viewport: Option<(u32, u32)>,
    pub color_attachments: Vec<ColorAttachment>,
    pub depth_stencil: Option<DepthStencilAttachment>,
    pub depth_htile: Option<DepthHtile>,
    pub pre_clears: Vec<PreClearOp>,
    pub timestamps: Option<(u64, u64)>,
    pub draws: Vec<EncodedDraw>,
}

/// Emit a complete, 8-dword-padded PM4 command buffer for one sub-pass using a
/// fresh `RenderPassBuilder::new()` instance.
pub fn emit_subpass_pm4(spec: &SubpassPm4Spec) -> Result<Vec<u32>, &'static str> {
    let (vp_w, vp_h) = spec.viewport.unwrap_or((spec.width, spec.height));
    if vp_w == 0 || vp_h == 0 || vp_w > spec.width || vp_h > spec.height {
        return Err("subpass viewport must be in 1..=surface extent");
    }
    let mut rp = RenderPassBuilder::new();
    rp.set_gfx10(spec.target.is_gfx10());
    rp.set_draw_state_dedup(true);
    if spec.target.is_gfx10() {
        rp.set_gfx10_kill_export(true);
    }

    rp.emit_preamble_and_rings(spec.rings_va)?;
    if let Some((ts_start, _)) = spec.timestamps {
        rp.write_timestamp(ts_start)?;
    }

    for clear in &spec.pre_clears {
        match *clear {
            PreClearOp::DmaFill { va, bytes, value } => {
                rp.dma_fill(va, bytes, value)?;
            }
            PreClearOp::DmaRepeatSeed {
                va,
                seed_bytes,
                total_bytes,
            } => {
                rp.dma_repeat_seed(va, seed_bytes, total_bytes)?;
            }
            PreClearOp::HtileFill { va, bytes, word } => {
                if spec.target.is_gfx10() {
                    rp.htile_fill(va, bytes, word)?;
                }
            }
        }
    }

    if spec.target.is_gfx10() {
        if let Some(htile) = spec.depth_htile {
            rp.set_depth_htile(Some(htile))?;
        }
    }

    let desc = RenderPassDesc {
        rings_va: spec.rings_va,
        width: spec.width,
        height: spec.height,
        color_attachments: spec.color_attachments.clone(),
        depth_stencil: spec.depth_stencil,
        sample_count: 1,
    };
    rp.begin_render_pass(&desc)?;
    rp.set_viewport_scissor(Viewport::full(vp_w, vp_h), Scissor::full(vp_w, vp_h))?;

    let mut prev_pipeline: Option<&GraphicsPipelineState> = None;
    let mut prev_non_indexed = false;
    for draw in &spec.draws {
        if let Some(prev) = prev_pipeline.filter(|p| pipeline_static_eq(p, &draw.pipeline)) {
            let force_vs = prev_non_indexed && !draw.non_indexed;
            let vs_slice = if force_vs || prev.vs_user_sgprs != draw.pipeline.vs_user_sgprs {
                draw.pipeline.vs_user_sgprs.as_slice()
            } else {
                &[]
            };
            let ps_slice = if prev.ps_user_sgprs != draw.pipeline.ps_user_sgprs {
                draw.pipeline.ps_user_sgprs.as_slice()
            } else {
                &[]
            };
            rp.update_user_sgprs(vs_slice, ps_slice)?;
        } else {
            rp.set_pipeline(&draw.pipeline)?;
        }
        prev_pipeline = Some(&draw.pipeline);
        prev_non_indexed = draw.non_indexed;
        if draw.non_indexed {
            rp.draw(
                draw.index_count,
                draw.instance_count.max(1),
                0,
                draw.first_instance,
            )?;
        } else {
            rp.draw_indexed(
                draw.index_va,
                IndexType::U32,
                draw.index_count,
                draw.max_index_count.max(draw.index_count),
                draw.instance_count.max(1),
                draw.first_instance,
            )?;
        }
    }

    if let Some((_, ts_end)) = spec.timestamps {
        rp.end_render_pass_deferred_flush()?;
        rp.write_timestamp(ts_end)?;
        rp.flush_caches()?;
    } else {
        rp.end_render_pass()?;
    }

    let mut blob = rp.finish()?;
    blob.pad(8);
    if blob.dw.is_empty() {
        return Err("RenderPassBuilder emitted empty PM4 stream");
    }
    Ok(blob.dw)
}

/// One compute shader stage inside the Step 1.4 VisBuf classify + indirect shade IB.
#[derive(Debug, Clone)]
pub struct VisBufComputeStage {
    pub shader_va: u64,
    pub vgprs: u32,
    pub lds_bytes: u32,
    pub user_sgprs: Vec<u32>,
    pub threads: [u32; 3],
}

/// Specification for the Step 1.4 VisBuf compute IB (`vis_classify` direct ->
/// `CS_PARTIAL_FLUSH` + `ACQUIRE_MEM` -> 3x `vis_shade.{plain,bare,finish}` indirect).
#[derive(Debug, Clone)]
pub struct VisBufComputePm4Spec {
    pub target: ShaderTarget,
    pub classify: VisBufComputeStage,
    pub classify_groups: [u32; 3],
    pub shade_classes: [VisBufComputeStage; 3],
    /// GPU VA of the 4x16B `VisDispatchArgsBuf` (`args[k]` at `dispatch_args_va + k * 16`).
    pub dispatch_args_va: u64,
    pub timestamps: Option<(u64, u64)>,
}

/// Emit a complete 8-dword-padded GFX-ring PM4 IB for Step 1.4 tile classification
/// and indirect per-class shading (`DISPATCH_DIRECT` + barrier + 3x `DISPATCH_INDIRECT`).
pub fn emit_visbuf_compute_pm4(spec: &VisBufComputePm4Spec) -> Result<Vec<u32>, &'static str> {
    if spec.classify_groups.contains(&0) {
        return Err("vis_classify workgroup dimensions must be non-zero");
    }
    if spec.dispatch_args_va == 0 || (spec.dispatch_args_va & 3) != 0 {
        return Err("vis_dispatch_args VA must be non-zero and 4B-aligned");
    }

    let mut blob = Blob::default();
    blob.acquire_all();
    if let Some((ts_start, _)) = spec.timestamps {
        blob.write_timestamp(ts_start, false)?;
    }

    // 1. Direct compute dispatch for `vis_classify.comp` on the GFX ring.
    let classify_disp = Dispatch {
        shader_va: spec.classify.shader_va,
        vgprs: spec.classify.vgprs.max(1),
        user_sgprs: spec.classify.user_sgprs.clone(),
        threads: spec.classify.threads,
        groups: spec.classify_groups,
        wave32: true,
        wgp_mode: false,
        lds_bytes: spec.classify.lds_bytes,
        scratch: None,
    };
    let mut comp = Blob::compute();
    if spec.target.is_gfx10() {
        gfx10::emit_dispatch_at(&mut comp, &classify_disp, [0, 0, 0]).map_err(|e| e.0)?;
    } else {
        atrium_rdna4_cmd::emit_dispatch(&mut comp, &classify_disp);
    }
    blob.dw.extend_from_slice(&comp.dw);

    // 2. Make `VisDispatchArgsBuf` and `VisTileListsBuf` globally visible before indirect launch,
    //    and stall PFP on ME so PFP-fetched indirect args cannot race `vis_classify`.
    blob.cs_partial_flush().acquire_all().pfp_sync_me();

    // 3. Indirect compute dispatch for each of the 3 material classes (`plain`, `bare`, `finish`).
    for (k, stage) in spec.shade_classes.iter().enumerate() {
        let indirect_va = spec
            .dispatch_args_va
            .checked_add((k as u64) * 16)
            .ok_or("vis_dispatch_args offset overflow")?;
        let ind = IndirectDispatch {
            shader_va: stage.shader_va,
            vgprs: stage.vgprs.max(1),
            user_sgprs: stage.user_sgprs.clone(),
            threads: stage.threads,
            indirect_va,
            wave32: true,
            wgp_mode: false,
            lds_bytes: stage.lds_bytes,
            scratch: None,
        };
        if spec.target.is_gfx10() {
            gfx10::emit_dispatch_indirect_gfx(&mut blob, &ind).map_err(|e| e.0)?;
        } else {
            atrium_rdna4_cmd::emit_dispatch_indirect_gfx(&mut blob, &ind)?;
        }
    }

    // 4. Drain compute writes to `out_colour`/`out_shown`/`out_pick` before trailing draws or readback.
    blob.cs_partial_flush().acquire_all();
    if let Some((_, ts_end)) = spec.timestamps {
        blob.write_timestamp(ts_end, false)?;
    }
    blob.pad(8);
    if blob.dw.is_empty() {
        return Err("emit_visbuf_compute_pm4 emitted empty PM4 stream");
    }
    Ok(blob.dw)
}

/// Build the linear colour attachments vector for a scene sub-pass.
#[allow(clippy::too_many_arguments)]
pub fn scene_color_attachments(
    kept: Kept,
    width: u32,
    height: u32,
    colour_va: u64,
    colour_pitch: u32,
    shown_va: u64,
    shown_pitch: u32,
    vis_va: u64,
    vis_pitch: u32,
    lean_shown_remapped: bool,
) -> Vec<ColorAttachment> {
    let colour = ColorAttachment {
        va: colour_va,
        width,
        height,
        pitch_bytes: colour_pitch,
        format: ColorFormat::Rgba32F,
        sample_count: 1,
        tiled_64kb: false,
        dcc: false,
        mip_level: 0,
        mip_levels: 1,
        layer: 0,
        layers: 1,
    };
    let shown = ColorAttachment {
        va: shown_va,
        width,
        height,
        pitch_bytes: shown_pitch,
        format: ColorFormat::Rgba8Unorm,
        sample_count: 1,
        tiled_64kb: false,
        dcc: false,
        mip_level: 0,
        mip_levels: 1,
        layer: 0,
        layers: 1,
    };
    let vis = ColorAttachment {
        va: vis_va,
        width,
        height,
        pitch_bytes: vis_pitch,
        format: ColorFormat::Rg32Uint,
        sample_count: 1,
        tiled_64kb: false,
        dcc: false,
        mip_level: 0,
        mip_levels: 1,
        layer: 0,
        layers: 1,
    };
    match kept {
        Kept::All => vec![colour, shown, vis],
        Kept::Colour => vec![colour],
        Kept::Shown => {
            if lean_shown_remapped {
                vec![shown]
            } else {
                let unused = ColorAttachment {
                    va: 0,
                    width,
                    height,
                    pitch_bytes: 0,
                    format: ColorFormat::Unused,
                    sample_count: 1,
                    tiled_64kb: false,
                    dcc: false,
                    mip_level: 0,
                    mip_levels: 1,
                    layer: 0,
                    layers: 1,
                };
                vec![unused, shown]
            }
        }
    }
}

/// Build a `DepthStencilAttachment` for a `D32Sfloat` depth buffer (`SW_64KB_2D`).
pub fn d32_depth_attachment(va: u64, width: u32, height: u32) -> DepthStencilAttachment {
    DepthStencilAttachment {
        z_read_va: va,
        z_write_va: va,
        stencil_read_va: None,
        stencil_write_va: None,
        width,
        height,
        format: DepthStencilFormat::D32Sfloat,
        sample_count: 1,
    }
}

/// Build the depth pre-clear op (`htile_fill` on GFX10.3 with HTILE, else `dma_fill`).
pub fn depth_clear_op(
    target: ShaderTarget,
    z_va: u64,
    z_bytes: u64,
    htile: Option<(u64, u64)>,
    clear_depth: f32,
) -> PreClearOp {
    if target.is_gfx10() {
        if let Some((htile_va, htile_bytes)) = htile {
            if let Some(word) = gfx10_htile_clear_word(clear_depth) {
                return PreClearOp::HtileFill {
                    va: htile_va,
                    bytes: htile_bytes,
                    word,
                };
            }
        }
    }
    PreClearOp::DmaFill {
        va: z_va,
        bytes: z_bytes,
        value: clear_depth.to_bits(),
    }
}

/// Emit a minimal 8-dword-padded IB that writes a single GPU timestamp at `ts_va`
/// (used for positive-control clock calibration without disturbing pass counters).
pub fn emit_timestamp_calibration_pm4(ts_va: u64) -> Result<Vec<u32>, &'static str> {
    let mut blob = Blob::default();
    blob.write_timestamp(ts_va, false)?;
    blob.pad(8);
    Ok(blob.dw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_gpu_native_proto::{
        compute_code_sha256, vertex_attrs_for_pipeline, ShaderRef, ShaderStage,
        DEFAULT_MRT_REMAP,
    };
    use atrium_rdna4_cmd::descriptors::{gfx10_htile_bytes, gfx10_linear_chain_bytes};

    fn dummy_shader(
        target: ShaderTarget,
        stage: ShaderStage,
        vs_params: Vec<u32>,
        ps_inputs: Vec<(u32, ProtoVaryingInterp)>,
        ps_uses_kill: bool,
    ) -> CompiledShader {
        let code = vec![0xbf81_0000u32; 4];
        let mut abi = ShaderAbi {
            stage,
            buffers: vec![(0, 0)],
            images: vec![],
            samplers: vec![],
            accel_structs: vec![],
            descriptor_arrays: vec![],
            push: true,
            inline_push_dwords: 0,
            num_workgroups: false,
            draw_index: false,
            view_index: false,
            descriptor_table: true,
            buffer_sizes: false,
            vertex_buffer_sizes: false,
            vs_params: vs_params.len() as u8,
            gs_prim_export: false,
            gfx10: target.is_gfx10(),
            vertex_attributes: if stage == ShaderStage::Vertex {
                vertex_attrs_for_pipeline(32, Some(12), Some(20), false, None).unwrap()
            } else {
                vec![]
            },
        };
        if stage == ShaderStage::Fragment {
            abi.images = vec![(1, 0)];
            abi.samplers = vec![(1, 0)];
        }
        let manifest = ShaderManifest {
            target,
            stage,
            code_len_dwords: code.len() as u32,
            code_sha256: compute_code_sha256(&code),
            source_spirv_sha256: [0x11; 32],
            mrt_remap: DEFAULT_MRT_REMAP,
            vgprs: 16,
            sgprs: 32,
            lds_bytes: 0,
            scratch_dwords: 0,
            local_size: [1, 1, 1],
            uses_barrier: false,
            wave64_safe: true,
            ps_input_ena: 1 << 1,
            exports: if stage == ShaderStage::Fragment {
                vec![(0, 4)]
            } else {
                vec![]
            },
            vs_params,
            ps_inputs,
            ps_primitive_id: false,
            gs_prim_export: false,
            ps_uses_kill,
            ps_early_fragment_tests: false,
            ps_writes_depth: false,
            ps_writes_sample_mask: false,
            ps_writes_memory: false,
            ps_f32_output_mask: 0x1,
            ps_col_export_comps: [4, 4, 2, 0],
            abi,
        };
        CompiledShader {
            manifest,
            code,
            attestation_mac: [0u8; 32],
        }
    }

    #[test]
    fn linear_mip_chain_smallest_first_matches_gfx10_and_gfx12() {
        let gfx10 = compute_linear_mip_layout(64, 64, 4, 4, true).unwrap();
        let expected_gfx10 = gfx10_linear_chain_bytes(64, 64, 4, 4, 1).unwrap();
        assert_eq!(gfx10.total_bytes, expected_gfx10);
        assert_eq!(gfx10.mip_offsets[3], 0);
        assert!(gfx10.mip_offsets[0] > gfx10.mip_offsets[1]);
        assert!(gfx10.mip_offsets[1] > gfx10.mip_offsets[2]);
        assert!(gfx10.mip_offsets[2] > gfx10.mip_offsets[3]);

        let gfx12 = compute_linear_mip_layout(64, 64, 4, 4, false).unwrap();
        assert_eq!(gfx12.mip_offsets[3], 0);
        assert_eq!(gfx12.mip_row_pitches[3], 128);
        assert!(gfx12.total_bytes > 0);
    }

    #[test]
    fn emit_pm4_for_both_gfx1036_and_gfx12_subpasses() {
        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            let vs = dummy_shader(target, ShaderStage::Vertex, vec![0, 1], vec![], false);
            let fs = dummy_shader(
                target,
                ShaderStage::Fragment,
                vec![],
                vec![
                    (0, ProtoVaryingInterp::Smooth),
                    (1, ProtoVaryingInterp::Smooth),
                ],
                false,
            );
            let desc = PipelineCreateDesc {
                vertex: ShaderRef::Compiled(Box::new(vs.clone())),
                fragment: Some(ShaderRef::Compiled(Box::new(fs.clone()))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            };

            let vs_sgprs = pack_vs_user_sgprs(&VsUserSgprInputs {
                abi: &vs.manifest.abi,
                rings_va: 0x0010_0000,
                base_vertex: 0,
                base_instance: 0,
                desc_table_va: 0x0020_0000,
                direct_buffer_vas: &[],
                push_va: 0x0021_0000,
                push_bytes: &[],
                vertex_ptr_va: 0x0022_0000,
            })
            .unwrap();
            let ps_sgprs = pack_ps_user_sgprs(&PsUserSgprInputs {
                abi: &fs.manifest.abi,
                desc_table_va: 0x0020_1000,
                direct_buffer_vas: &[],
                push_va: 0x0021_0000,
                push_bytes: &[],
            })
            .unwrap();

            // Scene colour pass (Kept::All)
            let pipe = build_graphics_pipeline_state(
                target,
                SubpassKind::SceneColour {
                    kept: Kept::All,
                    lean_shown_remapped: false,
                },
                &desc,
                &vs,
                Some(&fs),
                0x1000_0000,
                0x1000_1000,
                vs_sgprs.clone(),
                ps_sgprs,
            )
            .unwrap();
            assert_eq!(pipe.ps_fp16_export_mask, 0);

            let w = 64u32;
            let h = 64u32;
            let colour_pitch = ColorFormat::Rgba32F.checked_aligned_pitch_bytes(w).unwrap();
            let shown_pitch = ColorFormat::Rgba8Unorm.checked_aligned_pitch_bytes(w).unwrap();
            let vis_pitch = ColorFormat::Rg32Uint.checked_aligned_pitch_bytes(w).unwrap();
            let z_bytes = DepthStencilFormat::D32Sfloat.sw_64kb_2d_z_bytes(w, h).unwrap();
            let htile_bytes = gfx10_htile_bytes(w, h);
            let htile_va = 0x0500_0000u64;

            let scene_dw = emit_subpass_pm4(&SubpassPm4Spec {
                target,
                rings_va: 0x0010_0000,
                width: w,
                height: h,
                viewport: None,
                color_attachments: scene_color_attachments(
                    Kept::All,
                    w,
                    h,
                    0x0100_0000,
                    colour_pitch,
                    0x0200_0000,
                    shown_pitch,
                    0x0300_0000,
                    vis_pitch,
                    false,
                ),
                depth_stencil: Some(d32_depth_attachment(0x0400_0000, w, h)),
                depth_htile: target.is_gfx10().then_some(DepthHtile {
                    va: htile_va,
                    clear_depth: 0.0,
                    decompress: false,
                }),
                pre_clears: vec![depth_clear_op(
                    target,
                    0x0400_0000,
                    z_bytes,
                    target.is_gfx10().then_some((htile_va, htile_bytes)),
                    0.0,
                )],
                timestamps: Some((0x0600_0000, 0x0600_0008)),
                draws: vec![EncodedDraw {
                    pipeline: pipe,
                    index_va: 0x2000_0000,
                    index_count: 3,
                    max_index_count: 3,
                    instance_count: 1,
                    first_instance: 0,
                    non_indexed: false,
                }],
            })
            .unwrap();
            assert!(!scene_dw.is_empty());
            assert_eq!(scene_dw.len() % 8, 0);

            // Depth-only shadow pass with Null PS
            let shadow_desc = PipelineCreateDesc {
                fragment: None,
                draw_constants: 64,
                ..desc.clone()
            };
            let shadow_pipe = build_graphics_pipeline_state(
                target,
                SubpassKind::Shadow,
                &shadow_desc,
                &vs,
                None,
                0x1000_0000,
                0x1000_2000,
                vs_sgprs,
                vec![],
            )
            .unwrap();
            assert_eq!(shadow_pipe.depth_stencil.depth_compare_op, CompareOp::Less);
            let shadow_dw = emit_subpass_pm4(&SubpassPm4Spec {
                target,
                rings_va: 0x0010_0000,
                width: 64,
                height: 64,
                viewport: None,
                color_attachments: vec![],
                depth_stencil: Some(d32_depth_attachment(0x0400_0000, 64, 64)),
                depth_htile: target.is_gfx10().then_some(DepthHtile {
                    va: htile_va,
                    clear_depth: 1.0,
                    decompress: false,
                }),
                pre_clears: vec![depth_clear_op(
                    target,
                    0x0400_0000,
                    z_bytes,
                    target.is_gfx10().then_some((htile_va, htile_bytes)),
                    1.0,
                )],
                timestamps: Some((0x0600_0010, 0x0600_0018)),
                draws: vec![EncodedDraw {
                    pipeline: shadow_pipe,
                    index_va: 0x2000_0000,
                    index_count: 3,
                    max_index_count: 3,
                    instance_count: 1,
                    first_instance: 0,
                    non_indexed: false,
                }],
            })
            .unwrap();
            assert!(!shadow_dw.is_empty());
            assert_eq!(shadow_dw.len() % 8, 0);

            // Calibration IB
            let cal_dw = emit_timestamp_calibration_pm4(0x0600_0040).unwrap();
            assert!(!cal_dw.is_empty());
            assert_eq!(cal_dw.len() % 8, 0);
        }
    }

    #[test]
    fn kept_shown_blend_masks_off_all_slots_and_rejects_mixed_mrt_remap() {
        // Hardening #6: shift-overflow guard for mip_levels > 32.
        assert!(compute_linear_mip_layout(64, 64, 4, 33, true).is_err());
        assert!(compute_linear_mip_layout(64, 64, 4, 33, false).is_err());

        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            let vs = dummy_shader(target, ShaderStage::Vertex, vec![0], vec![], false);
            let fs_default = dummy_shader(
                target,
                ShaderStage::Fragment,
                vec![],
                vec![(0, ProtoVaryingInterp::Smooth)],
                false,
            );
            let mut fs_lean = dummy_shader(
                target,
                ShaderStage::Fragment,
                vec![],
                vec![(0, ProtoVaryingInterp::Smooth)],
                false,
            );
            fs_lean.manifest.mrt_remap = [0xff, 0, 0xff, 0xff];

            let base_desc = PipelineCreateDesc {
                vertex: ShaderRef::Compiled(Box::new(vs.clone())),
                fragment: Some(ShaderRef::Compiled(Box::new(fs_default.clone()))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            };

            let vs_sgprs = pack_vs_user_sgprs(&VsUserSgprInputs {
                abi: &vs.manifest.abi,
                rings_va: 0x0010_0000,
                base_vertex: 0,
                base_instance: 0,
                desc_table_va: 0x0020_0000,
                direct_buffer_vas: &[],
                push_va: 0x0021_0000,
                push_bytes: &[],
                vertex_ptr_va: 0x0022_0000,
            })
            .unwrap();
            let ps_sgprs = pack_ps_user_sgprs(&PsUserSgprInputs {
                abi: &fs_default.manifest.abi,
                desc_table_va: 0x0020_1000,
                direct_buffer_vas: &[],
                push_va: 0x0021_0000,
                push_bytes: &[],
            })
            .unwrap();

            // Blended draws (`Add` & `Over`) under `Kept::Shown` MUST emit
            // `color_write_mask == 0` on ALL slots (both lean 1-slot and default 2-slot).
            for mode in [BlendMode::Add, BlendMode::Over] {
                let blend_desc = PipelineCreateDesc {
                    blend: Some(mode),
                    ..base_desc.clone()
                };
                for (lean, expected_len) in [(false, 2usize), (true, 1usize)] {
                    let state = build_graphics_pipeline_state(
                        target,
                        SubpassKind::SceneColour {
                            kept: Kept::Shown,
                            lean_shown_remapped: lean,
                        },
                        &blend_desc,
                        &vs,
                        Some(&fs_default),
                        0x1000_0000,
                        0x1000_1000,
                        vs_sgprs.clone(),
                        ps_sgprs.clone(),
                    )
                    .unwrap();
                    assert_eq!(state.blend_attachments.len(), expected_len);
                    for att in &state.blend_attachments {
                        assert_eq!(
                            att.color_write_mask, 0,
                            "target={target:?} mode={mode:?} lean={lean}: blended draw must not write SHOWN"
                        );
                    }
                }
            }

            // Pass-level `resolve_lean_shown_remapped`:
            // 1. All lean non-blended + blended default -> Ok(true)
            let blend_desc = PipelineCreateDesc {
                blend: Some(BlendMode::Add),
                ..base_desc.clone()
            };
            assert_eq!(
                resolve_lean_shown_remapped(
                    Kept::Shown,
                    [
                        (&base_desc, Some(&fs_lean)),
                        (&blend_desc, Some(&fs_default)),
                    ],
                ),
                Ok(true)
            );
            // 2. All default non-blended -> Ok(false)
            assert_eq!(
                resolve_lean_shown_remapped(Kept::Shown, [(&base_desc, Some(&fs_default))]),
                Ok(false)
            );
            // 3. Mixed lean + default non-blended in same Kept::Shown pass -> Err!
            assert!(
                resolve_lean_shown_remapped(
                    Kept::Shown,
                    [
                        (&base_desc, Some(&fs_lean)),
                        (&base_desc, Some(&fs_default)),
                    ],
                )
                .is_err()
            );
            // 4. Direct mismatch in build_graphics_pipeline_state -> Err!
            assert!(
                build_graphics_pipeline_state(
                    target,
                    SubpassKind::SceneColour {
                        kept: Kept::Shown,
                        lean_shown_remapped: true,
                    },
                    &base_desc,
                    &vs,
                    Some(&fs_default),
                    0x1000_0000,
                    0x1000_1000,
                    vs_sgprs.clone(),
                    ps_sgprs.clone(),
                )
                .is_err()
            );
            assert!(
                build_graphics_pipeline_state(
                    target,
                    SubpassKind::SceneColour {
                        kept: Kept::Shown,
                        lean_shown_remapped: false,
                    },
                    &base_desc,
                    &vs,
                    Some(&fs_lean),
                    0x1000_0000,
                    0x1000_1000,
                    vs_sgprs,
                    ps_sgprs,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn visbuf_raster_compute_and_bindless_table_pm4_both_targets() {
        use atrium_gpu_native_proto::{DescArrayDecl, DescArrayKind};

        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            let mut vs = dummy_shader(target, ShaderStage::Vertex, vec![0], vec![], false);
            vs.manifest.abi.vertex_attributes.clear();
            let fs = dummy_shader(
                target,
                ShaderStage::Fragment,
                vec![],
                vec![(0, ProtoVaryingInterp::Flat)],
                false,
            );
            let desc = PipelineCreateDesc {
                vertex: ShaderRef::Compiled(Box::new(vs.clone())),
                fragment: Some(ShaderRef::Compiled(Box::new(fs.clone()))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 80,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            };
            let vs_sgprs = pack_vs_user_sgprs(&VsUserSgprInputs {
                abi: &vs.manifest.abi,
                rings_va: 0x0010_0000,
                base_vertex: 0,
                base_instance: 0,
                desc_table_va: 0x0020_0000,
                direct_buffer_vas: &[],
                push_va: 0x0021_0000,
                push_bytes: &[],
                vertex_ptr_va: 0,
            })
            .unwrap();
            let ps_sgprs = pack_ps_user_sgprs(&PsUserSgprInputs {
                abi: &fs.manifest.abi,
                desc_table_va: 0x0020_1000,
                direct_buffer_vas: &[],
                push_va: 0x0021_0000,
                push_bytes: &[],
            })
            .unwrap();
            let pipe = build_graphics_pipeline_state(
                target,
                SubpassKind::VisBuf,
                &desc,
                &vs,
                Some(&fs),
                0x1000_0000,
                0x1000_1000,
                vs_sgprs,
                ps_sgprs,
            )
            .unwrap();
            assert_eq!(pipe.depth_stencil.depth_compare_op, CompareOp::Greater);
            assert!(pipe.depth_stencil.depth_write_enable);
            assert_eq!(pipe.blend_attachments.len(), 1);

            let w = 64u32;
            let h = 64u32;
            let vb_pitch = ColorFormat::Rg32Uint.checked_aligned_pitch_bytes(w).unwrap();
            let vis_att = ColorAttachment {
                va: 0x0300_0000,
                width: w,
                height: h,
                pitch_bytes: vb_pitch,
                format: ColorFormat::Rg32Uint,
                sample_count: 1,
                tiled_64kb: false,
                dcc: false,
                mip_level: 0,
                mip_levels: 1,
                layer: 0,
                layers: 1,
            };
            let raster_dw = emit_subpass_pm4(&SubpassPm4Spec {
                target,
                rings_va: 0x0010_0000,
                width: w,
                height: h,
                viewport: Some((w, h)),
                color_attachments: vec![vis_att],
                depth_stencil: Some(d32_depth_attachment(0x0400_0000, w, h)),
                depth_htile: None,
                pre_clears: vec![PreClearOp::DmaFill {
                    va: 0x0300_0000,
                    bytes: u64::from(vb_pitch) * u64::from(h),
                    value: 0,
                }],
                timestamps: Some((0x0600_0010, 0x0600_0018)),
                draws: vec![EncodedDraw {
                    pipeline: pipe,
                    index_va: 0,
                    index_count: 3,
                    max_index_count: 3,
                    instance_count: 1,
                    first_instance: 0,
                    non_indexed: true,
                }],
            })
            .unwrap();
            assert!(!raster_dw.is_empty());
            assert_eq!(raster_dw.len() % 8, 0);

            // Bindless descriptor array header encoding.
            let mut cs_abi = dummy_shader(target, ShaderStage::Compute, vec![], vec![], false)
                .manifest
                .abi;
            cs_abi.push = false;
            cs_abi.descriptor_arrays = vec![
                DescArrayDecl {
                    set: 1,
                    binding: 0,
                    kind: DescArrayKind::Buffer,
                    max_count: Some(64),
                },
                DescArrayDecl {
                    set: 1,
                    binding: 3,
                    kind: DescArrayKind::CombinedImageSampler,
                    max_count: Some(64),
                },
            ];
            let tbl = build_descriptor_table_with_arrays(
                &cs_abi,
                &DescriptorTableBindings {
                    buffer: &|_, _| Ok((0x0900_0000, 64)),
                    image: &|_, _| Ok([0; 8]),
                    sampler: &|_, _| Ok([0; 4]),
                },
                &|set, binding| match (set, binding) {
                    (1, 0) => Ok((0x0A00_0000, 4, 16)),
                    (1, 3) => Ok((0x0B00_0000, 8, 48)),
                    _ => Err("unexpected array binding"),
                },
            )
            .unwrap();
            let off0 = cs_abi.try_desc_array_offset(0).unwrap() as usize;
            let off1 = cs_abi.try_desc_array_offset(1).unwrap() as usize;
            assert_eq!(u32::from_le_bytes(tbl[off0 + 8..off0 + 12].try_into().unwrap()), 4);
            assert_eq!(u32::from_le_bytes(tbl[off0 + 12..off0 + 16].try_into().unwrap()), 16);
            assert_eq!(u32::from_le_bytes(tbl[off1 + 8..off1 + 12].try_into().unwrap()), 8);
            assert_eq!(u32::from_le_bytes(tbl[off1 + 12..off1 + 16].try_into().unwrap()), 48);

            let cs_sgprs = pack_cs_user_sgprs(&CsUserSgprInputs {
                abi: &cs_abi,
                desc_table_va: 0x0020_2000,
                direct_buffer_vas: &[],
                push_va: 0,
                push_bytes: &[],
                num_workgroups: [8, 8, 1],
            })
            .unwrap();
            assert_eq!(cs_sgprs.len(), 2);

            let stage = |va: u64, lds: u32| VisBufComputeStage {
                shader_va: va,
                vgprs: 32,
                lds_bytes: lds,
                user_sgprs: cs_sgprs.clone(),
                threads: [8, 8, 1],
            };
            let comp_dw = emit_visbuf_compute_pm4(&VisBufComputePm4Spec {
                target,
                classify: stage(0x1001_0000, 4),
                classify_groups: [8, 8, 1],
                shade_classes: [
                    stage(0x1002_0000, 0),
                    stage(0x1003_0000, 0),
                    stage(0x1004_0000, 0),
                ],
                dispatch_args_va: 0x0C00_0000,
                timestamps: Some((0x0600_0020, 0x0600_0028)),
            })
            .unwrap();
            assert!(!comp_dw.is_empty());
            assert_eq!(comp_dw.len() % 8, 0);
        }
    }

    #[test]
    fn subpass_pm4_dedups_static_pipeline_state_and_emits_dma_repeat_seed() {
        for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
            let mut pipe_a = GraphicsPipelineState::default();
            pipe_a.vs_va = 0x1000_0000;
            pipe_a.ps_va = 0x1000_1000;
            pipe_a.vs_vgprs = 24;
            pipe_a.ps_vgprs = 32;
            pipe_a.vs_export_count = 2;
            pipe_a.vs_base_vertex_sgpr_offset = Some(2);
            pipe_a.vs_user_sgprs = vec![0x0010_0000, 0, 0, 0, 0x0020_0000, 0, 0x0030_0000, 0];
            pipe_a.ps_user_sgprs = vec![0x0040_0000, 0, 0x0050_0000, 0];

            // 64 draws with identical static pipeline state and distinct push/desc SGPRs.
            let mut same_draws = Vec::with_capacity(64);
            for i in 0..64u32 {
                let mut p = pipe_a.clone();
                p.vs_user_sgprs[4] = 0x0020_0000 + i * 0x100;
                p.ps_user_sgprs[0] = 0x0040_0000 + i * 0x40;
                same_draws.push(EncodedDraw {
                    pipeline: p,
                    index_va: 0x2000_0000 + u64::from(i) * 0x100,
                    index_count: 36,
                    max_index_count: 36,
                    instance_count: 1,
                    first_instance: 0,
                    non_indexed: false,
                });
            }

            // Control: 64 draws where vs_va alternates every draw (prevents static dedup).
            let mut alt_draws = same_draws.clone();
            for (i, d) in alt_draws.iter_mut().enumerate() {
                if i % 2 == 1 {
                    d.pipeline.vs_va = 0x1000_2000;
                }
            }

            let make_spec = |draws, pre_clears| SubpassPm4Spec {
                target,
                rings_va: 0x0800_0000,
                width: 1920,
                height: 1080,
                viewport: None,
                color_attachments: scene_color_attachments(
                    Kept::Colour,
                    1920,
                    1080,
                    0x3000_0000,
                    1920 * 16,
                    0,
                    0,
                    0,
                    0,
                    false,
                ),
                depth_stencil: Some(d32_depth_attachment(0x3400_0000, 1920, 1080)),
                depth_htile: None,
                pre_clears,
                timestamps: None,
                draws,
            };

            let dedup_dw = emit_subpass_pm4(&make_spec(
                same_draws,
                vec![PreClearOp::DmaRepeatSeed {
                    va: 0x3000_0000,
                    seed_bytes: 4096,
                    total_bytes: 1920 * 1080 * 16,
                }],
            ))
            .unwrap();
            let full_dw = emit_subpass_pm4(&make_spec(alt_draws, Vec::new())).unwrap();

            assert_eq!(dedup_dw.len() % 8, 0);
            assert_eq!(full_dw.len() % 8, 0);
            // Deduped IB must be > 3x smaller than re-emitting full pipeline per draw.
            assert!(
                dedup_dw.len() * 3 < full_dw.len(),
                "{target:?}: expected >=3x smaller IB with dedup, got {} vs {} dwords",
                dedup_dw.len(),
                full_dw.len()
            );

            // Verify DMA_DATA packets (opcode 0x50) were emitted for the 4 KiB -> 33.18 MiB doubling.
            let mut dma_count = 0usize;
            let mut idx = 0usize;
            while idx < dedup_dw.len() {
                let hdr = dedup_dw[idx];
                if (hdr >> 30) == 3 {
                    let op = (hdr >> 8) & 0xff;
                    let cnt = ((hdr >> 16) & 0x3fff) as usize;
                    if op == 0x50 {
                        dma_count += 1;
                    }
                    idx += cnt + 2;
                } else {
                    idx += 1;
                }
            }
            assert_eq!(
                dma_count, 13,
                "{target:?}: 4 KiB -> 33.18 MB doubling should emit 13 DMA_DATA packets, got {dma_count}"
            );
        }
    }
}
