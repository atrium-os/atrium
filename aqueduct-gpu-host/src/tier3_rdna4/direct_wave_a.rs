//! Host-testable Wave A planners, descriptor packers, BVH8 builders, and RT
//! pipeline helpers for [`super::direct`].
//!
//! All code in this module is pure Rust with zero FreeBSD kernel dependencies
//! so it compiles and runs in unit tests on both macOS and FreeBSD.

#![cfg_attr(not(target_os = "freebsd"), allow(dead_code))]

use aqueduct_gpu::frame::{
    BuildAsEntry, CopyImageCmd, DescriptorWrite, IndexType as WireIndexType, ResolveImageCmd,
};
use aqueduct_gpu::payloads::{
    AccelerationStructureKind, AsBuildSizesPayload, AsBuildSizesResponse, ImageCreatePayload,
    QueryType, RtPipelineCreatePayload, SamplerCreatePayload, WireImageViewType,
};
use aqueduct_gpu::{
    Tier2BlendFactor, Tier2BlendOp, Tier2BlendState, Tier2CompareOp, Tier2CullMode,
    Tier2DepthState, Tier2FrontFace, Tier2LogicOp, Tier2PipelineStateBlob, Tier2PolygonMode,
    Tier2PrimitiveTopology, Tier2StencilOp, Tier2StencilOpState, VertexFormat as WireVertexFormat,
    pipeline::VertexInputState,
};
use atrium_gir::build::build as gir_build;
use atrium_gir::passes::optimize as gir_optimize;
use atrium_gir::{DescriptorArrayKind, Function, Interp, Node, Op, Stage};
use atrium_rdna4_cmd::descriptors::{
    build_image_descriptor as raw_build_image_descriptor,
    build_sampler_descriptor as raw_build_sampler_descriptor, bvh_rsrc_descriptor,
    DescriptorTableBuilder, DescriptorTableLayout, ImageDescParams, ImageFormat as CmdImageFormat,
    ImageUsage, ImageViewType, SamplerAddressMode, SamplerDescParams, SamplerFilter,
    SamplerMipmapMode, IMAGE_ALIGN_BYTES, MAX_ARRAY_LAYERS, MAX_MIP_LEVELS,
    MAX_TEXEL_BUFFER_ELEMENTS, SW_MODE_LINEAR,
};
/// Image descriptors for the target's generation.
fn build_image_descriptor(p: &ImageDescParams) -> Result<[u32; 8], &'static str> {
    if super::target::is_gfx10() {
        return atrium_rdna4_cmd::descriptors::build_image_descriptor_gfx10(p);
    }
    raw_build_image_descriptor(p)
}

/// Sampler descriptors for the target's generation.
fn build_sampler_descriptor(p: &SamplerDescParams) -> Result<[u32; 4], &'static str> {
    if super::target::is_gfx10() {
        return atrium_rdna4_cmd::descriptors::build_sampler_descriptor_gfx10(p);
    }
    raw_build_sampler_descriptor(p)
}

use atrium_rdna4_cmd::graphics::{
    sum_occlusion_slot, BlendAttachmentState, BlendFactor, BlendOp, ColorFormat, CompareOp,
    CullMode, DepthBiasRepresentation, DepthBiasState, DepthStencilFormat, DepthStencilState, FrontFace,
    GraphicsPipelineState, IndexType, LogicOp, PolygonMode, PrimitiveTopology, RasterizerState,
    StencilFaceState, StencilOp, VaryingDesc, VaryingInterp, COLOR_PITCH, OCCLUSION_SLOT_BYTES,
};
use atrium_rdna4_compiler::{
    compile_rt_uber_kernel_with_local_size, rt::RtHitGroup, rt::RtPipelineDesc, rt::RtSbtConfig,
    vertex_fetch, Abi, Binary, Options as CompilerOptions,
};
use atrium_rdna4_rt::{
    build_blas, build_blas_aabbs, build_tlas, refit_blas_geometries, refit_tlas, AabbInput,
    AccelStructHeader, AccelStructKind as RtAccelKind, BlasGeometryInput, BuildOptions,
    BuildQuality, BuiltBvh, InstanceInput, TriangleInput, ACCEL_HEADER_BYTES, INVALID_NODE,
    MAX_INSTANCES, MAX_PRIMITIVES, NODE_ALIGN_BYTES,
};
use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};
use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

#[allow(unused_imports)]
pub(crate) use crate::tier3_common::shader_meta::{
    gir_uses_kill, gir_uses_kill_in_func, spirv_has_early_fragment_tests, spirv_writes_memory,
};
#[allow(unused_imports)]
pub(crate) use crate::tier3_common::wire_decode::{
    alloc_push_ring_offset, choose_buffer_slab_tier, choose_rt_trace_rays_local_size,
    clip_clear_rect, compute_blit_z_sample, copy_image_dst_extent,
    decode_trace_rays_indirect2_cmd, decode_trace_rays_indirect_dims,
    effective_callable_sbt_size, effective_push_copy_len, has_push_ring_space,
    normalize_single_record_sbt_region, pack_query_result_entry, parse_begin_render_pass,
    parse_bind_color_attachments, parse_blit_regions, parse_buf_img_copy_regions,
    parse_opt_env_flag, resolve_subresource_ranges, should_use_query_pool_staging_slab,
    validate_copy_buffer, validate_dispatch_base, validate_dispatch_groups,
    validate_indirect_draw_params, validate_sbt_region, BufferImageCopyRegion, BufferSlabTier,
    ImageBlitRegion, ParsedBeginRenderPass, ResolvedSubresourceRange, LARGE_STAGING_SLAB_BYTES,
    LARGE_STAGING_SLAB_MAX_ALLOC, LARGE_VRAM_SLAB_BYTES, LARGE_VRAM_SLAB_MAX_ALLOC,
    MAX_DISPATCH_DIM, MAX_DISPATCH_TOTAL_GROUPS, MAX_INDIRECT_DRAWS, MAX_RT_VARIANTS,
    STAGING_SLAB_BYTES, STAGING_SLAB_MAX_ALLOC, VRAM_SLAB_BYTES, VRAM_SLAB_MAX_ALLOC,
};

/// Env toggle for low-VGPR, coalesced-push RDNA4 BVH8 ray-query traversal (`ATRIUM_RDNA4_RT_FAST_TRAVERSAL`, default `1`).
pub(crate) fn rt_fast_traversal_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("ATRIUM_RDNA4_RT_FAST_TRAVERSAL")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// Env toggle for Wave 23 RDNA4 RT traversal optimizations (SoA LDS stack,
/// dead `RayQuery` VGPR pruning, packed-prefix box skip) and lazy GPU shadow
/// flush (`ATRIUM_RDNA4_WAVE23_RT_OPT`, default `1`).
pub(crate) fn rt_wave23_opt_enabled() -> bool {
    std::env::var("ATRIUM_RDNA4_WAVE23_RT_OPT")
        .ok()
        .map(|v| {
            let s = v.trim();
            !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
        })
        .unwrap_or(true)
}

/// Env toggle for Wave 24 RDNA4 RT traversal optimizations (16-entry SoA
/// LDS stack for 2x occupancy, fast BVH-only dispatch, batched child pushes,
/// no private-stack LDS zero-init/barrier, LDS WGP_MODE)
/// (`ATRIUM_RDNA4_WAVE24_RT_OPT`, default `1`).
pub(crate) fn rt_wave24_opt_enabled() -> bool {
    std::env::var("ATRIUM_RDNA4_WAVE24_RT_OPT")
        .ok()
        .map(|v| {
            let s = v.trim();
            !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
        })
        .unwrap_or(true)
}

/// Env toggle for Wave 25 RDNA4 streaming bandwidth optimizations (`TH_NT` on
/// straight-line disjoint compute SSBOs and scoped `PipelineBarrier` L1
/// invalidation) (`ATRIUM_RDNA4_WAVE25_STREAM_OPT`, default `1`).
pub(crate) fn stream_nt_opt_enabled() -> bool {
    std::env::var("ATRIUM_RDNA4_WAVE25_STREAM_OPT")
        .ok()
        .map(|v| {
            let s = v.trim();
            !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
        })
        .unwrap_or(true)
}

/// Env toggle for Wave 26 RDNA4 RT pipeline optimizations (8x8 workgroup
/// tiling, `WGP_MODE = 1`, dead HitAttribute pruning)
/// (`ATRIUM_RDNA4_WAVE26_RT_PIPE_OPT`, default `1`).
pub(crate) fn rt_wave26_pipe_opt_enabled() -> bool {
    std::env::var("ATRIUM_RDNA4_WAVE26_RT_PIPE_OPT")
        .ok()
        .map(|v| {
            let s = v.trim();
            !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
        })
        .unwrap_or(true)
}

/// Env toggle for Wave 27 RDNA4 multi-bounce RT LDS stack aliasing
/// (`ATRIUM_RDNA4_WAVE27_RT_MULTIBOUNCE_OPT`, default `1`).
pub(crate) fn rt_wave27_multibounce_opt_enabled() -> bool {
    std::env::var("ATRIUM_RDNA4_WAVE27_RT_MULTIBOUNCE_OPT")
        .ok()
        .map(|v| {
            let s = v.trim();
            !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
        })
        .unwrap_or(true)
}

/// Env toggle for Wave 31 RDNA4 hybrid LDS + per-lane scratch BVH stack spill
/// (`ATRIUM_RDNA4_WAVE31_BVH_SPILL`, default `1`).
pub(crate) fn rt_wave31_bvh_spill_enabled() -> bool {
    std::env::var("ATRIUM_RDNA4_WAVE31_BVH_SPILL")
        .ok()
        .map(|v| {
            let s = v.trim();
            !(s == "0" || s.eq_ignore_ascii_case("false") || s.eq_ignore_ascii_case("off"))
        })
        .unwrap_or(true)
}

/// Env toggle for Wave 28 lazy large VRAM & staging sub-allocation slabs
/// (`ATRIUM_RDNA4_WAVE28_SLAB_OPT`, default `1`).
/// `ATRIUM_VK_DIRECT_MAP=1`: host-visible memory gets its own exportable BO
/// that the app maps directly. Off by default; `0` turns it off even where
/// the bundle holds `direct-map`.
pub(crate) fn direct_map_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("ATRIUM_VK_DIRECT_MAP").ok().as_deref() {
        Some("1") => true,
        Some("0") => false,
        // A jailed process gets no environment: its bundle says yes by
        // holding the file `direct-map` at its root (beside `bin/`).
        _ => std::env::current_exe().ok()
            .and_then(|exe| Some(exe.parent()?.parent()?.join("direct-map")))
            .is_some_and(|mark| mark.is_file()),
    })
}

pub(crate) fn wave28_large_slab_opt_enabled() -> bool {
    parse_opt_env_flag(std::env::var("ATRIUM_RDNA4_WAVE28_SLAB_OPT").ok().as_deref())
}

/// Env toggle for Wave 29 draw-loop optimizations, stack-bounded vertex validation,
/// shortened push-constant uploads, and pre-warmed 16 MiB slabs (`ATRIUM_RDNA4_WAVE29_OPT`, default `1`).
pub(crate) fn wave29_opt_enabled() -> bool {
    parse_opt_env_flag(std::env::var("ATRIUM_RDNA4_WAVE29_OPT").ok().as_deref())
}

/// Env toggle for Wave 30 hardware single-packet multi-draw indirect
/// (`DRAW_INDIRECT_MULTI` / `DRAW_INDEX_INDIRECT_MULTI`, `ATRIUM_RDNA4_WAVE30_MDI_OPT`, default `1`).
pub(crate) fn wave30_mdi_opt_enabled() -> bool {
    parse_opt_env_flag(std::env::var("ATRIUM_RDNA4_WAVE30_MDI_OPT").ok().as_deref())
}

/// Return true when a `PipelineBarrier` destination stage mask needs an L1
/// invalidation (`acquire_l1()`). When `stream_opt` is true, pure
/// `TRANSFER | BOTTOM_OF_PIPE | HOST` destinations read L2/memory directly after
/// `cs_partial_flush()` so L1 invalidation can be skipped.
pub(crate) fn pipeline_barrier_needs_l1_acquire(dst_stage_mask: u32, stream_opt: bool) -> bool {
    if !stream_opt || dst_stage_mask == 0 {
        return true;
    }
    const L2_ONLY_DST_STAGES: u32 = 0x0000_1000 | 0x0000_2000 | 0x0000_4000;
    (dst_stage_mask & !L2_ONLY_DST_STAGES) != 0
}

pub(crate) fn depth_bias_representation_from_u8(rep: u8) -> DepthBiasRepresentation {
    match rep {
        1 => DepthBiasRepresentation::LeastRepresentableValueForceUnorm,
        2 => DepthBiasRepresentation::Float,
        _ => DepthBiasRepresentation::LeastRepresentableValueFormat,
    }
}

/// A float an app may legally pass as a blend constant or depth bias, made
/// finite for the hardware register: NaN is 0, an infinity the largest
/// finite value of its sign. (Vulkan puts no range on these, so refusing
/// them would fail valid work.)
pub(crate) fn finite_reg(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else if v.is_infinite() {
        f32::MAX.copysign(v)
    } else {
        v
    }
}

pub(crate) fn depth_bias_from_raster(
    r: &aqueduct_gpu::Tier2RasterState,
) -> Result<DepthBiasState, String> {
    Ok(DepthBiasState {
        constant_factor: finite_reg(r.depth_bias_constant_factor),
        clamp: finite_reg(r.depth_bias_clamp),
        slope_factor: finite_reg(r.depth_bias_slope_factor),
        representation: depth_bias_representation_from_u8(r.depth_bias_representation),
        exact: r.depth_bias_exact,
    })
}

/// Extract validated static depth-bias factors from `Tier2PipelineStateBlob`,
/// even when `depth_bias_enable` is initially false so a later dynamic
/// `vkCmdSetDepthBiasEnable(VK_TRUE)` restores them.
pub(crate) fn extract_static_depth_bias(
    state: &Tier2PipelineStateBlob,
) -> Result<Option<DepthBiasState>, String> {
    let Some(r) = &state.raster else {
        return Ok(None);
    };
    if !r.depth_bias_enable
        && r.depth_bias_constant_factor == 0.0
        && r.depth_bias_clamp == 0.0
        && r.depth_bias_slope_factor == 0.0
        && r.depth_bias_representation == 0
        && !r.depth_bias_exact
    {
        return Ok(None);
    }
    Ok(Some(depth_bias_from_raster(r)?))
}

pub(crate) const MAX_DESCRIPTOR_ARRAY_SLOTS: usize = 1024;
pub(crate) const MAX_DESCRIPTOR_ARRAY_TOTAL_ENTRIES: usize = 4096;

pub(crate) const RT_HANDLE_SIZE: u32 = 32;
pub(crate) const MAX_RT_STAGES: usize = 256;
pub(crate) const MAX_RT_GROUPS: usize = 256;
pub(crate) const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const IMAGE_PAGE_SIZE: u64 = 4096;

/// Classified Vulkan image format metadata for RDNA4 direct graphics/compute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectImageKind {
    Color {
        cb_format: ColorFormat,
        desc_format: CmdImageFormat,
        bpp: u32,
        is_srgb: bool,
    },
    StorageOnly {
        desc_format: CmdImageFormat,
        bpp: u32,
    },
    DepthStencil {
        db_format: DepthStencilFormat,
        desc_format: Option<CmdImageFormat>,
        z_bpp: u32,
        has_stencil: bool,
    },
    BlockCompressed {
        desc_format: CmdImageFormat,
        block_w: u32,
        block_h: u32,
        block_bytes: u32,
    },
}

impl DirectImageKind {
    pub fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Color { bpp, .. } | Self::StorageOnly { bpp, .. } => bpp,
            Self::DepthStencil { z_bpp, .. } => z_bpp,
            Self::BlockCompressed { block_bytes, .. } => block_bytes,
        }
    }

    pub const fn is_bc(self) -> bool {
        matches!(self, Self::BlockCompressed { .. })
    }

    pub const fn block_extent(self) -> (u32, u32) {
        match self {
            Self::BlockCompressed { block_w, block_h, .. } => (block_w, block_h),
            _ => (1, 1),
        }
    }

    pub const fn block_bytes(self) -> u32 {
        match self {
            Self::Color { bpp, .. } | Self::StorageOnly { bpp, .. } => bpp,
            Self::DepthStencil { z_bpp, .. } => z_bpp,
            Self::BlockCompressed { block_bytes, .. } => block_bytes,
        }
    }

    /// Whether a view of this kind may stand for an image of kind `image`.
    /// A descriptor addresses the image's memory with the view's element
    /// size and the image's swizzle and footprint, so the two must agree on
    /// element bytes and block shape: a larger element would address past
    /// the footprint, a smaller one would misplace texels in a tiled image.
    pub const fn view_fits_image(self, image: Self) -> bool {
        self.is_bc() == image.is_bc()
            && self.block_extent().0 == image.block_extent().0
            && self.block_extent().1 == image.block_extent().1
            && self.block_bytes() == image.block_bytes()
    }

    pub fn color_format(self) -> Option<ColorFormat> {
        match self {
            Self::Color { cb_format, .. } => Some(cb_format),
            _ => None,
        }
    }

    pub fn desc_format(self) -> Option<CmdImageFormat> {
        match self {
            Self::Color { desc_format, .. }
            | Self::StorageOnly { desc_format, .. }
            | Self::BlockCompressed { desc_format, .. } => Some(desc_format),
            Self::DepthStencil { desc_format, .. } => desc_format,
        }
    }

    pub fn depth_format(self) -> Option<DepthStencilFormat> {
        match self {
            Self::DepthStencil { db_format, .. } => Some(db_format),
            _ => None,
        }
    }

    pub const fn is_integer_color(self) -> bool {
        matches!(
            self,
            Self::Color {
                cb_format: ColorFormat::R8Uint
                    | ColorFormat::R8Sint
                    | ColorFormat::Rg8Uint
                    | ColorFormat::Rg8Sint
                    | ColorFormat::Rgba8Uint
                    | ColorFormat::Rgba8Sint
                    | ColorFormat::R16Uint
                    | ColorFormat::R16Sint
                    | ColorFormat::Rg16Uint
                    | ColorFormat::Rg16Sint
                    | ColorFormat::Rgba16Uint
                    | ColorFormat::Rgba16Sint
                    | ColorFormat::R32Uint
                    | ColorFormat::R32Sint
                    | ColorFormat::Rg32Uint
                    | ColorFormat::Rg32Sint
                    | ColorFormat::Rgba32Uint
                    | ColorFormat::Rgba32Sint,
                ..
            }
        )
    }
}

/// Map a Vulkan `VkFormat` integer to [`DirectImageKind`].
pub(crate) fn vk_format_to_image_kind(vk_format: u32) -> Result<DirectImageKind, String> {
    let color = |cb_format, desc_format, bpp, is_srgb| {
        Ok(DirectImageKind::Color { cb_format, desc_format, bpp, is_srgb })
    };
    let bc = |desc_format, block_bytes| {
        Ok(DirectImageKind::BlockCompressed {
            desc_format,
            block_w: 4,
            block_h: 4,
            block_bytes,
        })
    };
    match vk_format {
        4 => color(ColorFormat::R5G6B5Unorm, CmdImageFormat::R5G6B5Unorm, 2, false),
        9 => color(ColorFormat::R8Unorm, CmdImageFormat::R8Unorm, 1, false),
        10 => color(ColorFormat::R8Snorm, CmdImageFormat::R8Snorm, 1, false),
        13 => color(ColorFormat::R8Uint, CmdImageFormat::R8Uint, 1, false),
        14 => color(ColorFormat::R8Sint, CmdImageFormat::R8Sint, 1, false),
        16 => color(ColorFormat::Rg8Unorm, CmdImageFormat::Rg8Unorm, 2, false),
        17 => color(ColorFormat::Rg8Snorm, CmdImageFormat::Rg8Snorm, 2, false),
        20 => color(ColorFormat::Rg8Uint, CmdImageFormat::Rg8Uint, 2, false),
        21 => color(ColorFormat::Rg8Sint, CmdImageFormat::Rg8Sint, 2, false),
        37 => color(ColorFormat::Rgba8Unorm, CmdImageFormat::Rgba8Unorm, 4, false),
        38 => color(ColorFormat::Rgba8Snorm, CmdImageFormat::Rgba8Snorm, 4, false),
        41 => color(ColorFormat::Rgba8Uint, CmdImageFormat::Rgba8Uint, 4, false),
        42 => color(ColorFormat::Rgba8Sint, CmdImageFormat::Rgba8Sint, 4, false),
        43 => color(ColorFormat::Rgba8Srgb, CmdImageFormat::Rgba8Srgb, 4, true),
        44 => color(ColorFormat::Bgra8Unorm, CmdImageFormat::Bgra8Unorm, 4, false),
        50 => color(ColorFormat::Bgra8Srgb, CmdImageFormat::Bgra8Srgb, 4, true),
        64 => color(ColorFormat::Rgb10A2Unorm, CmdImageFormat::Rgb10A2Unorm, 4, false),
        70 => color(ColorFormat::R16Unorm, CmdImageFormat::R16Unorm, 2, false),
        71 => color(ColorFormat::R16Snorm, CmdImageFormat::R16Snorm, 2, false),
        74 => color(ColorFormat::R16Uint, CmdImageFormat::R16Uint, 2, false),
        75 => color(ColorFormat::R16Sint, CmdImageFormat::R16Sint, 2, false),
        76 => color(ColorFormat::R16Sfloat, CmdImageFormat::R16Sfloat, 2, false),
        77 => color(ColorFormat::Rg16Unorm, CmdImageFormat::Rg16Unorm, 4, false),
        78 => color(ColorFormat::Rg16Snorm, CmdImageFormat::Rg16Snorm, 4, false),
        81 => color(ColorFormat::Rg16Uint, CmdImageFormat::Rg16Uint, 4, false),
        82 => color(ColorFormat::Rg16Sint, CmdImageFormat::Rg16Sint, 4, false),
        83 => color(ColorFormat::Rg16Sfloat, CmdImageFormat::Rg16Sfloat, 4, false),
        91 => color(ColorFormat::Rgba16Unorm, CmdImageFormat::Rgba16Unorm, 8, false),
        92 => color(ColorFormat::Rgba16Snorm, CmdImageFormat::Rgba16Snorm, 8, false),
        95 => color(ColorFormat::Rgba16Uint, CmdImageFormat::Rgba16Uint, 8, false),
        96 => color(ColorFormat::Rgba16Sint, CmdImageFormat::Rgba16Sint, 8, false),
        97 => color(ColorFormat::Rgba16F, CmdImageFormat::Rgba16F, 8, false),
        98 => color(ColorFormat::R32Uint, CmdImageFormat::R32Uint, 4, false),
        99 => color(ColorFormat::R32Sint, CmdImageFormat::R32Sint, 4, false),
        100 => color(ColorFormat::R32Sfloat, CmdImageFormat::R32Float, 4, false),
        101 => color(ColorFormat::Rg32Uint, CmdImageFormat::Rg32Uint, 8, false),
        102 => color(ColorFormat::Rg32Sint, CmdImageFormat::Rg32Sint, 8, false),
        103 => color(ColorFormat::Rg32Sfloat, CmdImageFormat::Rg32Sfloat, 8, false),
        107 => color(ColorFormat::Rgba32Uint, CmdImageFormat::Rgba32Uint, 16, false),
        108 => color(ColorFormat::Rgba32Sint, CmdImageFormat::Rgba32Sint, 16, false),
        109 => color(ColorFormat::Rgba32F, CmdImageFormat::Rgba32F, 16, false),
        122 => color(ColorFormat::B10G11R11Ufloat, CmdImageFormat::B10G11R11Ufloat, 4, false),
        124 => Ok(DirectImageKind::DepthStencil {
            db_format: DepthStencilFormat::D16Unorm,
            desc_format: Some(CmdImageFormat::D16Unorm),
            z_bpp: 2,
            has_stencil: false,
        }),
        126 => Ok(DirectImageKind::DepthStencil {
            db_format: DepthStencilFormat::D32Sfloat,
            desc_format: Some(CmdImageFormat::D32Sfloat),
            z_bpp: 4,
            has_stencil: false,
        }),
        129 => Ok(DirectImageKind::DepthStencil {
            db_format: DepthStencilFormat::D24UnormS8Uint,
            desc_format: None,
            z_bpp: 4,
            has_stencil: true,
        }),
        130 => Ok(DirectImageKind::DepthStencil {
            db_format: DepthStencilFormat::D32SfloatS8Uint,
            desc_format: None,
            z_bpp: 4,
            has_stencil: true,
        }),
        131 => bc(CmdImageFormat::Bc1RgbUnorm, 8),
        132 => bc(CmdImageFormat::Bc1RgbSrgb, 8),
        133 => bc(CmdImageFormat::Bc1RgbaUnorm, 8),
        134 => bc(CmdImageFormat::Bc1RgbaSrgb, 8),
        135 => bc(CmdImageFormat::Bc2Unorm, 16),
        136 => bc(CmdImageFormat::Bc2Srgb, 16),
        137 => bc(CmdImageFormat::Bc3Unorm, 16),
        138 => bc(CmdImageFormat::Bc3Srgb, 16),
        139 => bc(CmdImageFormat::Bc4Unorm, 8),
        140 => bc(CmdImageFormat::Bc4Snorm, 8),
        141 => bc(CmdImageFormat::Bc5Unorm, 16),
        142 => bc(CmdImageFormat::Bc5Snorm, 16),
        143 => bc(CmdImageFormat::Bc6hUfloat, 16),
        144 => bc(CmdImageFormat::Bc6hSfloat, 16),
        145 => bc(CmdImageFormat::Bc7Unorm, 16),
        146 => bc(CmdImageFormat::Bc7Srgb, 16),
        other => Err(format!("unsupported VkFormat {other} on RDNA4 direct backend")),
    }
}

/// Layer-major linear mip/array footprint matching `atrium_rdna4_cmd::descriptors::build_image_descriptor`.
#[derive(Debug, Clone)]
pub(crate) struct ImageLayoutInfo {
    pub one_layer_bytes: u64,
    pub total_bytes: u64,
    pub mip_offsets: Vec<u64>,
    pub mip_pitches: Vec<u32>,
    pub mip_extents: Vec<(u32, u32)>,
}

/// Compute checked layer-major linear mip/array offsets bounded by [`MAX_IMAGE_BYTES`].
#[allow(dead_code)]
pub(crate) fn compute_image_layout(
    width: u32,
    height: u32,
    bpp: u32,
    mip_levels: u32,
    array_layers: u32,
    base_pitch: u32,
) -> Result<ImageLayoutInfo, String> {
    compute_image_layout_blocks(
        width,
        height,
        1,
        1,
        bpp,
        mip_levels,
        array_layers,
        base_pitch,
    )
}

/// GFX12 linear 3D / implicit-pitch surfaces align rendering row pitch to 128B
/// while aligning slice pitch to 256B (`IMAGE_ALIGN_BYTES`).
pub(crate) const GFX12_LINEAR_ROW_ALIGN_BYTES: u32 = 128;

/// Compute checked layer-major linear mip/array offsets for texel or block-compressed surfaces.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_image_layout_blocks(
    width: u32,
    height: u32,
    block_w: u32,
    block_h: u32,
    block_bytes: u32,
    mip_levels: u32,
    array_layers: u32,
    base_pitch: u32,
) -> Result<ImageLayoutInfo, String> {
    compute_image_layout_blocks_with_row_align(
        width,
        height,
        block_w,
        block_h,
        block_bytes,
        mip_levels,
        array_layers,
        base_pitch,
        if !super::target::is_gfx10() && (mip_levels > 1 || block_w > 1 || block_h > 1) {
            GFX12_LINEAR_ROW_ALIGN_BYTES
        } else {
            IMAGE_ALIGN_BYTES as u32
        },
    )
}

/// Compute checked layer-major linear mip/array offsets with an explicit per-mip row alignment.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_image_layout_blocks_with_row_align(
    width: u32,
    height: u32,
    block_w: u32,
    block_h: u32,
    block_bytes: u32,
    mip_levels: u32,
    array_layers: u32,
    base_pitch: u32,
    row_align: u32,
) -> Result<ImageLayoutInfo, String> {
    linear_layout_for(
        width, height, block_w, block_h, block_bytes, mip_levels, array_layers, base_pitch, row_align,
        super::target::is_gfx10(),
    )
}

/// The linear layout for one generation: `gfx10` pads every level's rows
/// to 256 bytes (addrlib's `Gfx10Lib::HwlComputeSurfaceInfoLinear`), GFX12
/// levels past 0 to 128.
#[allow(clippy::too_many_arguments)]
pub(crate) fn linear_layout_for(
    width: u32,
    height: u32,
    block_w: u32,
    block_h: u32,
    block_bytes: u32,
    mip_levels: u32,
    array_layers: u32,
    base_pitch: u32,
    row_align: u32,
    gfx10: bool,
) -> Result<ImageLayoutInfo, String> {
    if !(1..=MAX_MIP_LEVELS).contains(&mip_levels) {
        return Err(format!("image mip_levels {mip_levels} not in 1..={MAX_MIP_LEVELS}"));
    }
    if !(1..=MAX_ARRAY_LAYERS).contains(&array_layers) {
        return Err(format!("image array_layers {array_layers} not in 1..={MAX_ARRAY_LAYERS}"));
    }
    if block_w == 0 || block_h == 0 || block_bytes == 0 || row_align == 0 {
        return Err("invalid image block dimensions".into());
    }
    let mut one_layer_bytes = 0u64;
    let mut mip_offsets = vec![0u64; mip_levels as usize];
    let mut mip_pitches = Vec::with_capacity(mip_levels as usize);
    let mut mip_extents = Vec::with_capacity(mip_levels as usize);
    let mut mip_slice_bytes = Vec::with_capacity(mip_levels as usize);
    if mip_levels == 1 && array_layers == 1 {
        let lw = width;
        let lh = height;
        let lh_blocks = lh.div_ceil(block_h);
        let slice_pitch = u64::from(base_pitch)
            .checked_next_multiple_of(IMAGE_ALIGN_BYTES)
            .ok_or("image mip slice pitch overflow")?;
        let level_bytes = slice_pitch
            .checked_mul(u64::from(lh_blocks))
            .ok_or("image mip byte footprint overflow")?;
        mip_pitches.push(base_pitch);
        mip_extents.push((lw, lh));
        mip_slice_bytes.push(level_bytes);
        one_layer_bytes = level_bytes;
    } else {
        for level in 0..mip_levels {
            let lw = (width >> level).max(1);
            let lh = (height >> level).max(1);
            // GFX12 ADDR3_LINEAR allocates each mip level using ceiling-shift dimensions:
            // ShiftCeil(dim, level) = ((dim - 1) >> level) + 1 (identical to dim >> level for POT).
            let hw_lw = ((width - 1) >> level) + 1;
            let hw_lh = ((height - 1) >> level) + 1;
            let lw_blocks = hw_lw.div_ceil(block_w);
            let lh_blocks = hw_lh.div_ceil(block_h);
            let lvl_align = if level == 0 {
                row_align
            } else if gfx10 {
                IMAGE_ALIGN_BYTES as u32
            } else {
                GFX12_LINEAR_ROW_ALIGN_BYTES
            };
            let row_pitch = lw_blocks
                .checked_mul(block_bytes)
                .and_then(|b| b.checked_next_multiple_of(lvl_align))
                .ok_or("image mip row pitch overflow")?;
            let slice_pitch = u64::from(row_pitch)
                .checked_next_multiple_of(IMAGE_ALIGN_BYTES)
                .ok_or("image mip slice pitch overflow")?;
            let level_bytes = slice_pitch
                .checked_mul(u64::from(lh_blocks))
                .ok_or("image mip byte footprint overflow")?;
            mip_pitches.push(row_pitch);
            mip_extents.push((lw, lh));
            mip_slice_bytes.push(level_bytes);
        }
        // GFX12 linear multi-mip / layered surfaces lay out mips in reverse order
        // from smallest mip (mip_levels - 1) at offset 0 up to mip 0.
        for level in (0..mip_levels as usize).rev() {
            mip_offsets[level] = one_layer_bytes;
            one_layer_bytes = one_layer_bytes
                .checked_add(mip_slice_bytes[level])
                .ok_or("image layer byte footprint overflow")?;
        }
    }
    let total_bytes = one_layer_bytes
        .checked_mul(u64::from(array_layers))
        .ok_or("image total byte footprint overflow")?;
    if total_bytes > MAX_IMAGE_BYTES {
        return Err(format!(
            "image footprint {total_bytes} exceeds max {MAX_IMAGE_BYTES}"
        ));
    }
    Ok(ImageLayoutInfo {
        one_layer_bytes,
        total_bytes,
        mip_offsets,
        mip_pitches,
        mip_extents,
    })
}

/// Where the gfx10 CB draws into mip `mip` of layer `layer` of a linear
/// image: `(byte offset, width, height, row pitch)`, the width and height
/// as the hardware lays the level out (each side shifted down, rounded up).
/// The gfx10 CB has no pitch register: it takes a target's rows as its
/// width times `bpp` rounded up to 256 bytes, so the level's pitch must be
/// that, and its offset 256-byte aligned; anything else is refused.
pub(crate) fn gfx10_colour_mip_rows(
    layout: &ImageLayoutInfo,
    width: u32,
    height: u32,
    mip: u32,
    layer: u32,
    array_layers: u32,
    bpp: u32,
) -> Result<(u64, u32, u32, u32), String> {
    let (off, pitch, _, _) = image_subresource_offset(layout, mip, layer, array_layers)?;
    let up = |d: u32| d.checked_sub(1).and_then(|d| d.checked_shr(mip)).map(|d| d + 1).ok_or("empty image or mip past 31");
    let (w, h) = (up(width)?, up(height)?);
    let cb_pitch = w.checked_mul(bpp).and_then(|b| b.checked_next_multiple_of(IMAGE_ALIGN_BYTES as u32));
    if cb_pitch != Some(pitch) {
        return Err(format!("mip {mip}: its rows ({pitch} bytes) are not what the CB takes for {w} pixels"));
    }
    if off % IMAGE_ALIGN_BYTES != 0 {
        return Err(format!("mip {mip} is not 256-byte aligned"));
    }
    Ok((off, w, h, pitch))
}

/// Resolve `(byte_offset, pitch_bytes, mip_width, mip_height)` for one `(mip_level, array_layer)` subresource.
pub(crate) fn image_subresource_offset(
    layout: &ImageLayoutInfo,
    mip_level: u32,
    array_layer: u32,
    array_layers: u32,
) -> Result<(u64, u32, u32, u32), String> {
    if array_layer >= array_layers {
        return Err(format!(
            "array_layer {array_layer} >= array_layers {array_layers}"
        ));
    }
    let mip_idx = usize::try_from(mip_level).map_err(|_| "mip_level overflow")?;
    let &mip_off = layout
        .mip_offsets
        .get(mip_idx)
        .ok_or_else(|| format!("mip_level {mip_level} >= mip_levels {}", layout.mip_offsets.len()))?;
    let pitch = layout.mip_pitches[mip_idx];
    let (mw, mh) = layout.mip_extents[mip_idx];
    let byte_off = u64::from(array_layer)
        .checked_mul(layout.one_layer_bytes)
        .and_then(|base| base.checked_add(mip_off))
        .ok_or("image subresource byte offset overflow")?;
    Ok((byte_off, pitch, mw, mh))
}

/// Resolved image format, layout, and minimum backing allocation size for an image create request.
#[derive(Debug, Clone)]
pub(crate) struct ComputedImageFootprint {
    pub kind: DirectImageKind,
    pub pitch_bytes: u32,
    pub layout: ImageLayoutInfo,
    pub alloc_bytes: u64,
    pub samples: u8,
    pub tiled_64kb: bool,
    /// The swizzle the image is allocated with (`SW_MODE_LINEAR`,
    /// `SW_MODE_64KB_2D`, or on gfx1036 `SW_MODE_GFX10_64KB_R_X` for tiled
    /// colour). Every descriptor, colour target, copy and readback of the
    /// image uses it.
    pub sw_mode: u32,
}

pub(crate) const fn is_tiled_64kb_1x_color(
    width: u32,
    height: u32,
    mip_levels: u32,
    array_layers: u32,
    samples: u8,
    is_color_4bpp: bool,
) -> bool {
    samples == 1
        && mip_levels == 1
        && array_layers == 1
        && width >= 64
        && height >= 64
        && (width > 64 || height > 64)
        && is_color_4bpp
}

/// `ATRIUM_RDNA2_TILED_COLOR=0` keeps every gfx1036 colour image linear (A/B).
pub(crate) fn gfx10_tiled_colour_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ATRIUM_RDNA2_TILED_COLOR").map_or(true, |v| v != "0"))
}

/// Usages a gfx1036 tiled colour image may have: transfer, sampled, colour
/// attachment, transient. Storage and input attachments stay linear until
/// they are checked tiled.
const GFX10_TILED_COLOUR_USAGE: u32 = 0x01 | 0x02 | 0x04 | 0x10 | 0x40;

/// Compute the 256B-aligned mip/layer layout (or 64 KiB tiled MSAA layout) and page-aligned minimum VRAM allocation.
pub(crate) fn compute_image_footprint(
    req: &ImageCreatePayload,
) -> Result<ComputedImageFootprint, String> {
    let gfx10 = super::target::is_gfx10();
    let fp = compute_image_footprint_for_target(req, gfx10, gfx10 && gfx10_tiled_colour_enabled())?;
    gfx10_tiled_swizzle_ok(&fp, gfx10)?;
    Ok(fp)
}

/// On GFX10.3 a tiled depth image is `SW_64KB_Z_X` (`SW_MODE_64KB_2D`) and a
/// tiled colour image `SW_64KB_R_X`; the two must never swap, since every
/// view of the image (including the R32/R16 views copies use) takes the
/// image's swizzle.
pub(crate) fn gfx10_tiled_swizzle_ok(fp: &ComputedImageFootprint, gfx10: bool) -> Result<(), String> {
    use atrium_rdna4_cmd::descriptors::{SW_MODE_64KB_2D, SW_MODE_GFX10_64KB_R_X};
    let depth = matches!(fp.kind, DirectImageKind::DepthStencil { .. });
    let ok = match (fp.tiled_64kb, fp.sw_mode) {
        (false, SW_MODE_LINEAR) => true,
        (true, SW_MODE_64KB_2D) => !gfx10 || depth,
        (true, SW_MODE_GFX10_64KB_R_X) => gfx10 && !depth && fp.samples == 1,
        _ => false,
    };
    if !ok {
        return Err(format!(
            "image footprint swizzle {} (tiled {}) does not fit a {} image on {}",
            fp.sw_mode,
            fp.tiled_64kb,
            if depth { "depth" } else { "colour" },
            if gfx10 { "RDNA2 (gfx1036)" } else { "GFX12" }
        ));
    }
    Ok(())
}

