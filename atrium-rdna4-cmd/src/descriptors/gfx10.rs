//! GFX10.3 (RDNA2, gfx1036) image and sampler descriptors.
//!
//! Field layout from Mesa's `gfx10-rsrc.json` (the `_gfx103` word types)
//! and `ac_build_gfx10_texture_descriptor` / `ac_build_sampler_descriptor`.
//! The subset is what the backend allocates on gfx1036: linear 2D, 2D
//! array and cube images with mip chains (the backend lays a chain out as
//! addrlib's GFX10 linear rule, 256-byte rows on every level), and
//! single-mip single-layer `SW_64KB_Z_X` depth (the swizzle the DB writes);
//! single-sample, no DCC, no BCn. Everything else is refused by name rather
//! than encoded with a guessed layout.

use super::{
    ImageDescParams, ImageFormat, ImageUsage, ImageViewType, SamplerDescParams, IMAGE_ALIGN_BYTES,
    MAX_IMAGE_DIM, SW_MODE_64KB_2D, SW_MODE_GFX10_64KB_R_X, SW_MODE_LINEAR, TILED_64KB_ALIGN_BYTES, VA_LIMIT,
};

/// `SW_64KB_Z_X`, the depth swizzle radv uses on gfx1036 (`DB_Z_INFO.SW_MODE`).
pub const GFX10_SW_MODE_64KB_Z_X: u32 = 24;
/// `SW_64KB_R_X`, the colour swizzle radv uses for gfx1036 render targets.
pub const GFX10_SW_MODE_64KB_R_X: u32 = 27;
/// HTILE for a single-sample, single-mip, single-layer `SW_64KB_Z_X` depth
/// image without stencil, as radv makes it TC-compatible on gfx1036 (the
/// texture unit reads it, so a sampled shadow map needs no decompress).
/// Its base alignment and metablock: 8 KiB covering 512x256 pixels
/// (addrlib `Gfx10Lib::HwlComputeHtileInfo` with 4 pipes, checked against
/// radv's image dump at 64, 100, 1000, 2048, 3000, 4096 and 4097 square).
pub const GFX10_HTILE_ALIGN: u64 = 8192;
/// The HTILE word for a tile whose depth is in the texels (`ZMASK` 0xf,
/// the full Z range): radv's initial value, and what a tile must hold after
/// anything but the DB writes its texels.
pub const GFX10_HTILE_EXPANDED: u32 = 0xfffc_000f;

/// HTILE bytes for a `width` x `height` depth image (see [`GFX10_HTILE_ALIGN`]).
pub fn gfx10_htile_bytes(width: u32, height: u32) -> u64 {
    u64::from(width.div_ceil(512)) * u64::from(height.div_ceil(256)) * GFX10_HTILE_ALIGN
}

/// The HTILE word of a fast depth clear (`HTILE_Z_CLEAR_REG`: `ZMASK` 0,
/// min and max Z the 14-bit clear value). radv clears this way only to 0.0
/// and 1.0 on a TC-compatible HTILE, since the texture unit returns the
/// 14-bit value for a cleared tile; `None` for anything else.
pub fn gfx10_htile_clear_word(depth: f32) -> Option<u32> {
    let z = if depth == 0.0 {
        0
    } else if depth == 1.0 {
        0x3fff
    } else {
        return None;
    };
    Some(z << 18 | z << 4)
}

/// Point a sampled depth descriptor at its HTILE (`ac_set_mutable_tex_desc_fields`
/// for gfx10-11: `COMPRESSION_EN`, `META_PIPE_ALIGNED`, the metadata address in
/// `WORD6[31:24]` and `WORD7`).
pub fn gfx10_set_htile_meta(desc: &mut [u32; 8], htile_va: u64) -> Result<(), &'static str> {
    if htile_va == 0 || htile_va % GFX10_HTILE_ALIGN != 0 || htile_va >= VA_LIMIT {
        return Err("an RDNA2 HTILE address must be 8 KiB aligned and below the VA limit");
    }
    desc[6] = (desc[6] & 0x00ff_ffff) | 1 << 21 | 1 << 19 | ((htile_va >> 8) as u32 & 0xff) << 24;
    desc[7] = (htile_va >> 16) as u32;
    Ok(())
}

