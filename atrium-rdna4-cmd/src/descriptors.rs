//! GFX12 (RDNA4) hardware resource & sampler descriptors and descriptor-table layout.
//!
//! Covers:
//! - 8-dword `SQ_IMG_RSRC` (`T#`) descriptors for 2D sampled and storage images.
//! - 4-dword `SQ_IMG_SAMP` (`S#`) descriptors for texture samplers.
//! - 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptors for `IMAGE_BVH8_INTERSECT_RAY`.
//! - Descriptor-table offset calculation & byte-buffer packing matching
//!   `atrium-rdna4-compiler`'s ABI (8B buffer VAs, 32B-aligned 32B images,
//!   16B-aligned 16B samplers, 16B-aligned 16B BVH8 acceleration structures).

/// Maximum 2D image extent supported by descriptor parameters.
pub const MAX_IMAGE_DIM: u32 = 16384;
/// Required base VA and linear row-pitch alignment in bytes for GFX12 images.
pub const IMAGE_ALIGN_BYTES: u64 = 256;
/// Required base VA alignment in bytes for GFX12 BVH8 buffers.
pub const BVH_BASE_VA_ALIGN: u64 = 256;
/// Minimum BVH8 buffer size in bytes (one 128-byte node).
pub const BVH_MIN_SIZE_BYTES: u64 = 128;
/// Hardware BVH8 resource type tag (`SQ_RSRC_IMG_RESERVED_15`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_BVH: u32 = 15;
/// Hardware 2D image resource type tag (`SQ_RSRC_IMG_2D`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_2D: u32 = 9;

const VA_LIMIT: u64 = 1 << 48;

/// Channel selector values for `SQ_IMG_RSRC_WORD3.DST_SEL_{X,Y,Z,W}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ChannelSwizzle {
    /// Constant `0.0` / `0`.
    Zero = 0,
    /// Constant `1.0` / `1`.
    One = 1,
    /// Red / X component.
    R = 4,
    /// Green / Y component.
    G = 5,
    /// Blue / Z component.
    B = 6,
    /// Alpha / W component.
    A = 7,
}

/// Supported GFX12 image pixel formats for [`ImageDescParams`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// 8-bit per channel RGBA normalized unsigned (`VK_FORMAT_R8G8B8A8_UNORM`).
    Rgba8Unorm,
    /// 8-bit per channel BGRA normalized unsigned (`VK_FORMAT_B8G8R8A8_UNORM`).
    Bgra8Unorm,
    /// 8-bit per channel RGBA sRGB (`VK_FORMAT_R8G8B8A8_SRGB`).
    Rgba8Srgb,
    /// 16-bit half-float per channel RGBA (`VK_FORMAT_R16G16B16A16_SFLOAT`).
    Rgba16F,
    /// 32-bit float per channel RGBA (`VK_FORMAT_R32G32B32A32_SFLOAT`).
    Rgba32F,
    /// Single-channel 32-bit unsigned integer (`VK_FORMAT_R32_UINT`).
    R32Uint,
    /// Single-channel 32-bit float (`VK_FORMAT_R32_SFLOAT`).
    R32Float,
}

impl ImageFormat {
    /// Bytes per pixel/texel.
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Rgba8Unorm | Self::Bgra8Unorm | Self::Rgba8Srgb | Self::R32Uint | Self::R32Float => 4,
            Self::Rgba16F => 8,
            Self::Rgba32F => 16,
        }
    }

    /// Unified RDNA3/RDNA4 Buffer & Image Data Format ID.
    pub const fn hw_format(self) -> u32 {
        match self {
            Self::Rgba8Unorm | Self::Bgra8Unorm => 42, // IMG_FORMAT_8_8_8_8_UNORM
            Self::Rgba8Srgb => 66,                     // IMG_FORMAT_8_8_8_8_SRGB
            Self::Rgba16F => 57,                       // IMG_FORMAT_16_16_16_16_FLOAT
            Self::Rgba32F => 63,                       // IMG_FORMAT_32_32_32_32_FLOAT
            Self::R32Uint => 20,                       // IMG_FORMAT_32_UINT
            Self::R32Float => 22,                      // IMG_FORMAT_32_FLOAT
        }
    }

    /// Destination channel swizzle `[X, Y, Z, W]`.
    pub const fn swizzle(self) -> [ChannelSwizzle; 4] {
        use ChannelSwizzle::*;
        match self {
            Self::Rgba8Unorm | Self::Rgba8Srgb | Self::Rgba16F | Self::Rgba32F => [R, G, B, A],
            Self::Bgra8Unorm => [B, G, R, A],
            Self::R32Uint | Self::R32Float => [R, Zero, Zero, One],
        }
    }
}

