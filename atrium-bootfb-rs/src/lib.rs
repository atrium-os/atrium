//! Safe Rust binding for `/dev/atrium-bootfb0`.
//!
//! Exposes the firmware boot framebuffer (UEFI GOP, BIOS VESA `vt_vbefb`,
//! or arm64 FDT `simple-framebuffer`) as a userspace-mappable write-combining
//! cdev. Used by `atrium-splash` during early boot and by `frescod` in
//! safe-mode / zero-GPU-driver operation when `/dev/atrium-display0` is absent.
//!
//! Usage:
//!   let mut fb = BootFb::open()?;
//!   println!("{}x{} {}bpp stride={} layout={:?}",
//!            fb.width(), fb.height(), fb.bpp(), fb.stride(), fb.pixel_layout());
//!   fb.blit_damage(&bgra_pixels, fb.width(), fb.height(), [0, 0, fb.width(), fb.height()]);
//!   // visible immediately on scanout, no flush needed.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::ptr;

mod abi;
pub use abi::{
    AtriumBootfbInfo, ATRIUM_BOOTFB_FORMAT_BGR24, ATRIUM_BOOTFB_FORMAT_BGRA8,
    ATRIUM_BOOTFB_FORMAT_RGB24, ATRIUM_BOOTFB_FORMAT_RGB565, ATRIUM_BOOTFB_FORMAT_RGBA8,
    ATRIUM_BOOTFB_FORMAT_UNKNOWN, ATRIUM_BOOTFB_FORMAT_XRGB8, ATRIUM_BOOTFB_IOC_GET_INFO,
    ATRIUM_BOOTFB_SOURCE_EFIFB, ATRIUM_BOOTFB_SOURCE_SIMPLEFB, ATRIUM_BOOTFB_SOURCE_UNKNOWN,
    ATRIUM_BOOTFB_SOURCE_VBEFB,
};

/// Upper bound on framebuffer dimensions accepted from firmware metadata.
pub const MAX_DIM: u32 = 16384;
/// Upper bound on mapped framebuffer size (256 MiB).
pub const MAX_SIZE: u64 = 256 * 1024 * 1024;

/// Legacy 3-variant pixel format retained for v1 callers (such as `atrium-splash`)
/// that match exhaustively on `BootFb::format()`. New callers should use
/// [`PixelLayout`] via [`BootFb::pixel_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra8,
    Rgba8,
    Unknown,
}

impl From<u32> for PixelFormat {
    fn from(v: u32) -> Self {
        match v {
            ATRIUM_BOOTFB_FORMAT_BGRA8 => PixelFormat::Bgra8,
            ATRIUM_BOOTFB_FORMAT_RGBA8 => PixelFormat::Rgba8,
            _ => PixelFormat::Unknown,
        }
    }
}

/// Firmware origin reported by the kernel module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramebufferSource {
    Unknown,
    EfiFb,
    VbeFb,
    SimpleFb,
}

impl From<u32> for FramebufferSource {
    fn from(v: u32) -> Self {
        match v {
            ATRIUM_BOOTFB_SOURCE_EFIFB => FramebufferSource::EfiFb,
            ATRIUM_BOOTFB_SOURCE_VBEFB => FramebufferSource::VbeFb,
            ATRIUM_BOOTFB_SOURCE_SIMPLEFB => FramebufferSource::SimpleFb,
            _ => FramebufferSource::Unknown,
        }
    }
}

/// Bit position and width of one color channel inside a little-endian pixel word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelMask {
    pub shift: u8,
    pub bits: u8,
}

/// General 16/24/32-bit pixel layout described by arbitrary contiguous RGB masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomFormat {
    pub bytes_per_pixel: u8,
    pub red: ChannelMask,
    pub green: ChannelMask,
    pub blue: ChannelMask,
    pub reserved: ChannelMask,
}

/// Full framebuffer pixel layout supporting 32bpp, 24bpp, 16bpp, and arbitrary
/// firmware bitmasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelLayout {
    /// 32bpp little-endian `[B, G, R, A]` (`0xAARRGGBB`).
    Bgra8,
    /// 32bpp little-endian `[B, G, R, X]` (reserved byte forced to `0xFF`).
    Bgrx8,
    /// 32bpp little-endian `[R, G, B, A]` (`0xAABBGGRR`).
    Rgba8,
    /// 32bpp memory-order `[X, R, G, B]` (byte 0 forced to `0xFF`).
    Xrgb8,
    /// 24bpp memory-order `[B, G, R]`.
    Bgr24,
    /// 24bpp memory-order `[R, G, B]`.
    Rgb24,
    /// 16bpp little-endian R5G6B5 (`R[15:11] G[10:5] B[4:0]`).
    Rgb565,
    /// Arbitrary contiguous 16/24/32-bit bitmask layout (e.g. X2R10G10B10, BGR565).
    Custom(CustomFormat),
}

