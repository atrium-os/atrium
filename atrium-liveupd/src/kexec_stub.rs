//! Clean-room FreeBSD `arm64` (`EM_AARCH64`) kernel `kexec` relocator,
//! `preload_metadata` (`modulep`) synthesizer, and position-independent
//! AArch64 boot trampoline emitter.
//!
//! ABI contracts verified against `freebsd-src/usr/src/sys`:
//! - `arm64/arm64/locore.S`: `_start(x0 = modulep)` expects `x0 >= KERNBASE`
//!   (`0xffff000000000000`) when booted via FreeBSD metadata (so `create_pagetables`
//!   maps `[KERNBASE, KERNBASE + (modulep - KERNBASE) + 6 MiB)` in `TTBR1`), and
//!   requires the kernel image to be loaded at a 2 MiB-aligned physical address.
//! - `arm64/arm64/machdep.c` + `machdep_boot.c`: `freebsd_parse_boot_param()`
//!   reads `preload_metadata` (`abp->modulep`), `MODINFOMD_HOWTO`, `MODINFOMD_ENVP`,
//!   `MODINFOMD_KERNEND`, and (`try_load_dtb()`) `MODINFOMD_DTBP` as TTBR1 KVAs
//!   that remain valid after `set_ttbr0(abp->kern_ttbr0)` clears TTBR0.
//! - `arm64/arm64/kexec_support.c`: `kexec_reboot_bottom()` disables the MMU
//!   (`SCTLR_EL1_NO_MMU`), copies each segment to its target PA, invalidates the
//!   icache, and branches to `image->entry` (`tramp_pa`) with MMU off.
//! - `kern/kern_kexec.c`: each `kexec_segment` must fit completely within a
//!   single `vm.phys_segs` range (`KEXEC_SEGMENT_MAX = 16`).

use crate::kexec::{
    KexecError, PhysMemRange, KEXEC_MAX_PHDRS, KEXEC_PAGE_SIZE, KEXEC_SEGMENT_MAX,
    MAX_KEXEC_ELF_BYTES, MAX_KEXEC_TOTAL_MEM_BYTES,
};

/// FreeBSD `arm64` `VM_MIN_KERNEL_ADDRESS` / `KERNBASE` (`sys/arm64/include/vmparam.h`).
pub const FREEBSD_ARM64_KERNBASE: u64 = 0xffff_0000_0000_0000;
/// Required 2 MiB physical alignment for FreeBSD `arm64` `_start` (`locore.S`).
pub const FREEBSD_ARM64_KERNEL_ALIGN: u64 = 2 * 1024 * 1024;
/// Trampoline page size (`PAGE_SIZE = 4096`).
pub const FREEBSD_ARM64_TRAMP_SIZE: usize = 4096;
/// Maximum bounded DTB payload size (`2 MiB`, matching `locore.S` early map).
pub const FREEBSD_MAX_DTB_BYTES: usize = 2 * 1024 * 1024;
/// Maximum bounded `kenv` environment payload size (`16 KiB`).
pub const FREEBSD_MAX_ENV_BYTES: usize = 16 * 1024;

// FreeBSD `sys/sys/linker.h` preload metadata tags.
pub const MODINFO_END: u32 = 0x0000;
pub const MODINFO_NAME: u32 = 0x0001;
pub const MODINFO_TYPE: u32 = 0x0002;
pub const MODINFO_ADDR: u32 = 0x0003;
pub const MODINFO_SIZE: u32 = 0x0004;
pub const MODINFO_METADATA: u32 = 0x8000;

pub const MODINFOMD_ENVP: u32 = 0x0006;
pub const MODINFOMD_HOWTO: u32 = 0x0007;
pub const MODINFOMD_KERNEND: u32 = 0x0008;
// FreeBSD `sys/arm64/include/metadata.h`.
pub const MODINFOMD_DTBP: u32 = 0x1002;

