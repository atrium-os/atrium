//! Untrusted PE32+ and ELF64 binary header inspector.
//!
//! Security invariants:
//! - Zero `.unwrap()`, `.expect()`, or unchecked `as` casts on untrusted bytes.
//! - Bounded header reads (`MAX_READ_HEADER = 64 KiB`) and single-file cap
//!   (`MAX_SINGLE_FILE_BYTES = 128 MiB`).
//! - Fail-closed rejection of PE32 (32-bit `0x014c`), non-x86_64 architectures,
//!   Mach-O binaries, scripts, DLLs (as standalone entrypoints), and malformed/
//!   truncated headers.

use std::io::Read;

use peregrinus_manifest::{Mode, Target};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum size of a single standalone binary or extracted file (128 MiB).
pub const MAX_SINGLE_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum number of header bytes read when probing a binary.
pub const MAX_READ_HEADER: usize = 64 * 1024;

const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_FILE_DLL: u16 = 0x2000;
const IMAGE_NT_OPTIONAL_HDR32_MAGIC: u16 = 0x010b;
const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020b;
const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;

const ELFCLASS32: u8 = 1;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EV_CURRENT: u8 = 1;
const ELFOSABI_NONE: u8 = 0;
const ELFOSABI_LINUX: u8 = 3;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;

/// Detected binary container format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeKind {
    Pe32Plus,
    Elf64,
}

/// Result of probing an untrusted binary header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub kind: ProbeKind,
    pub target: Target,
    pub detected_mode: Mode,
    #[serde(default)]
    pub is_dll: bool,
    #[serde(default)]
    pub elf_type: Option<u16>,
}

