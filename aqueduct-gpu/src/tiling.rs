//! Footprints of tiled images that the driver and the executor must agree
//! on: the driver sizes the memory, the executor lays the image out in it.

/// Bytes in one 64 KiB swizzle block.
pub const BLOCK_64KB: u64 = 65_536;

/// Where each mip of a single-sample 2D colour image tiled `SW_64KB_R_X` on
/// gfx1036 (GFX10.3) sits, as addrlib lays it out (`Gfx10Lib::
/// HwlComputeSurfaceInfoMacroPow2`): the largest mips are last, and the
/// mips that fit the tail (half a block wide, a block high, at most 12 of
/// them to the end) share one block at offset 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gfx10ColourMipChain {
    /// Bytes of one layer's chain, a multiple of 64 KiB.
    pub bytes: u64,
    /// The first mip in the tail block (`mip_levels` when none is).
    pub first_in_tail: u32,
    /// Each mip's byte offset in the chain; mips in the tail give the tail
    /// block's (0).
    pub offsets: Vec<u64>,
}

/// The chain of a `width` x `height` image (each 1..=4096) of `bpp` bytes a
/// texel (4 or 8) with `mip_levels` levels (1..=13): the range checked
/// against addrlib. `None` for anything else.
pub fn gfx10_colour_mip_chain(bpp: u32, width: u32, height: u32, mip_levels: u32) -> Option<Gfx10ColourMipChain> {
    if !matches!(bpp, 4 | 8) || !(1..=4096).contains(&width) || !(1..=4096).contains(&height) || !(1..=13).contains(&mip_levels) {
        return None;
    }
    // A 64 KiB block holds 2^(16 - log2 bpp) texels, the width taking the
    // odd bit: 128x128 at 4 bytes, 128x64 at 8.
    let bits = 16 - bpp.trailing_zeros();
    let (bw, bh) = (1u64 << (bits.div_ceil(2)), 1u64 << (bits / 2));
    let level = |d: u32, m: u32| u64::from(((d - 1) >> m) + 1);
    let blocks = |m: u32| level(width, m).div_ceil(bw).checked_mul(level(height, m).div_ceil(bh));
    if mip_levels == 1 {
        return Some(Gfx10ColourMipChain {
            bytes: blocks(0)?.checked_mul(BLOCK_64KB)?,
            first_in_tail: 1,
            offsets: vec![0],
        });
    }
    let first_in_tail = (0..mip_levels)
        .find(|&m| level(width, m) <= bw / 2 && level(height, m) <= bh && mip_levels - m <= 12)
        .unwrap_or(mip_levels);
    let mut offsets = vec![0u64; mip_levels as usize];
    let mut at = if first_in_tail < mip_levels { BLOCK_64KB } else { 0 };
    for m in (0..first_in_tail).rev() {
        offsets[m as usize] = at;
        at = at.checked_add(blocks(m)?.checked_mul(BLOCK_64KB)?)?;
    }
    Some(Gfx10ColourMipChain { bytes: at, first_in_tail, offsets })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values printed by mesa's addrlib for raphael_mendocino (gfx1036,
    /// GB_ADDR_CONFIG 0x42), `ADDR_SW_64KB_R_X`, one slice. The function
    /// was also checked against addrlib on 2762 sizes (4 and 8 bpp, 1..4096
    /// a side, 2..13 mips) with no difference.
    #[test]
    fn matches_addrlib_on_gfx1036() {
        let cases: &[(u32, u32, u32, u32, u64, u32, &[u64])] = &[
            (4, 256, 256, 9, 393_216, 2, &[131_072, 65_536]),
            (4, 101, 61, 7, 131_072, 1, &[65_536]),
            (8, 300, 200, 9, 1_179_648, 3, &[393_216, 131_072, 65_536]),
            (8, 64, 129, 2, 327_680, 2, &[131_072, 0]),
            (8, 64, 129, 3, 393_216, 2, &[196_608, 65_536]),
            (4, 64, 129, 2, 196_608, 1, &[65_536]),
        ];
        for &(bpp, w, h, mips, bytes, tail, offs) in cases {
            let c = gfx10_colour_mip_chain(bpp, w, h, mips).unwrap();
            assert_eq!((c.bytes, c.first_in_tail), (bytes, tail), "{bpp} {w}x{h} {mips}");
            assert_eq!(&c.offsets[..tail as usize], offs, "{bpp} {w}x{h} {mips}");
            assert!(c.offsets[tail as usize..].iter().all(|&o| o == 0));
        }
    }

    #[test]
    fn one_mip_is_whole_blocks() {
        assert_eq!(gfx10_colour_mip_chain(4, 300, 200, 1).unwrap().bytes, 3 * 2 * BLOCK_64KB);
        assert_eq!(gfx10_colour_mip_chain(8, 300, 200, 1).unwrap().bytes, 3 * 4 * BLOCK_64KB);
    }

    #[test]
    fn refuses_what_it_does_not_lay_out() {
        for bpp in [1, 2, 3, 16] {
            assert!(gfx10_colour_mip_chain(bpp, 256, 256, 2).is_none(), "{bpp}");
        }
        assert!(gfx10_colour_mip_chain(4, 0, 64, 2).is_none());
        assert!(gfx10_colour_mip_chain(4, 4097, 64, 2).is_none());
        assert!(gfx10_colour_mip_chain(4, 64, 64, 14).is_none());
        assert!(gfx10_colour_mip_chain(4, 64, 64, 0).is_none());
    }
}