const ELF_EHDR_SIZE: usize = 64;
const ELF_PHDR_SIZE: usize = 56;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT_BYTE: u8 = 1;
const EV_CURRENT_WORD: u32 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_AARCH64: u16 = 183;
const PT_LOAD: u32 = 1;

const FDT_MAGIC_BE: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];
/// `locore.S` maps a single L2 TTBR1 table (512 * 2 MiB = 1 GiB) plus 6 MiB slack.
const LOCORE_MAX_TTBR1_SPAN: u64 = 1024 * 1024 * 1024;
const LOCORE_SLACK_BYTES: u64 = 6 * 1024 * 1024;

/// AArch64 trampoline instruction words (32-bit LE):
/// ```text
///   0x00: 58000100   ldr x0, #0x20    // x0 = modulep_va (>= KERNBASE)
///   0x04: 58000121   ldr x1, #0x24    // x1 = kernel_entry_pa
///   0x08: aa1f03e2   mov x2, xzr
///   0x0c: aa1f03e3   mov x3, xzr
///   0x10: d5033f9f   dsb sy
///   0x14: d5033fdf   isb
///   0x18: d61f0020   br  x1
///   0x1c: d503201f   nop              // 8-byte align literal pool at 0x20
///   0x20: .quad modulep_va
///   0x28: .quad kernel_entry_pa
/// ```
pub const ARM64_TRAMPOLINE_INSNS: [u32; 8] = [
    0x5800_0100,
    0x5800_0121,
    0xaa1f_03e2,
    0xaa1f_03e3,
    0xd503_3f9f,
    0xd503_3fdf,
    0xd61f_0020,
    0xd503_201f,
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreeBsdArm64BootParams<'a> {
    pub boothowto: u32,
    pub kenv: &'a [(&'a str, &'a str)],
    pub dtb_bytes: Option<&'a [u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arm64KexecBufferSegment {
    pub mem_paddr: u64,
    pub memsz: usize,
    pub data: Vec<u8>,
    pub vaddr: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeBsdArm64KexecPlan {
    pub tramp_pa: u64,
    pub kernel_pa: u64,
    pub kernel_entry_pa: u64,
    pub kernel_span: u64,
    pub envp_pa: u64,
    pub envp_va: u64,
    pub dtbp_pa: Option<u64>,
    pub dtbp_va: Option<u64>,
    pub modulep_pa: u64,
    pub modulep_va: u64,
    pub kernend_va: u64,
    pub segments: Vec<Arm64KexecBufferSegment>,
}

#[derive(Debug, Clone, Copy)]
struct RawPtLoad {
    offset: usize,
    vaddr: u64,
    paddr: u64,
    filesz: usize,
    memsz: u64,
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

fn align_up_checked(val: u64, align: u64) -> Result<u64, KexecError> {
    debug_assert!(align.is_power_of_two());
    let mask = align - 1;
    val.checked_add(mask)
        .map(|v| v & !mask)
        .ok_or_else(|| KexecError::SegmentValidation("address alignment overflow".into()))
}

fn parse_ehdr_and_phdrs(elf_bytes: &[u8]) -> Result<(u16, u64, Vec<RawPtLoad>), KexecError> {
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

    let mut loads = Vec::new();
    for idx in 0..ph_count {
        let base = ph_off
            .checked_add(idx * ELF_PHDR_SIZE)
            .ok_or_else(|| KexecError::InvalidElf("phdr offset overflow".into()))?;
        let p_type = read_le_u32(elf_bytes, base, "p_type")?;
        if p_type != PT_LOAD {
            continue;
        }
        if loads.len() >= KEXEC_SEGMENT_MAX {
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
        let offset = usize::try_from(p_offset)
            .map_err(|_| KexecError::InvalidElf("PT_LOAD p_offset overflows usize".into()))?;
        let filesz = usize::try_from(p_filesz)
            .map_err(|_| KexecError::InvalidElf("PT_LOAD p_filesz overflows usize".into()))?;

        let _vend = p_vaddr
            .checked_add(p_memsz)
            .ok_or_else(|| KexecError::InvalidElf("PT_LOAD p_vaddr + p_memsz overflow".into()))?;
        let _pend = p_paddr
            .checked_add(p_memsz)
            .ok_or_else(|| KexecError::InvalidElf("PT_LOAD p_paddr + p_memsz overflow".into()))?;

        loads.push(RawPtLoad {
            offset,
            vaddr: p_vaddr,
            paddr: p_paddr,
            filesz,
            memsz: p_memsz,
        });
    }

    if loads.is_empty() {
        return Err(KexecError::InvalidElf(
            "ELF64 contains zero PT_LOAD segments".into(),
        ));
    }

    Ok((e_machine, e_entry, loads))
}

/// Detect whether `elf_bytes` is a virtual-addressed FreeBSD `EM_AARCH64` kernel
/// (`PT_LOAD` `p_paddr >= 0xffff000000000000`) rather than a raw physical-addressed ELF64.
/// Fails closed if `PT_LOAD` segments mix physical and KVA addresses.
pub fn is_freebsd_arm64_kva_elf(elf_bytes: &[u8]) -> Result<bool, KexecError> {
    let (machine, _entry, loads) = parse_ehdr_and_phdrs(elf_bytes)?;
    if machine != EM_AARCH64 {
        return Ok(false);
    }
    let any_kva = loads.iter().any(|l| l.paddr >= FREEBSD_ARM64_KERNBASE);
    let all_kva = loads.iter().all(|l| l.paddr >= FREEBSD_ARM64_KERNBASE);
    if any_kva && !all_kva {
        return Err(KexecError::InvalidElf(
            "EM_AARCH64 ELF64 mixes physical and KVA PT_LOAD addresses".into(),
        ));
    }
    Ok(all_kva)
}

fn encode_kenv(entries: &[(&str, &str)]) -> Result<Vec<u8>, KexecError> {
    let mut out = Vec::new();
    for &(k, v) in entries {
        if k.is_empty() || k.bytes().any(|b| b == 0 || b == b'=') {
            return Err(KexecError::SegmentValidation(format!(
                "invalid kenv key '{k}'"
            )));
        }
        if v.bytes().any(|b| b == 0) {
            return Err(KexecError::SegmentValidation(format!(
                "invalid NUL byte in kenv value for '{k}'"
            )));
        }
        out.extend_from_slice(k.as_bytes());
        out.push(b'=');
        out.extend_from_slice(v.as_bytes());
        out.push(0);
        if out.len() >= FREEBSD_MAX_ENV_BYTES {
            return Err(KexecError::SegmentValidation(format!(
                "kenv exceeds {FREEBSD_MAX_ENV_BYTES} bytes"
            )));
        }
    }
    if out.is_empty() {
        out.extend_from_slice(b"\0\0");
    } else {
        out.push(0);
    }
    if out.len() > FREEBSD_MAX_ENV_BYTES {
        return Err(KexecError::SegmentValidation(format!(
            "kenv exceeds {FREEBSD_MAX_ENV_BYTES} bytes"
        )));
    }
    Ok(out)
}

fn push_modinfo_bytes(buf: &mut Vec<u8>, tag: u32, payload: &[u8]) {
    buf.extend_from_slice(&tag.to_le_bytes());
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    let rem = payload.len() % 8;
    if rem != 0 {
        buf.resize(buf.len() + (8 - rem), 0);
    }
}

fn push_modinfo_cstr(buf: &mut Vec<u8>, tag: u32, s: &str) {
    let mut bytes = Vec::with_capacity(s.len() + 1);
    bytes.extend_from_slice(s.as_bytes());
    bytes.push(0);
    push_modinfo_bytes(buf, tag, &bytes);
}

fn push_modinfo_u32(buf: &mut Vec<u8>, tag: u32, val: u32) {
    push_modinfo_bytes(buf, tag, &val.to_le_bytes());
}

fn push_modinfo_u64(buf: &mut Vec<u8>, tag: u32, val: u64) {
    push_modinfo_bytes(buf, tag, &val.to_le_bytes());
}

fn synthesize_preload_metadata(
    kernbase: u64,
    kernel_span: u64,
    boothowto: u32,
    envp_va: u64,
    dtbp_va: Option<u64>,
    kernend_va: u64,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(160);
    push_modinfo_cstr(&mut buf, MODINFO_NAME, "kernel");
    push_modinfo_cstr(&mut buf, MODINFO_TYPE, "elf kernel");
    push_modinfo_u64(&mut buf, MODINFO_ADDR, kernbase);
    push_modinfo_u64(&mut buf, MODINFO_SIZE, kernel_span);
    push_modinfo_u32(&mut buf, MODINFO_METADATA | MODINFOMD_HOWTO, boothowto);
    push_modinfo_u64(&mut buf, MODINFO_METADATA | MODINFOMD_ENVP, envp_va);
    if let Some(dtbp) = dtbp_va {
        push_modinfo_u64(&mut buf, MODINFO_METADATA | MODINFOMD_DTBP, dtbp);
    }
    push_modinfo_u64(&mut buf, MODINFO_METADATA | MODINFOMD_KERNEND, kernend_va);
    buf.extend_from_slice(&MODINFO_END.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(buf.len() % 8, 0);
    buf
}

/// Emit a 4 KiB position-independent AArch64 boot trampoline page.
/// Loads `x0 = modulep_arg`, `x1 = kernel_entry_pa`, clears `x2/x3`, executes
/// `dsb sy; isb; br x1`, with literal pool at offset `0x20`.
pub fn emit_arm64_trampoline_page(modulep_arg: u64, kernel_entry_pa: u64) -> Vec<u8> {
    let mut page = vec![0u8; FREEBSD_ARM64_TRAMP_SIZE];
    for (idx, word) in ARM64_TRAMPOLINE_INSNS.iter().enumerate() {
        let off = idx * 4;
        page[off..off + 4].copy_from_slice(&word.to_le_bytes());
    }
    page[0x20..0x28].copy_from_slice(&modulep_arg.to_le_bytes());
    page[0x28..0x30].copy_from_slice(&kernel_entry_pa.to_le_bytes());
    page
}

/// Build a relocated FreeBSD `arm64` `kexec_load(2)` staging plan from a KVA-linked
/// FreeBSD `EM_AARCH64` kernel ELF64 and parsed `vm.phys_segs` physical RAM intervals.
///
/// Layout within a single `vm_phys_seg`:
/// `[trampoline (4 KiB, seg 0) | 2 MiB-aligned kernel (seg 1) | page-aligned envp/dtb/modulep (seg 2)]`.
/// All `modulep` / `envp` / `dtbp` / `kernend` pointers passed to `locore.S` and
/// `machdep.c` (`initarm()`) are TTBR1 KVAs relative to `KERNBASE` (`0xffff000000000000`)
/// so they remain mapped after `initarm()` switches `TTBR0` to the empty late table.
pub fn build_freebsd_arm64_kexec_plan(
    elf_bytes: &[u8],
    phys_segs: &[PhysMemRange],
    params: &FreeBsdArm64BootParams<'_>,
) -> Result<FreeBsdArm64KexecPlan, KexecError> {
    if phys_segs.is_empty() {
        return Err(KexecError::InvalidPhysSegs(
            "empty vm.phys_segs list".into(),
        ));
    }

    let (machine, e_entry, loads) = parse_ehdr_and_phdrs(elf_bytes)?;
    if machine != EM_AARCH64 {
        return Err(KexecError::InvalidElf(format!(
            "expected EM_AARCH64 ({EM_AARCH64}), got {machine}"
        )));
    }
    if e_entry < FREEBSD_ARM64_KERNBASE {
        return Err(KexecError::InvalidElf(format!(
            "e_entry {e_entry:#x} is below FREEBSD_ARM64_KERNBASE ({FREEBSD_ARM64_KERNBASE:#x})"
        )));
    }

    // Validate all PT_LOAD segments lie in KERNBASE KVA space and are disjoint.
    let mut intervals: Vec<(u64, u64)> = Vec::with_capacity(loads.len());
    let mut entry_valid = false;
    let mut max_vaddr_end = FREEBSD_ARM64_KERNBASE;

    for seg in &loads {
        if seg.vaddr < FREEBSD_ARM64_KERNBASE || seg.paddr < FREEBSD_ARM64_KERNBASE {
            return Err(KexecError::InvalidElf(format!(
                "FreeBSD arm64 PT_LOAD vaddr={:#x} paddr={:#x} below KERNBASE",
                seg.vaddr, seg.paddr
            )));
        }
        let vend = seg
            .vaddr
            .checked_add(seg.memsz)
            .ok_or_else(|| KexecError::InvalidElf("PT_LOAD vaddr + memsz overflow".into()))?;
        if e_entry >= seg.vaddr && e_entry < vend {
            entry_valid = true;
        }
        if vend > max_vaddr_end {
            max_vaddr_end = vend;
        }
        intervals.push((seg.vaddr, vend));
    }
    if !entry_valid {
        return Err(KexecError::InvalidElf(format!(
            "e_entry {e_entry:#x} does not fall within any PT_LOAD segment"
        )));
    }
    intervals.sort_unstable_by_key(|&(start, _)| start);
    for pair in intervals.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(KexecError::SegmentValidation(format!(
                "overlapping PT_LOAD virtual segments: {:#x}..{:#x} and {:#x}..{:#x}",
                pair[0].0, pair[0].1, pair[1].0, pair[1].1
            )));
        }
    }

    let kernel_span = max_vaddr_end
        .checked_sub(FREEBSD_ARM64_KERNBASE)
        .ok_or_else(|| KexecError::InvalidElf("kernel virtual span underflow".into()))?;
    if kernel_span == 0 {
        return Err(KexecError::InvalidElf("kernel span is zero".into()));
    }
    let kernel_aligned_span = align_up_checked(kernel_span, KEXEC_PAGE_SIZE)?;
    if kernel_aligned_span > MAX_KEXEC_TOTAL_MEM_BYTES {
        return Err(KexecError::InvalidElf(format!(
            "relocated kernel span {kernel_aligned_span} exceeds {MAX_KEXEC_TOTAL_MEM_BYTES}"
        )));
    }
    let kernel_aligned_usize = usize::try_from(kernel_aligned_span)
        .map_err(|_| KexecError::InvalidElf("kernel span overflows usize".into()))?;

    // Relocate all PT_LOAD segments into a contiguous zero-filled page-aligned buffer.
    let mut kernel_buf = vec![0u8; kernel_aligned_usize];
    for seg in &loads {
        let rel_u64 = seg
            .vaddr
            .checked_sub(FREEBSD_ARM64_KERNBASE)
            .ok_or_else(|| KexecError::InvalidElf("segment vaddr underflow".into()))?;
        let rel = usize::try_from(rel_u64)
            .map_err(|_| KexecError::InvalidElf("segment relative offset overflows usize".into()))?;
        let dst_end = rel
            .checked_add(seg.filesz)
            .ok_or_else(|| KexecError::InvalidElf("relocated destination end overflow".into()))?;
        let src_end = seg
            .offset
            .checked_add(seg.filesz)
            .ok_or_else(|| KexecError::InvalidElf("source file end overflow".into()))?;
        let src = elf_bytes
            .get(seg.offset..src_end)
            .ok_or_else(|| KexecError::InvalidElf("PT_LOAD file slice out of bounds".into()))?;
        let dst = kernel_buf
            .get_mut(rel..dst_end)
            .ok_or_else(|| KexecError::InvalidElf("relocated destination out of bounds".into()))?;
        dst.copy_from_slice(src);
    }

    // Prepare envp, optional dtb, and determine exact metadata segment size.
    let envp_bytes = encode_kenv(params.kenv)?;
    let envp_aligned_len = align_up_checked(envp_bytes.len() as u64, KEXEC_PAGE_SIZE)?;

    let dtb_aligned_len = match params.dtb_bytes {
        Some(dtb) => {
            if dtb.len() < 40 || dtb.len() > FREEBSD_MAX_DTB_BYTES {
                return Err(KexecError::SegmentValidation(format!(
                    "DTB size {} outside 40..={FREEBSD_MAX_DTB_BYTES}",
                    dtb.len()
                )));
            }
            if dtb.get(0..4) != Some(&FDT_MAGIC_BE) {
                return Err(KexecError::SegmentValidation(
                    "DTB missing FDT magic 0xd00dfeed".into(),
                ));
            }
            align_up_checked(dtb.len() as u64, KEXEC_PAGE_SIZE)?
        }
        None => 0,
    };

    let sample_meta = synthesize_preload_metadata(
        FREEBSD_ARM64_KERNBASE,
        kernel_span,
        params.boothowto,
        FREEBSD_ARM64_KERNBASE,
        params.dtb_bytes.map(|_| FREEBSD_ARM64_KERNBASE),
        FREEBSD_ARM64_KERNBASE,
    );
    let modulep_aligned_len = align_up_checked(sample_meta.len() as u64, KEXEC_PAGE_SIZE)?;
    let meta_aligned_len = envp_aligned_len
        .checked_add(dtb_aligned_len)
        .and_then(|v| v.checked_add(modulep_aligned_len))
        .ok_or_else(|| KexecError::SegmentValidation("metadata size overflow".into()))?;

    let total_memsz = (FREEBSD_ARM64_TRAMP_SIZE as u64)
        .checked_add(kernel_aligned_span)
        .and_then(|v| v.checked_add(meta_aligned_len))
        .ok_or_else(|| KexecError::SegmentValidation("total kexec memsz overflow".into()))?;
    if total_memsz > MAX_KEXEC_TOTAL_MEM_BYTES {
        return Err(KexecError::SegmentValidation(format!(
            "total relocated kexec footprint {total_memsz} exceeds {MAX_KEXEC_TOTAL_MEM_BYTES}"
        )));
    }

    // Locate a single vm.phys_segs range containing [tramp | 2MiB-aligned kernel | metadata].
    let mut chosen: Option<(u64, u64, u64, u64)> = None;
    for r in phys_segs {
        if r.start >= r.end {
            continue;
        }
        let Ok(tramp_pa) = align_up_checked(r.start, KEXEC_PAGE_SIZE) else {
            continue;
        };
        let Some(tramp_end) = tramp_pa.checked_add(FREEBSD_ARM64_TRAMP_SIZE as u64) else {
            continue;
        };
        let Ok(kernel_pa) = align_up_checked(tramp_end, FREEBSD_ARM64_KERNEL_ALIGN) else {
            continue;
        };
        let Some(meta_pa) = kernel_pa.checked_add(kernel_aligned_span) else {
            continue;
        };
        let Some(region_end) = meta_pa.checked_add(meta_aligned_len) else {
            continue;
        };
        let ttbr1_span = region_end - kernel_pa;
        if ttbr1_span.saturating_add(LOCORE_SLACK_BYTES) > LOCORE_MAX_TTBR1_SPAN {
            continue;
        }
        if region_end <= r.end {
            chosen = Some((tramp_pa, kernel_pa, meta_pa, region_end));
            break;
        }
    }

    let (tramp_pa, kernel_pa, meta_pa, region_end) = chosen.ok_or_else(|| {
        KexecError::SegmentValidation(format!(
            "no single vm.phys_segs interval fits 2MiB-aligned FreeBSD arm64 kexec image ({kernel_aligned_span} + {meta_aligned_len} bytes)"
        ))
    })?;

    let entry_off = e_entry
        .checked_sub(FREEBSD_ARM64_KERNBASE)
        .ok_or_else(|| KexecError::InvalidElf("entry offset underflow".into()))?;
    let kernel_entry_pa = kernel_pa
        .checked_add(entry_off)
        .ok_or_else(|| KexecError::SegmentValidation("kernel_entry_pa overflow".into()))?;

    let kva_from_pa = |pa: u64| -> Result<u64, KexecError> {
        let off = pa
            .checked_sub(kernel_pa)
            .ok_or_else(|| KexecError::SegmentValidation("PA precedes kernel_pa".into()))?;
        FREEBSD_ARM64_KERNBASE
            .checked_add(off)
            .ok_or_else(|| KexecError::SegmentValidation("KVA overflow".into()))
    };

    let envp_pa = meta_pa;
    let envp_va = kva_from_pa(envp_pa)?;

    let (dtbp_pa, dtbp_va) = if params.dtb_bytes.is_some() {
        let pa = meta_pa
            .checked_add(envp_aligned_len)
            .ok_or_else(|| KexecError::SegmentValidation("dtbp_pa overflow".into()))?;
        (Some(pa), Some(kva_from_pa(pa)?))
    } else {
        (None, None)
    };

    let modulep_off = envp_aligned_len
        .checked_add(dtb_aligned_len)
        .ok_or_else(|| KexecError::SegmentValidation("modulep offset overflow".into()))?;
    let modulep_pa = meta_pa
        .checked_add(modulep_off)
        .ok_or_else(|| KexecError::SegmentValidation("modulep_pa overflow".into()))?;
    let modulep_va = kva_from_pa(modulep_pa)?;
    let kernend_va = kva_from_pa(region_end)?;

    let modulep_bytes = synthesize_preload_metadata(
        FREEBSD_ARM64_KERNBASE,
        kernel_span,
        params.boothowto,
        envp_va,
        dtbp_va,
        kernend_va,
    );

    let meta_usize = usize::try_from(meta_aligned_len)
        .map_err(|_| KexecError::SegmentValidation("metadata size overflows usize".into()))?;
    let mut meta_buf = vec![0u8; meta_usize];
    meta_buf[..envp_bytes.len()].copy_from_slice(&envp_bytes);
    if let Some(dtb) = params.dtb_bytes {
        let dtb_off = envp_aligned_len as usize;
        meta_buf[dtb_off..dtb_off + dtb.len()].copy_from_slice(dtb);
    }
    let mod_off = modulep_off as usize;
    meta_buf[mod_off..mod_off + modulep_bytes.len()].copy_from_slice(&modulep_bytes);

    let tramp_buf = emit_arm64_trampoline_page(modulep_va, kernel_entry_pa);

    let segments = vec![
        Arm64KexecBufferSegment {
            mem_paddr: tramp_pa,
            memsz: FREEBSD_ARM64_TRAMP_SIZE,
            data: tramp_buf,
            vaddr: tramp_pa,
        },
        Arm64KexecBufferSegment {
            mem_paddr: kernel_pa,
            memsz: kernel_aligned_usize,
            data: kernel_buf,
            vaddr: FREEBSD_ARM64_KERNBASE,
        },
        Arm64KexecBufferSegment {
            mem_paddr: meta_pa,
            memsz: meta_usize,
            data: meta_buf,
            vaddr: envp_va,
        },
    ];
    debug_assert!(segments.len() <= KEXEC_SEGMENT_MAX);

    Ok(FreeBsdArm64KexecPlan {
        tramp_pa,
        kernel_pa,
        kernel_entry_pa,
        kernel_span,
        envp_pa,
        envp_va,
        dtbp_pa,
        dtbp_va,
        modulep_pa,
        modulep_va,
        kernend_va,
        segments,
    })
}
