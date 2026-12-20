/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fw.rs — parse the headers of AMD GPU firmware files (gc_12_0_1_*.bin,
 * psp_14_0_3_*.bin, smu_14_0_3.bin, sdma_7_0_1.bin, dcn_4_0_1_dmcub.bin, and
 * the RDNA2 APU's gc_10_3_6_*.bin, sdma_5_2_6.bin, psp_13_0_5_toc.bin) for
 * real-silicon bring-up. This is container format only, shared by every
 * generation module; which header version a block accepts is the caller's
 * choice of type (an RDNA4 caller never asks for a v1.0 CP header).
 *
 * Only the container format is read: the headers say where the microcode and
 * data regions start and how big they are. The microcode itself is opaque and
 * is handed to the PSP / engine as-is. Nothing here looks inside it (the
 * firmware licence forbids disassembly; memory amdgpu-firmware-license).
 *
 * The layouts are the documented on-disk structs (Linux's MIT-licensed
 * amdgpu_ucode.h describes the same files); every field is little-endian.
 *
 * The file came from disk via firmware(9), so it is trusted only as far as
 * its signature check on the PSP goes. Every offset and size here is checked
 * against the file before a region is handed out, so a corrupt or truncated
 * file gives an error, never an out-of-bounds slice. Pure, no_std, no unsafe:
 * host-tested by atrium-gpu-amd/rs-host-tests.
 */

/// Why a firmware file was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FwError {
    /// Shorter than the header it claims to have.
    Truncated,
    /// `size_bytes` in the header is not the file's length.
    SizeMismatch,
    /// A region (offset, size) lies outside the file or overflows.
    RegionOutOfBounds,
    /// Header version this parser does not know.
    UnknownVersion { major: u16, minor: u16 },
    /// Too many PSP sub-binaries for the table we read.
    TooManyBins,
}

#[inline]
fn le16(b: &[u8], off: usize) -> Result<u16, FwError> {
    let end = off.checked_add(2).ok_or(FwError::Truncated)?;
    let s = b.get(off..end).ok_or(FwError::Truncated)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn le32(b: &[u8], off: usize) -> Result<u32, FwError> {
    let end = off.checked_add(4).ok_or(FwError::Truncated)?;
    let s = b.get(off..end).ok_or(FwError::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// A byte range inside a firmware file, checked to lie within it.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub offset: u32,
    pub size: u32,
}

impl Region {
    /// Validates that `[offset, offset + size)` lies within `file_len`.
    pub fn checked(file_len: usize, offset: u32, size: u32) -> Result<Region, FwError> {
        let end = (offset as u64) + (size as u64);
        if end > file_len as u64 {
            return Err(FwError::RegionOutOfBounds);
        }
        Ok(Region { offset, size })
    }

    /// The region's bytes, or `None` if `[offset, offset + size)` overflows or exceeds `file`.
    pub fn bytes<'a>(&self, file: &'a [u8]) -> Option<&'a [u8]> {
        let start = self.offset as usize;
        let end = start.checked_add(self.size as usize)?;
        file.get(start..end)
    }
}

/// The 32-byte header every amdgpu firmware file starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonHeader {
    pub size_bytes: u32,
    pub header_size_bytes: u32,
    pub header_version_major: u16,
    pub header_version_minor: u16,
    pub ip_version_major: u16,
    pub ip_version_minor: u16,
    pub ucode_version: u32,
    pub ucode_size_bytes: u32,
    pub ucode_array_offset_bytes: u32,
    pub crc32: u32,
}

pub const COMMON_HEADER_LEN: usize = 32;

impl CommonHeader {
    pub fn parse(file: &[u8]) -> Result<CommonHeader, FwError> {
        if file.len() < COMMON_HEADER_LEN {
            return Err(FwError::Truncated);
        }
        let h = CommonHeader {
            size_bytes: le32(file, 0)?,
            header_size_bytes: le32(file, 4)?,
            header_version_major: le16(file, 8)?,
            header_version_minor: le16(file, 10)?,
            ip_version_major: le16(file, 12)?,
            ip_version_minor: le16(file, 14)?,
            ucode_version: le32(file, 16)?,
            ucode_size_bytes: le32(file, 20)?,
            ucode_array_offset_bytes: le32(file, 24)?,
            crc32: le32(file, 28)?,
        };
        if h.size_bytes as usize != file.len() {
            return Err(FwError::SizeMismatch);
        }
        if (h.header_size_bytes as usize) < COMMON_HEADER_LEN
            || h.header_size_bytes as usize > file.len()
        {
            return Err(FwError::Truncated);
        }
        Ok(h)
    }