impl PixelLayout {
    /// Number of bytes occupied by a single pixel (`2`, `3`, or `4`).
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            PixelLayout::Bgra8 | PixelLayout::Bgrx8 | PixelLayout::Rgba8 | PixelLayout::Xrgb8 => 4,
            PixelLayout::Bgr24 | PixelLayout::Rgb24 => 3,
            PixelLayout::Rgb565 => 2,
            PixelLayout::Custom(cf) => cf.bytes_per_pixel as u32,
        }
    }

    /// Derive the pixel layout from validated `AtriumBootfbInfo` metadata.
    pub fn from_info(info: &AtriumBootfbInfo) -> io::Result<Self> {
        layout_from_info_pure(info).map_err(|msg| {
            let detail = match msg {
                "unsupported bpp" => format!("unsupported bootfb bpp: {}", info.bpp),
                "unrecognized format" => format!("unrecognized bootfb format {} for {}bpp", info.format, info.bpp),
                _ => msg.to_string(),
            };
            io::Error::new(io::ErrorKind::InvalidData, detail)
        })
    }
}

/// Zero-allocation pixel layout derivation from firmware metadata.
pub(crate) fn layout_from_info_pure(info: &AtriumBootfbInfo) -> Result<PixelLayout, &'static str> {
    let bpp = info.bpp;
    if bpp != 16 && bpp != 24 && bpp != 32 {
        return Err("unsupported bpp");
    }

    let mr = info.mask_red;
    let mg = info.mask_green;
    let mb = info.mask_blue;

    if mr != 0 || mg != 0 || mb != 0 {
        let bpp_mask = if bpp == 32 { u32::MAX } else { (1u32 << bpp) - 1 };
        if mr == 0 || mg == 0 || mb == 0
            || ((mr | mg | mb) & !bpp_mask) != 0
            || (mr & mg) != 0
            || (mr & mb) != 0
            || (mg & mb) != 0
        {
            return Err("malformed or overlapping bootfb RGB masks");
        }
        let red = parse_contiguous_mask(mr).ok_or("discontiguous red mask")?;
        let green = parse_contiguous_mask(mg).ok_or("discontiguous green mask")?;
        let blue = parse_contiguous_mask(mb).ok_or("discontiguous blue mask")?;

        let mres = (info.mask_reserved & bpp_mask) & !(mr | mg | mb);
        let reserved = if mres == 0 {
            ChannelMask { shift: 0, bits: 0 }
        } else {
            parse_contiguous_mask(mres).unwrap_or(ChannelMask { shift: 0, bits: 0 })
        };

        return Ok(match (bpp, mr, mg, mb) {
            (32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF) if mres == 0 => PixelLayout::Bgrx8,
            (32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF) => PixelLayout::Bgra8,
            (32, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000) => PixelLayout::Rgba8,
            (32, 0x0000_FF00, 0x00FF_0000, 0xFF00_0000) => PixelLayout::Xrgb8,
            (24, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF) => PixelLayout::Bgr24,
            (24, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000) => PixelLayout::Rgb24,
            (16, 0x0000_F800, 0x0000_07E0, 0x0000_001F) => PixelLayout::Rgb565,
            _ => PixelLayout::Custom(CustomFormat {
                bytes_per_pixel: (bpp / 8) as u8,
                red,
                green,
                blue,
                reserved,
            }),
        });
    }

    match (bpp, info.format) {
        (32, ATRIUM_BOOTFB_FORMAT_BGRA8) => Ok(PixelLayout::Bgra8),
        (32, ATRIUM_BOOTFB_FORMAT_RGBA8) => Ok(PixelLayout::Rgba8),
        (32, ATRIUM_BOOTFB_FORMAT_XRGB8) => Ok(PixelLayout::Xrgb8),
        (24, ATRIUM_BOOTFB_FORMAT_BGR24) => Ok(PixelLayout::Bgr24),
        (24, ATRIUM_BOOTFB_FORMAT_RGB24) => Ok(PixelLayout::Rgb24),
        (16, ATRIUM_BOOTFB_FORMAT_RGB565) => Ok(PixelLayout::Rgb565),
        _ => Err("unrecognized format"),
    }
}

/// Zero-allocation framebuffer geometry bounds validator.
pub(crate) fn geometry_map_len_pure(info: &AtriumBootfbInfo, bytes_per_pixel: u32) -> Result<usize, &'static str> {
    if info.width == 0 || info.height == 0 || info.width > MAX_DIM || info.height > MAX_DIM {
        return Err("invalid bootfb dimensions");
    }
    let min_stride = u64::from(info.width)
        .checked_mul(u64::from(bytes_per_pixel))
        .ok_or("bootfb stride overflow")?;
    if u64::from(info.stride) < min_stride {
        return Err("bootfb stride smaller than row width");
    }
    let required = u64::from(info.height)
        .checked_mul(u64::from(info.stride))
        .ok_or("bootfb size overflow")?;
    if required == 0 || info.size < required || info.size > MAX_SIZE {
        return Err("bootfb size invalid");
    }
    usize::try_from(info.size).map_err(|_| "bootfb size exceeds usize")
}