/// Intended shader access mode for an image descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageUsage {
    /// Read-only sampled image (`IMAGE_SAMPLE*`, `IMAGE_LOAD`).
    Sampled,
    /// Read/write storage image (`IMAGE_LOAD`, `IMAGE_STORE`).
    Storage,
    /// Both sampled and storage usage.
    SampledAndStorage,
}

/// Parameters for building an 8-dword GFX12 `SQ_IMG_RSRC` 2D linear image descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDescParams {
    /// 256-byte aligned GPU virtual address of the image data.
    pub va: u64,
    /// Image width in pixels (`1..=16384`).
    pub width: u32,
    /// Image height in pixels (`1..=16384`).
    pub height: u32,
    /// Pixel format.
    pub format: ImageFormat,
    /// Linear row stride in bytes (`0` = compute `width * bpp` rounded up to 256 bytes;
    /// otherwise must be `>= width * bpp` and 256-byte aligned).
    pub pitch_bytes: u32,
    /// Intended shader usage (sampled vs storage).
    pub usage: ImageUsage,
}

/// Build an 8-dword GFX12 `SQ_IMG_RSRC` descriptor for a 2D linear image.
pub fn build_image_descriptor(p: &ImageDescParams) -> Result<[u32; 8], &'static str> {
    if p.va == 0 || p.va & (IMAGE_ALIGN_BYTES - 1) != 0 {
        return Err("image VA must be non-zero and 256-byte aligned");
    }
    if !(1..=MAX_IMAGE_DIM).contains(&p.width) || !(1..=MAX_IMAGE_DIM).contains(&p.height) {
        return Err("image dimensions must be within 1..=16384");
    }
    let bpp = p.format.bytes_per_pixel();
    let min_pitch = p
        .width
        .checked_mul(bpp)
        .ok_or("image row byte size overflow")?;
    let pitch_bytes = if p.pitch_bytes == 0 {
        min_pitch.next_multiple_of(IMAGE_ALIGN_BYTES as u32)
    } else {
        if p.pitch_bytes < min_pitch || p.pitch_bytes % (IMAGE_ALIGN_BYTES as u32) != 0 {
            return Err("image pitch_bytes must be >= width * bpp and 256-byte aligned");
        }
        p.pitch_bytes
    };
    let total_bytes = u64::from(pitch_bytes)
        .checked_mul(u64::from(p.height))
        .ok_or("image byte footprint overflow")?;
    if p.va.checked_add(total_bytes).is_none_or(|end| end > VA_LIMIT) {
        return Err("image address range exceeds 48-bit GPU VA limit");
    }
    let pitch_pixels = pitch_bytes / bpp;
    if pitch_pixels == 0 || pitch_pixels > MAX_IMAGE_DIM {
        return Err("image pitch in pixels must be within 1..=16384");
    }
    let w_m1 = p.width - 1;
    let h_m1 = p.height - 1;
    let sw = p.format.swizzle();

    // SQ_IMG_RSRC_WORD0: BASE_ADDRESS[39:8]
    let word0 = ((p.va >> 8) & 0xffff_ffff) as u32;
    // SQ_IMG_RSRC_WORD1: BASE_ADDRESS_HI[47:40] | FORMAT_GFX12[24:17] | WIDTH_LO[31:30]
    let word1 = (((p.va >> 40) & 0xff) as u32)
        | ((p.format.hw_format() & 0xff) << 17)
        | ((w_m1 & 0x3) << 30);
    // SQ_IMG_RSRC_WORD2: WIDTH_HI[13:0] | HEIGHT[29:14]
    let word2 = ((w_m1 >> 2) & 0x3fff) | ((h_m1 & 0xffff) << 14);
    // SQ_IMG_RSRC_WORD3: DST_SEL_{X,Y,Z,W}[11:0] | SW_MODE=0 (linear) | TYPE=2D (9 << 28)
    let word3 = (sw[0] as u32)
        | ((sw[1] as u32) << 3)
        | ((sw[2] as u32) << 6)
        | ((sw[3] as u32) << 9)
        | (SQ_RSRC_IMG_TYPE_2D << 28);
    // SQ_IMG_RSRC_WORD4: linear pitch in pixels - 1 in [13:0], BASE_ARRAY = 0.
    let word4 = (pitch_pixels - 1) & 0x3fff;
    // SQ_IMG_RSRC_WORD5: PERF_MOD = 4 ([22:20]), UAV3D = 0, MIN_LOD_LO_GFX12 = 0.
    // Storage usage keeps PERF_MOD = 4 and clears sampler-only LOD clamping.
    let word5 = match p.usage {
        ImageUsage::Sampled | ImageUsage::Storage | ImageUsage::SampledAndStorage => 4 << 20,
    };
    // SQ_IMG_RSRC_WORD6: MAX_UNCOMPRESSED_BLOCK_SIZE = 1 ([15]), MAX_COMPRESSED_BLOCK_SIZE = 0.
    let word6 = 1u32 << 15;
    let word7 = 0u32;

    Ok([word0, word1, word2, word3, word4, word5, word6, word7])
}