    /// The main microcode array the common header names.
    pub fn ucode(&self, file: &[u8]) -> Result<Region, FwError> {
        Region::checked(file.len(), self.ucode_array_offset_bytes, self.ucode_size_bytes)
    }

    fn version(&self) -> (u16, u16) {
        (self.header_version_major, self.header_version_minor)
    }
}

/// RS64 CP microcode (PFP, ME, MEC on GFX11/12): `gfx_firmware_header_v2_0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rs64Fw {
    pub common: CommonHeader,
    pub feature_version: u32,
    pub ucode: Region,
    pub data: Region,
    pub ucode_start_addr: u64,
}

impl Rs64Fw {
    pub fn parse(file: &[u8]) -> Result<Rs64Fw, FwError> {
        let common = CommonHeader::parse(file)?;
        if common.version().0 != 2 {
            let (major, minor) = common.version();
            return Err(FwError::UnknownVersion { major, minor });
        }
        let b = COMMON_HEADER_LEN;
        need_header(&common, b + 28)?;
        Ok(Rs64Fw {
            common,
            feature_version: le32(file, b)?,
            ucode: Region::checked(file.len(), le32(file, b + 8)?, le32(file, b + 4)?)?,
            data: Region::checked(file.len(), le32(file, b + 16)?, le32(file, b + 12)?)?,
            ucode_start_addr: (le32(file, b + 20)? as u64) | ((le32(file, b + 24)? as u64) << 32),
        })
    }
}

/// MES scheduler firmware: `mes_firmware_header_v1_0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MesFw {
    pub common: CommonHeader,
    pub ucode_version: u32,
    pub ucode: Region,
    pub data_version: u32,
    pub data: Region,
    pub ucode_start_addr: u64,
    pub data_start_addr: u64,
}

impl MesFw {
    pub fn parse(file: &[u8]) -> Result<MesFw, FwError> {
        let common = CommonHeader::parse(file)?;
        if common.version().0 != 1 {
            let (major, minor) = common.version();
            return Err(FwError::UnknownVersion { major, minor });
        }
        let b = COMMON_HEADER_LEN;
        need_header(&common, b + 40)?;
        Ok(MesFw {
            common,
            ucode_version: le32(file, b)?,
            ucode: Region::checked(file.len(), le32(file, b + 8)?, le32(file, b + 4)?)?,
            data_version: le32(file, b + 12)?,
            data: Region::checked(file.len(), le32(file, b + 20)?, le32(file, b + 16)?)?,
            ucode_start_addr: (le32(file, b + 24)? as u64) | ((le32(file, b + 28)? as u64) << 32),
            data_start_addr: (le32(file, b + 32)? as u64) | ((le32(file, b + 36)? as u64) << 32),
        })
    }
}

/// IMU firmware (GFX11/12 power-up microcontroller): `imu_firmware_header_v1_0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImuFw {
    pub common: CommonHeader,
    pub iram: Region,
    pub dram: Region,
}

impl ImuFw {
    pub fn parse(file: &[u8]) -> Result<ImuFw, FwError> {
        let common = CommonHeader::parse(file)?;
        if common.version().0 != 1 {
            let (major, minor) = common.version();
            return Err(FwError::UnknownVersion { major, minor });
        }
        let b = COMMON_HEADER_LEN;
        need_header(&common, b + 16)?;
        // IRAM follows the ucode array start; DRAM follows IRAM. The header
        // gives sizes only for v1.0, with the offsets relative to the array.
        let base = common.ucode_array_offset_bytes;
        let iram_size = le32(file, b)?;
        let dram_size = le32(file, b + 8)?;
        let iram = Region::checked(file.len(), base, iram_size)?;
        let dram_off = base.checked_add(iram_size).ok_or(FwError::RegionOutOfBounds)?;
        let dram = Region::checked(file.len(), dram_off, dram_size)?;
        Ok(ImuFw { common, iram, dram })
    }
}

/// SDMA firmware on SDMA 6/7: `sdma_firmware_header_v3_0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdmaFw {
    pub common: CommonHeader,
    pub feature_version: u32,
    pub ucode: Region,
}

impl SdmaFw {
    pub fn parse(file: &[u8]) -> Result<SdmaFw, FwError> {
        let common = CommonHeader::parse(file)?;
        if common.version().0 != 3 {
            let (major, minor) = common.version();
            return Err(FwError::UnknownVersion { major, minor });
        }
        let b = COMMON_HEADER_LEN;
        need_header(&common, b + 12)?;
        Ok(SdmaFw {
            common,
            feature_version: le32(file, b)?,
            ucode: Region::checked(file.len(), le32(file, b + 4)?, le32(file, b + 8)?)?,
        })
    }
}

