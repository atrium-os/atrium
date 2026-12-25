//! Limits and rules for `vkCmdBlitImage` shared by the Vulkan driver, which
//! checks them while recording (so `vkEndCommandBuffer` can refuse), and the
//! executor, which checks them again for a client that skips the driver.

/// The most texels one command buffer's blits may touch: every source texel
/// read (the executor reads a whole source slice per region and layer, two
/// per destination slice of a 3D source), plus each destination texel
/// written, four times for a linear filter. 2^30: a full mip chain of an
/// 8192x8192 image built by linear blits in one command buffer counts about
/// 1.8 x 10^8, a 3840x2160 full-screen linear blit 4 x 10^7, one
/// 16384x16384 linear 2:1 downscale 2^29.
pub const BLIT_TEXEL_BUDGET: u64 = 1 << 30;

/// The texels one blit region costs (see [`BLIT_TEXEL_BUDGET`]).
pub fn blit_texel_cost(src_w: u32, src_h: u32, src_reads: u64, dst_area: u64, dst_slices: u64, linear: bool) -> u64 {
    (u64::from(src_w) * u64::from(src_h))
        .saturating_mul(src_reads)
        .saturating_add(dst_area.saturating_mul(dst_slices).saturating_mul(if linear { 4 } else { 1 }))
}

/// The pixels of `[a, b)` (either order) inside `[0, max)`.
pub fn blit_clipped_span(a: i32, b: i32, max: u32) -> u64 {
    let lo = a.min(b).max(0) as u32;
    let hi = a.max(b).max(0) as u32;
    u64::from(hi.min(max).saturating_sub(lo.min(max)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Normalized, scaled or float colour: converts through floats.
    Float,
    Uint,
    Sint,
    /// Depth, stencil or block-compressed: only to the same format.
    Same,
}

fn class(vk_format: u32) -> Class {
    match vk_format {
        // *_UINT and *_SINT colour formats, VK_FORMAT_R8_UINT (13) to
        // VK_FORMAT_R64G64B64A64_SINT (121).
        13 | 20 | 27 | 34 | 41 | 48 | 55 | 62 | 68 | 74 | 81 | 88 | 95 | 98 | 101 | 104 | 107 | 110 | 113 | 116 | 119 => Class::Uint,
        14 | 21 | 28 | 35 | 42 | 49 | 56 | 63 | 69 | 75 | 82 | 89 | 96 | 99 | 102 | 105 | 108 | 111 | 114 | 117 | 120 => Class::Sint,
        // Depth/stencil (124..=130), compressed (131 and up, and every
        // extension format).
        124..=u32::MAX => Class::Same,
        _ => Class::Float,
    }
}

/// Whether Vulkan lets `vkCmdBlitImage` join these two formats: one format;
/// two float/normalized colour formats; two integer formats of one
/// signedness. Never a depth/stencil or compressed format with another.
pub fn blit_pair_allowed(src_vk_format: u32, dst_vk_format: u32) -> bool {
    if src_vk_format == dst_vk_format {
        return true;
    }
    match (class(src_vk_format), class(dst_vk_format)) {
        (Class::Same, _) | (_, Class::Same) => false,
        (a, b) => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_and_costs() {
        assert!(blit_pair_allowed(109, 43)); // RGBA32F -> RGBA8 sRGB
        assert!(blit_pair_allowed(41, 95)); // RGBA8UI -> RGBA16UI
        assert!(!blit_pair_allowed(41, 42)); // UINT -> SINT
        assert!(!blit_pair_allowed(41, 37)); // UINT -> UNORM
        assert!(!blit_pair_allowed(126, 124)); // D32 -> D16
        assert!(blit_pair_allowed(126, 126));
        assert!(!blit_pair_allowed(131, 37)); // BC1 -> RGBA8
        assert_eq!(blit_clipped_span(-100, 0, 4), 0);
        assert_eq!(blit_clipped_span(8, 2, 4), 2);
        assert_eq!(blit_texel_cost(16384, 16384, 1, 8192 * 8192, 1, true), 1 << 29);
    }
}
