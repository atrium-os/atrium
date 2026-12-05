//! Host-testable Wave A planners, descriptor packers, BVH8 builders, and RT
//! pipeline helpers for [`super::direct`].
//!
//! All code in this module is pure Rust with zero FreeBSD kernel dependencies
//! so it compiles and runs in unit tests on both macOS and FreeBSD.

#![cfg_attr(not(target_os = "freebsd"), allow(dead_code))]

use aqueduct_gpu::frame::{
    BuildAsEntry, CopyBufferCmd, DescriptorWrite, IndexType as WireIndexType, MAX_COPY_REGIONS,
};
use aqueduct_gpu::payloads::{
    AccelerationStructureKind, AsBuildSizesPayload, AsBuildSizesResponse,
    RtPipelineCreatePayload, SamplerCreatePayload,
};
use aqueduct_gpu::{
    Tier2BlendFactor, Tier2BlendOp, Tier2BlendState, Tier2CompareOp, Tier2CullMode,
    Tier2DepthState, Tier2FrontFace, Tier2PipelineStateBlob, Tier2PrimitiveTopology,
    Tier2StencilOp, Tier2StencilOpState, VertexFormat as WireVertexFormat,
};
use atrium_gir::build::build as gir_build;
use atrium_gir::passes::optimize as gir_optimize;
use atrium_gir::{Function, Interp, Node, Op, Stage};
use atrium_rdna4_cmd::descriptors::{
    build_image_descriptor, build_sampler_descriptor, bvh_rsrc_descriptor,
    DescriptorTableBuilder, DescriptorTableLayout, ImageDescParams, ImageFormat as CmdImageFormat,
    ImageUsage, SamplerAddressMode, SamplerDescParams, SamplerFilter, SamplerMipmapMode,
};
use atrium_rdna4_cmd::graphics::{
    BlendAttachmentState, BlendFactor, BlendOp, ColorFormat, CompareOp, CullMode, DepthBiasState,
    DepthStencilFormat, DepthStencilState, FrontFace, GraphicsPipelineState, IndexType,
    PrimitiveTopology, RasterizerState, StencilFaceState, StencilOp, VaryingDesc, VaryingInterp,
};
use atrium_rdna4_compiler::{
    compile_rt_uber_kernel_with_bounds, rt::RtHitGroup, rt::RtPipelineDesc, rt::RtSbtConfig,
    vertex_fetch, Abi, Binary, Options as CompilerOptions,
};
use atrium_rdna4_rt::{
    build_blas, build_tlas, BuildOptions, BuildQuality, BuiltBvh, InstanceInput, TriangleInput,
    ACCEL_HEADER_BYTES, INVALID_NODE, MAX_INSTANCES, MAX_PRIMITIVES, NODE_ALIGN_BYTES,
};
use atrium_spv_frontend::{translate_with_options, Options as SpvOptions};
use std::collections::HashMap;

pub(crate) const RT_HANDLE_SIZE: u32 = 32;
pub(crate) const MAX_RT_STAGES: usize = 256;
pub(crate) const MAX_RT_GROUPS: usize = 256;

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
        z_bpp: u32,
        has_stencil: bool,
    },
}

impl DirectImageKind {
    pub fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Color { bpp, .. } | Self::StorageOnly { bpp, .. } => bpp,
            Self::DepthStencil { z_bpp, .. } => z_bpp,
        }
    }

    pub fn color_format(self) -> Option<ColorFormat> {
        match self {
            Self::Color { cb_format, .. } => Some(cb_format),
            _ => None,
        }
    }

    pub fn desc_format(self) -> Option<CmdImageFormat> {
        match self {
            Self::Color { desc_format, .. } | Self::StorageOnly { desc_format, .. } => {
                Some(desc_format)
            }
            Self::DepthStencil { .. } => None,
        }
    }

    pub fn depth_format(self) -> Option<DepthStencilFormat> {
        match self {
            Self::DepthStencil { db_format, .. } => Some(db_format),
            _ => None,
        }
    }
}

