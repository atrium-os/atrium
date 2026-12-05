//! Baseline vs patched `.o` ELF function diffing and relocation normalization.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use object::elf;
use object::{
    Object, ObjectSection, ObjectSymbol, Relocation, RelocationFlags, RelocationTarget,
    SectionIndex, SymbolKind, SymbolScope,
};
use thiserror::Error;

use crate::abi::KlpArch;
use crate::denylist::{
    collect_nopatch_symbols, validate_patchable_function_for_arch, DenylistError,
};
use crate::dwarf::{verify_dwarf_abi_unchanged, DwarfGuardError};

#[derive(Debug, Error)]
pub enum DiffError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ELF parse error in {path}: {msg}")]
    Elf { path: String, msg: String },
    #[error("no object files matched between baseline '{0}' and patched '{1}'")]
    NoMatchingObjects(String, String),
    #[error("no changed functions detected between baseline and patched objects")]
    NoChangesDetected,
    #[error(transparent)]
    Denylist(#[from] DenylistError),
    #[error(transparent)]
    DwarfGuard(#[from] DwarfGuardError),
    #[error("unsupported or unresolved object construct: {0}")]
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NormRelocTarget {
    NamedSymbol { name: String, addend: i64 },
    RodataBytes { sec_kind: String, data: Vec<u8> },
    SectionOffset { sec_name: String, addend: i64 },
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormReloc {
    rel_offset: u64,
    r_type: u32,
    target: NormRelocTarget,
}

#[derive(Debug, Clone)]
pub struct ExtractedReloc {
    /// Byte offset relative to the start of the function/section slice being bundled.
    pub offset_in_slice: u64,
    pub r_type: u32,
    pub addend: i64,
    pub target: ExtractedRelocTarget,
}

#[derive(Debug, Clone)]
pub enum ExtractedRelocTarget {
    /// Targets a symbol inside the same `.o` (by section index and offset within that section).
    LocalSection {
        section_index: usize,
        section_name: String,
        offset_in_section: i64,
        symbol_name: Option<String>,
        is_local: bool,
        st_size: u64,
        sym_addend: i64,
    },
    /// Targets an external / undefined symbol (or global symbol to be resolved in `--target-elf`).
    ExternalSymbol {
        name: String,
        is_local: bool,
        st_size: u64,
        addend: i64,
    },
}

#[derive(Debug, Clone)]
pub struct FunctionSlice {
    pub unit_id: usize,
    pub source_obj_rel: String,
    pub source_file_hint: Option<String>,
    pub name: String,
    pub section_index: usize,
    pub section_name: String,
    pub addr_in_sec: u64,
    pub size: u64,
    pub is_local: bool,
    pub code: Vec<u8>,
    pub relocs: Vec<ExtractedReloc>,
}

#[derive(Debug, Clone)]
pub struct RodataSlice {
    pub unit_id: usize,
    pub section_index: usize,
    pub section_name: String,
    pub align: u64,
    pub data: Vec<u8>,
    pub relocs: Vec<ExtractedReloc>,
}

#[derive(Debug, Clone)]
pub struct ChangedFunctionPair {
    pub patched: FunctionSlice,
    pub base_size: u64,
    pub base_is_local: bool,
}

#[derive(Debug)]
pub struct DiffResult {
    pub arch: KlpArch,
    pub changed_functions: Vec<ChangedFunctionPair>,
    pub extra_functions: Vec<FunctionSlice>,
    pub bundled_rodata: Vec<RodataSlice>,
}

pub fn reloc_pc_bias(arch: KlpArch, r_type: u32) -> i64 {
    match arch {
        KlpArch::Aarch64 => 0,
        KlpArch::X86_64 => match r_type {
            elf::R_X86_64_PC32
            | elf::R_X86_64_PLT32
            | elf::R_X86_64_GOTPCREL
            | elf::R_X86_64_GOTPCRELX
            | elf::R_X86_64_REX_GOTPCRELX => 4,
            elf::R_X86_64_PC64 => 8,
            _ => 0,
        },
    }
}

pub fn diff_objects(base_path: &Path, patched_path: &Path) -> Result<DiffResult, DiffError> {
    diff_objects_for_arch(base_path, patched_path, None)
}

pub fn diff_objects_for_arch(
    base_path: &Path,
    patched_path: &Path,
    expected_arch: Option<KlpArch>,
) -> Result<DiffResult, DiffError> {
    let pairs = collect_object_pairs(base_path, patched_path)?;
    if pairs.is_empty() {
        return Err(DiffError::NoMatchingObjects(
            base_path.display().to_string(),
            patched_path.display().to_string(),
        ));
    }

    let mut detected_arch: Option<KlpArch> = expected_arch;
    let mut changed_functions = Vec::new();
    let mut extra_functions = Vec::new();
    let mut bundled_rodata = Vec::new();

    for (unit_id, (rel_label, b_path, p_path)) in pairs.into_iter().enumerate() {
        let b_bytes = fs::read(&b_path)?;
        let p_bytes = fs::read(&p_path)?;

        let b_obj = object::File::parse(b_bytes.as_slice()).map_err(|e| DiffError::Elf {
            path: b_path.display().to_string(),
            msg: e.to_string(),
        })?;
        let p_obj = object::File::parse(p_bytes.as_slice()).map_err(|e| DiffError::Elf {
            path: p_path.display().to_string(),
            msg: e.to_string(),
        })?;

        let b_arch = KlpArch::from_object_arch(b_obj.architecture())
            .map_err(|msg| DiffError::Elf { path: b_path.display().to_string(), msg })?;
        let p_arch = KlpArch::from_object_arch(p_obj.architecture())
            .map_err(|msg| DiffError::Elf { path: p_path.display().to_string(), msg })?;
        if b_arch != p_arch {
            return Err(DiffError::Unsupported(format!(
                "architecture mismatch between '{}' ({}) and '{}' ({})",
                b_path.display(),
                b_arch.as_str(),
                p_path.display(),
                p_arch.as_str()
            )));
        }
        if let Some(exp) = detected_arch {
            if b_arch != exp {
                return Err(DiffError::Unsupported(format!(
                    "object '{}' has architecture {}, expected {}",
                    p_path.display(),
                    b_arch.as_str(),
                    exp.as_str()
                )));
            }
        } else {
            detected_arch = Some(b_arch);
        }

        let b_nopatch = collect_nopatch_symbols(&b_obj);
        let p_nopatch = collect_nopatch_symbols(&p_obj);

        let b_funcs = extract_functions(&b_obj, b_arch, unit_id, &rel_label);
        let p_funcs = extract_functions(&p_obj, p_arch, unit_id, &rel_label);

        let b_map: HashMap<(String, bool), FunctionInfo<'_>> = b_funcs
            .into_iter()
            .map(|f| ((f.slice.name.clone(), f.slice.is_local), f))
            .collect();

        let mut unit_changed_names = Vec::new();
        let mut base_reloc_syms: HashMap<String, HashSet<String>> = HashMap::new();
        let mut patched_reloc_syms: HashMap<String, HashSet<String>> = HashMap::new();
        let mut unit_changed_pairs = Vec::new();
        let mut unit_new_funcs: HashMap<(usize, u64), FunctionSlice> = HashMap::new();

        for pf in p_funcs {
            let key = (pf.slice.name.clone(), pf.slice.is_local);
            if let Some(bf) = b_map.get(&key) {
                if bf.slice.code != pf.slice.code || bf.norm_relocs != pf.norm_relocs {
                    validate_patchable_function_for_arch(
                        &bf.slice.name,
                        &bf.slice.section_name,
                        &bf.slice.code,
                        &b_nopatch,
                        b_arch,
                    )?;
                    validate_patchable_function_for_arch(
                        &pf.slice.name,
                        &pf.slice.section_name,
                        &pf.slice.code,
                        &p_nopatch,
                        p_arch,
                    )?;
                    unit_changed_names.push(pf.slice.name.clone());
                    base_reloc_syms.insert(bf.slice.name.clone(), bf.referenced_syms.clone());
                    patched_reloc_syms.insert(pf.slice.name.clone(), pf.referenced_syms.clone());
                    unit_changed_pairs.push(ChangedFunctionPair {
                        patched: pf.slice,
                        base_size: bf.slice.size,
                        base_is_local: bf.slice.is_local,
                    });
                }
            } else {
                unit_new_funcs.insert(
                    (pf.slice.section_index, pf.slice.addr_in_sec),
                    pf.slice,
                );
            }
        }

        if unit_changed_pairs.is_empty() {
            continue;
        }

        // Fail-closed DWARF struct/union/enum/signature ABI safety guard.
        verify_dwarf_abi_unchanged(
            &b_bytes,
            &p_bytes,
            &unit_changed_names,
            &base_reloc_syms,
            &patched_reloc_syms,
        )?;

        // Transitively collect any newly-added static/helper functions and `.rodata.*`
        // sections referenced by changed functions in `patched.o`.
        let mut queued_secs: VecDeque<usize> = VecDeque::new();
        let mut seen_new_fn_keys: HashSet<(usize, u64)> = HashSet::new();
        let mut seen_rodata_secs: HashSet<usize> = HashSet::new();

        for cp in &unit_changed_pairs {
            for r in &cp.patched.relocs {
                if let ExtractedRelocTarget::LocalSection {
                    section_index,
                    section_name,
                    offset_in_section,
                    ..
                } = &r.target
                {
                    if section_name.starts_with(".rodata") {
                        if seen_rodata_secs.insert(*section_index) {
                            queued_secs.push_back(*section_index);
                        }
                    } else if section_name.starts_with(".text") {
                        let key = (*section_index, (*offset_in_section).max(0) as u64);
                        if unit_new_funcs.contains_key(&key) && seen_new_fn_keys.insert(key) {
                            queued_secs.push_back(*section_index);
                        }
                    }
                }
            }
        }

        while let Some(sec_idx) = queued_secs.pop_front() {
            let Ok(sec) = p_obj.section_by_index(SectionIndex(sec_idx)) else {
                continue;
            };
            let sec_name = sec.name().unwrap_or("").to_owned();
            if sec_name.starts_with(".rodata") {
                let data = sec
                    .data()
                    .map_err(|e| DiffError::Elf {
                        path: p_path.display().to_string(),
                        msg: e.to_string(),
                    })?
                    .to_vec();
                let relocs = extract_section_relocs(&p_obj, p_arch, &sec, 0, data.len() as u64);
                for r in &relocs {
                    if let ExtractedRelocTarget::LocalSection {
                        section_index,
                        section_name,
                        offset_in_section,
                        ..
                    } = &r.target
                    {
                        if section_name.starts_with(".rodata")
                            && seen_rodata_secs.insert(*section_index)
                        {
                            queued_secs.push_back(*section_index);
                        } else if section_name.starts_with(".text") {
                            let key = (*section_index, (*offset_in_section).max(0) as u64);
                            if unit_new_funcs.contains_key(&key) && seen_new_fn_keys.insert(key) {
                                queued_secs.push_back(*section_index);
                            }
                        }
                    }
                }
                bundled_rodata.push(RodataSlice {
                    unit_id,
                    section_index: sec_idx,
                    section_name: sec_name,
                    align: sec.align().max(1),
                    data,
                    relocs,
                });
            } else if sec_name.starts_with(".text") {
                for (&(s_idx, addr), fn_slice) in &unit_new_funcs {
                    if s_idx == sec_idx {
                        for r in &fn_slice.relocs {
                            if let ExtractedRelocTarget::LocalSection {
                                section_index,
                                section_name,
                                offset_in_section,
                                ..
                            } = &r.target
                            {
                                if section_name.starts_with(".rodata")
                                    && seen_rodata_secs.insert(*section_index)
                                {
                                    queued_secs.push_back(*section_index);
                                } else if section_name.starts_with(".text") {
                                    let key = (*section_index, (*offset_in_section).max(0) as u64);
                                    if unit_new_funcs.contains_key(&key)
                                        && seen_new_fn_keys.insert(key)
                                    {
                                        queued_secs.push_back(*section_index);
                                    }
                                }
                            }
                        }
                        let _ = addr;
                    }
                }
            }
        }

        for key in seen_new_fn_keys {
            if let Some(fn_slice) = unit_new_funcs.remove(&key) {
                extra_functions.push(fn_slice);
            }
        }

        changed_functions.extend(unit_changed_pairs);
    }

    if changed_functions.is_empty() {
        return Err(DiffError::NoChangesDetected);
    }

    let arch = detected_arch.ok_or(DiffError::NoChangesDetected)?;
    Ok(DiffResult {
        arch,
        changed_functions,
        extra_functions,
        bundled_rodata,
    })
}

fn collect_object_pairs(
    base_path: &Path,
    patched_path: &Path,
) -> Result<Vec<(String, PathBuf, PathBuf)>, DiffError> {
    if base_path.is_file() && patched_path.is_file() {
        let name = patched_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unit.o".into());
        return Ok(vec![(name, base_path.to_path_buf(), patched_path.to_path_buf())]);
    }
    if base_path.is_dir() && patched_path.is_dir() {
        let mut p_files = Vec::new();
        walk_o_files(patched_path, patched_path, &mut p_files)?;
        p_files.sort();
        let mut pairs = Vec::new();
        for (rel, p_full) in p_files {
            let b_full = base_path.join(&rel);
            if b_full.is_file() {
                pairs.push((rel.to_string_lossy().into_owned(), b_full, p_full));
            }
        }
        return Ok(pairs);
    }
    Err(DiffError::Unsupported(
        "--base-dir and --patched-dir must both be files or both be directories".into(),
    ))
}

fn walk_o_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), DiffError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            walk_o_files(root, &path, out)?;
        } else if ft.is_file() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.ends_with(".o") && !name.ends_with(".klp.o") {
                    let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                    out.push((rel, path));
                }
            }
        }
    }
    Ok(())
}