fn compute_image_footprint_for_target(
    req: &ImageCreatePayload,
    gfx10: bool,
    gfx10_tiled_colour: bool,
) -> Result<ComputedImageFootprint, String> {
    use atrium_rdna4_cmd::descriptors::{SW_MODE_64KB_2D, SW_MODE_GFX10_64KB_R_X};
    if !(1..=MAX_ARRAY_LAYERS).contains(&req.depth)
        || !(1..=MAX_MIP_LEVELS).contains(&req.mip_levels)
        || !(1..=MAX_ARRAY_LAYERS).contains(&req.array_layers)
        || !(1..=4096).contains(&req.width)
        || !(1..=4096).contains(&req.height)
    {
        return Err("invalid native image dimensions or mip/layer count".into());
    }
    let is_3d = req.is_3d();
    if is_3d && (req.array_layers != 1 || req.mip_levels != 1) {
        return Err("3D native images require array_layers == 1 and mip_levels == 1".into());
    }
    let samples = match req.samples {
        0 | 1 => 1u8,
        4 => 4u8,
        other => {
            return Err(format!(
                "unsupported native image sample count {other} (expected 1 or 4)"
            ))
        }
    };
    if samples == 4 && (req.mip_levels != 1 || req.array_layers != 1) {
        return Err("4x MSAA images require mip_levels == 1 and array_layers == 1".into());
    }
    let kind = vk_format_to_image_kind(req.format)?;
    if is_3d && (kind.is_bc() || kind.depth_format().is_some() || samples != 1) {
        return Err("3D native images only support single-sampled non-BC color/storage formats".into());
    }
    if kind.is_bc() && (req.usage & (0x08 | 0x10 | 0x20) != 0) {
        return Err(
            "block-compressed BCn images cannot use STORAGE, COLOR_ATTACHMENT, or DEPTH_STENCIL_ATTACHMENT"
                .into(),
        );
    }
    let (blk_w, blk_h) = kind.block_extent();
    let blk_bytes = kind.block_bytes();
    if samples == 4 {
        let total_bytes = match kind {
            DirectImageKind::Color { cb_format, .. } => cb_format
                .sw_64kb_2d_msaa_bytes(req.width, req.height, 4)
                .ok_or("4x MSAA color SW_64KB_2D byte footprint overflow")?,
            DirectImageKind::DepthStencil { db_format, .. } => db_format
                .sw_64kb_2d_msaa_z_bytes(req.width, req.height, 4)
                .ok_or("4x MSAA depth/stencil SW_64KB_2D byte footprint overflow")?,
            DirectImageKind::StorageOnly { .. } => {
                return Err("4x MSAA unsupported for storage-only image format".into());
            }
            DirectImageKind::BlockCompressed { .. } => {
                return Err("4x MSAA unsupported for block-compressed BCn image format".into());
            }
        };
        if total_bytes > MAX_IMAGE_BYTES {
            return Err(format!(
                "image footprint {total_bytes} exceeds max {MAX_IMAGE_BYTES}"
            ));
        }
        let layout = ImageLayoutInfo {
            one_layer_bytes: total_bytes,
            total_bytes,
            mip_offsets: vec![0],
            mip_pitches: vec![0],
            mip_extents: vec![(req.width, req.height)],
        };
        let alloc_bytes = total_bytes
            .max(IMAGE_PAGE_SIZE)
            .checked_next_multiple_of(IMAGE_PAGE_SIZE)
            .ok_or("image alloc overflow")?;
        return Ok(ComputedImageFootprint {
            kind,
            pitch_bytes: 0,
            layout,
            alloc_bytes,
            samples: 4,
            tiled_64kb: true,
            sw_mode: SW_MODE_64KB_2D,
        });
    }

    // GFX12 tiles these colour images SW_MODE_64KB_2D. gfx1036 tiles them
    // SW_64KB_R_X (the same 64 KiB block footprint) only when the client
    // marks the image device-private (never presented or shared), and only
    // for the usages checked tiled; the rest stay linear.
    let colour_sw_mode = if !gfx10 {
        Some(SW_MODE_64KB_2D)
    } else {
        let private = req.usage & ImageCreatePayload::USAGE_DEVICE_PRIVATE_BIT != 0;
        let vk_usage = req.usage & !(ImageCreatePayload::USAGE_DEVICE_PRIVATE_BIT | ImageCreatePayload::USAGE_TYPE_3D_BIT);
        (gfx10_tiled_colour && private && vk_usage & !GFX10_TILED_COLOUR_USAGE == 0).then_some(SW_MODE_GFX10_64KB_R_X)
    };
    if let (DirectImageKind::Color { cb_format, bpp, .. }, Some(colour_sw_mode)) = (kind, colour_sw_mode) {
        // gfx1036 tiles mips and layers too (bloom chains, mipped render
        // targets, texture arrays, cubes), laid out as addrlib does: every
        // layer a whole chain, one after another (addrlib's slice is the
        // one-layer chain on 1900 sizes with 2 to 2048 layers). GFX12 tiles
        // one mip and one layer only.
        let chain_ok = |bpp: u32| aqueduct_gpu::tiling::gfx10_colour_mip_chain(bpp, req.width, req.height, req.mip_levels).is_some();
        let (mips, layers) = match kind {
            DirectImageKind::Color { bpp, .. }
                if gfx10 && chain_ok(bpp) =>
            {
                (1, 1)
            }
            _ => (req.mip_levels, req.array_layers),
        };
        if !is_3d
            && is_tiled_64kb_1x_color(
                req.width,
                req.height,
                mips,
                layers,
                1,
                bpp == 4 || bpp == 8,
            )
        {
            let mut layout = if req.mip_levels > 1 {
                let chain = aqueduct_gpu::tiling::gfx10_colour_mip_chain(bpp, req.width, req.height, req.mip_levels)
                    .ok_or("tiled colour mip chain overflow")?;
                let level = |d: u32, m: u32| ((d - 1) >> m) + 1;
                ImageLayoutInfo {
                    one_layer_bytes: chain.bytes,
                    total_bytes: chain.bytes,
                    mip_offsets: chain.offsets,
                    mip_pitches: vec![0; req.mip_levels as usize],
                    mip_extents: (0..req.mip_levels).map(|m| (level(req.width, m), level(req.height, m))).collect(),
                }
            } else {
                let total_bytes = cb_format
                    .sw_64kb_2d_msaa_bytes(req.width, req.height, 1)
                    .ok_or("1x color SW_64KB_2D byte footprint overflow")?;
                ImageLayoutInfo {
                    one_layer_bytes: total_bytes,
                    total_bytes,
                    mip_offsets: vec![0],
                    mip_pitches: vec![0],
                    mip_extents: vec![(req.width, req.height)],
                }
            };
            layout.total_bytes = layout
                .one_layer_bytes
                .checked_mul(u64::from(req.array_layers.max(1)))
                .ok_or("tiled colour layers byte footprint overflow")?;
            let total_bytes = layout.total_bytes;
            if total_bytes > MAX_IMAGE_BYTES {
                return Err(format!(
                    "image footprint {total_bytes} exceeds max {MAX_IMAGE_BYTES}"
                ));
            }
            let alloc_bytes = total_bytes
                .max(IMAGE_PAGE_SIZE)
                .checked_next_multiple_of(IMAGE_PAGE_SIZE)
                .ok_or("image alloc overflow")?;
            return Ok(ComputedImageFootprint {
                kind,
                pitch_bytes: 0,
                layout,
                alloc_bytes,
                samples: 1,
                tiled_64kb: true,
                sw_mode: colour_sw_mode,
            });
        }
    }

    let row = req
        .width
        .div_ceil(blk_w)
        .checked_mul(blk_bytes)
        .ok_or("image stride overflow")?;
    let is_color_att = (req.usage & 0x10) != 0;
    let linear_row_align = if !gfx10 && (is_3d
        || kind.is_bc()
        || ((req.mip_levels > 1 || req.array_layers > 1) && !is_color_att))
    {
        GFX12_LINEAR_ROW_ALIGN_BYTES
    } else {
        IMAGE_ALIGN_BYTES as u32
    };
    let aligned = u64::from(row)
        .checked_next_multiple_of(u64::from(linear_row_align))
        .ok_or("image pitch align overflow")?;
    let pitch_bytes = u32::try_from(aligned).map_err(|_| "image pitch exceeds u32")?;
    let effective_slices = req.depth.max(req.array_layers);
    let is_depth_tiled_64kb = match kind {
        DirectImageKind::DepthStencil { has_stencil, .. } => {
            has_stencil || (req.usage & 0x20) != 0 || req.mip_levels == 1
        }
        _ => false,
    };
    let layout = if let DirectImageKind::DepthStencil { db_format, .. } = kind {
        if is_depth_tiled_64kb {
            if req.mip_levels != 1 {
                return Err(
                    "depth/stencil images with stencil or depth-attachment usage only support single-mip (mip_levels == 1)"
                        .into(),
                );
            }
            let one_layer_bytes = db_format
                .sw_64kb_2d_z_bytes(req.width, req.height)
                .ok_or("depth/stencil SW_64KB_2D byte footprint overflow")?;
            let total_bytes = one_layer_bytes
                .checked_mul(u64::from(req.array_layers))
                .ok_or("depth/stencil total byte footprint overflow")?;
            if total_bytes > MAX_IMAGE_BYTES {
                return Err(format!(
                    "image footprint {total_bytes} exceeds max {MAX_IMAGE_BYTES}"
                ));
            }
            ImageLayoutInfo {
                one_layer_bytes,
                total_bytes,
                mip_offsets: vec![0],
                mip_pitches: vec![pitch_bytes],
                mip_extents: vec![(req.width, req.height)],
            }
        } else {
            compute_image_layout_blocks_with_row_align(
                req.width,
                req.height,
                blk_w,
                blk_h,
                blk_bytes,
                req.mip_levels,
                effective_slices,
                pitch_bytes,
                linear_row_align,
            )?
        }
    } else {
        compute_image_layout_blocks_with_row_align(
            req.width,
            req.height,
            blk_w,
            blk_h,
            blk_bytes,
            req.mip_levels,
            effective_slices,
            pitch_bytes,
            linear_row_align,
        )?
    };
    let logical_bytes = layout.total_bytes;
    let min_alloc = if !is_3d
        && req.width <= 64
        && req.height <= 64
        && req.mip_levels == 1
        && req.array_layers == 1
        && blk_bytes == 4
        && kind.color_format().is_some()
    {
        (u64::from(COLOR_PITCH) * 64).max(logical_bytes)
    } else {
        logical_bytes
    };
    let alloc_bytes = min_alloc
        .max(IMAGE_PAGE_SIZE)
        .checked_next_multiple_of(IMAGE_PAGE_SIZE)
        .ok_or("image alloc overflow")?;
    Ok(ComputedImageFootprint {
        kind,
        pitch_bytes,
        layout,
        alloc_bytes,
        samples: 1,
        tiled_64kb: is_depth_tiled_64kb,
        sw_mode: if is_depth_tiled_64kb { SW_MODE_64KB_2D } else { SW_MODE_LINEAR },
    })
}

/// Rebase a view's backing VA to `base_array_layer` and clamp `array_layers` to `layer_count`
/// so shaders cannot access layers outside the view's declared subresource range.
pub(crate) fn resolve_view_array_slice(
    base_va: u64,
    one_layer_bytes: u64,
    view_type: WireImageViewType,
    base_array_layer: u32,
    layer_count: u32,
    depth: u32,
) -> Result<(u64, ImageViewType, u32, u32, u64), String> {
    let layer_off = u64::from(base_array_layer)
        .checked_mul(one_layer_bytes)
        .ok_or("image view layer byte offset overflow")?;
    let va = base_va
        .checked_add(layer_off)
        .ok_or("image view layer VA overflow")?;
    match view_type {
        WireImageViewType::Tex1D => Ok((va, ImageViewType::Tex1D, 1, 0, one_layer_bytes)),
        WireImageViewType::Tex1DArray => {
            let slice_bytes = u64::from(layer_count)
                .checked_mul(one_layer_bytes)
                .ok_or("image view slice byte size overflow")?;
            Ok((va, ImageViewType::Tex1DArray, layer_count, 0, slice_bytes))
        }
        WireImageViewType::Tex2D => Ok((va, ImageViewType::Tex2D, 1, 0, one_layer_bytes)),
        WireImageViewType::Tex2DArray => {
            let slice_bytes = u64::from(layer_count)
                .checked_mul(one_layer_bytes)
                .ok_or("image view slice byte size overflow")?;
            Ok((va, ImageViewType::Tex2DArray, layer_count, 0, slice_bytes))
        }
        WireImageViewType::Cube => {
            let slice_bytes = u64::from(layer_count)
                .checked_mul(one_layer_bytes)
                .ok_or("image view slice byte size overflow")?;
            Ok((va, ImageViewType::Cube, layer_count, 0, slice_bytes))
        }
        WireImageViewType::Tex3D => {
            let depth_slices = depth.max(1);
            let slice_bytes = u64::from(depth_slices)
                .checked_mul(one_layer_bytes)
                .ok_or("3D image view slice byte size overflow")?;
            Ok((va, ImageViewType::Tex3D, depth_slices, 0, slice_bytes))
        }
    }
}

/// Pre-validate every `CopyImage` region before mutating destination image memory.
#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_copy_image_regions(
    cmd: &CopyImageCmd,
    src_bpp: u32,
    src_blk: (u32, u32),
    src_mips: u32,
    src_layers: u32,
    src_depth: u32,
    src_layout: &ImageLayoutInfo,
    dst_bpp: u32,
    dst_blk: (u32, u32),
    dst_mips: u32,
    dst_layers: u32,
    dst_depth: u32,
    dst_layout: &ImageLayoutInfo,
) -> Result<(), String> {
    if src_bpp != dst_bpp {
        return Err("CopyImage incompatible image bpp".into());
    }
    let src_effective = src_depth.max(src_layers);
    let dst_effective = dst_depth.max(dst_layers);
    for r in &cmd.regions {
        if r.src_offset[0] < 0
            || r.src_offset[1] < 0
            || r.src_offset[2] < 0
            || r.dst_offset[0] < 0
            || r.dst_offset[1] < 0
            || r.dst_offset[2] < 0
        {
            return Err("CopyImage negative offset".into());
        }
        if r.src_subresource.mip_level >= src_mips || r.dst_subresource.mip_level >= dst_mips {
            return Err("CopyImage mip_level out of bounds".into());
        }
        if src_depth > 1 {
            if r.src_subresource.base_array_layer != 0
                || r.src_subresource.layer_count != 1
                || (r.src_offset[2] as u32)
                    .checked_add(r.extent[2])
                    .is_none_or(|e| e > src_depth)
            {
                return Err("CopyImage 3D src slice out of bounds".into());
            }
        } else if r
            .src_subresource
            .base_array_layer
            .checked_add(r.src_subresource.layer_count)
            .is_none_or(|e| e > src_layers)
            || r.src_offset[2] != 0
            || (dst_depth == 1 && r.extent[2] > 1)
        {
            return Err("CopyImage src array layer out of bounds".into());
        }
        if dst_depth > 1 {
            if r.dst_subresource.base_array_layer != 0
                || r.dst_subresource.layer_count != 1
                || (r.dst_offset[2] as u32)
                    .checked_add(r.extent[2])
                    .is_none_or(|e| e > dst_depth)
            {
                return Err("CopyImage 3D dst slice out of bounds".into());
            }
        } else if r
            .dst_subresource
            .base_array_layer
            .checked_add(r.dst_subresource.layer_count)
            .is_none_or(|e| e > dst_layers)
            || r.dst_offset[2] != 0
            || (src_depth == 1 && r.extent[2] > 1)
        {
            return Err("CopyImage dst array layer out of bounds".into());
        }
        let src_slices = if src_depth > 1 {
            r.extent[2]
        } else {
            r.src_subresource.layer_count
        };
        let dst_slices = if dst_depth > 1 {
            r.extent[2]
        } else {
            r.dst_subresource.layer_count
        };
        if src_slices == 0 || src_slices != dst_slices {
            return Err("CopyImage src/dst layer_count mismatch or zero".into());
        }
        let src_base_slice = if src_depth > 1 {
            r.src_offset[2] as u32
        } else {
            r.src_subresource.base_array_layer
        };
        let dst_base_slice = if dst_depth > 1 {
            r.dst_offset[2] as u32
        } else {
            r.dst_subresource.base_array_layer
        };
        let (_, _, src_w, src_h) = image_subresource_offset(
            src_layout,
            r.src_subresource.mip_level,
            src_base_slice,
            src_effective,
        )?;
        let (_, _, dst_w, dst_h) = image_subresource_offset(
            dst_layout,
            r.dst_subresource.mip_level,
            dst_base_slice,
            dst_effective,
        )?;
        let sx = r.src_offset[0] as u32;
        let sy = r.src_offset[1] as u32;
        let dx = r.dst_offset[0] as u32;
        let dy = r.dst_offset[1] as u32;
        let w = r.extent[0];
        let h = r.extent[1];
        copy_image_dst_extent(
            src_blk, dst_blk, src_w, src_h, dst_w, dst_h, sx, sy, dx, dy, w, h,
        )?;
        (w.div_ceil(src_blk.0) as usize)
            .checked_mul(src_bpp as usize)
            .and_then(|row| row.checked_mul(h.div_ceil(src_blk.1) as usize))
            .ok_or("CopyImage byte size overflow")?;
    }
    Ok(())
}

pub(crate) fn wire_view_type_to_cmd(vt: WireImageViewType) -> ImageViewType {
    match vt {
        WireImageViewType::Tex1D => ImageViewType::Tex1D,
        WireImageViewType::Tex1DArray => ImageViewType::Tex1DArray,
        WireImageViewType::Tex2D => ImageViewType::Tex2D,
        WireImageViewType::Tex2DArray => ImageViewType::Tex2DArray,
        WireImageViewType::Cube => ImageViewType::Cube,
        WireImageViewType::Tex3D => ImageViewType::Tex3D,
    }
}

/// Convert [`SamplerCreatePayload`] into a 4-dword GFX12 `SQ_IMG_SAMP` descriptor.
pub(crate) fn build_sampler_desc_from_payload(
    req: &SamplerCreatePayload,
) -> Result<[u32; 4], String> {
    let to_filter = |f: u8| -> Result<SamplerFilter, String> {
        match f {
            0 => Ok(SamplerFilter::Nearest),
            1 => Ok(SamplerFilter::Linear),
            other => Err(format!("unsupported sampler filter {other}")),
        }
    };
    let to_addr = |a: u8| -> Result<SamplerAddressMode, String> {
        match a {
            0 => Ok(SamplerAddressMode::Repeat),
            1 => Ok(SamplerAddressMode::MirroredRepeat),
            2 => Ok(SamplerAddressMode::ClampToEdge),
            3 => Ok(SamplerAddressMode::ClampToBorder),
            4 => Ok(SamplerAddressMode::MirrorClampToEdge),
            other => Err(format!("unsupported sampler address mode {other}")),
        }
    };
    // Infinite bounds are legal (they clamp below); NaN is not.
    if req.min_lod.is_nan() || req.max_lod.is_nan() {
        return Err("NaN sampler LOD bounds".into());
    }
    if req.min_lod.max(0.0).min(17.0) > req.max_lod.max(0.0).min(17.0) {
        return Err(format!(
            "sampler min_lod ({}) > max_lod ({})",
            req.min_lod, req.max_lod
        ));
    }
    let max_anisotropy = if !req.max_anisotropy.is_finite() {
        return Err("non-finite sampler max_anisotropy".into());
    } else if req.max_anisotropy == 0.0 {
        1u8
    } else if (1.0..=16.0).contains(&req.max_anisotropy) {
        req.max_anisotropy.round() as u8
    } else {
        return Err(format!(
            "unsupported sampler max_anisotropy {} (expected 0.0 or 1.0..=16.0)",
            req.max_anisotropy
        ));
    };
    let compare_func = if req.compare_enable != 0 {
        Some(match req.compare_op {
            0 => CompareOp::Never,
            1 => CompareOp::Less,
            2 => CompareOp::Equal,
            3 => CompareOp::LessOrEqual,
            4 => CompareOp::Greater,
            5 => CompareOp::NotEqual,
            6 => CompareOp::GreaterOrEqual,
            7 => CompareOp::Always,
            other => {
                return Err(format!("unsupported sampler compare_op {other}"));
            }
        })
    } else {
        None
    };
    let min_lod = req.min_lod.max(0.0).min(17.0);
    let max_lod = req.max_lod.clamp(min_lod, 17.0);
    let parsed_mip = match req.mip_filter {
        0 => SamplerMipmapMode::Nearest,
        1 => SamplerMipmapMode::Linear,
        other => return Err(format!("unsupported sampler mip filter {other}")),
    };
    let mipmap_mode = if max_lod <= 0.0 {
        SamplerMipmapMode::None
    } else {
        parsed_mip
    };
    build_sampler_descriptor(&SamplerDescParams {
        mag_filter: to_filter(req.mag_filter)?,
        min_filter: to_filter(req.min_filter)?,
        mipmap_mode,
        address_mode_u: to_addr(req.address_modes[0])?,
        address_mode_v: to_addr(req.address_modes[1])?,
        address_mode_w: to_addr(req.address_modes[2])?,
        min_lod,
        max_lod,
        lod_bias: if req.lod_bias.is_finite() { req.lod_bias } else { 0.0 },
        unnormalized_coords: req.unnormalized_coords != 0,
        compare_func,
        max_anisotropy,
        border_color_type: match req.border_color {
            0 | 1 => 0, // VK_BORDER_COLOR_FLOAT_TRANSPARENT_BLACK / INT_TRANSPARENT_BLACK
            2 | 3 => 1, // VK_BORDER_COLOR_FLOAT_OPAQUE_BLACK / INT_OPAQUE_BLACK
            4 | 5 => 2, // VK_BORDER_COLOR_FLOAT_OPAQUE_WHITE / INT_OPAQUE_WHITE
            _ => 0,
        },
        disable_cube_wrap: req.non_seamless_cube_map,
    })
    .map_err(|e| e.to_string())
}

/// Compose a `VkComponentMapping` `[r, g, b, a]` onto `format.swizzle()`.
///
/// Returns `None` when every channel is `VK_COMPONENT_SWIZZLE_IDENTITY` (`0`).
pub(crate) fn compose_view_swizzle(
    format: CmdImageFormat,
    components: [u8; 4],
) -> Option<[atrium_rdna4_cmd::descriptors::ChannelSwizzle; 4]> {
    if components == [0; 4] {
        return None;
    }
    use atrium_rdna4_cmd::descriptors::ChannelSwizzle;
    let base = format.swizzle();
    let map_slot = |slot: usize, code: u8| -> ChannelSwizzle {
        match code {
            0 => base[slot],
            1 => ChannelSwizzle::Zero,
            2 => ChannelSwizzle::One,
            3 => base[0],
            4 => base[1],
            5 => base[2],
            6 => base[3],
            _ => base[slot],
        }
    };
    Some([
        map_slot(0, components[0]),
        map_slot(1, components[1]),
        map_slot(2, components[2]),
        map_slot(3, components[3]),
    ])
}

/// Metadata required to build an 8-dword `SQ_IMG_RSRC` for a resident image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageDescSource {
    pub va: u64,
    pub width: u32,
    pub height: u32,
    pub pitch_bytes: u32,
    pub format: CmdImageFormat,
    pub view_type: ImageViewType,
    pub base_level: u32,
    pub last_level: u32,
    pub mip_levels: u32,
    pub array_layers: u32,
    pub base_array_layer: u32,
    pub byte_size: Option<u64>,
    pub allow_storage: bool,
    pub sw_mode: u32,
    pub samples: u8,
    pub dcc: bool,
    pub swizzle_override: Option<[atrium_rdna4_cmd::descriptors::ChannelSwizzle; 4]>,
    /// The depth image's HTILE (gfx1036), for its sampled descriptors.
    pub htile_va: Option<u64>,
}

/// Metadata required to build a 4-dword BVH8 `SQ_IMG_RSRC`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AccelDescSource {
    pub va: u64,
    pub size_bytes: u64,
}

/// One element stored in a bound descriptor array slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundDescEntry {
    Buffer(u64),
    Image(u32, ImageUsage),
    TexelBuffer(ImageDescSource),
    Sampler(u32),
    Combined {
        image_id: u32,
        usage: ImageUsage,
        sampler_id: u32,
    },
    AccelStruct(u32),
}

/// Element stride in bytes of a GPU descriptor array slab matching `isel.rs`.
pub(crate) fn descriptor_array_stride(kind: DescriptorArrayKind) -> usize {
    match kind {
        DescriptorArrayKind::Buffer => 8,
        DescriptorArrayKind::StorageImage | DescriptorArrayKind::SampledImage => 32,
        DescriptorArrayKind::Sampler => 16,
        DescriptorArrayKind::CombinedImageSampler => 48,
        DescriptorArrayKind::AccelerationStructure => 8,
    }
}

fn resolve_texel_buffer_desc_source(
    w: &DescriptorWrite,
    resolve_buf_va: &impl Fn(u32, u64) -> Result<(u64, u64), String>,
) -> Result<ImageDescSource, String> {
    if w.buffer_id == 0 {
        return Err("texel buffer descriptor write missing buffer_id".into());
    }
    let (va, avail) = resolve_buf_va(w.buffer_id, w.offset)?;
    if va == 0 || (va & (IMAGE_ALIGN_BYTES - 1)) != 0 {
        return Err(format!("texel buffer VA 0x{va:x} is not 256-byte aligned"));
    }
    let kind = vk_format_to_image_kind(w.image_id)?;
    if matches!(
        kind,
        DirectImageKind::BlockCompressed { .. } | DirectImageKind::DepthStencil { .. }
    ) {
        return Err(format!(
            "texel buffer format {} cannot be compressed or depth/stencil",
            w.image_id
        ));
    }
    let format = kind
        .desc_format()
        .ok_or_else(|| format!("texel buffer format {} unsupported", w.image_id))?;
    let bpp = u64::from(format.bytes_per_pixel());
    let eff_range = if w.range == u64::MAX || w.range == 0 {
        avail
    } else {
        w.range.min(avail)
    };
    let elements = u32::try_from(eff_range / bpp)
        .unwrap_or(u32::MAX)
        .min(MAX_TEXEL_BUFFER_ELEMENTS);
    if elements == 0 {
        return Err("texel buffer view has zero elements".into());
    }
    Ok(ImageDescSource {
        va,
        width: elements,
        height: 1,
        pitch_bytes: 0,
        format,
        view_type: ImageViewType::Tex1D,
        base_level: 0,
        last_level: 0,
        mip_levels: 1,
        array_layers: 1,
        base_array_layer: 0,
        byte_size: Some(u64::from(elements) * bpp),
        allow_storage: w.descriptor_type
            == aqueduct_gpu::frame::DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER,
        sw_mode: SW_MODE_LINEAR,
        samples: 1,
        dcc: false,
        swizzle_override: None,
        htile_va: None,
    })
}

/// Bound descriptors per `(set, binding)` inside a frame stream.
#[derive(Debug, Default, Clone)]
pub(crate) struct BoundDescriptors {
    pub buffers: HashMap<(u32, u32), u64>,
    pub buffer_sizes: HashMap<(u32, u32), u32>,
    pub images: HashMap<(u32, u32), (u32, ImageUsage)>,
    pub texel_buffers: HashMap<(u32, u32), ImageDescSource>,
    pub samplers: HashMap<(u32, u32), u32>,
    pub accels: HashMap<(u32, u32), u32>,
    pub descriptor_arrays: BTreeMap<(u32, u32), Vec<Option<BoundDescEntry>>>,
    pub total_array_entries: usize,
}

impl BoundDescriptors {
    /// Apply one decoded [`DescriptorWrite`] in descriptor `set`.
    pub fn apply_write(
        &mut self,
        set: u32,
        w: &DescriptorWrite,
        resolve_buf_va: impl Fn(u32, u64) -> Result<(u64, u64), String>,
    ) -> Result<(), String> {
        use aqueduct_gpu::frame::{
            DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR, DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            DESCRIPTOR_TYPE_SAMPLED_IMAGE, DESCRIPTOR_TYPE_SAMPLER, DESCRIPTOR_TYPE_STORAGE_BUFFER,
            DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC, DESCRIPTOR_TYPE_STORAGE_IMAGE,
            DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER, DESCRIPTOR_TYPE_UNIFORM_BUFFER,
            DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC, DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER,
        };
        let key = (set, w.binding);
        match w.descriptor_type {
            DESCRIPTOR_TYPE_SAMPLER => {
                if w.sampler_id == 0 {
                    return Err("SAMPLER descriptor write missing sampler_id".into());
                }
                self.samplers.insert(key, w.sampler_id);
            }
            DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER => {
                if w.image_id == 0 || w.sampler_id == 0 {
                    return Err(
                        "COMBINED_IMAGE_SAMPLER descriptor write missing image_id or sampler_id"
                            .into(),
                    );
                }
                self.images.insert(key, (w.image_id, ImageUsage::Sampled));
                self.texel_buffers.remove(&key);
                self.samplers.insert(key, w.sampler_id);
            }
            DESCRIPTOR_TYPE_SAMPLED_IMAGE | 10 => {
                if w.image_id == 0 {
                    return Err("SAMPLED_IMAGE / INPUT_ATTACHMENT descriptor write missing image_id".into());
                }
                self.images.insert(key, (w.image_id, ImageUsage::Sampled));
                self.texel_buffers.remove(&key);
            }
            DESCRIPTOR_TYPE_STORAGE_IMAGE => {
                if w.image_id == 0 {
                    return Err("STORAGE_IMAGE descriptor write missing image_id".into());
                }
                self.images.insert(key, (w.image_id, ImageUsage::Storage));
                self.texel_buffers.remove(&key);
            }
            DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER | DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER => {
                let desc_src = resolve_texel_buffer_desc_source(w, &resolve_buf_va)?;
                self.texel_buffers.insert(key, desc_src);
                self.images.remove(&key);
            }
            DESCRIPTOR_TYPE_UNIFORM_BUFFER
            | DESCRIPTOR_TYPE_STORAGE_BUFFER
            | DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC
            | DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC => {
                if w.buffer_id == 0 {
                    return Err("buffer descriptor write missing buffer_id".into());
                }
                let (va, avail) = resolve_buf_va(w.buffer_id, w.offset)?;
                let bound_bytes = if w.range == u64::MAX || w.range == 0 {
                    avail
                } else {
                    w.range.min(avail)
                };
                self.buffers.insert(key, va);
                self.buffer_sizes
                    .insert(key, u32::try_from(bound_bytes).unwrap_or(u32::MAX));
            }
            DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR => {
                if w.buffer_id == 0 {
                    return Err("ACCELERATION_STRUCTURE_KHR write missing as_id".into());
                }
                self.accels.insert(key, w.buffer_id);
            }
            other => {
                return Err(format!("unsupported descriptor type {other}"));
            }
        }
        if let Some(removed) = self.descriptor_arrays.remove(&key) {
            self.total_array_entries = self.total_array_entries.saturating_sub(removed.len());
        }
        Ok(())
    }

    /// Apply one decoded `BindDescriptorArray` range update.
    pub fn apply_array_write(
        &mut self,
        set: u32,
        binding: u32,
        first_array_element: u32,
        entries: &[DescriptorWrite],
        resolve_buf_va: impl Fn(u32, u64) -> Result<(u64, u64), String>,
    ) -> Result<(), String> {
        use aqueduct_gpu::frame::{
            DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR, DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            DESCRIPTOR_TYPE_SAMPLED_IMAGE, DESCRIPTOR_TYPE_SAMPLER, DESCRIPTOR_TYPE_STORAGE_BUFFER,
            DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC, DESCRIPTOR_TYPE_STORAGE_IMAGE,
            DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER, DESCRIPTOR_TYPE_UNIFORM_BUFFER,
            DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC, DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER,
        };
        if entries.len() > MAX_DESCRIPTOR_ARRAY_SLOTS {
            return Err(format!(
                "descriptor array write count {} exceeds max {}",
                entries.len(),
                MAX_DESCRIPTOR_ARRAY_SLOTS
            ));
        }
        let end = (first_array_element as usize)
            .checked_add(entries.len())
            .ok_or("descriptor array index overflow")?;
        if end > MAX_DESCRIPTOR_ARRAY_SLOTS {
            return Err(format!(
                "descriptor array end {} exceeds max {}",
                end, MAX_DESCRIPTOR_ARRAY_SLOTS
            ));
        }
        let mut parsed: Vec<Option<BoundDescEntry>> = Vec::with_capacity(entries.len());
        for w in entries {
            let entry = match w.descriptor_type {
                DESCRIPTOR_TYPE_SAMPLER => {
                    if w.sampler_id == 0 {
                        return Err("descriptor array SAMPLER missing sampler_id".into());
                    }
                    Some(BoundDescEntry::Sampler(w.sampler_id))
                }
                DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER => {
                    if w.image_id == 0 || w.sampler_id == 0 {
                        return Err(
                            "descriptor array COMBINED_IMAGE_SAMPLER missing image_id or sampler_id"
                                .into(),
                        );
                    }
                    Some(BoundDescEntry::Combined {
                        image_id: w.image_id,
                        usage: ImageUsage::Sampled,
                        sampler_id: w.sampler_id,
                    })
                }
                DESCRIPTOR_TYPE_SAMPLED_IMAGE => {
                    if w.image_id == 0 {
                        return Err("descriptor array SAMPLED_IMAGE missing image_id".into());
                    }
                    Some(BoundDescEntry::Image(w.image_id, ImageUsage::Sampled))
                }
                DESCRIPTOR_TYPE_STORAGE_IMAGE => {
                    if w.image_id == 0 {
                        return Err("descriptor array STORAGE_IMAGE missing image_id".into());
                    }
                    Some(BoundDescEntry::Image(w.image_id, ImageUsage::Storage))
                }
                DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER | DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER => {
                    if w.buffer_id == 0 {
                        return Err("descriptor array texel buffer missing buffer_id".into());
                    }
                    if resolve_buf_va(w.buffer_id, w.offset).is_err() {
                        // Unused array element whose backing buffer was already destroyed.
                        None
                    } else {
                        Some(BoundDescEntry::TexelBuffer(resolve_texel_buffer_desc_source(
                            w,
                            &resolve_buf_va,
                        )?))
                    }
                }
                DESCRIPTOR_TYPE_UNIFORM_BUFFER
                | DESCRIPTOR_TYPE_STORAGE_BUFFER
                | DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC
                | DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC => {
                    if w.buffer_id == 0 {
                        return Err("descriptor array buffer missing buffer_id".into());
                    }
                    match resolve_buf_va(w.buffer_id, w.offset) {
                        Ok((va, _)) => Some(BoundDescEntry::Buffer(va)),
                        // Unused array element whose backing buffer was already destroyed.
                        Err(_) => None,
                    }
                }
                DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR => {
                    if w.buffer_id == 0 {
                        None
                    } else {
                        Some(BoundDescEntry::AccelStruct(w.buffer_id))
                    }
                }
                other => {
                    return Err(format!("unsupported descriptor array element type {other}"));
                }
            };
            parsed.push(entry);
        }

        let key = (set, binding);
        let cur_len = self.descriptor_arrays.get(&key).map_or(0, Vec::len);
        let new_len = cur_len.max(end);
        let new_total = self
            .total_array_entries
            .saturating_sub(cur_len)
            .checked_add(new_len)
            .ok_or("descriptor array total count overflow")?;
        if new_total > MAX_DESCRIPTOR_ARRAY_TOTAL_ENTRIES {
            return Err(format!(
                "total bound descriptor array entries {} exceeds max {}",
                new_total, MAX_DESCRIPTOR_ARRAY_TOTAL_ENTRIES
            ));
        }

        let slots = self.descriptor_arrays.entry(key).or_default();
        if slots.len() < new_len {
            slots.resize(new_len, None);
        }
        self.total_array_entries = new_total;
        for (i, entry) in parsed.into_iter().enumerate() {
            slots[first_array_element as usize + i] = entry;
        }
        Ok(())
    }
}

/// Pack a complete GFX12 descriptor table matching `atrium_rdna4_compiler::Abi`.
pub(crate) fn pack_full_descriptor_table(
    abi: &Abi,
    bound: &BoundDescriptors,
    lookup_image: impl Fn(u32) -> Result<ImageDescSource, String>,
    lookup_sampler: impl Fn(u32) -> Result<[u32; 4], String>,
    lookup_accel: impl Fn(u32) -> Result<AccelDescSource, String>,
) -> Result<Vec<u8>, String> {
    pack_full_descriptor_table_with_arrays(
        abi,
        bound,
        lookup_image,
        lookup_sampler,
        lookup_accel,
        |_| Err("descriptor array requires GPU slab allocator".into()),
    )
}

