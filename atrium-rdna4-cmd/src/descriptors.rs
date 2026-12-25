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
/// Maximum texel count supported by 1D linear texel-buffer descriptors.
pub const MAX_TEXEL_BUFFER_ELEMENTS: u32 = 65_536;
/// Maximum mipmap count supported by [`ImageDescParams`].
pub const MAX_MIP_LEVELS: u32 = 14;
/// Maximum array layer count supported by [`ImageDescParams`].
pub const MAX_ARRAY_LAYERS: u32 = 256;
/// Required base VA and linear slice alignment in bytes for GFX12 images.
pub const IMAGE_ALIGN_BYTES: u64 = 256;
/// GFX12 `ADDR3_LINEAR` row pitch alignment in bytes for mipmapped, 3D, and BCn images.
pub const GFX12_LINEAR_ROW_ALIGN_BYTES: u64 = 128;
/// GFX12 linear image swizzle mode (`ADDR3_LINEAR = 0`).
pub const SW_MODE_LINEAR: u32 = 0;
/// GFX12 64 KiB 2D tiled swizzle mode (`ADDR3_64KB_2D = 3`).
pub const SW_MODE_64KB_2D: u32 = 3;
/// gfx10.3 only: `SW_64KB_R_X`, the 64 KiB colour swizzle radv picks for
/// gfx1036 render targets. An image allocated with it keeps it: its
/// descriptors, colour target, copies and readback all use this value, never
/// one derived from a view's format. The GFX12 builders refuse it.
pub const SW_MODE_GFX10_64KB_R_X: u32 = 27;
/// Required GPU virtual address alignment (64 KiB) for `SW_MODE_64KB_2D` tiled images.
pub const TILED_64KB_ALIGN_BYTES: u64 = 1 << 16;
/// Required base VA alignment in bytes for GFX12 BVH8 buffers.
pub const BVH_BASE_VA_ALIGN: u64 = 256;
/// Minimum BVH8 buffer size in bytes (one 128-byte node).
pub const BVH_MIN_SIZE_BYTES: u64 = 128;
/// Hardware BVH8 resource type tag (`SQ_RSRC_IMG_RESERVED_15`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_BVH: u32 = 15;
/// Hardware 1D image resource type tag (`SQ_RSRC_IMG_1D`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_1D: u32 = 8;
/// Hardware 2D image resource type tag (`SQ_RSRC_IMG_2D`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_2D: u32 = 9;
/// Hardware 3D image resource type tag (`SQ_RSRC_IMG_3D`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_3D: u32 = 10;
/// Hardware cubemap image resource type tag (`SQ_RSRC_IMG_CUBE`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_CUBE: u32 = 11;
/// Hardware 1D array image resource type tag (`SQ_RSRC_IMG_1D_ARRAY`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_1D_ARRAY: u32 = 12;
/// Hardware 2D array image resource type tag (`SQ_RSRC_IMG_2D_ARRAY`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_2D_ARRAY: u32 = 13;
/// Hardware 2D MSAA image resource type tag (`SQ_RSRC_IMG_2D_MSAA`) in `SQ_IMG_RSRC_WORD3[31:28]`.
pub const SQ_RSRC_IMG_TYPE_2D_MSAA: u32 = 14;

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

pub use crate::graphics::CompareOp;

/// Supported GFX12 image pixel formats for [`ImageDescParams`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// 8-bit single-channel normalized unsigned (`VK_FORMAT_R8_UNORM`).
    R8Unorm,
    /// 8-bit single-channel normalized signed (`VK_FORMAT_R8_SNORM`).
    R8Snorm,
    /// 8-bit single-channel unsigned integer (`VK_FORMAT_R8_UINT`).
    R8Uint,
    /// 8-bit single-channel signed integer (`VK_FORMAT_R8_SINT`).
    R8Sint,
    /// 8-bit two-channel RG normalized unsigned (`VK_FORMAT_R8G8_UNORM`).
    Rg8Unorm,
    /// 8-bit two-channel RG normalized signed (`VK_FORMAT_R8G8_SNORM`).
    Rg8Snorm,
    /// 8-bit two-channel RG unsigned integer (`VK_FORMAT_R8G8_UINT`).
    Rg8Uint,
    /// 8-bit two-channel RG signed integer (`VK_FORMAT_R8G8_SINT`).
    Rg8Sint,
    /// 8-bit per channel RGBA normalized unsigned (`VK_FORMAT_R8G8B8A8_UNORM`).
    Rgba8Unorm,
    /// 8-bit per channel RGBA normalized signed (`VK_FORMAT_R8G8B8A8_SNORM`).
    Rgba8Snorm,
    /// 8-bit per channel RGBA unsigned integer (`VK_FORMAT_R8G8B8A8_UINT`).
    Rgba8Uint,
    /// 8-bit per channel RGBA signed integer (`VK_FORMAT_R8G8B8A8_SINT`).
    Rgba8Sint,
    /// 8-bit per channel BGRA normalized unsigned (`VK_FORMAT_B8G8R8A8_UNORM`).
    Bgra8Unorm,
    /// 8-bit per channel RGBA sRGB (`VK_FORMAT_R8G8B8A8_SRGB`).
    Rgba8Srgb,
    /// 8-bit per channel BGRA sRGB (`VK_FORMAT_B8G8R8A8_SRGB`).
    Bgra8Srgb,
    /// 16-bit single-channel normalized unsigned (`VK_FORMAT_R16_UNORM`).
    R16Unorm,
    /// 16-bit single-channel normalized signed (`VK_FORMAT_R16_SNORM`).
    R16Snorm,
    /// 16-bit single-channel unsigned integer (`VK_FORMAT_R16_UINT`).
    R16Uint,
    /// 16-bit single-channel signed integer (`VK_FORMAT_R16_SINT`).
    R16Sint,
    /// 16-bit single-channel half-float (`VK_FORMAT_R16_SFLOAT`).
    R16Sfloat,
    /// 16-bit two-channel RG normalized unsigned (`VK_FORMAT_R16G16_UNORM`).
    Rg16Unorm,
    /// 16-bit two-channel RG normalized signed (`VK_FORMAT_R16G16_SNORM`).
    Rg16Snorm,
    /// 16-bit two-channel RG unsigned integer (`VK_FORMAT_R16G16_UINT`).
    Rg16Uint,
    /// 16-bit two-channel RG signed integer (`VK_FORMAT_R16G16_SINT`).
    Rg16Sint,
    /// 16-bit two-channel RG half-float (`VK_FORMAT_R16G16_SFLOAT`).
    Rg16Sfloat,
    /// 16-bit per channel RGBA normalized unsigned (`VK_FORMAT_R16G16B16A16_UNORM`).
    Rgba16Unorm,
    /// 16-bit per channel RGBA normalized signed (`VK_FORMAT_R16G16B16A16_SNORM`).
    Rgba16Snorm,
    /// 16-bit per channel RGBA unsigned integer (`VK_FORMAT_R16G16B16A16_UINT`).
    Rgba16Uint,
    /// 16-bit per channel RGBA signed integer (`VK_FORMAT_R16G16B16A16_SINT`).
    Rgba16Sint,
    /// 16-bit half-float per channel RGBA (`VK_FORMAT_R16G16B16A16_SFLOAT`).
    Rgba16F,
    /// 32-bit per channel RGBA unsigned integer (`VK_FORMAT_R32G32B32A32_UINT`).
    Rgba32Uint,
    /// 32-bit per channel RGBA signed integer (`VK_FORMAT_R32G32B32A32_SINT`).
    Rgba32Sint,
    /// 32-bit float per channel RGBA (`VK_FORMAT_R32G32B32A32_SFLOAT`).
    Rgba32F,
    /// Single-channel 32-bit unsigned integer (`VK_FORMAT_R32_UINT`).
    R32Uint,
    /// Single-channel 32-bit signed integer (`VK_FORMAT_R32_SINT`).
    R32Sint,
    /// Single-channel 32-bit float (`VK_FORMAT_R32_SFLOAT`).
    R32Float,
    /// Two-channel 32-bit RG unsigned integer (`VK_FORMAT_R32G32_UINT`).
    Rg32Uint,
    /// Two-channel 32-bit RG signed integer (`VK_FORMAT_R32G32_SINT`).
    Rg32Sint,
    /// Two-channel 32-bit RG float (`VK_FORMAT_R32G32_SFLOAT`).
    Rg32Sfloat,
    /// Packed 10-bit RGB, 2-bit Alpha normalized unsigned (`VK_FORMAT_A2B10G10R10_UNORM_PACK32`).
    Rgb10A2Unorm,
    /// Packed 11-bit R, 11-bit G, 10-bit B unsigned float (`VK_FORMAT_B10G11R11_UFLOAT_PACK32`).
    B10G11R11Ufloat,
    /// Packed 5-bit R, 6-bit G, 5-bit B normalized unsigned (`VK_FORMAT_R5G6B5_UNORM_PACK16`).
    R5G6B5Unorm,
    /// 16-bit unsigned normalized depth sampled as R (`VK_FORMAT_D16_UNORM`).
    D16Unorm,
    /// 32-bit floating-point depth sampled as R (`VK_FORMAT_D32_SFLOAT`).
    D32Sfloat,
    /// BC1 RGB normalized unsigned (`VK_FORMAT_BC1_RGB_UNORM_BLOCK`, 4×4 block, 8B).
    Bc1RgbUnorm,
    /// BC1 RGB sRGB (`VK_FORMAT_BC1_RGB_SRGB_BLOCK`, 4×4 block, 8B).
    Bc1RgbSrgb,
    /// BC1 RGBA normalized unsigned (`VK_FORMAT_BC1_RGBA_UNORM_BLOCK`, 4×4 block, 8B).
    Bc1RgbaUnorm,
    /// BC1 RGBA sRGB (`VK_FORMAT_BC1_RGBA_SRGB_BLOCK`, 4×4 block, 8B).
    Bc1RgbaSrgb,
    /// BC2 RGBA normalized unsigned (`VK_FORMAT_BC2_UNORM_BLOCK`, 4×4 block, 16B).
    Bc2Unorm,
    /// BC2 RGBA sRGB (`VK_FORMAT_BC2_SRGB_BLOCK`, 4×4 block, 16B).
    Bc2Srgb,
    /// BC3 RGBA normalized unsigned (`VK_FORMAT_BC3_UNORM_BLOCK`, 4×4 block, 16B).
    Bc3Unorm,
    /// BC3 RGBA sRGB (`VK_FORMAT_BC3_SRGB_BLOCK`, 4×4 block, 16B).
    Bc3Srgb,
    /// BC4 R normalized unsigned (`VK_FORMAT_BC4_UNORM_BLOCK`, 4×4 block, 8B).
    Bc4Unorm,
    /// BC4 R normalized signed (`VK_FORMAT_BC4_SNORM_BLOCK`, 4×4 block, 8B).
    Bc4Snorm,
    /// BC5 RG normalized unsigned (`VK_FORMAT_BC5_UNORM_BLOCK`, 4×4 block, 16B).
    Bc5Unorm,
    /// BC5 RG normalized signed (`VK_FORMAT_BC5_SNORM_BLOCK`, 4×4 block, 16B).
    Bc5Snorm,
    /// BC6H RGB unsigned half-float (`VK_FORMAT_BC6H_UFLOAT_BLOCK`, 4×4 block, 16B).
    Bc6hUfloat,
    /// BC6H RGB signed half-float (`VK_FORMAT_BC6H_SFLOAT_BLOCK`, 4×4 block, 16B).
    Bc6hSfloat,
    /// BC7 RGBA normalized unsigned (`VK_FORMAT_BC7_UNORM_BLOCK`, 4×4 block, 16B).
    Bc7Unorm,
    /// BC7 RGBA sRGB (`VK_FORMAT_BC7_SRGB_BLOCK`, 4×4 block, 16B).
    Bc7Srgb,
}

