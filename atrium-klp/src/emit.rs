//! `.klp.ko` (`ET_DYN` AArch64) emitter: resolves target symbols against
//! `--target-elf`, links bundled `.text.*`/`.rodata.*` via `ld.lld`, and populates
//! `.klp.funcs`, `.klp.reloc`, and `.klp.name`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use object::elf;
use object::read::elf::{ElfFile64, ProgramHeader};
use object::write::{
    Object as WriteObject, Relocation as WriteRelocation, SectionId as WriteSectionId,
    StandardSection, Symbol as WriteSymbol, SymbolId as WriteSymbolId, SymbolSection,
};
use object::{
    BinaryFormat, Endianness, LittleEndian, Object, ObjectSection, ObjectSymbol,
    RelocationFlags, SectionFlags, SectionKind, SymbolFlags, SymbolKind, SymbolScope,
};
use tempfile::TempDir;
use thiserror::Error;

use crate::abi::{
    copy_cstr_padded, KlpArch, KlpFuncDesc, KlpRelocDesc, KLP_FUNCS_SEC, KLP_FUNC_DESC_MAGIC,
    KLP_FUNC_DESC_VERSION, KLP_RELOC_SEC, KLP_SELF_TARGET_OBJ,
};
use crate::diff::{reloc_pc_bias, DiffResult, ExtractedRelocTarget};

#[derive(Debug, Error)]
pub enum EmitError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid identifier/name: {0}")]
    InvalidName(String),
    #[error("target ELF error: {0}")]
    TargetElf(String),
    #[error("unresolved symbol '{sym}' in target ELF '{target}'")]
    UnresolvedTargetSymbol { sym: String, target: String },
    #[error("ambiguous static symbol '{sym}' in target ELF '{target}': {detail}")]
    AmbiguousTargetSymbol {
        sym: String,
        target: String,
        detail: String,
    },
    #[error("object writer error: {0}")]
    ObjectWrite(String),
    #[error("ld.lld failed: {0}")]
    Linker(String),
    #[error("linked .klp.ko verification error: {0}")]
    LinkedOutput(String),
}