struct FunctionInfo<'a> {
    slice: FunctionSlice,
    norm_relocs: Vec<NormReloc>,
    referenced_syms: HashSet<String>,
    _marker: std::marker::PhantomData<&'a ()>,
}

fn extract_functions<'a>(
    obj: &'a object::File<'a>,
    arch: KlpArch,
    unit_id: usize,
    source_obj_rel: &str,
) -> Vec<FunctionInfo<'a>> {
    let source_file_hint = obj
        .symbols()
        .find(|s| s.kind() == SymbolKind::File)
        .and_then(|s| s.name().ok())
        .map(|s| s.to_owned());

    let mut out = Vec::new();
    for sym in obj.symbols() {
        if sym.kind() != SymbolKind::Text || sym.size() == 0 {
            continue;
        }
        let Ok(name) = sym.name() else {
            continue;
        };
        if name.is_empty() || name.starts_with('$') {
            continue;
        }
        let Some(sec_idx) = sym.section_index() else {
            continue;
        };
        let Ok(sec) = obj.section_by_index(sec_idx) else {
            continue;
        };
        let Ok(sec_name) = sec.name() else {
            continue;
        };
        if !sec_name.starts_with(".text") && sec_name != ".klp.nopatch" && !sec_name.starts_with(".klp.nopatch.") {
            continue;
        }
        let Ok(sec_data) = sec.data() else {
            continue;
        };
        let start = sym.address() as usize;
        let end = start.saturating_add(sym.size() as usize);
        if end > sec_data.len() {
            continue;
        }
        let code = sec_data[start..end].to_vec();
        let is_local = sym.scope() == SymbolScope::Compilation;
        let relocs = extract_section_relocs(obj, arch, &sec, sym.address(), sym.size());
        let (norm_relocs, referenced_syms) =
            normalize_relocs(obj, arch, &sec, sym.address(), sym.size());

        out.push(FunctionInfo {
            slice: FunctionSlice {
                unit_id,
                source_obj_rel: source_obj_rel.to_owned(),
                source_file_hint: source_file_hint.clone(),
                name: name.to_owned(),
                section_index: sec_idx.0,
                section_name: sec_name.to_owned(),
                addr_in_sec: sym.address(),
                size: sym.size(),
                is_local,
                code,
                relocs,
            },
            norm_relocs,
            referenced_syms,
            _marker: std::marker::PhantomData,
        });
    }
    out
}