/// `SQ_RSRC_IMG_2D`, `_CUBE`, `_2D_ARRAY`.
const TYPE_2D: u32 = 9;
const TYPE_CUBE: u32 = 11;
const TYPE_2D_ARRAY: u32 = 13;
/// `MAX_MIP`, `BASE_LEVEL` and `LAST_LEVEL` are 4 bits on GFX10.3.
const MAX_MIP_LEVELS_GFX10: u32 = 15;
/// `DEPTH` and `BASE_ARRAY` are 13 bits.
const MAX_LAYERS_GFX10: u32 = 8192;

/// Bytes of a linear GFX10.3 mip chain times its layers, as addrlib's
/// `Gfx10Lib::HwlComputeSurfaceInfoLinear` lays it out: levels smallest
/// first, each `ShiftCeil` in size with its pitch aligned to 256 bytes, and
/// the whole chain repeated per layer.
pub fn linear_chain_bytes(
    width: u32,
    height: u32,
    bpe: u32,
    mip_levels: u32,
    layers: u32,
) -> Result<u64, &'static str> {
    if !(1..=MAX_IMAGE_DIM).contains(&width) || !(1..=MAX_IMAGE_DIM).contains(&height) {
        return Err("image dimensions must be within 1..=16384");
    }
    if !(1..=MAX_MIP_LEVELS_GFX10).contains(&mip_levels) || !(1..=MAX_LAYERS_GFX10).contains(&layers) || bpe == 0 {
        return Err("image mip levels, layers or element size out of range");
    }
    let mut chain = 0u64;
    for level in 0..mip_levels {
        let w = ((width - 1) >> level) + 1;
        let h = ((height - 1) >> level) + 1;
        let row = w.checked_mul(bpe).ok_or("image row byte size overflow")?;
        let pitch = u64::from(row).next_multiple_of(IMAGE_ALIGN_BYTES);
        chain = chain
            .checked_add(pitch * u64::from(h))
            .ok_or("image mip chain byte size overflow")?;
    }
    chain.checked_mul(u64::from(layers)).ok_or("image layer byte size overflow")
}

impl ImageFormat {
    /// The `GFX10_FORMAT` value of this format (`SQ_IMG_RSRC_WORD1.FORMAT`).
    /// Below 30 the GFX10 and GFX11+ tables agree; above, GFX11 dropped
    /// the scaled packed formats and renumbered.
    pub const fn hw_format_gfx10(self) -> u32 {
        match self {
            Self::R8Unorm => 1,
            Self::R8Snorm => 2,
            Self::R8Uint => 5,
            Self::R8Sint => 6,
            Self::R16Unorm | Self::D16Unorm => 7,
            Self::R16Snorm => 8,
            Self::R16Uint => 11,
            Self::R16Sint => 12,
            Self::R16Sfloat => 13,
            Self::Rg8Unorm => 14,
            Self::Rg8Snorm => 15,
            Self::Rg8Uint => 18,
            Self::Rg8Sint => 19,
            Self::R32Uint => 20,
            Self::R32Sint => 21,
            Self::R32Float | Self::D32Sfloat => 22,
            Self::Rg16Unorm => 23,
            Self::Rg16Snorm => 24,
            Self::Rg16Uint => 27,
            Self::Rg16Sint => 28,
            Self::Rg16Sfloat => 29,
            Self::B10G11R11Ufloat => 36,      // 10_11_11_FLOAT
            Self::Rgb10A2Unorm => 50,         // 2_10_10_10_UNORM
            Self::Rgba8Unorm | Self::Bgra8Unorm => 56,
            Self::Rgba8Snorm => 57,
            Self::Rgba8Uint => 60,
            Self::Rgba8Sint => 61,
            Self::Rg32Uint => 62,
            Self::Rg32Sint => 63,
            Self::Rg32Sfloat => 64,
            Self::Rgba16Unorm => 65,
            Self::Rgba16Snorm => 66,
            Self::Rgba16Uint => 69,
            Self::Rgba16Sint => 70,
            Self::Rgba16F => 71,
            Self::Rgba32Uint => 75,
            Self::Rgba32Sint => 76,
            Self::Rgba32F => 77,
            Self::Rgba8Srgb | Self::Bgra8Srgb => 130,
            Self::R5G6B5Unorm => 133,
            Self::Bc1RgbUnorm | Self::Bc1RgbaUnorm => 169,
            Self::Bc1RgbSrgb | Self::Bc1RgbaSrgb => 170,
            Self::Bc2Unorm => 171,
            Self::Bc2Srgb => 172,
            Self::Bc3Unorm => 173,
            Self::Bc3Srgb => 174,
            Self::Bc4Unorm => 175,
            Self::Bc4Snorm => 176,
            Self::Bc5Unorm => 177,
            Self::Bc5Snorm => 178,
            Self::Bc6hUfloat => 179,
            Self::Bc6hSfloat => 180,
            Self::Bc7Unorm => 181,
            Self::Bc7Srgb => 182,
        }
    }