pub fn validate_patch_name(name: &str) -> Result<(), EmitError> {
    if name.is_empty() || name.len() >= 64 {
        return Err(EmitError::InvalidName(format!(
            "patch name '{name}' length {} must be 1..=63",
            name.len()
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err(EmitError::InvalidName(format!(
            "patch name '{name}' must match [a-zA-Z0-9._:-]"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct TargetSymEntry {
    is_local: bool,
    address: u64,
    size: u64,
    sympos_among_same_name: u64,
    file_hint: Option<String>,
}

struct TargetSymbolIndex {
    target_name: String,
    by_name: HashMap<String, Vec<TargetSymEntry>>,
}

impl TargetSymbolIndex {
    fn parse(target_elf_bytes: &[u8], target_name: &str) -> Result<Self, EmitError> {
        let obj = object::File::parse(target_elf_bytes)
            .map_err(|e| EmitError::TargetElf(format!("failed to parse {target_name}: {e}")))?;

        let mut by_name: HashMap<String, Vec<TargetSymEntry>> = HashMap::new();
        let mut current_file: Option<String> = None;

        for sym in obj.symbols().chain(obj.dynamic_symbols()) {
            if sym.kind() == SymbolKind::File {
                if let Ok(fname) = sym.name() {
                    current_file = Some(fname.to_owned());
                }
                continue;
            }
            if !sym.is_definition() {
                continue;
            }
            let Ok(name) = sym.name() else {
                continue;
            };
            if name.is_empty() || name.starts_with('$') {
                continue;
            }
            let is_local = sym.scope() == SymbolScope::Compilation;
            let list = by_name.entry(name.to_owned()).or_default();
            // Avoid duplicate entry if same global appears in both .symtab and .dynsym
            if !is_local
                && list
                    .iter()
                    .any(|e| !e.is_local && e.address == sym.address())
            {
                continue;
            }
            let sympos = (list.len() as u64) + 1;
            list.push(TargetSymEntry {
                is_local,
                address: sym.address(),
                size: sym.size(),
                sympos_among_same_name: sympos,
                file_hint: if is_local { current_file.clone() } else { None },
            });
        }

        Ok(Self {
            target_name: target_name.to_owned(),
            by_name,
        })
    }

    fn resolve(
        &self,
        sym_name: &str,
        prefer_local: bool,
        expected_size: u64,
        file_hint: Option<&str>,
    ) -> Result<(u64, u64), EmitError> {
        let Some(entries) = self.by_name.get(sym_name) else {
            return Err(EmitError::UnresolvedTargetSymbol {
                sym: sym_name.to_owned(),
                target: self.target_name.clone(),
            });
        };

        if entries.len() == 1 {
            let e = &entries[0];
            let sympos = if e.is_local {
                e.sympos_among_same_name
            } else {
                0
            };
            return Ok((sympos, e.size));
        }

        if !prefer_local {
            let globals: Vec<&TargetSymEntry> = entries.iter().filter(|e| !e.is_local).collect();
            if globals.len() == 1 {
                return Ok((0, globals[0].size));
            }
        }

        let mut candidates: Vec<&TargetSymEntry> = if prefer_local {
            entries.iter().filter(|e| e.is_local).collect()
        } else {
            entries.iter().collect()
        };

        if let Some(hint) = file_hint {
            let hint_base = Path::new(hint)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(hint);
            let narrowed: Vec<&TargetSymEntry> = candidates
                .iter()
                .copied()
                .filter(|e| {
                    e.file_hint
                        .as_deref()
                        .and_then(|f| Path::new(f).file_name().and_then(|s| s.to_str()))
                        == Some(hint_base)
                })
                .collect();
            if !narrowed.is_empty() {
                candidates = narrowed;
            }
        }

        if candidates.len() > 1 && expected_size > 0 {
            let narrowed: Vec<&TargetSymEntry> = candidates
                .iter()
                .copied()
                .filter(|e| e.size == expected_size)
                .collect();
            if !narrowed.is_empty() {
                candidates = narrowed;
            }
        }

        if candidates.len() == 1 {
            let e = candidates[0];
            let sympos = if e.is_local {
                e.sympos_among_same_name
            } else {
                0
            };
            return Ok((sympos, e.size));
        }

        Err(EmitError::AmbiguousTargetSymbol {
            sym: sym_name.to_owned(),
            target: self.target_name.clone(),
            detail: format!("{} matching definitions found", candidates.len()),
        })
    }
}

struct PendingReloc {
    anchor_sym: String,
    offset_in_slice: u64,
    sym_name: String,
    sympos: u64,
    addend: i64,
    r_type: u32,
}

struct PendingSelfReloc {
    anchor_sym: String,
    offset_in_slice: u64,
    target_anchor_sym: String,
    target_offset_in_anchor: i64,
    r_type: u32,
}

#[derive(Clone)]
struct BundledAnchor {
    sym_id: WriteSymbolId,
    sym_name: String,
    base_addr_in_unit_sec: u64,
}

pub fn find_ld_lld() -> Result<PathBuf, EmitError> {
    if let Ok(p) = std::env::var("LLD_PATH") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Ok(pb);
        }
    }
    for cand in [
        "/opt/homebrew/opt/lld/bin/ld.lld",
        "/usr/local/opt/lld/bin/ld.lld",
        "/opt/homebrew/bin/ld.lld",
        "/usr/bin/ld.lld",
    ] {
        let pb = PathBuf::from(cand);
        if pb.is_file() {
            return Ok(pb);
        }
    }
    if let Ok(out) = Command::new("which").arg("ld.lld").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !s.is_empty() {
                return Ok(PathBuf::from(s));
            }
        }
    }
    Err(EmitError::Linker(
        "ld.lld not found (install Homebrew lld or set LLD_PATH)".into(),
    ))
}

pub fn emit_klp_module(
    diff: &DiffResult,
    target_elf_path: &Path,
    target_name: &str,
    patch_name: &str,
    output_path: &Path,
) -> Result<(), EmitError> {
    emit_klp_module_for_arch(diff, target_elf_path, target_name, patch_name, output_path, None)
}

pub fn emit_klp_module_for_arch(
    diff: &DiffResult,
    target_elf_path: &Path,
    target_name: &str,
    patch_name: &str,
    output_path: &Path,
    expected_arch: Option<KlpArch>,
) -> Result<(), EmitError> {
    validate_patch_name(patch_name)?;
    let _ = copy_cstr_padded::<64>(target_name).map_err(EmitError::InvalidName)?;

    let target_bytes = fs::read(target_elf_path)?;
    let target_arch = KlpArch::detect_from_elf_bytes(&target_bytes)
        .map_err(|e| EmitError::TargetElf(format!("{target_name}: {e}")))?;
    if let Some(exp) = expected_arch {
        if target_arch != exp {
            return Err(EmitError::TargetElf(format!(
                "target ELF '{target_name}' architecture is {}, expected {}",
                target_arch.as_str(),
                exp.as_str()
            )));
        }
    }
    if target_arch != diff.arch {
        return Err(EmitError::TargetElf(format!(
            "architecture mismatch: diff objects are {}, target ELF '{target_name}' is {}",
            diff.arch.as_str(),
            target_arch.as_str()
        )));
    }

    let target_index = TargetSymbolIndex::parse(&target_bytes, target_name)?;

    let mut out_obj = WriteObject::new(
        BinaryFormat::Elf,
        target_arch.object_arch(),
        Endianness::Little,
    );
    let text_align = if target_arch == KlpArch::X86_64 { 16 } else { 4 };

    // Track bundled slices keyed by `(unit_id, orig_section_index, addr_in_sec)` for
    // functions, and `(unit_id, orig_section_index)` for rodata sections.
    let mut bundled_fn_map: HashMap<(usize, usize, u64), BundledAnchor> = HashMap::new();
    let mut bundled_ro_map: HashMap<(usize, usize), BundledAnchor> = HashMap::new();

    struct OutSliceMeta {
        out_sec_id: WriteSectionId,
        anchor_sym: String,
    }
    let mut changed_meta: Vec<(OutSliceMeta, u64, Option<&str>, u64)> = Vec::new();
    let mut extra_meta: Vec<OutSliceMeta> = Vec::new();
    let mut ro_meta: Vec<OutSliceMeta> = Vec::new();

    // 1. Add changed function sections
    for (idx, cp) in diff.changed_functions.iter().enumerate() {
        let (target_sympos, target_size) = target_index.resolve(
            &cp.patched.name,
            cp.base_is_local,
            cp.base_size,
            cp.patched.source_file_hint.as_deref(),
        )?;
        let sec_name = format!(".text.klp.{idx}");
        let sec_id = out_obj.add_section(vec![], sec_name.into_bytes(), SectionKind::Text);
        out_obj
            .section_mut(sec_id)
            .set_data(cp.patched.code.clone(), text_align);

        let anchor_sym = format!("__klp_fn_{idx}");
        let sym_id = out_obj.add_symbol(WriteSymbol {
            name: anchor_sym.clone().into_bytes(),
            value: 0,
            size: cp.patched.size,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(sec_id),
            flags: SymbolFlags::None,
        });

        bundled_fn_map.insert(
            (
                cp.patched.unit_id,
                cp.patched.section_index,
                cp.patched.addr_in_sec,
            ),
            BundledAnchor {
                sym_id,
                sym_name: anchor_sym.clone(),
                base_addr_in_unit_sec: cp.patched.addr_in_sec,
            },
        );
        let old_size = if target_size > 0 {
            target_size
        } else {
            cp.base_size
        };
        changed_meta.push((
            OutSliceMeta {
                out_sec_id: sec_id,
                anchor_sym,
            },
            target_sympos,
            cp.patched.source_file_hint.as_deref(),
            old_size,
        ));
    }

    // 2. Add new helper function sections
    for (idx, ef) in diff.extra_functions.iter().enumerate() {
        let sec_name = format!(".text.klp.helper.{idx}");
        let sec_id = out_obj.add_section(vec![], sec_name.into_bytes(), SectionKind::Text);
        out_obj
            .section_mut(sec_id)
            .set_data(ef.code.clone(), text_align);

        let anchor_sym = format!("__klp_helper_{idx}");
        let sym_id = out_obj.add_symbol(WriteSymbol {
            name: anchor_sym.clone().into_bytes(),
            value: 0,
            size: ef.size,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(sec_id),
            flags: SymbolFlags::None,
        });

        bundled_fn_map.insert(
            (ef.unit_id, ef.section_index, ef.addr_in_sec),
            BundledAnchor {
                sym_id,
                sym_name: anchor_sym.clone(),
                base_addr_in_unit_sec: ef.addr_in_sec,
            },
        );
        extra_meta.push(OutSliceMeta {
            out_sec_id: sec_id,
            anchor_sym,
        });
    }

    // 3. Add bundled `.rodata.*` sections
    for (idx, ro) in diff.bundled_rodata.iter().enumerate() {
        let sec_name = format!(".rodata.klp.{idx}");
        let sec_id =
            out_obj.add_section(vec![], sec_name.into_bytes(), SectionKind::ReadOnlyData);
        out_obj
            .section_mut(sec_id)
            .set_data(ro.data.clone(), ro.align.max(8));

        let anchor_sym = format!("__klp_rodata_{idx}");
        let sym_id = out_obj.add_symbol(WriteSymbol {
            name: anchor_sym.clone().into_bytes(),
            value: 0,
            size: ro.data.len() as u64,
            kind: SymbolKind::Data,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(sec_id),
            flags: SymbolFlags::None,
        });

        bundled_ro_map.insert(
            (ro.unit_id, ro.section_index),
            BundledAnchor {
                sym_id,
                sym_name: anchor_sym.clone(),
                base_addr_in_unit_sec: 0,
            },
        );
        ro_meta.push(OutSliceMeta {
            out_sec_id: sec_id,
            anchor_sym,
        });
    }

    // 4. Route relocations: internal -> `patch_code.o` ELF reloc (or `__klp_self__`
    // for x86_64 kernel-model absolute relocs forbidden in ET_DYN); external -> `.klp.reloc`
    let mut pending_relocs: Vec<PendingReloc> = Vec::new();
    let mut pending_self_relocs: Vec<PendingSelfReloc> = Vec::new();

    let is_x86_abs_in_dyn = |r_type: u32| -> bool {
        target_arch == KlpArch::X86_64
            && matches!(
                r_type,
                elf::R_X86_64_32S | elf::R_X86_64_32 | elf::R_X86_64_64
            )
    };

    let mut route_relocs = |unit_id: usize,
                            file_hint: Option<&str>,
                            out_sec_id: WriteSectionId,
                            anchor_sym: &str,
                            relocs: &[crate::diff::ExtractedReloc]|
     -> Result<(), EmitError> {
        for r in relocs {
            let pc_bias = reloc_pc_bias(target_arch, r.r_type);
            match &r.target {
                ExtractedRelocTarget::LocalSection {
                    section_index,
                    section_name,
                    offset_in_section,
                    symbol_name,
                    is_local,
                    st_size,
                    sym_addend,
                } => {
                    if section_name.starts_with(".rodata") {
                        if let Some(anchor) = bundled_ro_map.get(&(unit_id, *section_index)) {
                            let target_off = offset_in_section
                                .saturating_sub(anchor.base_addr_in_unit_sec as i64);
                            if is_x86_abs_in_dyn(r.r_type) {
                                pending_self_relocs.push(PendingSelfReloc {
                                    anchor_sym: anchor_sym.to_owned(),
                                    offset_in_slice: r.offset_in_slice,
                                    target_anchor_sym: anchor.sym_name.clone(),
                                    target_offset_in_anchor: target_off,
                                    r_type: r.r_type,
                                });
                            } else {
                                out_obj
                                    .add_relocation(
                                        out_sec_id,
                                        WriteRelocation {
                                            offset: r.offset_in_slice,
                                            symbol: anchor.sym_id,
                                            addend: target_off.saturating_sub(pc_bias),
                                            flags: RelocationFlags::Elf { r_type: r.r_type },
                                        },
                                    )
                                    .map_err(|e| EmitError::ObjectWrite(e.to_string()))?;
                            }
                            continue;
                        }
                    } else if section_name.starts_with(".text") {
                        let key = (unit_id, *section_index, (*offset_in_section).max(0) as u64);
                        if let Some(anchor) = bundled_fn_map.get(&key) {
                            if is_x86_abs_in_dyn(r.r_type) {
                                pending_self_relocs.push(PendingSelfReloc {
                                    anchor_sym: anchor_sym.to_owned(),
                                    offset_in_slice: r.offset_in_slice,
                                    target_anchor_sym: anchor.sym_name.clone(),
                                    target_offset_in_anchor: 0,
                                    r_type: r.r_type,
                                });
                            } else {
                                out_obj
                                    .add_relocation(
                                        out_sec_id,
                                        WriteRelocation {
                                            offset: r.offset_in_slice,
                                            symbol: anchor.sym_id,
                                            addend: -pc_bias,
                                            flags: RelocationFlags::Elf { r_type: r.r_type },
                                        },
                                    )
                                    .map_err(|e| EmitError::ObjectWrite(e.to_string()))?;
                            }
                            continue;
                        }
                    }

                    let Some(sname) = symbol_name else {
                        return Err(EmitError::TargetElf(format!(
                            "anonymous relocation into '{section_name}' cannot be resolved against {target_name}"
                        )));
                    };
                    let (sympos, _) =
                        target_index.resolve(sname, *is_local, *st_size, file_hint)?;
                    pending_relocs.push(PendingReloc {
                        anchor_sym: anchor_sym.to_owned(),
                        offset_in_slice: r.offset_in_slice,
                        sym_name: sname.clone(),
                        sympos,
                        addend: *sym_addend,
                        r_type: r.r_type,
                    });
                }
                ExtractedRelocTarget::ExternalSymbol {
                    name,
                    is_local,
                    st_size,
                    addend,
                } => {
                    let (sympos, _) =
                        target_index.resolve(name, *is_local, *st_size, file_hint)?;
                    pending_relocs.push(PendingReloc {
                        anchor_sym: anchor_sym.to_owned(),
                        offset_in_slice: r.offset_in_slice,
                        sym_name: name.clone(),
                        sympos,
                        addend: *addend,
                        r_type: r.r_type,
                    });
                }
            }
        }
        Ok(())
    };

    for (idx, cp) in diff.changed_functions.iter().enumerate() {
        let meta = &changed_meta[idx];
        route_relocs(
            cp.patched.unit_id,
            meta.2,
            meta.0.out_sec_id,
            &meta.0.anchor_sym,
            &cp.patched.relocs,
        )?;
    }
    for (idx, ef) in diff.extra_functions.iter().enumerate() {
        let meta = &extra_meta[idx];
        route_relocs(
            ef.unit_id,
            ef.source_file_hint.as_deref(),
            meta.out_sec_id,
            &meta.anchor_sym,
            &ef.relocs,
        )?;
    }
    for (idx, ro) in diff.bundled_rodata.iter().enumerate() {
        let meta = &ro_meta[idx];
        route_relocs(
            ro.unit_id,
            None,
            meta.out_sec_id,
            &meta.anchor_sym,
            &ro.relocs,
        )?;
    }

    // 5. Add `.klp.name`, `.klp.funcs`, and `.klp.reloc` placeholder sections
    let name_sec = out_obj.add_section(vec![], b".klp.name".to_vec(), SectionKind::ReadOnlyData);
    let mut name_bytes = patch_name.as_bytes().to_vec();
    name_bytes.push(0);
    out_obj.section_mut(name_sec).set_data(name_bytes, 1);

    let funcs_sec = out_obj.add_section(vec![], KLP_FUNCS_SEC.as_bytes().to_vec(), SectionKind::ReadOnlyData);
    out_obj
        .section_mut(funcs_sec)
        .set_data(vec![0u8; diff.changed_functions.len() * 240], 8);

    let total_reloc_count = pending_relocs.len() + pending_self_relocs.len();
    let reloc_sec = out_obj.add_section(vec![], KLP_RELOC_SEC.as_bytes().to_vec(), SectionKind::ReadOnlyData);
    out_obj
        .section_mut(reloc_sec)
        .set_data(vec![0u8; total_reloc_count * 224], 8);

    // Ensure non-executable stack note is present
    let _gnu_stack = out_obj.section_id(StandardSection::Data);

    let obj_bytes = out_obj
        .write()
        .map_err(|e| EmitError::ObjectWrite(e.to_string()))?;

    let tmp_dir = TempDir::new()?;
    let tmp_obj_path = tmp_dir.path().join("patch_code.o");
    let tmp_linked_path = tmp_dir.path().join("linked.klp.ko");
    fs::write(&tmp_obj_path, obj_bytes)?;

    // 6. Link via ld.lld -> ET_DYN shared object
    let ld_lld = find_ld_lld()?;
    let status = Command::new(&ld_lld)
        .arg("-m")
        .arg(target_arch.ld_emulation())
        .arg("-shared")
        .arg("-Bsymbolic")
        .arg("-znotext")
        .arg("-znorelro")
        .arg("-z")
        .arg("max-page-size=4096")
        .arg("-z")
        .arg("common-page-size=4096")
        .arg("--image-base=0")
        .arg(&tmp_obj_path)
        .arg("-o")
        .arg(&tmp_linked_path)
        .output()?;

    if !status.status.success() {
        return Err(EmitError::Linker(format!(
            "exit {:?}: {}",
            status.status.code(),
            String::from_utf8_lossy(&status.stderr)
        )));
    }

    let mut linked_bytes = fs::read(&tmp_linked_path)?;

    // 7. Compute image-relative addresses & overwrite `.klp.funcs` + `.klp.reloc` in place
    let (funcs_off, funcs_size, reloc_off, reloc_size, funcs_payload, reloc_payload) = {
        let elf = ElfFile64::<LittleEndian>::parse(linked_bytes.as_slice())
            .map_err(|e| EmitError::LinkedOutput(e.to_string()))?;

        let endian = LittleEndian;
        let phdrs = elf
            .elf_program_headers()
            .iter()
            .filter(|p| p.p_type(endian) == object::elf::PT_LOAD)
            .collect::<Vec<_>>();
        let base_vaddr = phdrs
            .iter()
            .map(|p| p.p_vaddr(endian) & !0xfff)
            .min()
            .ok_or_else(|| EmitError::LinkedOutput("no PT_LOAD segments in linked .klp.ko".into()))?;

        let mut sym_addrs: HashMap<String, u64> = HashMap::new();
        for sym in elf.symbols() {
            if let Ok(name) = sym.name() {
                if name.starts_with("__klp_") {
                    sym_addrs.insert(name.to_owned(), sym.address());
                }
            }
        }

        let target_obj_bytes = copy_cstr_padded::<64>(target_name).map_err(EmitError::InvalidName)?;

        let mut funcs_buf = Vec::with_capacity(diff.changed_functions.len() * 240);
        for (idx, cp) in diff.changed_functions.iter().enumerate() {
            let meta = &changed_meta[idx];
            let vaddr = sym_addrs.get(&meta.0.anchor_sym).copied().ok_or_else(|| {
                EmitError::LinkedOutput(format!(
                    "missing anchor symbol '{}' in linked .klp.ko",
                    meta.0.anchor_sym
                ))
            })?;
            let desc = KlpFuncDesc {
                magic: KLP_FUNC_DESC_MAGIC,
                version: KLP_FUNC_DESC_VERSION,
                target_obj: target_obj_bytes,
                old_name: copy_cstr_padded::<128>(&cp.patched.name)
                    .map_err(EmitError::InvalidName)?,
                old_sympos: meta.1,
                new_addr: vaddr.checked_sub(base_vaddr).ok_or_else(|| {
                    EmitError::LinkedOutput("func vaddr below base_vaddr".into())
                })?,
                old_size: meta.3,
                new_size: cp.patched.size,
                flags: 0,
                reserved: 0,
            };
            funcs_buf.extend_from_slice(&desc.to_le_bytes());
        }

        let mut reloc_buf = Vec::with_capacity(total_reloc_count * 224);
        for pr in &pending_relocs {
            let vaddr = sym_addrs.get(&pr.anchor_sym).copied().ok_or_else(|| {
                EmitError::LinkedOutput(format!(
                    "missing anchor symbol '{}' for reloc in linked .klp.ko",
                    pr.anchor_sym
                ))
            })?;
            let patch_offset = vaddr
                .checked_add(pr.offset_in_slice)
                .and_then(|v| v.checked_sub(base_vaddr))
                .ok_or_else(|| EmitError::LinkedOutput("reloc patch_offset overflow".into()))?;
            let desc = KlpRelocDesc {
                target_obj: target_obj_bytes,
                sym_name: copy_cstr_padded::<128>(&pr.sym_name).map_err(EmitError::InvalidName)?,
                sympos: pr.sympos,
                patch_offset,
                addend: pr.addend,
                reloc_type: pr.r_type,
                reserved: 0,
            };
            reloc_buf.extend_from_slice(&desc.to_le_bytes());
        }
        let self_obj_bytes =
            copy_cstr_padded::<64>(KLP_SELF_TARGET_OBJ).map_err(EmitError::InvalidName)?;
        let self_sym_bytes =
            copy_cstr_padded::<128>(KLP_SELF_TARGET_OBJ).map_err(EmitError::InvalidName)?;
        for psr in &pending_self_relocs {
            let vaddr = sym_addrs.get(&psr.anchor_sym).copied().ok_or_else(|| {
                EmitError::LinkedOutput(format!(
                    "missing anchor symbol '{}' for self-reloc in linked .klp.ko",
                    psr.anchor_sym
                ))
            })?;
            let target_vaddr = sym_addrs
                .get(&psr.target_anchor_sym)
                .copied()
                .ok_or_else(|| {
                    EmitError::LinkedOutput(format!(
                        "missing target anchor symbol '{}' for self-reloc in linked .klp.ko",
                        psr.target_anchor_sym
                    ))
                })?;
            let patch_offset = vaddr
                .checked_add(psr.offset_in_slice)
                .and_then(|v| v.checked_sub(base_vaddr))
                .ok_or_else(|| EmitError::LinkedOutput("self-reloc patch_offset overflow".into()))?;
            let target_rel = target_vaddr.checked_sub(base_vaddr).ok_or_else(|| {
                EmitError::LinkedOutput("self-reloc target vaddr below base_vaddr".into())
            })?;
            let addend = (target_rel as i64)
                .checked_add(psr.target_offset_in_anchor)
                .ok_or_else(|| EmitError::LinkedOutput("self-reloc addend overflow".into()))?;
            let desc = KlpRelocDesc {
                target_obj: self_obj_bytes,
                sym_name: self_sym_bytes,
                sympos: 0,
                patch_offset,
                addend,
                reloc_type: psr.r_type,
                reserved: 0,
            };
            reloc_buf.extend_from_slice(&desc.to_le_bytes());
        }

        let f_sec = elf
            .section_by_name(KLP_FUNCS_SEC)
            .ok_or_else(|| EmitError::LinkedOutput("missing .klp.funcs section".into()))?;
        let (f_off, f_sz) = f_sec
            .file_range()
            .ok_or_else(|| EmitError::LinkedOutput(".klp.funcs has no file range".into()))?;

        let r_sec = elf
            .section_by_name(KLP_RELOC_SEC)
            .ok_or_else(|| EmitError::LinkedOutput("missing .klp.reloc section".into()))?;
        let (r_off, r_sz) = r_sec
            .file_range()
            .ok_or_else(|| EmitError::LinkedOutput(".klp.reloc has no file range".into()))?;

        (
            f_off as usize,
            f_sz as usize,
            r_off as usize,
            r_sz as usize,
            funcs_buf,
            reloc_buf,
        )
    };

    if funcs_size != funcs_payload.len() || funcs_off + funcs_size > linked_bytes.len() {
        return Err(EmitError::LinkedOutput(format!(
            ".klp.funcs size mismatch: section {funcs_size}, payload {}",
            funcs_payload.len()
        )));
    }
    linked_bytes[funcs_off..funcs_off + funcs_size].copy_from_slice(&funcs_payload);

    if reloc_size != reloc_payload.len() || reloc_off + reloc_size > linked_bytes.len() {
        return Err(EmitError::LinkedOutput(format!(
            ".klp.reloc size mismatch: section {reloc_size}, payload {}",
            reloc_payload.len()
        )));
    }
    if !reloc_payload.is_empty() {
        linked_bytes[reloc_off..reloc_off + reloc_size].copy_from_slice(&reloc_payload);
    }

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(output_path, &linked_bytes)?;

    // Keep SectionFlags referenced cleanly if unused elsewhere
    let _ = SectionFlags::None;

    Ok(())
}