fn extract_section_relocs(
    obj: &object::File<'_>,
    arch: KlpArch,
    sec: &object::Section<'_, '_>,
    slice_start: u64,
    slice_size: u64,
) -> Vec<ExtractedReloc> {
    let slice_end = slice_start.saturating_add(slice_size);
    let mut out = Vec::new();
    for (off, reloc) in sec.relocations() {
        if off < slice_start || off >= slice_end {
            continue;
        }
        let r_type = match reloc.flags() {
            RelocationFlags::Elf { r_type } => r_type,
            _ => continue,
        };
        let pc_bias = reloc_pc_bias(arch, r_type);
        let target = match reloc.target() {
            RelocationTarget::Symbol(sym_idx) => {
                let Ok(sym) = obj.symbol_by_index(sym_idx) else {
                    continue;
                };
                if let Some(t_sec_idx) = sym.section_index() {
                    let t_sec_name = obj
                        .section_by_index(t_sec_idx)
                        .and_then(|s| s.name())
                        .unwrap_or("")
                        .to_owned();
                    let sym_name = sym.name().ok().map(|s| s.to_owned());
                    let is_local = sym.scope() == SymbolScope::Compilation;
                    // For STT_SECTION symbols, sym.name() may be empty or section name;
                    // check if there is a named symbol at `(t_sec_idx, sym.address() + addend + pc_bias)`.
                    let resolved_sym = if sym.kind() == SymbolKind::Section {
                        find_named_symbol_at(obj, t_sec_idx, sym.address(), reloc.addend(), pc_bias)
                    } else {
                        sym_name.map(|n| (n, is_local, sym.size(), reloc.addend()))
                    };

                    if t_sec_name.starts_with(".text") || t_sec_name.starts_with(".rodata") {
                        let offset_in_section = (sym.address() as i64)
                            .saturating_add(reloc.addend())
                            .saturating_add(pc_bias);
                        let sym_addend = resolved_sym
                            .as_ref()
                            .map(|r| r.3)
                            .unwrap_or(reloc.addend());
                        ExtractedRelocTarget::LocalSection {
                            section_index: t_sec_idx.0,
                            section_name: t_sec_name,
                            offset_in_section,
                            symbol_name: resolved_sym.as_ref().map(|r| r.0.clone()),
                            is_local: resolved_sym.as_ref().map(|r| r.1).unwrap_or(true),
                            st_size: resolved_sym.as_ref().map(|r| r.2).unwrap_or(0),
                            sym_addend,
                        }
                    } else if let Some((rname, rlocal, rsize, raddend)) = resolved_sym {
                        ExtractedRelocTarget::ExternalSymbol {
                            name: rname,
                            is_local: rlocal,
                            st_size: rsize,
                            addend: raddend,
                        }
                    } else {
                        continue;
                    }
                } else {
                    let name = sym.name().unwrap_or("").to_owned();
                    ExtractedRelocTarget::ExternalSymbol {
                        name,
                        is_local: sym.scope() == SymbolScope::Compilation,
                        st_size: sym.size(),
                        addend: reloc.addend(),
                    }
                }
            }
            _ => continue,
        };

        out.push(ExtractedReloc {
            offset_in_slice: off - slice_start,
            r_type,
            addend: reloc.addend(),
            target,
        });
    }
    out
}