/// Pack a complete GFX12 descriptor table including descriptor array headers and slabs.
pub(crate) fn pack_full_descriptor_table_with_arrays(
    abi: &Abi,
    bound: &BoundDescriptors,
    lookup_image: impl Fn(u32) -> Result<ImageDescSource, String>,
    lookup_sampler: impl Fn(u32) -> Result<[u32; 4], String>,
    lookup_accel: impl Fn(u32) -> Result<AccelDescSource, String>,
    mut alloc_slab: impl FnMut(&[u8]) -> Result<u64, String>,
) -> Result<Vec<u8>, String> {
    let layout = DescriptorTableLayout::try_new(
        abi.buffers.len(),
        abi.images.len(),
        abi.samplers.len(),
        abi.accel_structs.len(),
    )
    .map_err(|e| e.to_string())?;
    if abi.descriptor_arrays.is_empty() && !abi.buffer_sizes {
        debug_assert_eq!(layout.try_total_bytes().ok(), Some(abi.desc_table_bytes() as usize));
    }
    let mut tb = DescriptorTableBuilder::try_new(layout).map_err(|e| e.to_string())?;

    for (idx, &(set, binding)) in abi.buffers.iter().enumerate() {
        let va = bound
            .buffers
            .get(&(set, binding))
            .copied()
            .ok_or_else(|| format!("missing buffer binding ({set}, {binding})"))?;
        tb.set_buffer(idx, va).map_err(|e| e.to_string())?;
    }

    for (idx, &(set, binding)) in abi.images.iter().enumerate() {
        let (info, usage) = if let Some(&tb_info) = bound.texel_buffers.get(&(set, binding)) {
            let usage = if tb_info.allow_storage {
                ImageUsage::Storage
            } else {
                ImageUsage::Sampled
            };
            (tb_info, usage)
        } else {
            let &(img_id, usage) = bound
                .images
                .get(&(set, binding))
                .ok_or_else(|| format!("missing image binding ({set}, {binding})"))?;
            let info = lookup_image(img_id)?;
            if matches!(usage, ImageUsage::Storage | ImageUsage::SampledAndStorage) && !info.allow_storage {
                return Err(format!(
                    "image {} cannot be bound as storage image",
                    img_id
                ));
            }
            (info, usage)
        };
        let desc = build_image_descriptor(&ImageDescParams {
            va: info.va,
            width: info.width,
            height: info.height,
            format: info.format,
            pitch_bytes: info.pitch_bytes,
            usage,
            view_type: info.view_type,
            base_level: info.base_level,
            last_level: info.last_level,
            mip_levels: info.mip_levels,
            array_layers: info.array_layers,
            base_array_layer: info.base_array_layer,
            byte_size: info.byte_size,
            sw_mode: info.sw_mode,
            samples: info.samples,
            dcc: info.dcc,
            swizzle_override: info.swizzle_override,
            htile_va: info.htile_va,
        })
        .map_err(|e| e.to_string())?;
        tb.set_image(idx, desc).map_err(|e| e.to_string())?;
    }

    for (idx, &(set, binding)) in abi.samplers.iter().enumerate() {
        let &samp_id = bound
            .samplers
            .get(&(set, binding))
            .ok_or_else(|| format!("missing sampler binding ({set}, {binding})"))?;
        let desc = lookup_sampler(samp_id)?;
        tb.set_sampler(idx, desc).map_err(|e| e.to_string())?;
    }

    for (idx, &(set, binding)) in abi.accel_structs.iter().enumerate() {
        let &as_id = bound
            .accels
            .get(&(set, binding))
            .ok_or_else(|| format!("missing acceleration structure binding ({set}, {binding})"))?;
        let src = lookup_accel(as_id)?;
        let desc = bvh_rsrc_descriptor(src.va, src.size_bytes.max(128))
            .map_err(|e| e.to_string())?;
        tb.set_accel(idx, desc).map_err(|e| e.to_string())?;
    }

    let mut table = tb.into_bytes();
    if !abi.descriptor_arrays.is_empty() || abi.buffer_sizes {
        let total_len = abi.desc_table_bytes() as usize;
        if table.len() < total_len {
            table.resize(total_len, 0);
        }
    }
    if !abi.descriptor_arrays.is_empty() {
        for (idx, decl) in abi.descriptor_arrays.iter().enumerate() {
            let stride = descriptor_array_stride(decl.kind);
            let scalar_fallback = |key: (u32, u32)| -> Option<BoundDescEntry> {
                match decl.kind {
                    DescriptorArrayKind::Buffer => bound.buffers.get(&key).map(|&va| BoundDescEntry::Buffer(va)),
                    DescriptorArrayKind::StorageImage => {
                        if let Some(&tb) = bound.texel_buffers.get(&key) {
                            Some(BoundDescEntry::TexelBuffer(tb))
                        } else {
                            bound
                                .images
                                .get(&key)
                                .map(|&(id, _)| BoundDescEntry::Image(id, ImageUsage::Storage))
                        }
                    }
                    DescriptorArrayKind::SampledImage => {
                        if let Some(&tb) = bound.texel_buffers.get(&key) {
                            Some(BoundDescEntry::TexelBuffer(tb))
                        } else {
                            bound
                                .images
                                .get(&key)
                                .map(|&(id, _)| BoundDescEntry::Image(id, ImageUsage::Sampled))
                        }
                    }
                    DescriptorArrayKind::Sampler => bound.samplers.get(&key).map(|&id| BoundDescEntry::Sampler(id)),
                    DescriptorArrayKind::CombinedImageSampler => {
                        match (bound.images.get(&key), bound.samplers.get(&key)) {
                            (Some(&(image_id, _)), Some(&sampler_id)) => Some(BoundDescEntry::Combined {
                                image_id,
                                usage: ImageUsage::Sampled,
                                sampler_id,
                            }),
                            _ => None,
                        }
                    }
                    DescriptorArrayKind::AccelerationStructure => {
                        bound.accels.get(&key).map(|&id| BoundDescEntry::AccelStruct(id))
                    }
                }
            };
            let key = (decl.set, decl.binding);
            let fallback_arr;
            let entries: &[Option<BoundDescEntry>] = match bound.descriptor_arrays.get(&key) {
                Some(v) => v.as_slice(),
                None => {
                    fallback_arr = scalar_fallback(key).map(|e| [Some(e)]);
                    fallback_arr.as_ref().map_or(&[], |a| a.as_slice())
                }
            };
            let capped_count = match decl.max_count {
                Some(mc) => entries.len().min(mc as usize),
                None => entries.len(),
            };
            let base_va = if capped_count > 0 {
                let slab_bytes_len = capped_count
                    .checked_mul(stride)
                    .ok_or("descriptor array slab size overflow")?;
                let mut slab = vec![0u8; slab_bytes_len];
                for (slot_i, opt_entry) in entries[..capped_count].iter().enumerate() {
                    let Some(entry) = opt_entry else {
                        continue;
                    };
                    let off = slot_i * stride;
                    match (decl.kind, *entry) {
                        (DescriptorArrayKind::Buffer, BoundDescEntry::Buffer(va)) => {
                            slab[off..off + 8].copy_from_slice(&va.to_le_bytes());
                        }
                        (DescriptorArrayKind::StorageImage, BoundDescEntry::Image(img_id, _)) => {
                            let Ok(info) = lookup_image(img_id) else {
                                // Destroyed unused array element stays zeroed in the slab.
                                continue;
                            };
                            if !info.allow_storage {
                                return Err(format!(
                                    "descriptor array storage image {img_id} cannot be bound as storage"
                                ));
                            }
                            let desc = build_image_descriptor(&ImageDescParams {
                                va: info.va,
                                width: info.width,
                                height: info.height,
                                format: info.format,
                                pitch_bytes: info.pitch_bytes,
                                usage: ImageUsage::Storage,
                                view_type: info.view_type,
                                base_level: info.base_level,
                                last_level: info.last_level,
                                mip_levels: info.mip_levels,
                                array_layers: info.array_layers,
                                base_array_layer: info.base_array_layer,
                                byte_size: info.byte_size,
                                sw_mode: info.sw_mode,
                                samples: info.samples,
                                dcc: info.dcc,
                                swizzle_override: info.swizzle_override,
                                htile_va: info.htile_va,
                            })
                            .map_err(|e| e.to_string())?;
                            for (dw_i, dw) in desc.iter().enumerate() {
                                slab[off + dw_i * 4..off + dw_i * 4 + 4]
                                    .copy_from_slice(&dw.to_le_bytes());
                            }
                        }
                        (DescriptorArrayKind::StorageImage, BoundDescEntry::TexelBuffer(info)) => {
                            if !info.allow_storage {
                                return Err(
                                    "descriptor array uniform texel buffer cannot be bound as storage texel buffer"
                                        .into(),
                                );
                            }
                            let desc = build_image_descriptor(&ImageDescParams {
                                va: info.va,
                                width: info.width,
                                height: info.height,
                                format: info.format,
                                pitch_bytes: info.pitch_bytes,
                                usage: ImageUsage::Storage,
                                view_type: info.view_type,
                                base_level: info.base_level,
                                last_level: info.last_level,
                                mip_levels: info.mip_levels,
                                array_layers: info.array_layers,
                                base_array_layer: info.base_array_layer,
                                byte_size: info.byte_size,
                                sw_mode: info.sw_mode,
                                samples: info.samples,
                                dcc: info.dcc,
                                swizzle_override: info.swizzle_override,
                                htile_va: info.htile_va,
                            })
                            .map_err(|e| e.to_string())?;
                            for (dw_i, dw) in desc.iter().enumerate() {
                                slab[off + dw_i * 4..off + dw_i * 4 + 4]
                                    .copy_from_slice(&dw.to_le_bytes());
                            }
                        }
                        (DescriptorArrayKind::SampledImage, BoundDescEntry::Image(img_id, _)) => {
                            let Ok(info) = lookup_image(img_id) else {
                                continue;
                            };
                            let desc = build_image_descriptor(&ImageDescParams {
                                va: info.va,
                                width: info.width,
                                height: info.height,
                                format: info.format,
                                pitch_bytes: info.pitch_bytes,
                                usage: ImageUsage::Sampled,
                                view_type: info.view_type,
                                base_level: info.base_level,
                                last_level: info.last_level,
                                mip_levels: info.mip_levels,
                                array_layers: info.array_layers,
                                base_array_layer: info.base_array_layer,
                                byte_size: info.byte_size,
                                sw_mode: info.sw_mode,
                                samples: info.samples,
                                dcc: info.dcc,
                                swizzle_override: info.swizzle_override,
                                htile_va: info.htile_va,
                            })
                            .map_err(|e| e.to_string())?;
                            for (dw_i, dw) in desc.iter().enumerate() {
                                slab[off + dw_i * 4..off + dw_i * 4 + 4]
                                    .copy_from_slice(&dw.to_le_bytes());
                            }
                        }
                        (DescriptorArrayKind::SampledImage, BoundDescEntry::TexelBuffer(info)) => {
                            let desc = build_image_descriptor(&ImageDescParams {
                                va: info.va,
                                width: info.width,
                                height: info.height,
                                format: info.format,
                                pitch_bytes: info.pitch_bytes,
                                usage: ImageUsage::Sampled,
                                view_type: info.view_type,
                                base_level: info.base_level,
                                last_level: info.last_level,
                                mip_levels: info.mip_levels,
                                array_layers: info.array_layers,
                                base_array_layer: info.base_array_layer,
                                byte_size: info.byte_size,
                                sw_mode: info.sw_mode,
                                samples: info.samples,
                                dcc: info.dcc,
                                swizzle_override: info.swizzle_override,
                                htile_va: info.htile_va,
                            })
                            .map_err(|e| e.to_string())?;
                            for (dw_i, dw) in desc.iter().enumerate() {
                                slab[off + dw_i * 4..off + dw_i * 4 + 4]
                                    .copy_from_slice(&dw.to_le_bytes());
                            }
                        }
                        (DescriptorArrayKind::Sampler, BoundDescEntry::Sampler(samp_id)) => {
                            let Ok(desc) = lookup_sampler(samp_id) else {
                                continue;
                            };
                            for (dw_i, dw) in desc.iter().enumerate() {
                                slab[off + dw_i * 4..off + dw_i * 4 + 4]
                                    .copy_from_slice(&dw.to_le_bytes());
                            }
                        }
                        (
                            DescriptorArrayKind::CombinedImageSampler,
                            BoundDescEntry::Combined {
                                image_id,
                                usage: _,
                                sampler_id,
                            },
                        ) => {
                            let Ok(info) = lookup_image(image_id) else {
                                continue;
                            };
                            let Ok(samp_desc) = lookup_sampler(sampler_id) else {
                                continue;
                            };
                            let img_desc = build_image_descriptor(&ImageDescParams {
                                va: info.va,
                                width: info.width,
                                height: info.height,
                                format: info.format,
                                pitch_bytes: info.pitch_bytes,
                                usage: ImageUsage::Sampled,
                                view_type: info.view_type,
                                base_level: info.base_level,
                                last_level: info.last_level,
                                mip_levels: info.mip_levels,
                                array_layers: info.array_layers,
                                base_array_layer: info.base_array_layer,
                                byte_size: info.byte_size,
                                sw_mode: info.sw_mode,
                                samples: info.samples,
                                dcc: info.dcc,
                                swizzle_override: info.swizzle_override,
                                htile_va: info.htile_va,
                            })
                            .map_err(|e| e.to_string())?;
                            for (dw_i, dw) in img_desc.iter().enumerate() {
                                slab[off + dw_i * 4..off + dw_i * 4 + 4]
                                    .copy_from_slice(&dw.to_le_bytes());
                            }
                            for (dw_i, dw) in samp_desc.iter().enumerate() {
                                slab[off + 32 + dw_i * 4..off + 32 + dw_i * 4 + 4]
                                    .copy_from_slice(&dw.to_le_bytes());
                            }
                        }
                        (
                            DescriptorArrayKind::AccelerationStructure,
                            BoundDescEntry::AccelStruct(as_id),
                        ) => {
                            let Ok(src) = lookup_accel(as_id) else {
                                // Destroyed or empty array slot stays zeroed (INVALID_NODE in shader).
                                continue;
                            };
                            slab[off..off + 8].copy_from_slice(&src.va.to_le_bytes());
                        }
                        _ => {
                            return Err(format!(
                                "descriptor array ({}, {}) kind {:?} mismatched entry at slot {}",
                                decl.set, decl.binding, decl.kind, slot_i
                            ));
                        }
                    }
                }
                alloc_slab(&slab)?
            } else {
                0u64
            };
            let hdr_off = abi.desc_array_offset(idx) as usize;
            table[hdr_off..hdr_off + 8].copy_from_slice(&base_va.to_le_bytes());
            table[hdr_off + 8..hdr_off + 12]
                .copy_from_slice(&(capped_count as u32).to_le_bytes());
            table[hdr_off + 12..hdr_off + 16].copy_from_slice(&(stride as u32).to_le_bytes());
        }
    }
    if abi.buffer_sizes {
        for (idx, &(set, binding)) in abi.buffers.iter().enumerate() {
            let sz = bound.buffer_sizes.get(&(set, binding)).copied().unwrap_or(0);
            let off = abi.desc_buffer_size_offset(idx) as usize;
            table[off..off + 4].copy_from_slice(&sz.to_le_bytes());
        }
    }

    Ok(table)
}

/// Build the 4-SGPR `SQ_BUF_RSRC` descriptor for the NGG attribute ring.
pub(crate) fn attr_ring_descriptor(rings_va: u64, vs_params: u8) -> [u32; 4] {
    let stride = 16u32 * u32::from(vs_params.max(1));
    [
        rings_va as u32,
        ((rings_va >> 32) as u32) | (stride << 16) | (3 << 30),
        u32::MAX,
        4 | (5 << 3) | (6 << 6) | (7 << 9) | (63 << 12) | (2 << 21) | (3 << 28),
    ]
}

/// Pack up to `dwords` (`1..=16`) little-endian `u32` words from raw push bytes (zero-padded).
pub(crate) fn pack_inline_push_words(push_bytes: &[u8], dwords: u8) -> Vec<u32> {
    let mut words = Vec::with_capacity(usize::from(dwords));
    for i in 0..usize::from(dwords) {
        let base = i * 4;
        let w = if base + 4 <= push_bytes.len() {
            u32::from_le_bytes([
                push_bytes[base],
                push_bytes[base + 1],
                push_bytes[base + 2],
                push_bytes[base + 3],
            ])
        } else {
            let mut tmp = [0u8; 4];
            if base < push_bytes.len() {
                let avail = push_bytes.len() - base;
                tmp[..avail].copy_from_slice(&push_bytes[base..]);
            }
            u32::from_le_bytes(tmp)
        };
        words.push(w);
    }
    words
}

/// Pack VS user SGPRs (`SPI_SHADER_USER_DATA_GS_0..15`, max 16 dwords).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_vs_user_sgprs(
    abi: &Abi,
    rings_va: u64,
    base_vertex: u32,
    base_instance: u32,
    view_index: u32,
    buffers: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
    vb_single_or_table_va: Option<u64>,
) -> Result<Vec<u32>, String> {
    build_vs_user_sgprs_with_push(
        abi,
        rings_va,
        base_vertex,
        base_instance,
        view_index,
        buffers,
        desc_table_va,
        push_va,
        &[],
        vb_single_or_table_va,
    )
}

/// Pack VS user SGPRs with raw push bytes for inline user-SGPR push constants.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_vs_user_sgprs_with_push(
    abi: &Abi,
    rings_va: u64,
    base_vertex: u32,
    base_instance: u32,
    view_index: u32,
    buffers: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
    push_bytes: &[u8],
    vb_single_or_table_va: Option<u64>,
) -> Result<Vec<u32>, String> {
    let mut sgprs = Vec::with_capacity(abi.user_sgprs() as usize);
    if abi.attr_ring_sgprs() > 0 {
        let slots = abi.vs_params.saturating_add(u8::from(abi.gs_prim_export));
        sgprs.extend_from_slice(&attr_ring_descriptor(rings_va, slots));
    }
    sgprs.push(base_vertex);
    sgprs.push(base_instance);
    if abi.draw_index {
        sgprs.push(0u32);
    }
    if abi.view_index {
        sgprs.push(view_index);
    }
    if abi.descriptor_table {
        let va = desc_table_va
            .ok_or_else(|| "VS requires descriptor-table pointer".to_string())?;
        sgprs.push(va as u32);
        sgprs.push((va >> 32) as u32);
    } else {
        for &(set, binding) in &abi.buffers {
            let va = buffers
                .get(&(set, binding))
                .copied()
                .ok_or_else(|| format!("missing VS buffer binding ({set}, {binding})"))?;
            sgprs.push(va as u32);
            sgprs.push((va >> 32) as u32);
        }
    }
    if abi.inline_push_dwords > 0 {
        sgprs.extend(pack_inline_push_words(push_bytes, abi.inline_push_dwords));
    } else if abi.push {
        let va = push_va.ok_or_else(|| "VS requires push constants".to_string())?;
        sgprs.push(va as u32);
        sgprs.push((va >> 32) as u32);
    }
    if !abi.vertex_bindings().is_empty() {
        let va = vb_single_or_table_va
            .ok_or_else(|| "VS requires vertex buffer VA / table VA".to_string())?;
        sgprs.push(va as u32);
        sgprs.push((va >> 32) as u32);
    }
    if sgprs.len() > 16 {
        return Err(format!(
            "VS user_sgprs len {} exceeds GFX12 ceiling 16",
            sgprs.len()
        ));
    }
    Ok(sgprs)
}

/// Pack PS user SGPRs (`SPI_SHADER_USER_DATA_PS_0..15`, max 16 dwords).
pub(crate) fn build_ps_user_sgprs(
    abi: &Abi,
    view_index: u32,
    buffers: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
) -> Result<Vec<u32>, String> {
    build_ps_user_sgprs_with_push(abi, view_index, buffers, desc_table_va, push_va, &[])
}

/// Pack PS user SGPRs with raw push bytes for inline user-SGPR push constants.
pub(crate) fn build_ps_user_sgprs_with_push(
    abi: &Abi,
    view_index: u32,
    buffers: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
    push_bytes: &[u8],
) -> Result<Vec<u32>, String> {
    let mut sgprs = Vec::with_capacity(abi.user_sgprs() as usize);
    if abi.view_index {
        sgprs.push(view_index);
    }
    if abi.descriptor_table {
        let va = desc_table_va
            .ok_or_else(|| "PS requires descriptor-table pointer".to_string())?;
        sgprs.push(va as u32);
        sgprs.push((va >> 32) as u32);
    } else {
        for &(set, binding) in &abi.buffers {
            let va = buffers
                .get(&(set, binding))
                .copied()
                .ok_or_else(|| format!("missing PS buffer binding ({set}, {binding})"))?;
            sgprs.push(va as u32);
            sgprs.push((va >> 32) as u32);
        }
    }
    if abi.inline_push_dwords > 0 {
        sgprs.extend(pack_inline_push_words(push_bytes, abi.inline_push_dwords));
    } else if abi.push {
        let va = push_va.ok_or_else(|| "PS requires push constants".to_string())?;
        sgprs.push(va as u32);
        sgprs.push((va >> 32) as u32);
    }
    if sgprs.len() > 16 {
        return Err(format!(
            "PS user_sgprs len {} exceeds GFX12 ceiling 16",
            sgprs.len()
        ));
    }
    Ok(sgprs)
}

/// Starting VS user-SGPR index of the 64-bit push-constant pointer, if enabled.
pub(crate) fn vs_push_sgpr_offset(abi: &Abi) -> Option<u32> {
    if !abi.push {
        return None;
    }
    let off = u32::from(abi.attr_ring_sgprs())
        + 2
        + u32::from(abi.draw_index)
        + u32::from(abi.view_index)
        + if abi.descriptor_table {
            2
        } else {
            (abi.buffers.len() as u32) * 2
        };
    Some(off)
}

/// Starting PS user-SGPR index of the 64-bit push-constant pointer, if enabled.
pub(crate) fn ps_push_sgpr_offset(abi: &Abi) -> Option<u32> {
    if !abi.push {
        return None;
    }
    let off = u32::from(abi.view_index)
        + if abi.descriptor_table {
            2
        } else {
            (abi.buffers.len() as u32) * 2
        };
    Some(off)
}

/// Convert [`Tier2PipelineStateBlob`] vertex input descriptions to compiler attributes.
pub(crate) fn convert_vertex_attributes(
    blob: &Tier2PipelineStateBlob,
) -> Result<Vec<vertex_fetch::VertexAttribute>, String> {
    convert_vertex_input_and_divisors(&blob.vertex_input, &blob.binding_divisors)
}

/// Convert [`VertexInputState`] + `(binding, divisor)` overrides into compiler attributes.
pub(crate) fn convert_vertex_input_and_divisors(
    vi: &VertexInputState,
    binding_divisors: &[(u32, u32)],
) -> Result<Vec<vertex_fetch::VertexAttribute>, String> {
    vi.validate_vulkan()?;
    if vi.bindings.len() > vertex_fetch::MAX_VERTEX_BINDINGS as usize {
        return Err(format!(
            "vertex binding count {} exceeds max {}",
            vi.bindings.len(),
            vertex_fetch::MAX_VERTEX_BINDINGS
        ));
    }
    let mut out = Vec::with_capacity(vi.attributes.len());
    for attr in &vi.attributes {
        let bind = vi
            .bindings
            .iter()
            .find(|b| b.binding == attr.binding)
            .ok_or_else(|| format!("missing vertex binding {}", attr.binding))?;
        let vk_fmt = match attr.format {
            WireVertexFormat::R32Sfloat => vertex_fetch::FORMAT_R32_SFLOAT,
            WireVertexFormat::R32g32Sfloat => vertex_fetch::FORMAT_R32G32_SFLOAT,
            WireVertexFormat::R32g32b32Sfloat => vertex_fetch::FORMAT_R32G32B32_SFLOAT,
            WireVertexFormat::R32g32b32a32Sfloat => vertex_fetch::FORMAT_R32G32B32A32_SFLOAT,
            WireVertexFormat::R32Sint => vertex_fetch::FORMAT_R32_SINT,
            WireVertexFormat::R32Uint => vertex_fetch::FORMAT_R32_UINT,
            WireVertexFormat::R32g32Sint => vertex_fetch::FORMAT_R32G32_SINT,
            WireVertexFormat::R32g32Uint => vertex_fetch::FORMAT_R32G32_UINT,
            WireVertexFormat::R32g32b32Sint => vertex_fetch::FORMAT_R32G32B32_SINT,
            WireVertexFormat::R32g32b32Uint => vertex_fetch::FORMAT_R32G32B32_UINT,
            WireVertexFormat::R32g32b32a32Sint => vertex_fetch::FORMAT_R32G32B32A32_SINT,
            WireVertexFormat::R32g32b32a32Uint => vertex_fetch::FORMAT_R32G32B32A32_UINT,
            WireVertexFormat::R8g8b8a8Unorm => vertex_fetch::FORMAT_R8G8B8A8_UNORM,
            WireVertexFormat::R16g16Sfloat => vertex_fetch::FORMAT_R16G16_SFLOAT,
            WireVertexFormat::R16g16b16a16Sfloat => vertex_fetch::FORMAT_R16G16B16A16_SFLOAT,
            WireVertexFormat::A2b10g10r10Unorm => vertex_fetch::FORMAT_A2B10G10R10_UNORM,
            WireVertexFormat::R8Unorm => vertex_fetch::FORMAT_R8_UNORM,
            WireVertexFormat::R8Snorm => vertex_fetch::FORMAT_R8_SNORM,
            WireVertexFormat::R8Uint => vertex_fetch::FORMAT_R8_UINT,
            WireVertexFormat::R8Sint => vertex_fetch::FORMAT_R8_SINT,
            WireVertexFormat::R8g8Unorm => vertex_fetch::FORMAT_R8G8_UNORM,
            WireVertexFormat::R8g8Snorm => vertex_fetch::FORMAT_R8G8_SNORM,
            WireVertexFormat::R8g8Uint => vertex_fetch::FORMAT_R8G8_UINT,
            WireVertexFormat::R8g8Sint => vertex_fetch::FORMAT_R8G8_SINT,
            WireVertexFormat::R8g8b8a8Snorm => vertex_fetch::FORMAT_R8G8B8A8_SNORM,
            WireVertexFormat::R8g8b8a8Uint => vertex_fetch::FORMAT_R8G8B8A8_UINT,
            WireVertexFormat::R8g8b8a8Sint => vertex_fetch::FORMAT_R8G8B8A8_SINT,
            WireVertexFormat::B8g8r8a8Unorm => vertex_fetch::FORMAT_B8G8R8A8_UNORM,
            WireVertexFormat::R16Unorm => vertex_fetch::FORMAT_R16_UNORM,
            WireVertexFormat::R16Snorm => vertex_fetch::FORMAT_R16_SNORM,
            WireVertexFormat::R16Uint => vertex_fetch::FORMAT_R16_UINT,
            WireVertexFormat::R16Sint => vertex_fetch::FORMAT_R16_SINT,
            WireVertexFormat::R16Sfloat => vertex_fetch::FORMAT_R16_SFLOAT,
            WireVertexFormat::R16g16Unorm => vertex_fetch::FORMAT_R16G16_UNORM,
            WireVertexFormat::R16g16Snorm => vertex_fetch::FORMAT_R16G16_SNORM,
            WireVertexFormat::R16g16Uint => vertex_fetch::FORMAT_R16G16_UINT,
            WireVertexFormat::R16g16Sint => vertex_fetch::FORMAT_R16G16_SINT,
            WireVertexFormat::R16g16b16Unorm => vertex_fetch::FORMAT_R16G16B16_UNORM,
            WireVertexFormat::R16g16b16Snorm => vertex_fetch::FORMAT_R16G16B16_SNORM,
            WireVertexFormat::R16g16b16Uint => vertex_fetch::FORMAT_R16G16B16_UINT,
            WireVertexFormat::R16g16b16Sint => vertex_fetch::FORMAT_R16G16B16_SINT,
            WireVertexFormat::R16g16b16Sfloat => vertex_fetch::FORMAT_R16G16B16_SFLOAT,
            WireVertexFormat::R16g16b16a16Unorm => vertex_fetch::FORMAT_R16G16B16A16_UNORM,
            WireVertexFormat::R16g16b16a16Snorm => vertex_fetch::FORMAT_R16G16B16A16_SNORM,
            WireVertexFormat::R16g16b16a16Uint => vertex_fetch::FORMAT_R16G16B16A16_UINT,
            WireVertexFormat::R16g16b16a16Sint => vertex_fetch::FORMAT_R16G16B16A16_SINT,
        };
        let divisor = if bind.per_instance {
            binding_divisors
                .iter()
                .find(|&&(b, _)| b == bind.binding)
                .map_or(1, |&(_, d)| d)
        } else {
            1
        };
        out.push(vertex_fetch::VertexAttribute {
            location: attr.location,
            binding: attr.binding,
            format: vk_fmt,
            offset: attr.offset,
            stride: bind.stride,
            per_instance: bind.per_instance,
            divisor,
        });
    }
    Ok(out)
}

fn map_compare_op(c: Tier2CompareOp) -> CompareOp {
    match c {
        Tier2CompareOp::Never => CompareOp::Never,
        Tier2CompareOp::Less => CompareOp::Less,
        Tier2CompareOp::Equal => CompareOp::Equal,
        Tier2CompareOp::LessOrEqual => CompareOp::LessOrEqual,
        Tier2CompareOp::Greater => CompareOp::Greater,
        Tier2CompareOp::NotEqual => CompareOp::NotEqual,
        Tier2CompareOp::GreaterOrEqual => CompareOp::GreaterOrEqual,
        Tier2CompareOp::Always => CompareOp::Always,
    }
}

pub(crate) fn map_vk_compare_op(raw: u32) -> Result<CompareOp, String> {
    match raw {
        0 => Ok(CompareOp::Never),
        1 => Ok(CompareOp::Less),
        2 => Ok(CompareOp::Equal),
        3 => Ok(CompareOp::LessOrEqual),
        4 => Ok(CompareOp::Greater),
        5 => Ok(CompareOp::NotEqual),
        6 => Ok(CompareOp::GreaterOrEqual),
        7 => Ok(CompareOp::Always),
        _ => Err(format!("invalid VkCompareOp {raw}")),
    }
}

fn map_stencil_op(s: Tier2StencilOp) -> StencilOp {
    match s {
        Tier2StencilOp::Keep => StencilOp::Keep,
        Tier2StencilOp::Zero => StencilOp::Zero,
        Tier2StencilOp::Replace => StencilOp::Replace,
        Tier2StencilOp::IncrementAndClamp => StencilOp::IncrementAndClamp,
        Tier2StencilOp::DecrementAndClamp => StencilOp::DecrementAndClamp,
        Tier2StencilOp::Invert => StencilOp::Invert,
        Tier2StencilOp::IncrementAndWrap => StencilOp::IncrementAndWrap,
        Tier2StencilOp::DecrementAndWrap => StencilOp::DecrementAndWrap,
    }
}

pub(crate) fn map_vk_stencil_op(raw: u32) -> Result<StencilOp, String> {
    match raw {
        0 => Ok(StencilOp::Keep),
        1 => Ok(StencilOp::Zero),
        2 => Ok(StencilOp::Replace),
        3 => Ok(StencilOp::IncrementAndClamp),
        4 => Ok(StencilOp::DecrementAndClamp),
        5 => Ok(StencilOp::Invert),
        6 => Ok(StencilOp::IncrementAndWrap),
        7 => Ok(StencilOp::DecrementAndWrap),
        _ => Err(format!("invalid VkStencilOp {raw}")),
    }
}

fn map_stencil_face(f: &Tier2StencilOpState) -> StencilFaceState {
    StencilFaceState {
        fail_op: map_stencil_op(f.fail_op),
        pass_op: map_stencil_op(f.pass_op),
        depth_fail_op: map_stencil_op(f.depth_fail_op),
        compare_op: map_compare_op(f.compare_op),
        compare_mask: f.compare_mask.min(0xff) as u8,
        write_mask: f.write_mask.min(0xff) as u8,
        reference: f.reference.min(0xff) as u8,
    }
}

fn map_blend_factor(f: Tier2BlendFactor) -> BlendFactor {
    match f {
        Tier2BlendFactor::Zero => BlendFactor::Zero,
        Tier2BlendFactor::One => BlendFactor::One,
        Tier2BlendFactor::SrcColor => BlendFactor::SrcColor,
        Tier2BlendFactor::OneMinusSrcColor => BlendFactor::OneMinusSrcColor,
        Tier2BlendFactor::DstColor => BlendFactor::DstColor,
        Tier2BlendFactor::OneMinusDstColor => BlendFactor::OneMinusDstColor,
        Tier2BlendFactor::SrcAlpha => BlendFactor::SrcAlpha,
        Tier2BlendFactor::OneMinusSrcAlpha => BlendFactor::OneMinusSrcAlpha,
        Tier2BlendFactor::DstAlpha => BlendFactor::DstAlpha,
        Tier2BlendFactor::OneMinusDstAlpha => BlendFactor::OneMinusDstAlpha,
        Tier2BlendFactor::ConstantColor => BlendFactor::ConstantColor,
        Tier2BlendFactor::OneMinusConstantColor => BlendFactor::OneMinusConstantColor,
        Tier2BlendFactor::ConstantAlpha => BlendFactor::ConstantAlpha,
        Tier2BlendFactor::OneMinusConstantAlpha => BlendFactor::OneMinusConstantAlpha,
    }
}

pub(crate) fn map_logic_op(op: Tier2LogicOp) -> LogicOp {
    match op {
        Tier2LogicOp::Clear => LogicOp::Clear,
        Tier2LogicOp::And => LogicOp::And,
        Tier2LogicOp::AndReverse => LogicOp::AndReverse,
        Tier2LogicOp::Copy => LogicOp::Copy,
        Tier2LogicOp::AndInverted => LogicOp::AndInverted,
        Tier2LogicOp::NoOp => LogicOp::NoOp,
        Tier2LogicOp::Xor => LogicOp::Xor,
        Tier2LogicOp::Or => LogicOp::Or,
        Tier2LogicOp::Nor => LogicOp::Nor,
        Tier2LogicOp::Equivalent => LogicOp::Equivalent,
        Tier2LogicOp::Invert => LogicOp::Invert,
        Tier2LogicOp::OrReverse => LogicOp::OrReverse,
        Tier2LogicOp::CopyInverted => LogicOp::CopyInverted,
        Tier2LogicOp::OrInverted => LogicOp::OrInverted,
        Tier2LogicOp::Nand => LogicOp::Nand,
        Tier2LogicOp::Set => LogicOp::Set,
    }
}

fn map_blend_op(op: Tier2BlendOp) -> BlendOp {
    match op {
        Tier2BlendOp::Add => BlendOp::Add,
    }
}

fn map_blend_attachment(b: &Tier2BlendState) -> BlendAttachmentState {
    let mut mask = 0u8;
    for (i, &en) in b.write_mask_rgba.iter().enumerate() {
        if en {
            mask |= 1u8 << i;
        }
    }
    BlendAttachmentState {
        blend_enable: b.enable,
        src_color_blend_factor: map_blend_factor(b.color_src),
        dst_color_blend_factor: map_blend_factor(b.color_dst),
        color_blend_op: map_blend_op(b.color_op),
        src_alpha_blend_factor: map_blend_factor(b.alpha_src),
        dst_alpha_blend_factor: map_blend_factor(b.alpha_dst),
        alpha_blend_op: map_blend_op(b.alpha_op),
        color_write_mask: mask,
    }
}

/// Build a [`GraphicsPipelineState`] from compiled VS/FS binaries and wire state blob.
pub(crate) fn build_graphics_pipeline_state(
    vs_va: u64,
    ps_va: u64,
    vs_bin: &Binary,
    fs_bin: &Binary,
    fs_func: &Function,
    state: &Tier2PipelineStateBlob,
) -> Result<GraphicsPipelineState, String> {
    build_graphics_pipeline_state_with_kill(
        vs_va,
        ps_va,
        vs_bin,
        fs_bin,
        gir_uses_kill(fs_func),
        state,
    )
}

pub(crate) fn apply_vs_bin_to_graphics_state(
    state: &mut GraphicsPipelineState,
    vs_va: u64,
    vs_bin: &Binary,
    fs_ps_inputs: &[(u32, Interp)],
) -> Result<(), String> {
    let mut varyings = Vec::with_capacity(fs_ps_inputs.len());
    for &(loc, interp) in fs_ps_inputs {
        let param_idx = vs_bin
            .vs_params
            .iter()
            .position(|&l| l == loc)
            .ok_or_else(|| format!("FS input location {loc} not exported by VS"))?;
        let vi = match interp {
            Interp::Smooth => VaryingInterp::Smooth,
            Interp::Flat => VaryingInterp::Flat,
            Interp::NoPerspective => VaryingInterp::NoPerspective,
        };
        varyings.push(VaryingDesc {
            vs_param_index: u8::try_from(param_idx).map_err(|_| "varying index overflow")?,
            interp: vi,
        });
    }
    state.vs_va = vs_va;
    state.vs_vgprs = vs_bin.vgprs.max(1);
    state.vs_lds_bytes = vs_bin.lds_bytes;
    state.vs_scratch = vs_bin.scratch_dwords > 0;
    state.vs_export_count = vs_bin.abi.vs_params;
    state.varyings = varyings;
    state.vs_base_vertex_sgpr_offset = Some(vs_bin.abi.attr_ring_sgprs());
    state.vs_draw_index_sgpr_offset = vs_bin
        .abi
        .draw_index_sgpr()
        .map(|s| s - vs_bin.abi.user_base());
    state.vs_view_index_sgpr_offset = vs_bin
        .abi
        .view_index_sgpr()
        .map(|s| s - vs_bin.abi.user_base());
    Ok(())
}

pub(crate) fn build_graphics_pipeline_state_with_kill(
    vs_va: u64,
    ps_va: u64,
    vs_bin: &Binary,
    fs_bin: &Binary,
    ps_uses_kill: bool,
    state: &Tier2PipelineStateBlob,
) -> Result<GraphicsPipelineState, String> {
    build_graphics_pipeline_state_with_kill_opt(
        Some((vs_va, vs_bin)),
        ps_va,
        fs_bin,
        ps_uses_kill,
        state,
    )
}

pub(crate) fn build_graphics_pipeline_state_dynamic_vs(
    ps_va: u64,
    fs_bin: &Binary,
    ps_uses_kill: bool,
    state: &Tier2PipelineStateBlob,
) -> Result<GraphicsPipelineState, String> {
    build_graphics_pipeline_state_with_kill_opt(None, ps_va, fs_bin, ps_uses_kill, state)
}

fn build_graphics_pipeline_state_with_kill_opt(
    vs: Option<(u64, &Binary)>,
    ps_va: u64,
    fs_bin: &Binary,
    ps_uses_kill: bool,
    state: &Tier2PipelineStateBlob,
) -> Result<GraphicsPipelineState, String> {

    let topology = match state.topology {
        Tier2PrimitiveTopology::PointList => PrimitiveTopology::PointList,
        Tier2PrimitiveTopology::LineList => PrimitiveTopology::LineList,
        Tier2PrimitiveTopology::LineStrip => PrimitiveTopology::LineStrip,
        Tier2PrimitiveTopology::TriangleList => PrimitiveTopology::TriangleList,
        Tier2PrimitiveTopology::TriangleFan => PrimitiveTopology::TriangleFan,
        Tier2PrimitiveTopology::TriangleStrip => PrimitiveTopology::TriangleStrip,
        other => {
            return Err(format!(
                "unsupported primitive topology {other:?} on RDNA4 direct backend"
            ))
        }
    };

    let rasterizer = match &state.raster {
        Some(r) => RasterizerState {
            cull_mode: match r.cull_mode {
                Tier2CullMode::None => CullMode::None,
                Tier2CullMode::Front => CullMode::Front,
                Tier2CullMode::Back => CullMode::Back,
                Tier2CullMode::FrontAndBack => CullMode::FrontAndBack,
            },
            front_face: match r.front_face {
                Tier2FrontFace::CounterClockwise => FrontFace::CounterClockwise,
                Tier2FrontFace::Clockwise => FrontFace::Clockwise,
            },
            polygon_mode: match r.polygon_mode {
                Tier2PolygonMode::Fill => PolygonMode::Fill,
                Tier2PolygonMode::Line => PolygonMode::Line,
                Tier2PolygonMode::Point => PolygonMode::Point,
            },
            depth_clamp_enable: r.depth_clamp_enable,
            depth_clip_enable: r.depth_clip_enable,
            negative_one_to_one: state.negative_one_to_one,
            rasterizer_discard_enable: r.rasterizer_discard,
            provoking_vertex_last: r.provoking_vertex_last,
            line_rasterization_mode: r.line_rasterization_mode,
            depth_clamp_zero_one: r.depth_clamp_zero_one,
        },
        None => RasterizerState {
            negative_one_to_one: state.negative_one_to_one,
            ..RasterizerState::default()
        },
    };

    let depth_bias = match &state.raster {
        Some(r) if r.depth_bias_enable => Some(depth_bias_from_raster(r)?),
        _ => None,
    };

    let d: Tier2DepthState = state.depth.unwrap_or_default();
    if !d.min_depth_bounds.is_finite() || !d.max_depth_bounds.is_finite() {
        return Err("non-finite depth bounds".into());
    }
    let mut ds = DepthStencilState {
        depth_test_enable: d.test_enable,
        depth_write_enable: d.write_enable,
        depth_compare_op: map_compare_op(d.compare_op),
        depth_bounds_test_enable: d.bounds_test_enable,
        min_depth_bounds: d.min_depth_bounds,
        max_depth_bounds: d.max_depth_bounds,
        depth_bias,
        ..DepthStencilState::default()
    };
    if let Some(st) = &state.stencil {
        ds.stencil_test_enable = st.test_enable;
        ds.front = map_stencil_face(&st.front);
        ds.back = map_stencil_face(&st.back);
    }

    let mut blend_attachments = Vec::with_capacity(1 + state.blend_extra.len());
    if let Some(b0) = &state.blend {
        blend_attachments.push(map_blend_attachment(b0));
    } else if !state.blend_extra.is_empty() {
        blend_attachments.push(BlendAttachmentState::default());
    }
    for b in &state.blend_extra {
        blend_attachments.push(map_blend_attachment(b));
    }
    if blend_attachments.len() > 4 {
        return Err(format!(
            "graphics pipeline blend attachment count {} exceeds max 4",
            blend_attachments.len()
        ));
    }

    let ps_writes_depth =
        state.fs_writes_depth || fs_bin.exports.iter().any(|&(t, m)| t == 8 && (m & 0x1) != 0);
    let ps_writes_sample_mask = fs_bin.exports.iter().any(|&(t, m)| t == 8 && (m & 0x4) != 0);
    let sample_count = match state.sample_count {
        0 | 1 => 1u8,
        4 => 4u8,
        other => {
            return Err(format!(
                "unsupported graphics pipeline sample_count {other} (expected 1 or 4)"
            ))
        }
    };

    let mut gfx_state = GraphicsPipelineState {
        vs_va: 0,
        ps_va,
        vs_vgprs: 1,
        ps_vgprs: fs_bin.vgprs.max(1),
        vs_lds_bytes: 0,
        ps_lds_bytes: fs_bin.lds_bytes,
        vs_scratch: false,
        ps_scratch: fs_bin.scratch_dwords > 0,
        scratch: None,
        vs_user_sgprs: Vec::new(),
        ps_user_sgprs: Vec::new(),
        vs_export_count: 0,
        varyings: Vec::new(),
        ps_input_ena: fs_bin.ps_input_ena,
        ps_writes_depth,
        ps_writes_sample_mask,
        ps_early_fragment_tests: false,
        ps_writes_memory: false,
        ps_uses_kill,
        ps_primitive_id: fs_bin.ps_primitive_id,
        vs_base_vertex_sgpr_offset: None,
        vs_draw_index_sgpr_offset: None,
        vs_view_index_sgpr_offset: None,
        ps_view_index_sgpr_offset: fs_bin
            .abi
            .view_index_sgpr()
            .map(|s| s - fs_bin.abi.user_base()),
        topology,
        primitive_restart_enable: state.primitive_restart_enable,
        primitive_restart_index: u32::MAX,
        rasterizer,
        depth_stencil: ds,
        blend_attachments,
        blend_constants: state.blend_constants.map(finite_reg),
        logic_op_enable: state.logic_op_enable,
        logic_op: map_logic_op(state.logic_op),
        sample_count,
        ps_fp16_export_mask: 0,
        ps_col_export_comps: [0; atrium_rdna4_cmd::graphics::MAX_COLOR_ATTACHMENTS],
        ps_wave32: true,
        ps_sched_tune: false,
    };
    if let Some((vs_va, vs_bin)) = vs {
        apply_vs_bin_to_graphics_state(&mut gfx_state, vs_va, vs_bin, &fs_bin.ps_inputs)?;
    }
    Ok(gfx_state)
}