/// A jump table inside a v1.0 microcode array: `jt_offset` and `jt_size`
/// count dwords from the array's start. It must lie inside the array.
fn jump_table(ucode: Region, jt_offset_dw: u32, jt_size_dw: u32) -> Result<Region, FwError> {
    let off = jt_offset_dw.checked_mul(4).ok_or(FwError::RegionOutOfBounds)?;
    let size = jt_size_dw.checked_mul(4).ok_or(FwError::RegionOutOfBounds)?;
    let end = off.checked_add(size).ok_or(FwError::RegionOutOfBounds)?;
    if end > ucode.size {
        return Err(FwError::RegionOutOfBounds);
    }
    Ok(Region { offset: ucode.offset + off, size })
}

/// CP microcode on GFX9/10 (CE, PFP, ME, MEC, MEC2): `gfx_firmware_header_v1_0`.
/// The whole array is the microcode; MEC's jump table sits inside it and the
/// PSP loads it as its own image (`jt`), with the rest as `ucode_without_jt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GfxV1Fw {
    pub common: CommonHeader,
    pub feature_version: u32,
    pub ucode: Region,
    pub jt: Region,
}

impl GfxV1Fw {
    pub fn parse(file: &[u8]) -> Result<GfxV1Fw, FwError> {
        let common = CommonHeader::parse(file)?;
        if common.version().0 != 1 {
            let (major, minor) = common.version();
            return Err(FwError::UnknownVersion { major, minor });
        }
        let b = COMMON_HEADER_LEN;
        need_header(&common, b + 12)?;
        let ucode = common.ucode(file)?;
        let jt = jump_table(ucode, le32(file, b + 4)?, le32(file, b + 8)?)?;
        Ok(GfxV1Fw { common, feature_version: le32(file, b)?, ucode, jt })
    }

    /// The array minus its jump table: what the PSP loads as MEC microcode
    /// when the jump table is loaded separately. Only defined when the jump
    /// table ends the array (as in every gfx10 file); otherwise refused.
    pub fn ucode_without_jt(&self) -> Result<Region, FwError> {
        if self.jt.offset + self.jt.size != self.ucode.offset + self.ucode.size {
            return Err(FwError::RegionOutOfBounds);
        }
        Ok(Region { offset: self.ucode.offset, size: self.ucode.size - self.jt.size })
    }
}

/// SDMA firmware on SDMA 4/5: `sdma_firmware_header_v1_0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdmaV1Fw {
    pub common: CommonHeader,
    pub feature_version: u32,
    pub ucode_change_version: u32,
    pub ucode: Region,
    pub jt: Region,
}

impl SdmaV1Fw {
    pub fn parse(file: &[u8]) -> Result<SdmaV1Fw, FwError> {
        let common = CommonHeader::parse(file)?;
        if common.version().0 != 1 {
            let (major, minor) = common.version();
            return Err(FwError::UnknownVersion { major, minor });
        }
        let b = COMMON_HEADER_LEN;
        need_header(&common, b + 16)?;
        let ucode = common.ucode(file)?;
        let jt = jump_table(ucode, le32(file, b + 8)?, le32(file, b + 12)?)?;
        Ok(SdmaV1Fw {
            common,
            feature_version: le32(file, b)?,
            ucode_change_version: le32(file, b + 4)?,
            ucode,
            jt,
        })
    }
}

/// The PSP table of contents on APUs (`psp_firmware_header_v1_x`): the image
/// is the common header's array; the first descriptor's version is the TOC's
/// feature version. Later v1.x descriptors are not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PspTocV1 {
    pub common: CommonHeader,
    pub feature_version: u32,
    pub image: Region,
}

impl PspTocV1 {
    pub fn parse(file: &[u8]) -> Result<PspTocV1, FwError> {
        let common = CommonHeader::parse(file)?;
        if common.version().0 != 1 {
            let (major, minor) = common.version();
            return Err(FwError::UnknownVersion { major, minor });
        }
        need_header(&common, COMMON_HEADER_LEN + 12)?;
        Ok(PspTocV1 {
            common,
            feature_version: le32(file, COMMON_HEADER_LEN)?,
            image: common.ucode(file)?,
        })
    }
}