fn find_named_symbol_at(
    obj: &object::File<'_>,
    sec_idx: SectionIndex,
    base_addr: u64,
    addend: i64,
    pc_bias: i64,
) -> Option<(String, bool, u64, i64)> {
    let target_off = (base_addr as i64)
        .saturating_add(addend)
        .saturating_add(pc_bias);
    // Prefer exact address match, else enclosing symbol within [addr, addr+size)
    let mut best: Option<(String, bool, u64, i64)> = None;
    for sym in obj.symbols() {
        if sym.section_index() != Some(sec_idx) || sym.kind() == SymbolKind::Section {
            continue;
        }
        let Ok(name) = sym.name() else {
            continue;
        };
        if name.is_empty() || name.starts_with('$') {
            continue;
        }
        let s_addr = sym.address() as i64;
        if s_addr == target_off {
            return Some((
                name.to_owned(),
                sym.scope() == SymbolScope::Compilation,
                sym.size(),
                -pc_bias,
            ));
        }
        if sym.size() > 0 && target_off >= s_addr && target_off < s_addr + (sym.size() as i64) {
            best = Some((
                name.to_owned(),
                sym.scope() == SymbolScope::Compilation,
                sym.size(),
                (target_off - s_addr) - pc_bias,
            ));
        }
    }
    if best.is_some() {
        return best;
    }
    // Fallback for `.rodata`/`.data`/`.bss` single-symbol or offset 0 sections
    for sym in obj.symbols() {
        if sym.section_index() != Some(sec_idx) || sym.kind() == SymbolKind::Section {
            continue;
        }
        if let Ok(name) = sym.name() {
            if !name.is_empty() && !name.starts_with('$') && sym.address() == 0 {
                return Some((
                    name.to_owned(),
                    sym.scope() == SymbolScope::Compilation,
                    sym.size(),
                    target_off - pc_bias,
                ));
            }
        }
    }
    None
}