    /// A depth format, or the one-channel colour format that views a depth
    /// surface's texels as plain bits (the retile and copy kernels store
    /// through R32/R16 views of a `SW_64KB_Z_X` depth image).
    const fn is_depth_or_view(self) -> bool {
        matches!(
            self,
            Self::D16Unorm | Self::D32Sfloat | Self::R16Unorm | Self::R16Uint | Self::R32Uint | Self::R32Sint | Self::R32Float
        )
    }
}

/// Build an 8-dword GFX10.3 `SQ_IMG_RSRC` descriptor. `p.sw_mode` is the
/// swizzle the image was allocated with: `SW_MODE_LINEAR`;
/// `SW_MODE_64KB_2D` for a depth image (or a one-channel view of its texels),
/// which on gfx1036 is `SW_64KB_Z_X`; or `SW_MODE_GFX10_64KB_R_X` for a tiled
/// colour image, whatever format the view reads it as.
pub fn build_image_descriptor_gfx10(p: &ImageDescParams) -> Result<[u32; 8], &'static str> {
    let hw_type = match p.view_type {
        ImageViewType::Tex2D => {
            if p.array_layers != 1 || p.base_array_layer != 0 {
                return Err("Tex2D views require array_layers == 1 and base_array_layer == 0");
            }
            TYPE_2D
        }
        ImageViewType::Tex2DArray => TYPE_2D_ARRAY,
        ImageViewType::Cube => {
            // `array_layers` is the view's end: BASE_ARRAY counts layers, so
            // the cubes may start at any layer.
            let faces = p.array_layers.saturating_sub(p.base_array_layer);
            if faces < 6 || faces % 6 != 0 {
                return Err("Cube view requires array_layers - base_array_layer to be a non-zero multiple of 6");
            }
            TYPE_CUBE
        }
        _ => return Err("RDNA2 (gfx1036) image descriptors are 2D, 2D array or cube only so far"),
    };
    if !(1..=MAX_MIP_LEVELS_GFX10).contains(&p.mip_levels)
        || p.base_level > p.last_level
        || p.last_level >= p.mip_levels
    {
        return Err("image mip range must satisfy base_level <= last_level < mip_levels <= 15");
    }
    if !(1..=MAX_LAYERS_GFX10).contains(&p.array_layers) || p.base_array_layer >= p.array_layers {
        return Err("image array_layers must be within 1..=8192 and base_array_layer below it");
    }
    let chain = p.mip_levels > 1 || p.array_layers > 1;
    if p.samples != 1 {
        return Err("multisampled image descriptors are not implemented for RDNA2 (gfx1036) yet");
    }
    if p.dcc {
        return Err("DCC image descriptors are not implemented for RDNA2 (gfx1036) yet");
    }
    if p.format.is_bc() {
        return Err("block-compressed image descriptors are not implemented for RDNA2 (gfx1036) yet");
    }
    let hw_sw_mode = match p.sw_mode {
        SW_MODE_LINEAR => SW_MODE_LINEAR,
        // On gfx1036 only depth surfaces are tiled (colour targets are
        // linear), so a tiled R32/R16 view is a view of depth texels.
        SW_MODE_64KB_2D if p.format.is_depth_or_view() && !chain => GFX10_SW_MODE_64KB_Z_X,
        SW_MODE_64KB_2D if p.format.is_depth_or_view() => {
            return Err("RDNA2 (gfx1036) tiled depth images are single-mip, single-layer so far")
        }
        // The hardware places each mip and layer from the image's base (the
        // swizzle XORs the slice into the address, so a layer is never its
        // own surface): a view names its layers in BASE_ARRAY and DEPTH.
        SW_MODE_GFX10_64KB_R_X if (p.mip_levels == 1 && p.array_layers == 1) || p.byte_size.is_some() => {
            GFX10_SW_MODE_64KB_R_X
        }
        SW_MODE_GFX10_64KB_R_X => {
            return Err("an RDNA2 (gfx1036) tiled colour image with mips or layers needs its byte size")
        }
        _ => return Err("RDNA2 (gfx1036) SW_MODE_64KB_2D is the depth swizzle; a tiled colour image names SW_MODE_GFX10_64KB_R_X"),
    };
    if !(1..=MAX_IMAGE_DIM).contains(&p.width) || !(1..=MAX_IMAGE_DIM).contains(&p.height) {
        return Err("image dimensions must be within 1..=16384");
    }
    if p.va == 0 || p.va & (IMAGE_ALIGN_BYTES - 1) != 0 {
        return Err("image VA must be non-zero and 256-byte aligned");
    }
    let bpe = p.format.block_bytes();
    let (custom_pitch, total) = if hw_sw_mode == SW_MODE_LINEAR {
        // addrlib (Gfx10Lib::HwlComputeSurfaceInfoLinear) aligns a linear
        // pitch to 256 bytes; any other pitch goes in DEPTH/PITCH_MSB.
        let row = p.width.checked_mul(bpe).ok_or("image row byte size overflow")?;
        let natural = row.next_multiple_of(IMAGE_ALIGN_BYTES as u32);
        let pitch = if p.pitch_bytes == 0 { natural } else { p.pitch_bytes };
        if pitch < row || pitch % IMAGE_ALIGN_BYTES as u32 != 0 {
            return Err("RDNA2 (gfx1036) linear image pitch must be >= the row and a multiple of 256 bytes");
        }
        let pitch_elems = pitch / bpe;
        if pitch_elems > MAX_IMAGE_DIM {
            return Err("image pitch in pixels must be within 1..=16384");
        }
        let custom = (pitch != natural).then_some(pitch_elems);
        if custom.is_some() && chain {
            // DEPTH carries the last layer, so a mip chain or array keeps
            // addrlib's own pitches.
            return Err("RDNA2 (gfx1036) mipped or layered linear images take the natural 256-byte pitch");
        }
        (custom, linear_chain_bytes(p.width, p.height, bpe, p.mip_levels, p.array_layers)?)
    } else {
        if p.va & (TILED_64KB_ALIGN_BYTES - 1) != 0 {
            return Err("RDNA2 (gfx1036) 64 KiB tiled image VA must be 64 KiB aligned");
        }
        // 64 KiB blocks of 2^(16 - log2 bpe) texels, wider than tall when
        // odd: mip 0's, the least a chain of mips takes too (the caller's
        // byte size is the chain's).
        let bits = 16 - bpe.trailing_zeros();
        let (bw, bh) = (1u32 << (bits.div_ceil(2)), 1u32 << (bits / 2));
        let blocks = u64::from(p.width.div_ceil(bw)) * u64::from(p.height.div_ceil(bh));
        (None, blocks * TILED_64KB_ALIGN_BYTES * u64::from(p.array_layers))
    };
    let total = match p.byte_size {
        Some(sz) if sz < total => return Err("image precomputed byte_size is smaller than its footprint"),
        Some(sz) => sz,
        None => total,
    };
    if p.va.checked_add(total).is_none_or(|end| end > VA_LIMIT) {
        return Err("image address range exceeds 48-bit GPU VA limit");
    }

    let (w_m1, h_m1) = (p.width - 1, p.height - 1);
    let sw = p.swizzle_override.unwrap_or_else(|| p.format.swizzle());
    let word0 = ((p.va >> 8) & 0xffff_ffff) as u32;
    // BASE_ADDRESS_HI[7:0] | MIN_LOD[19:8]=0 | FORMAT[28:20] | WIDTH_LO[31:30]
    let word1 = ((p.va >> 40) & 0xff) as u32
        | (p.format.hw_format_gfx10() & 0x1ff) << 20
        | (w_m1 & 3) << 30;
    // WIDTH_HI[11:0] | HEIGHT[27:14] | RESOURCE_LEVEL[31]
    let word2 = (w_m1 >> 2) & 0xfff | (h_m1 & 0x3fff) << 14 | 1 << 31;
    // DST_SEL | BASE_LEVEL[15:12] | LAST_LEVEL[19:16] | SW_MODE[24:20] | BC_SWIZZLE=XYZW | TYPE
    let word3 = sw[0] as u32
        | (sw[1] as u32) << 3
        | (sw[2] as u32) << 6
        | (sw[3] as u32) << 9
        | (p.base_level & 0xf) << 12
        | (p.last_level & 0xf) << 16
        | hw_sw_mode << 20
        | hw_type << 28;
    // DEPTH[12:0] (last layer, or the low pitch bits) | PITCH_MSB[13] | BASE_ARRAY[28:16]
    let word4 = match custom_pitch {
        Some(pe) => ((pe - 1) & 0x1fff) | ((pe - 1) >> 13 & 1) << 13,
        None if hw_type == TYPE_2D => 0,
        None => ((p.array_layers - 1) & 0x1fff) | (p.base_array_layer & 0x1fff) << 16,
    };
    // MAX_MIP[7:4] | PERF_MOD[22:20]=4
    let word5 = ((p.mip_levels - 1) & 0xf) << 4 | 4 << 20;
    let mut d = [word0, word1, word2, word3, word4, word5, 0, 0];
    if let Some(htile_va) = p.htile_va {
        // Only the texture unit reads HTILE; a storage write would bypass it.
        if p.usage != ImageUsage::Sampled || p.samples != 1 || p.mip_levels != 1 {
            return Err("an HTILE descriptor is for a sampled single-sample, single-mip depth image");
        }
        gfx10_set_htile_meta(&mut d, htile_va)?;
    }
    Ok(d)
}