/// RLC firmware, `rlc_firmware_header_v2_0` to `_v2_5`. Each minor version
/// appends regions; a region of size 0 is absent. The main array (the common
/// header's) is RLC_G.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RlcFw {
    pub minor: u16,
    pub rlc_g: Region,
    /// v2.1: save/restore lists.
    pub srl_cntl: Region,
    pub srl_gpm: Region,
    pub srl_srm: Region,
    /// v2.2+: RLC IRAM / DRAM boot images.
    pub iram: Region,
    pub dram: Region,
    /// v2.3/v2.4: RLC-P and RLC-V.
    pub rlcp: Region,
    pub rlcv: Region,
    /// v2.4: tap delays (global, SE0..SE3).
    pub tap: [Region; 5],
    /// v2.5: second RLC core's IRAM / DRAM.
    pub iram_1: Region,
    pub dram_1: Region,
}

impl Default for Region {
    fn default() -> Region {
        Region { offset: 0, size: 0 }
    }
}

impl RlcFw {
    pub fn parse(file: &[u8]) -> Result<RlcFw, FwError> {
        let common = CommonHeader::parse(file)?;
        let (major, minor) = common.version();
        if major != 2 || minor > 5 {
            return Err(FwError::UnknownVersion { major, minor });
        }
        // Fixed part sizes: v2.0 = 32 + 18 dwords; v2.1 adds 13; v2.2 adds
        // 4; v2.3 adds 8 to v2.2; v2.4 adds 10 to v2.3; v2.5 adds 4 to v2.2.
        const V20: usize = COMMON_HEADER_LEN + 18 * 4;
        const V21: usize = V20 + 13 * 4;
        const V22: usize = V21 + 4 * 4;
        const V23: usize = V22 + 8 * 4;
        let need = match minor {
            0 => V20,
            1 => V21,
            2 => V22,
            3 => V23,
            4 => V23 + 10 * 4,
            _ => V22 + 4 * 4,
        };
        need_header(&common, need)?;
        // (size, offset) pair at `at`, offsets from the start of the file.
        let reg = |at: usize| -> Result<Region, FwError> {
            Region::checked(file.len(), le32(file, at + 4)?, le32(file, at)?)
        };
        let mut r = RlcFw { minor, rlc_g: common.ucode(file)?, ..RlcFw::default() };
        if minor >= 1 {
            r.srl_cntl = reg(V20 + 12)?;
            r.srl_gpm = reg(V20 + 28)?;
            r.srl_srm = reg(V20 + 44)?;
        }
        if minor >= 2 {
            r.iram = reg(V21)?;
            r.dram = reg(V21 + 8)?;
        }
        if minor == 3 || minor == 4 {
            r.rlcp = reg(V22 + 8)?;
            r.rlcv = reg(V22 + 24)?;
        }
        if minor == 4 {
            for (i, t) in r.tap.iter_mut().enumerate() {
                *t = reg(V23 + 8 * i)?;
            }
        }
        if minor == 5 {
            r.iram_1 = reg(V22)?;
            r.dram_1 = reg(V22 + 8)?;
        }
        Ok(r)
    }
}

/// SMU firmware (`smc_firmware_header_v1_0` / `_v2_x`): the main array is
/// the PMFW image the PSP loads; anything after it (soft pptables) is not
/// sent on SMU 14 (the PMFW carries its own table).
pub fn smu_image(file: &[u8]) -> Result<Region, FwError> {
    let common = CommonHeader::parse(file)?;
    let (major, minor) = common.version();
    if major != 1 && major != 2 {
        return Err(FwError::UnknownVersion { major, minor });
    }
    common.ucode(file)
}

/// One sub-binary of a PSP v2 file (SOS, sys driver, KDB, SPL, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PspBin {
    pub fw_type: u32,
    pub fw_version: u32,
    pub region: Region,
}

pub const PSP_MAX_BINS: usize = 16;

/// PSP bootloader/SOS file (`psp_firmware_header_v2_0` / `_v2_1`): a table
/// of typed sub-binaries the driver hands to the PSP bootloader one by one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PspFw {
    pub common: CommonHeader,
    /// v2.1 only: index of the auxiliary binary, if any.
    pub aux_index: Option<u32>,
    pub count: usize,
    pub bins: [PspBin; PSP_MAX_BINS],
}

