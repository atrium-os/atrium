//! Tier-N-only FreeBSD `kexec_load(2)` staging, clean-room ELF64 kernel
//! segment parser, and `vm.phys_segs` range validator.
//!
//! ABI constants match `freebsd-src/usr/src/sys`:
//! - `SYS_kexec_load` = `599` (`sys/sys/syscall.h`)
//! - `SYS_reboot` = `55` (`sys/sys/syscall.h`)
//! - `RB_KEXEC` = `0x1000000` (`sys/sys/reboot.h`)
//! - `KEXEC_SEGMENT_MAX` = `16` (`sys/sys/kexec.h`)
//! - `struct kexec_segment` (`sys/sys/kexec.h`)

#[cfg(target_os = "freebsd")]
use std::ffi::CString;
use std::fs;
use std::io;
use std::mem::{align_of, size_of};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::kexec_stub::{
    build_freebsd_arm64_kexec_plan, is_freebsd_arm64_kva_elf, Arm64KexecBufferSegment,
    FreeBsdArm64BootParams,
};
use crate::sig::{read_file_bounded, SigVerifyError};

#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;

/// FreeBSD syscall number for `kexec_load(2)` (`sys/sys/syscall.h`).
pub const SYS_KEXEC_LOAD: libc::c_int = 599;
/// FreeBSD syscall number for `reboot(2)` (`sys/sys/syscall.h`).
pub const SYS_REBOOT: libc::c_int = 55;
/// FreeBSD `reboot(2)` flag to execute staged `kexec_load` image (`sys/sys/reboot.h`).
pub const RB_KEXEC: libc::c_int = 0x100_0000;
/// Maximum segments accepted by `kern_kexec_load` (`sys/sys/kexec.h`).
pub const KEXEC_SEGMENT_MAX: usize = 16;
/// Maximum ELF64 program headers scanned when looking for `PT_LOAD` segments.
pub const KEXEC_MAX_PHDRS: usize = 64;
/// FreeBSD `arm64` and `amd64` base page size (`PAGE_SIZE = 4096`).
pub const KEXEC_PAGE_SIZE: u64 = 4096;
/// Maximum bounded kernel ELF64 size accepted for `kexec` (`64 MiB`).
pub const MAX_KEXEC_ELF_BYTES: usize = 64 * 1024 * 1024;
/// Maximum bounded total physical memory footprint across segments (`128 MiB`).
pub const MAX_KEXEC_TOTAL_MEM_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum bounded `vm.phys_segs` sysctl output size (`64 KiB`).
pub const MAX_PHYS_SEGS_SYSCTL_BYTES: usize = 64 * 1024;
/// Maximum number of `vm.phys_segs` intervals parsed.
pub const MAX_PHYS_SEGS_COUNT: usize = 256;

const ELF_EHDR_SIZE: usize = 64;
const ELF_PHDR_SIZE: usize = 56;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT_BYTE: u8 = 1;
const EV_CURRENT_WORD: u32 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const PT_LOAD: u32 = 1;

/// FreeBSD `struct kexec_segment` (`sys/sys/kexec.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KexecSegment {
    pub buf: *const libc::c_void,
    pub bufsz: libc::size_t,
    pub mem: u64,
    pub memsz: libc::size_t,
}

const _: () = {
    #[cfg(target_pointer_width = "64")]
    {
        assert!(size_of::<KexecSegment>() == 32);
        assert!(align_of::<KexecSegment>() == 8);
    }
};

/// Security tier determining whether `kexec` is allowed or cold reboot is mandatory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecurityTier {
    TierT,
    TierM,
    TierN,
}

impl SecurityTier {
    pub fn is_tier_n(self) -> bool {
        matches!(self, Self::TierN)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TierT => "T",
            Self::TierM => "M",
            Self::TierN => "N",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysMemRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedKexecSegment {
    pub file_offset: usize,
    pub bufsz: usize,
    pub mem_paddr: u64,
    pub memsz: usize,
    pub vaddr: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedKexecImage {
    pub machine: u16,
    pub entry_paddr: u64,
    pub segments: Vec<ParsedKexecSegment>,
    pub total_filesz: usize,
    pub total_memsz: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KexecOutcome {
    pub action: String,
    pub entry_paddr: u64,
    pub segment_count: usize,
    pub segments: Vec<ParsedKexecSegment>,
    #[serde(default)]
    pub staged: bool,
    pub dry_run: bool,
    pub executed: bool,
}

#[derive(Debug, Error)]
pub enum KexecError {
    #[error("kexec refused on TPM-enabled system (cold reboot required): {0}")]
    RefusedTpmRequiresColdReboot(String),
    #[error("kexec refused when Tessera FDE is active (cold reboot required): {0}")]
    RefusedFdeRequiresColdReboot(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("bounded read failed: {0}")]
    Sig(#[from] SigVerifyError),
    #[error("invalid kernel ELF64 for kexec: {0}")]
    InvalidElf(String),
    #[error("invalid vm.phys_segs data: {0}")]
    InvalidPhysSegs(String),
    #[error("kexec segment validation failed: {0}")]
    SegmentValidation(String),
    #[error("kexec syscall failed: {0}")]
    SyscallFailed(String),
    #[error("kexec_load(2) is only supported on FreeBSD: {0}")]
    UnsupportedPlatform(String),
}

fn read_le_u16(buf: &[u8], off: usize, field: &str) -> Result<u16, KexecError> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| KexecError::InvalidElf(format!("offset overflow reading {field}")))?;
    let slice = buf
        .get(off..end)
        .ok_or_else(|| KexecError::InvalidElf(format!("truncated ELF header reading {field}")))?;
    let arr: [u8; 2] = slice
        .try_into()
        .map_err(|_| KexecError::InvalidElf(format!("invalid slice length for {field}")))?;
    Ok(u16::from_le_bytes(arr))
}

fn read_le_u32(buf: &[u8], off: usize, field: &str) -> Result<u32, KexecError> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| KexecError::InvalidElf(format!("offset overflow reading {field}")))?;
    let slice = buf
        .get(off..end)
        .ok_or_else(|| KexecError::InvalidElf(format!("truncated ELF header reading {field}")))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| KexecError::InvalidElf(format!("invalid slice length for {field}")))?;
    Ok(u32::from_le_bytes(arr))
}