#[derive(Debug, Error)]
pub enum PeElfError {
    #[error("input file is too short to be a supported executable")]
    TooShort,
    #[error("input file exceeds {MAX_SINGLE_FILE_BYTES} byte limit")]
    TooLarge,
    #[error("unsupported executable format: {0}")]
    UnsupportedFormat(&'static str),
    #[error("truncated header: {0}")]
    Truncated(&'static str),
    #[error("invalid header: {0}")]
    InvalidHeader(&'static str),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn read_u8(bytes: &[u8], off: usize) -> Result<u8, PeElfError> {
    bytes
        .get(off)
        .copied()
        .ok_or(PeElfError::Truncated("unexpected end of header"))
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, PeElfError> {
    let end = off
        .checked_add(2)
        .ok_or(PeElfError::Truncated("u16 offset overflow"))?;
    let slice = bytes
        .get(off..end)
        .ok_or(PeElfError::Truncated("truncated u16 field"))?;
    let arr: [u8; 2] = slice
        .try_into()
        .map_err(|_| PeElfError::Truncated("u16 length mismatch"))?;
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, PeElfError> {
    let end = off
        .checked_add(4)
        .ok_or(PeElfError::Truncated("u32 offset overflow"))?;
    let slice = bytes
        .get(off..end)
        .ok_or(PeElfError::Truncated("truncated u32 field"))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| PeElfError::Truncated("u32 length mismatch"))?;
    Ok(u32::from_le_bytes(arr))
}

fn is_macho_magic(magic4: &[u8]) -> bool {
    matches!(
        magic4,
        [0xfe, 0xed, 0xfa, 0xce]
            | [0xfe, 0xed, 0xfa, 0xcf]
            | [0xce, 0xfa, 0xed, 0xfe]
            | [0xcf, 0xfa, 0xed, 0xfe]
            | [0xca, 0xfe, 0xba, 0xbe]
            | [0xbe, 0xba, 0xfe, 0xca]
    )
}

/// Probe up to `MAX_READ_HEADER` bytes of a binary buffer without panics or unchecked casts.
pub fn probe_bytes(bytes: &[u8]) -> Result<ProbeResult, PeElfError> {
    if bytes.len() < 4 {
        return Err(PeElfError::TooShort);
    }
    let magic4 = bytes.get(0..4).ok_or(PeElfError::TooShort)?;
    if magic4 == b"\x7fELF" {
        return probe_elf64(bytes);
    }
    if bytes.get(0..2) == Some(b"MZ") {
        return probe_pe32_plus(bytes);
    }
    if is_macho_magic(magic4) {
        return Err(PeElfError::UnsupportedFormat(
            "Mach-O binaries are not supported",
        ));
    }
    if bytes.get(0..2) == Some(b"#!") {
        return Err(PeElfError::UnsupportedFormat(
            "shell scripts are not supported",
        ));
    }
    Err(PeElfError::UnsupportedFormat(
        "unrecognized binary magic (expected PE32+ or x86_64 ELF64)",
    ))
}

pub(crate) fn classify_pe32_plus_fields(
    pe_off_u32: u32,
    size_of_opt_u16: u16,
    machine: u16,
    opt_magic: u16,
    subsystem: u16,
    characteristics: u16,
    buf_len: usize,
) -> Result<ProbeResult, &'static str> {
    if buf_len < 64 {
        return Err("DOS header shorter than 64 bytes");
    }
    let pe_off = usize::try_from(pe_off_u32).map_err(|_| "e_lfanew exceeds address space")?;
    if pe_off < 0x40 || pe_off >= MAX_READ_HEADER {
        return Err("e_lfanew out of valid range");
    }
    let sig_end = pe_off.checked_add(4).ok_or("PE signature offset overflow")?;
    let opt = sig_end.checked_add(20).ok_or("COFF header offset overflow")?;
    if opt > buf_len {
        return Err("truncated COFF header");
    }
    match machine {
        IMAGE_FILE_MACHINE_AMD64 => {}
        IMAGE_FILE_MACHINE_I386 => return Err("32-bit x86 PE32 (0x014c) is not supported"),
        _ => return Err("non-x86_64 PE machine architecture"),
    }
    let size_of_opt = usize::from(size_of_opt_u16);
    if size_of_opt < 70 {
        return Err("PE optional header too small for Subsystem");
    }
    let opt_end = opt.checked_add(size_of_opt).ok_or("optional header size overflow")?;
    if opt_end > buf_len {
        return Err("truncated PE optional header");
    }
    if opt_magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return Err("invalid PE optional header magic");
    }
    let detected_mode = match subsystem {
        IMAGE_SUBSYSTEM_WINDOWS_GUI => Mode::Gui,
        IMAGE_SUBSYSTEM_WINDOWS_CUI => Mode::Cli,
        _ => return Err("unsupported PE subsystem (expected GUI=2 or CLI=3)"),
    };
    Ok(ProbeResult {
        kind: ProbeKind::Pe32Plus,
        target: Target::WindowsX86_64,
        detected_mode,
        is_dll: (characteristics & IMAGE_FILE_DLL) != 0,
        elf_type: None,
    })
}

pub(crate) fn classify_elf64_fields(
    ei_class: u8,
    ei_data: u8,
    ei_version: u8,
    ei_osabi: u8,
    e_type: u16,
    e_machine: u16,
    e_ehsize: u16,
) -> Result<ProbeResult, &'static str> {
    if ei_class != ELFCLASS64 {
        return Err(if ei_class == ELFCLASS32 {
            "32-bit ELF32 is not supported"
        } else {
            "invalid ELF class"
        });
    }
    if ei_data != ELFDATA2LSB {
        return Err("big-endian ELF is not supported");
    }
    if ei_version != EV_CURRENT {
        return Err("invalid ELF ident version");
    }
    if ei_osabi != ELFOSABI_NONE && ei_osabi != ELFOSABI_LINUX {
        return Err("non-Linux ELF OSABI is not supported");
    }
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err("ELF must be ET_EXEC or ET_DYN");
    }
    if e_machine != EM_X86_64 {
        return Err("non-x86_64 ELF machine architecture");
    }
    if e_ehsize != 0 && e_ehsize < 64 {
        return Err("invalid ELF64 e_ehsize");
    }
    Ok(ProbeResult {
        kind: ProbeKind::Elf64,
        target: Target::LinuxX86_64,
        detected_mode: Mode::Cli,
        is_dll: false,
        elf_type: Some(e_type),
    })
}

