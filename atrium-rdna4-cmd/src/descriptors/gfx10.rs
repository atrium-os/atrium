//! GFX10.3 (RDNA2, gfx1036) image and sampler descriptors.
//!
//! Field layout from Mesa's `gfx10-rsrc.json` (the `_gfx103` word types)
//! and `ac_build_gfx10_texture_descriptor` / `ac_build_sampler_descriptor`.
//! The subset is what the backend allocates on gfx1036: single-mip,
//! single-layer 2D images, linear (colour) or `SW_64KB_Z_X` (depth, the
//! swizzle the DB writes), single-sample, no DCC. Everything else is
//! refused by name rather than encoded with a guessed layout, since the
//! backend's multi-mip, array and BCn linear layouts are GFX12's (128-byte
//! rows) and GFX10.3 derives 256-byte rows itself.

use super::{
    ImageDescParams, ImageFormat, ImageViewType, SamplerDescParams, IMAGE_ALIGN_BYTES,
    MAX_IMAGE_DIM, SW_MODE_64KB_2D, SW_MODE_LINEAR, TILED_64KB_ALIGN_BYTES, VA_LIMIT,
};

/// `SW_64KB_Z_X`, the depth swizzle radv uses on gfx1036 (`DB_Z_INFO.SW_MODE`).
pub const GFX10_SW_MODE_64KB_Z_X: u32 = 24;
/// `SQ_RSRC_IMG_2D`.
const TYPE_2D: u32 = 9;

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

    const fn is_depth(self) -> bool {
        matches!(self, Self::D16Unorm | Self::D32Sfloat)
    }
}

/// Build an 8-dword GFX10.3 `SQ_IMG_RSRC` descriptor. `p.sw_mode` is the
/// backend's GFX12 name for the layout: `SW_MODE_LINEAR`, or
/// `SW_MODE_64KB_2D` for a depth image, which on gfx1036 is `SW_64KB_Z_X`.
pub fn build_image_descriptor_gfx10(p: &ImageDescParams) -> Result<[u32; 8], &'static str> {
    if p.view_type != ImageViewType::Tex2D
        || p.mip_levels != 1
        || p.array_layers != 1
        || p.base_array_layer != 0
        || p.base_level != 0
        || p.last_level != 0
    {
        return Err("RDNA2 (gfx1036) image descriptors are single-mip, single-layer 2D only so far");
    }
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
        SW_MODE_64KB_2D if p.format.is_depth() => GFX10_SW_MODE_64KB_Z_X,
        _ => return Err("RDNA2 (gfx1036) tiled images are depth only (SW_64KB_Z_X)"),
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
        (custom, u64::from(pitch) * u64::from(p.height))
    } else {
        if p.va & (TILED_64KB_ALIGN_BYTES - 1) != 0 {
            return Err("SW_64KB_Z_X image VA must be 64 KiB aligned");
        }
        // 64 KiB blocks of 2^(16 - log2 bpe) texels, wider than tall when odd.
        let bits = 16 - bpe.trailing_zeros();
        let (bw, bh) = (1u32 << (bits.div_ceil(2)), 1u32 << (bits / 2));
        let blocks = u64::from(p.width.div_ceil(bw)) * u64::from(p.height.div_ceil(bh));
        (None, blocks * TILED_64KB_ALIGN_BYTES)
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
    // DST_SEL | BASE_LEVEL[15:12]=0 | LAST_LEVEL[19:16]=0 | SW_MODE[24:20] | BC_SWIZZLE=XYZW | TYPE
    let word3 = sw[0] as u32
        | (sw[1] as u32) << 3
        | (sw[2] as u32) << 6
        | (sw[3] as u32) << 9
        | hw_sw_mode << 20
        | TYPE_2D << 28;
    // DEPTH[12:0] (last layer, or the low pitch bits) | PITCH_MSB[13]
    let word4 = custom_pitch.map_or(0, |pe| ((pe - 1) & 0x1fff) | ((pe - 1) >> 13 & 1) << 13);
    // MAX_MIP[7:4]=0 | PERF_MOD[22:20]=4
    let word5 = 4 << 20;
    Ok([word0, word1, word2, word3, word4, word5, 0, 0])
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
    }

    #[test]
    fn refuses_mips_arrays_and_bc() {
        let base = ImageDescParams { va: 0x10_0000, width: 16, height: 16, ..ImageDescParams::default() };
        for p in [
            ImageDescParams { mip_levels: 2, ..base },
            ImageDescParams { array_layers: 2, view_type: ImageViewType::Tex2DArray, ..base },
            ImageDescParams { format: ImageFormat::Bc1RgbaUnorm, ..base },
        ] {
            assert!(build_image_descriptor_gfx10(&p).err().unwrap().contains("RDNA2"));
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