/// Magnification / minification texture filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum SamplerFilter {
    /// Nearest-neighbor (`SQ_TEX_XY_FILTER_POINT`).
    #[default]
    Nearest = 0,
    /// Bilinear (`SQ_TEX_XY_FILTER_BILINEAR`).
    Linear = 1,
}

/// Texture coordinate wrap/clamp addressing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum SamplerAddressMode {
    /// Repeat / wrap (`SQ_TEX_WRAP`).
    #[default]
    Repeat = 0,
    /// Mirrored repeat (`SQ_TEX_MIRROR`).
    MirroredRepeat = 1,
    /// Clamp to edge (`SQ_TEX_CLAMP_HALF_BORDER` / last texel).
    ClampToEdge = 2,
    /// Clamp to border color (`SQ_TEX_CLAMP_BORDER`).
    ClampToBorder = 4,
}

/// Mipmap filtering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum SamplerMipmapMode {
    /// Disable mipmapping (`SQ_TEX_MIP_FILTER_NONE`).
    #[default]
    None = 0,
    /// Nearest mip level (`SQ_TEX_MIP_FILTER_POINT`).
    Nearest = 1,
    /// Trilinear interpolation between mip levels (`SQ_TEX_MIP_FILTER_LINEAR`).
    Linear = 2,
}

/// Parameters for building a 4-dword GFX12 `SQ_IMG_SAMP` descriptor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplerDescParams {
    /// Magnification filter.
    pub mag_filter: SamplerFilter,
    /// Minification filter.
    pub min_filter: SamplerFilter,
    /// Mipmap filter.
    pub mipmap_mode: SamplerMipmapMode,
    /// Addressing mode for U (X).
    pub address_mode_u: SamplerAddressMode,
    /// Addressing mode for V (Y).
    pub address_mode_v: SamplerAddressMode,
    /// Addressing mode for W (Z).
    pub address_mode_w: SamplerAddressMode,
    /// Minimum LOD clamp (`0.0..=17.0`).
    pub min_lod: f32,
    /// Maximum LOD clamp (`0.0..=17.0`).
    pub max_lod: f32,
    /// Signed LOD bias (`-64.0..=63.996`).
    pub lod_bias: f32,
    /// True to sample with unnormalized texel coordinates `[0, width)`.
    pub unnormalized_coords: bool,
}

impl Default for SamplerDescParams {
    fn default() -> Self {
        Self {
            mag_filter: SamplerFilter::Nearest,
            min_filter: SamplerFilter::Nearest,
            mipmap_mode: SamplerMipmapMode::None,
            address_mode_u: SamplerAddressMode::ClampToEdge,
            address_mode_v: SamplerAddressMode::ClampToEdge,
            address_mode_w: SamplerAddressMode::ClampToEdge,
            min_lod: 0.0,
            max_lod: 17.0,
            lod_bias: 0.0,
            unnormalized_coords: false,
        }
    }
}

fn encode_u5_8(v: f32) -> u32 {
    let clamped = v.clamp(0.0, 17.0);
    ((clamped * 256.0).round() as u32).min(0x1fff)
}

fn encode_s6_8(v: f32) -> u32 {
    let clamped = v.clamp(-32.0, 31.996_094);
    let scaled = (clamped * 256.0).round() as i32;
    (scaled as u32) & 0x3fff
}

/// Build a 4-dword GFX12 `SQ_IMG_SAMP` descriptor.
pub fn build_sampler_descriptor(p: &SamplerDescParams) -> Result<[u32; 4], &'static str> {
    if !p.min_lod.is_finite() || !p.max_lod.is_finite() || !p.lod_bias.is_finite() {
        return Err("sampler LOD values must be finite");
    }
    if p.min_lod > p.max_lod {
        return Err("sampler min_lod must be <= max_lod");
    }

    // SQ_IMG_SAMP_WORD0: CLAMP_X[2:0] | CLAMP_Y[5:3] | CLAMP_Z[8:6] | FORCE_UNNORMALIZED[15]
    let word0 = (p.address_mode_u as u32)
        | ((p.address_mode_v as u32) << 3)
        | ((p.address_mode_w as u32) << 6)
        | (u32::from(p.unnormalized_coords) << 15);

    // SQ_IMG_SAMP_WORD1 (GFX12): MIN_LOD_GFX12[12:0] | MAX_LOD_GFX12[25:13]
    let word1 = encode_u5_8(p.min_lod) | (encode_u5_8(p.max_lod) << 13);

    // SQ_IMG_SAMP_WORD2: LOD_BIAS[13:0] | XY_MAG_FILTER[21:20] | XY_MIN_FILTER[23:22] | MIP_FILTER[27:26]
    let word2 = encode_s6_8(p.lod_bias)
        | ((p.mag_filter as u32) << 20)
        | ((p.min_filter as u32) << 22)
        | ((p.mipmap_mode as u32) << 26);

    // SQ_IMG_SAMP_WORD3: BORDER_COLOR_TYPE=0 (transparent black)
    let word3 = 0u32;

    Ok([word0, word1, word2, word3])
}

