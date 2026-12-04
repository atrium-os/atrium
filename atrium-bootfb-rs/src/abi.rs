//! FFI types + ioctl numbers mirroring `atrium-kmod/bootfb/atrium_bootfb.h`.

pub const ATRIUM_BOOTFB_FORMAT_UNKNOWN: u32 = 0;
pub const ATRIUM_BOOTFB_FORMAT_BGRA8:   u32 = 1;
pub const ATRIUM_BOOTFB_FORMAT_RGBA8:   u32 = 2;
pub const ATRIUM_BOOTFB_FORMAT_XRGB8:   u32 = 3;
pub const ATRIUM_BOOTFB_FORMAT_BGR24:   u32 = 4;
pub const ATRIUM_BOOTFB_FORMAT_RGB24:   u32 = 5;
pub const ATRIUM_BOOTFB_FORMAT_RGB565:  u32 = 6;

pub const ATRIUM_BOOTFB_SOURCE_UNKNOWN:  u32 = 0;
pub const ATRIUM_BOOTFB_SOURCE_EFIFB:    u32 = 1;
pub const ATRIUM_BOOTFB_SOURCE_VBEFB:    u32 = 2;
pub const ATRIUM_BOOTFB_SOURCE_SIMPLEFB: u32 = 3;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AtriumBootfbInfo {
    pub size:           u64,
    pub width:          u32,
    pub height:         u32,
    pub stride:         u32,
    pub format:         u32,
    pub mask_red:       u32,
    pub mask_green:     u32,
    pub mask_blue:      u32,
    pub mask_reserved:  u32,
    pub bpp:            u32,
    pub source:         u32,
    pub shift_red:      u8,
    pub shift_green:    u8,
    pub shift_blue:     u8,
    pub shift_reserved: u8,
    pub bits_red:       u8,
    pub bits_green:     u8,
    pub bits_blue:      u8,
    pub bits_reserved:  u8,
    pub reserved:       [u32; 4],
}

const _: () = assert!(std::mem::size_of::<AtriumBootfbInfo>() == 72);

// `_IOR('A', 0x40, struct atrium_bootfb_info)` per FreeBSD's
// `_IOC(IOC_OUT, g, n, len)` = 0x40000000 | (len << 16) | (g << 8) | n.
// sizeof(AtriumBootfbInfo) = 72 bytes (8 + 4*10 + 8*1 + 4*4, all 8-aligned).
//   IOC_OUT   = 0x40000000
//   len(72)   = 0x00480000
//   'A' << 8  = 0x00004100
//   0x40      = 0x00000040
// = 0x40484140
pub const ATRIUM_BOOTFB_IOC_GET_INFO: libc::c_ulong = 0x40484140;