/// Build a 4-dword GFX10.3 `SQ_IMG_SAMP` descriptor. Words 0, 2 and 3 have
/// the GFX12 layout; word 1 holds 4.8 LODs (at most 15.996) and PERF_MIP.
pub fn build_sampler_descriptor_gfx10(p: &SamplerDescParams) -> Result<[u32; 4], &'static str> {
    let mut d = super::build_sampler_descriptor(p)?;
    let lod = |v: f32| ((v.clamp(0.0, 15.0) * 256.0).round() as u32).min(0xfff);
    let aniso_ratio = (d[0] >> 9) & 7;
    let perf_mip = if aniso_ratio != 0 { aniso_ratio + 6 } else { 0 };
    d[1] = lod(p.min_lod) | lod(p.max_lod) << 12 | perf_mip << 24;
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptors::{SamplerAddressMode, SamplerFilter};

    #[test]
    fn rgba8_srgb_linear_texture() {
        let d = build_image_descriptor_gfx10(&ImageDescParams {
            va: 0x1_2345_6700,
            width: 64,
            height: 32,
            format: ImageFormat::Rgba8Srgb,
            ..ImageDescParams::default()
        })
        .unwrap();
        assert_eq!(d[0], 0x0123_4567);
        assert_eq!(d[1], 130 << 20 | 3 << 30);
        assert_eq!(d[2], 15 | 31 << 14 | 1 << 31);
        // X Y Z W = SQ_SEL_X..W (4..7), linear, 2D.
        assert_eq!(d[3], 4 | 5 << 3 | 6 << 6 | 7 << 9 | 9 << 28);
        assert_eq!(d[4], 0, "a 256-byte pitch is the natural one");
        assert_eq!(d[5], 4 << 20);
    }

    #[test]
    fn custom_pitch_goes_in_depth() {
        let d = build_image_descriptor_gfx10(&ImageDescParams {
            va: 0x10_0000,
            width: 8,
            height: 8,
            pitch_bytes: 512,
            ..ImageDescParams::default()
        })
        .unwrap();
        assert_eq!(d[4], 127);
        assert!(build_image_descriptor_gfx10(&ImageDescParams {
            va: 0x10_0000,
            width: 8,
            height: 8,
            pitch_bytes: 384,
            ..ImageDescParams::default()
        })
        .is_err());
    }

    #[test]
    fn htile_matches_radv_on_gfx1036() {
        // radv's image dump (RADV_DEBUG=img, raphael_mendocino drm-shim).
        for (n, bytes) in [
            (64, 8192),
            (100, 8192),
            (1000, 65536),
            (2048, 262_144),
            (3000, 589_824),
            (4096, 1_048_576),
            (4097, 1_253_376),
        ] {
            assert_eq!(gfx10_htile_bytes(n, n), bytes, "{n}x{n}");
        }
        // radv's sizes for images that end mid-metablock, thin and tiny
        // ones (RADV_DEBUG=img, raphael_mendocino; radv gives 1x1 none).
        for (w, h, bytes) in [
            (8, 8, 8192),
            (65, 33, 8192),
            (257, 129, 8192),
            (512, 256, 8192),
            (513, 256, 16_384),
            (512, 257, 16_384),
            (640, 360, 32_768),
            (1000, 600, 49_152),
            (1920, 1080, 163_840),
            (1921, 1081, 163_840),
            (2049, 1023, 163_840),
            (2048, 16, 32_768),
            (16, 2048, 65_536),
            (4096, 1, 65_536),
            (1, 4096, 131_072),
            (300, 4000, 131_072),
            (4000, 300, 131_072),
            (3840, 2160, 589_824),
        ] {
            assert_eq!(gfx10_htile_bytes(w, h), bytes, "{w}x{h}");
        }
        // radv's DB clears for 1.0 and 0.0 (COMPUTE_USER_DATA_5 of its fill).
        assert_eq!(gfx10_htile_clear_word(1.0), Some(0xffff_fff0));
        assert_eq!(gfx10_htile_clear_word(0.0), Some(0));
        assert_eq!(gfx10_htile_clear_word(0.5), None);
        // radv's sampled descriptor of a 4096x4096 D32 image at
        // 0x8001_0020_0000 with its HTILE 64 MiB on.
        let mut d = build_image_descriptor_gfx10(&ImageDescParams {
            va: 0x8001_0020_0000,
            width: 4096,
            height: 4096,
            format: ImageFormat::D32Sfloat,
            sw_mode: SW_MODE_64KB_2D,
            ..ImageDescParams::default()
        })
        .unwrap();
        gfx10_set_htile_meta(&mut d, 0x8001_0420_0000).unwrap();
        // The same through `htile_va`, and refused for a storage view.
        let p = ImageDescParams {
            va: 0x8001_0020_0000,
            width: 4096,
            height: 4096,
            format: ImageFormat::D32Sfloat,
            sw_mode: SW_MODE_64KB_2D,
            htile_va: Some(0x8001_0420_0000),
            ..ImageDescParams::default()
        };
        assert_eq!(build_image_descriptor_gfx10(&p).unwrap(), d);
        assert!(build_image_descriptor_gfx10(&ImageDescParams { usage: ImageUsage::Storage, ..p }).is_err());
        assert!(super::super::build_image_descriptor(&p).is_err());
        assert_eq!(d[0], 0x0100_2000);
        assert_eq!(d[6], 0x0028_0000);
        assert_eq!(d[7], 0x8001_0420);
        assert!(gfx10_set_htile_meta(&mut d, 0x8001_0420_1000).is_err());
    }

    #[test]
    fn depth_texture_uses_the_db_swizzle() {
        let d = build_image_descriptor_gfx10(&ImageDescParams {
            va: 0x80_0000,
            width: 64,
            height: 64,
            format: ImageFormat::D32Sfloat,
            sw_mode: SW_MODE_64KB_2D,
            ..ImageDescParams::default()
        })
        .unwrap();
        assert_eq!(d[1] >> 20 & 0x1ff, 22);
        assert_eq!(d[3] >> 20 & 0x1f, GFX10_SW_MODE_64KB_Z_X);
        let colour_tiled = ImageDescParams {
            va: 0x80_0000,
            sw_mode: SW_MODE_64KB_2D,
            ..ImageDescParams::default()
        };
        assert!(build_image_descriptor_gfx10(&colour_tiled).is_err());
        // An R32 view of the depth texels (the D32 upload's retile) keeps
        // the depth swizzle.
        let view = build_image_descriptor_gfx10(&ImageDescParams {
            format: ImageFormat::R32Uint,
            width: 64,
            height: 64,
            ..colour_tiled
        })
        .unwrap();
        assert_eq!(view[3] >> 20 & 0x1f, GFX10_SW_MODE_64KB_Z_X);
    }

    #[test]
    fn tiled_colour_views_keep_the_image_swizzle() {
        // The RGBA8 image and the R32 view its copies use both take R_X.
        for (format, w) in [(ImageFormat::Rgba8Unorm, 256), (ImageFormat::R32Uint, 256), (ImageFormat::Rg32Uint, 256)] {
            let d = build_image_descriptor_gfx10(&ImageDescParams {
                va: 0x80_0000,
                width: w,
                height: 256,
                format,
                sw_mode: SW_MODE_GFX10_64KB_R_X,
                ..ImageDescParams::default()
            })
            .unwrap();
            assert_eq!(d[3] >> 20 & 0x1f, GFX10_SW_MODE_64KB_R_X, "{format:?}");
        }
        // Not 64 KiB aligned, mips without the chain's size, or a 2D view
        // naming layers: refused.
        let base = ImageDescParams { va: 0x80_0000, width: 256, height: 256, sw_mode: SW_MODE_GFX10_64KB_R_X, ..ImageDescParams::default() };
        assert!(build_image_descriptor_gfx10(&ImageDescParams { va: 0x80_0100, ..base }).is_err());
        assert!(build_image_descriptor_gfx10(&ImageDescParams { mip_levels: 2, last_level: 1, ..base }).is_err());
        assert!(build_image_descriptor_gfx10(&ImageDescParams { array_layers: 2, byte_size: Some(1 << 20), ..base }).is_err());
        // Mips with the chain's size: R_X, the level range and MAX_MIP set,
        // and a size below mip 0's blocks refused.
        let d = build_image_descriptor_gfx10(&ImageDescParams {
            mip_levels: 9, base_level: 3, last_level: 3, byte_size: Some(393_216), ..base
        })
        .unwrap();
        assert_eq!(d[3] >> 20 & 0x1f, GFX10_SW_MODE_64KB_R_X);
        assert_eq!((d[3] >> 12 & 0xf, d[3] >> 16 & 0xf, d[5] >> 4 & 0xf), (3, 3, 8));
        assert!(build_image_descriptor_gfx10(&ImageDescParams {
            mip_levels: 9, last_level: 8, byte_size: Some(65_536), ..base
        })
        .is_err());
        // Layers: an array view from the image's base with the layers named
        // (layer 4 of 6, 2 mips: addrlib's slice is 327680 bytes), and a size
        // below the layers' blocks, or no size, refused.
        let arr = ImageDescParams {
            view_type: ImageViewType::Tex2DArray, array_layers: 5, base_array_layer: 4,
            mip_levels: 2, last_level: 1, byte_size: Some(6 * 327_680), ..base
        };
        let d = build_image_descriptor_gfx10(&arr).unwrap();
        assert_eq!((d[0], d[3] >> 28, d[3] >> 20 & 0x1f), (0x80_0000 >> 8, TYPE_2D_ARRAY, GFX10_SW_MODE_64KB_R_X));
        assert_eq!((d[4] & 0x1fff, d[4] >> 16 & 0x1fff), (4, 4), "DEPTH (last layer), BASE_ARRAY");
        assert!(build_image_descriptor_gfx10(&ImageDescParams { byte_size: Some(4 * 65_536), ..arr }).is_err());
        assert!(build_image_descriptor_gfx10(&ImageDescParams { byte_size: None, ..arr }).is_err());
        // A cube from layer 1 of 7: BASE_ARRAY 1, DEPTH 6.
        let d = build_image_descriptor_gfx10(&ImageDescParams {
            view_type: ImageViewType::Cube, array_layers: 7, base_array_layer: 1, byte_size: Some(7 * 262_144), ..base
        })
        .unwrap();
        assert_eq!((d[3] >> 28, d[4] & 0x1fff, d[4] >> 16 & 0x1fff), (TYPE_CUBE, 6, 1));
        // The GFX12 builder refuses the gfx10 colour swizzle.
        assert!(super::super::build_image_descriptor(&base).is_err());
    }

    #[test]
    fn mip_chains_arrays_and_cubes_encode_their_ranges() {
        let base = ImageDescParams { va: 0x10_0000, width: 16, height: 16, ..ImageDescParams::default() };
        let d = build_image_descriptor_gfx10(&ImageDescParams { mip_levels: 4, base_level: 1, last_level: 3, ..base }).unwrap();
        assert_eq!(d[3] >> 12 & 0xf, 1, "BASE_LEVEL");
        assert_eq!(d[3] >> 16 & 0xf, 3, "LAST_LEVEL");
        assert_eq!(d[5] >> 4 & 0xf, 3, "MAX_MIP");
        assert_eq!(d[3] >> 28, TYPE_2D);
        assert_eq!(d[4], 0);
        let d = build_image_descriptor_gfx10(&ImageDescParams {
            view_type: ImageViewType::Tex2DArray, array_layers: 4, base_array_layer: 1, ..base
        }).unwrap();
        assert_eq!(d[3] >> 28, TYPE_2D_ARRAY);
        assert_eq!(d[4] & 0x1fff, 3, "DEPTH is the last layer");
        assert_eq!(d[4] >> 16 & 0x1fff, 1, "BASE_ARRAY");
        let d = build_image_descriptor_gfx10(&ImageDescParams {
            view_type: ImageViewType::Cube, array_layers: 6, mip_levels: 5, last_level: 4, ..base
        }).unwrap();
        assert_eq!(d[3] >> 28, TYPE_CUBE);
        assert_eq!(d[4] & 0x1fff, 5);
        assert_eq!(d[5] >> 4 & 0xf, 4);
    }

    #[test]
    fn chain_footprint_is_addrlibs_gfx10_linear_rule() {
        // 16x16 RGBA8, 4 levels: every row pads to 256 bytes (GFX12 would
        // use 128 below level 0), rows 16 + 8 + 4 + 2.
        assert_eq!(linear_chain_bytes(16, 16, 4, 4, 1), Ok(256 * 30));
        assert_eq!(linear_chain_bytes(16, 16, 4, 4, 6), Ok(256 * 30 * 6));
        // Odd sizes round up per level (ShiftCeil): 5x5 -> 3x3 -> 2x2 -> 1x1.
        assert_eq!(linear_chain_bytes(5, 5, 4, 4, 1), Ok(256 * (5 + 3 + 2 + 1)));
        for (w, h, l, n) in [(0, 4, 1, 1), (4, 0, 1, 1), (4, 4, 0, 1), (4, 4, 16, 1), (4, 4, 1, 0), (16385, 1, 1, 1)] {
            assert!(linear_chain_bytes(w, h, 4, l, n).is_err(), "{w}x{h} {l} levels {n} layers");
        }
        let small = ImageDescParams {
            va: 0x10_0000, width: 16, height: 16, mip_levels: 4, last_level: 3,
            byte_size: Some(256 * 29), ..ImageDescParams::default()
        };
        assert!(build_image_descriptor_gfx10(&small).is_err());
    }

    #[test]
    fn refuses_what_it_cannot_lay_out() {
        let base = ImageDescParams { va: 0x10_0000, width: 16, height: 16, ..ImageDescParams::default() };
        for p in [
            ImageDescParams { format: ImageFormat::Bc1RgbaUnorm, ..base },
            ImageDescParams { view_type: ImageViewType::Tex3D, ..base },
            ImageDescParams { mip_levels: 2, last_level: 2, ..base },
            ImageDescParams { array_layers: 2, ..base },
            ImageDescParams { view_type: ImageViewType::Cube, array_layers: 4, ..base },
            ImageDescParams { mip_levels: 2, pitch_bytes: 512, ..base },
            ImageDescParams {
                va: 0x80_0000, format: ImageFormat::D32Sfloat, sw_mode: SW_MODE_64KB_2D,
                view_type: ImageViewType::Tex2DArray, array_layers: 2, ..base
            },
        ] {
            assert!(build_image_descriptor_gfx10(&p).is_err(), "{p:?}");
        }
    }

    #[test]
    fn sampler_lods_are_4_8() {
        let d = build_sampler_descriptor_gfx10(&SamplerDescParams {
            mag_filter: SamplerFilter::Linear,
            min_filter: SamplerFilter::Linear,
            address_mode_u: SamplerAddressMode::Repeat,
            address_mode_v: SamplerAddressMode::Repeat,
            address_mode_w: SamplerAddressMode::Repeat,
            min_lod: 1.0,
            max_lod: 17.0,
            ..SamplerDescParams::default()
        })
        .unwrap();
        assert_eq!(d[0] & 0x1ff, 0);
        assert_eq!(d[1], 0x100 | 0xf00 << 12);
        assert_eq!(d[2] >> 20 & 0xf, 1 | 1 << 2);
    }
}