/// Apply `VK_EXT_color_write_enable` bitmask to per-attachment blend states BEFORE MRT compaction.
pub(crate) fn apply_color_write_enable_mask(
    blend_attachments: &mut Vec<BlendAttachmentState>,
    logical_color_count: usize,
    mask: u32,
) {
    if mask == u32::MAX {
        return;
    }
    let target_len = blend_attachments.len().max(logical_color_count.min(32));
    if blend_attachments.len() < target_len {
        blend_attachments.resize(target_len, BlendAttachmentState::default());
    }
    for (i, b) in blend_attachments.iter_mut().enumerate() {
        if i < 32 && (mask & (1u32 << i)) == 0 {
            b.color_write_mask = 0;
        }
    }
}

/// Dynamic pipeline overrides accumulated during a render pass.
#[derive(Debug, Clone, Default)]
pub(crate) struct DynamicGraphicsOverrides {
    pub cull_mode: Option<CullMode>,
    pub front_face: Option<FrontFace>,
    pub topology: Option<PrimitiveTopology>,
    pub depth_test_enable: Option<bool>,
    pub depth_write_enable: Option<bool>,
    pub depth_compare_op: Option<CompareOp>,
    pub depth_bounds_test_enable: Option<bool>,
    pub depth_bounds: Option<(f32, f32)>,
    pub rasterizer_discard_enable: Option<bool>,
    pub stencil_test_enable: Option<bool>,
    pub stencil_front_op: Option<(StencilOp, StencilOp, StencilOp, CompareOp)>,
    pub stencil_back_op: Option<(StencilOp, StencilOp, StencilOp, CompareOp)>,
    pub stencil_compare_mask: Option<(Option<u8>, Option<u8>)>,
    pub stencil_write_mask: Option<(Option<u8>, Option<u8>)>,
    pub stencil_reference: Option<(Option<u8>, Option<u8>)>,
    pub depth_bias_enable: Option<bool>,
    pub depth_bias: Option<DepthBiasState>,
    pub primitive_restart_enable: Option<bool>,
    pub blend_constants: Option<[f32; 4]>,
    pub color_write_enable_mask: Option<u32>,
    pub vertex_input: Option<Vec<vertex_fetch::VertexAttribute>>,
    pub polygon_mode: Option<PolygonMode>,
    pub depth_clamp_enable: Option<bool>,
    pub depth_clip_enable: Option<Option<bool>>,
    pub negative_one_to_one: Option<bool>,
    pub provoking_vertex_last: Option<bool>,
    pub logic_op_enable: Option<bool>,
    pub line_rasterization_mode: Option<u8>,
    pub color_blend_enable: [Option<bool>; 8],
    pub color_blend_equation: [Option<(BlendFactor, BlendFactor, BlendOp, BlendFactor, BlendFactor, BlendOp)>; 8],
    pub color_write_mask: [Option<u8>; 8],
    pub vb_strides: Vec<(u32, u32)>,
}

/// Mask depth/stencil enables when dynamic rendering declares an attachment format UNDEFINED.
pub(crate) fn mask_unused_depth_stencil(
    state: &mut GraphicsPipelineState,
    depth_unused: bool,
    stencil_unused: bool,
) {
    if depth_unused {
        state.depth_stencil.depth_test_enable = false;
        state.depth_stencil.depth_write_enable = false;
        state.depth_stencil.depth_bounds_test_enable = false;
    }
    if stencil_unused {
        state.depth_stencil.stencil_test_enable = false;
    }
}

impl DynamicGraphicsOverrides {
    /// Apply pre-compaction per-attachment blend/write-mask overrides before `apply_color_write_enable_mask`.
    pub fn apply_blend_overrides(&self, attachments: &mut [BlendAttachmentState]) {
        for (i, att) in attachments.iter_mut().enumerate().take(8) {
            if let Some(en) = self.color_blend_enable[i] {
                att.blend_enable = en;
            }
            if let Some((sc, dc, co, sa, da, ao)) = self.color_blend_equation[i] {
                att.src_color_blend_factor = sc;
                att.dst_color_blend_factor = dc;
                att.color_blend_op = co;
                att.src_alpha_blend_factor = sa;
                att.dst_alpha_blend_factor = da;
                att.alpha_blend_op = ao;
            }
            if let Some(mask) = self.color_write_mask[i] {
                att.color_write_mask = mask & 0xf;
            }
        }
    }

    pub fn apply_to(
        &self,
        state: &mut GraphicsPipelineState,
        static_depth_bias: Option<DepthBiasState>,
    ) {
        if let Some(pm) = self.polygon_mode {
            state.rasterizer.polygon_mode = pm;
        }
        if let Some(en) = self.depth_clamp_enable {
            state.rasterizer.depth_clamp_enable = en;
        }
        if let Some(clip) = self.depth_clip_enable {
            state.rasterizer.depth_clip_enable = clip;
        }
        if let Some(neg) = self.negative_one_to_one {
            state.rasterizer.negative_one_to_one = neg;
        }
        if let Some(pv) = self.provoking_vertex_last {
            state.rasterizer.provoking_vertex_last = pv;
        }
        if let Some(en) = self.logic_op_enable {
            state.logic_op_enable = en;
        }
        if let Some(lm) = self.line_rasterization_mode {
            state.rasterizer.line_rasterization_mode = lm;
        }
        if let Some(c) = self.cull_mode {
            state.rasterizer.cull_mode = c;
        }
        if let Some(ff) = self.front_face {
            state.rasterizer.front_face = ff;
        }
        if let Some(t) = self.topology {
            state.topology = t;
        }
        if let Some(en) = self.depth_test_enable {
            state.depth_stencil.depth_test_enable = en;
        }
        if let Some(en) = self.depth_write_enable {
            state.depth_stencil.depth_write_enable = en;
        }
        if let Some(op) = self.depth_compare_op {
            state.depth_stencil.depth_compare_op = op;
        }
        if let Some(en) = self.depth_bounds_test_enable {
            state.depth_stencil.depth_bounds_test_enable = en;
        }
        if let Some((min_z, max_z)) = self.depth_bounds {
            state.depth_stencil.min_depth_bounds = min_z;
            state.depth_stencil.max_depth_bounds = max_z;
        }
        if let Some(en) = self.rasterizer_discard_enable {
            state.rasterizer.rasterizer_discard_enable = en;
        }
        if let Some(en) = self.stencil_test_enable {
            state.depth_stencil.stencil_test_enable = en;
        }
        if let Some((f, p, df, cmp)) = self.stencil_front_op {
            state.depth_stencil.front.fail_op = f;
            state.depth_stencil.front.pass_op = p;
            state.depth_stencil.front.depth_fail_op = df;
            state.depth_stencil.front.compare_op = cmp;
        }
        if let Some((f, p, df, cmp)) = self.stencil_back_op {
            state.depth_stencil.back.fail_op = f;
            state.depth_stencil.back.pass_op = p;
            state.depth_stencil.back.depth_fail_op = df;
            state.depth_stencil.back.compare_op = cmp;
        }
        if let Some((f, b)) = self.stencil_compare_mask {
            if let Some(v) = f {
                state.depth_stencil.front.compare_mask = v;
            }
            if let Some(v) = b {
                state.depth_stencil.back.compare_mask = v;
            }
        }
        if let Some((f, b)) = self.stencil_write_mask {
            if let Some(v) = f {
                state.depth_stencil.front.write_mask = v;
            }
            if let Some(v) = b {
                state.depth_stencil.back.write_mask = v;
            }
        }
        if let Some((f, b)) = self.stencil_reference {
            if let Some(v) = f {
                state.depth_stencil.front.reference = v;
            }
            if let Some(v) = b {
                state.depth_stencil.back.reference = v;
            }
        }
        match self.depth_bias_enable {
            Some(false) => state.depth_stencil.depth_bias = None,
            Some(true) => {
                state.depth_stencil.depth_bias = Some(
                    self.depth_bias
                        .or(state.depth_stencil.depth_bias)
                        .or(static_depth_bias)
                        .unwrap_or_default(),
                );
            }
            None => {
                if let Some(bias) = self.depth_bias {
                    if state.depth_stencil.depth_bias.is_some() {
                        state.depth_stencil.depth_bias = Some(bias);
                    }
                }
            }
        }
        if let Some(en) = self.primitive_restart_enable {
            state.primitive_restart_enable = en;
        }
        if let Some(bc) = self.blend_constants {
            state.blend_constants = bc;
        }
    }
}

fn map_vk_blend_factor(raw: u32) -> Result<BlendFactor, String> {
    Ok(match raw {
        0 => BlendFactor::Zero,
        1 => BlendFactor::One,
        2 => BlendFactor::SrcColor,
        3 => BlendFactor::OneMinusSrcColor,
        4 => BlendFactor::DstColor,
        5 => BlendFactor::OneMinusDstColor,
        6 => BlendFactor::SrcAlpha,
        7 => BlendFactor::OneMinusSrcAlpha,
        8 => BlendFactor::DstAlpha,
        9 => BlendFactor::OneMinusDstAlpha,
        10 => BlendFactor::ConstantColor,
        11 => BlendFactor::OneMinusConstantColor,
        12 => BlendFactor::ConstantAlpha,
        13 => BlendFactor::OneMinusConstantAlpha,
        14 => BlendFactor::SrcAlphaSaturate,
        15 => BlendFactor::Src1Color,
        16 => BlendFactor::OneMinusSrc1Color,
        17 => BlendFactor::Src1Alpha,
        18 => BlendFactor::OneMinusSrc1Alpha,
        other => return Err(format!("unsupported VkBlendFactor {other}")),
    })
}

fn map_vk_blend_op(raw: u32) -> Result<BlendOp, String> {
    Ok(match raw {
        0 => BlendOp::Add,
        1 => BlendOp::Subtract,
        2 => BlendOp::ReverseSubtract,
        3 => BlendOp::Min,
        4 => BlendOp::Max,
        other => return Err(format!("unsupported VkBlendOp {other}")),
    })
}

/// Decode a `FrameOp::SetExtDynState3` body and mutate `ov` with bounded validation.
pub(crate) fn decode_ext_dyn_state3(
    body: &[u8],
    ov: &mut DynamicGraphicsOverrides,
) -> Result<(), String> {
    use aqueduct_gpu::opcodes::ext_dyn3;
    let (&tag, rest) = body
        .split_first()
        .ok_or_else(|| "SetExtDynState3 missing sub-op tag".to_string())?;
    let read_u32 = |s: &[u8], off: usize| -> Result<u32, String> {
        let bytes: [u8; 4] = s
            .get(off..off + 4)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| format!("SetExtDynState3 tag {tag} truncated at offset {off}"))?;
        Ok(u32::from_le_bytes(bytes))
    };
    let read_first_count = |s: &[u8]| -> Result<(usize, usize), String> {
        let first = read_u32(s, 0)? as usize;
        let count = read_u32(s, 4)? as usize;
        if first > 8 || count > 8 || first + count > 8 {
            return Err(format!("SetExtDynState3 tag {tag} attachment range {first}..+{count} out of bounds"));
        }
        Ok((first, count))
    };
    match tag {
        ext_dyn3::POLYGON_MODE => {
            if rest.len() != 4 {
                return Err(format!("SetExtDynState3 PolygonMode len {}", rest.len()));
            }
            ov.polygon_mode = Some(match read_u32(rest, 0)? {
                0 => PolygonMode::Fill,
                1 => PolygonMode::Line,
                2 => PolygonMode::Point,
                other => return Err(format!("invalid VkPolygonMode {other}")),
            });
        }
        ext_dyn3::DEPTH_CLAMP_ENABLE => {
            if rest.len() != 4 {
                return Err(format!("SetExtDynState3 DepthClampEnable len {}", rest.len()));
            }
            ov.depth_clamp_enable = Some(read_u32(rest, 0)? != 0);
        }
        ext_dyn3::DEPTH_CLIP_ENABLE => {
            if rest.len() != 4 {
                return Err(format!("SetExtDynState3 DepthClipEnable len {}", rest.len()));
            }
            ov.depth_clip_enable = match read_u32(rest, 0)? {
                0 => Some(Some(false)),
                2 => Some(None),
                _ => Some(Some(true)),
            };
        }
        ext_dyn3::DEPTH_CLIP_NEGATIVE_ONE_TO_ONE => {
            if rest.len() != 4 {
                return Err(format!("SetExtDynState3 NegativeOneToOne len {}", rest.len()));
            }
            ov.negative_one_to_one = Some(read_u32(rest, 0)? != 0);
        }
        ext_dyn3::PROVOKING_VERTEX_MODE => {
            if rest.len() != 4 {
                return Err(format!("SetExtDynState3 ProvokingVertexMode len {}", rest.len()));
            }
            ov.provoking_vertex_last = Some(match read_u32(rest, 0)? {
                0 => false,
                1 => true,
                other => return Err(format!("invalid VkProvokingVertexModeEXT {other}")),
            });
        }
        ext_dyn3::LOGIC_OP_ENABLE => {
            if rest.len() != 4 {
                return Err(format!("SetExtDynState3 LogicOpEnable len {}", rest.len()));
            }
            ov.logic_op_enable = Some(read_u32(rest, 0)? != 0);
        }
        ext_dyn3::LINE_RASTERIZATION_MODE => {
            if rest.len() != 4 {
                return Err(format!("SetExtDynState3 LineRasterizationMode len {}", rest.len()));
            }
            ov.line_rasterization_mode = Some(match read_u32(rest, 0)? {
                0 => 0,
                1 => 1,
                2 => 2,
                other => return Err(format!("unsupported VkLineRasterizationMode {other}")),
            });
        }
        ext_dyn3::COLOR_BLEND_ENABLE => {
            let (first, count) = read_first_count(rest)?;
            if rest.len() != 8 + count {
                return Err(format!("SetExtDynState3 ColorBlendEnable len {}", rest.len()));
            }
            for i in 0..count {
                ov.color_blend_enable[first + i] = Some(rest[8 + i] != 0);
            }
        }
        ext_dyn3::COLOR_BLEND_EQUATION => {
            let (first, count) = read_first_count(rest)?;
            if rest.len() != 8 + count * 24 {
                return Err(format!("SetExtDynState3 ColorBlendEquation len {}", rest.len()));
            }
            for i in 0..count {
                let off = 8 + i * 24;
                ov.color_blend_equation[first + i] = Some((
                    map_vk_blend_factor(read_u32(rest, off)?)?,
                    map_vk_blend_factor(read_u32(rest, off + 4)?)?,
                    map_vk_blend_op(read_u32(rest, off + 8)?)?,
                    map_vk_blend_factor(read_u32(rest, off + 12)?)?,
                    map_vk_blend_factor(read_u32(rest, off + 16)?)?,
                    map_vk_blend_op(read_u32(rest, off + 20)?)?,
                ));
            }
        }
        ext_dyn3::COLOR_WRITE_MASK => {
            let (first, count) = read_first_count(rest)?;
            if rest.len() != 8 + count {
                return Err(format!("SetExtDynState3 ColorWriteMask len {}", rest.len()));
            }
            for i in 0..count {
                ov.color_write_mask[first + i] = Some(rest[8 + i] & 0xf);
            }
        }
        ext_dyn3::LINE_STIPPLE => {
            if rest.len() != 6 {
                return Err(format!("SetExtDynState3 LineStipple len {}", rest.len()));
            }
            let factor = read_u32(rest, 0)?;
            if factor == 0 || factor > 256 {
                return Err(format!("invalid line stipple factor {factor}"));
            }
        }
        ext_dyn3::VERTEX_BINDING_STRIDE => {
            if rest.len() < 8 {
                return Err(format!("SetExtDynState3 VertexBindingStride len {}", rest.len()));
            }
            let first = read_u32(rest, 0)?;
            let count = read_u32(rest, 4)?;
            if count > 32 || rest.len() != 8 + (count as usize) * 4 {
                return Err(format!(
                    "SetExtDynState3 VertexBindingStride count {count} len {}",
                    rest.len()
                ));
            }
            for i in 0..count {
                let stride = read_u32(rest, 8 + (i as usize) * 4)?;
                let binding = first
                    .checked_add(i)
                    .ok_or_else(|| "SetExtDynState3 binding overflow".to_string())?;
                if let Some(slot) = ov.vb_strides.iter_mut().find(|(b, _)| *b == binding) {
                    slot.1 = stride;
                } else {
                    ov.vb_strides.push((binding, stride));
                }
            }
        }
        ext_dyn3::CLEAR_VERTEX_BINDING_STRIDES => {
            if !rest.is_empty() {
                return Err(format!("SetExtDynState3 ClearVertexBindingStrides len {}", rest.len()));
            }
            ov.vb_strides.clear();
        }
        other => return Err(format!("unknown SetExtDynState3 tag {other}")),
    }
    Ok(())
}

/// Blend two 2D slices filtered by `execute_blit_region_pixels_filtered` along Z for `VK_FILTER_LINEAR`.
pub(crate) fn blend_blit_z_slices(
    slice0: &[u8],
    slice1: &[u8],
    tz: f32,
    bpp: usize,
    dst_kind: DirectImageKind,
) -> Result<Vec<u8>, String> {
    if slice0.len() != slice1.len() {
        return Err("Blit 3D Z slice length mismatch".into());
    }
    if tz == 0.0 || bpp == 0 || !supports_rgba_texel(dst_kind) {
        return Ok(slice0.to_vec());
    }
    if slice0.len() % bpp != 0 {
        return Err("Blit 3D Z slice size not aligned to bpp".into());
    }
    let mut out = vec![0u8; slice0.len()];
    for off in (0..slice0.len()).step_by(bpp) {
        let Some(p0) = decode_rgba_texel(slice0, off, dst_kind) else {
            out[off..off + bpp].copy_from_slice(&slice0[off..off + bpp]);
            continue;
        };
        let Some(p1) = decode_rgba_texel(slice1, off, dst_kind) else {
            out[off..off + bpp].copy_from_slice(&slice0[off..off + bpp]);
            continue;
        };
        let mut blended = [0.0f32; 4];
        for c in 0..4 {
            blended[c] = p0[c] + (p1[c] - p0[c]) * tz;
        }
        encode_rgba_texel(&mut out, off, dst_kind, blended);
    }
    Ok(out)
}

/// Perform nearest-neighbor or bilinear pixel blit for one [`ImageBlitRegion`], clamping bounds
/// to source and destination dimensions and using checked 64-bit arithmetic.
pub(crate) fn execute_blit_region_pixels(
    src_pixels: &[u8],
    sw: u32,
    sh: u32,
    dw_img: u32,
    dh_img: u32,
    bpp: usize,
    reg: &ImageBlitRegion,
) -> Result<Option<(u32, u32, u32, u32, Vec<u8>)>, String> {
    execute_blit_region_pixels_filtered(
        src_pixels,
        sw,
        sh,
        dw_img,
        dh_img,
        bpp,
        reg,
        None,
        None,
        0,
    )
}

fn srgb_to_linear_u8(v: u8) -> f32 {
    let s = f32::from(v) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb_u8(l: f32) -> u8 {
    let l = l.clamp(0.0, 1.0);
    let s = if l <= 0.0031308 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let frac = u32::from(bits & 0x3ff);
    let out_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut e = 127u32 - 14;
            let mut m = frac;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x3ff) << 13)
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (frac << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (frac << 13)
    };
    f32::from_bits(out_bits)
}

fn f32_to_f16_bits(val: f32) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x007f_ffff;
    if exp == 255 {
        if frac == 0 {
            return sign | 0x7c00;
        }
        return sign | 0x7e00 | ((frac >> 13) as u16).max(1);
    }
    let new_exp = exp - 127 + 15;
    if new_exp >= 31 {
        return sign | 0x7c00;
    }
    if new_exp <= 0 {
        if new_exp < -10 {
            return sign;
        }
        let m = frac | 0x0080_0000;
        let shift = 14 - new_exp;
        return sign | ((m >> shift) as u16);
    }
    sign | ((new_exp as u16) << 10) | ((frac >> 13) as u16)
}

fn uf11_bits_to_f32(bits: u32) -> f32 {
    let exp = (bits >> 6) & 0x1f;
    let mant = bits & 0x3f;
    if exp == 0 {
        if mant == 0 {
            return 0.0;
        }
        return (mant as f32 / 64.0) * (2.0f32).powi(-14);
    }
    if exp == 31 {
        return if mant == 0 { f32::INFINITY } else { f32::NAN };
    }
    (1.0 + mant as f32 / 64.0) * (2.0f32).powi(exp as i32 - 15)
}

fn uf10_bits_to_f32(bits: u32) -> f32 {
    let exp = (bits >> 5) & 0x1f;
    let mant = bits & 0x1f;
    if exp == 0 {
        if mant == 0 {
            return 0.0;
        }
        return (mant as f32 / 32.0) * (2.0f32).powi(-14);
    }
    if exp == 31 {
        return if mant == 0 { f32::INFINITY } else { f32::NAN };
    }
    (1.0 + mant as f32 / 32.0) * (2.0f32).powi(exp as i32 - 15)
}