/// Map a Vulkan `VkFormat` integer to [`DirectImageKind`].
pub(crate) fn vk_format_to_image_kind(vk_format: u32) -> Result<DirectImageKind, String> {
    match vk_format {
        37 => Ok(DirectImageKind::Color {
            cb_format: ColorFormat::Rgba8Unorm,
            desc_format: CmdImageFormat::Rgba8Unorm,
            bpp: 4,
            is_srgb: false,
        }),
        43 => Ok(DirectImageKind::Color {
            cb_format: ColorFormat::Rgba8Srgb,
            desc_format: CmdImageFormat::Rgba8Srgb,
            bpp: 4,
            is_srgb: true,
        }),
        44 => Ok(DirectImageKind::Color {
            cb_format: ColorFormat::Bgra8Unorm,
            desc_format: CmdImageFormat::Bgra8Unorm,
            bpp: 4,
            is_srgb: false,
        }),
        50 => Ok(DirectImageKind::Color {
            cb_format: ColorFormat::Bgra8Unorm,
            desc_format: CmdImageFormat::Bgra8Unorm,
            bpp: 4,
            is_srgb: true,
        }),
        97 => Ok(DirectImageKind::Color {
            cb_format: ColorFormat::Rgba16F,
            desc_format: CmdImageFormat::Rgba16F,
            bpp: 8,
            is_srgb: false,
        }),
        109 => Ok(DirectImageKind::Color {
            cb_format: ColorFormat::Rgba32F,
            desc_format: CmdImageFormat::Rgba32F,
            bpp: 16,
            is_srgb: false,
        }),
        98 => Ok(DirectImageKind::StorageOnly {
            desc_format: CmdImageFormat::R32Uint,
            bpp: 4,
        }),
        100 => Ok(DirectImageKind::StorageOnly {
            desc_format: CmdImageFormat::R32Float,
            bpp: 4,
        }),
        126 => Ok(DirectImageKind::DepthStencil {
            db_format: DepthStencilFormat::D32Sfloat,
            z_bpp: 4,
            has_stencil: false,
        }),
        129 => Ok(DirectImageKind::DepthStencil {
            db_format: DepthStencilFormat::D24UnormS8Uint,
            z_bpp: 4,
            has_stencil: true,
        }),
        130 => Ok(DirectImageKind::DepthStencil {
            db_format: DepthStencilFormat::D32SfloatS8Uint,
            z_bpp: 4,
            has_stencil: true,
        }),
        other => Err(format!("unsupported VkFormat {other} on RDNA4 direct backend")),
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
            other => Err(format!("unsupported sampler address mode {other}")),
        }
    };
    if !req.min_lod.is_finite() || !req.max_lod.is_finite() {
        return Err("non-finite sampler LOD bounds".into());
    }
    if req.min_lod > req.max_lod {
        return Err(format!(
            "sampler min_lod ({}) > max_lod ({})",
            req.min_lod, req.max_lod
        ));
    }
    if !req.max_anisotropy.is_finite() || req.max_anisotropy < 0.0 || req.max_anisotropy > 1.0 {
        return Err(format!(
            "unsupported sampler max_anisotropy {}",
            req.max_anisotropy
        ));
    }
    if req.compare_enable != 0 {
        return Err("depth-comparison samplers unsupported on RDNA4 direct backend".into());
    }
    let min_lod = req.min_lod.clamp(0.0, 17.0);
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
        lod_bias: 0.0,
        unnormalized_coords: false,
    })
    .map_err(|e| e.to_string())
}

/// Metadata required to build an 8-dword `SQ_IMG_RSRC` for a resident image.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageDescSource {
    pub va: u64,
    pub width: u32,
    pub height: u32,
    pub pitch_bytes: u32,
    pub format: CmdImageFormat,
}

/// Metadata required to build a 4-dword BVH8 `SQ_IMG_RSRC`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AccelDescSource {
    pub va: u64,
    pub size_bytes: u64,
}

/// Bound descriptors per `(set, binding)` inside a frame stream.
#[derive(Debug, Default, Clone)]
pub(crate) struct BoundDescriptors {
    pub buffers: HashMap<(u32, u32), u64>,
    pub images: HashMap<(u32, u32), (u32, ImageUsage)>,
    pub samplers: HashMap<(u32, u32), u32>,
    pub accels: HashMap<(u32, u32), u32>,
}