impl ImageFormat {
    /// Returns `true` if this format is a 4×4 BC1–BC7 block-compressed format.
    pub const fn is_bc(self) -> bool {
        matches!(
            self,
            Self::Bc1RgbUnorm
                | Self::Bc1RgbSrgb
                | Self::Bc1RgbaUnorm
                | Self::Bc1RgbaSrgb
                | Self::Bc2Unorm
                | Self::Bc2Srgb
                | Self::Bc3Unorm
                | Self::Bc3Srgb
                | Self::Bc4Unorm
                | Self::Bc4Snorm
                | Self::Bc5Unorm
                | Self::Bc5Snorm
                | Self::Bc6hUfloat
                | Self::Bc6hSfloat
                | Self::Bc7Unorm
                | Self::Bc7Srgb
        )
    }

    /// Texel block extent `(width, height)` (`(4, 4)` for BC1–BC7, `(1, 1)` otherwise).
    pub const fn block_extent(self) -> (u32, u32) {
        if self.is_bc() {
            (4, 4)
        } else {
            (1, 1)
        }
    }

    /// Bytes per compression block (`8` for BC1/BC4, `16` for BC2/BC3/BC5/BC6H/BC7,
    /// or [`Self::bytes_per_pixel`] for uncompressed formats).
    pub const fn block_bytes(self) -> u32 {
        match self {
            Self::R8Unorm | Self::R8Snorm | Self::R8Uint | Self::R8Sint => 1,
            Self::Rg8Unorm
            | Self::Rg8Snorm
            | Self::Rg8Uint
            | Self::Rg8Sint
            | Self::R16Unorm
            | Self::R16Snorm
            | Self::R16Uint
            | Self::R16Sint
            | Self::R16Sfloat
            | Self::R5G6B5Unorm
            | Self::D16Unorm => 2,
            Self::Rgba8Unorm
            | Self::Rgba8Snorm
            | Self::Rgba8Uint
            | Self::Rgba8Sint
            | Self::Bgra8Unorm
            | Self::Rgba8Srgb
            | Self::Bgra8Srgb
            | Self::Rg16Unorm
            | Self::Rg16Snorm
            | Self::Rg16Uint
            | Self::Rg16Sint
            | Self::Rg16Sfloat
            | Self::Rgb10A2Unorm
            | Self::B10G11R11Ufloat
            | Self::R32Uint
            | Self::R32Sint
            | Self::R32Float
            | Self::D32Sfloat => 4,
            Self::Rgba16Unorm
            | Self::Rgba16Snorm
            | Self::Rgba16Uint
            | Self::Rgba16Sint
            | Self::Rgba16F
            | Self::Rg32Uint
            | Self::Rg32Sint
            | Self::Rg32Sfloat
            | Self::Bc1RgbUnorm
            | Self::Bc1RgbSrgb
            | Self::Bc1RgbaUnorm
            | Self::Bc1RgbaSrgb
            | Self::Bc4Unorm
            | Self::Bc4Snorm => 8,
            Self::Rgba32Uint
            | Self::Rgba32Sint
            | Self::Rgba32F
            | Self::Bc2Unorm
            | Self::Bc2Srgb
            | Self::Bc3Unorm
            | Self::Bc3Srgb
            | Self::Bc5Unorm
            | Self::Bc5Snorm
            | Self::Bc6hUfloat
            | Self::Bc6hSfloat
            | Self::Bc7Unorm
            | Self::Bc7Srgb => 16,
        }
    }

    /// Bytes per pixel/texel for uncompressed formats (returns [`Self::block_bytes`]
    /// for block-compressed formats; callers handling BCn must check [`Self::is_bc`]
    /// and use [`Self::block_bytes`] / [`Self::block_extent`]).
    pub const fn bytes_per_pixel(self) -> u32 {
        self.block_bytes()
    }

    /// Unified RDNA3/RDNA4 Buffer & Image Data Format ID (`GFX11_FORMAT`).
    pub const fn hw_format(self) -> u32 {
        match self {
            Self::R8Unorm => 1,                         // IMG_FORMAT_8_UNORM
            Self::R8Snorm => 2,                         // IMG_FORMAT_8_SNORM
            Self::R8Uint => 5,                          // IMG_FORMAT_8_UINT
            Self::R8Sint => 6,                          // IMG_FORMAT_8_SINT
            Self::R16Unorm | Self::D16Unorm => 7,       // IMG_FORMAT_16_UNORM
            Self::R16Snorm => 8,                        // IMG_FORMAT_16_SNORM
            Self::R16Uint => 11,                        // IMG_FORMAT_16_UINT
            Self::R16Sint => 12,                        // IMG_FORMAT_16_SINT
            Self::R16Sfloat => 13,                      // IMG_FORMAT_16_FLOAT
            Self::Rg8Unorm => 14,                       // IMG_FORMAT_8_8_UNORM
            Self::Rg8Snorm => 15,                       // IMG_FORMAT_8_8_SNORM
            Self::Rg8Uint => 18,                        // IMG_FORMAT_8_8_UINT
            Self::Rg8Sint => 19,                        // IMG_FORMAT_8_8_SINT
            Self::R32Uint => 20,                        // IMG_FORMAT_32_UINT
            Self::R32Sint => 21,                        // IMG_FORMAT_32_SINT
            Self::R32Float | Self::D32Sfloat => 22,     // IMG_FORMAT_32_FLOAT
            Self::Rg16Unorm => 23,                      // IMG_FORMAT_16_16_UNORM
            Self::Rg16Snorm => 24,                      // IMG_FORMAT_16_16_SNORM
            Self::Rg16Uint => 27,                       // IMG_FORMAT_16_16_UINT
            Self::Rg16Sint => 28,                       // IMG_FORMAT_16_16_SINT
            Self::Rg16Sfloat => 29,                     // IMG_FORMAT_16_16_FLOAT
            Self::B10G11R11Ufloat => 30,                // IMG_FORMAT_10_11_11_FLOAT
            Self::Rgb10A2Unorm => 36,                   // IMG_FORMAT_2_10_10_10_UNORM
            Self::Rgba8Unorm | Self::Bgra8Unorm => 42,  // IMG_FORMAT_8_8_8_8_UNORM
            Self::Rgba8Snorm => 43,                     // IMG_FORMAT_8_8_8_8_SNORM
            Self::Rgba8Uint => 46,                      // IMG_FORMAT_8_8_8_8_UINT
            Self::Rgba8Sint => 47,                      // IMG_FORMAT_8_8_8_8_SINT
            Self::Rg32Uint => 48,                       // IMG_FORMAT_32_32_UINT
            Self::Rg32Sint => 49,                       // IMG_FORMAT_32_32_SINT
            Self::Rg32Sfloat => 50,                     // IMG_FORMAT_32_32_FLOAT
            Self::Rgba16Unorm => 51,                    // IMG_FORMAT_16_16_16_16_UNORM
            Self::Rgba16Snorm => 52,                    // IMG_FORMAT_16_16_16_16_SNORM
            Self::Rgba16Uint => 55,                     // IMG_FORMAT_16_16_16_16_UINT
            Self::Rgba16Sint => 56,                     // IMG_FORMAT_16_16_16_16_SINT
            Self::Rgba16F => 57,                        // IMG_FORMAT_16_16_16_16_FLOAT
            Self::Rgba32Uint => 61,                     // IMG_FORMAT_32_32_32_32_UINT
            Self::Rgba32Sint => 62,                     // IMG_FORMAT_32_32_32_32_SINT
            Self::Rgba32F => 63,                        // IMG_FORMAT_32_32_32_32_FLOAT
            Self::Rgba8Srgb | Self::Bgra8Srgb => 66,    // IMG_FORMAT_8_8_8_8_SRGB
            Self::R5G6B5Unorm => 68,                    // IMG_FORMAT_5_6_5_UNORM
            Self::Bc1RgbUnorm | Self::Bc1RgbaUnorm => 109, // IMG_FORMAT_BC1_UNORM
            Self::Bc1RgbSrgb | Self::Bc1RgbaSrgb => 110, // IMG_FORMAT_BC1_SRGB
            Self::Bc2Unorm => 111,                      // IMG_FORMAT_BC2_UNORM
            Self::Bc2Srgb => 112,                       // IMG_FORMAT_BC2_SRGB
            Self::Bc3Unorm => 113,                      // IMG_FORMAT_BC3_UNORM
            Self::Bc3Srgb => 114,                       // IMG_FORMAT_BC3_SRGB
            Self::Bc4Unorm => 115,                      // IMG_FORMAT_BC4_UNORM
            Self::Bc4Snorm => 116,                      // IMG_FORMAT_BC4_SNORM
            Self::Bc5Unorm => 117,                      // IMG_FORMAT_BC5_UNORM
            Self::Bc5Snorm => 118,                      // IMG_FORMAT_BC5_SNORM
            Self::Bc6hUfloat => 119,                    // IMG_FORMAT_BC6_UFLOAT
            Self::Bc6hSfloat => 120,                    // IMG_FORMAT_BC6_SFLOAT
            Self::Bc7Unorm => 121,                      // IMG_FORMAT_BC7_UNORM
            Self::Bc7Srgb => 122,                       // IMG_FORMAT_BC7_SRGB
        }
    }