fn f32_to_uf11_bits(v: f32) -> u32 {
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

fn f32_to_uf10_bits(v: f32) -> u32 {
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

fn decode_rgba_texel(src: &[u8], off: usize, kind: DirectImageKind) -> Option<[f32; 4]> {
    let snorm8 = |b: u8| -> f32 { (b as i8 as f32 / 127.0).clamp(-1.0, 1.0) };
    let unorm16 = |b0: u8, b1: u8| -> f32 { f32::from(u16::from_le_bytes([b0, b1])) / 65_535.0 };
    let snorm16 = |b0: u8, b1: u8| -> f32 {
        (f32::from(i16::from_le_bytes([b0, b1])) / 32_767.0).clamp(-1.0, 1.0)
    };
    match kind {
        DirectImageKind::Color {
            desc_format,
            is_srgb,
            ..
        } => match desc_format {
            CmdImageFormat::R5G6B5Unorm => {
                let v = u16::from_le_bytes([src[off], src[off + 1]]);
                Some([
                    f32::from((v >> 11) & 0x1f) / 31.0,
                    f32::from((v >> 5) & 0x3f) / 63.0,
                    f32::from(v & 0x1f) / 31.0,
                    1.0,
                ])
            }
            CmdImageFormat::R8Unorm => Some([f32::from(src[off]) / 255.0, 0.0, 0.0, 1.0]),
            CmdImageFormat::R8Snorm => Some([snorm8(src[off]), 0.0, 0.0, 1.0]),
            CmdImageFormat::Rg8Unorm => {
                Some([f32::from(src[off]) / 255.0, f32::from(src[off + 1]) / 255.0, 0.0, 1.0])
            }
            CmdImageFormat::Rg8Snorm => {
                Some([snorm8(src[off]), snorm8(src[off + 1]), 0.0, 1.0])
            }
            CmdImageFormat::Rgba8Unorm | CmdImageFormat::Rgba8Srgb => {
                if is_srgb {
                    Some([
                        srgb_to_linear_u8(src[off]),
                        srgb_to_linear_u8(src[off + 1]),
                        srgb_to_linear_u8(src[off + 2]),
                        f32::from(src[off + 3]) / 255.0,
                    ])
                } else {
                    Some([
                        f32::from(src[off]) / 255.0,
                        f32::from(src[off + 1]) / 255.0,
                        f32::from(src[off + 2]) / 255.0,
                        f32::from(src[off + 3]) / 255.0,
                    ])
                }
            }
            CmdImageFormat::Rgba8Snorm => Some([
                snorm8(src[off]),
                snorm8(src[off + 1]),
                snorm8(src[off + 2]),
                snorm8(src[off + 3]),
            ]),
            CmdImageFormat::Bgra8Unorm | CmdImageFormat::Bgra8Srgb => {
                if is_srgb {
                    Some([
                        srgb_to_linear_u8(src[off + 2]),
                        srgb_to_linear_u8(src[off + 1]),
                        srgb_to_linear_u8(src[off]),
                        f32::from(src[off + 3]) / 255.0,
                    ])
                } else {
                    Some([
                        f32::from(src[off + 2]) / 255.0,
                        f32::from(src[off + 1]) / 255.0,
                        f32::from(src[off]) / 255.0,
                        f32::from(src[off + 3]) / 255.0,
                    ])
                }
            }
            CmdImageFormat::Rgb10A2Unorm => {
                let v = u32::from_le_bytes(src[off..off + 4].try_into().ok()?);
                Some([
                    (v & 0x3ff) as f32 / 1023.0,
                    ((v >> 10) & 0x3ff) as f32 / 1023.0,
                    ((v >> 20) & 0x3ff) as f32 / 1023.0,
                    ((v >> 30) & 0x3) as f32 / 3.0,
                ])
            }
            CmdImageFormat::R16Unorm => Some([unorm16(src[off], src[off + 1]), 0.0, 0.0, 1.0]),
            CmdImageFormat::R16Snorm => Some([snorm16(src[off], src[off + 1]), 0.0, 0.0, 1.0]),
            CmdImageFormat::R16Sfloat => Some([
                f16_bits_to_f32(u16::from_le_bytes([src[off], src[off + 1]])),
                0.0,
                0.0,
                1.0,
            ]),
            CmdImageFormat::Rg16Unorm => Some([
                unorm16(src[off], src[off + 1]),
                unorm16(src[off + 2], src[off + 3]),
                0.0,
                1.0,
            ]),
            CmdImageFormat::Rg16Snorm => Some([
                snorm16(src[off], src[off + 1]),
                snorm16(src[off + 2], src[off + 3]),
                0.0,
                1.0,
            ]),
            CmdImageFormat::Rg16Sfloat => Some([
                f16_bits_to_f32(u16::from_le_bytes([src[off], src[off + 1]])),
                f16_bits_to_f32(u16::from_le_bytes([src[off + 2], src[off + 3]])),
                0.0,
                1.0,
            ]),
            CmdImageFormat::Rgba16Unorm => Some([
                unorm16(src[off], src[off + 1]),
                unorm16(src[off + 2], src[off + 3]),
                unorm16(src[off + 4], src[off + 5]),
                unorm16(src[off + 6], src[off + 7]),
            ]),
            CmdImageFormat::Rgba16Snorm => Some([
                snorm16(src[off], src[off + 1]),
                snorm16(src[off + 2], src[off + 3]),
                snorm16(src[off + 4], src[off + 5]),
                snorm16(src[off + 6], src[off + 7]),
            ]),
            CmdImageFormat::Rgba16F => Some([
                f16_bits_to_f32(u16::from_le_bytes([src[off], src[off + 1]])),
                f16_bits_to_f32(u16::from_le_bytes([src[off + 2], src[off + 3]])),
                f16_bits_to_f32(u16::from_le_bytes([src[off + 4], src[off + 5]])),
                f16_bits_to_f32(u16::from_le_bytes([src[off + 6], src[off + 7]])),
            ]),
            CmdImageFormat::Rg32Sfloat => Some([
                f32::from_le_bytes(src[off..off + 4].try_into().ok()?),
                f32::from_le_bytes(src[off + 4..off + 8].try_into().ok()?),
                0.0,
                1.0,
            ]),
            CmdImageFormat::Rgba32F => Some([
                f32::from_le_bytes(src[off..off + 4].try_into().ok()?),
                f32::from_le_bytes(src[off + 4..off + 8].try_into().ok()?),
                f32::from_le_bytes(src[off + 8..off + 12].try_into().ok()?),
                f32::from_le_bytes(src[off + 12..off + 16].try_into().ok()?),
            ]),
            CmdImageFormat::R32Float => {
                let v = f32::from_le_bytes(src[off..off + 4].try_into().ok()?);
                Some([v, 0.0, 0.0, 1.0])
            }
            CmdImageFormat::B10G11R11Ufloat => {
                let v = u32::from_le_bytes(src[off..off + 4].try_into().ok()?);
                Some([
                    uf11_bits_to_f32(v & 0x7ff),
                    uf11_bits_to_f32((v >> 11) & 0x7ff),
                    uf10_bits_to_f32((v >> 22) & 0x3ff),
                    1.0,
                ])
            }
            _ => None,
        },
        DirectImageKind::StorageOnly {
            desc_format: CmdImageFormat::R32Float,
            ..
        } => {
            let v = f32::from_le_bytes(src[off..off + 4].try_into().ok()?);
            Some([v, 0.0, 0.0, 1.0])
        }
        _ => None,
    }
}

fn encode_rgba_texel(dst: &mut [u8], off: usize, kind: DirectImageKind, rgba: [f32; 4]) {
    let enc_snorm8 = |c: f32| -> u8 { (c.clamp(-1.0, 1.0) * 127.0).round() as i8 as u8 };
    let enc_unorm16 = |c: f32| -> [u8; 2] { ((c.clamp(0.0, 1.0) * 65_535.0).round() as u16).to_le_bytes() };
    let enc_snorm16 = |c: f32| -> [u8; 2] { ((c.clamp(-1.0, 1.0) * 32_767.0).round() as i16).to_le_bytes() };
    match kind {
        DirectImageKind::Color {
            desc_format,
            is_srgb,
            ..
        } => match desc_format {
            CmdImageFormat::R5G6B5Unorm => {
                let r = (rgba[0].clamp(0.0, 1.0) * 31.0).round() as u16;
                let g = (rgba[1].clamp(0.0, 1.0) * 63.0).round() as u16;
                let b = (rgba[2].clamp(0.0, 1.0) * 31.0).round() as u16;
                let packed = ((r & 0x1f) << 11) | ((g & 0x3f) << 5) | (b & 0x1f);
                dst[off..off + 2].copy_from_slice(&packed.to_le_bytes());
            }
            CmdImageFormat::R8Unorm => {
                dst[off] = (rgba[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            CmdImageFormat::R8Snorm => {
                dst[off] = enc_snorm8(rgba[0]);
            }
            CmdImageFormat::Rg8Unorm => {
                dst[off] = (rgba[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                dst[off + 1] = (rgba[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
            CmdImageFormat::Rg8Snorm => {
                dst[off] = enc_snorm8(rgba[0]);
                dst[off + 1] = enc_snorm8(rgba[1]);
            }
            CmdImageFormat::Rgba8Unorm | CmdImageFormat::Rgba8Srgb => {
                if is_srgb {
                    dst[off] = linear_to_srgb_u8(rgba[0]);
                    dst[off + 1] = linear_to_srgb_u8(rgba[1]);
                    dst[off + 2] = linear_to_srgb_u8(rgba[2]);
                    dst[off + 3] = (rgba[3].clamp(0.0, 1.0) * 255.0).round() as u8;
                } else {
                    for c in 0..4 {
                        dst[off + c] = (rgba[c].clamp(0.0, 1.0) * 255.0).round() as u8;
                    }
                }
            }
            CmdImageFormat::Rgba8Snorm => {
                for c in 0..4 {
                    dst[off + c] = enc_snorm8(rgba[c]);
                }
            }
            CmdImageFormat::Bgra8Unorm | CmdImageFormat::Bgra8Srgb => {
                if is_srgb {
                    dst[off] = linear_to_srgb_u8(rgba[2]);
                    dst[off + 1] = linear_to_srgb_u8(rgba[1]);
                    dst[off + 2] = linear_to_srgb_u8(rgba[0]);
                    dst[off + 3] = (rgba[3].clamp(0.0, 1.0) * 255.0).round() as u8;
                } else {
                    dst[off] = (rgba[2].clamp(0.0, 1.0) * 255.0).round() as u8;
                    dst[off + 1] = (rgba[1].clamp(0.0, 1.0) * 255.0).round() as u8;
                    dst[off + 2] = (rgba[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                    dst[off + 3] = (rgba[3].clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            CmdImageFormat::Rgb10A2Unorm => {
                let r = (rgba[0].clamp(0.0, 1.0) * 1023.0).round() as u32;
                let g = (rgba[1].clamp(0.0, 1.0) * 1023.0).round() as u32;
                let b = (rgba[2].clamp(0.0, 1.0) * 1023.0).round() as u32;
                let a = (rgba[3].clamp(0.0, 1.0) * 3.0).round() as u32;
                let packed = (r & 0x3ff) | ((g & 0x3ff) << 10) | ((b & 0x3ff) << 20) | ((a & 3) << 30);
                dst[off..off + 4].copy_from_slice(&packed.to_le_bytes());
            }
            CmdImageFormat::R16Unorm => {
                dst[off..off + 2].copy_from_slice(&enc_unorm16(rgba[0]));
            }
            CmdImageFormat::R16Snorm => {
                dst[off..off + 2].copy_from_slice(&enc_snorm16(rgba[0]));
            }
            CmdImageFormat::R16Sfloat => {
                dst[off..off + 2].copy_from_slice(&f32_to_f16_bits(rgba[0]).to_le_bytes());
            }
            CmdImageFormat::Rg16Unorm => {
                dst[off..off + 2].copy_from_slice(&enc_unorm16(rgba[0]));
                dst[off + 2..off + 4].copy_from_slice(&enc_unorm16(rgba[1]));
            }
            CmdImageFormat::Rg16Snorm => {
                dst[off..off + 2].copy_from_slice(&enc_snorm16(rgba[0]));
                dst[off + 2..off + 4].copy_from_slice(&enc_snorm16(rgba[1]));
            }
            CmdImageFormat::Rg16Sfloat => {
                dst[off..off + 2].copy_from_slice(&f32_to_f16_bits(rgba[0]).to_le_bytes());
                dst[off + 2..off + 4].copy_from_slice(&f32_to_f16_bits(rgba[1]).to_le_bytes());
            }
            CmdImageFormat::Rgba16Unorm => {
                for c in 0..4 {
                    dst[off + c * 2..off + c * 2 + 2].copy_from_slice(&enc_unorm16(rgba[c]));
                }
            }
            CmdImageFormat::Rgba16Snorm => {
                for c in 0..4 {
                    dst[off + c * 2..off + c * 2 + 2].copy_from_slice(&enc_snorm16(rgba[c]));
                }
            }
            CmdImageFormat::Rgba16F => {
                for c in 0..4 {
                    dst[off + c * 2..off + c * 2 + 2]
                        .copy_from_slice(&f32_to_f16_bits(rgba[c]).to_le_bytes());
                }
            }
            CmdImageFormat::Rg32Sfloat => {
                dst[off..off + 4].copy_from_slice(&rgba[0].to_le_bytes());
                dst[off + 4..off + 8].copy_from_slice(&rgba[1].to_le_bytes());
            }
            CmdImageFormat::Rgba32F => {
                for c in 0..4 {
                    dst[off + c * 4..off + c * 4 + 4].copy_from_slice(&rgba[c].to_le_bytes());
                }
            }
            CmdImageFormat::R32Float => {
                dst[off..off + 4].copy_from_slice(&rgba[0].to_le_bytes());
            }
            CmdImageFormat::B10G11R11Ufloat => {
                let packed = f32_to_uf11_bits(rgba[0])
                    | (f32_to_uf11_bits(rgba[1]) << 11)
                    | (f32_to_uf10_bits(rgba[2]) << 22);
                dst[off..off + 4].copy_from_slice(&packed.to_le_bytes());
            }
            _ => {}
        },
        DirectImageKind::StorageOnly {
            desc_format: CmdImageFormat::R32Float,
            ..
        } => {
            dst[off..off + 4].copy_from_slice(&rgba[0].to_le_bytes());
        }
        _ => {}
    }
}

fn supports_rgba_texel(kind: DirectImageKind) -> bool {
    matches!(
        kind,
        DirectImageKind::Color {
            desc_format: CmdImageFormat::R5G6B5Unorm
                | CmdImageFormat::R8Unorm
                | CmdImageFormat::R8Snorm
                | CmdImageFormat::Rg8Unorm
                | CmdImageFormat::Rg8Snorm
                | CmdImageFormat::Rgba8Unorm
                | CmdImageFormat::Rgba8Snorm
                | CmdImageFormat::Rgba8Srgb
                | CmdImageFormat::Bgra8Unorm
                | CmdImageFormat::Bgra8Srgb
                | CmdImageFormat::Rgb10A2Unorm
                | CmdImageFormat::R16Unorm
                | CmdImageFormat::R16Snorm
                | CmdImageFormat::R16Sfloat
                | CmdImageFormat::Rg16Unorm
                | CmdImageFormat::Rg16Snorm
                | CmdImageFormat::Rg16Sfloat
                | CmdImageFormat::Rgba16Unorm
                | CmdImageFormat::Rgba16Snorm
                | CmdImageFormat::Rgba16F
                | CmdImageFormat::Rg32Sfloat
                | CmdImageFormat::Rgba32F
                | CmdImageFormat::R32Float
                | CmdImageFormat::B10G11R11Ufloat,
            ..
        } | DirectImageKind::StorageOnly {
            desc_format: CmdImageFormat::R32Float,
            ..
        }
    )
}

/// An integer colour format's texel: channels, bytes per channel, signed.
fn int_texel_layout(kind: DirectImageKind) -> Option<(usize, usize, bool)> {
    let DirectImageKind::Color { desc_format, .. } = kind else {
        return None;
    };
    use CmdImageFormat as F;
    Some(match desc_format {
        F::R8Uint => (1, 1, false),
        F::R8Sint => (1, 1, true),
        F::Rg8Uint => (2, 1, false),
        F::Rg8Sint => (2, 1, true),
        F::Rgba8Uint => (4, 1, false),
        F::Rgba8Sint => (4, 1, true),
        F::R16Uint => (1, 2, false),
        F::R16Sint => (1, 2, true),
        F::Rg16Uint => (2, 2, false),
        F::Rg16Sint => (2, 2, true),
        F::Rgba16Uint => (4, 2, false),
        F::Rgba16Sint => (4, 2, true),
        F::R32Uint => (1, 4, false),
        F::R32Sint => (1, 4, true),
        F::Rg32Uint => (2, 4, false),
        F::Rg32Sint => (2, 4, true),
        F::Rgba32Uint => (4, 4, false),
        F::Rgba32Sint => (4, 4, true),
        _ => return None,
    })
}

fn decode_int_texel(src: &[u8], off: usize, (n, w, signed): (usize, usize, bool)) -> Option<[i64; 4]> {
    let mut out = [0, 0, 0, 1];
    for (c, o) in out.iter_mut().enumerate().take(n) {
        let b = src.get(off + c * w..off + (c + 1) * w)?;
        *o = match (w, signed) {
            (1, false) => i64::from(b[0]),
            (1, true) => i64::from(b[0] as i8),
            (2, false) => i64::from(u16::from_le_bytes([b[0], b[1]])),
            (2, true) => i64::from(i16::from_le_bytes([b[0], b[1]])),
            (_, false) => i64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            (_, true) => i64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        };
    }
    Some(out)
}

/// Each channel clamped to the destination's range (a narrowing blit
/// saturates rather than wraps).
fn encode_int_texel(dst: &mut [u8], off: usize, (n, w, signed): (usize, usize, bool), v: [i64; 4]) {
    for (c, &x) in v.iter().enumerate().take(n) {
        let bits = 8 * w as u32;
        let (lo, hi) = if signed {
            (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1)
        } else {
            (0, (1i64 << bits) - 1)
        };
        let le = (x.clamp(lo, hi) as u64).to_le_bytes();
        if let Some(d) = dst.get_mut(off + c * w..off + (c + 1) * w) {
            d.copy_from_slice(&le[..w]);
        }
    }
}

/// How a blit carries texels from one format to another: byte for byte
/// (one format), through RGBA floats (normalized and float formats), or
/// through integers (integer formats of one signedness). `Err` for a pair
/// Vulkan forbids (integer with non-integer, or a depth/stencil or
/// block-compressed format with any other).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlitConversion {
    Raw,
    Float,
    Int,
}

pub(crate) fn blit_conversion(src: DirectImageKind, dst: DirectImageKind) -> Result<BlitConversion, String> {
    if src == dst {
        return Ok(BlitConversion::Raw);
    }
    if supports_rgba_texel(src) && supports_rgba_texel(dst) {
        return Ok(BlitConversion::Float);
    }
    match (int_texel_layout(src), int_texel_layout(dst)) {
        (Some(a), Some(b)) if a.2 == b.2 => Ok(BlitConversion::Int),
        _ => Err(format!("Blit between {src:?} and {dst:?} is not a pair Vulkan allows")),
    }
}

pub(crate) use aqueduct_gpu::blit::BLIT_TEXEL_BUDGET;

/// Charge `src_reads` whole `sw`x`sh` source reads and `dst_slices` slices
/// of `reg`'s destination rectangle (clipped to `dw_img`x`dh_img`) to
/// `used`; fail past [`BLIT_TEXEL_BUDGET`] (the Vulkan driver refuses such a
/// command buffer at `vkEndCommandBuffer`; this is the backstop).
#[allow(clippy::too_many_arguments)]
pub(crate) fn charge_blit_budget(
    used: &mut u64,
    sw: u32,
    sh: u32,
    src_reads: u64,
    reg: &ImageBlitRegion,
    dw_img: u32,
    dh_img: u32,
    dst_slices: u64,
    filter: u32,
) -> Result<(), String> {
    use aqueduct_gpu::blit::{blit_clipped_span, blit_texel_cost};
    let dst = blit_clipped_span(reg.dst_bounds[0], reg.dst_bounds[2], dw_img)
        * blit_clipped_span(reg.dst_bounds[1], reg.dst_bounds[3], dh_img);
    *used = used.saturating_add(blit_texel_cost(sw, sh, src_reads, dst, dst_slices, filter == 1));
    if *used > BLIT_TEXEL_BUDGET {
        return Err(format!("Blit work in one submit is over {BLIT_TEXEL_BUDGET} texels"));
    }
    Ok(())
}

/// Blit one region with optional `VK_FILTER_LINEAR` (`filter == 1`) bilinear sampling.
/// `bpp` is the destination's pixel size; the source's comes from `src_kind`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_blit_region_pixels_filtered(
    src_pixels: &[u8],
    sw: u32,
    sh: u32,
    dw_img: u32,
    dh_img: u32,
    bpp: usize,
    reg: &ImageBlitRegion,
    src_kind: Option<DirectImageKind>,
    dst_kind: Option<DirectImageKind>,
    filter: u32,
) -> Result<Option<(u32, u32, u32, u32, Vec<u8>)>, String> {
    let sbpp = src_kind.map_or(bpp, |k| k.bytes_per_pixel() as usize);
    if sw == 0 || sh == 0 || dw_img == 0 || dh_img == 0 || bpp == 0 || sbpp == 0 {
        return Err("Blit zero-sized image or pixel size".into());
    }
    let conv = match (src_kind, dst_kind) {
        (Some(sk), Some(dk)) => blit_conversion(sk, dk)?,
        _ => BlitConversion::Raw,
    };
    if conv == BlitConversion::Raw && sbpp != bpp {
        return Err("Blit of one format with two pixel sizes".into());
    }
    let expected_src = (sw as usize)
        .checked_mul(sh as usize)
        .and_then(|n| n.checked_mul(sbpp))
        .ok_or("Blit src byte size overflow")?;
    if src_pixels.len() < expected_src {
        return Err("Blit src pixel buffer too short".into());
    }
    let dx0 = (reg.dst_bounds[0].min(reg.dst_bounds[2]).max(0) as u32).min(dw_img);
    let dy0 = (reg.dst_bounds[1].min(reg.dst_bounds[3]).max(0) as u32).min(dh_img);
    let dx1 = (reg.dst_bounds[0].max(reg.dst_bounds[2]).max(0) as u32).min(dw_img);
    let dy1 = (reg.dst_bounds[1].max(reg.dst_bounds[3]).max(0) as u32).min(dh_img);
    let dw = dx1.saturating_sub(dx0);
    let dh = dy1.saturating_sub(dy0);
    let dst_x_span = f64::from(reg.dst_bounds[2]) - f64::from(reg.dst_bounds[0]);
    let dst_y_span = f64::from(reg.dst_bounds[3]) - f64::from(reg.dst_bounds[1]);
    let src_x_span = f64::from(reg.src_bounds[2]) - f64::from(reg.src_bounds[0]);
    let src_y_span = f64::from(reg.src_bounds[3]) - f64::from(reg.src_bounds[1]);
    if dw == 0
        || dh == 0
        || dst_x_span == 0.0
        || dst_y_span == 0.0
        || src_x_span == 0.0
        || src_y_span == 0.0
    {
        return Ok(None);
    }
    let dst_bytes = (dw as usize)
        .checked_mul(dh as usize)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or("Blit dst buffer size overflow")?;
    let mut dst_buf = Vec::new();
    dst_buf.try_reserve_exact(dst_bytes).map_err(|_| format!("Blit cannot allocate {dst_bytes} bytes"))?;
    dst_buf.resize(dst_bytes, 0);

    let linear_kinds = if filter == 1 {
        match (src_kind, dst_kind) {
            (Some(sk), Some(dk)) if supports_rgba_texel(sk) && supports_rgba_texel(dk) => {
                Some((sk, dk))
            }
            _ => None,
        }
    } else {
        None
    };

    if let Some((sk, dk)) = linear_kinds {
        let max_sx = f64::from(sw - 1);
        let max_sy = f64::from(sh - 1);
        let sx0_f = f64::from(reg.src_bounds[0]);
        let sy0_f = f64::from(reg.src_bounds[1]);
        let dx0_f = f64::from(reg.dst_bounds[0]);
        let dy0_f = f64::from(reg.dst_bounds[1]);
        for dy in 0..dh {
            let dst_y = f64::from(dy0 + dy) + 0.5;
            let sy_coord = sy0_f + ((dst_y - dy0_f) / dst_y_span) * src_y_span;
            let fy = (sy_coord - 0.5).clamp(0.0, max_sy);
            let y0 = fy.floor() as u32;
            let y1 = (y0 + 1).min(sh - 1);
            let ty = (fy - f64::from(y0)) as f32;
            for dx in 0..dw {
                let dst_x = f64::from(dx0 + dx) + 0.5;
                let sx_coord = sx0_f + ((dst_x - dx0_f) / dst_x_span) * src_x_span;
                let fx = (sx_coord - 0.5).clamp(0.0, max_sx);
                let x0 = fx.floor() as u32;
                let x1 = (x0 + 1).min(sw - 1);
                let tx = (fx - f64::from(x0)) as f32;

                let p00 = decode_rgba_texel(src_pixels, ((y0 as usize) * (sw as usize) + (x0 as usize)) * sbpp, sk).unwrap_or([0.0; 4]);
                let p10 = decode_rgba_texel(src_pixels, ((y0 as usize) * (sw as usize) + (x1 as usize)) * sbpp, sk).unwrap_or([0.0; 4]);
                let p01 = decode_rgba_texel(src_pixels, ((y1 as usize) * (sw as usize) + (x0 as usize)) * sbpp, sk).unwrap_or([0.0; 4]);
                let p11 = decode_rgba_texel(src_pixels, ((y1 as usize) * (sw as usize) + (x1 as usize)) * sbpp, sk).unwrap_or([0.0; 4]);
                let mut out = [0.0f32; 4];
                for c in 0..4 {
                    let top = p00[c] + (p10[c] - p00[c]) * tx;
                    let bot = p01[c] + (p11[c] - p01[c]) * tx;
                    out[c] = top + (bot - top) * ty;
                }
                let d_off = ((dy as usize) * (dw as usize) + (dx as usize)) * bpp;
                encode_rgba_texel(&mut dst_buf, d_off, dk, out);
            }
        }
    } else {
        let max_sx = f64::from(sw - 1);
        let max_sy = f64::from(sh - 1);
        let sx0_f = f64::from(reg.src_bounds[0]);
        let sy0_f = f64::from(reg.src_bounds[1]);
        let dx0_f = f64::from(reg.dst_bounds[0]);
        let dy0_f = f64::from(reg.dst_bounds[1]);
        for dy in 0..dh {
            let dst_y = f64::from(dy0 + dy) + 0.5;
            let sy_coord = sy0_f + ((dst_y - dy0_f) / dst_y_span) * src_y_span;
            let sy = sy_coord.floor().clamp(0.0, max_sy) as u32;
            for dx in 0..dw {
                let dst_x = f64::from(dx0 + dx) + 0.5;
                let sx_coord = sx0_f + ((dst_x - dx0_f) / dst_x_span) * src_x_span;
                let sx = sx_coord.floor().clamp(0.0, max_sx) as u32;
                let s_off = ((sy as usize) * (sw as usize) + (sx as usize)) * sbpp;
                let d_off = ((dy as usize) * (dw as usize) + (dx as usize)) * bpp;
                match (conv, src_kind, dst_kind) {
                    (BlitConversion::Float, Some(sk), Some(dk)) => {
                        let t = decode_rgba_texel(src_pixels, s_off, sk).unwrap_or([0.0; 4]);
                        encode_rgba_texel(&mut dst_buf, d_off, dk, t);
                    }
                    (BlitConversion::Int, Some(sk), Some(dk)) => {
                        let (Some(sl), Some(dl)) = (int_texel_layout(sk), int_texel_layout(dk)) else {
                            return Err("Blit integer layout missing".into());
                        };
                        let t = decode_int_texel(src_pixels, s_off, sl).unwrap_or([0; 4]);
                        encode_int_texel(&mut dst_buf, d_off, dl, t);
                    }
                    _ => dst_buf[d_off..d_off + bpp].copy_from_slice(&src_pixels[s_off..s_off + bpp]),
                }
            }
        }
    }
    Ok(Some((dx0, dy0, dw, dh, dst_buf)))
}

/// Resolve raw query pool backing bytes into `(ready, values, availability)` for
/// `first_query..first_query + query_count`.
pub(crate) fn resolve_query_results(
    query_type: QueryType,
    raw: &[u8],
    written: &[bool],
    first_query: u32,
    query_count: u32,
) -> Result<(bool, Vec<u64>, Vec<u64>), String> {
    let end = first_query
        .checked_add(query_count)
        .ok_or("query range overflow")?;
    if (end as usize) > written.len() {
        return Err("query range exceeds pool query_count".into());
    }
    let slot_bytes = match query_type {
        QueryType::Timestamp
        | QueryType::AccelerationStructureCompactedSize
        | QueryType::AccelerationStructureSerializationSize
        | QueryType::AccelerationStructureSize
        | QueryType::AccelerationStructureSerializationBottomLevelPointers => 8usize,
        QueryType::Occlusion => OCCLUSION_SLOT_BYTES as usize,
    };
    let mut all_ready = true;
    let mut values = Vec::with_capacity(query_count as usize);
    let mut availability = Vec::with_capacity(query_count as usize);
    for q in first_query..end {
        let idx = q as usize;
        let off = idx
            .checked_mul(slot_bytes)
            .ok_or("query slot byte offset overflow")?;
        if !written[idx] {
            all_ready = false;
            values.push(0);
            availability.push(0);
            continue;
        }
        let slice = raw
            .get(off..off + slot_bytes)
            .ok_or("query backing buffer too short")?;
        match query_type {
            QueryType::Timestamp
            | QueryType::AccelerationStructureCompactedSize
            | QueryType::AccelerationStructureSerializationSize
            | QueryType::AccelerationStructureSize
            | QueryType::AccelerationStructureSerializationBottomLevelPointers => {
                let ts = u64::from_le_bytes(
                    slice[..8].try_into().map_err(|_| "timestamp slice error")?,
                );
                values.push(ts);
                availability.push(1);
            }
            QueryType::Occlusion => match sum_occlusion_slot(slice) {
                Some(sum) => {
                    values.push(sum);
                    availability.push(1);
                }
                None => {
                    all_ready = false;
                    values.push(0);
                    availability.push(0);
                }
            },
        }
    }
    Ok((all_ready, values, availability))
}

/// True if a target image is safe for the `execute_graphics_fast` linear RGBA8 path.
pub(crate) fn is_fast_graphics_target(
    kind: DirectImageKind,
    pitch_bytes: u32,
    color_pitch: u32,
    samples: u8,
) -> bool {
    samples == 1 && kind.color_format() == Some(ColorFormat::Rgba8Unorm) && pitch_bytes == color_pitch
}

/// Validate vertex buffer bounds for `Draw` or `DrawIndexed` using [`vertex_fetch::draw_range_for_attrs`].
pub(crate) fn validate_draw_vertex_bounds(
    attrs: &[vertex_fetch::VertexAttribute],
    vb_bindings: &[u32],
    bound_vbs: &HashMap<u32, (u64, u64)>,
    first_vertex: u32,
    vertex_count: u32,
    first_instance: u32,
    instance_count: u32,
    indexed: bool,
    vertex_offset: i32,
) -> Result<(), String> {
    let mut stack_buf = if let Some(&sample) = attrs.first() {
        [sample; 16]
    } else {
        for &b in vb_bindings {
            if !bound_vbs.contains_key(&b) {
                return Err(format!("missing bound vertex buffer for binding {b}"));
            }
        }
        return Ok(());
    };
    for &b in vb_bindings {
        let &(_, vb_rem) = bound_vbs
            .get(&b)
            .ok_or_else(|| format!("missing bound vertex buffer for binding {b}"))?;
        let mut count = 0usize;
        let mut overflow: Option<Vec<vertex_fetch::VertexAttribute>> = None;
        for &a in attrs {
            if a.binding == b {
                if let Some(ref mut v) = overflow {
                    v.push(a);
                } else if count < stack_buf.len() {
                    stack_buf[count] = a;
                    count += 1;
                } else {
                    let mut v = Vec::with_capacity(32);
                    v.extend_from_slice(&stack_buf);
                    v.push(a);
                    overflow = Some(v);
                }
            }
        }
        let binding_attrs: &[vertex_fetch::VertexAttribute] = match overflow.as_deref() {
            Some(v) => v,
            None => &stack_buf[..count],
        };
        let Some(first_attr) = binding_attrs.first() else {
            continue;
        };
        let stride = first_attr.stride;
        let per_instance = first_attr.per_instance;
        if per_instance {
            let divisor = first_attr.divisor;
            let eff_inst_count = if instance_count == 0 {
                0
            } else if divisor == 0 {
                1
            } else {
                (instance_count - 1) / divisor + 1
            };
            vertex_fetch::draw_range_for_attrs(
                stride,
                binding_attrs,
                vb_rem,
                0,
                first_instance,
                eff_inst_count,
            )
            .map_err(|e| format!("instance vertex buffer out of bounds (binding {b}): {e:?}"))?;
        } else if !indexed {
            if instance_count == 0 {
                continue;
            }
            vertex_fetch::draw_range_for_attrs(
                stride,
                binding_attrs,
                vb_rem,
                0,
                first_vertex,
                vertex_count,
            )
            .map_err(|e| format!("vertex buffer out of bounds (binding {b}): {e:?}"))?;
        } else if vertex_count > 0 && instance_count > 0 {
            if stride == 0 {
                vertex_fetch::draw_range_for_attrs(0, binding_attrs, vb_rem, 0, 0, 1)
                    .map_err(|e| format!("indexed vertex buffer attr out of bounds (binding {b}): {e:?}"))?;
            } else if vertex_offset >= 0 {
                vertex_fetch::draw_range_for_attrs(
                    stride,
                    binding_attrs,
                    vb_rem,
                    0,
                    vertex_offset as u32,
                    1,
                )
                .map_err(|e| format!("indexed vertex buffer offset out of bounds (binding {b}): {e:?}"))?;
            }
        }
    }
    Ok(())
}

pub(crate) fn map_wire_index_type(t: WireIndexType) -> IndexType {
    match t {
        WireIndexType::Uint8 => IndexType::U8,
        WireIndexType::Uint16 => IndexType::U16,
        WireIndexType::Uint32 => IndexType::U32,
    }
}

/// Estimate conservative GFX12 BVH8 buffer and scratch sizes.
pub(crate) fn estimate_as_build_sizes(
    req: &AsBuildSizesPayload,
) -> Result<AsBuildSizesResponse, String> {
    if req.geometries.len() > aqueduct_gpu::frame::MAX_AS_BUILD_GEOMETRIES {
        return Err("AS build geometry count exceeds limit".into());
    }
    let total_prims: u64 = req
        .geometries
        .iter()
        .map(|g| u64::from(g.max_primitive_count))
        .sum();
    let max_limit = match req.kind {
        AccelerationStructureKind::TopLevel => MAX_INSTANCES as u64,
        AccelerationStructureKind::BottomLevel | AccelerationStructureKind::Generic => {
            MAX_PRIMITIVES as u64
        }
    };
    if total_prims > max_limit {
        return Err(format!(
            "AS primitive count {total_prims} exceeds max {max_limit}"
        ));
    }
    let has_aabb = req.geometries.iter().any(|g| g.geometry_type == 1);
    let leaf_nodes = if req.kind == AccelerationStructureKind::TopLevel || has_aabb {
        total_prims.max(1)
    } else {
        (total_prims.div_ceil(2) + req.geometries.len() as u64).max(1)
    };
    let box_nodes = leaf_nodes.max(1) + 4;
    let as_size = (256u64 + (leaf_nodes + box_nodes) * (NODE_ALIGN_BYTES as u64))
        .next_multiple_of(256)
        .max(4096);
    let scratch = 4096u64;
    Ok(AsBuildSizesResponse {
        acceleration_structure_size: as_size,
        update_scratch_size: scratch,
        build_scratch_size: scratch,
    })
}

/// Parsed `VkAccelerationStructureInstanceKHR` (64 bytes).
#[derive(Debug, Clone, Copy)]
pub(crate) struct DecodedVkInstance {
    pub transform: [[f32; 4]; 3],
    pub custom_index: u32,
    pub mask: u8,
    pub sbt_offset: u32,
    pub flags: u8,
    pub blas_va: u64,
}

/// Decode a 64-byte `VkAccelerationStructureInstanceKHR`.
pub(crate) fn decode_vk_instance(bytes: &[u8]) -> Result<DecodedVkInstance, String> {
    if bytes.len() != 64 {
        return Err(format!("VkAccelerationStructureInstanceKHR len {} != 64", bytes.len()));
    }
    let rf = |o: usize| f32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    let ru = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    let transform = [
        [rf(0), rf(4), rf(8), rf(12)],
        [rf(16), rf(20), rf(24), rf(28)],
        [rf(32), rf(36), rf(40), rf(44)],
    ];
    let custom_and_mask = ru(48);
    let sbt_and_flags = ru(52);
    let blas_va = u64::from_le_bytes([
        bytes[56], bytes[57], bytes[58], bytes[59], bytes[60], bytes[61], bytes[62], bytes[63],
    ]);
    Ok(DecodedVkInstance {
        transform,
        custom_index: custom_and_mask & 0x00ff_ffff,
        mask: (custom_and_mask >> 24) as u8,
        sbt_offset: sbt_and_flags & 0x00ff_ffff,
        flags: (sbt_and_flags >> 24) as u8,
        blas_va,
    })
}

/// Resident BLAS summary needed when building a TLAS referencing it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlasLookupInfo {
    pub va: u64,
    pub root_node_ptr: u32,
    pub aabb_min: [f32; 3],
    pub aabb_max: [f32; 3],
}

fn transform_point(m: &[[f32; 4]; 3], p: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2] + m[0][3],
        m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2] + m[1][3],
        m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2] + m[2][3],
    ]
}

#[derive(Clone, Copy)]
enum BlasVertexFormat {
    R32G32Sfloat,
    R32G32B32Sfloat,
    R32G32B32A32Sfloat,
    R16G16Sfloat,
    R16G16B16A16Sfloat,
    R16G16Snorm,
    R16G16B16A16Snorm,
}

impl BlasVertexFormat {
    fn from_vk(vk_fmt: u32) -> Result<Self, String> {
        match vk_fmt {
            103 => Ok(Self::R32G32Sfloat),
            106 => Ok(Self::R32G32B32Sfloat),
            109 => Ok(Self::R32G32B32A32Sfloat),
            83 => Ok(Self::R16G16Sfloat),
            97 => Ok(Self::R16G16B16A16Sfloat),
            78 => Ok(Self::R16G16Snorm),
            92 => Ok(Self::R16G16B16A16Snorm),
            other => Err(format!("unsupported BLAS vertex VkFormat {other}")),
        }
    }

    fn layout(self) -> (u64, u64, u64) {
        match self {
            Self::R32G32Sfloat => (8, 8, 4),
            Self::R32G32B32Sfloat | Self::R32G32B32A32Sfloat => (12, 12, 4),
            Self::R16G16Sfloat | Self::R16G16Snorm => (4, 4, 2),
            Self::R16G16B16A16Sfloat | Self::R16G16B16A16Snorm => (6, 8, 2),
        }
    }

    fn read_at(self, slice: &[u8], off: usize) -> Result<[f32; 3], String> {
        let (read_bytes, _, _) = self.layout();
        if off.checked_add(read_bytes as usize).is_none_or(|e| e > slice.len()) {
            return Err("vertex read out of bounds".into());
        }
        let rf = |o: usize| f32::from_le_bytes([slice[o], slice[o + 1], slice[o + 2], slice[o + 3]]);
        let ru16 = |o: usize| u16::from_le_bytes([slice[o], slice[o + 1]]);
        let rh = |o: usize| crate::tier2_backend::half_to_f32(ru16(o));
        let rsn = |o: usize| ((ru16(o) as i16) as f32 / 32767.0).max(-1.0);
        Ok(match self {
            Self::R32G32Sfloat => [rf(off), rf(off + 4), 0.0],
            Self::R32G32B32Sfloat | Self::R32G32B32A32Sfloat => [rf(off), rf(off + 4), rf(off + 8)],
            Self::R16G16Sfloat => [rh(off), rh(off + 2), 0.0],
            Self::R16G16B16A16Sfloat => [rh(off), rh(off + 2), rh(off + 4)],
            Self::R16G16Snorm => [rsn(off), rsn(off + 2), 0.0],
            Self::R16G16B16A16Snorm => [rsn(off), rsn(off + 2), rsn(off + 4)],
        })
    }
}

fn read_f32x3_at(slice: &[u8], off: usize) -> Result<[f32; 3], String> {
    if off.checked_add(12).is_none_or(|e| e > slice.len()) {
        return Err("vertex read out of bounds".into());
    }
    let rf = |o: usize| {
        f32::from_le_bytes([slice[o], slice[o + 1], slice[o + 2], slice[o + 3]])
    };
    Ok([rf(off), rf(off + 4), rf(off + 8)])
}

fn validate_as_entry_kind(
    entry: &BuildAsEntry,
    expected_kind: AccelerationStructureKind,
) -> Result<bool, String> {
    if entry.geometries.len() != entry.ranges.len() {
        return Err("BuildAsEntry geometries/ranges length mismatch".into());
    }
    match (expected_kind, entry.as_kind) {
        (AccelerationStructureKind::TopLevel, x)
            if x == AccelerationStructureKind::TopLevel as u32 =>
        {
            Ok(true)
        }
        (AccelerationStructureKind::BottomLevel, x)
            if x == AccelerationStructureKind::BottomLevel as u32 =>
        {
            Ok(false)
        }
        (AccelerationStructureKind::Generic, x)
            if x == AccelerationStructureKind::TopLevel as u32 =>
        {
            Ok(true)
        }
        (AccelerationStructureKind::Generic, x)
            if x == AccelerationStructureKind::BottomLevel as u32 =>
        {
            Ok(false)
        }
        _ => Err(format!(
            "BuildAsEntry as_kind {} mismatches target AS kind {:?}",
            entry.as_kind, expected_kind
        )),
    }
}

fn extract_tlas_instances(
    entry: &BuildAsEntry,
    read_va: &mut impl FnMut(u64, u64) -> Result<Vec<u8>, String>,
    lookup_blas: &impl Fn(u64) -> Option<BlasLookupInfo>,
) -> Result<(Vec<InstanceInput>, Vec<AccelStructHeader>), String> {
    let mut instances = Vec::new();
    let mut blas_headers: Vec<AccelStructHeader> = Vec::new();
    let mut global_inst_idx: u32 = 0;
    for (geom, range) in entry.geometries.iter().zip(&entry.ranges) {
        if geom.geometry_type != 2 {
            return Err(format!(
                "TLAS geometry_type {} != 2 (Instances)",
                geom.geometry_type
            ));
        }
        let count = range.primitive_count as usize;
        if instances
            .len()
            .checked_add(count)
            .is_none_or(|n| n > MAX_INSTANCES)
        {
            return Err("TLAS instance count exceeds MAX_INSTANCES".into());
        }
        let base_va = geom
            .data_address
            .checked_add(u64::from(range.primitive_offset))
            .ok_or("TLAS instance data VA overflow")?;
        let array_of_ptrs = geom.stride_or_array_of_pointers != 0;
        for idx in 0..count {
            let inst_id = global_inst_idx;
            global_inst_idx += 1;
            let raw_inst = if array_of_ptrs {
                let ptr_bytes = read_va(
                    base_va
                        .checked_add((idx as u64) * 8)
                        .ok_or("TLAS ptr VA overflow")?,
                    8,
                )?;
                let inst_va = u64::from_le_bytes(ptr_bytes[..8].try_into().unwrap());
                if inst_va == 0 {
                    continue;
                }
                read_va(inst_va, 64)?
            } else {
                read_va(
                    base_va
                        .checked_add((idx as u64) * 64)
                        .ok_or("TLAS instance VA overflow")?,
                    64,
                )?
            };
            let dec = decode_vk_instance(&raw_inst)?;
            // Vulkan §37.3: inactive instances (null BLAS VA or zero mask) are ignored.
            if dec.blas_va == 0 || dec.mask == 0 {
                continue;
            }
            let blas = lookup_blas(dec.blas_va).ok_or_else(|| {
                format!("TLAS instance references unknown BLAS VA {:#x}", dec.blas_va)
            })?;
            if blas.root_node_ptr == INVALID_NODE {
                continue;
            }
            if !blas_headers.iter().any(|h| h.self_va == blas.va) {
                blas_headers.push(AccelStructHeader {
                    kind: RtAccelKind::BottomLevel,
                    root_node_ptr: blas.root_node_ptr,
                    self_va: blas.va,
                    size_bytes: ACCEL_HEADER_BYTES as u64,
                    aabb_min: blas.aabb_min,
                    aabb_max: blas.aabb_max,
                    internal_node_count: 0,
                    leaf_node_count: 0,
                    primitive_count: 0,
                });
            }
            instances.push(InstanceInput {
                object_to_world: dec.transform,
                blas_va: blas.va,
                blas_root_node_ptr: blas.root_node_ptr,
                blas_aabb_min: blas.aabb_min,
                blas_aabb_max: blas.aabb_max,
                instance_custom_index: dec.custom_index,
                instance_id: inst_id,
                mask: dec.mask,
                sbt_offset: dec.sbt_offset,
                flags: dec.flags,
            });
        }
    }
    Ok((instances, blas_headers))
}

fn push_active_tri(
    tris: &mut Vec<(u32, [[f32; 3]; 3])>,
    prim_id: u32,
    mut v0: [f32; 3],
    mut v1: [f32; 3],
    mut v2: [f32; 3],
    xform: &Option<[[f32; 4]; 3]>,
) {
    // Vulkan §37.3: triangles where any vertex has a NaN X coordinate are inactive.
    if v0[0].is_nan() || v1[0].is_nan() || v2[0].is_nan() {
        return;
    }
    if let Some(m) = xform {
        v0 = transform_point(m, v0);
        v1 = transform_point(m, v1);
        v2 = transform_point(m, v2);
    }
    tris.push((prim_id, [v0, v1, v2]));
}

fn extract_blas_geometries(
    entry: &BuildAsEntry,
    read_va: &mut impl FnMut(u64, u64) -> Result<Vec<u8>, String>,
) -> Result<Vec<(u32, Vec<(u32, [[f32; 3]; 3])>, bool)>, String> {
    const VK_INDEX_TYPE_NONE_KHR: u32 = 1_000_165_000;
    const MAX_CONTIGUOUS_VTX_BYTES: u64 = 16 * 1024 * 1024;
    let mut total_prims = 0usize;
    let mut geoms = Vec::with_capacity(entry.geometries.len());
    for (geom_idx, (geom, range)) in entry.geometries.iter().zip(&entry.ranges).enumerate() {
        if geom.geometry_type != 0 {
            return Err(format!(
                "BLAS geometry_type {} != 0 (Triangles)",
                geom.geometry_type
            ));
        }
        let prim_count = range.primitive_count as usize;
        let opaque = (geom.flags & 1) != 0;
        if prim_count == 0 {
            geoms.push((geom_idx as u32, Vec::new(), opaque));
            continue;
        }
        total_prims = total_prims
            .checked_add(prim_count)
            .filter(|&n| n <= MAX_PRIMITIVES)
            .ok_or_else(|| "BLAS triangle count exceeds MAX_PRIMITIVES".to_string())?;
        let vfmt = BlasVertexFormat::from_vk(geom.vertex_format)?;
        let (read_bytes, min_stride, align) = vfmt.layout();
        let stride = geom.stride_or_array_of_pointers.max(min_stride);
        if stride > 4096 || stride % align != 0 {
            return Err(format!("invalid BLAS vertex stride {stride}"));
        }
        let xform: Option<[[f32; 4]; 3]> = if geom.transform_address != 0 {
            let xva = geom
                .transform_address
                .checked_add(u64::from(range.transform_offset))
                .ok_or("BLAS transform VA overflow")?;
            let xb = read_va(xva, 48)?;
            let rf = |o: usize| f32::from_le_bytes([xb[o], xb[o + 1], xb[o + 2], xb[o + 3]]);
            Some([
                [rf(0), rf(4), rf(8), rf(12)],
                [rf(16), rf(20), rf(24), rf(28)],
                [rf(32), rf(36), rf(40), rf(44)],
            ])
        } else {
            None
        };

        let indexed = match geom.index_type {
            0 | 1 => {
                if geom.index_address == 0 {
                    return Err("BLAS indexed geometry missing index_address".into());
                }
                true
            }
            u32::MAX | VK_INDEX_TYPE_NONE_KHR => false,
            other => {
                return Err(format!("unsupported BLAS index_type {other}"));
            }
        };
        let idx_count = prim_count
            .checked_mul(3)
            .ok_or("BLAS triangle index count overflow")?;
        let mut tris = Vec::with_capacity(prim_count);
        if indexed {
            let mut indices = Vec::with_capacity(idx_count);
            let elem_bytes = if geom.index_type == 0 { 2u64 } else { 4u64 };
            let idx_bytes_len = u64::try_from(idx_count)
                .ok()
                .and_then(|n| n.checked_mul(elem_bytes))
                .ok_or("BLAS index buffer length overflow")?;
            let idx_va = geom
                .index_address
                .checked_add(u64::from(range.primitive_offset))
                .ok_or("BLAS index VA overflow")?;
            let ib = read_va(idx_va, idx_bytes_len)?;
            if geom.index_type == 0 {
                for c in ib.chunks_exact(2) {
                    let raw_idx = u32::from(u16::from_le_bytes([c[0], c[1]]));
                    let idx = raw_idx
                        .checked_add(range.first_vertex)
                        .ok_or("BLAS vertex index + first_vertex overflow")?;
                    if idx > geom.max_vertex {
                        return Err(format!(
                            "BLAS vertex index {idx} exceeds max_vertex {}",
                            geom.max_vertex
                        ));
                    }
                    indices.push(idx);
                }
            } else {
                for c in ib.chunks_exact(4) {
                    let raw_idx = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                    let idx = raw_idx
                        .checked_add(range.first_vertex)
                        .ok_or("BLAS vertex index + first_vertex overflow")?;
                    if idx > geom.max_vertex {
                        return Err(format!(
                            "BLAS vertex index {idx} exceeds max_vertex {}",
                            geom.max_vertex
                        ));
                    }
                    indices.push(idx);
                }
            }

            let min_idx = indices.iter().copied().min().unwrap_or(0);
            let max_idx = indices.iter().copied().max().unwrap_or(0);
            let vtx_base = geom.data_address;
            let span_count = u64::from(max_idx - min_idx);
            let dense_span_bytes = span_count
                .checked_mul(stride)
                .and_then(|b| b.checked_add(read_bytes));
            let dense_limit = (idx_count as u64).saturating_mul(4).max(64);
            if let Some(span_bytes) =
                dense_span_bytes.filter(|&b| span_count <= dense_limit && b <= MAX_CONTIGUOUS_VTX_BYTES)
            {
                let read_base = vtx_base
                    .checked_add(
                        u64::from(min_idx)
                            .checked_mul(stride)
                            .ok_or("BLAS vtx VA overflow")?,
                    )
                    .ok_or("BLAS vtx VA overflow")?;
                let vb = read_va(read_base, span_bytes)?;
                for p in 0..prim_count {
                    let off0 = ((indices[p * 3] - min_idx) as usize) * (stride as usize);
                    let off1 = ((indices[p * 3 + 1] - min_idx) as usize) * (stride as usize);
                    let off2 = ((indices[p * 3 + 2] - min_idx) as usize) * (stride as usize);
                    let v0 = vfmt.read_at(&vb, off0)?;
                    let v1 = vfmt.read_at(&vb, off1)?;
                    let v2 = vfmt.read_at(&vb, off2)?;
                    push_active_tri(&mut tris, p as u32, v0, v1, v2, &xform);
                }
            } else {
                let mut vtx_cache: HashMap<u32, [f32; 3]> = HashMap::new();
                for &idx in &indices {
                    if let std::collections::hash_map::Entry::Vacant(e) = vtx_cache.entry(idx) {
                        let va = vtx_base
                            .checked_add(
                                u64::from(idx)
                                    .checked_mul(stride)
                                    .ok_or("BLAS vtx VA overflow")?,
                            )
                            .ok_or("BLAS vtx VA overflow")?;
                        let bytes = read_va(va, read_bytes)?;
                        e.insert(vfmt.read_at(&bytes, 0)?);
                    }
                }
                for p in 0..prim_count {
                    let v0 = vtx_cache[&indices[p * 3]];
                    let v1 = vtx_cache[&indices[p * 3 + 1]];
                    let v2 = vtx_cache[&indices[p * 3 + 2]];
                    push_active_tri(&mut tris, p as u32, v0, v1, v2, &xform);
                }
            }
        } else {
            let last_offset_u32 = u32::try_from(idx_count - 1)
                .map_err(|_| "BLAS vertex index overflow")?;
            let max_vtx = range
                .first_vertex
                .checked_add(last_offset_u32)
                .ok_or("BLAS non-indexed vertex index overflow")?;
            if max_vtx > geom.max_vertex {
                return Err(format!(
                    "BLAS vertex index {max_vtx} exceeds max_vertex {}",
                    geom.max_vertex
                ));
            }
            let vtx_base = geom
                .data_address
                .checked_add(u64::from(range.primitive_offset))
                .ok_or("BLAS vertex VA overflow")?;
            let read_base = vtx_base
                .checked_add(
                    u64::from(range.first_vertex)
                        .checked_mul(stride)
                        .ok_or("BLAS vtx VA overflow")?,
                )
                .ok_or("BLAS vtx VA overflow")?;
            let span_bytes = (idx_count as u64 - 1)
                .checked_mul(stride)
                .and_then(|b| b.checked_add(read_bytes))
                .ok_or("BLAS vertex buffer span overflow")?;
            if span_bytes <= MAX_CONTIGUOUS_VTX_BYTES {
                let vb = read_va(read_base, span_bytes)?;
                let stride_us = stride as usize;
                for p in 0..prim_count {
                    let off0 = (p * 3) * stride_us;
                    let off1 = (p * 3 + 1) * stride_us;
                    let off2 = (p * 3 + 2) * stride_us;
                    let v0 = vfmt.read_at(&vb, off0)?;
                    let v1 = vfmt.read_at(&vb, off1)?;
                    let v2 = vfmt.read_at(&vb, off2)?;
                    push_active_tri(&mut tris, p as u32, v0, v1, v2, &xform);
                }
            } else {
                let mut cur_va = read_base;
                for p in 0..prim_count {
                    let b0 = read_va(cur_va, read_bytes)?;
                    let b1 = read_va(cur_va + stride, read_bytes)?;
                    let b2 = read_va(cur_va + 2 * stride, read_bytes)?;
                    cur_va = cur_va.saturating_add(3 * stride);
                    let v0 = vfmt.read_at(&b0, 0)?;
                    let v1 = vfmt.read_at(&b1, 0)?;
                    let v2 = vfmt.read_at(&b2, 0)?;
                    push_active_tri(&mut tris, p as u32, v0, v1, v2, &xform);
                }
            }
        }
        geoms.push((geom_idx as u32, tris, opaque));
    }
    Ok(geoms)
}

fn extract_blas_aabbs(
    entry: &BuildAsEntry,
    read_va: &mut impl FnMut(u64, u64) -> Result<Vec<u8>, String>,
) -> Result<Vec<AabbInput>, String> {
    const MAX_CONTIGUOUS_AABB_BYTES: u64 = 16 * 1024 * 1024;
    let mut total_prims = 0usize;
    let mut aabbs = Vec::new();
    for (geom_idx, (geom, range)) in entry.geometries.iter().zip(&entry.ranges).enumerate() {
        if geom.geometry_type != 1 {
            return Err(format!(
                "BLAS geometry_type {} != 1 (AABBs)",
                geom.geometry_type
            ));
        }
        let prim_count = range.primitive_count as usize;
        let opaque = (geom.flags & 1) != 0;
        if prim_count == 0 {
            continue;
        }
        total_prims = total_prims
            .checked_add(prim_count)
            .filter(|&n| n <= MAX_PRIMITIVES)
            .ok_or_else(|| "BLAS AABB count exceeds MAX_PRIMITIVES".to_string())?;
        if geom.data_address == 0 {
            return Err("BLAS AABB geometry missing data_address".into());
        }
        let stride = if geom.stride_or_array_of_pointers == 0 {
            24
        } else {
            geom.stride_or_array_of_pointers
        };
        if stride < 24 || stride > 4096 || stride % 8 != 0 {
            return Err(format!("invalid BLAS AABB stride {stride}"));
        }
        let base_va = geom
            .data_address
            .checked_add(u64::from(range.primitive_offset))
            .ok_or("BLAS AABB VA overflow")?;
        let span_bytes = if prim_count == 1 {
            24
        } else {
            (prim_count as u64 - 1)
                .checked_mul(stride)
                .and_then(|b| b.checked_add(24))
                .ok_or("BLAS AABB buffer span overflow")?
        };
        if span_bytes > MAX_CONTIGUOUS_AABB_BYTES {
            return Err("BLAS AABB buffer span exceeds 16 MiB".into());
        }
        let buf = read_va(base_va, span_bytes)?;
        let stride_us = stride as usize;
        for p in 0..prim_count {
            let off = p * stride_us;
            let min = read_f32x3_at(&buf, off)?;
            let max = read_f32x3_at(&buf, off + 12)?;
            if !min[0].is_finite() {
                // Vulkan spec: inactive AABB when minX is NaN (non-finite).
                continue;
            }
            for axis in 0..3 {
                if !min[axis].is_finite() || !max[axis].is_finite() || min[axis] > max[axis] {
                    return Err(format!("invalid BLAS AABB[{geom_idx}:{p}] bounds"));
                }
            }
            aabbs.push(AabbInput {
                min,
                max,
                geom_id: geom_idx as u32,
                prim_id: p as u32,
                opaque,
            });
        }
    }
    Ok(aabbs)
}

/// Retarget [`AccelStructHeader::self_va`] inside a BVH8 byte buffer.
pub(crate) fn retarget_bvh_header_va(
    bvh_bytes: &mut [u8],
    new_va: u64,
) -> Result<AccelStructHeader, String> {
    if (new_va & 0xff) != 0 || bvh_bytes.len() < ACCEL_HEADER_BYTES {
        return Err("retarget_bvh_header_va requires 256B-aligned VA and >= 128B BVH".into());
    }
    let mut hdr = AccelStructHeader::from_bytes(bvh_bytes)
        .map_err(|e| format!("AS header parse failed: {e}"))?;
    if hdr.self_va != new_va {
        hdr.self_va = new_va;
        bvh_bytes[..ACCEL_HEADER_BYTES].copy_from_slice(&hdr.to_bytes());
    }
    Ok(hdr)
}

/// Byte header length of a serialized Vulkan acceleration structure (`SerialStorage::AccelerationStructureHeader`).
pub(crate) const AS_SERIALIZED_HEADER_BYTES: usize = 56;
/// Driver UUID written into serialized acceleration structures (matching `atrium-vk-icd` `driver_uuid` seed).
const AS_SERIALIZED_DRIVER_UUID: [u8; 16] = [
    0x61, 0x74, 0x72, 0x69, 0x75, 0x6d, 0x2d, 0x76,
    0x6b, 0x2d, 0x64, 0x72, 0x76, 0x30, 0x31, 0x33,
];
/// Compatibility UUID written into serialized acceleration structures (`vkGetDeviceAccelerationStructureCompatibilityKHR`).
const AS_SERIALIZED_COMPAT_UUID: [u8; 16] = *b"ATRIUM-BVH8-V001";

/// Serialized byte size for an AS with `bvh_size` device bytes and `blas_count` BLAS pointers.
pub(crate) fn serialized_as_byte_size(bvh_size: u64, blas_count: usize) -> u64 {
    let raw = (AS_SERIALIZED_HEADER_BYTES as u64)
        .saturating_add((blas_count as u64).saturating_mul(8))
        .saturating_add(bvh_size);
    raw.next_multiple_of(256).max(256)
}

/// Serialize a BVH8 acceleration structure buffer plus its referenced TLAS BLAS VAs into Vulkan §37.7.1 wire format.
pub(crate) fn serialize_as_bytes(bvh_bytes: &[u8], blas_vas: &[u64]) -> Vec<u8> {
    let total = usize::try_from(serialized_as_byte_size(bvh_bytes.len() as u64, blas_vas.len()))
        .unwrap_or(AS_SERIALIZED_HEADER_BYTES + blas_vas.len() * 8 + bvh_bytes.len());
    let mut out = vec![0u8; total];
    out[0..16].copy_from_slice(&AS_SERIALIZED_DRIVER_UUID);
    out[16..32].copy_from_slice(&AS_SERIALIZED_COMPAT_UUID);
    out[32..40].copy_from_slice(&(total as u64).to_le_bytes());
    out[40..48].copy_from_slice(&(bvh_bytes.len() as u64).to_le_bytes());
    out[48..56].copy_from_slice(&(blas_vas.len() as u64).to_le_bytes());
    let mut cursor = AS_SERIALIZED_HEADER_BYTES;
    for &va in blas_vas {
        out[cursor..cursor + 8].copy_from_slice(&va.to_le_bytes());
        cursor += 8;
    }
    out[cursor..cursor + bvh_bytes.len()].copy_from_slice(bvh_bytes);
    out
}

/// Refit an existing GFX12 BVH8 BLAS or TLAS (`VK_BUILD_ACCELERATION_STRUCTURE_MODE_UPDATE_KHR`),
/// returning the updated header and referenced TLAS BLAS VAs (empty for BLAS).
pub(crate) fn refit_as_from_entry_with_pointers(
    entry: &BuildAsEntry,
    expected_kind: AccelerationStructureKind,
    bvh_bytes: &mut [u8],
    mut read_va: impl FnMut(u64, u64) -> Result<Vec<u8>, String>,
    lookup_blas: impl Fn(u64) -> Option<BlasLookupInfo>,
) -> Result<(AccelStructHeader, Vec<u64>), String> {
    if entry.mode != 1 {
        return Err(format!("refit_as_from_entry requires mode == 1, got {}", entry.mode));
    }
    if entry.src_as_id == 0 {
        return Err("AS Update (refit) requires non-zero src_as_id".into());
    }
    let is_tlas = validate_as_entry_kind(entry, expected_kind)?;
    let blas_vas = if is_tlas {
        let (instances, blas_headers) = extract_tlas_instances(entry, &mut read_va, &lookup_blas)?;
        let vas: Vec<u64> = blas_headers.iter().map(|h| h.self_va).collect();
        refit_tlas(bvh_bytes, &instances, &blas_headers)
            .map_err(|e| format!("refit_tlas failed: {e}"))?;
        vas
    } else {
        let geoms = extract_blas_geometries(entry, &mut read_va)?;
        let stripped: Vec<(u32, Vec<[[f32; 3]; 3]>)> = geoms
            .into_iter()
            .map(|(geom_id, tris, _)| (geom_id, tris.into_iter().map(|(_, t)| t).collect()))
            .collect();
        let inputs: Vec<BlasGeometryInput<'_>> = stripped
            .iter()
            .map(|(geom_id, tris)| BlasGeometryInput {
                geom_id: *geom_id,
                triangles: tris.as_slice(),
            })
            .collect();
        refit_blas_geometries(bvh_bytes, &inputs)
            .map_err(|e| format!("refit_blas_geometries failed: {e}"))?;
        Vec::new()
    };
    let hdr =
        AccelStructHeader::from_bytes(bvh_bytes).map_err(|e| format!("refit header parse failed: {e}"))?;
    Ok((hdr, blas_vas))
}

/// Refit an existing GFX12 BVH8 BLAS or TLAS (`VK_BUILD_ACCELERATION_STRUCTURE_MODE_UPDATE_KHR`),
/// supporting both in-place (`src == dst`) and out-of-place (`src != dst`) updates.
pub(crate) fn refit_as_from_entry(
    entry: &BuildAsEntry,
    expected_kind: AccelerationStructureKind,
    bvh_bytes: &mut [u8],
    read_va: impl FnMut(u64, u64) -> Result<Vec<u8>, String>,
    lookup_blas: impl Fn(u64) -> Option<BlasLookupInfo>,
) -> Result<AccelStructHeader, String> {
    refit_as_from_entry_with_pointers(entry, expected_kind, bvh_bytes, read_va, lookup_blas)
        .map(|(hdr, _)| hdr)
}

/// Build a GFX12 BVH8 BLAS or TLAS and return both the BVH and unique referenced TLAS BLAS VAs.
pub(crate) fn build_as_from_entry_with_pointers(
    entry: &BuildAsEntry,
    expected_kind: AccelerationStructureKind,
    dst_va: u64,
    dst_size: u64,
    mut read_va: impl FnMut(u64, u64) -> Result<Vec<u8>, String>,
    lookup_blas: impl Fn(u64) -> Option<BlasLookupInfo>,
) -> Result<(BuiltBvh, Vec<u64>), String> {
    if dst_va == 0 || (dst_va & 0xff) != 0 || dst_size < ACCEL_HEADER_BYTES as u64 {
        return Err("destination AS address unaligned or too small".into());
    }
    if entry.mode != 0 {
        return Err(format!(
            "unsupported AS build mode {} (use refit_as_from_entry for Update=1)",
            entry.mode
        ));
    }
    let is_tlas = validate_as_entry_kind(entry, expected_kind)?;
    let opts = BuildOptions {
        quality: BuildQuality::HighQualitySah,
        compress_leaves: false,
        base_va: dst_va,
    };
    let (built, blas_vas) = if is_tlas {
        let (instances, blas_headers) = extract_tlas_instances(entry, &mut read_va, &lookup_blas)?;
        let vas: Vec<u64> = blas_headers.iter().map(|h| h.self_va).collect();
        let b = build_tlas(&instances, opts).map_err(|e| format!("build_tlas failed: {e}"))?;
        (b, vas)
    } else {
        let has_tri = entry.geometries.iter().any(|g| g.geometry_type == 0);
        let has_aabb = entry.geometries.iter().any(|g| g.geometry_type == 1);
        if has_tri && has_aabb {
            return Err("mixed Triangle and AABB geometries in one BLAS are unsupported".into());
        }
        let b = if has_aabb {
            let aabbs = extract_blas_aabbs(entry, &mut read_va)?;
            build_blas_aabbs(&aabbs, opts).map_err(|e| format!("build_blas_aabbs failed: {e}"))?
        } else {
            let geoms = extract_blas_geometries(entry, &mut read_va)?;
            let total_tris: usize = geoms.iter().map(|(_, g, _)| g.len()).sum();
            let mut tris = Vec::with_capacity(total_tris);
            for (geom_id, gtris, opaque) in geoms {
                for (prim_id, [v0, v1, v2]) in gtris {
                    tris.push(TriangleInput {
                        v0,
                        v1,
                        v2,
                        geom_id,
                        prim_id,
                        opaque,
                        double_sided: false,
                    });
                }
            }
            build_blas(&tris, opts).map_err(|e| format!("build_blas failed: {e}"))?
        };
        (b, Vec::new())
    };

    if built.bytes.len() as u64 > dst_size {
        return Err(format!(
            "built BVH8 {} bytes exceeds allocated AS buffer {} bytes",
            built.bytes.len(),
            dst_size
        ));
    }
    Ok((built, blas_vas))
}

/// Build a GFX12 BVH8 BLAS or TLAS from [`BuildAsEntry`] using a guest-VA reader.
pub(crate) fn build_as_from_entry(
    entry: &BuildAsEntry,
    expected_kind: AccelerationStructureKind,
    dst_va: u64,
    dst_size: u64,
    read_va: impl FnMut(u64, u64) -> Result<Vec<u8>, String>,
    lookup_blas: impl Fn(u64) -> Option<BlasLookupInfo>,
) -> Result<BuiltBvh, String> {
    build_as_from_entry_with_pointers(entry, expected_kind, dst_va, dst_size, read_va, lookup_blas)
        .map(|(built, _)| built)
}

/// Group classification stored per RT pipeline for SBT handle packing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RtGroupHandleKind {
    RayGen(u32),
    Miss(u32),
    HitGroup(u32),
    Callable(u32),
    Unused,
}

/// Compile a SPIR-V module to GIR, selecting `entry_point` and applying `spec_overrides`.
pub(crate) fn compile_spirv_stage_to_gir(
    spirv: &[u8],
    entry_point: &str,
    spec_overrides: &[(u32, u32)],
) -> Result<Function, String> {
    let mut opts = SpvOptions {
        native_subgroups: true,
        builtin_blocks: true,
        ..SpvOptions::default()
    };
    for &(k, v) in spec_overrides {
        opts.spec_overrides.insert(k, v);
    }
    let module =
        translate_with_options(spirv, &opts).map_err(|e| format!("SPIR-V frontend error: {e:?}"))?;
    let ep_idx = module
        .entry_points
        .iter()
        .position(|e| e.name == entry_point)
        .ok_or_else(|| format!("SPIR-V entry point {entry_point:?} not found"))?;
    let mut func =
        gir_build(&module, ep_idx).map_err(|e| format!("GIR build error: {e:?}"))?;
    gir_optimize(&mut func);
    Ok(func)
}

/// Prepared GIR stages and group table for an RT pipeline (host-testable).
#[derive(Debug, Clone)]
pub(crate) struct PreparedRtPipeline {
    pub raygens: Vec<Function>,
    pub misses: Vec<Function>,
    pub hit_groups_stages: Vec<(Option<Function>, Option<Function>, Option<Function>)>,
    pub callables: Vec<Function>,
    pub group_handles: Vec<RtGroupHandleKind>,
    pub pipeline_ray_flags: u32,
    pub max_ray_recursion_depth: u32,
    pub pipeline_digest: [u8; 32],
    pub robust_buffer_access: bool,
}

impl PreparedRtPipeline {
    /// Parse and validate stages + groups from [`RtPipelineCreatePayload`].
    pub fn from_payload(
        req: &RtPipelineCreatePayload,
        stage_spirvs: &[Vec<u8>],
    ) -> Result<Self, String> {
        if req.stages.len() != stage_spirvs.len() {
            return Err("RT stage count mismatch".into());
        }
        if req.stages.len() > MAX_RT_STAGES || req.groups.len() > MAX_RT_GROUPS {
            return Err("RT stage/group count exceeds limit".into());
        }
        let mut stage_funcs = Vec::with_capacity(req.stages.len());
        for (desc, spv) in req.stages.iter().zip(stage_spirvs) {
            let expected_stage = match desc.stage {
                0 | 0x0100 => Stage::RayGeneration,
                1 | 0x0200 => Stage::AnyHit,
                2 | 0x0400 => Stage::ClosestHit,
                3 | 0x0800 => Stage::Miss,
                4 | 0x1000 => Stage::Intersection,
                5 | 0x2000 => Stage::Callable,
                other => return Err(format!("unknown RT shader stage {other}")),
            };
            let func =
                compile_spirv_stage_to_gir(spv, &desc.entry_point, &desc.spec_overrides)?;
            if func.stage != expected_stage {
                return Err(format!(
                    "RT stage desc declares {:?} ({}), but SPIR-V entry point has stage {:?}",
                    expected_stage, desc.stage, func.stage
                ));
            }
            stage_funcs.push(func);
        }

        let get_stage = |idx: u32, expected: Stage| -> Result<Function, String> {
            let f = stage_funcs
                .get(idx as usize)
                .ok_or_else(|| format!("RT group references invalid stage index {idx}"))?;
            if f.stage != expected {
                return Err(format!(
                    "RT stage {idx} has stage {:?}, expected {expected:?}",
                    f.stage
                ));
            }
            Ok(f.clone())
        };

        let mut raygens = Vec::new();
        let mut misses = Vec::new();
        let mut hit_groups_stages = Vec::new();
        let mut callables = Vec::new();
        let mut group_handles = Vec::with_capacity(req.groups.len());

        for g in &req.groups {
            match g.group_type {
                0 => {
                    // VK_RAY_TRACING_SHADER_GROUP_TYPE_GENERAL_KHR
                    if g.general_shader == u32::MAX {
                        group_handles.push(RtGroupHandleKind::Unused);
                        continue;
                    }
                    let f = stage_funcs
                        .get(g.general_shader as usize)
                        .ok_or_else(|| {
                            format!("RT general group invalid stage {}", g.general_shader)
                        })?
                        .clone();
                    match f.stage {
                        Stage::RayGeneration => {
                            let idx = raygens.len() as u32;
                            raygens.push(f);
                            group_handles.push(RtGroupHandleKind::RayGen(idx));
                        }
                        Stage::Miss => {
                            let idx = misses.len() as u32;
                            misses.push(f);
                            group_handles.push(RtGroupHandleKind::Miss(idx));
                        }
                        Stage::Callable => {
                            let idx = callables.len() as u32;
                            callables.push(f);
                            group_handles.push(RtGroupHandleKind::Callable(idx));
                        }
                        other => {
                            return Err(format!(
                                "RT general shader group has invalid stage {other:?}"
                            ))
                        }
                    }
                }
                1 | 2 => {
                    // TRIANGLES_HIT_GROUP_KHR (1) / PROCEDURAL_HIT_GROUP_KHR (2)
                    let ch = if g.closest_hit_shader != u32::MAX {
                        Some(get_stage(g.closest_hit_shader, Stage::ClosestHit)?)
                    } else {
                        None
                    };
                    let ah = if g.any_hit_shader != u32::MAX {
                        Some(get_stage(g.any_hit_shader, Stage::AnyHit)?)
                    } else {
                        None
                    };
                    let isect = if g.intersection_shader != u32::MAX {
                        Some(get_stage(g.intersection_shader, Stage::Intersection)?)
                    } else {
                        None
                    };
                    let idx = hit_groups_stages.len() as u32;
                    hit_groups_stages.push((ch, ah, isect));
                    group_handles.push(RtGroupHandleKind::HitGroup(idx));
                }
                other => return Err(format!("unknown RT shader group type {other}")),
            }
        }

        if raygens.is_empty() {
            return Err("RT pipeline requires at least one RayGeneration group".into());
        }

        // Map VK_PIPELINE_CREATE_RAY_TRACING_SKIP_{TRIANGLES,AABBS}_BIT_KHR
        // (`0x1000` / `0x2000`) to SPIR-V `RayFlagsSkip{Triangles,AABBs}KHR` (`0x100` / `0x200`).
        const VK_PIPELINE_RT_SKIP_TRIANGLES_BIT_KHR: u32 = 0x0000_1000;
        const VK_PIPELINE_RT_SKIP_AABBS_BIT_KHR: u32 = 0x0000_2000;
        let mut pipeline_ray_flags = 0u32;
        if (req.flags & VK_PIPELINE_RT_SKIP_TRIANGLES_BIT_KHR) != 0 {
            pipeline_ray_flags |= 0x100;
        }
        if (req.flags & VK_PIPELINE_RT_SKIP_AABBS_BIT_KHR) != 0 {
            pipeline_ray_flags |= 0x200;
        }

        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(&pipeline_ray_flags.to_le_bytes());
        h.update(&req.max_ray_recursion_depth.to_le_bytes());
        for (desc, spv) in req.stages.iter().zip(stage_spirvs) {
            h.update(&desc.stage.to_le_bytes());
            h.update(&(desc.entry_point.len() as u32).to_le_bytes());
            h.update(desc.entry_point.as_bytes());
            for &(k, v) in &desc.spec_overrides {
                h.update(&k.to_le_bytes());
                h.update(&v.to_le_bytes());
            }
            h.update(&(spv.len() as u64).to_le_bytes());
            h.update(spv);
        }
        for g in &req.groups {
            h.update(&g.group_type.to_le_bytes());
            h.update(&g.general_shader.to_le_bytes());
            h.update(&g.closest_hit_shader.to_le_bytes());
            h.update(&g.any_hit_shader.to_le_bytes());
            h.update(&g.intersection_shader.to_le_bytes());
        }
        h.update(&[u8::from(req.robust_buffer_access)]);
        let pipeline_digest: [u8; 32] = h.finalize().into();

        Ok(Self {
            raygens,
            misses,
            hit_groups_stages,
            callables,
            group_handles,
            pipeline_ray_flags,
            max_ray_recursion_depth: req.max_ray_recursion_depth,
            pipeline_digest,
            robust_buffer_access: req.robust_buffer_access,
        })
    }

    /// Compile an uber-kernel for `raygen_idx` and `sbt` configuration,
    /// optionally enforcing runtime `sbt_buffer` byte bounds.
    pub fn compile_variant_with_bounds(
        &self,
        raygen_idx: usize,
        sbt: RtSbtConfig,
        sbt_buffer_bytes: Option<u32>,
    ) -> Result<Binary, String> {
        self.compile_variant_with_local_size(raygen_idx, sbt, sbt_buffer_bytes, [1, 1, 1])
    }

    /// Compile an uber-kernel for `raygen_idx`, `sbt`, `sbt_buffer` bounds, and
    /// explicit compute workgroup `local_size`.
    pub fn compile_variant_with_local_size(
        &self,
        raygen_idx: usize,
        mut sbt: RtSbtConfig,
        sbt_buffer_bytes: Option<u32>,
        local_size: [u32; 3],
    ) -> Result<Binary, String> {
        sbt.pipeline_ray_flags |= self.pipeline_ray_flags;
        if sbt.max_ray_recursion_depth.is_none() {
            sbt.max_ray_recursion_depth = Some(self.max_ray_recursion_depth);
        }
        let want_fast_rt = rt_fast_traversal_enabled();
        let want_w23 = rt_wave23_opt_enabled();
        let want_w24 = rt_wave24_opt_enabled();
        let want_w27 = rt_wave27_multibounce_opt_enabled();
        let want_w31_spill = rt_wave31_bvh_spill_enabled();
        let ls = [local_size[0].max(1), local_size[1].max(1), local_size[2].max(1)];
        let mut var_bytes = Vec::with_capacity(60);
        var_bytes.extend_from_slice(&(raygen_idx as u32).to_le_bytes());
        var_bytes.extend_from_slice(&sbt_buffer_bytes.unwrap_or(u32::MAX).to_le_bytes());
        if let Some((s, b)) = sbt.sbt_buffer {
            var_bytes.push(1);
            var_bytes.extend_from_slice(&s.to_le_bytes());
            var_bytes.extend_from_slice(&b.to_le_bytes());
        } else {
            var_bytes.push(0);
        }
        var_bytes.extend_from_slice(&sbt.miss_offset.to_le_bytes());
        var_bytes.extend_from_slice(&sbt.miss_stride.to_le_bytes());
        var_bytes.extend_from_slice(&sbt.hit_offset.to_le_bytes());
        var_bytes.extend_from_slice(&sbt.hit_stride.to_le_bytes());
        var_bytes.extend_from_slice(&sbt.callable_offset.to_le_bytes());
        var_bytes.extend_from_slice(&sbt.callable_stride.to_le_bytes());
        var_bytes.extend_from_slice(&ls[0].to_le_bytes());
        var_bytes.extend_from_slice(&ls[1].to_le_bytes());
        var_bytes.extend_from_slice(&ls[2].to_le_bytes());
        var_bytes.push(u8::from(want_fast_rt));
        var_bytes.push(u8::from(want_w23));
        var_bytes.push(u8::from(want_w24));
        var_bytes.push(u8::from(want_w27));
        var_bytes.push(u8::from(want_w31_spill));
        var_bytes.push(u8::from(self.robust_buffer_access));
        let key = super::isa_cache::compute_cache_key(
            b"rt-uber-v8",
            &[&self.pipeline_digest, &var_bytes],
        );
        if let Some(hit) = super::isa_cache::lookup(&key) {
            return Ok(hit.binary);
        }

        let rg = self
            .raygens
            .get(raygen_idx)
            .ok_or_else(|| format!("RayGen index {raygen_idx} out of bounds"))?;
        let miss_refs: Vec<&Function> = self.misses.iter().collect();
        let hit_refs: Vec<RtHitGroup<'_>> = self
            .hit_groups_stages
            .iter()
            .map(|(ch, ah, isect)| RtHitGroup {
                closest_hit: ch.as_ref(),
                any_hit: ah.as_ref(),
                intersection: isect.as_ref(),
            })
            .collect();
        let call_refs: Vec<&Function> = self.callables.iter().collect();
        let bin = compile_rt_uber_kernel_with_local_size(
            &RtPipelineDesc {
                raygen: rg,
                miss: &miss_refs,
                hit_groups: &hit_refs,
                callables: &call_refs,
                sbt,
            },
            &CompilerOptions {
                rt_fast_traversal: want_fast_rt,
                rt_wave23_opt: want_w23,
                rt_wave24_opt: want_w24,
                rt_wave27_opt: want_w27,
                rt_wave31_bvh_spill: want_w31_spill,
                robust_buffer_access: self.robust_buffer_access,
                ..CompilerOptions::default()
            },
            sbt_buffer_bytes,
            Some(ls),
        )
        .map_err(|e| format!("RDNA4 RT uber compiler error: {e:?}"))?;
        super::isa_cache::store(key, &bin, 0, 0, false);
        Ok(bin)
    }

    /// Compile an uber-kernel for `raygen_idx` and `sbt` configuration.
    pub fn compile_variant(
        &self,
        raygen_idx: usize,
        sbt: RtSbtConfig,
    ) -> Result<Binary, String> {
        self.compile_variant_with_bounds(raygen_idx, sbt, None)
    }
}

/// Pack 32-byte SBT shader group handles for `first_group..first_group+group_count`.
///
/// The first `u32` of each handle carries the local stage/group index so the
/// compiled RT uber-kernel can dispatch directly from SBT buffer reads.
pub(crate) fn pack_rt_handles(
    pipeline_raw: u32,
    groups: &[RtGroupHandleKind],
    first_group: u32,
    group_count: u32,
) -> Result<(Vec<u8>, u32), String> {
    let end = first_group
        .checked_add(group_count)
        .ok_or("RT handle range overflow")?;
    if end as usize > groups.len() {
        return Err(format!(
            "RT shader group handle range {first_group}..{end} exceeds {} groups",
            groups.len()
        ));
    }
    let hs = RT_HANDLE_SIZE as usize;
    let mut out = vec![0u8; (group_count as usize) * hs];
    for i in 0..group_count as usize {
        let g_idx = (first_group as usize) + i;
        let local_id = match groups[g_idx] {
            RtGroupHandleKind::RayGen(id)
            | RtGroupHandleKind::Miss(id)
            | RtGroupHandleKind::HitGroup(id)
            | RtGroupHandleKind::Callable(id) => id,
            RtGroupHandleKind::Unused => u32::MAX,
        };
        let dst = &mut out[i * hs..(i + 1) * hs];
        dst[0..4].copy_from_slice(&local_id.to_le_bytes());
        dst[4..8].copy_from_slice(&pipeline_raw.to_le_bytes());
        dst[8..12].copy_from_slice(&(g_idx as u32).to_le_bytes());
    }
    Ok((out, RT_HANDLE_SIZE))
}

fn color_formats_resolve_compatible(src: ColorFormat, dst: ColorFormat) -> bool {
    src == dst
        || matches!(
            (src, dst),
            (ColorFormat::Rgba8Unorm, ColorFormat::Rgba8Srgb)
                | (ColorFormat::Rgba8Srgb, ColorFormat::Rgba8Unorm)
                | (ColorFormat::Bgra8Unorm, ColorFormat::Bgra8Srgb)
                | (ColorFormat::Bgra8Srgb, ColorFormat::Bgra8Unorm)
        )
}

/// Validate a [`ResolveImageCmd`] against resident `src` (4× MSAA) and `dst` (1×) metadata.
pub(crate) fn validate_resolve_image_cmd(
    cmd: &ResolveImageCmd,
    src_kind: DirectImageKind,
    src_samples: u8,
    src_width: u32,
    src_height: u32,
    dst_kind: DirectImageKind,
    dst_samples: u8,
    dst_width: u32,
    dst_height: u32,
) -> Result<(), String> {
    if src_samples != 4 {
        return Err(format!(
            "ResolveImage src image {} must be 4x MSAA (got {src_samples}x)",
            cmd.src_image_id
        ));
    }
    if dst_samples != 1 {
        return Err(format!(
            "ResolveImage dst image {} must be 1x single-sampled (got {dst_samples}x)",
            cmd.dst_image_id
        ));
    }
    let Some(src_fmt) = src_kind.color_format() else {
        return Err(format!(
            "ResolveImage src image {} must have a color format",
            cmd.src_image_id
        ));
    };
    let Some(dst_fmt) = dst_kind.color_format() else {
        return Err(format!(
            "ResolveImage dst image {} must have a color format",
            cmd.dst_image_id
        ));
    };
    if !color_formats_resolve_compatible(src_fmt, dst_fmt) {
        return Err(format!(
            "ResolveImage incompatible color formats {src_fmt:?} -> {dst_fmt:?}"
        ));
    }
    for r in &cmd.regions {
        if r.layer_count != 1 || r.src_layer != 0 || r.dst_layer != 0 {
            return Err("ResolveImage requires layer_count == 1 and src_layer == dst_layer == 0".into());
        }
        if r.width == 0 || r.height == 0 {
            return Err("ResolveImage region width and height must be > 0".into());
        }
        if r.src_x < 0 || r.src_y < 0 || r.dst_x < 0 || r.dst_y < 0 {
            return Err("ResolveImage region offsets must be non-negative".into());
        }
        let sx_end = u64::from(r.src_x as u32)
            .checked_add(u64::from(r.width))
            .ok_or("ResolveImage src x range overflow")?;
        let sy_end = u64::from(r.src_y as u32)
            .checked_add(u64::from(r.height))
            .ok_or("ResolveImage src y range overflow")?;
        let dx_end = u64::from(r.dst_x as u32)
            .checked_add(u64::from(r.width))
            .ok_or("ResolveImage dst x range overflow")?;
        let dy_end = u64::from(r.dst_y as u32)
            .checked_add(u64::from(r.height))
            .ok_or("ResolveImage dst y range overflow")?;
        if sx_end > u64::from(src_width) || sy_end > u64::from(src_height) {
            return Err("ResolveImage src region out of bounds".into());
        }
        if dx_end > u64::from(dst_width) || dy_end > u64::from(dst_height) {
            return Err("ResolveImage dst region out of bounds".into());
        }
    }
    Ok(())
}

/// Build the built-in GFX12 4× MSAA -> 1× color resolve compute shader SPIR-V.
///
/// Bindings:
/// - `(0, 0)`: `OpTypeImage(f32, Dim2D, depth=0, arrayed=0, ms=1, sampled=1)` (`src`)
/// - `(0, 1)`: `OpTypeImage(f32, Dim2D, depth=0, arrayed=0, ms=0, sampled=2, Rgba8)` (`dst`)
/// - Push constant (24 B): `[src_x, src_y, dst_x, dst_y, width, height]` (`i32 × 6`)
pub(crate) fn build_msaa4x_resolve_compute_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
        FunctionControl, ImageFormat as SpvImageFormat, ImageOperands, MemoryModel,
        SelectionControl, StorageClass,
    };

    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let ivec2 = b.type_vector(i32_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let fn_void = b.type_function(void, vec![]);

    let src_img_ty = b.type_image(
        f32_ty,
        Dim::Dim2D,
        0,
        0,
        1,
        1,
        SpvImageFormat::Unknown,
        None,
    );
    let dst_img_ty = b.type_image(
        f32_ty,
        Dim::Dim2D,
        0,
        0,
        0,
        2,
        SpvImageFormat::Rgba8,
        None,
    );
    let ptr_src = b.type_pointer(None, StorageClass::UniformConstant, src_img_ty);
    let ptr_dst = b.type_pointer(None, StorageClass::UniformConstant, dst_img_ty);
    let src_var = b.variable(ptr_src, None, StorageClass::UniformConstant, None);
    b.decorate(src_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(src_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let dst_var = b.variable(ptr_dst, None, StorageClass::UniformConstant, None);
    b.decorate(dst_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(dst_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let push_st = b.type_struct(vec![i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty]);
    b.decorate(push_st, Decoration::Block, vec![]);
    for m in 0..6u32 {
        b.member_decorate(
            push_st,
            m,
            Decoration::Offset,
            vec![Operand::LiteralBit32(m * 4)],
        );
    }
    let ptr_push_st = b.type_pointer(None, StorageClass::PushConstant, push_st);
    let ptr_push_i32 = b.type_pointer(None, StorageClass::PushConstant, i32_ty);
    let push_var = b.variable(ptr_push_st, None, StorageClass::PushConstant, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(
        gid_var,
        Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)],
    );

    let c_u: Vec<_> = (0..6u32).map(|i| b.constant_bit32(u32_ty, i)).collect();
    let c_s: Vec<_> = (0..4u32).map(|i| b.constant_bit32(i32_ty, i)).collect();
    let c_quarter = b.constant_bit32(f32_ty, 0.25f32.to_bits());

    let main = b
        .begin_function(void, None, FunctionControl::NONE, fn_void)
        .expect("begin_function");
    b.begin_block(None).expect("entry block");

    let gid = b.load(uvec3, None, gid_var, None, vec![]).expect("load gid");
    let gx_u = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let gy_u = b.composite_extract(u32_ty, None, gid, vec![1]).unwrap();
    let gx = b.bitcast(i32_ty, None, gx_u).unwrap();
    let gy = b.bitcast(i32_ty, None, gy_u).unwrap();

    let pw = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[4]]).unwrap();
    let ph = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[5]]).unwrap();
    let w_i = b.load(i32_ty, None, pw, None, vec![]).unwrap();
    let h_i = b.load(i32_ty, None, ph, None, vec![]).unwrap();
    let w_u = b.bitcast(u32_ty, None, w_i).unwrap();
    let h_u = b.bitcast(u32_ty, None, h_i).unwrap();

    let in_x = b.u_less_than(bool_ty, None, gx_u, w_u).unwrap();
    let in_y = b.u_less_than(bool_ty, None, gy_u, h_u).unwrap();
    let in_bounds = b.logical_and(bool_ty, None, in_x, in_y).unwrap();

    let then_blk = b.id();
    let merge_blk = b.id();
    b.selection_merge(merge_blk, SelectionControl::NONE).unwrap();
    b.branch_conditional(in_bounds, then_blk, merge_blk, vec![]).unwrap();

    b.begin_block(Some(then_blk)).unwrap();
    let psx = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[0]]).unwrap();
    let psy = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[1]]).unwrap();
    let pdx = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[2]]).unwrap();
    let pdy = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[3]]).unwrap();
    let sx0 = b.load(i32_ty, None, psx, None, vec![]).unwrap();
    let sy0 = b.load(i32_ty, None, psy, None, vec![]).unwrap();
    let dx0 = b.load(i32_ty, None, pdx, None, vec![]).unwrap();
    let dy0 = b.load(i32_ty, None, pdy, None, vec![]).unwrap();

    let sx = b.i_add(i32_ty, None, sx0, gx).unwrap();
    let sy = b.i_add(i32_ty, None, sy0, gy).unwrap();
    let dx = b.i_add(i32_ty, None, dx0, gx).unwrap();
    let dy = b.i_add(i32_ty, None, dy0, gy).unwrap();

    let src_coord = b.composite_construct(ivec2, None, vec![sx, sy]).unwrap();
    let dst_coord = b.composite_construct(ivec2, None, vec![dx, dy]).unwrap();

    let src_img = b.load(src_img_ty, None, src_var, None, vec![]).unwrap();
    let dst_img = b.load(dst_img_ty, None, dst_var, None, vec![]).unwrap();

    let s0 = b
        .image_fetch(
            vec4,
            None,
            src_img,
            src_coord,
            Some(ImageOperands::SAMPLE),
            vec![Operand::IdRef(c_s[0])],
        )
        .unwrap();
    let s1 = b
        .image_fetch(
            vec4,
            None,
            src_img,
            src_coord,
            Some(ImageOperands::SAMPLE),
            vec![Operand::IdRef(c_s[1])],
        )
        .unwrap();
    let s2 = b
        .image_fetch(
            vec4,
            None,
            src_img,
            src_coord,
            Some(ImageOperands::SAMPLE),
            vec![Operand::IdRef(c_s[2])],
        )
        .unwrap();
    let s3 = b
        .image_fetch(
            vec4,
            None,
            src_img,
            src_coord,
            Some(ImageOperands::SAMPLE),
            vec![Operand::IdRef(c_s[3])],
        )
        .unwrap();

    let s01 = b.f_add(vec4, None, s0, s1).unwrap();
    let s23 = b.f_add(vec4, None, s2, s3).unwrap();
    let sum = b.f_add(vec4, None, s01, s23).unwrap();
    let scale = b
        .composite_construct(vec4, None, vec![c_quarter, c_quarter, c_quarter, c_quarter])
        .unwrap();
    let avg = b.f_mul(vec4, None, sum, scale).unwrap();
    b.image_write(dst_img, dst_coord, avg, None, vec![]).unwrap();
    b.branch(merge_blk).unwrap();

    b.begin_block(Some(merge_blk)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![src_var, dst_var, push_var, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [8u32, 8, 1]);

    b.module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

/// Build compute SPIR-V that resolves `VK_RESOLVE_MODE_SAMPLE_ZERO_BIT` for integer
/// color formats (`*Uint` / `*Sint`) from 4x MSAA `(0, 0)` into single-sample `(0, 1)`.
pub(crate) fn build_msaa4x_resolve_uint_compute_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
        FunctionControl, ImageFormat as SpvImageFormat, ImageOperands, MemoryModel,
        SelectionControl, StorageClass,
    };

    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let ivec2 = b.type_vector(i32_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let uvec4 = b.type_vector(u32_ty, 4);
    let fn_void = b.type_function(void, vec![]);

    let src_img_ty = b.type_image(u32_ty, Dim::Dim2D, 0, 0, 1, 1, SpvImageFormat::Unknown, None);
    let dst_img_ty = b.type_image(u32_ty, Dim::Dim2D, 0, 0, 0, 2, SpvImageFormat::Rgba32ui, None);
    let ptr_src = b.type_pointer(None, StorageClass::UniformConstant, src_img_ty);
    let ptr_dst = b.type_pointer(None, StorageClass::UniformConstant, dst_img_ty);
    let src_var = b.variable(ptr_src, None, StorageClass::UniformConstant, None);
    b.decorate(src_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(src_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let dst_var = b.variable(ptr_dst, None, StorageClass::UniformConstant, None);
    b.decorate(dst_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(dst_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let push_st = b.type_struct(vec![i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty]);
    b.decorate(push_st, Decoration::Block, vec![]);
    for m in 0..6u32 {
        b.member_decorate(push_st, m, Decoration::Offset, vec![Operand::LiteralBit32(m * 4)]);
    }
    let ptr_push_st = b.type_pointer(None, StorageClass::PushConstant, push_st);
    let ptr_push_i32 = b.type_pointer(None, StorageClass::PushConstant, i32_ty);
    let push_var = b.variable(ptr_push_st, None, StorageClass::PushConstant, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c_u: Vec<_> = (0..6u32).map(|i| b.constant_bit32(u32_ty, i)).collect();
    let c_s0 = b.constant_bit32(i32_ty, 0);

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx_u = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let gy_u = b.composite_extract(u32_ty, None, gid, vec![1]).unwrap();
    let gx = b.bitcast(i32_ty, None, gx_u).unwrap();
    let gy = b.bitcast(i32_ty, None, gy_u).unwrap();

    let pw = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[4]]).unwrap();
    let ph = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[5]]).unwrap();
    let w_i = b.load(i32_ty, None, pw, None, vec![]).unwrap();
    let h_i = b.load(i32_ty, None, ph, None, vec![]).unwrap();
    let w_u = b.bitcast(u32_ty, None, w_i).unwrap();
    let h_u = b.bitcast(u32_ty, None, h_i).unwrap();

    let in_x = b.u_less_than(bool_ty, None, gx_u, w_u).unwrap();
    let in_y = b.u_less_than(bool_ty, None, gy_u, h_u).unwrap();
    let in_bounds = b.logical_and(bool_ty, None, in_x, in_y).unwrap();

    let then_blk = b.id();
    let merge_blk = b.id();
    b.selection_merge(merge_blk, SelectionControl::NONE).unwrap();
    b.branch_conditional(in_bounds, then_blk, merge_blk, vec![]).unwrap();

    b.begin_block(Some(then_blk)).unwrap();
    let psx = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[0]]).unwrap();
    let psy = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[1]]).unwrap();
    let pdx = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[2]]).unwrap();
    let pdy = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[3]]).unwrap();
    let sx0 = b.load(i32_ty, None, psx, None, vec![]).unwrap();
    let sy0 = b.load(i32_ty, None, psy, None, vec![]).unwrap();
    let dx0 = b.load(i32_ty, None, pdx, None, vec![]).unwrap();
    let dy0 = b.load(i32_ty, None, pdy, None, vec![]).unwrap();

    let sx = b.i_add(i32_ty, None, sx0, gx).unwrap();
    let sy = b.i_add(i32_ty, None, sy0, gy).unwrap();
    let dx = b.i_add(i32_ty, None, dx0, gx).unwrap();
    let dy = b.i_add(i32_ty, None, dy0, gy).unwrap();

    let src_coord = b.composite_construct(ivec2, None, vec![sx, sy]).unwrap();
    let dst_coord = b.composite_construct(ivec2, None, vec![dx, dy]).unwrap();

    let src_img = b.load(src_img_ty, None, src_var, None, vec![]).unwrap();
    let dst_img = b.load(dst_img_ty, None, dst_var, None, vec![]).unwrap();
    let sample0 = b
        .image_fetch(
            uvec4,
            None,
            src_img,
            src_coord,
            Some(ImageOperands::SAMPLE),
            vec![Operand::IdRef(c_s0)],
        )
        .unwrap();
    b.image_write(dst_img, dst_coord, sample0, None, vec![]).unwrap();
    b.branch(merge_blk).unwrap();

    b.begin_block(Some(merge_blk)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![src_var, dst_var, push_var, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [8u32, 8, 1]);

    b.module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

/// Build compute SPIR-V that detiles `[src_x, src_y, width, height]` from a 4 bpp
/// `SW_MODE_64KB_2D` `R32_UINT` sampled image `(0, 0)` into a linear u32 SSBO `(0, 1)`.
pub(crate) fn build_detile_64kb_2d_spv() -> Vec<u8> {
    build_detile_64kb_2d_spv_bpp(false)
}

/// Build compute SPIR-V that detiles `[src_x, src_y, width, height]` from an 8 bpp
/// `SW_MODE_64KB_2D` `R32G32_UINT` sampled image `(0, 0)` into a linear u32x2 SSBO `(0, 1)`.
pub(crate) fn build_detile_64kb_2d_8bpp_spv() -> Vec<u8> {
    build_detile_64kb_2d_spv_bpp(true)
}

fn build_detile_64kb_2d_spv_bpp(bpp8: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
        FunctionControl, ImageFormat as SpvImageFormat, ImageOperands, MemoryModel,
        SelectionControl, StorageClass,
    };

    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let ivec2 = b.type_vector(i32_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let uvec4 = b.type_vector(u32_ty, 4);
    let fn_void = b.type_function(void, vec![]);

    let src_img_ty = b.type_image(u32_ty, Dim::Dim2D, 0, 0, 0, 1, SpvImageFormat::Unknown, None);
    let ptr_src = b.type_pointer(None, StorageClass::UniformConstant, src_img_ty);
    let src_var = b.variable(ptr_src, None, StorageClass::UniformConstant, None);
    b.decorate(src_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(src_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let rarr = b.type_runtime_array(u32_ty);
    b.decorate(rarr, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct(vec![rarr]);
    b.decorate(ssbo_st, Decoration::Block, vec![]);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let dst_var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(dst_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(dst_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let push_st = b.type_struct(vec![i32_ty, i32_ty, i32_ty, i32_ty]);
    b.decorate(push_st, Decoration::Block, vec![]);
    for m in 0..4u32 {
        b.member_decorate(push_st, m, Decoration::Offset, vec![Operand::LiteralBit32(m * 4)]);
    }
    let ptr_push_st = b.type_pointer(None, StorageClass::PushConstant, push_st);
    let ptr_push_i32 = b.type_pointer(None, StorageClass::PushConstant, i32_ty);
    let push_var = b.variable(ptr_push_st, None, StorageClass::PushConstant, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c_u: Vec<_> = (0..4u32).map(|i| b.constant_bit32(u32_ty, i)).collect();
    let c_i0 = b.constant_bit32(i32_ty, 0);

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx_u = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let gy_u = b.composite_extract(u32_ty, None, gid, vec![1]).unwrap();
    let gx = b.bitcast(i32_ty, None, gx_u).unwrap();
    let gy = b.bitcast(i32_ty, None, gy_u).unwrap();

    let px0_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[0]]).unwrap();
    let py0_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[1]]).unwrap();
    let pw_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[2]]).unwrap();
    let ph_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[3]]).unwrap();
    let w_i = b.load(i32_ty, None, pw_ptr, None, vec![]).unwrap();
    let h_i = b.load(i32_ty, None, ph_ptr, None, vec![]).unwrap();
    let w_u = b.bitcast(u32_ty, None, w_i).unwrap();
    let h_u = b.bitcast(u32_ty, None, h_i).unwrap();

    let in_x = b.u_less_than(bool_ty, None, gx_u, w_u).unwrap();
    let in_y = b.u_less_than(bool_ty, None, gy_u, h_u).unwrap();
    let in_bounds = b.logical_and(bool_ty, None, in_x, in_y).unwrap();

    let then_blk = b.id();
    let merge_blk = b.id();
    b.selection_merge(merge_blk, SelectionControl::NONE).unwrap();
    b.branch_conditional(in_bounds, then_blk, merge_blk, vec![]).unwrap();

    b.begin_block(Some(then_blk)).unwrap();
    let x0 = b.load(i32_ty, None, px0_ptr, None, vec![]).unwrap();
    let y0 = b.load(i32_ty, None, py0_ptr, None, vec![]).unwrap();
    let sx = b.i_add(i32_ty, None, x0, gx).unwrap();
    let sy = b.i_add(i32_ty, None, y0, gy).unwrap();
    let coord = b.composite_construct(ivec2, None, vec![sx, sy]).unwrap();
    let src_img = b.load(src_img_ty, None, src_var, None, vec![]).unwrap();
    let texel = b
        .image_fetch(
            uvec4,
            None,
            src_img,
            coord,
            Some(ImageOperands::LOD),
            vec![Operand::IdRef(c_i0)],
        )
        .unwrap();
    let row_off = b.i_mul(i32_ty, None, gy, w_i).unwrap();
    let elem_idx = b.i_add(i32_ty, None, row_off, gx).unwrap();
    let elem_u = b.bitcast(u32_ty, None, elem_idx).unwrap();
    if bpp8 {
        let lo = b.composite_extract(u32_ty, None, texel, vec![0]).unwrap();
        let hi = b.composite_extract(u32_ty, None, texel, vec![1]).unwrap();
        let base_u = b.i_mul(u32_ty, None, elem_u, c_u[2]).unwrap();
        let idx_hi = b.i_add(u32_ty, None, base_u, c_u[1]).unwrap();
        let dst_lo = b
            .access_chain(ptr_ssbo_u32, None, dst_var, vec![c_u[0], base_u])
            .unwrap();
        let dst_hi = b
            .access_chain(ptr_ssbo_u32, None, dst_var, vec![c_u[0], idx_hi])
            .unwrap();
        b.store(dst_lo, lo, None, vec![]).unwrap();
        b.store(dst_hi, hi, None, vec![]).unwrap();
    } else {
        let px_bits = b.composite_extract(u32_ty, None, texel, vec![0]).unwrap();
        let dst_ptr = b
            .access_chain(ptr_ssbo_u32, None, dst_var, vec![c_u[0], elem_u])
            .unwrap();
        b.store(dst_ptr, px_bits, None, vec![]).unwrap();
    }
    b.branch(merge_blk).unwrap();

    b.begin_block(Some(merge_blk)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![src_var, dst_var, push_var, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [8u32, 8, 1]);
    b.module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

/// Build compute SPIR-V that retiles `[dst_x, dst_y, width, height]` from a linear u32
/// SSBO `(0, 0)` into a 4 bpp `SW_MODE_64KB_2D` `R32_UINT` storage image `(0, 1)`.
pub(crate) fn build_retile_64kb_2d_spv() -> Vec<u8> {
    build_retile_64kb_2d_spv_bpp(false)
}

/// Build compute SPIR-V that retiles `[dst_x, dst_y, width, height]` from a linear u32x2
/// SSBO `(0, 0)` into an 8 bpp `SW_MODE_64KB_2D` `R32G32_UINT` storage image `(0, 1)`.
pub(crate) fn build_retile_64kb_2d_8bpp_spv() -> Vec<u8> {
    build_retile_64kb_2d_spv_bpp(true)
}

fn build_retile_64kb_2d_spv_bpp(bpp8: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
        FunctionControl, ImageFormat as SpvImageFormat, MemoryModel, SelectionControl,
        StorageClass,
    };

    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    if bpp8 {
        b.capability(Capability::StorageImageExtendedFormats);
    }
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let ivec2 = b.type_vector(i32_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let uvec4 = b.type_vector(u32_ty, 4);
    let fn_void = b.type_function(void, vec![]);

    let rarr = b.type_runtime_array(u32_ty);
    b.decorate(rarr, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct(vec![rarr]);
    b.decorate(ssbo_st, Decoration::Block, vec![]);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let src_var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(src_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(src_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);

    let dst_fmt = if bpp8 {
        SpvImageFormat::Rg32ui
    } else {
        SpvImageFormat::R32ui
    };
    let dst_img_ty = b.type_image(u32_ty, Dim::Dim2D, 0, 0, 0, 2, dst_fmt, None);
    let ptr_dst = b.type_pointer(None, StorageClass::UniformConstant, dst_img_ty);
    let dst_var = b.variable(ptr_dst, None, StorageClass::UniformConstant, None);
    b.decorate(dst_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(dst_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let push_st = b.type_struct(vec![i32_ty, i32_ty, i32_ty, i32_ty]);
    b.decorate(push_st, Decoration::Block, vec![]);
    for m in 0..4u32 {
        b.member_decorate(push_st, m, Decoration::Offset, vec![Operand::LiteralBit32(m * 4)]);
    }
    let ptr_push_st = b.type_pointer(None, StorageClass::PushConstant, push_st);
    let ptr_push_i32 = b.type_pointer(None, StorageClass::PushConstant, i32_ty);
    let push_var = b.variable(ptr_push_st, None, StorageClass::PushConstant, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c_u: Vec<_> = (0..4u32).map(|i| b.constant_bit32(u32_ty, i)).collect();

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx_u = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let gy_u = b.composite_extract(u32_ty, None, gid, vec![1]).unwrap();
    let gx = b.bitcast(i32_ty, None, gx_u).unwrap();
    let gy = b.bitcast(i32_ty, None, gy_u).unwrap();

    let px0_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[0]]).unwrap();
    let py0_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[1]]).unwrap();
    let pw_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[2]]).unwrap();
    let ph_ptr = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[3]]).unwrap();
    let w_i = b.load(i32_ty, None, pw_ptr, None, vec![]).unwrap();
    let h_i = b.load(i32_ty, None, ph_ptr, None, vec![]).unwrap();
    let w_u = b.bitcast(u32_ty, None, w_i).unwrap();
    let h_u = b.bitcast(u32_ty, None, h_i).unwrap();

    let in_x = b.u_less_than(bool_ty, None, gx_u, w_u).unwrap();
    let in_y = b.u_less_than(bool_ty, None, gy_u, h_u).unwrap();
    let in_bounds = b.logical_and(bool_ty, None, in_x, in_y).unwrap();

    let then_blk = b.id();
    let merge_blk = b.id();
    b.selection_merge(merge_blk, SelectionControl::NONE).unwrap();
    b.branch_conditional(in_bounds, then_blk, merge_blk, vec![]).unwrap();

    b.begin_block(Some(then_blk)).unwrap();
    let x0 = b.load(i32_ty, None, px0_ptr, None, vec![]).unwrap();
    let y0 = b.load(i32_ty, None, py0_ptr, None, vec![]).unwrap();
    let dx = b.i_add(i32_ty, None, x0, gx).unwrap();
    let dy = b.i_add(i32_ty, None, y0, gy).unwrap();
    let coord = b.composite_construct(ivec2, None, vec![dx, dy]).unwrap();
    let row_off = b.i_mul(i32_ty, None, gy, w_i).unwrap();
    let elem_idx = b.i_add(i32_ty, None, row_off, gx).unwrap();
    let elem_u = b.bitcast(u32_ty, None, elem_idx).unwrap();
    let texel = if bpp8 {
        let base_u = b.i_mul(u32_ty, None, elem_u, c_u[2]).unwrap();
        let idx_hi = b.i_add(u32_ty, None, base_u, c_u[1]).unwrap();
        let src_lo = b
            .access_chain(ptr_ssbo_u32, None, src_var, vec![c_u[0], base_u])
            .unwrap();
        let src_hi = b
            .access_chain(ptr_ssbo_u32, None, src_var, vec![c_u[0], idx_hi])
            .unwrap();
        let lo = b.load(u32_ty, None, src_lo, None, vec![]).unwrap();
        let hi = b.load(u32_ty, None, src_hi, None, vec![]).unwrap();
        b.composite_construct(uvec4, None, vec![lo, hi, c_u[0], c_u[0]])
            .unwrap()
    } else {
        let src_ptr = b
            .access_chain(ptr_ssbo_u32, None, src_var, vec![c_u[0], elem_u])
            .unwrap();
        let px_bits = b.load(u32_ty, None, src_ptr, None, vec![]).unwrap();
        b.composite_construct(uvec4, None, vec![px_bits, c_u[0], c_u[0], c_u[0]])
            .unwrap()
    };
    let dst_img = b.load(dst_img_ty, None, dst_var, None, vec![]).unwrap();
    b.image_write(dst_img, coord, texel, None, vec![]).unwrap();
    b.branch(merge_blk).unwrap();

    b.begin_block(Some(merge_blk)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        main,
        "main",
        vec![src_var, dst_var, push_var, gid_var],
    );
    b.execution_mode(main, ExecutionMode::LocalSize, [8u32, 8, 1]);
    b.module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