impl BoundDescriptors {
    /// Apply one decoded [`DescriptorWrite`] in descriptor `set`.
    pub fn apply_write(
        &mut self,
        set: u32,
        w: &DescriptorWrite,
        resolve_buf_va: impl Fn(u32, u64) -> Result<u64, String>,
    ) -> Result<(), String> {
        use aqueduct_gpu::frame::{
            DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR, DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
            DESCRIPTOR_TYPE_SAMPLED_IMAGE, DESCRIPTOR_TYPE_SAMPLER, DESCRIPTOR_TYPE_STORAGE_BUFFER,
            DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC, DESCRIPTOR_TYPE_STORAGE_IMAGE,
            DESCRIPTOR_TYPE_UNIFORM_BUFFER, DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC,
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
                self.samplers.insert(key, w.sampler_id);
            }
            DESCRIPTOR_TYPE_SAMPLED_IMAGE => {
                if w.image_id == 0 {
                    return Err("SAMPLED_IMAGE descriptor write missing image_id".into());
                }
                self.images.insert(key, (w.image_id, ImageUsage::Sampled));
            }
            DESCRIPTOR_TYPE_STORAGE_IMAGE => {
                if w.image_id == 0 {
                    return Err("STORAGE_IMAGE descriptor write missing image_id".into());
                }
                self.images.insert(key, (w.image_id, ImageUsage::Storage));
            }
            DESCRIPTOR_TYPE_UNIFORM_BUFFER
            | DESCRIPTOR_TYPE_STORAGE_BUFFER
            | DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC
            | DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC => {
                if w.buffer_id == 0 {
                    return Err("buffer descriptor write missing buffer_id".into());
                }
                let va = resolve_buf_va(w.buffer_id, w.offset)?;
                self.buffers.insert(key, va);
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
    let layout = DescriptorTableLayout::try_new(
        abi.buffers.len(),
        abi.images.len(),
        abi.samplers.len(),
        abi.accel_structs.len(),
    )
    .map_err(|e| e.to_string())?;
    debug_assert_eq!(layout.try_total_bytes().ok(), Some(abi.desc_table_bytes() as usize));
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
        let &(img_id, usage) = bound
            .images
            .get(&(set, binding))
            .ok_or_else(|| format!("missing image binding ({set}, {binding})"))?;
        let info = lookup_image(img_id)?;
        let desc = build_image_descriptor(&ImageDescParams {
            va: info.va,
            width: info.width,
            height: info.height,
            format: info.format,
            pitch_bytes: info.pitch_bytes,
            usage,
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

    Ok(tb.into_bytes())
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

/// Pack VS user SGPRs (`SPI_SHADER_USER_DATA_GS_0..15`, max 16 dwords).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_vs_user_sgprs(
    abi: &Abi,
    rings_va: u64,
    base_vertex: u32,
    base_instance: u32,
    buffers: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
    vb_single_or_table_va: Option<u64>,
) -> Result<Vec<u32>, String> {
    let mut sgprs = Vec::with_capacity(abi.user_sgprs() as usize);
    if abi.vs_params > 0 {
        sgprs.extend_from_slice(&attr_ring_descriptor(rings_va, abi.vs_params));
    }
    sgprs.push(base_vertex);
    sgprs.push(base_instance);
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
    if abi.push {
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
    buffers: &HashMap<(u32, u32), u64>,
    desc_table_va: Option<u64>,
    push_va: Option<u64>,
) -> Result<Vec<u32>, String> {
    let mut sgprs = Vec::with_capacity(abi.user_sgprs() as usize);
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
    if abi.push {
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

/// Convert [`Tier2PipelineStateBlob`] vertex input descriptions to compiler attributes.
pub(crate) fn convert_vertex_attributes(
    blob: &Tier2PipelineStateBlob,
) -> Result<Vec<vertex_fetch::VertexAttribute>, String> {
    blob.vertex_input.validate()?;
    if blob.vertex_input.bindings.len() > vertex_fetch::MAX_VERTEX_BINDINGS as usize {
        return Err(format!(
            "vertex binding count {} exceeds max {}",
            blob.vertex_input.bindings.len(),
            vertex_fetch::MAX_VERTEX_BINDINGS
        ));
    }
    let mut out = Vec::with_capacity(blob.vertex_input.attributes.len());
    for attr in &blob.vertex_input.attributes {
        let bind = blob
            .vertex_input
            .bindings
            .iter()
            .find(|b| b.binding == attr.binding)
            .ok_or_else(|| format!("missing vertex binding {}", attr.binding))?;
        let vk_fmt = match attr.format {
            WireVertexFormat::R32Sfloat => vertex_fetch::FORMAT_R32_SFLOAT,
            WireVertexFormat::R32g32Sfloat => vertex_fetch::FORMAT_R32G32_SFLOAT,
            WireVertexFormat::R32g32b32Sfloat => vertex_fetch::FORMAT_R32G32B32_SFLOAT,
            WireVertexFormat::R32g32b32a32Sfloat => vertex_fetch::FORMAT_R32G32B32A32_SFLOAT,
            WireVertexFormat::R8g8b8a8Unorm => vertex_fetch::FORMAT_R8G8B8A8_UNORM,
            WireVertexFormat::R16g16Sfloat => vertex_fetch::FORMAT_R16G16_SFLOAT,
            WireVertexFormat::R16g16b16a16Sfloat => vertex_fetch::FORMAT_R16G16B16A16_SFLOAT,
            WireVertexFormat::A2b10g10r10Unorm => {
                return Err("A2B10G10R10_UNORM vertex format unsupported on RDNA4".into())
            }
        };
        out.push(vertex_fetch::VertexAttribute {
            location: attr.location,
            binding: attr.binding,
            format: vk_fmt,
            offset: attr.offset,
            stride: bind.stride,
            per_instance: bind.per_instance,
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

fn gir_uses_kill(func: &Function) -> bool {
    fn walk(nodes: &[Node]) -> bool {
        nodes.iter().any(|n| match n {
            Node::Inst(i) => matches!(i.op, Op::Discard | Op::Demote),
            Node::If { then, els, .. } => walk(then) || walk(els),
            Node::Loop { body, .. } => walk(body),
        })
    }
    walk(&func.body)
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
    let mut varyings = Vec::with_capacity(fs_bin.ps_inputs.len());
    for &(loc, interp) in &fs_bin.ps_inputs {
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

    let topology = match state.topology {
        Tier2PrimitiveTopology::PointList => PrimitiveTopology::PointList,
        Tier2PrimitiveTopology::LineList => PrimitiveTopology::LineList,
        Tier2PrimitiveTopology::LineStrip => PrimitiveTopology::LineStrip,
        Tier2PrimitiveTopology::TriangleList => PrimitiveTopology::TriangleList,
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
            rasterizer_discard_enable: r.rasterizer_discard,
            ..RasterizerState::default()
        },
        None => RasterizerState::default(),
    };

    let depth_bias = match &state.raster {
        Some(r) if r.depth_bias_enable => {
            if !r.depth_bias_constant_factor.is_finite()
                || !r.depth_bias_clamp.is_finite()
                || !r.depth_bias_slope_factor.is_finite()
            {
                return Err("non-finite depth_bias state".into());
            }
            Some(DepthBiasState {
                constant_factor: r.depth_bias_constant_factor,
                clamp: r.depth_bias_clamp,
                slope_factor: r.depth_bias_slope_factor,
            })
        }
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

    let ps_writes_depth = state.fs_writes_depth || fs_bin.exports.iter().any(|&(t, _)| t == 8);
    let ps_uses_kill = gir_uses_kill(fs_func);

    Ok(GraphicsPipelineState {
        vs_va,
        ps_va,
        vs_vgprs: vs_bin.vgprs.max(1),
        ps_vgprs: fs_bin.vgprs.max(1),
        vs_lds_bytes: vs_bin.lds_bytes,
        ps_lds_bytes: fs_bin.lds_bytes,
        vs_scratch: vs_bin.scratch_dwords > 0,
        ps_scratch: fs_bin.scratch_dwords > 0,
        vs_user_sgprs: Vec::new(),
        ps_user_sgprs: Vec::new(),
        vs_export_count: vs_bin.abi.vs_params,
        varyings,
        ps_input_ena: fs_bin.ps_input_ena,
        ps_writes_depth,
        ps_uses_kill,
        vs_base_vertex_sgpr_offset: Some(vs_bin.abi.attr_ring_sgprs()),
        topology,
        primitive_restart_enable: state.primitive_restart_enable,
        primitive_restart_index: u32::MAX,
        rasterizer,
        depth_stencil: ds,
        blend_attachments,
        blend_constants: [0.0; 4],
    })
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
}

impl DynamicGraphicsOverrides {
    pub fn apply_to(&self, state: &mut GraphicsPipelineState) {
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
                state.depth_stencil.depth_bias =
                    Some(self.depth_bias.unwrap_or(state.depth_stencil.depth_bias.unwrap_or_default()));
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
    }
}

/// Decoded `FrameOp::BeginRenderPass` body (supports 8B, 12B, and 44B variants).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParsedBeginRenderPass {
    pub target_image_id: u32,
    pub clear_rgba8: [u8; 4],
    pub clear_f32: [f32; 4],
    pub preserve: bool,
    pub area: Option<(u32, u32, u32, u32)>,
}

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
            Ok(ParsedBeginRenderPass {
                target_image_id: tid,
                clear_rgba8: rgba8,
                clear_f32,
                preserve: flags & 1 != 0,
                area: None,
            })
        }
        44 => {
            let mut w = [0u32; 11];
            for (i, dst) in w.iter_mut().enumerate() {
                let o = i * 4;
                *dst = u32::from_le_bytes([body[o], body[o + 1], body[o + 2], body[o + 3]]);
            }
            let clear_f32 = [
                f32::from_bits(w[3]),
                f32::from_bits(w[4]),
                f32::from_bits(w[5]),
                f32::from_bits(w[6]),
            ];
            let clear_rgba8 = clear_f32.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            Ok(ParsedBeginRenderPass {
                target_image_id: w[0],
                clear_rgba8,
                clear_f32,
                preserve: w[2] & 1 != 0,
                area: Some((w[7], w[8], w[9], w[10])),
            })
        }
        n => Err(format!("BeginRenderPass unexpected body length {n}")),
    }
}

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

#[derive(Debug, Clone, Copy)]
pub(crate) struct BufferImageCopyRegion {
    pub buffer_offset: u64,
    pub buffer_row_length: u32,
    pub img_x: u32,
    pub img_y: u32,
    pub extent_w: u32,
    pub extent_h: u32,
}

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
        let raw_x = i32::from_le_bytes([reg[32], reg[33], reg[34], reg[35]]);
        let raw_y = i32::from_le_bytes([reg[36], reg[37], reg[38], reg[39]]);
        if raw_x < 0 || raw_y < 0 {
            return Err(format!("{op_name} negative image offset ({raw_x}, {raw_y})"));
        }
        let extent_w = u32::from_le_bytes([reg[44], reg[45], reg[46], reg[47]]);
        let extent_h = u32::from_le_bytes([reg[48], reg[49], reg[50], reg[51]]);
        regions.push(BufferImageCopyRegion {
            buffer_offset,
            buffer_row_length,
            img_x: raw_x as u32,
            img_y: raw_y as u32,
            extent_w,
            extent_h,
        });
    }
    Ok((id0, id1, regions))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ImageBlitRegion {
    pub src_bounds: [i32; 4], // [x0, y0, x1, y1]
    pub dst_bounds: [i32; 4], // [x0, y0, x1, y1]
}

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
        if src_mip != 0 || dst_mip != 0 {
            return Err("Blit mip levels != 0 unsupported".into());
        }
        if src_base_layer != 0
            || dst_base_layer != 0
            || src_layer_count != 1
            || dst_layer_count != 1
        {
            return Err("Blit array layers != 1 unsupported".into());
        }
        if src_z0 < 0 || src_z1 > 1 || src_z0 > src_z1 || dst_z0 < 0 || dst_z1 > 1 || dst_z0 > dst_z1 {
            return Err("Blit 3D Z slice unsupported".into());
        }
        regions.push(ImageBlitRegion {
            src_bounds: [rd_i32(r, 16), rd_i32(r, 20), rd_i32(r, 28), rd_i32(r, 32)],
            dst_bounds: [rd_i32(r, 56), rd_i32(r, 60), rd_i32(r, 68), rd_i32(r, 72)],
        });
    }
    Ok((src_id, dst_id, filter, regions))
}

/// Perform nearest-neighbor pixel blit for one [`ImageBlitRegion`], clamping bounds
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
    if sw == 0 || sh == 0 || dw_img == 0 || dh_img == 0 || bpp == 0 {
        return Err("Blit zero-sized image or pixel size".into());
    }
    let expected_src = (sw as usize)
        .checked_mul(sh as usize)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or("Blit src byte size overflow")?;
    if src_pixels.len() < expected_src {
        return Err("Blit src pixel buffer too short".into());
    }
    let sx0 = (reg.src_bounds[0].min(reg.src_bounds[2]).max(0) as u32).min(sw);
    let sy0 = (reg.src_bounds[1].min(reg.src_bounds[3]).max(0) as u32).min(sh);
    let sx1 = (reg.src_bounds[0].max(reg.src_bounds[2]).max(0) as u32).min(sw);
    let sy1 = (reg.src_bounds[1].max(reg.src_bounds[3]).max(0) as u32).min(sh);
    let dx0 = (reg.dst_bounds[0].min(reg.dst_bounds[2]).max(0) as u32).min(dw_img);
    let dy0 = (reg.dst_bounds[1].min(reg.dst_bounds[3]).max(0) as u32).min(dh_img);
    let dx1 = (reg.dst_bounds[0].max(reg.dst_bounds[2]).max(0) as u32).min(dw_img);
    let dy1 = (reg.dst_bounds[1].max(reg.dst_bounds[3]).max(0) as u32).min(dh_img);
    let dw = dx1.saturating_sub(dx0);
    let dh = dy1.saturating_sub(dy0);
    let sw_reg = sx1.saturating_sub(sx0).max(1);
    let sh_reg = sy1.saturating_sub(sy0).max(1);
    if dw == 0 || dh == 0 {
        return Ok(None);
    }
    let dst_bytes = (dw as usize)
        .checked_mul(dh as usize)
        .and_then(|n| n.checked_mul(bpp))
        .ok_or("Blit dst buffer size overflow")?;
    let mut dst_buf = vec![0u8; dst_bytes];
    for dy in 0..dh {
        let sy = (u64::from(sy0) + (u64::from(dy) * u64::from(sh_reg)) / u64::from(dh))
            .min(u64::from(sh - 1)) as u32;
        for dx in 0..dw {
            let sx = (u64::from(sx0) + (u64::from(dx) * u64::from(sw_reg)) / u64::from(dw))
                .min(u64::from(sw - 1)) as u32;
            let s_off = ((sy as usize) * (sw as usize) + (sx as usize)) * bpp;
            let d_off = ((dy as usize) * (dw as usize) + (dx as usize)) * bpp;
            dst_buf[d_off..d_off + bpp].copy_from_slice(&src_pixels[s_off..s_off + bpp]);
        }
    }
    Ok(Some((dx0, dy0, dw, dh, dst_buf)))
}

/// Clip a `ClearAttachments` rectangle `(x, y, width, height)` to `[0, rp_w) x [0, rp_h)`,
/// reducing `width`/`height` when `x < 0` or `y < 0`.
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

pub(crate) const MAX_INDIRECT_DRAWS: u32 = 65_536;
pub(crate) const MAX_DISPATCH_DIM: u32 = 65_535;
pub(crate) const MAX_DISPATCH_TOTAL_GROUPS: u64 = 1 << 24;
pub(crate) const MAX_RT_VARIANTS: usize = 64;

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

/// True if a target image is safe for the `execute_graphics_fast` linear RGBA8 path.
pub(crate) fn is_fast_graphics_target(
    kind: DirectImageKind,
    pitch_bytes: u32,
    color_pitch: u32,
) -> bool {
    kind.color_format() == Some(ColorFormat::Rgba8Unorm) && pitch_bytes == color_pitch
}

/// Validate one non-empty SBT region (`Miss`, `HitGroup`, or `Callable`) in `TraceRays`.
pub(crate) fn validate_sbt_region(
    name: &str,
    device_address: u64,
    stride: u64,
    size: u64,
) -> Result<bool, String> {
    if size == 0 && stride == 0 && device_address == 0 {
        return Ok(false);
    }
    if device_address == 0 || size == 0 || stride < 4 || size < stride {
        return Err(format!(
            "SBT {name} region must have non-zero VA, stride >= 4, and size >= stride"
        ));
    }
    if (device_address & 3) != 0 || (stride & 3) != 0 {
        return Err(format!(
            "SBT {name} region address ({device_address:#x}) and stride ({stride}) must be 4-byte aligned"
        ));
    }
    Ok(true)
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
    for &b in vb_bindings {
        let &(_, vb_rem) = bound_vbs
            .get(&b)
            .ok_or_else(|| format!("missing bound vertex buffer for binding {b}"))?;
        let binding_attrs: Vec<vertex_fetch::VertexAttribute> =
            attrs.iter().copied().filter(|a| a.binding == b).collect();
        let Some(first_attr) = binding_attrs.first() else {
            continue;
        };
        let stride = first_attr.stride;
        let per_instance = first_attr.per_instance;
        if per_instance {
            vertex_fetch::draw_range_for_attrs(
                stride,
                &binding_attrs,
                vb_rem,
                0,
                first_instance,
                instance_count,
            )
            .map_err(|e| format!("instance vertex buffer out of bounds (binding {b}): {e:?}"))?;
        } else if !indexed {
            if instance_count == 0 {
                continue;
            }
            vertex_fetch::draw_range_for_attrs(
                stride,
                &binding_attrs,
                vb_rem,
                0,
                first_vertex,
                vertex_count,
            )
            .map_err(|e| format!("vertex buffer out of bounds (binding {b}): {e:?}"))?;
        } else if vertex_count > 0 && instance_count > 0 {
            if stride == 0 {
                vertex_fetch::draw_range_for_attrs(0, &binding_attrs, vb_rem, 0, 0, 1)
                    .map_err(|e| format!("indexed vertex buffer attr out of bounds (binding {b}): {e:?}"))?;
            } else if vertex_offset >= 0 {
                vertex_fetch::draw_range_for_attrs(
                    stride,
                    &binding_attrs,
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
        WireIndexType::Uint16 => IndexType::U16,
        WireIndexType::Uint32 => IndexType::U32,
    }
}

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
    let leaf_nodes = total_prims.max(1);
    let box_nodes = (leaf_nodes / 2).max(1) + 4;
    let as_size = (256u64 + (leaf_nodes + box_nodes) * (NODE_ALIGN_BYTES as u64))
        .next_multiple_of(256)
        .max(4096);
    let scratch = 4096u64
        .saturating_add(total_prims.saturating_mul(64))
        .next_multiple_of(256);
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

fn read_f32x3_at(slice: &[u8], off: usize) -> Result<[f32; 3], String> {
    if off.checked_add(12).is_none_or(|e| e > slice.len()) {
        return Err("vertex read out of bounds".into());
    }
    let rf = |o: usize| {
        f32::from_le_bytes([slice[o], slice[o + 1], slice[o + 2], slice[o + 3]])
    };
    Ok([rf(off), rf(off + 4), rf(off + 8)])
}

/// Build a GFX12 BVH8 BLAS or TLAS from [`BuildAsEntry`] using a guest-VA reader.
pub(crate) fn build_as_from_entry(
    entry: &BuildAsEntry,
    expected_kind: AccelerationStructureKind,
    dst_va: u64,
    dst_size: u64,
    read_va: impl Fn(u64, u64) -> Result<Vec<u8>, String>,
    lookup_blas: impl Fn(u64) -> Option<BlasLookupInfo>,
) -> Result<BuiltBvh, String> {
    if dst_va == 0 || (dst_va & 0xff) != 0 || dst_size < ACCEL_HEADER_BYTES as u64 {
        return Err("destination AS address unaligned or too small".into());
    }
    if entry.mode != 0 {
        return Err(format!(
            "unsupported AS build mode {} (only Build=0 supported)",
            entry.mode
        ));
    }
    if entry.geometries.len() != entry.ranges.len() {
        return Err("BuildAsEntry geometries/ranges length mismatch".into());
    }
    let is_tlas = match (expected_kind, entry.as_kind) {
        (AccelerationStructureKind::TopLevel, x)
            if x == AccelerationStructureKind::TopLevel as u32 =>
        {
            true
        }
        (AccelerationStructureKind::BottomLevel, x)
            if x == AccelerationStructureKind::BottomLevel as u32 =>
        {
            false
        }
        (AccelerationStructureKind::Generic, x)
            if x == AccelerationStructureKind::TopLevel as u32 =>
        {
            true
        }
        (AccelerationStructureKind::Generic, x)
            if x == AccelerationStructureKind::BottomLevel as u32 =>
        {
            false
        }
        _ => {
            return Err(format!(
                "BuildAsEntry as_kind {} mismatches target AS kind {:?}",
                entry.as_kind, expected_kind
            ));
        }
    };
    let opts = BuildOptions {
        quality: BuildQuality::HighQualitySah,
        compress_leaves: false,
        base_va: dst_va,
    };
    let built = if is_tlas {
        let mut instances = Vec::new();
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
                let raw_inst = if array_of_ptrs {
                    let ptr_bytes = read_va(
                        base_va
                            .checked_add((idx as u64) * 8)
                            .ok_or("TLAS ptr VA overflow")?,
                        8,
                    )?;
                    let inst_va = u64::from_le_bytes(ptr_bytes[..8].try_into().unwrap());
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
                let blas = lookup_blas(dec.blas_va).ok_or_else(|| {
                    format!("TLAS instance references unknown BLAS VA {:#x}", dec.blas_va)
                })?;
                if blas.root_node_ptr == INVALID_NODE {
                    continue;
                }
                instances.push(InstanceInput {
                    object_to_world: dec.transform,
                    blas_va: blas.va,
                    blas_root_node_ptr: blas.root_node_ptr,
                    blas_aabb_min: blas.aabb_min,
                    blas_aabb_max: blas.aabb_max,
                    instance_custom_index: dec.custom_index,
                    instance_id: instances.len() as u32,
                    mask: dec.mask,
                    sbt_offset: dec.sbt_offset,
                    flags: dec.flags,
                });
            }
        }
        build_tlas(&instances, opts).map_err(|e| format!("build_tlas failed: {e}"))?
    } else {
        const VK_INDEX_TYPE_NONE_KHR: u32 = 1_000_165_000;
        const MAX_CONTIGUOUS_VTX_BYTES: u64 = 16 * 1024 * 1024;
        let mut tris = Vec::new();
        for (geom_idx, (geom, range)) in entry.geometries.iter().zip(&entry.ranges).enumerate() {
            if geom.geometry_type != 0 {
                return Err(format!(
                    "BLAS geometry_type {} != 0 (Triangles)",
                    geom.geometry_type
                ));
            }
            let prim_count = range.primitive_count as usize;
            if prim_count == 0 {
                continue;
            }
            if tris
                .len()
                .checked_add(prim_count)
                .is_none_or(|n| n > MAX_PRIMITIVES)
            {
                return Err("BLAS triangle count exceeds MAX_PRIMITIVES".into());
            }
            if geom.vertex_format != 106 && geom.vertex_format != 109 {
                return Err(format!(
                    "unsupported BLAS vertex VkFormat {} (expected R32G32B32_SFLOAT=106 or R32G32B32A32_SFLOAT=109)",
                    geom.vertex_format
                ));
            }
            let stride = geom.stride_or_array_of_pointers.max(12);
            if stride > 4096 || stride % 4 != 0 {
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
            let mut indices = Vec::with_capacity(idx_count);
            if indexed {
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
            } else {
                let base_v = range.first_vertex;
                for i in 0..idx_count {
                    let i_u32 = u32::try_from(i).map_err(|_| "BLAS vertex index overflow")?;
                    let idx = base_v
                        .checked_add(i_u32)
                        .ok_or("BLAS non-indexed vertex index overflow")?;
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
            let vtx_base = if indexed {
                geom.data_address
            } else {
                geom.data_address
                    .checked_add(u64::from(range.primitive_offset))
                    .ok_or("BLAS vertex VA overflow")?
            };
            let span_count = u64::from(max_idx - min_idx);
            let dense_span_bytes = span_count
                .checked_mul(stride)
                .and_then(|b| b.checked_add(12));
            let dense_limit = (idx_count as u64).saturating_mul(4).max(64);
            let opaque = (geom.flags & 1) != 0;

            if let Some(span_bytes) = dense_span_bytes.filter(|&b| {
                span_count <= dense_limit && b <= MAX_CONTIGUOUS_VTX_BYTES
            }) {
                let read_base = vtx_base
                    .checked_add(u64::from(min_idx).checked_mul(stride).ok_or("BLAS vtx VA overflow")?)
                    .ok_or("BLAS vtx VA overflow")?;
                let vb = read_va(read_base, span_bytes)?;
                for p in 0..prim_count {
                    let off0 = ((indices[p * 3] - min_idx) as usize) * (stride as usize);
                    let off1 = ((indices[p * 3 + 1] - min_idx) as usize) * (stride as usize);
                    let off2 = ((indices[p * 3 + 2] - min_idx) as usize) * (stride as usize);
                    let mut v0 = read_f32x3_at(&vb, off0)?;
                    let mut v1 = read_f32x3_at(&vb, off1)?;
                    let mut v2 = read_f32x3_at(&vb, off2)?;
                    if let Some(m) = &xform {
                        v0 = transform_point(m, v0);
                        v1 = transform_point(m, v1);
                        v2 = transform_point(m, v2);
                    }
                    tris.push(TriangleInput {
                        v0,
                        v1,
                        v2,
                        geom_id: geom_idx as u32,
                        prim_id: p as u32,
                        opaque,
                        double_sided: false,
                    });
                }
            } else {
                let mut vtx_cache: HashMap<u32, [f32; 3]> = HashMap::new();
                for &idx in &indices {
                    if let std::collections::hash_map::Entry::Vacant(e) = vtx_cache.entry(idx) {
                        let va = vtx_base
                            .checked_add(u64::from(idx).checked_mul(stride).ok_or("BLAS vtx VA overflow")?)
                            .ok_or("BLAS vtx VA overflow")?;
                        let bytes = read_va(va, 12)?;
                        e.insert(read_f32x3_at(&bytes, 0)?);
                    }
                }
                for p in 0..prim_count {
                    let mut v0 = vtx_cache[&indices[p * 3]];
                    let mut v1 = vtx_cache[&indices[p * 3 + 1]];
                    let mut v2 = vtx_cache[&indices[p * 3 + 2]];
                    if let Some(m) = &xform {
                        v0 = transform_point(m, v0);
                        v1 = transform_point(m, v1);
                        v2 = transform_point(m, v2);
                    }
                    tris.push(TriangleInput {
                        v0,
                        v1,
                        v2,
                        geom_id: geom_idx as u32,
                        prim_id: p as u32,
                        opaque,
                        double_sided: false,
                    });
                }
            }
        }
        build_blas(&tris, opts).map_err(|e| format!("build_blas failed: {e}"))?
    };

    if built.bytes.len() as u64 > dst_size {
        return Err(format!(
            "built BVH8 {} bytes exceeds allocated AS buffer {} bytes",
            built.bytes.len(),
            dst_size
        ));
    }
    Ok(built)
}

/// Group classification stored per RT pipeline for SBT handle packing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RtGroupHandleKind {
    RayGen(u32),
    Miss(u32),
    HitGroup(u32),
    Callable(u32),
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
    pub hit_groups_stages: Vec<(Function, Option<Function>, Option<Function>)>,
    pub callables: Vec<Function>,
    pub group_handles: Vec<RtGroupHandleKind>,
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
                    if g.closest_hit_shader == u32::MAX {
                        return Err("RT hit group requires closest_hit_shader".into());
                    }
                    let ch = get_stage(g.closest_hit_shader, Stage::ClosestHit)?;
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

        Ok(Self {
            raygens,
            misses,
            hit_groups_stages,
            callables,
            group_handles,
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
        let rg = self
            .raygens
            .get(raygen_idx)
            .ok_or_else(|| format!("RayGen index {raygen_idx} out of bounds"))?;
        let miss_refs: Vec<&Function> = self.misses.iter().collect();
        let hit_refs: Vec<RtHitGroup<'_>> = self
            .hit_groups_stages
            .iter()
            .map(|(ch, ah, isect)| RtHitGroup {
                closest_hit: ch,
                any_hit: ah.as_ref(),
                intersection: isect.as_ref(),
            })
            .collect();
        let call_refs: Vec<&Function> = self.callables.iter().collect();
        compile_rt_uber_kernel_with_bounds(
            &RtPipelineDesc {
                raygen: rg,
                miss: &miss_refs,
                hit_groups: &hit_refs,
                callables: &call_refs,
                sbt,
            },
            &CompilerOptions::default(),
            sbt_buffer_bytes,
        )
        .map_err(|e| format!("RDNA4 RT uber compiler error: {e:?}"))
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
        };
        let dst = &mut out[i * hs..(i + 1) * hs];
        dst[0..4].copy_from_slice(&local_id.to_le_bytes());
        dst[4..8].copy_from_slice(&pipeline_raw.to_le_bytes());
        dst[8..12].copy_from_slice(&(g_idx as u32).to_le_bytes());
    }
    Ok((out, RT_HANDLE_SIZE))
}