fn normalize_relocs(
    obj: &object::File<'_>,
    arch: KlpArch,
    sec: &object::Section<'_, '_>,
    slice_start: u64,
    slice_size: u64,
) -> (Vec<NormReloc>, HashSet<String>) {
    let slice_end = slice_start.saturating_add(slice_size);
    let mut norm = Vec::new();
    let mut syms = HashSet::new();

    for (off, reloc) in sec.relocations() {
        if off < slice_start || off >= slice_end {
            continue;
        }
        let r_type = match reloc.flags() {
            RelocationFlags::Elf { r_type } => r_type,
            _ => 0,
        };
        let pc_bias = reloc_pc_bias(arch, r_type);
        let target = normalize_target(obj, &reloc, pc_bias, &mut syms);
        norm.push(NormReloc {
            rel_offset: off - slice_start,
            r_type,
            target,
        });
    }
    norm.sort_by_key(|r| (r.rel_offset, r.r_type));
    (norm, syms)
}

fn normalize_target(
    obj: &object::File<'_>,
    reloc: &Relocation,
    pc_bias: i64,
    syms: &mut HashSet<String>,
) -> NormRelocTarget {
    match reloc.target() {
        RelocationTarget::Symbol(sym_idx) => {
            let Ok(sym) = obj.symbol_by_index(sym_idx) else {
                return NormRelocTarget::Other("bad-sym".into());
            };
            if let Some(sec_idx) = sym.section_index() {
                let sec_name = obj
                    .section_by_index(sec_idx)
                    .and_then(|s| s.name())
                    .unwrap_or("");
                if sec_name.starts_with(".rodata") {
                    if let Ok(sec) = obj.section_by_index(sec_idx) {
                        if let Ok(data) = sec.data() {
                            let off = (sym.address() as i64)
                                .saturating_add(reloc.addend())
                                .saturating_add(pc_bias);
                            if off >= 0 && (off as usize) < data.len() {
                                let slice = &data[off as usize..];
                                let bytes = if sec_name.contains(".str") {
                                    let end = slice
                                        .iter()
                                        .position(|&b| b == 0)
                                        .map(|i| i + 1)
                                        .unwrap_or(slice.len());
                                    slice[..end].to_vec()
                                } else {
                                    let len = if sym.size() > 0 {
                                        (sym.size() as usize).min(slice.len())
                                    } else {
                                        slice.len().min(64)
                                    };
                                    slice[..len].to_vec()
                                };
                                return NormRelocTarget::RodataBytes {
                                    sec_kind: sec_name.to_owned(),
                                    data: bytes,
                                };
                            }
                        }
                    }
                }
                if sym.kind() == SymbolKind::Section {
                    if let Some((name, _, _, add)) =
                        find_named_symbol_at(obj, sec_idx, sym.address(), reloc.addend(), pc_bias)
                    {
                        syms.insert(name.clone());
                        return NormRelocTarget::NamedSymbol { name, addend: add };
                    }
                    return NormRelocTarget::SectionOffset {
                        sec_name: sec_name.to_owned(),
                        addend: reloc.addend(),
                    };
                }
            }
            let name = sym.name().unwrap_or("").to_owned();
            if !name.is_empty() {
                syms.insert(name.clone());
            }
            NormRelocTarget::NamedSymbol {
                name,
                addend: reloc.addend(),
            }
        }
        other => NormRelocTarget::Other(format!("{other:?}")),
    }
}

/// Keep compiler-independent constants clean.
#[allow(dead_code)]
const _ELF_R_AARCH64_CALL26: u32 = elf::R_AARCH64_CALL26;

/// Order-preserving deduplicated list helper.
#[allow(dead_code)]
fn _dedup_names(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeMap::new();
    for (idx, item) in items.into_iter().enumerate() {
        seen.entry(item).or_insert(idx);
    }
    let mut pairs: Vec<(String, usize)> = seen.into_iter().collect();
    pairs.sort_by_key(|p| p.1);
    pairs.into_iter().map(|p| p.0).collect()
}