fn parse_contiguous_mask(mask: u32) -> Option<ChannelMask> {
    if mask == 0 {
        return None;
    }
    let shift = mask.trailing_zeros() as u8;
    let shifted = mask >> shift;
    let bits = shifted.trailing_ones() as u8;
    if shifted.checked_shr(u32::from(bits)).unwrap_or(0) != 0 {
        return None;
    }
    Some(ChannelMask { shift, bits })
}

/// Validate framebuffer geometry returned by `ATRIUM_BOOTFB_IOC_GET_INFO`,
/// rejecting zero dimensions, unsupported bpp, overflow, insufficient stride,
/// or out-of-range sizes.
pub fn validate_info(info: &AtriumBootfbInfo) -> io::Result<(PixelLayout, usize)> {
    let layout = PixelLayout::from_info(info)?;
    let map_len = geometry_map_len_pure(info, layout.bytes_per_pixel())
        .map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;
    Ok((layout, map_len))
}

#[inline]
fn pack_channel(val: u8, mask: ChannelMask) -> u32 {
    if mask.bits == 0 || mask.shift >= 32 {
        return 0;
    }
    let scaled = if mask.bits <= 8 {
        u32::from(val) >> (8 - mask.bits)
    } else {
        let extra = mask.bits.min(16) - 8;
        let v = u32::from(val);
        (v << extra) | (v >> (8 - extra))
    };
    scaled.checked_shl(u32::from(mask.shift)).unwrap_or(0)
}