/// Sorted, coalescing byte-range allocator for sub-allocating inside fixed GPU slab BOs.
#[derive(Debug, Clone)]
pub(crate) struct SlabFreeList {
    capacity: u64,
    free_ranges: Vec<(u64, u64)>, // sorted by start offset, non-overlapping (start, size)
}

impl SlabFreeList {
    pub fn new(capacity: u64) -> Self {
        let free_ranges = if capacity == 0 {
            Vec::new()
        } else {
            vec![(0, capacity)]
        };
        Self {
            capacity,
            free_ranges,
        }
    }

    pub fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        if size == 0 || align == 0 {
            return None;
        }
        let align_mask = if align.is_power_of_two() {
            Some(align - 1)
        } else {
            None
        };
        for idx in 0..self.free_ranges.len() {
            let (r_start, r_size) = self.free_ranges[idx];
            let r_end = r_start.checked_add(r_size)?;
            let aligned_start = if let Some(mask) = align_mask {
                r_start.checked_add(mask)? & !mask
            } else {
                r_start.next_multiple_of(align)
            };
            let alloc_end = aligned_start.checked_add(size)?;
            if alloc_end > r_end {
                continue;
            }
            let prefix = aligned_start - r_start;
            let suffix = r_end - alloc_end;
            self.free_ranges.remove(idx);
            let mut insert_at = idx;
            if prefix > 0 {
                self.free_ranges.insert(insert_at, (r_start, prefix));
                insert_at += 1;
            }
            if suffix > 0 {
                self.free_ranges.insert(insert_at, (alloc_end, suffix));
            }
            return Some(aligned_start);
        }
        None
    }

    pub fn free(&mut self, offset: u64, size: u64) {
        if size == 0 {
            return;
        }
        let Some(end) = offset.checked_add(size) else {
            return;
        };
        if end > self.capacity {
            return;
        }
        let mut new_start = offset;
        let mut new_end = end;
        let mut insert_idx = self.free_ranges.len();
        for (i, &(s, _sz)) in self.free_ranges.iter().enumerate() {
            if s > offset {
                insert_idx = i;
                break;
            }
        }
        // Reject double-free or overlapping free defensively.
        if insert_idx > 0 {
            let (ps, psz) = self.free_ranges[insert_idx - 1];
            let pe = ps + psz;
            if offset < pe {
                return;
            }
            if pe == new_start {
                new_start = ps;
                self.free_ranges.remove(insert_idx - 1);
                insert_idx -= 1;
            }
        }
        if insert_idx < self.free_ranges.len() {
            let (ns, nsz) = self.free_ranges[insert_idx];
            if new_end > ns {
                return;
            }
            if new_end == ns {
                new_end = ns + nsz;
                self.free_ranges.remove(insert_idx);
            }
        }
        self.free_ranges.insert(insert_idx, (new_start, new_end - new_start));
    }
}