/// Hardware bounding-box sorting mode encoded in GFX12 BVH8 `SQ_IMG_RSRC_WORD3[23:22]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum BoxSortMode {
    /// Disable hardware box sorting.
    Disabled = 0,
    /// Sort hitting children front-to-back by ray entry `t` (default).
    #[default]
    Closest = 1,
    /// Sort by largest intersection interval.
    Largest = 2,
    /// Sort by midpoint distance.
    Midpoint = 3,
}

impl BoxSortMode {
    fn from_raw(raw: u32) -> Self {
        match raw & 0x3 {
            0 => Self::Disabled,
            1 => Self::Closest,
            2 => Self::Largest,
            _ => Self::Midpoint,
        }
    }
}

/// Decoded fields of a 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BvhRsrcInfo {
    /// 256-byte aligned BVH base virtual address.
    pub base_va: u64,
    /// Encoded buffer size in bytes (`(word2 + 1) * 8`).
    pub size_bytes: u64,
    /// Hardware resource type nibble (`15` for BVH).
    pub rsrc_type: u32,
    /// Hardware box sorting mode.
    pub box_sort: BoxSortMode,
    /// Whether hardware node pointer culling flags are enabled.
    pub pointer_flags: bool,
}

/// Build the canonical 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor for `IMAGE_BVH8_INTERSECT_RAY`.
///
/// Matches `atrium-rdna4-rt` and `atrium-rdna4-compiler` bit-for-bit:
/// enables `BoxSortMode::Closest` and hardware pointer flags.
pub fn bvh_rsrc_descriptor(base_va: u64, size_bytes: u64) -> Result<[u32; 4], &'static str> {
    bvh_rsrc_descriptor_with_flags(base_va, size_bytes, BoxSortMode::Closest, true)
}

/// Maximum BVH8 buffer size representable in `SQ_IMG_RSRC_WORD2` (`(0x3fff_ffff + 1) * 8 = 8 GiB`).
const BVH_MAX_SIZE_BYTES: u64 = 0x4000_0000 << 3;

/// Build a 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor with explicit box-sort and pointer flags.
pub fn bvh_rsrc_descriptor_with_flags(
    base_va: u64,
    size_bytes: u64,
    box_sort: BoxSortMode,
    pointer_flags: bool,
) -> Result<[u32; 4], &'static str> {
    if base_va == 0 || (base_va & (BVH_BASE_VA_ALIGN - 1)) != 0 {
        return Err("BVH base_va must be non-zero and 256-byte aligned");
    }
    if size_bytes < BVH_MIN_SIZE_BYTES {
        return Err("BVH buffer size_bytes must be at least 128 bytes");
    }
    if size_bytes % 8 != 0 {
        return Err("BVH buffer size_bytes must be 8-byte aligned");
    }
    if size_bytes > BVH_MAX_SIZE_BYTES {
        return Err("BVH buffer size_bytes exceeds 8 GiB hardware limit");
    }
    if base_va.checked_add(size_bytes).is_none_or(|end| end > VA_LIMIT) {
        return Err("BVH address range exceeds 48-bit GPU VA limit");
    }

    let word0 = ((base_va >> 8) & 0xffff_ffff) as u32;
    let word1 = ((base_va >> 40) & 0x00ff_ffff) as u32;
    let word2 = ((size_bytes >> 3) - 1) as u32;
    let word3 = (SQ_RSRC_IMG_TYPE_BVH << 28)
        | (u32::from(pointer_flags) << 24)
        | ((box_sort as u32) << 22);

    Ok([word0, word1, word2, word3])
}

/// Decode and validate a 4-dword GFX12 BVH8 `SQ_IMG_RSRC` descriptor.
pub fn decode_bvh_rsrc_descriptor(words: [u32; 4]) -> Result<BvhRsrcInfo, &'static str> {
    let rsrc_type = (words[3] >> 28) & 0xf;
    if rsrc_type != SQ_RSRC_IMG_TYPE_BVH {
        return Err("descriptor is not a GFX12 BVH8 resource (TYPE != 15)");
    }
    let base_va = (u64::from(words[0]) << 8) | (u64::from(words[1] & 0x00ff_ffff) << 40);
    let size_bytes = (u64::from(words[2] & 0x3fff_ffff) + 1) << 3;
    let pointer_flags = ((words[3] >> 24) & 1) != 0;
    let box_sort = BoxSortMode::from_raw(words[3] >> 22);
    Ok(BvhRsrcInfo {
        base_va,
        size_bytes,
        rsrc_type,
        box_sort,
        pointer_flags,
    })
}

