//! Unpatchable function denylist, `.klp.nopatch` guard, and target prologue validation.

use std::collections::HashSet;

use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
use thiserror::Error;

use crate::abi::KlpArch;

pub const DENYLIST_PREFIXES: &[&str] = &[
    "klp_",
    "stack_save",
    "unwind_frame",
    "cpu_switch",
    "pmap_change_prot",
    "atrium_ksig_",
    "handle_el1",
];

pub const ARM64_BTI_C: u32 = 0xd503_245f;
pub const ARM64_NOP: u32 = 0xd503_201f;

pub const X86_ENDBR64: [u8; 4] = [0xf3, 0x0f, 0x1e, 0xfa];
pub const X86_NOP5_VARIANTS: [[u8; 5]; 4] = [
    [0x0f, 0x1f, 0x44, 0x00, 0x00],
    [0x0f, 0x1f, 0x44, 0x00, 0x08],
    [0x66, 0x66, 0x66, 0x66, 0x90],
    [0x90, 0x90, 0x90, 0x90, 0x90],
];

#[derive(Debug, Error)]
pub enum DenylistError {
    #[error("function '{0}' is unpatchable: matches denylist prefix '{1}'")]
    PrefixMatch(String, &'static str),
    #[error("function '{0}' is marked unpatchable in .klp.nopatch")]
    NoPatchSection(String),
    #[error("function '{0}' lacks patchable entry prologue: {1}")]
    BadPrologue(String, String),
}

pub fn check_symbol_prefix(name: &str) -> Result<(), DenylistError> {
    for &prefix in DENYLIST_PREFIXES {
        if name.starts_with(prefix) {
            return Err(DenylistError::PrefixMatch(name.to_owned(), prefix));
        }
    }
    Ok(())
}

/// Collect any function names referenced by `.klp.nopatch` sections in an ELF object.
pub fn collect_nopatch_symbols(obj: &object::File<'_>) -> HashSet<String> {
    let mut set = HashSet::new();
    for sec in obj.sections() {
        let Ok(sec_name) = sec.name() else {
            continue;
        };
        if sec_name == ".klp.nopatch" || sec_name.starts_with(".klp.nopatch.") {
            // Any symbol defined directly inside `.klp.nopatch`
            for sym in obj.symbols() {
                if sym.section_index() == Some(sec.index()) {
                    if let Ok(n) = sym.name() {
                        if !n.is_empty() && !n.starts_with('$') {
                            set.insert(n.to_owned());
                        }
                    }
                }
            }
            // Any symbol referenced by relocations in `.klp.nopatch`
            for (_off, reloc) in sec.relocations() {
                if let RelocationTarget::Symbol(sym_idx) = reloc.target() {
                    if let Ok(sym) = obj.symbol_by_index(sym_idx) {
                        if let Ok(n) = sym.name() {
                            if let Some(stripped) = n.strip_prefix(".text.") {
                                set.insert(stripped.to_owned());
                            } else if !n.is_empty() && !n.starts_with('$') {
                                set.insert(n.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    set
}

pub(crate) fn valid_arm64_prologue_bytes(code: &[u8]) -> bool {
    if code.len() < 8 {
        return false;
    }
    let w0 = u32::from_le_bytes([code[0], code[1], code[2], code[3]]);
    let w1 = u32::from_le_bytes([code[4], code[5], code[6], code[7]]);
    if w0 == ARM64_NOP && w1 == ARM64_NOP {
        return true;
    }
    if w0 == ARM64_BTI_C && code.len() >= 12 {
        let w2 = u32::from_le_bytes([code[8], code[9], code[10], code[11]]);
        return w1 == ARM64_NOP && w2 == ARM64_NOP;
    }
    false
}

pub(crate) fn valid_x86_64_prologue_bytes(code: &[u8]) -> bool {
    if code.len() < 6 {
        return false;
    }
    let nop_off = if code[0..4] == X86_ENDBR64 {
        if code.len() < 10 {
            return false;
        }
        4
    } else {
        0
    };
    let slot = &code[nop_off..nop_off + 5];
    X86_NOP5_VARIANTS.iter().any(|v| v.as_slice() == slot)
}

/// Verify that AArch64 function machine code begins with `bti c; nop; nop` or `nop; nop`.
pub fn validate_arm64_prologue(name: &str, code: &[u8]) -> Result<(), DenylistError> {
    if valid_arm64_prologue_bytes(code) {
        return Ok(());
    }
    if code.len() < 8 {
        return Err(DenylistError::BadPrologue(
            name.to_owned(),
            format!("function size {} < 8 bytes", code.len()),
        ));
    }
    let w0 = u32::from_le_bytes(code[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(code[4..8].try_into().unwrap());
    if w0 == ARM64_BTI_C {
        if code.len() < 12 {
            return Err(DenylistError::BadPrologue(
                name.to_owned(),
                format!("bti c function size {} < 12 bytes", code.len()),
            ));
        }
        let w2 = u32::from_le_bytes(code[8..12].try_into().unwrap());
        return Err(DenylistError::BadPrologue(
            name.to_owned(),
            format!("got [0x{w0:08x}, 0x{w1:08x}, 0x{w2:08x}]"),
        ));
    }
    Err(DenylistError::BadPrologue(
        name.to_owned(),
        format!("got [0x{w0:08x}, 0x{w1:08x}]"),
    ))
}

/// Verify that x86_64 function machine code begins with a recognized 5-byte NOP
/// (or `endbr64` followed by a 5-byte NOP) plus at least 1 body instruction byte.
pub fn validate_x86_64_prologue(name: &str, code: &[u8]) -> Result<(), DenylistError> {
    if valid_x86_64_prologue_bytes(code) {
        return Ok(());
    }
    if code.len() < 6 {
        return Err(DenylistError::BadPrologue(
            name.to_owned(),
            format!("function size {} < 6 bytes", code.len()),
        ));
    }
    let nop_off = if code[0..4] == X86_ENDBR64 {
        if code.len() < 10 {
            return Err(DenylistError::BadPrologue(
                name.to_owned(),
                format!("endbr64 function size {} < 10 bytes", code.len()),
            ));
        }
        4
    } else {
        0
    };
    let slot = &code[nop_off..nop_off + 5];
    Err(DenylistError::BadPrologue(
        name.to_owned(),
        format!(
            "expected 5-byte nop at +{nop_off}, got [{:02x} {:02x} {:02x} {:02x} {:02x}]",
            slot[0], slot[1], slot[2], slot[3], slot[4]
        ),
    ))
}

pub fn validate_patchable_function_for_arch(
    name: &str,
    section_name: &str,
    code: &[u8],
    nopatch_syms: &HashSet<String>,
    arch: KlpArch,
) -> Result<(), DenylistError> {
    check_symbol_prefix(name)?;
    if section_name == ".klp.nopatch"
        || section_name.starts_with(".klp.nopatch.")
        || nopatch_syms.contains(name)
    {
        return Err(DenylistError::NoPatchSection(name.to_owned()));
    }
    match arch {
        KlpArch::Aarch64 => validate_arm64_prologue(name, code)?,
        KlpArch::X86_64 => validate_x86_64_prologue(name, code)?,
    }
    Ok(())
}

pub fn validate_patchable_function(
    name: &str,
    section_name: &str,
    code: &[u8],
    nopatch_syms: &HashSet<String>,
) -> Result<(), DenylistError> {
    validate_patchable_function_for_arch(name, section_name, code, nopatch_syms, KlpArch::Aarch64)
}