    /// Destination channel swizzle `[X, Y, Z, W]`.
    pub const fn swizzle(self) -> [ChannelSwizzle; 4] {
        use ChannelSwizzle::*;
        match self {
            Self::R8Unorm
            | Self::R8Snorm
            | Self::R8Uint
            | Self::R8Sint
            | Self::R16Unorm
            | Self::R16Snorm
            | Self::R16Uint
            | Self::R16Sint
            | Self::R16Sfloat
            | Self::R32Uint
            | Self::R32Sint
            | Self::R32Float
            | Self::D16Unorm
            | Self::D32Sfloat
            | Self::Bc4Unorm
            | Self::Bc4Snorm => [R, Zero, Zero, One],
            Self::Rg8Unorm
            | Self::Rg8Snorm
            | Self::Rg8Uint
            | Self::Rg8Sint
            | Self::Rg16Unorm
            | Self::Rg16Snorm
            | Self::Rg16Uint
            | Self::Rg16Sint
            | Self::Rg16Sfloat
            | Self::Rg32Uint
            | Self::Rg32Sint
            | Self::Rg32Sfloat
            | Self::Bc5Unorm
            | Self::Bc5Snorm => [R, G, Zero, One],
            Self::B10G11R11Ufloat
            | Self::Bc1RgbUnorm
            | Self::Bc1RgbSrgb
            | Self::Bc6hUfloat
            | Self::Bc6hSfloat => [R, G, B, One],
            Self::R5G6B5Unorm => [B, G, R, One],
            Self::Rgba8Unorm
            | Self::Rgba8Snorm
            | Self::Rgba8Uint
            | Self::Rgba8Sint
            | Self::Rgba8Srgb
            | Self::Rgb10A2Unorm
            | Self::Rgba16Unorm
            | Self::Rgba16Snorm
            | Self::Rgba16Uint
            | Self::Rgba16Sint
            | Self::Rgba16F
            | Self::Rgba32Uint
            | Self::Rgba32Sint
            | Self::Rgba32F
            | Self::Bc1RgbaUnorm
            | Self::Bc1RgbaSrgb
            | Self::Bc2Unorm
            | Self::Bc2Srgb
            | Self::Bc3Unorm
            | Self::Bc3Srgb
            | Self::Bc7Unorm
            | Self::Bc7Srgb => [R, G, B, A],
            Self::Bgra8Unorm | Self::Bgra8Srgb => [B, G, R, A],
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

/// Dimensionality / resource view type encoded in `SQ_IMG_RSRC_WORD3.TYPE[31:28]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum ImageViewType {
    /// 1D image or linear texel buffer (`SQ_RSRC_IMG_1D = 8`).
    Tex1D = SQ_RSRC_IMG_TYPE_1D,
    /// 1D array image (`SQ_RSRC_IMG_1D_ARRAY = 12`).
    Tex1DArray = SQ_RSRC_IMG_TYPE_1D_ARRAY,
    /// Standard 2D image (`SQ_RSRC_IMG_2D = 9`).
    #[default]
    Tex2D = SQ_RSRC_IMG_TYPE_2D,
    /// 2D array image (`SQ_RSRC_IMG_2D_ARRAY = 13`).
    Tex2DArray = SQ_RSRC_IMG_TYPE_2D_ARRAY,
    /// Cubemap or cubemap array (`SQ_RSRC_IMG_CUBE = 11`, `6 * k` layers).
    Cube = SQ_RSRC_IMG_TYPE_CUBE,
    /// 2D multisampled image (`SQ_RSRC_IMG_2D_MSAA = 14`, single-mip, single-layer, `SW_MODE_64KB_2D`).
    Tex2DMsaa = SQ_RSRC_IMG_TYPE_2D_MSAA,
    /// 3D image (`SQ_RSRC_IMG_3D = 10`, linear single-mip, `array_layers` carries depth slices).
    Tex3D = SQ_RSRC_IMG_TYPE_3D,
}

/// Parameters for building an 8-dword GFX12 `SQ_IMG_RSRC` linear image descriptor.
///
/// ## Memory layout expectation for `va` (`BASE_ADDRESS`)
/// `build_image_descriptor` emits linear (`SW_MODE = 0`) GFX12 `SQ_IMG_RSRC`
/// descriptors:
/// - **Single-mip, single-layer `Tex2D`**: `va` points to the 256B-aligned
///   base of the row-major image; `pitch_bytes` (auto-aligned to 256B if `0`)
///   is encoded in `SQ_IMG_RSRC_WORD4[15:0]` (`pitch_pixels - 1`).
/// - **Multi-mip / `Tex2DArray` / `Cube`**: `va` points to the 256B-aligned
///   start of the contiguous layer-major mip chain, where each mip level `m` has
///   row stride `align_up(max(width >> m, 1) * bpp, 256)` bytes (`pitch_bytes`,
///   when non-zero on `Tex2DArray`/`Cube`, must equal `align_up(width * bpp, 256)`
///   since `WORD4` encodes `DEPTH = array_layers - 1` and `BASE_ARRAY`).
///   For `Cube`, layers are ordered `+X, -X, +Y, -Y, +Z, -Z` per cube face group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDescParams {
    /// 256-byte aligned GPU virtual address of the image data.
    pub va: u64,
    /// Base-mip width in pixels (`1..=16384`).
    pub width: u32,
    /// Base-mip height in pixels (`1..=16384`).
    pub height: u32,
    /// Pixel format.
    pub format: ImageFormat,
    /// Linear row stride in bytes for mip 0 (`0` = compute `width * bpp` rounded up to 256 bytes;
    /// otherwise must be `>= width * bpp` and 256-byte aligned).
    pub pitch_bytes: u32,
    /// Intended shader usage (sampled vs storage).
    pub usage: ImageUsage,
    /// View dimensionality (`Tex2D`, `Tex2DArray`, or `Cube`).
    pub view_type: ImageViewType,
    /// First accessible mip level (`0 <= base_level <= last_level < mip_levels`).
    pub base_level: u32,
    /// Last accessible mip level (`base_level <= last_level < mip_levels`).
    pub last_level: u32,
    /// Total mip levels in the image (`1..=14`).
    pub mip_levels: u32,
    /// Total array layers in the image (`1..=256`; for `Cube`, `>= 6` and a multiple of `6`).
    pub array_layers: u32,
    /// First accessible array layer (`base_array_layer + 1 <= array_layers`).
    pub base_array_layer: u32,
    /// Optional precomputed total byte size of the backing image allocation for range checks.
    pub byte_size: Option<u64>,
    /// GFX12 swizzle mode (`SW_MODE_LINEAR = 0` or `SW_MODE_64KB_2D = 3`).
    pub sw_mode: u32,
    /// MSAA sample count (`1` for single-sample or `4` for 4× MSAA `Tex2DMsaa`).
    pub samples: u8,
    /// Enable GFX12 inline DCC compression (`SQ_IMG_RSRC_WORD6` `COMPRESSION_EN`, `MAX_COMPRESSED_BLOCK_SIZE=256B`,
    /// and `WRITE_COMPRESS_ENABLE` for storage usages; requires `SW_MODE_64KB_2D`).
    pub dcc: bool,
    /// Optional explicit destination channel swizzle overriding `self.format.swizzle()`.
    pub swizzle_override: Option<[ChannelSwizzle; 4]>,
    /// gfx1036 only: the image's TC-compatible HTILE, for a sampled view of
    /// a depth image (see `gfx10_set_htile_meta`).
    pub htile_va: Option<u64>,
}

impl Default for ImageDescParams {
    fn default() -> Self {
        Self {
            va: 0,
            width: 1,
            height: 1,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: 0,
            usage: ImageUsage::Sampled,
            view_type: ImageViewType::Tex2D,
            base_level: 0,
            last_level: 0,
            mip_levels: 1,
            array_layers: 1,
            base_array_layer: 0,
            byte_size: None,
            sw_mode: SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        }
    }
}

/// Build an 8-dword GFX12 `SQ_IMG_RSRC` descriptor for a linear or `SW_64KB_2D` 2D, 2D-array, or cube image.
pub fn build_image_descriptor(p: &ImageDescParams) -> Result<[u32; 8], &'static str> {
    if p.htile_va.is_some() {
        return Err("HTILE descriptors are gfx1036 only");
    }
    if p.sw_mode != SW_MODE_LINEAR && p.sw_mode != SW_MODE_64KB_2D {
        return Err("unsupported image sw_mode (expected SW_MODE_LINEAR=0 or SW_MODE_64KB_2D=3)");
    }
    if p.samples != 1 && p.samples != 4 {
        return Err("unsupported image sample count (expected 1 or 4)");
    }
    if p.samples == 4 {
        if p.view_type != ImageViewType::Tex2DMsaa {
            return Err("4x MSAA image descriptor requires view_type == ImageViewType::Tex2DMsaa");
        }
        if p.sw_mode != SW_MODE_64KB_2D {
            return Err("4x MSAA image descriptor requires SW_MODE_64KB_2D");
        }
    } else if p.view_type == ImageViewType::Tex2DMsaa {
        return Err("Tex2DMsaa image descriptor requires samples == 4");
    }
    if p.va == 0 || p.va & (IMAGE_ALIGN_BYTES - 1) != 0 {
        return Err("image VA must be non-zero and 256-byte aligned");
    }
    if p.sw_mode == SW_MODE_64KB_2D && (p.va & (TILED_64KB_ALIGN_BYTES - 1)) != 0 {
        return Err("SW_64KB_2D tiled image VA must be 64 KiB aligned");
    }
    if p.dcc && p.sw_mode != SW_MODE_64KB_2D {
        return Err("GFX12 DCC image descriptor requires SW_MODE_64KB_2D");
    }
    if p.view_type == ImageViewType::Tex1D {
        if !(1..=MAX_TEXEL_BUFFER_ELEMENTS).contains(&p.width) || p.height != 1 {
            return Err("Tex1D descriptor requires width in 1..=65536 and height == 1");
        }
    } else if p.view_type == ImageViewType::Tex1DArray {
        if !(1..=MAX_IMAGE_DIM).contains(&p.width) || p.height != 1 {
            return Err("Tex1DArray descriptor requires width in 1..=16384 and height == 1");
        }
    } else if !(1..=MAX_IMAGE_DIM).contains(&p.width) || !(1..=MAX_IMAGE_DIM).contains(&p.height) {
        return Err("image dimensions must be within 1..=16384");
    }
    if !(1..=MAX_MIP_LEVELS).contains(&p.mip_levels) {
        return Err("image mip_levels must be within 1..=14");
    }
    if p.sw_mode == SW_MODE_64KB_2D && p.mip_levels != 1 {
        return Err("SW_64KB_2D image descriptors only support single-mip (mip_levels == 1)");
    }
    if p.base_level > p.last_level || p.last_level >= p.mip_levels {
        return Err("image mip range must satisfy base_level <= last_level < mip_levels");
    }
    if !(1..=MAX_ARRAY_LAYERS).contains(&p.array_layers) {
        return Err("image array_layers must be within 1..=256");
    }
    if p.base_array_layer
        .checked_add(1)
        .is_none_or(|n| n > p.array_layers)
    {
        return Err("image base_array_layer + 1 must be <= array_layers");
    }
    match p.view_type {
        ImageViewType::Tex1D => {
            if p.sw_mode != SW_MODE_LINEAR
                || p.samples != 1
                || p.array_layers != 1
                || p.base_array_layer != 0
                || p.format.is_bc()
            {
                return Err(
                    "Tex1D descriptors require SW_MODE_LINEAR, samples=1, single layer, and uncompressed format",
                );
            }
        }
        ImageViewType::Tex1DArray => {
            if p.sw_mode != SW_MODE_LINEAR
                || p.samples != 1
                || p.height != 1
                || p.format.is_bc()
            {
                return Err(
                    "Tex1DArray descriptors require SW_MODE_LINEAR, samples=1, height=1, and uncompressed format",
                );
            }
        }
        ImageViewType::Tex2D | ImageViewType::Tex2DMsaa => {
            if p.array_layers != 1 || p.base_array_layer != 0 {
                return Err(
                    "Tex2D and Tex2DMsaa views require array_layers == 1 and base_array_layer == 0",
                );
            }
        }
        ImageViewType::Tex2DArray => {}
        ImageViewType::Cube => {
            if p.array_layers < 6
                || p.array_layers % 6 != 0
                || (p.array_layers - p.base_array_layer) < 6
            {
                return Err(
                    "Cube view requires array_layers >= 6, array_layers % 6 == 0, and array_layers - base_array_layer >= 6",
                );
            }
        }
        ImageViewType::Tex3D => {
            if p.sw_mode != SW_MODE_LINEAR || p.mip_levels != 1 || p.base_array_layer != 0 {
                return Err(
                    "Tex3D views require SW_MODE_LINEAR, mip_levels == 1, and base_array_layer == 0",
                );
            }
        }
    }
    if p.format.is_bc() {
        if p.usage != ImageUsage::Sampled {
            return Err("block-compressed BCn images only support ImageUsage::Sampled");
        }
        if p.sw_mode != SW_MODE_LINEAR {
            return Err("block-compressed BCn images only support SW_MODE_LINEAR");
        }
        if p.samples != 1 {
            return Err("block-compressed BCn images do not support MSAA");
        }
    }
    let (blk_w, blk_h) = p.format.block_extent();
    let blk_bytes = p.format.block_bytes();
    let (pitch_elems, computed_total_bytes) = if p.view_type == ImageViewType::Tex1D
        && p.mip_levels == 1
        && p.pitch_bytes == 0
    {
        let total = u64::from(p.width)
            .checked_mul(u64::from(blk_bytes))
            .ok_or("Tex1D byte footprint overflow")?;
        (0u32, total)
    } else if p.sw_mode == SW_MODE_64KB_2D {
        let log2_bpp = blk_bytes.trailing_zeros();
        let log2_samples = u32::from(p.samples).trailing_zeros();
        let block_bits = 16u32
            .checked_sub(log2_bpp + log2_samples)
            .ok_or("SW_64KB_2D bpp * samples exceeds 64 KiB block")?;
        let bw = 1u32 << ((block_bits >> 1) + (block_bits & 1));
        let bh = 1u32 << (block_bits >> 1);
        let one_layer = u64::from(p.width.div_ceil(bw))
            .checked_mul(u64::from(p.height.div_ceil(bh)))
            .and_then(|blocks| blocks.checked_mul(TILED_64KB_ALIGN_BYTES))
            .ok_or("SW_64KB_2D tiled layer byte footprint overflow")?;
        let total = one_layer
            .checked_mul(u64::from(p.array_layers))
            .ok_or("SW_64KB_2D tiled total byte footprint overflow")?;
        (0u32, total)
    } else {
        let width_blocks = p.width.div_ceil(blk_w);
        let min_pitch = width_blocks
            .checked_mul(blk_bytes)
            .ok_or("image row byte size overflow")?;
        let is_128b_linear = p.mip_levels > 1
            || p.format.is_bc()
            || matches!(
                p.view_type,
                ImageViewType::Tex1DArray
                    | ImageViewType::Tex2DArray
                    | ImageViewType::Cube
                    | ImageViewType::Tex3D
            );
        let linear_row_align: u32 = if is_128b_linear {
            GFX12_LINEAR_ROW_ALIGN_BYTES as u32
        } else {
            IMAGE_ALIGN_BYTES as u32
        };
        let aligned_min_pitch = min_pitch
            .checked_next_multiple_of(linear_row_align)
            .ok_or("image aligned row byte size overflow")?;
        let aligned_256_pitch = min_pitch
            .checked_next_multiple_of(IMAGE_ALIGN_BYTES as u32)
            .ok_or("image 256B aligned row byte size overflow")?;
        let pitch_bytes = if p.pitch_bytes == 0 {
            aligned_min_pitch
        } else {
            let explicit_pitch_align = if p.view_type == ImageViewType::Tex2D {
                GFX12_LINEAR_ROW_ALIGN_BYTES as u32
            } else {
                linear_row_align
            };
            if p.pitch_bytes < min_pitch || p.pitch_bytes % explicit_pitch_align != 0 {
                return Err("image pitch_bytes must be >= min_row and aligned");
            }
            if matches!(p.view_type, ImageViewType::Tex1DArray | ImageViewType::Tex2DArray | ImageViewType::Cube | ImageViewType::Tex3D)
                && p.pitch_bytes != aligned_min_pitch
                && !(p.view_type != ImageViewType::Tex3D && p.pitch_bytes == aligned_256_pitch)
            {
                return Err("Tex1DArray, Tex2DArray, Cube, and Tex3D views require implicit GFX12 linear pitch");
            }
            p.pitch_bytes
        };
        let pitch_elems = pitch_bytes / blk_bytes;
        if pitch_elems == 0 || pitch_elems > MAX_IMAGE_DIM {
            return Err("image pitch in pixels/blocks must be within 1..=16384");
        }

        let mut one_layer_bytes: u64 = 0;
        for level in 0..p.mip_levels {
            // GFX12 ADDR3_LINEAR allocates each mip level using ceiling-shift dimensions:
            // ShiftCeil(dim, level) = ((dim - 1) >> level) + 1 (identical to dim >> level for POT).
            let hw_lw = ((p.width - 1) >> level) + 1;
            let hw_lh = ((p.height - 1) >> level) + 1;
            let lw_blocks = hw_lw.div_ceil(blk_w);
            let lh_blocks = hw_lh.div_ceil(blk_h);
            let lp = if level == 0 {
                u64::from(pitch_bytes)
            } else {
                u64::from(lw_blocks)
                    .checked_mul(u64::from(blk_bytes))
                    .and_then(|b| b.checked_next_multiple_of(u64::from(linear_row_align)))
                    .ok_or("image mip row byte size overflow")?
            };
            let slice_pitch = lp
                .checked_next_multiple_of(IMAGE_ALIGN_BYTES)
                .ok_or("image mip slice pitch overflow")?;
            let level_bytes = slice_pitch
                .checked_mul(u64::from(lh_blocks))
                .ok_or("image mip byte footprint overflow")?;
            one_layer_bytes = one_layer_bytes
                .checked_add(level_bytes)
                .ok_or("image layer byte footprint overflow")?;
        }
        let computed_total_bytes = one_layer_bytes
            .checked_mul(u64::from(p.array_layers))
            .ok_or("image byte footprint overflow")?;
        (pitch_elems, computed_total_bytes)
    };
    let total_bytes = match p.byte_size {
        Some(sz) => {
            if sz < computed_total_bytes {
                return Err("image precomputed byte_size is smaller than linear mip/layer footprint");
            }
            sz
        }
        None => computed_total_bytes,
    };
    if p.va.checked_add(total_bytes).is_none_or(|end| end > VA_LIMIT) {
        return Err("image address range exceeds 48-bit GPU VA limit");
    }

