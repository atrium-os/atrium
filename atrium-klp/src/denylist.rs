//! Unpatchable function denylist, `.klp.nopatch` guard, and AArch64 prologue validation.

use std::collections::HashSet;

use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
use thiserror::Error;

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

#[derive(Debug, Error)]
pub enum DenylistError {
    #[error("function '{0}' is unpatchable: matches denylist prefix '{1}'")]
    PrefixMatch(String, &'static str),
    #[error("function '{0}' is marked unpatchable in .klp.nopatch")]
    NoPatchSection(String),
    #[error("function '{0}' lacks patchable arm64 entry (expected `bti c; nop; nop` or `nop; nop`): {1}")]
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

/// Verify that AArch64 function machine code begins with `bti c; nop; nop` or `nop; nop`.
pub fn validate_arm64_prologue(name: &str, code: &[u8]) -> Result<(), DenylistError> {
    if code.len() < 8 {
        return Err(DenylistError::BadPrologue(
            name.to_owned(),
            format!("function size {} < 8 bytes", code.len()),
        ));
    }
    let w0 = u32::from_le_bytes(code[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(code[4..8].try_into().unwrap());
    if w0 == ARM64_NOP && w1 == ARM64_NOP {
        return Ok(());
    }
    if w0 == ARM64_BTI_C {
        if code.len() < 12 {
            return Err(DenylistError::BadPrologue(
                name.to_owned(),
                format!("bti c function size {} < 12 bytes", code.len()),
            ));
        }
        let w2 = u32::from_le_bytes(code[8..12].try_into().unwrap());
        if w1 == ARM64_NOP && w2 == ARM64_NOP {
            return Ok(());
        }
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

pub fn validate_patchable_function(
    name: &str,
    section_name: &str,
    code: &[u8],
    nopatch_syms: &HashSet<String>,
) -> Result<(), DenylistError> {
    check_symbol_prefix(name)?;
    if section_name == ".klp.nopatch"
        || section_name.starts_with(".klp.nopatch.")
        || nopatch_syms.contains(name)
    {
        return Err(DenylistError::NoPatchSection(name.to_owned()));
    }
    validate_arm64_prologue(name, code)?;
    Ok(())
}