fn read_le_u64(buf: &[u8], off: usize, field: &str) -> Result<u64, KexecError> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| KexecError::InvalidElf(format!("offset overflow reading {field}")))?;
    let slice = buf
        .get(off..end)
        .ok_or_else(|| KexecError::InvalidElf(format!("truncated ELF header reading {field}")))?;
    let arr: [u8; 8] = slice
        .try_into()
        .map_err(|_| KexecError::InvalidElf(format!("invalid slice length for {field}")))?;
    Ok(u64::from_le_bytes(arr))
}

/// Fail-closed TPM probe for `kexec` enforcement.
/// Returns `Ok(true)` if `tpm_dev_path` exists as a char device or regular file,
/// `Ok(false)` ONLY if it definitively does not exist (`NotFound`), and fails
/// closed with `RefusedTpmRequiresColdReboot` on symlinks, directories, `..`,
/// or unexpected stat errors.
pub fn probe_tpm_fail_closed(tpm_dev_path: &Path) -> Result<bool, KexecError> {
    if tpm_dev_path.as_os_str().is_empty() {
        return Err(KexecError::RefusedTpmRequiresColdReboot(
            "empty TPM device path".into(),
        ));
    }
    for comp in tpm_dev_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(KexecError::RefusedTpmRequiresColdReboot(format!(
                "unsafe TPM device path '{}' with '..'",
                tpm_dev_path.display()
            )));
        }
    }
    match fs::symlink_metadata(tpm_dev_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || meta.is_dir() {
                return Err(KexecError::RefusedTpmRequiresColdReboot(format!(
                    "unsafe TPM device path '{}' (symlink or directory)",
                    tpm_dev_path.display()
                )));
            }
            #[cfg(unix)]
            {
                if meta.file_type().is_char_device() || meta.is_file() {
                    return Ok(true);
                }
                return Err(KexecError::RefusedTpmRequiresColdReboot(format!(
                    "TPM device path '{}' has unexpected file type",
                    tpm_dev_path.display()
                )));
            }
            #[cfg(not(unix))]
            Ok(meta.is_file())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(KexecError::RefusedTpmRequiresColdReboot(format!(
            "cannot verify TPM absence at '{}': {e}",
            tpm_dev_path.display()
        ))),
    }
}

/// Enforce strict Tier-N-only policy for `kexec`:
/// fails closed with `RefusedTpmRequiresColdReboot` whenever `tpm_dev_path`
/// exists (or cannot be proven absent) OR `tier != SecurityTier::TierN`.
pub fn enforce_tier_n_only(tpm_dev_path: &Path, tier: SecurityTier) -> Result<(), KexecError> {
    if probe_tpm_fail_closed(tpm_dev_path)? {
        return Err(KexecError::RefusedTpmRequiresColdReboot(format!(
            "TPM device '{}' is present: mandatory cold_reboot required to clear PCR 4/7/9",
            tpm_dev_path.display()
        )));
    }
    if !tier.is_tier_n() {
        return Err(KexecError::RefusedTpmRequiresColdReboot(format!(
            "SecurityTier {:?} requires cold_reboot; kexec is restricted strictly to TierN",
            tier
        )));
    }
    Ok(())
}