pub(crate) struct ClippedDamage {
    pub x0: usize,
    pub y0: usize,
    pub y1: usize,
    pub row_px: usize,
    pub row_bytes: usize,
    pub x0_bytes: usize,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn clip_damage_rect(
    dst_w: u32,
    dst_h: u32,
    dst_stride: u32,
    bpp: usize,
    src_len: usize,
    src_w: u32,
    src_h: u32,
    damage: [u32; 4],
) -> Option<ClippedDamage> {
    if !(1..=4).contains(&bpp) || dst_w == 0 || dst_h == 0 || src_w == 0 || src_h == 0 || dst_stride == 0 {
        return None;
    }
    let stride = dst_stride as usize;
    let src_stride = src_w as usize;
    let max_dst_w = (stride / bpp).min(dst_w as usize);
    let max_w = max_dst_w.min(src_stride);
    let max_src_h = (src_len / src_stride).min(src_h as usize);
    let max_h = max_src_h.min(dst_h as usize);

    let x0 = (damage[0] as usize).min(max_w);
    let x1 = (damage[2] as usize).min(max_w);
    let y0 = (damage[1] as usize).min(max_h);
    let y1 = (damage[3] as usize).min(max_h);

    if x0 >= x1 || y0 >= y1 {
        return None;
    }

    let row_px = x1 - x0;
    let row_bytes = row_px.checked_mul(bpp)?;
    let x0_bytes = x0.checked_mul(bpp)?;
    Some(ClippedDamage { x0, y0, y1, row_px, row_bytes, x0_bytes })
}

/// Blit a half-open damage rectangle `[x0, y0, x1, y1)` from a `src_w x src_h`
/// little-endian BGRA8 (`0xAARRGGBB`) source slice into a destination
/// framebuffer slice with the given dimensions, byte stride, and [`PixelLayout`].
///
/// All coordinates and buffer lengths are bounds-clamped; this function never
/// panics even on malformed or out-of-range inputs and performs write-only
/// sequential row stores (optimal for write-combining framebuffer memory).
/// Returns the number of pixels written.
#[allow(clippy::too_many_arguments)]
pub fn blit_damage_to_slice(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    dst_stride: u32,
    layout: PixelLayout,
    src_bgra: &[u32],
    src_w: u32,
    src_h: u32,
    damage: [u32; 4],
) -> usize {
    let bpp = layout.bytes_per_pixel() as usize;
    let Some(ClippedDamage { x0, y0, y1, row_px, row_bytes, x0_bytes }) = clip_damage_rect(
        dst_w, dst_h, dst_stride, bpp, src_bgra.len(), src_w, src_h, damage,
    ) else {
        return 0;
    };
    let stride = dst_stride as usize;
    let src_stride = src_w as usize;

    let mut written = 0usize;
    for y in y0..y1 {
        let Some(src_start) = y.checked_mul(src_stride).and_then(|o| o.checked_add(x0)) else {
            break;
        };
        let Some(src_end) = src_start.checked_add(row_px) else {
            break;
        };
        let Some(src_row) = src_bgra.get(src_start..src_end) else {
            break;
        };

        let Some(dst_start) = y.checked_mul(stride).and_then(|o| o.checked_add(x0_bytes)) else {
            break;
        };
        let Some(dst_end) = dst_start.checked_add(row_bytes) else {
            break;
        };
        let Some(dst_row) = dst.get_mut(dst_start..dst_end) else {
            break;
        };

        // Sequential write-only stores so write-combining buffers coalesce rows cleanly.
        match layout {
            PixelLayout::Bgra8 => {
                for (d, &px) in dst_row.chunks_exact_mut(4).zip(src_row) {
                    d.copy_from_slice(&px.to_le_bytes());
                }
            }
            PixelLayout::Bgrx8 => {
                for (d, &px) in dst_row.chunks_exact_mut(4).zip(src_row) {
                    d.copy_from_slice(&(px | 0xFF00_0000).to_le_bytes());
                }
            }
            PixelLayout::Rgba8 => {
                for (d, &px) in dst_row.chunks_exact_mut(4).zip(src_row) {
                    let [b, g, r, a] = px.to_le_bytes();
                    d.copy_from_slice(&[r, g, b, a]);
                }
            }
            PixelLayout::Xrgb8 => {
                for (d, &px) in dst_row.chunks_exact_mut(4).zip(src_row) {
                    let [b, g, r, _a] = px.to_le_bytes();
                    d.copy_from_slice(&[0xFF, r, g, b]);
                }
            }
            PixelLayout::Bgr24 => {
                for (d, &px) in dst_row.chunks_exact_mut(3).zip(src_row) {
                    let [b, g, r, _a] = px.to_le_bytes();
                    d.copy_from_slice(&[b, g, r]);
                }
            }
            PixelLayout::Rgb24 => {
                for (d, &px) in dst_row.chunks_exact_mut(3).zip(src_row) {
                    let [b, g, r, _a] = px.to_le_bytes();
                    d.copy_from_slice(&[r, g, b]);
                }
            }
            PixelLayout::Rgb565 => {
                for (d, &px) in dst_row.chunks_exact_mut(2).zip(src_row) {
                    let [b, g, r, _a] = px.to_le_bytes();
                    let packed: u16 = ((u16::from(r) & 0xF8) << 8)
                        | ((u16::from(g) & 0xFC) << 3)
                        | (u16::from(b) >> 3);
                    d.copy_from_slice(&packed.to_le_bytes());
                }
            }
            PixelLayout::Custom(cf) => {
                for (d, &px) in dst_row.chunks_exact_mut(bpp).zip(src_row) {
                    let [b, g, r, a] = px.to_le_bytes();
                    let word = pack_channel(r, cf.red)
                        | pack_channel(g, cf.green)
                        | pack_channel(b, cf.blue)
                        | pack_channel(a, cf.reserved);
                    let bytes = word.to_le_bytes();
                    d.copy_from_slice(&bytes[..bpp]);
                }
            }
        }
        written += row_px;
    }

    written
}

pub struct BootFb {
    file: File,
    info: AtriumBootfbInfo,
    layout: PixelLayout,
    map_ptr: *mut u8,
    map_len: usize,
}

// SAFETY: `BootFb` owns the file descriptor and its dedicated `mmap` range; no
// thread-local state or interior mutability is shared without `&mut self`.
unsafe impl Send for BootFb {}

impl BootFb {
    /// Open `/dev/atrium-bootfb0`, query the framebuffer info, and
    /// `mmap` it into userspace. Returns `Err` if the kmod isn't
    /// loaded or the system has no firmware framebuffer.
    pub fn open() -> io::Result<Self> {
        Self::open_path("/dev/atrium-bootfb0")
    }