impl PspFw {
    pub fn parse(file: &[u8]) -> Result<PspFw, FwError> {
        let common = CommonHeader::parse(file)?;
        let (major, minor) = common.version();
        let b = COMMON_HEADER_LEN;
        let (count, aux_index, table) = match (major, minor) {
            (2, 0) => (le32(file, b)?, None, b + 4),
            (2, 1) => (le32(file, b)?, Some(le32(file, b + 4)?), b + 8),
            _ => return Err(FwError::UnknownVersion { major, minor }),
        };
        let count = count as usize;
        if count > PSP_MAX_BINS {
            return Err(FwError::TooManyBins);
        }
        // The descriptor table is a flexible array: header_size_bytes covers
        // only the fixed part (36 bytes for v2.0 on psp_14_0_3_sos.bin), so
        // the table is checked against the file, not the header size.
        if table + count * 16 > file.len() {
            return Err(FwError::Truncated);
        }
        let empty = PspBin { fw_type: 0, fw_version: 0, region: Region { offset: 0, size: 0 } };
        let mut bins = [empty; PSP_MAX_BINS];
        for (i, slot) in bins.iter_mut().enumerate().take(count) {
            let e = table + i * 16;
            // Sub-binary offsets are relative to the ucode array.
            let off = common
                .ucode_array_offset_bytes
                .checked_add(le32(file, e + 8)?)
                .ok_or(FwError::RegionOutOfBounds)?;
            *slot = PspBin {
                fw_type: le32(file, e)?,
                fw_version: le32(file, e + 4)?,
                region: Region::checked(file.len(), off, le32(file, e + 12)?)?,
            };
        }
        if let Some(a) = aux_index {
            if a as usize >= count && a != u32::MAX {
                return Err(FwError::RegionOutOfBounds);
            }
        }
        Ok(PspFw { common, aux_index, count, bins })
    }

    pub fn bins(&self) -> &[PspBin] {
        &self.bins[..self.count]
    }
}

fn need_header(common: &CommonHeader, len: usize) -> Result<(), FwError> {
    if (common.header_size_bytes as usize) < len || (common.size_bytes as usize) < len {
        return Err(FwError::Truncated);
    }
    Ok(())
}

/// One image the PSP loads with `LOAD_IP_FW`: its `psp_gfx_fw_type` and where
/// it sits in the file. C layout: `struct rdna2_ip_image` (rdna2/rdna2.h).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IpImage {
    pub fw_type: u32,
    pub region: Region,
}

/// Which RDNA2 (GC 10.3) firmware file a plan is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gfx10File {
    Sdma0,
    Ce,
    Pfp,
    Me,
    Mec,
    Mec2,
    Rlc,
}

/// Most images one GC 10.3 file yields (the RLC file: three lists, IRAM,
/// DRAM, RLC_G).
pub const GFX10_MAX_IMAGES: usize = 6;

/// The `LOAD_IP_FW` images of one GC 10.3 file, in the order amdgpu loads
/// them (amdgpu_ucode.h `AMDGPU_UCODE_ID` order), for a PSP with RLC
/// autoload: the MEC jump tables are not loaded separately and the MEC image
/// stops where its jump table starts. Empty regions are left out. Returns how
/// many of `out` were filled.
pub fn gfx10_plan(kind: Gfx10File, file: &[u8], out: &mut [IpImage; GFX10_MAX_IMAGES]) -> Result<usize, FwError> {
    // psp_gfx_if.h `enum psp_gfx_fw_type`.
    const CP_ME: u32 = 1;
    const CP_PFP: u32 = 2;
    const CP_CE: u32 = 3;
    const CP_MEC: u32 = 4;
    const RLC_G: u32 = 8;
    const SDMA0: u32 = 9;
    const RLC_GPM_MEM: u32 = 20;
    const RLC_SRM_MEM: u32 = 21;
    const RLC_SRM_CNTL: u32 = 22;
    const RLC_IRAM: u32 = 26;
    const RLC_DRAM_BOOT: u32 = 48;

    let mut n = 0;
    let mut push = |fw_type: u32, region: Region| {
        if region.size != 0 && n < GFX10_MAX_IMAGES {
            out[n] = IpImage { fw_type, region };
            n += 1;
        }
    };
    match kind {
        Gfx10File::Sdma0 => push(SDMA0, SdmaV1Fw::parse(file)?.ucode),
        Gfx10File::Ce => push(CP_CE, GfxV1Fw::parse(file)?.ucode),
        Gfx10File::Pfp => push(CP_PFP, GfxV1Fw::parse(file)?.ucode),
        Gfx10File::Me => push(CP_ME, GfxV1Fw::parse(file)?.ucode),
        Gfx10File::Mec | Gfx10File::Mec2 => push(CP_MEC, GfxV1Fw::parse(file)?.ucode_without_jt()?),
        Gfx10File::Rlc => {
            let r = RlcFw::parse(file)?;
            push(RLC_SRM_CNTL, r.srl_cntl);
            push(RLC_GPM_MEM, r.srl_gpm);
            push(RLC_SRM_MEM, r.srl_srm);
            push(RLC_IRAM, r.iram);
            push(RLC_DRAM_BOOT, r.dram);
            push(RLC_G, r.rlc_g);
        }
    }
    Ok(n)
}