/// Layout calculator for the pinned GFX12 shader descriptor table.
///
/// Matches `atrium_rdna4_compiler::Abi`:
/// - `0..`: `buffers` (8 bytes per `u64` buffer VA)
/// - 32B-aligned: `images` (32 bytes per 8-dword `SQ_IMG_RSRC`)
/// - 16B-aligned: `samplers` (16 bytes per 4-dword `SQ_IMG_SAMP`)
/// - 16B-aligned: `accel_structs` (16 bytes per 4-dword BVH8 `SQ_IMG_RSRC`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DescriptorTableLayout {
    /// Number of 8-byte buffer VA entries.
    pub num_buffers: usize,
    /// Number of 32-byte image `SQ_IMG_RSRC` entries.
    pub num_images: usize,
    /// Number of 16-byte sampler `SQ_IMG_SAMP` entries.
    pub num_samplers: usize,
    /// Number of 16-byte BVH8 `SQ_IMG_RSRC` entries.
    pub num_accels: usize,
}

impl DescriptorTableLayout {
    /// Create a descriptor-table layout for the given slot counts.
    pub const fn new(
        num_buffers: usize,
        num_images: usize,
        num_samplers: usize,
        num_accels: usize,
    ) -> Self {
        Self {
            num_buffers,
            num_images,
            num_samplers,
            num_accels,
        }
    }

    /// Create a descriptor-table layout for the given slot counts, returning an
    /// error if any byte offset or total size would overflow `usize`.
    pub fn try_new(
        num_buffers: usize,
        num_images: usize,
        num_samplers: usize,
        num_accels: usize,
    ) -> Result<Self, &'static str> {
        let layout = Self {
            num_buffers,
            num_images,
            num_samplers,
            num_accels,
        };
        layout.try_total_bytes()?;
        Ok(layout)
    }

    /// Checked byte offset of `buffers[index]`.
    pub fn try_buffer_offset(&self, index: usize) -> Result<usize, &'static str> {
        index
            .checked_mul(8)
            .ok_or("descriptor table buffer offset overflow")
    }

    /// Byte offset of `buffers[index]`.
    pub const fn buffer_offset(&self, index: usize) -> usize {
        index * 8
    }

    /// Checked byte offset of `images[0]` (32-byte aligned).
    pub fn try_images_base(&self) -> Result<usize, &'static str> {
        self.num_buffers
            .checked_mul(8)
            .and_then(|b| b.checked_next_multiple_of(32))
            .ok_or("descriptor table images base overflow")
    }

    /// Byte offset of `images[0]` (32-byte aligned).
    pub const fn images_base(&self) -> usize {
        (self.num_buffers * 8).next_multiple_of(32)
    }

    /// Checked byte offset of `images[index]`.
    pub fn try_image_offset(&self, index: usize) -> Result<usize, &'static str> {
        let base = self.try_images_base()?;
        index
            .checked_mul(32)
            .and_then(|off| base.checked_add(off))
            .ok_or("descriptor table image offset overflow")
    }

    /// Byte offset of `images[index]`.
    pub const fn image_offset(&self, index: usize) -> usize {
        self.images_base() + index * 32
    }

    /// Checked byte offset of `samplers[0]` (16-byte aligned).
    pub fn try_samplers_base(&self) -> Result<usize, &'static str> {
        let base = self.try_images_base()?;
        self.num_images
            .checked_mul(32)
            .and_then(|b| base.checked_add(b))
            .and_then(|b| b.checked_next_multiple_of(16))
            .ok_or("descriptor table samplers base overflow")
    }

    /// Byte offset of `samplers[0]` (16-byte aligned).
    pub const fn samplers_base(&self) -> usize {
        (self.images_base() + self.num_images * 32).next_multiple_of(16)
    }

    /// Checked byte offset of `samplers[index]`.
    pub fn try_sampler_offset(&self, index: usize) -> Result<usize, &'static str> {
        let base = self.try_samplers_base()?;
        index
            .checked_mul(16)
            .and_then(|off| base.checked_add(off))
            .ok_or("descriptor table sampler offset overflow")
    }

    /// Byte offset of `samplers[index]`.
    pub const fn sampler_offset(&self, index: usize) -> usize {
        self.samplers_base() + index * 16
    }

    /// Checked byte offset of `accel_structs[0]` (16-byte aligned).
    pub fn try_accels_base(&self) -> Result<usize, &'static str> {
        let base = self.try_samplers_base()?;
        self.num_samplers
            .checked_mul(16)
            .and_then(|b| base.checked_add(b))
            .and_then(|b| b.checked_next_multiple_of(16))
            .ok_or("descriptor table accels base overflow")
    }

    /// Byte offset of `accel_structs[0]` (16-byte aligned).
    pub const fn accels_base(&self) -> usize {
        (self.samplers_base() + self.num_samplers * 16).next_multiple_of(16)
    }

    /// Checked byte offset of `accel_structs[index]`.
    pub fn try_accel_offset(&self, index: usize) -> Result<usize, &'static str> {
        let base = self.try_accels_base()?;
        index
            .checked_mul(16)
            .and_then(|off| base.checked_add(off))
            .ok_or("descriptor table accel offset overflow")
    }

    /// Byte offset of `accel_structs[index]`.
    pub const fn accel_offset(&self, index: usize) -> usize {
        self.accels_base() + index * 16
    }

    /// Checked total byte size of the packed descriptor table.
    pub fn try_total_bytes(&self) -> Result<usize, &'static str> {
        let base = self.try_accels_base()?;
        self.num_accels
            .checked_mul(16)
            .and_then(|b| base.checked_add(b))
            .ok_or("descriptor table total byte size overflow")
    }

    /// Total byte size of the packed descriptor table.
    pub const fn total_bytes(&self) -> usize {
        self.accels_base() + self.num_accels * 16
    }
}