    pub fn open_path(path: &str) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut info = AtriumBootfbInfo::default();
        // SAFETY: `file` is a valid open fd and `&mut info` points to a
        // properly aligned `AtriumBootfbInfo` matching `ATRIUM_BOOTFB_IOC_GET_INFO`.
        let r = unsafe {
            libc::ioctl(file.as_raw_fd(), ATRIUM_BOOTFB_IOC_GET_INFO, &mut info)
        };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        let (layout, map_len) = validate_info(&info)?;
        // SAFETY: `file` is an open bootfb cdev fd and `map_len` has been
        // validated to be non-zero and within `info.size <= MAX_SIZE`.
        let map_ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if map_ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file,
            info,
            layout,
            map_ptr: map_ptr as *mut u8,
            map_len,
        })
    }

    pub fn width(&self) -> u32 { self.info.width }
    pub fn height(&self) -> u32 { self.info.height }
    /// Bytes per row. May exceed `width * bytes_per_pixel` if firmware padded
    /// the scanline.
    pub fn stride(&self) -> u32 { self.info.stride }
    pub fn bpp(&self) -> u32 { self.info.bpp }
    pub fn format(&self) -> PixelFormat { self.info.format.into() }
    pub fn pixel_layout(&self) -> PixelLayout { self.layout }
    pub fn source(&self) -> FramebufferSource { self.info.source.into() }
    pub fn info(&self) -> &AtriumBootfbInfo { &self.info }
    pub fn size(&self) -> usize { self.map_len }

    /// Mutable framebuffer slice. Length is `size()`. Writes are
    /// visible to the scanout immediately (no flush).
    pub fn pixels_mut(&mut self) -> &mut [u8] {
        // SAFETY: `map_ptr` is a live `mmap` of `map_len` bytes owned exclusively
        // by `&mut self` for the lifetime of the borrow.
        unsafe { std::slice::from_raw_parts_mut(self.map_ptr, self.map_len) }
    }

    pub fn pixels(&self) -> &[u8] {
        // SAFETY: `map_ptr` is a live `mmap` of `map_len` bytes valid for the
        // lifetime of `&self`.
        unsafe { std::slice::from_raw_parts(self.map_ptr, self.map_len) }
    }

    /// Blit a half-open damage rectangle `[x0, y0, x1, y1)` from a `src_w x src_h`
    /// BGRA8 (`u32`, little-endian `0xAARRGGBB`) source buffer into the mapped
    /// framebuffer, converting pixels into the framebuffer's native format.
    pub fn blit_damage(
        &mut self,
        src_bgra: &[u32],
        src_w: u32,
        src_h: u32,
        damage: [u32; 4],
    ) -> usize {
        let dst_w = self.info.width;
        let dst_h = self.info.height;
        let dst_stride = self.info.stride;
        let layout = self.layout;
        let dst = self.pixels_mut();
        blit_damage_to_slice(
            dst, dst_w, dst_h, dst_stride, layout, src_bgra, src_w, src_h, damage,
        )
    }

    /// Blit a small image, `w` pixels wide, with its corner at `(x, y)` on the screen.
    /// What falls beyond the right and bottom edges is left out.
    pub fn blit_at(&mut self, src_bgra: &[u32], w: u32, (x, y): (u32, u32)) -> usize {
        let (stride, layout) = (self.info.stride, self.layout);
        let (dst_w, dst_h) = (self.info.width.saturating_sub(x), self.info.height.saturating_sub(y));
        let h = u32::try_from(src_bgra.len() / w.max(1) as usize).unwrap_or(u32::MAX);
        let start = y as usize * stride as usize + x as usize * layout.bytes_per_pixel() as usize;
        match self.pixels_mut().get_mut(start..) {
            Some(dst) => blit_damage_to_slice(dst, dst_w, dst_h, stride, layout, src_bgra, w, h, [0, 0, w, h]),
            None => 0,
        }
    }

    /// Blit the full framebuffer extent from a BGRA8 source buffer.
    pub fn blit_full(&mut self, src_bgra: &[u32], src_w: u32, src_h: u32) -> usize {
        let w = self.info.width;
        let h = self.info.height;
        self.blit_damage(src_bgra, src_w, src_h, [0, 0, w, h])
    }
}

impl AsRawFd for BootFb {
    fn as_raw_fd(&self) -> RawFd { self.file.as_raw_fd() }
}