    let w_m1 = p.width - 1;
    let h_m1 = p.height - 1;
    let sw = p.swizzle_override.unwrap_or_else(|| p.format.swizzle());

    // SQ_IMG_RSRC_WORD0: BASE_ADDRESS[39:8]
    let word0 = ((p.va >> 8) & 0xffff_ffff) as u32;
    // GFX12 MSAA surfaces encode log2(samples) in both MAX_MIP[16:12] and LAST_LEVEL[19:15].
    let (hw_max_mip, hw_last_level) = if p.samples > 1 {
        let log2_samples = u32::from(p.samples).trailing_zeros();
        (log2_samples, log2_samples)
    } else {
        (p.mip_levels - 1, p.last_level)
    };
    // SQ_IMG_RSRC_WORD1:
    // BASE_ADDRESS_HI[7:0] | MAX_MIP[16:12] | FORMAT[24:17] | BASE_LEVEL[29:25] | WIDTH_LO[31:30]
    let word1 = (((p.va >> 40) & 0xff) as u32)
        | ((hw_max_mip & 0x1f) << 12)
        | ((p.format.hw_format() & 0xff) << 17)
        | ((p.base_level & 0x1f) << 25)
        | ((w_m1 & 0x3) << 30);
    // SQ_IMG_RSRC_WORD2: WIDTH_HI[13:0] | HEIGHT[29:14]
    let word2 = ((w_m1 >> 2) & 0x3fff) | ((h_m1 & 0xffff) << 14);
    // SQ_IMG_RSRC_WORD3:
    // DST_SEL_{X,Y,Z,W}[11:0] | NO_EDGE_CLAMP[12]=0 | LAST_LEVEL[19:15] |
    // SW_MODE[24:20] | BC_SWIZZLE[27:25]=0 | TYPE[31:28]
    let word3 = (sw[0] as u32)
        | ((sw[1] as u32) << 3)
        | ((sw[2] as u32) << 6)
        | ((sw[3] as u32) << 9)
        | ((hw_last_level & 0x1f) << 15)
        | ((p.sw_mode & 0x1f) << 20)
        | ((p.view_type as u32) << 28);
    // SQ_IMG_RSRC_WORD4:
    // - Tex2D (SW_MODE_LINEAR): DEPTH[13:0] | PITCH_MSB[15:14] = pitch_elems - 1 (pixels, or 4x4 blocks for BCn), BASE_ARRAY[29:16] = 0.
    // - Tex2D (SW_MODE_64KB_2D) / Tex2DMsaa: 0 (custom linear pitch is linear-only on GFX12).
    // - Tex2DArray / Cube: DEPTH[13:0] = array_layers - 1, BASE_ARRAY[29:16] = base_array_layer.
    let word4 = match p.view_type {
        ImageViewType::Tex1D | ImageViewType::Tex2DMsaa => 0,
        ImageViewType::Tex2D => {
            if p.sw_mode == SW_MODE_LINEAR {
                (pitch_elems - 1) & 0xffff
            } else {
                0
            }
        }
        ImageViewType::Tex1DArray | ImageViewType::Tex2DArray | ImageViewType::Cube | ImageViewType::Tex3D => {
            ((p.array_layers - 1) & 0x3fff) | ((p.base_array_layer & 0x3fff) << 16)
        }
    };
    // SQ_IMG_RSRC_WORD5: PERF_MOD = 4 ([22:20]), UAV3D = 0, MIN_LOD_LO_GFX12 = 0.
    // Storage usage keeps PERF_MOD = 4 and clears sampler-only LOD clamping.
    let word5 = match p.usage {
        ImageUsage::Sampled | ImageUsage::Storage | ImageUsage::SampledAndStorage => 4 << 20,
    };
    // SQ_IMG_RSRC_WORD6:
    // MAX_UNCOMPRESSED_BLOCK_SIZE=1 [15] (256B),
    // MAX_COMPRESSED_BLOCK_SIZE=2 [18:17] (256B) when DCC enabled,
    // WRITE_COMPRESS_ENABLE [20] (Storage/SampledAndStorage), COMPRESSION_EN [21].
    let word6 = if p.dcc {
        let write_compress = matches!(p.usage, ImageUsage::Storage | ImageUsage::SampledAndStorage);
        (1u32 << 15) | (2u32 << 17) | (u32::from(write_compress) << 20) | (1u32 << 21)
    } else {
        1u32 << 15
    };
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

/// Texture coordinate wrap/clamp addressing mode (`SQ_TEX_CLAMP` in `SQ_IMG_SAMP_WORD0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u32)]
pub enum SamplerAddressMode {
    /// Repeat / wrap (`SQ_TEX_WRAP = 0`).
    #[default]
    Repeat = 0,
    /// Mirrored repeat (`SQ_TEX_MIRROR = 1`).
    MirroredRepeat = 1,
    /// Clamp to edge (`SQ_TEX_CLAMP_LAST_TEXEL = 2`).
    ClampToEdge = 2,
    /// Mirror once, then clamp to edge (`SQ_TEX_MIRROR_ONCE_LAST_TEXEL = 3`).
    MirrorClampToEdge = 3,
    /// Clamp to border color (`SQ_TEX_CLAMP_BORDER = 6` in GFX12 / RADV).
    ClampToBorder = 6,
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
    /// Optional depth comparison function for shadow sampling (`SQ_IMG_SAMP_WORD0.DEPTH_COMPARE_FUNC`).
    pub compare_func: Option<CompareOp>,
    /// Maximum anisotropy ratio (`1..=16`; `1` disables anisotropic filtering).
    pub max_anisotropy: u8,
    /// Preset border color encoding (`SQ_IMG_SAMP_WORD3.BORDER_COLOR_TYPE[31:30]`: 0=transp black, 1=opaque black, 2=opaque white).
    pub border_color_type: u32,
    /// Disable seam blending across cubemap faces (`SQ_IMG_SAMP_WORD0.DISABLE_CUBE_WRAP[28]`, `VK_EXT_non_seamless_cube_map`).
    pub disable_cube_wrap: bool,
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
            compare_func: None,
            max_anisotropy: 1,
            border_color_type: 0,
            disable_cube_wrap: false,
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
    let aniso_ratio: u32 = match p.max_anisotropy {
        1 => 0,      // SQ_TEX_ANISO_1_TO_1
        2..=3 => 1,  // SQ_TEX_ANISO_2_TO_1
        4..=7 => 2,  // SQ_TEX_ANISO_4_TO_1
        8..=15 => 3, // SQ_TEX_ANISO_8_TO_1
        16 => 4,     // SQ_TEX_ANISO_16_TO_1
        _ => return Err("sampler max_anisotropy must be within 1..=16"),
    };
    let depth_compare = p.compare_func.map_or(0, |op| op as u32);