/// Parse FreeBSD's `vm.phys_segs` sysctl text into physical `[start, end)` ranges.
pub fn parse_vm_phys_segs(text: &str) -> Result<Vec<PhysMemRange>, KexecError> {
    if text.len() > MAX_PHYS_SEGS_SYSCTL_BYTES {
        return Err(KexecError::InvalidPhysSegs(format!(
            "vm.phys_segs text {} bytes exceeds {MAX_PHYS_SEGS_SYSCTL_BYTES}",
            text.len()
        )));
    }
    if text.bytes().any(|b| b == 0) {
        return Err(KexecError::InvalidPhysSegs(
            "vm.phys_segs contains NUL byte".into(),
        ));
    }

    let mut ranges = Vec::new();
    let mut in_segment = false;
    let mut cur_start: Option<u64> = None;
    let mut cur_end: Option<u64> = None;

    let flush_segment = |ranges: &mut Vec<PhysMemRange>,
                         start: Option<u64>,
                         end: Option<u64>|
     -> Result<(), KexecError> {
        let s = start.ok_or_else(|| {
            KexecError::InvalidPhysSegs("vm.phys_segs segment missing start address".into())
        })?;
        let e = end.ok_or_else(|| {
            KexecError::InvalidPhysSegs("vm.phys_segs segment missing end address".into())
        })?;
        if s >= e {
            return Err(KexecError::InvalidPhysSegs(format!(
                "vm.phys_segs segment has invalid range {s:#x}..{e:#x}"
            )));
        }
        if ranges.len() >= MAX_PHYS_SEGS_COUNT {
            return Err(KexecError::InvalidPhysSegs(format!(
                "vm.phys_segs exceeds {MAX_PHYS_SEGS_COUNT} segments"
            )));
        }
        ranges.push(PhysMemRange { start: s, end: e });
        Ok(())
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("SEGMENT ") && line.ends_with(':') {
            if in_segment {
                flush_segment(&mut ranges, cur_start.take(), cur_end.take())?;
            }
            in_segment = true;
            cur_start = None;
            cur_end = None;
            continue;
        }
        if !in_segment {
            return Err(KexecError::InvalidPhysSegs(format!(
                "unexpected line before SEGMENT header: '{line}'"
            )));
        }
        if let Some(rest) = line.strip_prefix("start:") {
            if cur_start.is_some() {
                return Err(KexecError::InvalidPhysSegs(
                    "duplicate start: in vm.phys_segs segment".into(),
                ));
            }
            cur_start = Some(parse_hex_addr(rest.trim(), "start")?);
        } else if let Some(rest) = line.strip_prefix("end:") {
            if cur_end.is_some() {
                return Err(KexecError::InvalidPhysSegs(
                    "duplicate end: in vm.phys_segs segment".into(),
                ));
            }
            cur_end = Some(parse_hex_addr(rest.trim(), "end")?);
        }
    }

    if in_segment {
        flush_segment(&mut ranges, cur_start.take(), cur_end.take())?;
    }

    if ranges.is_empty() {
        return Err(KexecError::InvalidPhysSegs(
            "vm.phys_segs contained no segments".into(),
        ));
    }
    Ok(ranges)
}

fn parse_hex_addr(raw: &str, label: &str) -> Result<u64, KexecError> {
    if raw == "0" {
        return Ok(0);
    }
    let hex_part = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .ok_or_else(|| {
            KexecError::InvalidPhysSegs(format!("invalid {label} address '{raw}' (expected 0x...)"))
        })?;
    if hex_part.is_empty() || hex_part.len() > 16 {
        return Err(KexecError::InvalidPhysSegs(format!(
            "invalid {label} hex length in '{raw}'"
        )));
    }
    u64::from_str_radix(hex_part, 16)
        .map_err(|_| KexecError::InvalidPhysSegs(format!("invalid {label} hex '{raw}'")))
}