impl Drop for BootFb {
    fn drop(&mut self) {
        if !self.map_ptr.is_null() {
            // SAFETY: `map_ptr` and `map_len` came from a successful `libc::mmap`
            // in `open_path` and are unmapped exactly once on drop.
            unsafe { libc::munmap(self.map_ptr as *mut libc::c_void, self.map_len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px_bgra(r: u8, g: u8, b: u8, a: u8) -> u32 {
        u32::from_le_bytes([b, g, r, a])
    }

    fn base_info(w: u32, h: u32, bpp: u32, mr: u32, mg: u32, mb: u32, mres: u32) -> AtriumBootfbInfo {
        let stride = w * (bpp / 8);
        AtriumBootfbInfo {
            size: u64::from(h) * u64::from(stride),
            width: w,
            height: h,
            stride,
            format: ATRIUM_BOOTFB_FORMAT_UNKNOWN,
            mask_red: mr,
            mask_green: mg,
            mask_blue: mb,
            mask_reserved: mres,
            bpp,
            ..Default::default()
        }
    }

    #[test]
    fn abi_size_and_ioctl_number() {
        assert_eq!(std::mem::size_of::<AtriumBootfbInfo>(), 72);
        assert_eq!(ATRIUM_BOOTFB_IOC_GET_INFO, 0x4048_4140);
    }

    #[test]
    fn classify_all_standard_and_custom_layouts() {
        assert_eq!(
            PixelLayout::from_info(&base_info(640, 480, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000)).unwrap(),
            PixelLayout::Bgra8
        );
        assert_eq!(
            PixelLayout::from_info(&base_info(640, 480, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0)).unwrap(),
            PixelLayout::Bgrx8
        );
        assert_eq!(
            PixelLayout::from_info(&base_info(640, 480, 32, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000, 0xFF00_0000)).unwrap(),
            PixelLayout::Rgba8
        );
        assert_eq!(
            PixelLayout::from_info(&base_info(640, 480, 32, 0x0000_FF00, 0x00FF_0000, 0xFF00_0000, 0x0000_00FF)).unwrap(),
            PixelLayout::Xrgb8
        );
        assert_eq!(
            PixelLayout::from_info(&base_info(640, 480, 24, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0)).unwrap(),
            PixelLayout::Bgr24
        );
        assert_eq!(
            PixelLayout::from_info(&base_info(640, 480, 24, 0x0000_00FF, 0x0000_FF00, 0x00FF_0000, 0)).unwrap(),
            PixelLayout::Rgb24
        );
        assert_eq!(
            PixelLayout::from_info(&base_info(640, 480, 16, 0x0000_F800, 0x0000_07E0, 0x0000_001F, 0)).unwrap(),
            PixelLayout::Rgb565
        );
        // X2R10G10B10 custom mask
        let x2r10 = PixelLayout::from_info(&base_info(
            640, 480, 32, 0x3FF0_0000, 0x000F_FC00, 0x0000_03FF, 0xC000_0000,
        )).unwrap();
        assert!(matches!(x2r10, PixelLayout::Custom(_)));
    }

    #[test]
    fn blit_32bpp_bgra_bgrx_rgba_xrgb() {
        let src = [px_bgra(0x11, 0x22, 0x33, 0x44), px_bgra(0xAA, 0xBB, 0xCC, 0x00)];

        let mut dst = [0u8; 8];
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 1, 8, PixelLayout::Bgra8, &src, 2, 1, [0, 0, 2, 1]), 2);
        assert_eq!(dst, [0x33, 0x22, 0x11, 0x44, 0xCC, 0xBB, 0xAA, 0x00]);

        dst.fill(0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 1, 8, PixelLayout::Bgrx8, &src, 2, 1, [0, 0, 2, 1]), 2);
        assert_eq!(dst, [0x33, 0x22, 0x11, 0xFF, 0xCC, 0xBB, 0xAA, 0xFF]);

        dst.fill(0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 1, 8, PixelLayout::Rgba8, &src, 2, 1, [0, 0, 2, 1]), 2);
        assert_eq!(dst, [0x11, 0x22, 0x33, 0x44, 0xAA, 0xBB, 0xCC, 0x00]);

        dst.fill(0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 1, 8, PixelLayout::Xrgb8, &src, 2, 1, [0, 0, 2, 1]), 2);
        assert_eq!(dst, [0xFF, 0x11, 0x22, 0x33, 0xFF, 0xAA, 0xBB, 0xCC]);
    }

    #[test]
    fn blit_24bpp_bgr_and_rgb() {
        let src = [px_bgra(0x10, 0x20, 0x30, 0xFF), px_bgra(0xD0, 0xE0, 0xF0, 0x80)];

        let mut dst = [0u8; 6];
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 1, 6, PixelLayout::Bgr24, &src, 2, 1, [0, 0, 2, 1]), 2);
        assert_eq!(dst, [0x30, 0x20, 0x10, 0xF0, 0xE0, 0xD0]);

        dst.fill(0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 1, 6, PixelLayout::Rgb24, &src, 2, 1, [0, 0, 2, 1]), 2);
        assert_eq!(dst, [0x10, 0x20, 0x30, 0xD0, 0xE0, 0xF0]);
    }

    #[test]
    fn blit_16bpp_rgb565() {
        let src = [
            px_bgra(0xFF, 0x00, 0x00, 0xFF), // pure red -> 0xF800
            px_bgra(0x00, 0xFF, 0x00, 0xFF), // pure green -> 0x07E0
            px_bgra(0x00, 0x00, 0xFF, 0xFF), // pure blue -> 0x001F
            px_bgra(0xFF, 0xFF, 0xFF, 0xFF), // white -> 0xFFFF
        ];
        let mut dst = [0u8; 8];
        assert_eq!(blit_damage_to_slice(&mut dst, 4, 1, 8, PixelLayout::Rgb565, &src, 4, 1, [0, 0, 4, 1]), 4);
        assert_eq!(u16::from_le_bytes([dst[0], dst[1]]), 0xF800);
        assert_eq!(u16::from_le_bytes([dst[2], dst[3]]), 0x07E0);
        assert_eq!(u16::from_le_bytes([dst[4], dst[5]]), 0x001F);
        assert_eq!(u16::from_le_bytes([dst[6], dst[7]]), 0xFFFF);
    }

    #[test]
    fn blit_custom_x2r10g10b10() {
        let layout = PixelLayout::from_info(&base_info(
            2, 1, 32, 0x3FF0_0000, 0x000F_FC00, 0x0000_03FF, 0xC000_0000,
        )).unwrap();
        let src = [px_bgra(0xFF, 0x00, 0x00, 0xFF), px_bgra(0x00, 0xFF, 0xFF, 0x00)];
        let mut dst = [0u8; 8];
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 1, 8, layout, &src, 2, 1, [0, 0, 2, 1]), 2);
        assert_eq!(u32::from_le_bytes([dst[0], dst[1], dst[2], dst[3]]), 0xFFF0_0000);
        assert_eq!(u32::from_le_bytes([dst[4], dst[5], dst[6], dst[7]]), 0x000F_FFFF);
    }

    #[test]
    fn blit_dirty_rect_and_stride_padding() {
        // 4x3 image with stride = 24 bytes (4*4 = 16 visible bytes + 8 padding bytes per row).
        let mut src = Vec::new();
        for y in 0..3u32 {
            for x in 0..4u32 {
                src.push(px_bgra((x * 10 + 1) as u8, (y * 10 + 2) as u8, 0x77, 0xFF));
            }
        }
        let mut dst = vec![0xEEu8; 3 * 24];
        // Blit only [1..3) x [1..3)
        let n = blit_damage_to_slice(&mut dst, 4, 3, 24, PixelLayout::Rgba8, &src, 4, 3, [1, 1, 3, 3]);
        assert_eq!(n, 4);

        // Row 0 untouched
        assert!(dst[0..24].iter().all(|&b| b == 0xEE));
        // Row 1: col 0 untouched, col 1..3 updated, col 3 and padding untouched
        assert_eq!(&dst[24..28], &[0xEE; 4]);
        assert_eq!(&dst[28..32], &[11, 12, 0x77, 0xFF]);
        assert_eq!(&dst[32..36], &[21, 12, 0x77, 0xFF]);
        assert!(dst[36..48].iter().all(|&b| b == 0xEE));
        // Row 2: col 1..3 updated, padding untouched
        assert_eq!(&dst[48..52], &[0xEE; 4]);
        assert_eq!(&dst[52..56], &[11, 22, 0x77, 0xFF]);
        assert_eq!(&dst[56..60], &[21, 22, 0x77, 0xFF]);
        assert!(dst[60..72].iter().all(|&b| b == 0xEE));
    }

    #[test]
    fn blit_bounds_clamping_never_panics() {
        let src = [px_bgra(1, 2, 3, 4); 4];
        let mut dst = [0xAAu8; 16];

        // Inverted / empty rects
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 2, 8, PixelLayout::Bgra8, &src, 2, 2, [2, 0, 1, 2]), 0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 2, 8, PixelLayout::Bgra8, &src, 2, 2, [0, 2, 2, 1]), 0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 2, 8, PixelLayout::Bgra8, &src, 2, 2, [5, 5, 10, 10]), 0);
        assert!(dst.iter().all(|&b| b == 0xAA));

        // Oversized rect clamps cleanly to 2x2
        assert_eq!(
            blit_damage_to_slice(&mut dst, 2, 2, 8, PixelLayout::Bgra8, &src, 2, 2, [0, 0, u32::MAX, u32::MAX]),
            4
        );
        assert_eq!(&dst[0..4], &[3, 2, 1, 4]);

        // Zero dims / truncated buffers never panic
        assert_eq!(blit_damage_to_slice(&mut [], 2, 2, 8, PixelLayout::Bgra8, &src, 2, 2, [0, 0, 2, 2]), 0);
        assert_eq!(blit_damage_to_slice(&mut dst, 0, 2, 8, PixelLayout::Bgra8, &src, 2, 2, [0, 0, 2, 2]), 0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 2, 0, PixelLayout::Bgra8, &src, 2, 2, [0, 0, 2, 2]), 0);
        assert_eq!(blit_damage_to_slice(&mut dst, 2, 2, 8, PixelLayout::Bgra8, &[], 2, 2, [0, 0, 2, 2]), 0);
    }

    #[test]
    fn validate_info_rejects_malformed_geometry() {
        // Zero width / height
        let mut bad = base_info(0, 480, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000);
        assert!(validate_info(&bad).is_err());

        bad = base_info(640, 0, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000);
        assert!(validate_info(&bad).is_err());

        // Dimension exceeds MAX_DIM
        bad = base_info(MAX_DIM + 1, 100, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000);
        assert!(validate_info(&bad).is_err());

        // Unsupported bpp (8-bit indexed)
        bad = base_info(640, 480, 8, 0xE0, 0x1C, 0x03, 0);
        assert!(validate_info(&bad).is_err());

        // Stride smaller than width * bytes_per_pixel
        bad = base_info(640, 480, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000);
        bad.stride = 640 * 4 - 4;
        assert!(validate_info(&bad).is_err());

        // Size smaller than height * stride
        bad = base_info(640, 480, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000);
        bad.size -= 1;
        assert!(validate_info(&bad).is_err());

        // Size exceeds MAX_SIZE
        bad = base_info(640, 480, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000);
        bad.size = MAX_SIZE + 1;
        assert!(validate_info(&bad).is_err());

        // Overlapping masks
        bad = base_info(640, 480, 32, 0x00FF_0000, 0x00FF_0000, 0x0000_00FF, 0);
        assert!(validate_info(&bad).is_err());

        // Discontiguous mask
        bad = base_info(640, 480, 32, 0x00F0_0F00, 0x0000_00F0, 0x0000_000F, 0);
        assert!(validate_info(&bad).is_err());

        // Mask exceeding 16bpp range
        bad = base_info(640, 480, 16, 0x00FF_0000, 0x0000_07E0, 0x0000_001F, 0);
        assert!(validate_info(&bad).is_err());

        // Valid info passes
        let good = base_info(1920, 1080, 32, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000);
        let (layout, len) = validate_info(&good).unwrap();
        assert_eq!(layout, PixelLayout::Bgra8);
        assert_eq!(len, 1920 * 1080 * 4);
    }

    #[test]
    fn parse_contiguous_mask_full_u32_does_not_overflow() {
        assert_eq!(
            parse_contiguous_mask(u32::MAX),
            Some(ChannelMask { shift: 0, bits: 32 })
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_parse_contiguous_mask_and_pack_channel() {
        let mask: u32 = kani::any();
        match parse_contiguous_mask(mask) {
            None => {
                if mask != 0 {
                    let s = mask >> mask.trailing_zeros();
                    assert!(s.checked_shr(s.trailing_ones()).unwrap_or(0) != 0);
                }
            }
            Some(cm) => {
                assert!(cm.bits >= 1 && cm.bits <= 32);
                assert!(cm.shift < 32);
                assert!(u32::from(cm.shift) + u32::from(cm.bits) <= 32);
                let recon = (((1u64 << cm.bits) - 1) << cm.shift) as u32;
                assert_eq!(recon, mask);
            }
        }
        let val: u8 = kani::any();
        let shift: u8 = kani::any();
        let bits: u8 = kani::any();
        let packed = pack_channel(val, ChannelMask { shift, bits });
        if bits == 0 || shift >= 32 {
            assert_eq!(packed, 0);
        }
    }

    #[kani::proof]
    fn prove_geometry_map_len_bounds() {
        let mut info = AtriumBootfbInfo::default();
        info.width = kani::any();
        info.height = kani::any();
        info.stride = kani::any();
        info.size = kani::any();
        let bpp_kind: u8 = kani::any();
        let bpp = match bpp_kind % 3 {
            0 => 2,
            1 => 3,
            _ => 4,
        };
        if let Ok(len) = geometry_map_len_pure(&info, bpp) {
            assert!(info.width >= 1 && info.width <= MAX_DIM);
            assert!(info.height >= 1 && info.height <= MAX_DIM);
            assert!(u64::from(info.stride) >= u64::from(info.width) * u64::from(bpp));
            assert!(u64::from(info.height) * u64::from(info.stride) <= info.size);
            assert!(info.size <= MAX_SIZE);
            assert_eq!(len as u64, info.size);
        }
    }

    #[kani::proof]
    fn prove_layout_from_info_formats() {
        let mut info = AtriumBootfbInfo::default();
        info.bpp = kani::any();
        info.format = kani::any();
        info.mask_red = kani::any();
        info.mask_green = kani::any();
        info.mask_blue = kani::any();
        if let Ok(layout) = layout_from_info_pure(&info) {
            let bpp = layout.bytes_per_pixel();
            assert!(bpp == 2 || bpp == 3 || bpp == 4);
        }
    }

    #[kani::proof]
    fn prove_clip_damage_rect_bounds_safe() {
        let dst_w: u32 = kani::any();
        let dst_h: u32 = kani::any();
        let dst_stride: u32 = kani::any();
        let src_len: usize = kani::any();
        let src_w: u32 = kani::any();
        let src_h: u32 = kani::any();
        kani::assume(src_w <= 64 && dst_stride <= 256);
        let bpp_kind: u8 = kani::any();
        let bpp = match bpp_kind & 3 {
            0 => 2,
            1 => 3,
            _ => 4,
        };
        let damage: [u32; 4] = kani::any();
        if let Some(c) = clip_damage_rect(dst_w, dst_h, dst_stride, bpp, src_len, src_w, src_h, damage) {
            assert!(c.row_px >= 1);
            assert_eq!(c.row_bytes, c.row_px * bpp);
            assert_eq!(c.x0_bytes, c.x0 * bpp);
            assert!(c.y0 < c.y1);
            assert!(c.x0 + c.row_px <= dst_w as usize);
            assert!(c.x0 + c.row_px <= src_w as usize);
            assert!(c.y1 <= dst_h as usize);
            assert!(c.y1 <= src_h as usize);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_blit_damage_to_slice_bounds_safe() {
        let mut dst: [u8; 8] = [0; 8];
        let src: [u32; 2] = kani::any();
        let damage: [u32; 4] = kani::any();
        let written = blit_damage_to_slice(
            &mut dst, 2, 1, 8, PixelLayout::Bgra8, &src, 2, 1, damage,
        );
        assert!(written <= 2);
    }
}