    // SQ_IMG_SAMP_WORD0:
    // CLAMP_X[2:0] | CLAMP_Y[5:3] | CLAMP_Z[8:6] | MAX_ANISO_RATIO[11:9] |
    // DEPTH_COMPARE_FUNC[14:12] | FORCE_UNNORMALIZED[15] | DISABLE_CUBE_WRAP[28]
    let word0 = (p.address_mode_u as u32)
        | ((p.address_mode_v as u32) << 3)
        | ((p.address_mode_w as u32) << 6)
        | (aniso_ratio << 9)
        | (depth_compare << 12)
        | (u32::from(p.unnormalized_coords) << 15)
        | (u32::from(p.disable_cube_wrap) << 28);

    // SQ_IMG_SAMP_WORD1 (GFX12): MIN_LOD_GFX12[12:0] | MAX_LOD_GFX12[25:13]
    let word1 = encode_u5_8(p.min_lod) | (encode_u5_8(p.max_lod) << 13);

    // SQ_IMG_SAMP_WORD2: LOD_BIAS[13:0] | XY_MAG_FILTER[21:20] | XY_MIN_FILTER[23:22] | MIP_FILTER[27:26]
    let word2 = encode_s6_8(p.lod_bias)
        | ((p.mag_filter as u32) << 20)
        | ((p.min_filter as u32) << 22)
        | ((p.mipmap_mode as u32) << 26);