/// Read `vm.phys_segs` via `sysctlbyname(3)` on FreeBSD, bounded to
/// [`MAX_PHYS_SEGS_SYSCTL_BYTES`].
#[cfg(target_os = "freebsd")]
pub fn read_vm_phys_segs_sysctl() -> Result<Vec<PhysMemRange>, KexecError> {
    let c_name = CString::new("vm.phys_segs")
        .map_err(|_| KexecError::InvalidPhysSegs("NUL in sysctl name".into()))?;
    let mut len: libc::size_t = 0;
    // SAFETY: `c_name` is NUL-terminated; querying buffer length with null `oldp`.
    let rc = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc != 0 {
        return Err(KexecError::InvalidPhysSegs(format!(
            "sysctlbyname(vm.phys_segs) size query failed: {}",
            io::Error::last_os_error()
        )));
    }
    if len == 0 || len > MAX_PHYS_SEGS_SYSCTL_BYTES {
        return Err(KexecError::InvalidPhysSegs(format!(
            "vm.phys_segs length {len} outside 1..={MAX_PHYS_SEGS_SYSCTL_BYTES}"
        )));
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` holds `len` writable bytes matching the queried sysctl size.
    let rc2 = unsafe {
        libc::sysctlbyname(
            c_name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc2 != 0 {
        return Err(KexecError::InvalidPhysSegs(format!(
            "sysctlbyname(vm.phys_segs) read failed: {}",
            io::Error::last_os_error()
        )));
    }
    buf.truncate(len);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    let text = std::str::from_utf8(&buf)
        .map_err(|_| KexecError::InvalidPhysSegs("vm.phys_segs is not valid UTF-8".into()))?;
    parse_vm_phys_segs(text)
}

#[cfg(not(target_os = "freebsd"))]
pub fn read_vm_phys_segs_sysctl() -> Result<Vec<PhysMemRange>, KexecError> {
    Err(KexecError::UnsupportedPlatform(
        "vm.phys_segs sysctl is only available on FreeBSD".into(),
    ))
}

/// Clean-room ELF64 kernel parser validating size bounds, ELF64 LE headers,
/// `1..=16` `PT_LOAD` segments, 4 KiB page alignment of `p_paddr`/`p_memsz`,
/// checked arithmetic for `p_paddr + p_memsz` / `p_offset + p_filesz`,
/// non-overlapping physical intervals, and physical entry resolution.
pub fn parse_kernel_elf64(elf_bytes: &[u8]) -> Result<ValidatedKexecImage, KexecError> {
    if elf_bytes.len() < ELF_EHDR_SIZE || elf_bytes.len() > MAX_KEXEC_ELF_BYTES {
        return Err(KexecError::InvalidElf(format!(
            "ELF size {} outside {ELF_EHDR_SIZE}..={MAX_KEXEC_ELF_BYTES}",
            elf_bytes.len()
        )));
    }
    let ident = elf_bytes
        .get(0..16)
        .ok_or_else(|| KexecError::InvalidElf("missing e_ident".into()))?;
    if ident.get(0..4) != Some(b"\x7fELF") {
        return Err(KexecError::InvalidElf("bad ELF magic".into()));
    }
    if ident.get(4) != Some(&ELFCLASS64) {
        return Err(KexecError::InvalidElf("not ELF64 (ELFCLASS64)".into()));
    }
    if ident.get(5) != Some(&ELFDATA2LSB) {
        return Err(KexecError::InvalidElf("not little-endian ELFDATA2LSB".into()));
    }
    if ident.get(6) != Some(&EV_CURRENT_BYTE) {
        return Err(KexecError::InvalidElf("invalid ELF e_ident version".into()));
    }

    let e_type = read_le_u16(elf_bytes, 16, "e_type")?;
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(KexecError::InvalidElf(format!(
            "unsupported ELF e_type {e_type} (expected ET_EXEC or ET_DYN)"
        )));
    }
    let e_machine = read_le_u16(elf_bytes, 18, "e_machine")?;
    if e_machine != EM_AARCH64 && e_machine != EM_X86_64 {
        return Err(KexecError::InvalidElf(format!(
            "unsupported ELF e_machine {e_machine} (expected EM_AARCH64 or EM_X86_64)"
        )));
    }
    let e_version = read_le_u32(elf_bytes, 20, "e_version")?;
    if e_version != EV_CURRENT_WORD {
        return Err(KexecError::InvalidElf("invalid ELF e_version".into()));
    }

    let e_entry = read_le_u64(elf_bytes, 24, "e_entry")?;
    let e_phoff = read_le_u64(elf_bytes, 32, "e_phoff")?;
    let e_ehsize = read_le_u16(elf_bytes, 52, "e_ehsize")?;
    let e_phentsize = read_le_u16(elf_bytes, 54, "e_phentsize")?;
    let e_phnum = read_le_u16(elf_bytes, 56, "e_phnum")?;

    if usize::from(e_ehsize) != ELF_EHDR_SIZE {
        return Err(KexecError::InvalidElf(format!(
            "unexpected e_ehsize {e_ehsize}"
        )));
    }
    if usize::from(e_phentsize) != ELF_PHDR_SIZE {
        return Err(KexecError::InvalidElf(format!(
            "unexpected e_phentsize {e_phentsize}"
        )));
    }
    let ph_count = usize::from(e_phnum);
    if ph_count == 0 || ph_count > KEXEC_MAX_PHDRS {
        return Err(KexecError::InvalidElf(format!(
            "e_phnum {ph_count} outside 1..={KEXEC_MAX_PHDRS}"
        )));
    }

    let ph_off = usize::try_from(e_phoff)
        .map_err(|_| KexecError::InvalidElf("e_phoff overflows usize".into()))?;
    if ph_off < ELF_EHDR_SIZE {
        return Err(KexecError::InvalidElf(
            "e_phoff overlaps ELF64 header".into(),
        ));
    }
    let ph_table_len = ph_count
        .checked_mul(ELF_PHDR_SIZE)
        .ok_or_else(|| KexecError::InvalidElf("program header table size overflow".into()))?;
    let ph_table_end = ph_off
        .checked_add(ph_table_len)
        .ok_or_else(|| KexecError::InvalidElf("program header table offset overflow".into()))?;
    if ph_table_end > elf_bytes.len() {
        return Err(KexecError::InvalidElf(
            "program header table extends past EOF".into(),
        ));
    }

    let mut segments = Vec::new();
    let mut total_filesz = 0usize;
    let mut total_memsz = 0u64;

    for idx in 0..ph_count {
        let base = ph_off
            .checked_add(idx * ELF_PHDR_SIZE)
            .ok_or_else(|| KexecError::InvalidElf("phdr offset overflow".into()))?;
        let p_type = read_le_u32(elf_bytes, base, "p_type")?;
        if p_type != PT_LOAD {
            continue;
        }
        if segments.len() >= KEXEC_SEGMENT_MAX {
            return Err(KexecError::InvalidElf(format!(
                "PT_LOAD count exceeds KEXEC_SEGMENT_MAX ({KEXEC_SEGMENT_MAX})"
            )));
        }

        let p_offset = read_le_u64(elf_bytes, base + 8, "p_offset")?;
        let p_vaddr = read_le_u64(elf_bytes, base + 16, "p_vaddr")?;
        let p_paddr = read_le_u64(elf_bytes, base + 24, "p_paddr")?;
        let p_filesz = read_le_u64(elf_bytes, base + 32, "p_filesz")?;
        let p_memsz = read_le_u64(elf_bytes, base + 40, "p_memsz")?;

        if p_memsz == 0 {
            return Err(KexecError::InvalidElf(
                "PT_LOAD segment has zero p_memsz".into(),
            ));
        }
        if p_filesz > p_memsz {
            return Err(KexecError::InvalidElf(format!(
                "PT_LOAD p_filesz ({p_filesz}) exceeds p_memsz ({p_memsz})"
            )));
        }
        if p_paddr % KEXEC_PAGE_SIZE != 0 || p_memsz % KEXEC_PAGE_SIZE != 0 {
            return Err(KexecError::InvalidElf(format!(
                "PT_LOAD p_paddr={p_paddr:#x} / p_memsz={p_memsz:#x} not {KEXEC_PAGE_SIZE}-byte aligned"
            )));
        }

        let file_end_u64 = p_offset
            .checked_add(p_filesz)
            .ok_or_else(|| KexecError::InvalidElf("PT_LOAD p_offset + p_filesz overflow".into()))?;
        let file_end = usize::try_from(file_end_u64)
            .map_err(|_| KexecError::InvalidElf("PT_LOAD file end overflows usize".into()))?;
        if file_end > elf_bytes.len() {
            return Err(KexecError::InvalidElf(
                "PT_LOAD file range extends past EOF".into(),
            ));
        }
        let file_offset = usize::try_from(p_offset)
            .map_err(|_| KexecError::InvalidElf("PT_LOAD p_offset overflows usize".into()))?;
        let bufsz = usize::try_from(p_filesz)
            .map_err(|_| KexecError::InvalidElf("PT_LOAD p_filesz overflows usize".into()))?;
        let memsz = usize::try_from(p_memsz)
            .map_err(|_| KexecError::InvalidElf("PT_LOAD p_memsz overflows usize".into()))?;

        let _phys_end = p_paddr
            .checked_add(p_memsz)
            .ok_or_else(|| KexecError::InvalidElf("PT_LOAD p_paddr + p_memsz overflow".into()))?;
        let _virt_end = p_vaddr
            .checked_add(p_memsz)
            .ok_or_else(|| KexecError::InvalidElf("PT_LOAD p_vaddr + p_memsz overflow".into()))?;

        total_filesz = total_filesz
            .checked_add(bufsz)
            .ok_or_else(|| KexecError::InvalidElf("total PT_LOAD filesz overflow".into()))?;
        total_memsz = total_memsz
            .checked_add(p_memsz)
            .ok_or_else(|| KexecError::InvalidElf("total PT_LOAD memsz overflow".into()))?;
        if total_memsz > MAX_KEXEC_TOTAL_MEM_BYTES {
            return Err(KexecError::InvalidElf(format!(
                "total PT_LOAD memsz {total_memsz} exceeds {MAX_KEXEC_TOTAL_MEM_BYTES}"
            )));
        }

        segments.push(ParsedKexecSegment {
            file_offset,
            bufsz,
            mem_paddr: p_paddr,
            memsz,
            vaddr: p_vaddr,
        });
    }

    if segments.is_empty() {
        return Err(KexecError::InvalidElf(
            "ELF64 contains zero PT_LOAD segments".into(),
        ));
    }

    // Verify all physical intervals [mem_paddr, mem_paddr + memsz) are strictly disjoint.
    let mut intervals: Vec<(u64, u64)> = Vec::with_capacity(segments.len());
    for seg in &segments {
        let memsz_u64 = u64::try_from(seg.memsz)
            .map_err(|_| KexecError::InvalidElf("memsz u64 conversion failed".into()))?;
        let end = seg
            .mem_paddr
            .checked_add(memsz_u64)
            .ok_or_else(|| KexecError::InvalidElf("physical interval end overflow".into()))?;
        intervals.push((seg.mem_paddr, end));
    }
    intervals.sort_unstable_by_key(|&(start, _)| start);
    for pair in intervals.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(KexecError::SegmentValidation(format!(
                "overlapping PT_LOAD physical segments: {:#x}..{:#x} and {:#x}..{:#x}",
                pair[0].0, pair[0].1, pair[1].0, pair[1].1
            )));
        }
    }

    let entry_paddr = resolve_entry_paddr(e_entry, &segments)?;

    Ok(ValidatedKexecImage {
        machine: e_machine,
        entry_paddr,
        segments,
        total_filesz,
        total_memsz,
    })
}

fn resolve_entry_paddr(
    e_entry: u64,
    segments: &[ParsedKexecSegment],
) -> Result<u64, KexecError> {
    if e_entry == 0 {
        return Err(KexecError::InvalidElf("e_entry must not be 0".into()));
    }
    for seg in segments {
        let memsz_u64 = u64::try_from(seg.memsz)
            .map_err(|_| KexecError::InvalidElf("memsz u64 conversion failed".into()))?;
        let virt_end = seg
            .vaddr
            .checked_add(memsz_u64)
            .ok_or_else(|| KexecError::InvalidElf("segment vaddr end overflow".into()))?;
        if e_entry >= seg.vaddr && e_entry < virt_end {
            let delta = e_entry - seg.vaddr;
            return seg
                .mem_paddr
                .checked_add(delta)
                .ok_or_else(|| KexecError::InvalidElf("resolved entry_paddr overflow".into()));
        }
    }
    for seg in segments {
        let memsz_u64 = u64::try_from(seg.memsz)
            .map_err(|_| KexecError::InvalidElf("memsz u64 conversion failed".into()))?;
        let phys_end = seg
            .mem_paddr
            .checked_add(memsz_u64)
            .ok_or_else(|| KexecError::InvalidElf("segment paddr end overflow".into()))?;
        if e_entry >= seg.mem_paddr && e_entry < phys_end {
            return Ok(e_entry);
        }
    }
    Err(KexecError::InvalidElf(format!(
        "e_entry {e_entry:#x} does not fall within any PT_LOAD segment"
    )))
}

/// Zero-allocation check that `[seg_start, seg_end)` is contained inside a
/// single `PhysMemRange` entry.
pub fn phys_interval_fits_any(seg_start: u64, seg_end: u64, phys_segs: &[PhysMemRange]) -> bool {
    seg_start <= seg_end
        && phys_segs
            .iter()
            .any(|r| r.start <= r.end && seg_start >= r.start && seg_end <= r.end)
}

/// Validate that every parsed `PT_LOAD` physical range `[mem_paddr, mem_paddr + memsz)`
/// fits completely within a single `vm.phys_segs` range (cannot span adjacent entries).
pub fn validate_segments_in_phys_segs(
    image: &ValidatedKexecImage,
    phys_segs: &[PhysMemRange],
) -> Result<(), KexecError> {
    if phys_segs.is_empty() {
        return Err(KexecError::InvalidPhysSegs(
            "empty vm.phys_segs list".into(),
        ));
    }
    for seg in &image.segments {
        let memsz_u64 = u64::try_from(seg.memsz)
            .map_err(|_| KexecError::SegmentValidation("memsz u64 conversion failed".into()))?;
        let seg_end = seg
            .mem_paddr
            .checked_add(memsz_u64)
            .ok_or_else(|| KexecError::SegmentValidation("segment physical end overflow".into()))?;
        if !phys_interval_fits_any(seg.mem_paddr, seg_end, phys_segs) {
            return Err(KexecError::SegmentValidation(format!(
                "segment {:#x}..{:#x} does not fit inside any single vm.phys_segs entry",
                seg.mem_paddr, seg_end
            )));
        }
    }
    Ok(())
}

/// Validate a staged kernel ELF64 against `vm.phys_segs` (or an explicit override)
/// and, when `!dry_run` on FreeBSD, call `kexec_load(2)` to stage it in kernel memory.
pub fn stage_kexec_kernel(
    kernel_path: &Path,
    tpm_dev_path: &Path,
    tier: SecurityTier,
    phys_segs_override: Option<&[PhysMemRange]>,
    dry_run: bool,
) -> Result<KexecOutcome, KexecError> {
    stage_kexec_kernel_with_options(
        kernel_path,
        tpm_dev_path,
        tier,
        phys_segs_override,
        dry_run,
        false,
    )
}

/// Extended `kexec` staging entry point supporting `--stage-only` (invokes real
/// `SYS_kexec_load` to verify kernel acceptance, then cleanly unloads without rebooting).
pub fn stage_kexec_kernel_with_options(
    kernel_path: &Path,
    tpm_dev_path: &Path,
    tier: SecurityTier,
    phys_segs_override: Option<&[PhysMemRange]>,
    dry_run: bool,
    stage_only: bool,
) -> Result<KexecOutcome, KexecError> {
    enforce_tier_n_only(tpm_dev_path, tier)?;

    let elf_bytes = read_file_bounded(
        kernel_path,
        ELF_EHDR_SIZE,
        MAX_KEXEC_ELF_BYTES,
        "kexec kernel ELF",
    )?;

    if is_freebsd_arm64_kva_elf(&elf_bytes)? {
        let resolved_phys: Option<Vec<PhysMemRange>> = match phys_segs_override {
            Some(segs) => Some(segs.to_vec()),
            None => {
                #[cfg(target_os = "freebsd")]
                {
                    Some(read_vm_phys_segs_sysctl()?)
                }
                #[cfg(not(target_os = "freebsd"))]
                {
                    if !dry_run {
                        return Err(KexecError::UnsupportedPlatform(
                            "cannot execute kexec_load(2) outside FreeBSD".into(),
                        ));
                    }
                    None
                }
            }
        };

        if let Some(segs) = resolved_phys.as_deref() {
            let plan = build_freebsd_arm64_kexec_plan(
                &elf_bytes,
                segs,
                &FreeBsdArm64BootParams::default(),
            )?;
            let parsed_segs: Vec<ParsedKexecSegment> = plan
                .segments
                .iter()
                .map(|s| ParsedKexecSegment {
                    file_offset: 0,
                    bufsz: s.data.len(),
                    mem_paddr: s.mem_paddr,
                    memsz: s.memsz,
                    vaddr: s.vaddr,
                })
                .collect();

            if dry_run {
                return Ok(KexecOutcome {
                    action: if stage_only {
                        "kexec_stage_only_dry_run".to_owned()
                    } else {
                        "kexec_dry_run".to_owned()
                    },
                    entry_paddr: plan.tramp_pa,
                    segment_count: parsed_segs.len(),
                    segments: parsed_segs,
                    staged: false,
                    dry_run: true,
                    executed: false,
                });
            }

            stage_kexec_plan_syscall(plan.tramp_pa, &plan.segments)?;
            if stage_only {
                unload_kexec_image()?;
                return Ok(KexecOutcome {
                    action: "kexec_stage_only".to_owned(),
                    entry_paddr: plan.tramp_pa,
                    segment_count: parsed_segs.len(),
                    segments: parsed_segs,
                    staged: true,
                    dry_run: false,
                    executed: false,
                });
            }

            return Ok(KexecOutcome {
                action: "kexec_staged".to_owned(),
                entry_paddr: plan.tramp_pa,
                segment_count: parsed_segs.len(),
                segments: parsed_segs,
                staged: true,
                dry_run: false,
                executed: true,
            });
        }

        // Dry-run outside FreeBSD with no --phys-segs-file: still validate KVA ELF structure.
        let synthetic_probe = [PhysMemRange {
            start: 0x4000_0000,
            end: 0x4000_0000 + MAX_KEXEC_TOTAL_MEM_BYTES,
        }];
        let plan = build_freebsd_arm64_kexec_plan(
            &elf_bytes,
            &synthetic_probe,
            &FreeBsdArm64BootParams::default(),
        )?;
        let parsed_segs: Vec<ParsedKexecSegment> = plan
            .segments
            .iter()
            .map(|s| ParsedKexecSegment {
                file_offset: 0,
                bufsz: s.data.len(),
                mem_paddr: s.mem_paddr,
                memsz: s.memsz,
                vaddr: s.vaddr,
            })
            .collect();
        return Ok(KexecOutcome {
            action: if stage_only {
                "kexec_stage_only_dry_run".to_owned()
            } else {
                "kexec_dry_run".to_owned()
            },
            entry_paddr: plan.tramp_pa,
            segment_count: parsed_segs.len(),
            segments: parsed_segs,
            staged: false,
            dry_run: true,
            executed: false,
        });
    }

    let image = parse_kernel_elf64(&elf_bytes)?;

    match phys_segs_override {
        Some(segs) => validate_segments_in_phys_segs(&image, segs)?,
        None => {
            #[cfg(target_os = "freebsd")]
            {
                let phys_segs = read_vm_phys_segs_sysctl()?;
                validate_segments_in_phys_segs(&image, &phys_segs)?;
            }
            #[cfg(not(target_os = "freebsd"))]
            if !dry_run {
                return Err(KexecError::UnsupportedPlatform(
                    "cannot execute kexec_load(2) outside FreeBSD".into(),
                ));
            }
        }
    }

    if dry_run {
        return Ok(KexecOutcome {
            action: if stage_only {
                "kexec_stage_only_dry_run".to_owned()
            } else {
                "kexec_dry_run".to_owned()
            },
            entry_paddr: image.entry_paddr,
            segment_count: image.segments.len(),
            segments: image.segments,
            staged: false,
            dry_run: true,
            executed: false,
        });
    }

    stage_kexec_syscall(&elf_bytes, &image)?;
    if stage_only {
        unload_kexec_image()?;
        return Ok(KexecOutcome {
            action: "kexec_stage_only".to_owned(),
            entry_paddr: image.entry_paddr,
            segment_count: image.segments.len(),
            segments: image.segments,
            staged: true,
            dry_run: false,
            executed: false,
        });
    }

    Ok(KexecOutcome {
        action: "kexec_staged".to_owned(),
        entry_paddr: image.entry_paddr,
        segment_count: image.segments.len(),
        segments: image.segments,
        staged: true,
        dry_run: false,
        executed: true,
    })
}

#[cfg(target_os = "freebsd")]
fn stage_kexec_plan_syscall(
    entry_paddr: u64,
    segments: &[Arm64KexecBufferSegment],
) -> Result<(), KexecError> {
    if segments.is_empty() || segments.len() > KEXEC_SEGMENT_MAX {
        return Err(KexecError::SegmentValidation(format!(
            "kexec segment count {} outside 1..={KEXEC_SEGMENT_MAX}",
            segments.len()
        )));
    }
    let mut kexec_segs: Vec<KexecSegment> = Vec::with_capacity(segments.len());
    for seg in segments {
        if seg.data.len() > seg.memsz || seg.memsz == 0 {
            return Err(KexecError::SegmentValidation(
                "invalid kexec buffer segment bounds".into(),
            ));
        }
        kexec_segs.push(KexecSegment {
            buf: seg.data.as_ptr().cast(),
            bufsz: seg.data.len(),
            mem: seg.mem_paddr,
            memsz: seg.memsz,
        });
    }

    // SAFETY:
    // 1. Every `seg.data` buffer in `segments` stays alive and unmoved for the entire syscall.
    // 2. Each `kexec_segs[i]` has `bufsz <= memsz`, page-aligned `mem`/`memsz`, and fits
    //    within a single `vm.phys_segs` range.
    // 3. `kexec_segs` is a valid `repr(C)` slice of `1..=KEXEC_SEGMENT_MAX` `KexecSegment`s,
    //    and `flags` is `0` per `kexec_load(2)`.
    let rc = unsafe {
        libc::syscall(
            SYS_KEXEC_LOAD,
            entry_paddr,
            kexec_segs.len() as libc::c_ulong,
            kexec_segs.as_ptr(),
            0 as libc::c_ulong,
        )
    };
    if rc != 0 {
        return Err(KexecError::SyscallFailed(format!(
            "SYS_kexec_load({SYS_KEXEC_LOAD}) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
fn stage_kexec_plan_syscall(
    _entry_paddr: u64,
    _segments: &[Arm64KexecBufferSegment],
) -> Result<(), KexecError> {
    Err(KexecError::UnsupportedPlatform(
        "kexec_load(2) requires FreeBSD".into(),
    ))
}

/// Unload any currently staged `kexec` image (`kexec_load(0, 0, NULL, 0)`).
#[cfg(target_os = "freebsd")]
pub fn unload_kexec_image() -> Result<(), KexecError> {
    // SAFETY: `nseg == 0` with `segments == NULL` and `flags == 0` is the documented
    // `kern_kexec_load` unload invocation freeing any staged `kexec_obj`.
    let rc = unsafe {
        libc::syscall(
            SYS_KEXEC_LOAD,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            std::ptr::null::<KexecSegment>(),
            0 as libc::c_ulong,
        )
    };
    if rc != 0 {
        return Err(KexecError::SyscallFailed(format!(
            "SYS_kexec_load({SYS_KEXEC_LOAD}) unload failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
pub fn unload_kexec_image() -> Result<(), KexecError> {
    Err(KexecError::UnsupportedPlatform(
        "kexec_load(2) requires FreeBSD".into(),
    ))
}

#[cfg(target_os = "freebsd")]
fn stage_kexec_syscall(elf_bytes: &[u8], image: &ValidatedKexecImage) -> Result<(), KexecError> {
    let mut kexec_segs: Vec<KexecSegment> = Vec::with_capacity(image.segments.len());
    for seg in &image.segments {
        let end = seg
            .file_offset
            .checked_add(seg.bufsz)
            .ok_or_else(|| KexecError::InvalidElf("segment file slice overflow".into()))?;
        let slice = elf_bytes
            .get(seg.file_offset..end)
            .ok_or_else(|| KexecError::InvalidElf("segment file slice out of bounds".into()))?;
        kexec_segs.push(KexecSegment {
            buf: slice.as_ptr().cast(),
            bufsz: seg.bufsz,
            mem: seg.mem_paddr,
            memsz: seg.memsz,
        });
    }

    // SAFETY:
    // 1. `elf_bytes` remains alive and unmoved for the entire synchronous syscall.
    // 2. Every `kexec_segs[i].buf..buf + bufsz` was bounds-checked against `elf_bytes` above,
    //    and `bufsz <= memsz` with page-aligned `mem`/`memsz` inside `vm.phys_segs`.
    // 3. `kexec_segs` is a valid `repr(C)` slice of `1..=KEXEC_SEGMENT_MAX` `KexecSegment`s,
    //    and `flags` is `0` per `kexec_load(2)`.
    let rc = unsafe {
        libc::syscall(
            SYS_KEXEC_LOAD,
            image.entry_paddr,
            kexec_segs.len() as libc::c_ulong,
            kexec_segs.as_ptr(),
            0 as libc::c_ulong,
        )
    };
    if rc != 0 {
        return Err(KexecError::SyscallFailed(format!(
            "SYS_kexec_load({SYS_KEXEC_LOAD}) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
fn stage_kexec_syscall(_elf_bytes: &[u8], _image: &ValidatedKexecImage) -> Result<(), KexecError> {
    Err(KexecError::UnsupportedPlatform(
        "kexec_load(2) requires FreeBSD".into(),
    ))
}

/// Sync filesystems and invoke FreeBSD `reboot(RB_KEXEC)` to jump into the
/// previously `kexec_load(2)`-staged kernel.
#[cfg(target_os = "freebsd")]
pub fn exec_kexec_reboot() -> Result<(), KexecError> {
    // SAFETY: `sync()` has no pointer arguments or preconditions; flushes dirty
    // filesystem buffers before `SYS_reboot(RB_KEXEC)`.
    unsafe {
        libc::sync();
    }
    // SAFETY: `SYS_reboot` (55) takes a single `int howto` flag (`RB_KEXEC = 0x1000000`)
    // and initiates kernel reboot into the staged kexec image.
    let rc = unsafe { libc::syscall(SYS_REBOOT, RB_KEXEC) };
    if rc != 0 {
        return Err(KexecError::SyscallFailed(format!(
            "reboot(RB_KEXEC) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(not(target_os = "freebsd"))]
pub fn exec_kexec_reboot() -> Result<(), KexecError> {
    Err(KexecError::UnsupportedPlatform(
        "reboot(RB_KEXEC) requires FreeBSD".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phys_interval_fits_any_handles_containment_split_and_bounds() {
        let segs = [
            PhysMemRange {
                start: 0x1000,
                end: 0x2000,
            },
            PhysMemRange {
                start: 0x2000,
                end: 0x3000,
            },
        ];
        assert!(phys_interval_fits_any(0x1000, 0x2000, &segs));
        assert!(!phys_interval_fits_any(0x1800, 0x2800, &segs));
        assert!(!phys_interval_fits_any(0x2000, 0x1000, &segs));
    }
}