/// Packed CPU-side byte builder for a GFX12 descriptor table.
#[derive(Debug, Clone)]
pub struct DescriptorTableBuilder {
    layout: DescriptorTableLayout,
    bytes: Vec<u8>,
}

impl DescriptorTableBuilder {
    /// Allocate a zero-initialized descriptor table buffer for `layout`.
    pub fn new(layout: DescriptorTableLayout) -> Self {
        Self::try_new(layout).expect("descriptor table layout byte size overflow")
    }

    /// Allocate a zero-initialized descriptor table buffer for `layout`,
    /// returning an error if the layout overflows `usize`.
    pub fn try_new(layout: DescriptorTableLayout) -> Result<Self, &'static str> {
        let total = layout.try_total_bytes()?;
        Ok(Self {
            layout,
            bytes: vec![0u8; total],
        })
    }

    /// The underlying layout.
    pub const fn layout(&self) -> DescriptorTableLayout {
        self.layout
    }

    /// Write a 64-bit buffer VA at `buffers[index]`.
    pub fn set_buffer(&mut self, index: usize, va: u64) -> Result<(), &'static str> {
        if index >= self.layout.num_buffers {
            return Err("buffer descriptor index out of bounds");
        }
        let off = self.layout.try_buffer_offset(index)?;
        let end = off.checked_add(8).ok_or("buffer descriptor offset overflow")?;
        let slice = self
            .bytes
            .get_mut(off..end)
            .ok_or("descriptor table buffer truncated")?;
        slice.copy_from_slice(&va.to_le_bytes());
        Ok(())
    }

    /// Write an 8-dword `SQ_IMG_RSRC` descriptor at `images[index]`.
    pub fn set_image(&mut self, index: usize, desc: [u32; 8]) -> Result<(), &'static str> {
        if index >= self.layout.num_images {
            return Err("image descriptor index out of bounds");
        }
        let off = self.layout.try_image_offset(index)?;
        let end = off.checked_add(32).ok_or("image descriptor offset overflow")?;
        let slice = self
            .bytes
            .get_mut(off..end)
            .ok_or("descriptor table buffer truncated")?;
        for (i, w) in desc.iter().enumerate() {
            slice[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        Ok(())
    }

    /// Write a 4-dword `SQ_IMG_SAMP` descriptor at `samplers[index]`.
    pub fn set_sampler(&mut self, index: usize, desc: [u32; 4]) -> Result<(), &'static str> {
        if index >= self.layout.num_samplers {
            return Err("sampler descriptor index out of bounds");
        }
        let off = self.layout.try_sampler_offset(index)?;
        let end = off.checked_add(16).ok_or("sampler descriptor offset overflow")?;
        let slice = self
            .bytes
            .get_mut(off..end)
            .ok_or("descriptor table buffer truncated")?;
        for (i, w) in desc.iter().enumerate() {
            slice[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        Ok(())
    }

    /// Write a 4-dword BVH8 `SQ_IMG_RSRC` descriptor at `accel_structs[index]`.
    pub fn set_accel(&mut self, index: usize, desc: [u32; 4]) -> Result<(), &'static str> {
        if index >= self.layout.num_accels {
            return Err("acceleration structure descriptor index out of bounds");
        }
        let off = self.layout.try_accel_offset(index)?;
        let end = off.checked_add(16).ok_or("accel descriptor offset overflow")?;
        let slice = self
            .bytes
            .get_mut(off..end)
            .ok_or("descriptor table buffer truncated")?;
        for (i, w) in desc.iter().enumerate() {
            slice[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
        }
        Ok(())
    }

    /// Borrow the packed little-endian descriptor table bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Consume the builder and return the packed little-endian bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_descriptor_encodes_dimensions_formats_and_pitch() {
        let desc = build_image_descriptor(&ImageDescParams {
            va: 0x101_2345_6700,
            width: 1920,
            height: 1080,
            format: ImageFormat::Bgra8Unorm,
            pitch_bytes: 0,
            usage: ImageUsage::Sampled,
        })
        .unwrap();
        assert_eq!(desc[0], 0x0123_4567);
        assert_eq!(desc[1] & 0xff, 1);
        assert_eq!((desc[1] >> 17) & 0xff, 42);
        assert_eq!(desc[1] >> 30, 1919 & 3);
        assert_eq!(desc[2] & 0x3fff, 1919 >> 2);
        assert_eq!((desc[2] >> 14) & 0xffff, 1079);
        assert_eq!(desc[3] & 0xfff, 6 | (5 << 3) | (4 << 6) | (7 << 9));
        assert_eq!(desc[3] >> 28, SQ_RSRC_IMG_TYPE_2D);
        // 1920 * 4 = 7680 -> 256B aligned = 7680 bytes = 1920 pixels -> pitch - 1 = 1919
        assert_eq!(desc[4] & 0x3fff, 1919);
        assert_eq!(desc[5], 4 << 20);
        assert_eq!(desc[6], 1 << 15);
        assert_eq!(desc[7], 0);
    }

    #[test]
    fn image_descriptor_supports_all_formats_and_rejects_bad_inputs() {
        let cases = [
            (ImageFormat::Rgba8Unorm, 42, [4, 5, 6, 7]),
            (ImageFormat::Bgra8Unorm, 42, [6, 5, 4, 7]),
            (ImageFormat::Rgba8Srgb, 66, [4, 5, 6, 7]),
            (ImageFormat::Rgba16F, 57, [4, 5, 6, 7]),
            (ImageFormat::Rgba32F, 63, [4, 5, 6, 7]),
            (ImageFormat::R32Uint, 20, [4, 0, 0, 1]),
            (ImageFormat::R32Float, 22, [4, 0, 0, 1]),
        ];
        for (format, hw, sw) in cases {
            let d = build_image_descriptor(&ImageDescParams {
                va: 0x10_0000,
                width: 100,
                height: 50,
                format,
                pitch_bytes: 0,
                usage: ImageUsage::Storage,
            })
            .unwrap();
            assert_eq!((d[1] >> 17) & 0xff, hw);
            assert_eq!(d[3] & 0xfff, sw[0] | (sw[1] << 3) | (sw[2] << 6) | (sw[3] << 9));
            assert_eq!(d[5], 4 << 20);
            assert_eq!(d[6], 1 << 15);
        }

        // Unaligned VA
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0080,
            width: 64,
            height: 64,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: 0,
            usage: ImageUsage::Sampled,
        })
        .is_err());
        // Too-small pitch
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 128,
            height: 64,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: 256,
            usage: ImageUsage::Sampled,
        })
        .is_err());
    }

    #[test]
    fn sampler_descriptor_encodes_filters_wrap_and_lod() {
        let d = build_sampler_descriptor(&SamplerDescParams {
            mag_filter: SamplerFilter::Linear,
            min_filter: SamplerFilter::Linear,
            mipmap_mode: SamplerMipmapMode::Linear,
            address_mode_u: SamplerAddressMode::Repeat,
            address_mode_v: SamplerAddressMode::MirroredRepeat,
            address_mode_w: SamplerAddressMode::ClampToBorder,
            min_lod: 1.0,
            max_lod: 8.5,
            lod_bias: -1.5,
            unnormalized_coords: false,
        })
        .unwrap();
        assert_eq!(d[0], 0 | (1 << 3) | (4 << 6));
        assert_eq!(d[1] & 0x1fff, 256);
        assert_eq!((d[1] >> 13) & 0x1fff, 8 * 256 + 128);
        assert_eq!(d[2] & 0x3fff, ((-384i32) as u32) & 0x3fff);
        assert_eq!((d[2] >> 20) & 3, 1);
        assert_eq!((d[2] >> 22) & 3, 1);
        assert_eq!((d[2] >> 26) & 3, 2);
        assert_eq!(d[3], 0);
    }

    #[test]
    fn bvh_rsrc_descriptor_matches_rt_bvh_contract() {
        let va = 0x202_3456_7800;
        let size = 4096;
        let d = bvh_rsrc_descriptor(va, size).unwrap();
        assert_eq!(d[0], 0x0234_5678);
        assert_eq!(d[1], 0x2);
        assert_eq!(d[2], (4096 >> 3) - 1);
        assert_eq!(d[3], (15 << 28) | (1 << 24) | (1 << 22));
        let decoded = decode_bvh_rsrc_descriptor(d).unwrap();
        assert_eq!(decoded.base_va, va);
        assert_eq!(decoded.size_bytes, size);
        assert_eq!(decoded.rsrc_type, 15);
        assert_eq!(decoded.box_sort, BoxSortMode::Closest);
        assert!(decoded.pointer_flags);

        assert!(bvh_rsrc_descriptor(0x1080, 256).is_err());
        assert!(bvh_rsrc_descriptor(0x1000, 64).is_err());

        let d_custom =
            bvh_rsrc_descriptor_with_flags(va, size, BoxSortMode::Disabled, false).unwrap();
        assert_eq!(d_custom[3], 15 << 28);
        let decoded_custom = decode_bvh_rsrc_descriptor(d_custom).unwrap();
        assert_eq!(decoded_custom.box_sort, BoxSortMode::Disabled);
        assert!(!decoded_custom.pointer_flags);
    }

    #[test]
    fn image_explicit_pitch_and_sampler_unnormalized() {
        let img = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 100,
            height: 32,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: 512,
            usage: ImageUsage::SampledAndStorage,
        })
        .unwrap();
        assert_eq!(img[4] & 0x3fff, (512 / 4) - 1);

        let samp = build_sampler_descriptor(&SamplerDescParams {
            unnormalized_coords: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(samp[0] & (1 << 15), 1 << 15);
        assert!(build_sampler_descriptor(&SamplerDescParams {
            min_lod: 5.0,
            max_lod: 2.0,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn descriptor_table_layout_matches_compiler_abi() {
        let layout = DescriptorTableLayout::new(3, 2, 1, 1);
        assert_eq!(layout.buffer_offset(0), 0);
        assert_eq!(layout.buffer_offset(2), 16);
        assert_eq!(layout.images_base(), 32);
        assert_eq!(layout.image_offset(1), 64);
        assert_eq!(layout.samplers_base(), 96);
        assert_eq!(layout.accels_base(), 112);
        assert_eq!(layout.total_bytes(), 128);

        let mut b = DescriptorTableBuilder::new(layout);
        b.set_buffer(0, 0xdead_beef_0000).unwrap();
        let img = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: 0,
            usage: ImageUsage::Sampled,
        })
        .unwrap();
        b.set_image(1, img).unwrap();
        let samp = build_sampler_descriptor(&SamplerDescParams::default()).unwrap();
        b.set_sampler(0, samp).unwrap();
        let bvh = bvh_rsrc_descriptor(0x20_0000, 1024).unwrap();
        b.set_accel(0, bvh).unwrap();
        let bytes = b.into_bytes();
        assert_eq!(bytes.len(), 128);
        assert_eq!(u64::from_le_bytes(bytes[0..8].try_into().unwrap()), 0xdead_beef_0000);
        assert_eq!(u32::from_le_bytes(bytes[64..68].try_into().unwrap()), img[0]);
        assert_eq!(u32::from_le_bytes(bytes[96..100].try_into().unwrap()), samp[0]);
        assert_eq!(u32::from_le_bytes(bytes[112..116].try_into().unwrap()), bvh[0]);
    }

    #[test]
    fn regression_descriptor_pitch_bvh_and_table_overflow_checks() {
        // HIGH #6: pitch_pixels > 16384 rejected in build_image_descriptor
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 64,
            height: 1,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: 16385 * 4, // wait: must be 256B aligned -> 16384*4 + 256 = 16448 px
            usage: ImageUsage::Sampled,
        })
        .is_err());

        // HIGH #7: checked DescriptorTableLayout::try_new & DescriptorTableBuilder::try_new
        assert!(DescriptorTableLayout::try_new(usize::MAX, 0, 0, 0).is_err());
        assert!(DescriptorTableLayout::try_new(0, usize::MAX / 16, 0, 0).is_err());
        assert!(DescriptorTableLayout::try_new(0, 0, usize::MAX / 8, 0).is_err());
        assert!(DescriptorTableLayout::try_new(0, 0, 0, usize::MAX / 8).is_err());
        let overflow_layout = DescriptorTableLayout::new(usize::MAX / 4, 1, 1, 1);
        assert!(DescriptorTableBuilder::try_new(overflow_layout).is_err());

        // MEDIUM #19: bvh_rsrc_descriptor rejects > 48-bit VA, non-8B size, and > 8 GiB size
        assert!(bvh_rsrc_descriptor(0, 128).is_err());
        assert!(bvh_rsrc_descriptor(1u64 << 48, 128).is_err());
        assert!(bvh_rsrc_descriptor(0x1000, 132).is_err());
        assert!(bvh_rsrc_descriptor(0x1000, (0x4000_0000u64 << 3) + 8).is_err());
    }
}