    // SQ_IMG_SAMP_WORD3: BORDER_COLOR_TYPE[31:30] (0=transparent black, 1=opaque black, 2=opaque white)
    let word3 = (p.border_color_type & 0x3) << 30;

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

mod gfx10;
pub use gfx10::{
    build_image_descriptor_gfx10, build_sampler_descriptor_gfx10, linear_chain_bytes as gfx10_linear_chain_bytes,
    gfx10_htile_bytes, gfx10_htile_clear_word, gfx10_set_htile_meta, GFX10_HTILE_ALIGN,
    GFX10_HTILE_EXPANDED, GFX10_SW_MODE_64KB_R_X, GFX10_SW_MODE_64KB_Z_X,
};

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
            ..Default::default()
        })
        .unwrap();
        assert_eq!(desc[0], 0x0123_4567);
        assert_eq!(desc[1] & 0xff, 1);
        assert_eq!((desc[1] >> 12) & 0x1f, 0);
        assert_eq!((desc[1] >> 17) & 0xff, 42);
        assert_eq!((desc[1] >> 25) & 0x1f, 0);
        assert_eq!(desc[1] >> 30, 1919 & 3);
        assert_eq!(desc[2] & 0x3fff, 1919 >> 2);
        assert_eq!((desc[2] >> 14) & 0xffff, 1079);
        assert_eq!(desc[3] & 0xfff, 6 | (5 << 3) | (4 << 6) | (7 << 9));
        assert_eq!((desc[3] >> 15) & 0x1f, 0);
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
            (ImageFormat::R8Unorm, 1, [4, 0, 0, 1]),
            (ImageFormat::Rg8Unorm, 14, [4, 5, 0, 1]),
            (ImageFormat::Rgba8Unorm, 42, [4, 5, 6, 7]),
            (ImageFormat::Bgra8Unorm, 42, [6, 5, 4, 7]),
            (ImageFormat::Rgba8Srgb, 66, [4, 5, 6, 7]),
            (ImageFormat::Bgra8Srgb, 66, [6, 5, 4, 7]),
            (ImageFormat::Rgb10A2Unorm, 36, [4, 5, 6, 7]),
            (ImageFormat::Rgba16F, 57, [4, 5, 6, 7]),
            (ImageFormat::Rgba32F, 63, [4, 5, 6, 7]),
            (ImageFormat::R32Uint, 20, [4, 0, 0, 1]),
            (ImageFormat::R32Float, 22, [4, 0, 0, 1]),
            (ImageFormat::D16Unorm, 7, [4, 0, 0, 1]),
            (ImageFormat::D32Sfloat, 22, [4, 0, 0, 1]),
        ];
        for (format, hw, sw) in cases {
            let d = build_image_descriptor(&ImageDescParams {
                va: 0x10_0000,
                width: 100,
                height: 50,
                format,
                pitch_bytes: 0,
                usage: ImageUsage::Storage,
                ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            compare_func: None,
            max_anisotropy: 1,
            border_color_type: 2,
            disable_cube_wrap: false,
        })
        .unwrap();
        assert_eq!(d[0], 0 | (1 << 3) | (6 << 6));
        assert_eq!(d[1] & 0x1fff, 256);
        assert_eq!((d[1] >> 13) & 0x1fff, 8 * 256 + 128);
        assert_eq!(d[2] & 0x3fff, ((-384i32) as u32) & 0x3fff);
        assert_eq!((d[2] >> 20) & 3, 1);
        assert_eq!((d[2] >> 22) & 3, 1);
        assert_eq!((d[2] >> 26) & 3, 2);
        assert_eq!(d[3], 2u32 << 30);

        let sw_desc = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 8,
            height: 8,
            format: ImageFormat::Rgba8Sint,
            swizzle_override: Some([
                ChannelSwizzle::Zero,
                ChannelSwizzle::G,
                ChannelSwizzle::B,
                ChannelSwizzle::A,
            ]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            sw_desc[3] & 0xfff,
            (ChannelSwizzle::Zero as u32)
                | ((ChannelSwizzle::G as u32) << 3)
                | ((ChannelSwizzle::B as u32) << 6)
                | ((ChannelSwizzle::A as u32) << 9)
        );
    }

    #[test]
    fn sampler_descriptor_encodes_mirror_clamp_to_edge() {
        assert_eq!(SamplerAddressMode::MirrorClampToEdge as u32, 3);
        let d = build_sampler_descriptor(&SamplerDescParams {
            address_mode_u: SamplerAddressMode::MirrorClampToEdge,
            address_mode_v: SamplerAddressMode::ClampToEdge,
            address_mode_w: SamplerAddressMode::MirrorClampToEdge,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(d[0] & 0x7, 3);
        assert_eq!((d[0] >> 3) & 0x7, 2);
        assert_eq!((d[0] >> 6) & 0x7, 3);
        assert_eq!(d[0] & 0x1ff, 3 | (2 << 3) | (3 << 6));
    }

    #[test]
    fn sampler_descriptor_encodes_compare_func_and_anisotropy() {
        let d = build_sampler_descriptor(&SamplerDescParams {
            compare_func: Some(CompareOp::LessOrEqual),
            max_anisotropy: 16,
            ..Default::default()
        })
        .unwrap();
        assert_eq!((d[0] >> 9) & 0x7, 4);
        assert_eq!((d[0] >> 12) & 0x7, CompareOp::LessOrEqual as u32);

        for (aniso, expected) in [(1u8, 0u32), (2, 1), (3, 1), (4, 2), (8, 3), (16, 4)] {
            let s = build_sampler_descriptor(&SamplerDescParams {
                max_anisotropy: aniso,
                ..Default::default()
            })
            .unwrap();
            assert_eq!((s[0] >> 9) & 0x7, expected);
        }

        assert!(build_sampler_descriptor(&SamplerDescParams {
            max_anisotropy: 0,
            ..Default::default()
        })
        .is_err());
        assert!(build_sampler_descriptor(&SamplerDescParams {
            max_anisotropy: 17,
            ..Default::default()
        })
        .is_err());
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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

    #[test]
    fn image_descriptor_encodes_mips_arrays_and_cubes_and_rejects_invalid_bounds() {
        // 2D Array with mipmaps and base_level/last_level/base_array_layer
        let arr = build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 256,
            height: 128,
            format: ImageFormat::Rgba8Unorm,
            pitch_bytes: 0,
            usage: ImageUsage::Sampled,
            view_type: ImageViewType::Tex2DArray,
            base_level: 1,
            last_level: 4,
            mip_levels: 8,
            array_layers: 12,
            base_array_layer: 3,
            byte_size: None,
            sw_mode: SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        })
        .unwrap();
        assert_eq!((arr[1] >> 12) & 0x1f, 7); // MAX_MIP = mip_levels - 1
        assert_eq!((arr[1] >> 25) & 0x1f, 1); // BASE_LEVEL
        assert_eq!((arr[3] >> 15) & 0x1f, 4); // LAST_LEVEL
        assert_eq!(arr[3] >> 28, SQ_RSRC_IMG_TYPE_2D_ARRAY);
        assert_eq!(arr[4] & 0x3fff, 11); // DEPTH = array_layers - 1
        assert_eq!((arr[4] >> 16) & 0x3fff, 3); // BASE_ARRAY

        // Cube view (TYPE = 11, 6 layers)
        let cube = build_image_descriptor(&ImageDescParams {
            va: 0x30_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Rgba16F,
            pitch_bytes: 0,
            usage: ImageUsage::Sampled,
            view_type: ImageViewType::Cube,
            base_level: 0,
            last_level: 6,
            mip_levels: 7,
            array_layers: 12,
            base_array_layer: 6,
            byte_size: None,
            sw_mode: SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        })
        .unwrap();
        assert_eq!((cube[1] >> 12) & 0x1f, 6);
        assert_eq!((cube[1] >> 25) & 0x1f, 0);
        assert_eq!((cube[3] >> 15) & 0x1f, 6);
        assert_eq!(cube[3] >> 28, SQ_RSRC_IMG_TYPE_CUBE);
        assert_eq!(cube[4] & 0x3fff, 11);
        assert_eq!((cube[4] >> 16) & 0x3fff, 6);

        // 3D linear storage view (TYPE = 10, depth slices passed via array_layers)
        let d3 = build_image_descriptor(&ImageDescParams {
            va: 0x40_0000,
            width: 32,
            height: 16,
            format: ImageFormat::R32Uint,
            pitch_bytes: 0,
            usage: ImageUsage::Storage,
            view_type: ImageViewType::Tex3D,
            base_level: 0,
            last_level: 0,
            mip_levels: 1,
            array_layers: 2,
            base_array_layer: 0,
            byte_size: None,
            sw_mode: SW_MODE_LINEAR,
            samples: 1,
            dcc: false,
            swizzle_override: None,
            htile_va: None,
        })
        .unwrap();
        assert_eq!(d3[3] >> 28, SQ_RSRC_IMG_TYPE_3D);
        assert_eq!(d3[4] & 0x3fff, 1); // DEPTH - 1 = 1
        assert_eq!((d3[4] >> 16) & 0x3fff, 0);

        // Negative bounds checks
        let base_2d = ImageDescParams {
            va: 0x10_0000,
            width: 64,
            height: 64,
            ..Default::default()
        };
        // mip_levels = 0 or > 14
        assert!(build_image_descriptor(&ImageDescParams {
            mip_levels: 0,
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            mip_levels: 15,
            ..base_2d
        })
        .is_err());
        // base_level > last_level or last_level >= mip_levels
        assert!(build_image_descriptor(&ImageDescParams {
            mip_levels: 4,
            base_level: 2,
            last_level: 1,
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            mip_levels: 4,
            base_level: 0,
            last_level: 4,
            ..base_2d
        })
        .is_err());
        // Tex2D rejects array_layers > 1 or base_array_layer > 0
        assert!(build_image_descriptor(&ImageDescParams {
            array_layers: 2,
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            base_array_layer: 1,
            ..base_2d
        })
        .is_err());
        // array_layers out of 1..=256 or base_array_layer >= array_layers
        assert!(build_image_descriptor(&ImageDescParams {
            view_type: ImageViewType::Tex2DArray,
            array_layers: 0,
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            view_type: ImageViewType::Tex2DArray,
            array_layers: 257,
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            view_type: ImageViewType::Tex2DArray,
            array_layers: 4,
            base_array_layer: 4,
            ..base_2d
        })
        .is_err());
        // Tex2DArray rejects custom oversized pitch
        assert!(build_image_descriptor(&ImageDescParams {
            view_type: ImageViewType::Tex2DArray,
            array_layers: 4,
            pitch_bytes: 512,
            ..base_2d
        })
        .is_err());
        // Cube requires >= 6, multiple of 6, and >= 6 remaining layers
        assert!(build_image_descriptor(&ImageDescParams {
            view_type: ImageViewType::Cube,
            array_layers: 5,
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            view_type: ImageViewType::Cube,
            array_layers: 7,
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            view_type: ImageViewType::Cube,
            array_layers: 6,
            base_array_layer: 1,
            ..base_2d
        })
        .is_err());
        // Precomputed byte_size too small or exceeding 48-bit VA limit
        assert!(build_image_descriptor(&ImageDescParams {
            byte_size: Some(64),
            ..base_2d
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: (1u64 << 48) - 256,
            byte_size: Some(64 * 256),
            ..base_2d
        })
        .is_err());

        // SW_MODE_64KB_2D for sampled D32_SFLOAT depth image
        let d32_tiled = build_image_descriptor(&ImageDescParams {
            va: 0x40_0000,
            width: 64,
            height: 64,
            format: ImageFormat::D32Sfloat,
            usage: ImageUsage::Sampled,
            sw_mode: SW_MODE_64KB_2D,
            ..Default::default()
        })
        .unwrap();
        assert_eq!((d32_tiled[3] >> 20) & 0x1f, SW_MODE_64KB_2D);
        assert_eq!(d32_tiled[4], 0);
        // Reject unaligned VA, unsupported sw_mode, or multi-mip tiled image
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x40_0100,
            width: 64,
            height: 64,
            format: ImageFormat::D32Sfloat,
            sw_mode: SW_MODE_64KB_2D,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x40_0000,
            width: 64,
            height: 64,
            format: ImageFormat::D32Sfloat,
            sw_mode: 2,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x40_0000,
            width: 64,
            height: 64,
            format: ImageFormat::D32Sfloat,
            mip_levels: 2,
            sw_mode: SW_MODE_64KB_2D,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn image_descriptor_encodes_tex2d_msaa_4x_and_rejects_invalid_configs() {
        // 4x MSAA RGBA8 64x64 fits in 1 x 64 KiB block (64x64 * 4B * 4 samples = 65536 B).
        let msaa_rgba8 = build_image_descriptor(&ImageDescParams {
            va: 0x50_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Rgba8Unorm,
            usage: ImageUsage::Sampled,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_64KB_2D,
            samples: 4,
            byte_size: Some(65_536),
            ..Default::default()
        })
        .unwrap();
        assert_eq!((msaa_rgba8[1] >> 12) & 0x1f, 2); // MAX_MIP = log2(4) = 2
        assert_eq!((msaa_rgba8[1] >> 25) & 0x1f, 0); // BASE_LEVEL = 0
        assert_eq!((msaa_rgba8[3] >> 15) & 0x1f, 2); // LAST_LEVEL = log2(4) = 2
        assert_eq!((msaa_rgba8[3] >> 20) & 0x1f, SW_MODE_64KB_2D);
        assert_eq!(msaa_rgba8[3] >> 28, SQ_RSRC_IMG_TYPE_2D_MSAA);
        assert_eq!(msaa_rgba8[4], 0);

        // 4x MSAA RGBA16F (8 bpp): 64x32 macrotile, so 64x64 requires 2 x 64 KiB blocks = 131072 B.
        let msaa_rgba16f = build_image_descriptor(&ImageDescParams {
            va: 0x60_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Rgba16F,
            usage: ImageUsage::Sampled,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_64KB_2D,
            samples: 4,
            byte_size: Some(2 * 65_536),
            ..Default::default()
        })
        .unwrap();
        assert_eq!((msaa_rgba16f[1] >> 12) & 0x1f, 2);
        assert_eq!((msaa_rgba16f[3] >> 15) & 0x1f, 2);
        assert_eq!(msaa_rgba16f[3] >> 28, SQ_RSRC_IMG_TYPE_2D_MSAA);

        // Reject under-sized 4x MSAA RGBA16F (1 block is too small for 64x64 at 8bpp*4).
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x60_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Rgba16F,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_64KB_2D,
            samples: 4,
            byte_size: Some(65_536),
            ..Default::default()
        })
        .is_err());

        // Reject invalid sample counts (0, 2, 8).
        for bad_samples in [0u8, 2, 8] {
            assert!(build_image_descriptor(&ImageDescParams {
                va: 0x50_0000,
                width: 64,
                height: 64,
                view_type: ImageViewType::Tex2DMsaa,
                sw_mode: SW_MODE_64KB_2D,
                samples: bad_samples,
                ..Default::default()
            })
            .is_err());
        }

        // Reject Tex2DMsaa with samples=1, or samples=4 with Tex2D / linear / mip_levels>1 / array_layers>1.
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x50_0000,
            width: 64,
            height: 64,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_64KB_2D,
            samples: 1,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x50_0000,
            width: 64,
            height: 64,
            view_type: ImageViewType::Tex2D,
            sw_mode: SW_MODE_64KB_2D,
            samples: 4,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x50_0000,
            width: 64,
            height: 64,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_LINEAR,
            samples: 4,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x50_0000,
            width: 64,
            height: 64,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_64KB_2D,
            mip_levels: 2,
            samples: 4,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x50_0000,
            width: 64,
            height: 64,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_64KB_2D,
            array_layers: 2,
            samples: 4,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn image_descriptor_bc1_to_bc7_and_mandatory_formats() {
        let bc_cases = [
            (ImageFormat::Bc1RgbUnorm, 109u32, [4u32, 5, 6, 1], 8u32),
            (ImageFormat::Bc1RgbSrgb, 110, [4, 5, 6, 1], 8),
            (ImageFormat::Bc1RgbaUnorm, 109, [4, 5, 6, 7], 8),
            (ImageFormat::Bc1RgbaSrgb, 110, [4, 5, 6, 7], 8),
            (ImageFormat::Bc2Unorm, 111, [4, 5, 6, 7], 16),
            (ImageFormat::Bc2Srgb, 112, [4, 5, 6, 7], 16),
            (ImageFormat::Bc3Unorm, 113, [4, 5, 6, 7], 16),
            (ImageFormat::Bc3Srgb, 114, [4, 5, 6, 7], 16),
            (ImageFormat::Bc4Unorm, 115, [4, 0, 0, 1], 8),
            (ImageFormat::Bc4Snorm, 116, [4, 0, 0, 1], 8),
            (ImageFormat::Bc5Unorm, 117, [4, 5, 0, 1], 16),
            (ImageFormat::Bc5Snorm, 118, [4, 5, 0, 1], 16),
            (ImageFormat::Bc6hUfloat, 119, [4, 5, 6, 1], 16),
            (ImageFormat::Bc6hSfloat, 120, [4, 5, 6, 1], 16),
            (ImageFormat::Bc7Unorm, 121, [4, 5, 6, 7], 16),
            (ImageFormat::Bc7Srgb, 122, [4, 5, 6, 7], 16),
        ];

        for (fmt, hw, sw, blk_bytes) in bc_cases {
            assert!(fmt.is_bc());
            assert_eq!(fmt.block_extent(), (4, 4));
            assert_eq!(fmt.block_bytes(), blk_bytes);

            // 64x64 -> 16x16 blocks -> min_row = 16 * blk_bytes (128 for 8B, 256 for 16B) -> 128B row / 256B slice.
            // pitch_blocks = aligned_row / blk_bytes (16 for 8B & 16B), slice_pitch = 256 -> footprint = 4096 bytes.
            let d = build_image_descriptor(&ImageDescParams {
                va: 0x10_0000,
                width: 64,
                height: 64,
                format: fmt,
                usage: ImageUsage::Sampled,
                byte_size: Some(4096),
                ..Default::default()
            })
            .unwrap();
            assert_eq!((d[1] >> 17) & 0xff, hw);
            // WIDTH/HEIGHT stay in texels (63, 63).
            assert_eq!(d[1] >> 30, 63 & 3);
            assert_eq!(d[2] & 0x3fff, 63 >> 2);
            assert_eq!((d[2] >> 14) & 0xffff, 63);
            assert_eq!(d[3] & 0xfff, sw[0] | (sw[1] << 3) | (sw[2] << 6) | (sw[3] << 9));
            let expected_row_bytes = (16 * blk_bytes).next_multiple_of(128);
            let expected_pitch_blocks = expected_row_bytes / blk_bytes;
            assert_eq!(d[4] & 0x3fff, expected_pitch_blocks - 1);

            // Reject undersized byte_size (4095 < 4096).
            assert!(build_image_descriptor(&ImageDescParams {
                va: 0x10_0000,
                width: 64,
                height: 64,
                format: fmt,
                usage: ImageUsage::Sampled,
                byte_size: Some(4095),
                ..Default::default()
            })
            .is_err());
        }

        // Non-multiple-of-4 dimensions (e.g. 5x5 -> 2x2 blocks) and explicit block pitch.
        let bc1_5x5 = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 5,
            height: 5,
            format: ImageFormat::Bc1RgbUnorm,
            pitch_bytes: 512,
            usage: ImageUsage::Sampled,
            byte_size: Some(512 * 2),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(bc1_5x5[1] >> 30, 4 & 3);
        assert_eq!(bc1_5x5[2] & 0x3fff, 4 >> 2);
        assert_eq!((bc1_5x5[2] >> 14) & 0xffff, 4);
        assert_eq!(bc1_5x5[4] & 0x3fff, (512 / 8) - 1);

        // Multi-mip BC7 8x8 (mips: 8x8 -> 2x2 blocks (512B), 4x4 -> 1x1 (256B), 2x2 -> 1x1 (256B), 1x1 -> 1x1 (256B)) = 1280B.
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 8,
            height: 8,
            format: ImageFormat::Bc7Unorm,
            mip_levels: 4,
            last_level: 3,
            byte_size: Some(1280),
            ..Default::default()
        })
        .is_ok());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 8,
            height: 8,
            format: ImageFormat::Bc7Unorm,
            mip_levels: 4,
            last_level: 3,
            byte_size: Some(1279),
            ..Default::default()
        })
        .is_err());

        // Reject Storage, SampledAndStorage, SW_MODE_64KB_2D, and MSAA 4x for BCn.
        for bad_usage in [ImageUsage::Storage, ImageUsage::SampledAndStorage] {
            assert!(build_image_descriptor(&ImageDescParams {
                va: 0x10_0000,
                width: 64,
                height: 64,
                format: ImageFormat::Bc7Unorm,
                usage: bad_usage,
                ..Default::default()
            })
            .is_err());
        }
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Bc1RgbaUnorm,
            sw_mode: SW_MODE_64KB_2D,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Bc3Unorm,
            view_type: ImageViewType::Tex2DMsaa,
            sw_mode: SW_MODE_64KB_2D,
            samples: 4,
            ..Default::default()
        })
        .is_err());
        // Reject too-small pitch (< ceil(width/4) * block_bytes) and > MAX_IMAGE_DIM pitch_blocks.
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 128, // 32 blocks * 16B = 512B minimum
            height: 64,
            format: ImageFormat::Bc7Unorm,
            pitch_bytes: 256,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Bc1RgbUnorm,
            pitch_bytes: 16384 * 8 + 256,
            ..Default::default()
        })
        .is_err());

        // Verify all 31 newly added uncompressed mandatory Vulkan 1.3 formats.
        let uncomp_cases = [
            (ImageFormat::R8Snorm, 2u32, [4u32, 0, 0, 1], 1u32),
            (ImageFormat::R8Uint, 5, [4, 0, 0, 1], 1),
            (ImageFormat::R8Sint, 6, [4, 0, 0, 1], 1),
            (ImageFormat::R16Unorm, 7, [4, 0, 0, 1], 2),
            (ImageFormat::R16Snorm, 8, [4, 0, 0, 1], 2),
            (ImageFormat::R16Uint, 11, [4, 0, 0, 1], 2),
            (ImageFormat::R16Sint, 12, [4, 0, 0, 1], 2),
            (ImageFormat::R16Sfloat, 13, [4, 0, 0, 1], 2),
            (ImageFormat::Rg8Snorm, 15, [4, 5, 0, 1], 2),
            (ImageFormat::Rg8Uint, 18, [4, 5, 0, 1], 2),
            (ImageFormat::Rg8Sint, 19, [4, 5, 0, 1], 2),
            (ImageFormat::Rg16Unorm, 23, [4, 5, 0, 1], 4),
            (ImageFormat::Rg16Snorm, 24, [4, 5, 0, 1], 4),
            (ImageFormat::Rg16Uint, 27, [4, 5, 0, 1], 4),
            (ImageFormat::Rg16Sint, 28, [4, 5, 0, 1], 4),
            (ImageFormat::Rg16Sfloat, 29, [4, 5, 0, 1], 4),
            (ImageFormat::R32Sint, 21, [4, 0, 0, 1], 4),
            (ImageFormat::B10G11R11Ufloat, 30, [4, 5, 6, 1], 4),
            (ImageFormat::Rgba8Snorm, 43, [4, 5, 6, 7], 4),
            (ImageFormat::Rgba8Uint, 46, [4, 5, 6, 7], 4),
            (ImageFormat::Rgba8Sint, 47, [4, 5, 6, 7], 4),
            (ImageFormat::Rg32Uint, 48, [4, 5, 0, 1], 8),
            (ImageFormat::Rg32Sint, 49, [4, 5, 0, 1], 8),
            (ImageFormat::Rg32Sfloat, 50, [4, 5, 0, 1], 8),
            (ImageFormat::Rgba16Unorm, 51, [4, 5, 6, 7], 8),
            (ImageFormat::Rgba16Snorm, 52, [4, 5, 6, 7], 8),
            (ImageFormat::Rgba16Uint, 55, [4, 5, 6, 7], 8),
            (ImageFormat::Rgba16Sint, 56, [4, 5, 6, 7], 8),
            (ImageFormat::Rgba32Uint, 61, [4, 5, 6, 7], 16),
            (ImageFormat::Rgba32Sint, 62, [4, 5, 6, 7], 16),
            (ImageFormat::R5G6B5Unorm, 68, [6, 5, 4, 1], 2),
        ];
        for (fmt, hw, sw, bpp) in uncomp_cases {
            assert!(!fmt.is_bc());
            assert_eq!(fmt.block_extent(), (1, 1));
            assert_eq!(fmt.block_bytes(), bpp);
            assert_eq!(fmt.bytes_per_pixel(), bpp);
            let d = build_image_descriptor(&ImageDescParams {
                va: 0x20_0000,
                width: 64,
                height: 32,
                format: fmt,
                usage: ImageUsage::SampledAndStorage,
                ..Default::default()
            })
            .unwrap();
            assert_eq!((d[1] >> 17) & 0xff, hw);
            assert_eq!(d[3] & 0xfff, sw[0] | (sw[1] << 3) | (sw[2] << 6) | (sw[3] << 9));
        }

        // GFX12 ADDR3_LINEAR: 128B row align + 256B slice align + WORD4 = pitch_elems - 1 for Tex2D.
        // 51x65 BC1: ceil(51/4)=13 blocks * 8 = 104 -> 128B row (16 blocks -> WORD4 = 15), 256B slice * 17 = 4352B.
        let bc1_npot_1 = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 51,
            height: 65,
            format: ImageFormat::Bc1RgbUnorm,
            usage: ImageUsage::Sampled,
            byte_size: Some(4352),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(bc1_npot_1[4] & 0xffff, 15);
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 51,
            height: 65,
            format: ImageFormat::Bc1RgbUnorm,
            usage: ImageUsage::Sampled,
            byte_size: Some(4351),
            ..Default::default()
        })
        .is_err());

        // 51x65 BC1 2-mip with ShiftCeil: mip0 = 256*17 = 4352B, mip1 (ShiftCeil=26x33 -> 7x9 blocks) = 256*9 = 2304B -> 6656B, WORD4 = 15.
        let bc1_npot_2 = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 51,
            height: 65,
            format: ImageFormat::Bc1RgbUnorm,
            mip_levels: 2,
            last_level: 1,
            usage: ImageUsage::Sampled,
            byte_size: Some(6656),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(bc1_npot_2[4] & 0xffff, 15);
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 51,
            height: 65,
            format: ImageFormat::Bc1RgbUnorm,
            mip_levels: 2,
            last_level: 1,
            usage: ImageUsage::Sampled,
            byte_size: Some(6655),
            ..Default::default()
        })
        .is_err());

        // 51x65 BC1 7-mip with ShiftCeil: block-rows [17, 9, 5, 3, 2, 1, 1] -> sum=38 * 256 = 9728B, WORD4 = 15.
        let bc1_npot_7 = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 51,
            height: 65,
            format: ImageFormat::Bc1RgbUnorm,
            mip_levels: 7,
            last_level: 6,
            usage: ImageUsage::Sampled,
            byte_size: Some(9728),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(bc1_npot_7[4] & 0xffff, 15);
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 51,
            height: 65,
            format: ImageFormat::Bc1RgbUnorm,
            mip_levels: 7,
            last_level: 6,
            usage: ImageUsage::Sampled,
            byte_size: Some(9727),
            ..Default::default()
        })
        .is_err());

        // 64x64 RGBA8 7-mip: mip0=256*64..mip6=256*1 -> 256*(64+32+16+8+4+2+1)=32512B, WORD4 = 63.
        let mip_64 = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 64,
            height: 64,
            format: ImageFormat::Rgba8Unorm,
            mip_levels: 7,
            last_level: 6,
            usage: ImageUsage::Sampled,
            byte_size: Some(32_512),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mip_64[4] & 0xffff, 63);

        // 16x16 RGBA8 4-mip 2-layer Tex2DArray: implicit 128B row / 256B slice -> 7680B/layer, WORD4 = 1.
        let arr_16 = build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 16,
            height: 16,
            format: ImageFormat::Rgba8Unorm,
            view_type: ImageViewType::Tex2DArray,
            mip_levels: 4,
            last_level: 3,
            array_layers: 2,
            pitch_bytes: 128,
            usage: ImageUsage::Sampled,
            byte_size: Some(7680 * 2),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(arr_16[4], 1);
    }

    #[test]
    fn tex1d_texel_buffer_descriptor_boundaries() {
        for (width, bpp, fmt) in [
            (1u32, 4u64, ImageFormat::R32Uint),
            (16, 4, ImageFormat::Rgba8Unorm),
            (MAX_TEXEL_BUFFER_ELEMENTS, 16, ImageFormat::Rgba32F),
        ] {
            let desc = build_image_descriptor(&ImageDescParams {
                va: 0x20_0000,
                width,
                height: 1,
                format: fmt,
                usage: ImageUsage::Storage,
                view_type: ImageViewType::Tex1D,
                byte_size: Some(u64::from(width) * bpp),
                ..Default::default()
            })
            .unwrap();
            let w_m1 = ((desc[1] >> 30) & 0x3) | ((desc[2] & 0x3fff) << 2);
            assert_eq!(w_m1, width - 1);
            assert_eq!((desc[2] >> 14) & 0xffff, 0);
            assert_eq!(desc[3] >> 28, SQ_RSRC_IMG_TYPE_1D);
            assert_eq!(desc[4], 0);
        }

        // Reject out-of-range extent, height > 1, tiled 64KB, and BCn format.
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: MAX_TEXEL_BUFFER_ELEMENTS + 1,
            height: 1,
            view_type: ImageViewType::Tex1D,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 16,
            height: 2,
            view_type: ImageViewType::Tex1D,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 16,
            height: 1,
            view_type: ImageViewType::Tex1D,
            sw_mode: SW_MODE_64KB_2D,
            ..Default::default()
        })
        .is_err());
        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 16,
            height: 1,
            format: ImageFormat::Bc1RgbaUnorm,
            view_type: ImageViewType::Tex1D,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn image_descriptor_dcc_word6_and_validation() {
        let base_tiled = ImageDescParams {
            va: 0x10_0000,
            width: 128,
            height: 128,
            format: ImageFormat::Rgba8Unorm,
            sw_mode: SW_MODE_64KB_2D,
            ..Default::default()
        };
        let off = build_image_descriptor(&ImageDescParams {
            dcc: false,
            ..base_tiled
        })
        .unwrap();
        assert_eq!(off[6], 0x0000_8000);

        let sampled = build_image_descriptor(&ImageDescParams {
            usage: ImageUsage::Sampled,
            dcc: true,
            ..base_tiled
        })
        .unwrap();
        assert_eq!(sampled[6], 0x0024_8000);

        let storage = build_image_descriptor(&ImageDescParams {
            usage: ImageUsage::Storage,
            dcc: true,
            ..base_tiled
        })
        .unwrap();
        assert_eq!(storage[6], 0x0034_8000);

        assert!(build_image_descriptor(&ImageDescParams {
            va: 0x10_0000,
            width: 128,
            height: 128,
            sw_mode: SW_MODE_LINEAR,
            dcc: true,
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn wave43_tex1d_multimip_and_tex1d_array_descriptors() {
        let mip1d = build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 64,
            height: 1,
            mip_levels: 4,
            last_level: 3,
            array_layers: 1,
            format: ImageFormat::Rgba8Unorm,
            view_type: ImageViewType::Tex1D,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mip1d[3] >> 28, SQ_RSRC_IMG_TYPE_1D);
        assert_eq!((mip1d[1] >> 12) & 0x1f, 3);
        assert_eq!((mip1d[3] >> 15) & 0x1f, 3);

        let arr1d = build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 64,
            height: 1,
            mip_levels: 2,
            array_layers: 3,
            format: ImageFormat::Rgba8Unorm,
            view_type: ImageViewType::Tex1DArray,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(arr1d[3] >> 28, SQ_RSRC_IMG_TYPE_1D_ARRAY);
        assert_eq!(arr1d[4] & 0x1fff, 2);
    }

    #[test]
    fn wave43_layered_cube_and_2d_slice_accept_gfx12_128b_linear_pitch() {
        let cube = build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 5,
            height: 5,
            mip_levels: 1,
            last_level: 0,
            array_layers: 6,
            pitch_bytes: 128,
            format: ImageFormat::Rg32Sfloat,
            view_type: ImageViewType::Cube,
            byte_size: Some(7680),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cube[3] >> 28, SQ_RSRC_IMG_TYPE_CUBE);
        assert_eq!(cube[4] & 0x3fff, 5);

        let slice2d = build_image_descriptor(&ImageDescParams {
            va: 0x20_0000,
            width: 5,
            height: 5,
            mip_levels: 1,
            last_level: 0,
            array_layers: 1,
            pitch_bytes: 128,
            format: ImageFormat::Rg32Sfloat,
            view_type: ImageViewType::Tex2D,
            byte_size: Some(1280),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(slice2d[3] >> 28, SQ_RSRC_IMG_TYPE_2D);
        // pitch_elems = 128 / 8 = 16 -> WORD4 = 15
        assert_eq!(slice2d[4] & 0xffff, 15);
    }

    #[test]
    fn wave45_non_seamless_cube_map_sets_disable_cube_wrap_bit() {
        let def = build_sampler_descriptor(&SamplerDescParams::default()).unwrap();
        assert_eq!(def[0] & (1 << 28), 0);
        let non_seamless = build_sampler_descriptor(&SamplerDescParams {
            disable_cube_wrap: true,
            ..Default::default()
        })
        .unwrap();
        assert_ne!(non_seamless[0] & (1 << 28), 0);
    }
}