fn probe_pe32_plus(bytes: &[u8]) -> Result<ProbeResult, PeElfError> {
    if bytes.len() < 64 {
        return Err(PeElfError::Truncated("DOS header shorter than 64 bytes"));
    }
    let e_lfanew_u32 = read_u32_le(bytes, 0x3c)?;
    let pe_off = usize::try_from(e_lfanew_u32)
        .map_err(|_| PeElfError::InvalidHeader("e_lfanew exceeds address space"))?;
    if pe_off < 0x40 || pe_off >= MAX_READ_HEADER {
        return Err(PeElfError::InvalidHeader("e_lfanew out of valid range"));
    }
    let sig_end = pe_off
        .checked_add(4)
        .ok_or(PeElfError::InvalidHeader("PE signature offset overflow"))?;
    if bytes.get(pe_off..sig_end) != Some(b"PE\0\0") {
        return Err(PeElfError::InvalidHeader("missing PE\\0\\0 signature"));
    }

    let coff = sig_end;
    let opt = coff
        .checked_add(20)
        .ok_or(PeElfError::InvalidHeader("COFF header offset overflow"))?;
    if opt > bytes.len() {
        return Err(PeElfError::Truncated("truncated COFF header"));
    }

    let machine = read_u16_le(bytes, coff)?;
    match machine {
        IMAGE_FILE_MACHINE_AMD64 => {}
        IMAGE_FILE_MACHINE_I386 => {
            return Err(PeElfError::UnsupportedFormat(
                "32-bit x86 PE32 (0x014c) is not supported",
            ));
        }
        _ => {
            return Err(PeElfError::UnsupportedFormat(
                "non-x86_64 PE machine architecture",
            ));
        }
    }

    let size_of_opt_u16 = read_u16_le(bytes, coff + 16)?;
    let size_of_opt = usize::from(size_of_opt_u16);
    let characteristics = read_u16_le(bytes, coff + 18)?;
    if size_of_opt < 70 {
        return Err(PeElfError::InvalidHeader(
            "PE optional header too small for Subsystem",
        ));
    }
    let opt_end = opt
        .checked_add(size_of_opt)
        .ok_or(PeElfError::InvalidHeader("optional header size overflow"))?;
    if opt_end > bytes.len() {
        return Err(PeElfError::Truncated("truncated PE optional header"));
    }

    let opt_magic = read_u16_le(bytes, opt)?;
    if opt_magic == IMAGE_NT_OPTIONAL_HDR32_MAGIC {
        return Err(PeElfError::UnsupportedFormat(
            "32-bit PE32 optional header (0x010b) is not supported",
        ));
    }
    if opt_magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return Err(PeElfError::InvalidHeader(
            "invalid PE optional header magic",
        ));
    }

    let subsystem_off = opt
        .checked_add(68)
        .ok_or(PeElfError::InvalidHeader("subsystem offset overflow"))?;
    let subsystem = read_u16_le(bytes, subsystem_off)?;
    if subsystem != IMAGE_SUBSYSTEM_WINDOWS_GUI && subsystem != IMAGE_SUBSYSTEM_WINDOWS_CUI {
        return Err(PeElfError::UnsupportedFormat(
            "unsupported PE subsystem (expected GUI=2 or CLI=3)",
        ));
    }

    classify_pe32_plus_fields(
        e_lfanew_u32,
        size_of_opt_u16,
        machine,
        opt_magic,
        subsystem,
        characteristics,
        bytes.len(),
    )
    .map_err(PeElfError::InvalidHeader)
}

fn probe_elf64(bytes: &[u8]) -> Result<ProbeResult, PeElfError> {
    if bytes.len() < 64 {
        return Err(PeElfError::Truncated("ELF64 header shorter than 64 bytes"));
    }
    let ei_class = read_u8(bytes, 4)?;
    if ei_class != ELFCLASS64 {
        if ei_class == ELFCLASS32 {
            return Err(PeElfError::UnsupportedFormat(
                "32-bit ELF32 is not supported",
            ));
        }
        return Err(PeElfError::InvalidHeader("invalid ELF class"));
    }

    let ei_data = read_u8(bytes, 5)?;
    if ei_data != ELFDATA2LSB {
        return Err(PeElfError::UnsupportedFormat(
            "big-endian ELF is not supported",
        ));
    }

    let ei_version = read_u8(bytes, 6)?;
    if ei_version != EV_CURRENT {
        return Err(PeElfError::InvalidHeader("invalid ELF ident version"));
    }

    let ei_osabi = read_u8(bytes, 7)?;
    if ei_osabi != ELFOSABI_NONE && ei_osabi != ELFOSABI_LINUX {
        return Err(PeElfError::UnsupportedFormat(
            "non-Linux ELF OSABI is not supported",
        ));
    }

    let e_type = read_u16_le(bytes, 16)?;
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(PeElfError::UnsupportedFormat(
            "ELF must be ET_EXEC or ET_DYN",
        ));
    }

    let e_machine = read_u16_le(bytes, 18)?;
    if e_machine != EM_X86_64 {
        return Err(PeElfError::UnsupportedFormat(
            "non-x86_64 ELF machine architecture",
        ));
    }

    let e_ehsize = read_u16_le(bytes, 52)?;
    if e_ehsize != 0 && e_ehsize < 64 {
        return Err(PeElfError::InvalidHeader("invalid ELF64 e_ehsize"));
    }

    classify_elf64_fields(ei_class, ei_data, ei_version, ei_osabi, e_type, e_machine, e_ehsize)
        .map_err(PeElfError::InvalidHeader)
}

/// Read up to `MAX_READ_HEADER` bytes from `reader` and probe it.
pub fn probe_reader<R: Read>(
    reader: &mut R,
    file_len: Option<u64>,
) -> Result<ProbeResult, PeElfError> {
    if let Some(len) = file_len {
        if len > MAX_SINGLE_FILE_BYTES {
            return Err(PeElfError::TooLarge);
        }
    }
    let cap = u64::try_from(MAX_READ_HEADER).unwrap_or(65_536);
    let mut buf = Vec::with_capacity(MAX_READ_HEADER.min(4096));
    reader.take(cap).read_to_end(&mut buf)?;
    probe_bytes(&buf)
}