#[cfg(test)]
mod tests {
    /// Every level above 0 of a linear gfx10 colour image the CB can be
    /// pointed at: RGBA8, RGBA16F, R8 and RG16F, every width 1..=4096 (and a
    /// few heights and layer counts), each level's rows and offset as the CB
    /// takes them. Lists the levels that fail.
    #[test]
    fn gfx10_colour_mips_are_drawable_at_every_size() {
        let mut bad = Vec::new();
        for (name, bpp) in [("RGBA8", 4u32), ("RGBA16F", 8), ("R8", 1), ("RG16F", 4)] {
            for w in 1..=4096u32 {
                for (h, layers) in [(1u32, 1u32), (61, 2), (w, 1)] {
                    let mips = 32 - w.max(h).leading_zeros();
                    let pitch = (w * bpp).next_multiple_of(IMAGE_ALIGN_BYTES as u32);
                    let Ok(layout) = linear_layout_for(w, h, 1, 1, bpp, mips, layers, pitch, IMAGE_ALIGN_BYTES as u32, true) else {
                        continue;
                    };
                    for m in 1..mips {
                        for l in 0..layers {
                            if let Err(e) = gfx10_colour_mip_rows(&layout, w, h, m, l, layers, bpp) {
                                bad.push(format!("{name} {w}x{h} layer {l}: {e}"));
                            }
                        }
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{} levels fail, e.g. {:?}", bad.len(), &bad[..bad.len().min(8)]);
    }

    /// The check refuses rows the CB would not take (a positive control).
    #[test]
    fn gfx10_colour_mip_rows_refuses_other_pitches() {
        let layout = linear_layout_for(100, 60, 1, 1, 4, 3, 1, 512, 256, false).expect("layout");
        // GFX12 pads level 2 (25 px, 100 bytes) to 128, not 256.
        assert!(gfx10_colour_mip_rows(&layout, 100, 60, 2, 0, 1, 4).is_err());
        let layout = linear_layout_for(100, 60, 1, 1, 4, 3, 1, 512, 256, true).expect("layout");
        assert_eq!(gfx10_colour_mip_rows(&layout, 100, 60, 2, 0, 1, 4).map(|r| (r.1, r.2, r.3)), Ok((25, 15, 256)));
        assert!(gfx10_colour_mip_rows(&layout, 100, 60, 1, 0, 1, 8).is_err());
    }
    use super::*;
    use atrium_gir::{Inst, Scalar, Space, Ty};

    #[test]
    fn a_view_must_match_the_image_element_size() {
        let k = |f: u32| vk_format_to_image_kind(f).expect("format");
        // R8_UINT 13, R16_UINT 74, R32_UINT 98, R32_SFLOAT 100,
        // R16G16B16A16_UINT 95, R32G32_UINT 101, R32G32B32A32_UINT 107,
        // BC1_RGBA_UNORM 133.
        let (r8, r16, r32, r32f, rgba16, rg32, rgba32, bc1) =
            (k(13), k(74), k(98), k(100), k(95), k(101), k(107), k(133));
        // The reviewer's case: an R8 image seen as RGBA32, and the other way.
        assert!(!rgba32.view_fits_image(r8));
        assert!(!r8.view_fits_image(rgba32));
        // Tiled colour images (4 and 8 bytes a texel) keep their element size.
        for (view, image) in [(r8, r32), (r16, r32), (rg32, r32), (rgba32, rg32), (r32, rg32)] {
            assert!(!view.view_fits_image(image), "{view:?} on {image:?}");
        }
        // Vulkan's compatible classes stay allowed.
        for (view, image) in [(r32f, r32), (r32, r32f), (rgba16, rg32), (rg32, rgba16), (r32, r32)] {
            assert!(view.view_fits_image(image), "{view:?} on {image:?}");
        }
        // A block-compressed image is viewed only by a block format.
        assert!(!rg32.view_fits_image(bc1));
        assert!(bc1.view_fits_image(bc1));
    }

    /// gfx1036 tiles a private single-layer colour image's mips in the
    /// chain the driver sized (addrlib's); GFX12 and layered images keep
    /// their mips linear.
    #[test]
    fn gfx10_tiles_colour_mips_in_the_chain_the_driver_sizes() {
        use atrium_rdna4_cmd::descriptors::SW_MODE_GFX10_64KB_R_X;
        const P: u32 = ImageCreatePayload::USAGE_DEVICE_PRIVATE_BIT;
        let req = |format: u32, w: u32, h: u32, mips: u32, layers: u32| ImageCreatePayload {
            image_id: aqueduct_gpu::ResourceId(1),
            backing_region: aqueduct_gpu::ResourceId(1),
            region_offset: 0,
            format,
            width: w,
            height: h,
            depth: 1,
            mip_levels: mips,
            array_layers: layers,
            samples: 1,
            usage: 0x15 | P,
        };
        // RGBA8 256x256 with 9 mips, RGBA16F 300x200 with 9: addrlib's sizes
        // and offsets; the tail's mips give the tail block.
        for (format, w, h, bytes, offs) in [
            (37, 256, 256, 393_216u64, &[131_072u64, 65_536, 0, 0][..]),
            (97, 300, 200, 1_179_648, &[393_216, 131_072, 65_536, 0][..]),
        ] {
            let f = compute_image_footprint_for_target(&req(format, w, h, 9, 1), true, true).unwrap();
            gfx10_tiled_swizzle_ok(&f, true).unwrap();
            assert!(f.tiled_64kb && f.sw_mode == SW_MODE_GFX10_64KB_R_X, "{format}");
            assert_eq!((f.layout.one_layer_bytes, f.layout.total_bytes), (bytes, bytes));
            assert_eq!(&f.layout.mip_offsets[..4], offs);
            assert_eq!(f.layout.mip_extents[3], ((w - 1) / 8 + 1, (h - 1) / 8 + 1));
            assert_eq!(f.alloc_bytes, bytes);
            let chain = aqueduct_gpu::tiling::gfx10_colour_mip_chain(if format == 37 { 4 } else { 8 }, w, h, 9).unwrap();
            assert_eq!(chain.bytes, bytes, "the driver's size");
        }
        // Layers: each a whole chain, one after another (addrlib: RGBA8
        // 256x256, 2 mips, 6 layers is 6 slices of 327680 bytes; 300x200 one
        // mip, 2 layers, 2 of 393216).
        for (format, w, h, mips, layers, slice) in [(37, 256, 256, 2, 6, 327_680u64), (37, 300, 200, 1, 2, 393_216)] {
            let f = compute_image_footprint_for_target(&req(format, w, h, mips, layers), true, true).unwrap();
            assert!(f.tiled_64kb && f.sw_mode == SW_MODE_GFX10_64KB_R_X, "{w}x{h} {layers}");
            assert_eq!((f.layout.one_layer_bytes, f.layout.total_bytes), (slice, slice * u64::from(layers)));
            assert_eq!(f.alloc_bytes, slice * u64::from(layers));
        }
        // GFX12 with mips or layers, or the switch off: linear.
        for (r, gfx10, on) in [
            (req(37, 256, 256, 9, 1), false, false),
            (req(37, 256, 256, 1, 2), false, false),
            (req(37, 256, 256, 9, 1), true, false),
        ] {
            let f = compute_image_footprint_for_target(&r, gfx10, on).unwrap();
            assert!(!f.tiled_64kb && f.sw_mode == SW_MODE_LINEAR, "{r:?} {gfx10} {on}");
        }
    }

    #[test]
    fn gfx10_tiles_only_private_colour_images_and_keeps_their_swizzle() {
        use atrium_rdna4_cmd::descriptors::{SW_MODE_64KB_2D, SW_MODE_GFX10_64KB_R_X};
        const P: u32 = ImageCreatePayload::USAGE_DEVICE_PRIVATE_BIT;
        let req = |format: u32, usage: u32, w: u32| ImageCreatePayload {
            image_id: aqueduct_gpu::ResourceId(1),
            backing_region: aqueduct_gpu::ResourceId(1),
            region_offset: 0,
            format,
            width: w,
            height: if w == 64 { 64 } else { 512 },
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            usage,
        };
        let fp = |r: &ImageCreatePayload, gfx10: bool, on: bool| {
            let f = compute_image_footprint_for_target(r, gfx10, on).unwrap();
            gfx10_tiled_swizzle_ok(&f, gfx10).unwrap();
            f
        };
        // GFX12 tiles a 512x512 RGBA8 target whether or not it is private.
        let g12 = fp(&req(37, 0x11, 512), false, false);
        assert!(g12.tiled_64kb && g12.sw_mode == SW_MODE_64KB_2D);
        // gfx1036: private colour images take R_X, at the GFX12 footprint.
        // RGBA8, BGRA8, RGBA16F, R32_UINT.
        for (format, usage) in [(37, 0x11 | P), (44, 0x15 | P), (97, 0x13 | P), (98, 0x51 | P)] {
            let f = fp(&req(format, usage, 512), true, true);
            assert!(f.tiled_64kb && f.sw_mode == SW_MODE_GFX10_64KB_R_X, "{format}");
            assert_eq!(f.alloc_bytes, fp(&req(format, usage, 512), false, false).alloc_bytes);
        }
        // Not private, storage, an input attachment, the switch off, or a
        // 64x64 image: linear.
        for (r, on) in [
            (req(37, 0x11, 512), true),
            (req(37, 0x19 | P, 512), true),
            (req(37, 0x91 | P, 512), true),
            (req(37, 0x11 | P, 512), false),
            (req(37, 0x11 | P, 64), true),
        ] {
            let f = fp(&r, true, on);
            assert!(!f.tiled_64kb && f.sw_mode == SW_MODE_LINEAR, "{r:?} {on}");
        }
        // Depth stays Z_X (SW_MODE_64KB_2D), private or not.
        let d = fp(&req(126, 0x20 | P, 512), true, true);
        assert!(d.tiled_64kb && d.sw_mode == SW_MODE_64KB_2D);
        // The guard: colour may not take the depth swizzle on gfx1036, nor
        // R_X on GFX12, nor depth R_X.
        let mut bad = g12.clone();
        assert!(gfx10_tiled_swizzle_ok(&bad, true).is_err());
        bad.sw_mode = SW_MODE_GFX10_64KB_R_X;
        assert!(gfx10_tiled_swizzle_ok(&bad, false).is_err());
        let mut bad_d = d.clone();
        bad_d.sw_mode = SW_MODE_GFX10_64KB_R_X;
        assert!(gfx10_tiled_swizzle_ok(&bad_d, true).is_err());
    }

    #[test]
    fn gfx10_linear_chain_matches_the_descriptors_footprint() {
        // The descriptor builder checks the image's bytes against the GFX10
        // rule; the allocator must lay the chain out the same way.
        for (w, h, levels, layers) in [(16, 16, 5, 1), (64, 64, 7, 1), (5, 7, 3, 2), (32, 32, 6, 6), (100, 1, 1, 4)] {
            let l = linear_layout_for(w, h, 1, 1, 4, levels, layers, (w * 4).next_multiple_of(256), 256, true).unwrap();
            let want = atrium_rdna4_cmd::descriptors::gfx10_linear_chain_bytes(w, h, 4, levels, layers).unwrap();
            assert_eq!(l.total_bytes, want, "{w}x{h} {levels} levels {layers} layers");
            assert!(l.mip_pitches.iter().all(|p| p % 256 == 0), "{:?}", l.mip_pitches);
            // Smallest level first, as addrlib.
            assert_eq!(l.mip_offsets[levels as usize - 1], 0);
        }
        // GFX12 pitches levels past 0 to 128 bytes, GFX10 to 256.
        let g12 = linear_layout_for(16, 16, 1, 1, 4, 5, 1, 256, 256, false).unwrap();
        let g10 = linear_layout_for(16, 16, 1, 1, 4, 5, 1, 256, 256, true).unwrap();
        assert_eq!(g12.mip_pitches[1], 128);
        assert_eq!(g10.mip_pitches[1], 256);
    }

    #[test]
    fn choose_rt_trace_rays_local_size_tiles_cleanly() {
        assert_eq!(choose_rt_trace_rays_local_size(512, 512, true), [8, 8, 1]);
        assert_eq!(choose_rt_trace_rays_local_size(64, 64, true), [8, 8, 1]);
        assert_eq!(choose_rt_trace_rays_local_size(1920, 1080, true), [8, 8, 1]);
        assert_eq!(choose_rt_trace_rays_local_size(128, 1, true), [64, 1, 1]);
        assert_eq!(choose_rt_trace_rays_local_size(32, 1, true), [32, 1, 1]);
        assert_eq!(choose_rt_trace_rays_local_size(13, 7, true), [1, 1, 1]);
        assert_eq!(choose_rt_trace_rays_local_size(512, 512, false), [1, 1, 1]);
    }

    #[test]
    fn wave43_resolve_uint_spv_and_1d_cube_slice() {
        let spv = build_msaa4x_resolve_uint_compute_spv();
        let ir = atrium_spv_frontend::translate(&spv)
            .expect("build_msaa4x_resolve_uint_compute_spv must translate");
        assert_eq!(ir.entry_points.len(), 1);

        let (_, vt_1d, lc_1d, _, _) =
            resolve_view_array_slice(0x1000, 4096, WireImageViewType::Tex1D, 0, 1, 1).unwrap();
        assert_eq!((vt_1d, lc_1d), (atrium_rdna4_cmd::descriptors::ImageViewType::Tex1D, 1));

        let (va_ca, vt_ca, lc_ca, _, _) =
            resolve_view_array_slice(0x1000, 4096, WireImageViewType::Cube, 1, 6, 1).unwrap();
        assert_eq!((va_ca, vt_ca, lc_ca), (0x2000, atrium_rdna4_cmd::descriptors::ImageViewType::Cube, 6));

        // 5x5x6 R32G32_SFLOAT sampled CubeArray uses GFX12 implicit 128B row pitch and 256B slice pitch.
        let cube_fp = compute_image_footprint(&aqueduct_gpu::payloads::ImageCreatePayload {
            image_id: aqueduct_gpu::ids::ResourceId(1),
            backing_region: aqueduct_gpu::ids::ResourceId(1),
            region_offset: 0,
            format: 103, // VK_FORMAT_R32G32_SFLOAT
            width: 5,
            height: 5,
            depth: 1,
            mip_levels: 1,
            array_layers: 6,
            samples: 1,
            usage: 0x02 | 0x04,
        })
        .unwrap();
        assert_eq!(cube_fp.pitch_bytes, 128);
        assert_eq!(cube_fp.layout.mip_pitches, vec![128]);
        assert_eq!(cube_fp.layout.one_layer_bytes, 1280);
        assert_eq!(cube_fp.layout.total_bytes, 7680);
        let cube_desc = atrium_rdna4_cmd::descriptors::build_image_descriptor(
            &atrium_rdna4_cmd::descriptors::ImageDescParams {
                va: 0x20_0000,
                width: 5,
                height: 5,
                format: atrium_rdna4_cmd::descriptors::ImageFormat::Rg32Sfloat,
                pitch_bytes: cube_fp.pitch_bytes,
                usage: atrium_rdna4_cmd::descriptors::ImageUsage::Sampled,
                view_type: atrium_rdna4_cmd::descriptors::ImageViewType::Cube,
                base_level: 0,
                last_level: 0,
                mip_levels: 1,
                array_layers: 6,
                base_array_layer: 0,
                byte_size: Some(cube_fp.layout.total_bytes),
                sw_mode: atrium_rdna4_cmd::descriptors::SW_MODE_LINEAR,
                samples: 1,
                dcc: false,
                swizzle_override: None,
                htile_va: None,
            },
        )
        .unwrap();
        assert_eq!(cube_desc[3] >> 28, atrium_rdna4_cmd::descriptors::SQ_RSRC_IMG_TYPE_CUBE);
    }

    #[test]
    fn prepared_rt_pipeline_compiles_1x1_and_8x8_variants() {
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
                    accel: atrium_gir::AccelTarget::Binding(0, 0),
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

        let mut ch = Function {
            name: "ch".into(),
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
        let h0 = ch.new_value(Ty::I32);
        let h1 = ch.new_value(Ty::I32);
        ch.body = vec![
            Node::Inst(Inst { result: Some(h0), op: Op::Const(0) }),
            Node::Inst(Inst { result: Some(h1), op: Op::Const(1) }),
            Node::Inst(Inst { result: None, op: Op::Store(Space::RayPayload(0), h0, h1) }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];

        let prep = PreparedRtPipeline {
            raygens: vec![rg],
            misses: vec![ms],
            hit_groups_stages: vec![(Some(ch), None, None)],
            callables: vec![],
            group_handles: vec![],
            pipeline_ray_flags: 0,
            max_ray_recursion_depth: 1,
            pipeline_digest: [7u8; 32],
            robust_buffer_access: false,
        };
        let bin_1x1 = prep
            .compile_variant_with_local_size(0, RtSbtConfig::default(), None, [1, 1, 1])
            .expect("1x1 variant compiles");
        let bin_8x8 = prep
            .compile_variant_with_local_size(0, RtSbtConfig::default(), None, [8, 8, 1])
            .expect("8x8 variant compiles");
        assert_eq!(bin_1x1.local_size, [1, 1, 1]);
        assert_eq!(bin_8x8.local_size, [8, 8, 1]);
        // `raygen_idx` comes from the raygen SBT record in client memory: one
        // past the pipeline's raygens, or any larger value, is refused.
        for bad in [1usize, u32::MAX as usize] {
            let err = prep
                .compile_variant_with_local_size(bad, RtSbtConfig::default(), None, [1, 1, 1])
                .expect_err("raygen index past the pipeline is refused");
            assert!(err.contains("out of bounds"), "{err}");
        }
        assert_eq!(bin_8x8.lds_bytes, 4096);
        assert!(!bin_8x8.uses_barrier);
    }

    #[test]
    fn wave27_multibounce_rt_opt_halves_nested_lds() {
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
                    accel: atrium_gir::AccelTarget::Binding(0, 0),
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

        let mut ch = Function {
            name: "ch".into(),
            stage: Stage::ClosestHit,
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
                    accel: atrium_gir::AccelTarget::Binding(0, 0),
                    ray_flags: h_flags,
                    cull_mask: h_ff,
                    sbt_offset: h0,
                    sbt_stride: h0,
                    miss_index: h0,
                    origin: h_orig,
                    t_min: h_f0,
                    direction: h_dir,
                    t_max: h_tmax,
                    payload: 0,
                },
            }),
            Node::Inst(Inst { result: None, op: Op::Return }),
        ];

        let prep = PreparedRtPipeline {
            raygens: vec![rg],
            misses: vec![ms],
            hit_groups_stages: vec![(Some(ch), None, None)],
            callables: vec![],
            group_handles: vec![],
            pipeline_ray_flags: 0,
            max_ray_recursion_depth: 1,
            pipeline_digest: [9u8; 32],
            robust_buffer_access: false,
        };
        let bin_8x8 = prep
            .compile_variant_with_local_size(0, RtSbtConfig::default(), None, [8, 8, 1])
            .expect("2-bounce 8x8 variant compiles");
        assert_eq!(bin_8x8.lds_bytes, 4096);
        assert!(!bin_8x8.uses_barrier);

        // Verify pipeline-level RT skip flags map to SPIR-V ray flags and digest.
        use rspirv::binary::Assemble as _;
        let mut rgen_b = rspirv::dr::Builder::new();
        rgen_b.set_version(1, 5);
        rgen_b.capability(rspirv::spirv::Capability::Shader);
        rgen_b.capability(rspirv::spirv::Capability::RayTracingKHR);
        rgen_b.extension("SPV_KHR_ray_tracing");
        rgen_b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let void_ty = rgen_b.type_void();
        let fn_ty = rgen_b.type_function(void_ty, vec![]);
        let rgen_fn = rgen_b
            .begin_function(void_ty, None, rspirv::spirv::FunctionControl::NONE, fn_ty)
            .unwrap();
        rgen_b.begin_block(None).unwrap();
        rgen_b.ret().unwrap();
        rgen_b.end_function().unwrap();
        rgen_b.entry_point(
            rspirv::spirv::ExecutionModel::RayGenerationKHR,
            rgen_fn,
            "main",
            vec![],
        );
        let rgen_spv: Vec<u8> = rgen_b
            .module()
            .assemble()
            .into_iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let mk_req = |flags: u32| RtPipelineCreatePayload {
            pipeline_id: aqueduct_gpu::ids::ResourceId(1),
            flags,
            stages: vec![aqueduct_gpu::payloads::RtShaderStageDesc {
                stage: 0x0100,
                shader_id: aqueduct_gpu::ids::ResourceId(2),
                entry_point: "main".into(),
                spec_overrides: vec![],
            }],
            groups: vec![aqueduct_gpu::payloads::RtShaderGroupDesc {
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
        let p_none = PreparedRtPipeline::from_payload(&mk_req(0), &[rgen_spv.clone()]).unwrap();
        let p_tri = PreparedRtPipeline::from_payload(&mk_req(0x0000_1000), &[rgen_spv.clone()]).unwrap();
        let p_aabb = PreparedRtPipeline::from_payload(&mk_req(0x0000_2000), &[rgen_spv]).unwrap();
        assert_eq!(p_none.pipeline_ray_flags, 0);
        assert_eq!(p_tri.pipeline_ray_flags, 0x100);
        assert_eq!(p_aabb.pipeline_ray_flags, 0x200);
        assert_ne!(p_none.pipeline_digest, p_tri.pipeline_digest);
        assert_ne!(p_tri.pipeline_digest, p_aabb.pipeline_digest);
    }

    #[test]
    fn wave27_3d_depth1_footprint_and_descriptor_use_128b_linear_pitch() {
        let req = ImageCreatePayload {
            image_id: aqueduct_gpu::ids::ResourceId(1),
            backing_region: aqueduct_gpu::ids::ResourceId(2),
            region_offset: 0,
            format: 99, // VK_FORMAT_R32_SINT
            width: 8,
            height: 8,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x08 | ImageCreatePayload::USAGE_TYPE_3D_BIT,
            samples: 1,
        };
        let fp = compute_image_footprint(&req).expect("3D depth=1 footprint succeeds");
        assert_eq!(fp.pitch_bytes, 128);
        assert_eq!(fp.alloc_bytes, 4096);
        assert!(!fp.tiled_64kb);
        let desc = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 8,
            height: 8,
            pitch_bytes: fp.pitch_bytes,
            format: CmdImageFormat::R32Sint,
            view_type: ImageViewType::Tex3D,
            mip_levels: 1,
            last_level: 0,
            array_layers: 1,
            base_level: 0,
            base_array_layer: 0,
            byte_size: Some(fp.layout.one_layer_bytes),
            usage: ImageUsage::Storage,
            sw_mode: SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        })
        .expect("3D depth=1 Tex3D descriptor accepts 128B linear pitch");
        assert_eq!(desc[4] & 0x3fff, 0);
    }

    #[test]
    fn wave28_large_slab_tier_covers_rt_ray_and_hit_buffers() {
        let mib4 = 4 * 1024 * 1024;
        let mib1 = 1024 * 1024;
        // 4 MiB ray buffers and 1 MiB hit buffers use the large slab when enabled.
        for &sz in &[mib4, mib1] {
            assert_eq!(choose_buffer_slab_tier(false, sz, true, true), BufferSlabTier::Large);
            assert_eq!(choose_buffer_slab_tier(true, sz, true, true), BufferSlabTier::Large);
            assert_eq!(
                choose_buffer_slab_tier(false, sz, true, false),
                BufferSlabTier::Dedicated
            );
            assert_eq!(
                choose_buffer_slab_tier(true, sz, true, false),
                BufferSlabTier::Dedicated
            );
        }
        // Small thresholds remain on the small slab.
        assert_eq!(
            choose_buffer_slab_tier(false, VRAM_SLAB_MAX_ALLOC, true, true),
            BufferSlabTier::Small
        );
        assert_eq!(
            choose_buffer_slab_tier(true, STAGING_SLAB_MAX_ALLOC, true, true),
            BufferSlabTier::Small
        );
        // Oversized allocations and disabled slabs still use dedicated BOs.
        assert_eq!(
            choose_buffer_slab_tier(false, mib4 + 4096, true, true),
            BufferSlabTier::Dedicated
        );
        assert_eq!(
            choose_buffer_slab_tier(true, mib4 + 4096, true, true),
            BufferSlabTier::Dedicated
        );
        assert_eq!(choose_buffer_slab_tier(false, mib4, false, true), BufferSlabTier::Dedicated);

        // 16 MiB SlabFreeList sub-allocates and coalesces repeated 4 MiB + 1 MiB cycles.
        let mut free = SlabFreeList::new(LARGE_VRAM_SLAB_BYTES);
        for _ in 0..8 {
            let a = free.alloc(mib4, 4096).expect("alloc 4 MiB");
            let b = free.alloc(mib1, 4096).expect("alloc 1 MiB");
            assert_eq!(a % 4096, 0);
            assert_eq!(b % 4096, 0);
            assert!(a + mib4 <= b || b + mib1 <= a);
            free.free(a, mib4);
            free.free(b, mib1);
        }
        // Full 16 MiB must be coalesced back into a single contiguous allocation.
        let full = free
            .alloc(LARGE_VRAM_SLAB_BYTES, 4096)
            .expect("coalesced 16 MiB free range");
        assert_eq!(full, 0);
    }

    #[test]
    fn wave28_query_pool_staging_slab_policy() {
        assert!(should_use_query_pool_staging_slab(true, 4096, true));
        assert!(should_use_query_pool_staging_slab(true, STAGING_SLAB_MAX_ALLOC, true));
        assert!(!should_use_query_pool_staging_slab(true, STAGING_SLAB_MAX_ALLOC + 4096, true));
        assert!(!should_use_query_pool_staging_slab(true, 4096, false));
        assert!(!should_use_query_pool_staging_slab(false, 4096, true));
    }

    #[test]
    fn wave29_env_flag_push_copy_len_and_stack_vertex_bounds() {
        assert!(parse_opt_env_flag(None));
        assert!(parse_opt_env_flag(Some("1")));
        assert!(!parse_opt_env_flag(Some("0")));
        assert!(!parse_opt_env_flag(Some("false")));
        assert!(!parse_opt_env_flag(Some("off")));

        assert_eq!(effective_push_copy_len(0, true, 128), 4);
        assert_eq!(effective_push_copy_len(16, true, 128), 16);
        assert_eq!(effective_push_copy_len(17, true, 128), 20);
        assert_eq!(effective_push_copy_len(200, true, 128), 128);
        assert_eq!(effective_push_copy_len(16, false, 128), 128);

        let attrs: Vec<vertex_fetch::VertexAttribute> = (0..18)
            .map(|i| vertex_fetch::VertexAttribute {
                location: i,
                binding: if i < 2 { 0 } else { 1 },
                format: 103, // R32G32B32_SFLOAT
                offset: 0,
                stride: 16,
                per_instance: false,
                divisor: 1,
            })
            .collect();
        let mut bound = HashMap::new();
        bound.insert(0u32, (0x1000u64, 160u64));
        bound.insert(1u32, (0x2000u64, 160u64));
        assert!(validate_draw_vertex_bounds(&attrs, &[0, 1], &bound, 0, 6, 0, 1, true, 0).is_ok());
        assert!(validate_draw_vertex_bounds(&attrs, &[0, 2], &bound, 0, 6, 0, 1, true, 0).is_err());

        // Dense 16-byte push ring packing vs fixed 256-byte slots, plus overflow rejection.
        let mut cursor = 0usize;
        let mut slot = 0usize;
        assert_eq!(alloc_push_ring_offset(&mut cursor, &mut slot, 16, true, 256, 48), Some((0, 16)));
        assert_eq!(alloc_push_ring_offset(&mut cursor, &mut slot, 20, true, 256, 48), Some((16, 20)));
        assert!(!has_push_ring_space(cursor, slot, 16, true, 256, 48));
        assert_eq!(alloc_push_ring_offset(&mut cursor, &mut slot, 16, true, 256, 48), None);
        assert_eq!(cursor, 48);
        assert_eq!(slot, 2);

        let mut legacy_cursor = 0usize;
        let mut legacy_slot = 0usize;
        assert_eq!(
            alloc_push_ring_offset(&mut legacy_cursor, &mut legacy_slot, 16, false, 256, 512),
            Some((0, 256))
        );
        assert_eq!(
            alloc_push_ring_offset(&mut legacy_cursor, &mut legacy_slot, 16, false, 256, 512),
            Some((256, 256))
        );
        assert!(!has_push_ring_space(legacy_cursor, legacy_slot, 16, false, 256, 512));
        assert_eq!(
            alloc_push_ring_offset(&mut legacy_cursor, &mut legacy_slot, 16, false, 256, 512),
            None
        );
    }

    #[test]
    fn wave30_mdi_flag_as_size_query_and_indirect_trace_rays_decode() {
        assert!(wave30_mdi_opt_enabled() || !parse_opt_env_flag(Some("0")));

        // QueryType::AccelerationStructureSize reads back as an 8-byte slot.
        let mut raw = vec![0u8; 16];
        raw[8..16].copy_from_slice(&4096u64.to_le_bytes());
        let (ready, vals, avail) = resolve_query_results(
            QueryType::AccelerationStructureSize,
            &raw,
            &[true, true],
            1,
            1,
        )
        .unwrap();
        assert!(ready);
        assert_eq!(vals, vec![4096]);
        assert_eq!(avail, vec![1]);

        let mut d1 = [0u8; 12];
        d1[0..4].copy_from_slice(&8u32.to_le_bytes());
        d1[4..8].copy_from_slice(&4u32.to_le_bytes());
        d1[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(decode_trace_rays_indirect_dims(&d1).unwrap(), (8, 4, 2));
        assert!(decode_trace_rays_indirect_dims(&[0u8; 8]).is_err());

        let mut d2 = [0u8; 104];
        d2[0..8].copy_from_slice(&0x1000u64.to_le_bytes());
        d2[8..16].copy_from_slice(&32u64.to_le_bytes());
        d2[16..24].copy_from_slice(&0x2000u64.to_le_bytes());
        d2[24..32].copy_from_slice(&64u64.to_le_bytes());
        d2[32..40].copy_from_slice(&32u64.to_le_bytes());
        d2[40..48].copy_from_slice(&0x3000u64.to_le_bytes());
        d2[48..56].copy_from_slice(&128u64.to_le_bytes());
        d2[56..64].copy_from_slice(&64u64.to_le_bytes());
        d2[88..92].copy_from_slice(&16u32.to_le_bytes());
        d2[92..96].copy_from_slice(&16u32.to_le_bytes());
        d2[96..100].copy_from_slice(&1u32.to_le_bytes());
        let cmd2 = decode_trace_rays_indirect2_cmd(&d2).unwrap();
        assert_eq!(cmd2.raygen.device_address, 0x1000);
        assert_eq!(cmd2.raygen.stride, 32);
        assert_eq!(cmd2.raygen.size, 32);
        assert_eq!(cmd2.miss.device_address, 0x2000);
        assert_eq!(cmd2.hit.stride, 64);
        assert_eq!((cmd2.width, cmd2.height, cmd2.depth), (16, 16, 1));
        assert!(decode_trace_rays_indirect2_cmd(&[0u8; 100]).is_err());
    }

    #[test]
    fn wave30_cts_fix_helpers_and_as_serialization() {
        use aqueduct_gpu::payloads::{AsBuildGeometryDesc, AsBuildSizesPayload};
        use aqueduct_gpu::Tier2RasterState;
        use rspirv::binary::Assemble;

        // 1. AS build size bound accommodates 256x256 tris (65536) and 64x64 AABBs (4096).
        let tri_est = estimate_as_build_sizes(&AsBuildSizesPayload {
            kind: AccelerationStructureKind::BottomLevel,
            build_flags: 0,
            build_type: 1,
            geometries: vec![AsBuildGeometryDesc {
                geometry_type: 0,
                flags: 0,
                max_primitive_count: 65_536,
                vertex_format: 106,
                max_vertex: 0,
                index_type: u32::MAX,
            }],
        })
        .unwrap();
        assert!(tri_est.acceleration_structure_size >= 1_647_872);
        let aabb_est = estimate_as_build_sizes(&AsBuildSizesPayload {
            kind: AccelerationStructureKind::BottomLevel,
            build_flags: 0,
            build_type: 1,
            geometries: vec![AsBuildGeometryDesc {
                geometry_type: 1,
                flags: 0,
                max_primitive_count: 4096,
                vertex_format: 0,
                max_vertex: 0,
                index_type: u32::MAX,
            }],
        })
        .unwrap();
        assert!(aabb_est.acceleration_structure_size >= 206_080);

        // 2. Depth clamp propagates through Tier2PipelineStateBlob -> GraphicsPipelineState.
        let dummy_fs = atrium_gir::Function {
            name: "fs".into(),
            stage: Stage::Fragment,
            inputs: vec![],
            outputs: vec![],
            local_size: [1, 1, 1],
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
        let dummy_bin = Binary {
            code: Vec::new(),
            vgprs: 8,
            sgprs: 16,
            abi: Abi::for_function(&dummy_fs),
            local_size: [1, 1, 1],
            lds_bytes: 0,
            scratch_dwords: 0,
            uses_barrier: false,
            wave64_safe: true,
            ps_input_ena: 0,
            exports: Vec::new(),
            ps_inputs: Vec::new(),
            vs_params: Vec::new(),
            ps_primitive_id: false,
            gs_prim_export: false,
        };
        let mut dc_blob = Tier2PipelineStateBlob::default();
        dc_blob.negative_one_to_one = true;
        dc_blob.raster = Some(Tier2RasterState {
            depth_clamp_enable: true,
            depth_clip_enable: Some(true),
            provoking_vertex_last: true,
            ..Default::default()
        });
        let dc_gps = build_graphics_pipeline_state_with_kill(
            0x1000,
            0x2000,
            &dummy_bin,
            &dummy_bin,
            false,
            &dc_blob,
        )
        .unwrap();
        assert!(dc_gps.rasterizer.depth_clamp_enable);
        assert_eq!(dc_gps.rasterizer.depth_clip_enable, Some(true));
        assert!(dc_gps.rasterizer.negative_one_to_one);
        assert!(dc_gps.rasterizer.provoking_vertex_last);

        // 3. SPIR-V OpExecutionMode EarlyFragmentTests detector.
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(rspirv::spirv::Capability::Shader);
        b.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let void = b.type_void();
        let fn_ty = b.type_function(void, []);
        let f = b.begin_function(void, None, rspirv::spirv::FunctionControl::NONE, fn_ty).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(rspirv::spirv::ExecutionModel::Fragment, f, "main", []);
        let words_off = b.module_ref().clone().assemble();
        let spv_off: Vec<u8> = words_off.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert!(!spirv_has_early_fragment_tests(&spv_off));
        b.execution_mode(f, rspirv::spirv::ExecutionMode::EarlyFragmentTests, []);
        let words_on = b.module_ref().clone().assemble();
        let spv_on: Vec<u8> = words_on.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert!(spirv_has_early_fragment_tests(&spv_on));

        // 4. AS serialization header layout & pointer_count query resolve.
        let fake_bvh = vec![0xABu8; 256];
        let blas_vas = [0x1000_0000u64, 0x2000_0000u64];
        let ser = serialize_as_bytes(&fake_bvh, &blas_vas);
        assert_eq!(ser.len() as u64, serialized_as_byte_size(256, 2));
        assert_eq!(u64::from_le_bytes(ser[32..40].try_into().unwrap()), ser.len() as u64);
        assert_eq!(u64::from_le_bytes(ser[40..48].try_into().unwrap()), 256);
        assert_eq!(u64::from_le_bytes(ser[48..56].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(ser[56..64].try_into().unwrap()), 0x1000_0000);
        assert_eq!(u64::from_le_bytes(ser[64..72].try_into().unwrap()), 0x2000_0000);
        let ptr_raw = 2u64.to_le_bytes();
        let (rdy, vals, avail) = resolve_query_results(
            QueryType::AccelerationStructureSerializationBottomLevelPointers,
            &ptr_raw,
            &[true],
            0,
            1,
        )
        .unwrap();
        assert!(rdy);
        assert_eq!(vals, vec![2]);
        assert_eq!(avail, vec![1]);

        // 5. Null GENERAL shader group (VK_SHADER_UNUSED_KHR) packs local_id = u32::MAX.
        use aqueduct_gpu::ResourceId;
        let mut b_rg = rspirv::dr::Builder::new();
        b_rg.set_version(1, 4);
        b_rg.capability(rspirv::spirv::Capability::RayTracingKHR);
        b_rg.extension("SPV_KHR_ray_tracing");
        b_rg.memory_model(
            rspirv::spirv::AddressingModel::Logical,
            rspirv::spirv::MemoryModel::GLSL450,
        );
        let void_t = b_rg.type_void();
        let fn_t = b_rg.type_function(void_t, []);
        let rg_fn = b_rg
            .begin_function(void_t, None, rspirv::spirv::FunctionControl::NONE, fn_t)
            .unwrap();
        b_rg.begin_block(None).unwrap();
        b_rg.ret().unwrap();
        b_rg.end_function().unwrap();
        b_rg.entry_point(
            rspirv::spirv::ExecutionModel::RayGenerationKHR,
            rg_fn,
            "main",
            [],
        );
        let spv_rg: Vec<u8> = b_rg
            .module_ref()
            .clone()
            .assemble()
            .into_iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let req = RtPipelineCreatePayload {
            pipeline_id: ResourceId(77),
            flags: 0,
            stages: vec![aqueduct_gpu::payloads::RtShaderStageDesc {
                stage: 0x0100,
                shader_id: ResourceId(1),
                entry_point: "main".into(),
                spec_overrides: vec![],
            }],
            groups: vec![
                aqueduct_gpu::payloads::RtShaderGroupDesc {
                    group_type: 0,
                    general_shader: 0,
                    closest_hit_shader: u32::MAX,
                    any_hit_shader: u32::MAX,
                    intersection_shader: u32::MAX,
                },
                aqueduct_gpu::payloads::RtShaderGroupDesc {
                    group_type: 0,
                    general_shader: u32::MAX,
                    closest_hit_shader: u32::MAX,
                    any_hit_shader: u32::MAX,
                    intersection_shader: u32::MAX,
                },
            ],
            max_ray_recursion_depth: 1,
            state_blob: Vec::new(),
            robust_buffer_access: false,
        };
        let prep = PreparedRtPipeline::from_payload(&req, &[spv_rg]).unwrap();
        assert_eq!(
            prep.group_handles,
            vec![RtGroupHandleKind::RayGen(0), RtGroupHandleKind::Unused]
        );
        let (packed, stride) = pack_rt_handles(77, &prep.group_handles, 0, 2).unwrap();
        assert_eq!(stride, 32);
        assert_eq!(u32::from_le_bytes(packed[0..4].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(packed[32..36].try_into().unwrap()), u32::MAX);
    }

    #[test]
    fn wave37_blas_extract_supports_f16_snorm_and_vec2_vertex_formats() {
        let f16_1: u16 = 0x3c00; // 1.0
        let f16_0: u16 = 0x0000; // 0.0
        let f16_neg05: u16 = 0xb800; // -0.5

        let build_one = |fmt: u32, stride: u64, vtx_bytes: Vec<u8>, indexed: bool| -> [[f32; 3]; 3] {
            let idx_bytes: Vec<u8> = [0u32, 1, 2].into_iter().flat_map(u32::to_le_bytes).collect();
            let entry = BuildAsEntry {
                as_kind: AccelerationStructureKind::BottomLevel as u32,
                flags: 0,
                mode: 0,
                src_as_id: 0,
                dst_as_id: 1,
                scratch_address: 0x1000,
                geometries: vec![aqueduct_gpu::frame::BuildAsGeometry {
                    geometry_type: 0,
                    flags: 1,
                    vertex_format: fmt,
                    stride_or_array_of_pointers: stride,
                    max_vertex: 2,
                    index_type: if indexed { 1 } else { u32::MAX },
                    data_address: 0x1_0000,
                    index_address: if indexed { 0x2_0000 } else { 0 },
                    transform_address: 0,
                }],
                ranges: vec![aqueduct_gpu::frame::BuildAsRangeInfo {
                    primitive_count: 1,
                    primitive_offset: 0,
                    first_vertex: 0,
                    transform_offset: 0,
                }],
            };
            let geoms = extract_blas_geometries(&entry, &mut |va, sz| {
                let s = sz as usize;
                if va == 0x1_0000 {
                    Ok(vtx_bytes[..s].to_vec())
                } else if va == 0x2_0000 {
                    Ok(idx_bytes[..s].to_vec())
                } else {
                    Err(format!("unexpected va {va:#x}"))
                }
            })
            .unwrap();
            assert_eq!(geoms.len(), 1);
            assert_eq!(geoms[0].1.len(), 1);
            geoms[0].1[0].1
        };

        // 97: R16G16B16A16_SFLOAT (nopadding, stride 8)
        let mut vb97 = Vec::new();
        for [x, y, z, w] in [
            [f16_0, f16_0, f16_neg05, f16_1],
            [f16_1, f16_0, f16_neg05, f16_1],
            [f16_0, f16_1, f16_neg05, f16_1],
        ] {
            for h in [x, y, z, w] {
                vb97.extend_from_slice(&h.to_le_bytes());
            }
        }
        assert_eq!(
            build_one(97, 8, vb97, true),
            [[0.0, 0.0, -0.5], [1.0, 0.0, -0.5], [0.0, 1.0, -0.5]]
        );

        // 92: R16G16B16A16_SNORM
        let mut vb92 = Vec::new();
        for [x, y, z, w] in [
            [-32768i16, 0, 32767, 0],
            [32767, 0, -32767, 0],
            [0, 32767, 0, 0],
        ] {
            for s in [x, y, z, w] {
                vb92.extend_from_slice(&s.to_le_bytes());
            }
        }
        assert_eq!(
            build_one(92, 8, vb92, false),
            [[-1.0, 0.0, 1.0], [1.0, 0.0, -1.0], [0.0, 1.0, 0.0]]
        );

        // 83: R16G16_SFLOAT
        let mut vb83 = Vec::new();
        for [x, y] in [[f16_0, f16_0], [f16_1, f16_0], [f16_0, f16_1]] {
            vb83.extend_from_slice(&x.to_le_bytes());
            vb83.extend_from_slice(&y.to_le_bytes());
        }
        assert_eq!(
            build_one(83, 4, vb83, false),
            [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]
        );

        // 78: R16G16_SNORM
        let mut vb78 = Vec::new();
        for [x, y] in [[-32768i16, 0], [32767, 0], [0, -32767]] {
            vb78.extend_from_slice(&x.to_le_bytes());
            vb78.extend_from_slice(&y.to_le_bytes());
        }
        assert_eq!(
            build_one(78, 4, vb78, true),
            [[-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, -1.0, 0.0]]
        );

        // 103: R32G32_SFLOAT
        let mut vb103 = Vec::new();
        for [x, y] in [[0.0f32, 0.0], [2.5, 0.0], [0.0, -1.25]] {
            vb103.extend_from_slice(&x.to_le_bytes());
            vb103.extend_from_slice(&y.to_le_bytes());
        }
        assert_eq!(
            build_one(103, 8, vb103, false),
            [[0.0, 0.0, 0.0], [2.5, 0.0, 0.0], [0.0, -1.25, 0.0]]
        );
    }

    #[test]
    fn wave40_color_write_enable_mask_and_dynamic_vertex_input_conversion() {
        let mut atts = vec![
            BlendAttachmentState { color_write_mask: 0xf, ..Default::default() },
            BlendAttachmentState { color_write_mask: 0x3, ..Default::default() },
        ];
        // Mask disables attachment 0 and enables 1 and padded attachment 2, disables 3.
        apply_color_write_enable_mask(&mut atts, 4, 0b0110);
        assert_eq!(atts.len(), 4);
        assert_eq!(atts[0].color_write_mask, 0);
        assert_eq!(atts[1].color_write_mask, 0x3);
        assert_eq!(atts[2].color_write_mask, 0xf);
        assert_eq!(atts[3].color_write_mask, 0);

        use aqueduct_gpu::pipeline::{VertexAttributeDesc, VertexBindingDesc};
        let vi = VertexInputState {
            bindings: vec![
                VertexBindingDesc { binding: 0, stride: 16, per_instance: false },
                VertexBindingDesc { binding: 1, stride: 8, per_instance: true },
            ],
            attributes: vec![
                VertexAttributeDesc {
                    location: 0,
                    binding: 0,
                    format: WireVertexFormat::R32g32b32a32Sfloat,
                    offset: 0,
                },
                VertexAttributeDesc {
                    location: 1,
                    binding: 1,
                    format: WireVertexFormat::R32g32Uint,
                    offset: 0,
                },
            ],
        };
        let converted = convert_vertex_input_and_divisors(&vi, &[(1, 4)]).unwrap();
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0].divisor, 1);
        assert!(!converted[0].per_instance);
        assert_eq!(converted[1].divisor, 4);
        assert!(converted[1].per_instance);
    }
}

/// The GPU blit is on unless `ATRIUM_GPU_BLIT=0` (then every blit takes the
/// CPU path, as before).
pub(crate) fn gpu_blit_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ATRIUM_GPU_BLIT").map_or(true, |v| v != "0"))
}

/// Push constants of [`build_blit_compute_spv`], 11 words: the clipped
/// destination rectangle `dx0, dy0, dw, dh` (i32); the source coordinate of
/// a destination pixel centre `sx = ax * x + bx`, `sy = ay * y + by` (f32);
/// the last source texel `max_x, max_y` (i32); flags: bit 0 linear filter,
/// bit 1 encode RGB to sRGB before the store (the destination is sRGB and
/// bound as its UNORM alias, since image stores do not encode).
pub(crate) const BLIT_PUSH_WORDS: usize = 11;

/// Build compute SPIR-V for `vkCmdBlitImage` between float or normalized
/// colour formats: source at `(0, 0)` read with `texelFetch` (the hardware
/// decodes its format, sRGB included), destination storage image at
/// `(0, 1)` (the store converts to its format). Nearest takes
/// `clamp(floor(s), 0, max)`; linear blends the four texels around
/// `clamp(s - 0.5, 0, max)`, as the CPU path does. 8x8 threads.
pub(crate) fn build_blit_compute_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
        FunctionControl, ImageFormat as SpvImageFormat, ImageOperands, MemoryModel,
        SelectionControl, StorageClass,
    };

    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let glsl = b.ext_inst_import("GLSL.std.450");
    const FLOOR: u32 = 8;
    const POW: u32 = 26;
    const SMIN: u32 = 39;
    const FCLAMP: u32 = 43;

    let void = b.type_void();
    let bool_ty = b.type_bool();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let ivec2 = b.type_vector(i32_ty, 2);
    let uvec3 = b.type_vector(u32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let fn_void = b.type_function(void, vec![]);

    let src_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, SpvImageFormat::Unknown, None);
    let dst_img_ty = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 2, SpvImageFormat::Rgba8, None);
    let ptr_src = b.type_pointer(None, StorageClass::UniformConstant, src_img_ty);
    let ptr_dst = b.type_pointer(None, StorageClass::UniformConstant, dst_img_ty);
    let src_var = b.variable(ptr_src, None, StorageClass::UniformConstant, None);
    b.decorate(src_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(src_var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let dst_var = b.variable(ptr_dst, None, StorageClass::UniformConstant, None);
    b.decorate(dst_var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(dst_var, Decoration::Binding, vec![Operand::LiteralBit32(1)]);

    let members = vec![i32_ty, i32_ty, i32_ty, i32_ty, f32_ty, f32_ty, f32_ty, f32_ty, i32_ty, i32_ty, u32_ty];
    let push_st = b.type_struct(members.clone());
    b.decorate(push_st, Decoration::Block, vec![]);
    for m in 0..BLIT_PUSH_WORDS as u32 {
        b.member_decorate(push_st, m, Decoration::Offset, vec![Operand::LiteralBit32(m * 4)]);
    }
    let ptr_push_st = b.type_pointer(None, StorageClass::PushConstant, push_st);
    let ptr_push_i32 = b.type_pointer(None, StorageClass::PushConstant, i32_ty);
    let ptr_push_f32 = b.type_pointer(None, StorageClass::PushConstant, f32_ty);
    let ptr_push_u32 = b.type_pointer(None, StorageClass::PushConstant, u32_ty);
    let push_var = b.variable(ptr_push_st, None, StorageClass::PushConstant, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c_u: Vec<_> = (0..BLIT_PUSH_WORDS as u32).map(|i| b.constant_bit32(u32_ty, i)).collect();
    let c_i0 = b.constant_bit32(i32_ty, 0);
    let c_i1 = b.constant_bit32(i32_ty, 1);
    let c_u0 = b.constant_bit32(u32_ty, 0);
    let c_u1 = b.constant_bit32(u32_ty, 1);
    let c_u2 = b.constant_bit32(u32_ty, 2);
    let f = |b: &mut Builder, v: f32| b.constant_bit32(f32_ty, v.to_bits());
    let c_f0 = f(&mut b, 0.0);
    let c_f1 = f(&mut b, 1.0);
    let c_half = f(&mut b, 0.5);
    let c_lin_cut = f(&mut b, 0.003_130_8);
    let c_1292 = f(&mut b, 12.92);
    let c_1055 = f(&mut b, 1.055);
    let c_0055 = f(&mut b, 0.055);
    let c_inv24 = f(&mut b, 1.0 / 2.4);

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_void).expect("begin_function");
    b.begin_block(None).expect("entry block");

    let load_i = |b: &mut Builder, k: usize| {
        let p = b.access_chain(ptr_push_i32, None, push_var, vec![c_u[k]]).unwrap();
        b.load(i32_ty, None, p, None, vec![]).unwrap()
    };
    let load_f = |b: &mut Builder, k: usize| {
        let p = b.access_chain(ptr_push_f32, None, push_var, vec![c_u[k]]).unwrap();
        b.load(f32_ty, None, p, None, vec![]).unwrap()
    };
    let gid = b.load(uvec3, None, gid_var, None, vec![]).unwrap();
    let gx_u = b.composite_extract(u32_ty, None, gid, vec![0]).unwrap();
    let gy_u = b.composite_extract(u32_ty, None, gid, vec![1]).unwrap();
    let dw = load_i(&mut b, 2);
    let dh = load_i(&mut b, 3);
    let dw_u = b.bitcast(u32_ty, None, dw).unwrap();
    let dh_u = b.bitcast(u32_ty, None, dh).unwrap();
    let in_x = b.u_less_than(bool_ty, None, gx_u, dw_u).unwrap();
    let in_y = b.u_less_than(bool_ty, None, gy_u, dh_u).unwrap();
    let in_bounds = b.logical_and(bool_ty, None, in_x, in_y).unwrap();
    let then_blk = b.id();
    let merge_blk = b.id();
    b.selection_merge(merge_blk, SelectionControl::NONE).unwrap();
    b.branch_conditional(in_bounds, then_blk, merge_blk, vec![]).unwrap();
    b.begin_block(Some(then_blk)).unwrap();

    let gx = b.bitcast(i32_ty, None, gx_u).unwrap();
    let gy = b.bitcast(i32_ty, None, gy_u).unwrap();
    let dx0 = load_i(&mut b, 0);
    let dy0 = load_i(&mut b, 1);
    let dx = b.i_add(i32_ty, None, dx0, gx).unwrap();
    let dy = b.i_add(i32_ty, None, dy0, gy).unwrap();
    let flags = {
        let p = b.access_chain(ptr_push_u32, None, push_var, vec![c_u[10]]).unwrap();
        b.load(u32_ty, None, p, None, vec![]).unwrap()
    };
    let lin_bit = b.bitwise_and(u32_ty, None, flags, c_u1).unwrap();
    let linear = b.i_not_equal(bool_ty, None, lin_bit, c_u0).unwrap();
    let enc_bit = b.bitwise_and(u32_ty, None, flags, c_u2).unwrap();
    let encode = b.i_not_equal(bool_ty, None, enc_bit, c_u0).unwrap();

    // One axis: (texel 0, texel 1, weight of texel 1).
    let axis = |b: &mut Builder, d: u32, a_k: usize, b_k: usize, max_k: usize| -> (u32, u32, u32) {
        let df = b.convert_s_to_f(f32_ty, None, d).unwrap();
        let centre = b.f_add(f32_ty, None, df, c_half).unwrap();
        let a = load_f(b, a_k);
        let o = load_f(b, b_k);
        let m = b.f_mul(f32_ty, None, a, centre).unwrap();
        let s = b.f_add(f32_ty, None, m, o).unwrap();
        let max_i = load_i(b, max_k);
        let max_f = b.convert_s_to_f(f32_ty, None, max_i).unwrap();
        // Nearest.
        let fl = b.ext_inst(f32_ty, None, glsl, FLOOR, vec![Operand::IdRef(s)]).unwrap();
        let nc = b.ext_inst(f32_ty, None, glsl, FCLAMP, vec![Operand::IdRef(fl), Operand::IdRef(c_f0), Operand::IdRef(max_f)]).unwrap();
        let n = b.convert_f_to_s(i32_ty, None, nc).unwrap();
        // Linear.
        let sm = b.f_sub(f32_ty, None, s, c_half).unwrap();
        let lc = b.ext_inst(f32_ty, None, glsl, FCLAMP, vec![Operand::IdRef(sm), Operand::IdRef(c_f0), Operand::IdRef(max_f)]).unwrap();
        let l0f = b.ext_inst(f32_ty, None, glsl, FLOOR, vec![Operand::IdRef(lc)]).unwrap();
        let t = b.f_sub(f32_ty, None, lc, l0f).unwrap();
        let l0 = b.convert_f_to_s(i32_ty, None, l0f).unwrap();
        let l0p = b.i_add(i32_ty, None, l0, c_i1).unwrap();
        let l1 = b.ext_inst(i32_ty, None, glsl, SMIN, vec![Operand::IdRef(l0p), Operand::IdRef(max_i)]).unwrap();
        let x0 = b.select(i32_ty, None, linear, l0, n).unwrap();
        let x1 = b.select(i32_ty, None, linear, l1, n).unwrap();
        (x0, x1, t)
    };
    let (x0, x1, tx) = axis(&mut b, dx, 4, 5, 8);
    let (y0, y1, ty) = axis(&mut b, dy, 6, 7, 9);

    let src_img = b.load(src_img_ty, None, src_var, None, vec![]).unwrap();
    let fetch = |b: &mut Builder, x: u32, y: u32| {
        let c = b.composite_construct(ivec2, None, vec![x, y]).unwrap();
        b.image_fetch(vec4, None, src_img, c, Some(ImageOperands::LOD), vec![Operand::IdRef(c_i0)]).unwrap()
    };
    let p00 = fetch(&mut b, x0, y0);
    let p10 = fetch(&mut b, x1, y0);
    let p01 = fetch(&mut b, x0, y1);
    let p11 = fetch(&mut b, x1, y1);
    let mut out = Vec::new();
    for c in 0..4u32 {
        let e = |b: &mut Builder, p: u32| b.composite_extract(f32_ty, None, p, vec![c]).unwrap();
        let (a00, a10, a01, a11) = (e(&mut b, p00), e(&mut b, p10), e(&mut b, p01), e(&mut b, p11));
        let lerp = |b: &mut Builder, p: u32, q: u32, t: u32| {
            let d = b.f_sub(f32_ty, None, q, p).unwrap();
            let m = b.f_mul(f32_ty, None, d, t).unwrap();
            b.f_add(f32_ty, None, p, m).unwrap()
        };
        let top = lerp(&mut b, a00, a10, tx);
        let bot = lerp(&mut b, a01, a11, tx);
        let l = lerp(&mut b, top, bot, ty);
        // Nearest keeps the texel exactly (no lerp, which would turn an
        // infinite texel into NaN).
        let v = b.select(f32_ty, None, linear, l, a00).unwrap();
        if c == 3 {
            out.push(v);
            continue;
        }
        let cl = b.ext_inst(f32_ty, None, glsl, FCLAMP, vec![Operand::IdRef(v), Operand::IdRef(c_f0), Operand::IdRef(c_f1)]).unwrap();
        let lo = b.f_mul(f32_ty, None, cl, c_1292).unwrap();
        let pw = b.ext_inst(f32_ty, None, glsl, POW, vec![Operand::IdRef(cl), Operand::IdRef(c_inv24)]).unwrap();
        let hm = b.f_mul(f32_ty, None, pw, c_1055).unwrap();
        let hi = b.f_sub(f32_ty, None, hm, c_0055).unwrap();
        let small = b.f_ord_less_than_equal(bool_ty, None, cl, c_lin_cut).unwrap();
        let s = b.select(f32_ty, None, small, lo, hi).unwrap();
        out.push(b.select(f32_ty, None, encode, s, v).unwrap());
    }
    let texel = b.composite_construct(vec4, None, out).unwrap();
    let dst_img = b.load(dst_img_ty, None, dst_var, None, vec![]).unwrap();
    let dc = b.composite_construct(ivec2, None, vec![dx, dy]).unwrap();
    b.image_write(dst_img, dc, texel, None, vec![]).unwrap();
    b.branch(merge_blk).unwrap();
    b.begin_block(Some(merge_blk)).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![src_var, dst_var, push_var, gid_var]);
    b.execution_mode(main, ExecutionMode::LocalSize, [8u32, 8, 1]);
    let _ = members;
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

/// The destination formats the GPU blit stores: one store per texel in the
/// format's own channel order (no swizzled BGRA), not snorm (a store of -1.0
/// would turn a raw -128 into -127), and sRGB only as `Rgba8Srgb`, stored
/// through its UNORM alias with the shader's encode. Returns the store
/// format and whether to encode.
pub(crate) fn gpu_blit_store_format(dst: DirectImageKind) -> Option<(CmdImageFormat, bool)> {
    use CmdImageFormat as F;
    let DirectImageKind::Color { desc_format, .. } = dst else {
        return None;
    };
    match desc_format {
        F::Rgba8Srgb => Some((F::Rgba8Unorm, true)),
        F::R8Unorm | F::Rg8Unorm | F::Rgba8Unorm | F::Rgb10A2Unorm | F::R16Unorm | F::Rg16Unorm
        | F::Rgba16Unorm | F::R16Sfloat | F::Rg16Sfloat | F::Rgba16F | F::R32Float | F::Rg32Sfloat
        | F::Rgba32F => Some((desc_format, false)),
        _ => None,
    }
}

/// The source formats the GPU blit reads: those the CPU path converts
/// through floats (the hardware decodes them on `texelFetch`), but not
/// snorm when the copy is within one format (raw -128 must stay -128).
pub(crate) fn gpu_blit_source_ok(src: DirectImageKind, dst: DirectImageKind) -> bool {
    use CmdImageFormat as F;
    if !matches!(src, DirectImageKind::Color { .. }) || !supports_rgba_texel(src) {
        return false;
    }
    let snorm = matches!(
        src.desc_format(),
        Some(F::R8Snorm | F::Rg8Snorm | F::Rgba8Snorm | F::R16Snorm | F::Rg16Snorm | F::Rgba16Snorm)
    );
    !(snorm && src == dst)
}

/// Push words for one blit region on the GPU: `None` when the clipped
/// destination rectangle is empty (the CPU path skips it too).
#[allow(clippy::too_many_arguments)]
pub(crate) fn gpu_blit_push(reg: &ImageBlitRegion, sw: u32, sh: u32, dw_img: u32, dh_img: u32, filter: u32, encode: bool) -> Option<[u32; BLIT_PUSH_WORDS]> {
    let dx0 = (reg.dst_bounds[0].min(reg.dst_bounds[2]).max(0) as u32).min(dw_img);
    let dy0 = (reg.dst_bounds[1].min(reg.dst_bounds[3]).max(0) as u32).min(dh_img);
    let dx1 = (reg.dst_bounds[0].max(reg.dst_bounds[2]).max(0) as u32).min(dw_img);
    let dy1 = (reg.dst_bounds[1].max(reg.dst_bounds[3]).max(0) as u32).min(dh_img);
    let dst_x_span = f64::from(reg.dst_bounds[2]) - f64::from(reg.dst_bounds[0]);
    let dst_y_span = f64::from(reg.dst_bounds[3]) - f64::from(reg.dst_bounds[1]);
    let src_x_span = f64::from(reg.src_bounds[2]) - f64::from(reg.src_bounds[0]);
    let src_y_span = f64::from(reg.src_bounds[3]) - f64::from(reg.src_bounds[1]);
    if dx1 <= dx0 || dy1 <= dy0 || dst_x_span == 0.0 || dst_y_span == 0.0 || src_x_span == 0.0 || src_y_span == 0.0 || sw == 0 || sh == 0 {
        return None;
    }
    // s = s0 + (x - d0) / dspan * sspan = ax * x + bx.
    let ax = src_x_span / dst_x_span;
    let ay = src_y_span / dst_y_span;
    let bx = f64::from(reg.src_bounds[0]) - f64::from(reg.dst_bounds[0]) * ax;
    let by = f64::from(reg.src_bounds[1]) - f64::from(reg.dst_bounds[1]) * ay;
    Some([
        dx0,
        dy0,
        dx1 - dx0,
        dy1 - dy0,
        (ax as f32).to_bits(),
        (bx as f32).to_bits(),
        (ay as f32).to_bits(),
        (by as f32).to_bits(),
        sw - 1,
        sh - 1,
        u32::from(filter == 1) | u32::from(encode) << 1,
    ])
}
