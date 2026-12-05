//! DWARF-4 Struct/Union/Enum/Signature ABI Safety Guard (fail-closed).
//!
//! Parses baseline and patched ELF `.o` DWARF sections (with ELF relocations
//! applied to `.debug_*` buffers) via `gimli` and compares the complete type
//! graphs and function signatures of every changed function. Any difference in
//! struct/union/enum layout, field offset, field type, enum value, or function
//! signature causes patch generation to fail closed.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use gimli::{
    AttributeValue, DebugInfoOffset, Dwarf, EndianSlice, LittleEndian, Operation, Reader,
    SectionId, Unit, UnitOffset,
};
use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget, SectionIndex};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DwarfGuardError {
    #[error("failed to parse ELF object for DWARF check: {0}")]
    Elf(String),
    #[error("DWARF parse error: {0}")]
    Dwarf(String),
    #[error("missing DWARF debug info for changed function '{0}' (compile with -gdwarf-4)")]
    MissingFunctionDebugInfo(String),
    #[error("ABI/struct layout changed for {type_name}: requires full reboot/A-B update, unsafe for live patch ({detail})")]
    AbiLayoutChanged { type_name: String, detail: String },
}

const R_AARCH64_ABS64: u32 = 257;
const R_AARCH64_ABS32: u32 = 258;
const R_AARCH64_PREL32: u32 = 261;

const R_X86_64_64: u32 = 1;
const R_X86_64_PC32: u32 = 2;
const R_X86_64_32: u32 = 10;
const R_X86_64_32S: u32 = 11;
const R_X86_64_PC64: u32 = 24;

type DwarfReader<'a> = EndianSlice<'a, LittleEndian>;

struct OwnedDwarfSections {
    sections: HashMap<SectionId, Vec<u8>>,
}

impl OwnedDwarfSections {
    fn load(obj: &object::File<'_>) -> Result<Self, DwarfGuardError> {
        let arch = obj.architecture();
        let mut sections: HashMap<SectionId, Vec<u8>> = HashMap::new();
        let mut sec_idx_to_debug_id: HashMap<SectionIndex, SectionId> = HashMap::new();

        for sec in obj.sections() {
            let Ok(name) = sec.name() else {
                continue;
            };
            if let Some(id) = section_id_from_name(name) {
                let data = sec
                    .uncompressed_data()
                    .map_err(|e| DwarfGuardError::Elf(format!("{name}: {e}")))?;
                sections.insert(id, data.into_owned());
                sec_idx_to_debug_id.insert(sec.index(), id);
            }
        }

        // Apply relocations for `.debug_*` sections (critical for `.debug_str`
        // `DW_FORM_strp` and `.debug_abbrev` offsets in relocatable `.o` files).
        for sec in obj.sections() {
            let Ok(name) = sec.name() else {
                continue;
            };
            let Some(id) = section_id_from_name(name) else {
                continue;
            };
            let relocs: Vec<(u64, object::Relocation)> = sec.relocations().collect();
            if relocs.is_empty() {
                continue;
            }
            let Some(buf) = sections.get_mut(&id) else {
                continue;
            };
            for (offset, reloc) in relocs {
                let target_val: i64 = match reloc.target() {
                    RelocationTarget::Symbol(sym_idx) => {
                        let Ok(sym) = obj.symbol_by_index(sym_idx) else {
                            continue;
                        };
                        let base = if let Some(target_sec) = sym.section_index() {
                            if sec_idx_to_debug_id.contains_key(&target_sec) {
                                sym.address() as i64
                            } else {
                                // Non-debug section symbol (e.g. .text.* for DW_AT_low_pc)
                                sym.address() as i64
                            }
                        } else {
                            sym.address() as i64
                        };
                        base.saturating_add(reloc.addend())
                    }
                    RelocationTarget::Section(target_sec) => {
                        let _ = target_sec;
                        reloc.addend()
                    }
                    RelocationTarget::Absolute => reloc.addend(),
                    _ => continue,
                };

                let off = offset as usize;
                let r_type = match reloc.flags() {
                    object::RelocationFlags::Elf { r_type } => r_type,
                    _ => continue,
                };
                match (arch, r_type) {
                    (object::Architecture::Aarch64, R_AARCH64_ABS64)
                    | (object::Architecture::X86_64, R_X86_64_64) => {
                        if off + 8 <= buf.len() {
                            buf[off..off + 8].copy_from_slice(&(target_val as u64).to_le_bytes());
                        }
                    }
                    (object::Architecture::Aarch64, R_AARCH64_ABS32)
                    | (object::Architecture::X86_64, R_X86_64_32 | R_X86_64_32S) => {
                        if off + 4 <= buf.len() {
                            buf[off..off + 4].copy_from_slice(&(target_val as u32).to_le_bytes());
                        }
                    }
                    (object::Architecture::Aarch64, R_AARCH64_PREL32)
                    | (object::Architecture::X86_64, R_X86_64_PC32) => {
                        if off + 4 <= buf.len() {
                            let val = target_val.wrapping_sub(offset as i64);
                            buf[off..off + 4].copy_from_slice(&(val as u32).to_le_bytes());
                        }
                    }
                    (object::Architecture::X86_64, R_X86_64_PC64) => {
                        if off + 8 <= buf.len() {
                            let val = target_val.wrapping_sub(offset as i64);
                            buf[off..off + 8].copy_from_slice(&(val as u64).to_le_bytes());
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok(Self { sections })
    }

    fn as_dwarf(&self) -> Result<Dwarf<DwarfReader<'_>>, DwarfGuardError> {
        Dwarf::load(|id| -> Result<DwarfReader<'_>, gimli::Error> {
            let data = self.sections.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            Ok(EndianSlice::new(data, LittleEndian))
        })
        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))
    }
}

fn section_id_from_name(name: &str) -> Option<SectionId> {
    match name {
        ".debug_abbrev" => Some(SectionId::DebugAbbrev),
        ".debug_addr" => Some(SectionId::DebugAddr),
        ".debug_aranges" => Some(SectionId::DebugAranges),
        ".debug_frame" => Some(SectionId::DebugFrame),
        ".debug_info" => Some(SectionId::DebugInfo),
        ".debug_line" => Some(SectionId::DebugLine),
        ".debug_line_str" => Some(SectionId::DebugLineStr),
        ".debug_loc" => Some(SectionId::DebugLoc),
        ".debug_loclists" => Some(SectionId::DebugLocLists),
        ".debug_macinfo" => Some(SectionId::DebugMacinfo),
        ".debug_macro" => Some(SectionId::DebugMacro),
        ".debug_names" => Some(SectionId::DebugNames),
        ".debug_pubnames" => Some(SectionId::DebugPubNames),
        ".debug_pubtypes" => Some(SectionId::DebugPubTypes),
        ".debug_ranges" => Some(SectionId::DebugRanges),
        ".debug_rnglists" => Some(SectionId::DebugRngLists),
        ".debug_str" => Some(SectionId::DebugStr),
        ".debug_str_offsets" => Some(SectionId::DebugStrOffsets),
        ".debug_types" => Some(SectionId::DebugTypes),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TypeShape {
    Void,
    Base {
        name: String,
        byte_size: Option<u64>,
        encoding: Option<u8>,
    },
    Pointer {
        byte_size: u64,
        pointee: Box<TypeShape>,
    },
    Typedef {
        name: String,
        inner: Box<TypeShape>,
    },
    Qualifier {
        tag: &'static str,
        inner: Box<TypeShape>,
    },
    Array {
        byte_size: Option<u64>,
        element: Box<TypeShape>,
        bounds: Vec<Option<u64>>,
    },
    StructOrUnion {
        is_union: bool,
        name: String,
        byte_size: Option<u64>,
        is_declaration: bool,
        members: Vec<MemberShape>,
    },
    Enum {
        name: String,
        byte_size: Option<u64>,
        underlying: Box<TypeShape>,
        enumerators: Vec<(String, i128)>,
    },
    Subroutine {
        ret: Box<TypeShape>,
        params: Vec<TypeShape>,
    },
    CycleRef {
        kind: &'static str,
        name: String,
        byte_size: Option<u64>,
    },
    Opaque(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MemberShape {
    name: String,
    offset: Option<u64>,
    bit_size: Option<u64>,
    bit_offset: Option<i64>,
    data_bit_offset: Option<u64>,
    ty: TypeShape,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FunctionAbi {
    name: String,
    ret: TypeShape,
    params: Vec<TypeShape>,
    /// Map from canonical type label (`struct foo`, `union bar`, `enum baz`)
    /// to its full resolved `TypeShape`.
    referenced_aggregates: BTreeMap<String, TypeShape>,
}

type DieRef = (usize, UnitOffset);

struct DwarfIndex<'a> {
    dwarf: &'a Dwarf<DwarfReader<'a>>,
    units: Vec<Unit<DwarfReader<'a>>>,
    /// Full (non-declaration) aggregate definitions keyed by `(kind, name)`.
    named_aggregates: HashMap<(&'static str, String), DieRef>,
}

impl<'a> DwarfIndex<'a> {
    fn build(dwarf: &'a Dwarf<DwarfReader<'a>>) -> Result<Self, DwarfGuardError> {
        let mut units = Vec::new();
        let mut iter = dwarf.units();
        while let Some(header) = iter
            .next()
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
        {
            let unit = dwarf
                .unit(header)
                .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
            units.push(unit);
        }

        let mut named_aggregates = HashMap::new();
        for (u_idx, unit) in units.iter().enumerate() {
            let mut entries = unit.entries();
            while let Some(entry) = entries
                .next_dfs()
                .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
            {
                let kind = match entry.tag() {
                    gimli::DW_TAG_structure_type => "struct",
                    gimli::DW_TAG_union_type => "union",
                    gimli::DW_TAG_enumeration_type => "enum",
                    _ => continue,
                };
                if attr_flag(entry, gimli::DW_AT_declaration) {
                    continue;
                }
                if let Some(name) = attr_string(dwarf, unit, entry, gimli::DW_AT_name)? {
                    named_aggregates.entry((kind, name)).or_insert((u_idx, entry.offset()));
                }
            }
        }

        Ok(Self {
            dwarf,
            units,
            named_aggregates,
        })
    }

    fn resolve_die_ref(
        &self,
        unit_idx: usize,
        val: &AttributeValue<DwarfReader<'a>>,
    ) -> Option<DieRef> {
        match *val {
            AttributeValue::UnitRef(off) => Some((unit_idx, off)),
            AttributeValue::DebugInfoRef(di_off) => self.find_debug_info_ref(di_off),
            _ => None,
        }
    }

    fn find_debug_info_ref(&self, off: DebugInfoOffset) -> Option<DieRef> {
        for (idx, unit) in self.units.iter().enumerate() {
            if let Some(u_off) = off.to_unit_offset(&unit.header) {
                return Some((idx, u_off));
            }
        }
        None
    }

    fn die_attr_ref(
        &self,
        unit_idx: usize,
        entry: &gimli::DebuggingInformationEntry<DwarfReader<'a>>,
        attr: gimli::DwAt,
    ) -> Result<Option<DieRef>, DwarfGuardError> {
        let Some(val) = entry.attr_value(attr) else {
            return Ok(None);
        };
        Ok(self.resolve_die_ref(unit_idx, &val))
    }

    fn subprogram_name(
        &self,
        unit_idx: usize,
        entry: &gimli::DebuggingInformationEntry<DwarfReader<'a>>,
        depth: usize,
    ) -> Result<Option<String>, DwarfGuardError> {
        if depth > 8 {
            return Ok(None);
        }
        let unit = &self.units[unit_idx];
        if let Some(name) = attr_string(self.dwarf, unit, entry, gimli::DW_AT_linkage_name)? {
            return Ok(Some(name));
        }
        if let Some(name) = attr_string(self.dwarf, unit, entry, gimli::DW_AT_name)? {
            return Ok(Some(name));
        }
        for origin_attr in [gimli::DW_AT_abstract_origin, gimli::DW_AT_specification] {
            if let Some((o_uidx, o_off)) = self.die_attr_ref(unit_idx, entry, origin_attr)? {
                let o_unit = &self.units[o_uidx];
                let o_entry = o_unit
                    .entry(o_off)
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                if let Some(n) = self.subprogram_name(o_uidx, &o_entry, depth + 1)? {
                    return Ok(Some(n));
                }
            }
        }
        Ok(None)
    }

    /// Collect all changed functions' ABIs + all referenced struct/union/enum layouts.
    fn collect_function_abi(
        &self,
        func_name: &str,
        global_var_syms: &HashSet<String>,
    ) -> Result<Option<FunctionAbi>, DwarfGuardError> {
        // Also collect global variables in the same TU whose symbol name appears
        // in the changed function's ELF relocations.
        let mut global_var_types: Vec<DieRef> = Vec::new();
        let mut found_subprogram: Option<DieRef> = None;

        for (u_idx, unit) in self.units.iter().enumerate() {
            let mut tree = unit
                .entries_tree(None)
                .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
            let root = tree
                .root()
                .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
            let mut children = root.children();
            while let Some(child) = children
                .next()
                .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
            {
                let entry = child.entry();
                match entry.tag() {
                    gimli::DW_TAG_subprogram => {
                        if let Some(name) = self.subprogram_name(u_idx, entry, 0)? {
                            if name == func_name && !attr_flag(entry, gimli::DW_AT_declaration) {
                                found_subprogram = Some((u_idx, entry.offset()));
                            }
                        }
                    }
                    gimli::DW_TAG_variable => {
                        if let Some(vname) = self.subprogram_name(u_idx, entry, 0)? {
                            if global_var_syms.contains(&vname) {
                                if let Some(tref) =
                                    self.die_attr_ref(u_idx, entry, gimli::DW_AT_type)?
                                {
                                    global_var_types.push(tref);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let Some((sp_uidx, sp_off)) = found_subprogram else {
            return Ok(None);
        };

        let unit = &self.units[sp_uidx];
        let mut tree = unit
            .entries_tree(Some(sp_off))
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
        let root = tree
            .root()
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;

        let mut ctx = ExtractCtx::default();
        let mut visited_refs = HashSet::new();

        // Return type
        let ret = if let Some(tref) = self.die_attr_ref(sp_uidx, root.entry(), gimli::DW_AT_type)? {
            self.extract_type_shape(tref, &mut Vec::new(), &mut ctx)?
        } else {
            TypeShape::Void
        };

        // Direct formal parameters (in declaration order) + all nested DIE types
        let mut params = Vec::new();
        let mut type_refs_to_walk = Vec::new();
        let mut seen_type_refs = HashSet::new();
        let mut stack_origins = Vec::new();

        let mut children = root.children();
        while let Some(child) = children
            .next()
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
        {
            if child.entry().tag() == gimli::DW_TAG_formal_parameter {
                let param_ty =
                    if let Some(tref) = self.die_attr_ref(sp_uidx, child.entry(), gimli::DW_AT_type)? {
                        if seen_type_refs.insert(tref) {
                            type_refs_to_walk.push(tref);
                        }
                        self.extract_type_shape(tref, &mut Vec::new(), &mut ctx)?
                    } else {
                        TypeShape::Void
                    };
                params.push(param_ty);
            }
        }

        // Walk entire subtree of subprogram (local variables, blocks, inlined subroutines)
        let mut entries = unit.entries_at_offset(sp_off).map_err(|e| {
            DwarfGuardError::Dwarf(e.to_string())
        })?;
        let mut root_depth = 0isize;
        let mut first = true;
        while let Some(entry) = entries
            .next_dfs()
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
        {
            if first {
                first = false;
                root_depth = entry.depth();
            } else if entry.depth() <= root_depth {
                break;
            }
            if let Some(tref) = self.die_attr_ref(sp_uidx, entry, gimli::DW_AT_type)? {
                if seen_type_refs.insert(tref) {
                    type_refs_to_walk.push(tref);
                }
            }
            if let Some(orig) = self.die_attr_ref(sp_uidx, entry, gimli::DW_AT_abstract_origin)? {
                stack_origins.push(orig);
            }
        }

        // Follow abstract origins (for inlined subroutines)
        while let Some((o_uidx, o_off)) = stack_origins.pop() {
            if !visited_refs.insert((o_uidx, o_off)) {
                continue;
            }
            let o_unit = &self.units[o_uidx];
            let mut o_entries = o_unit
                .entries_at_offset(o_off)
                .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
            let mut o_root_depth = 0isize;
            let mut f = true;
            while let Some(entry) = o_entries
                .next_dfs()
                .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
            {
                if f {
                    f = false;
                    o_root_depth = entry.depth();
                } else if entry.depth() <= o_root_depth {
                    break;
                }
                if let Some(tref) = self.die_attr_ref(o_uidx, entry, gimli::DW_AT_type)? {
                    if seen_type_refs.insert(tref) {
                        type_refs_to_walk.push(tref);
                    }
                }
            }
        }

        for tref in global_var_types {
            if seen_type_refs.insert(tref) {
                type_refs_to_walk.push(tref);
            }
        }
        for tref in type_refs_to_walk {
            let _ = self.extract_type_shape(tref, &mut Vec::new(), &mut ctx)?;
        }
        self.drain_aggregate_worklist(&mut ctx)?;

        Ok(Some(FunctionAbi {
            name: func_name.to_owned(),
            ret,
            params,
            referenced_aggregates: ctx.aggregates,
        }))
    }

    fn drain_aggregate_worklist(&self, ctx: &mut ExtractCtx) -> Result<(), DwarfGuardError> {
        while let Some(agg_ref) = ctx.worklist.pop() {
            let _ = self.extract_aggregate_definition(agg_ref, ctx)?;
        }
        Ok(())
    }

    fn extract_aggregate_definition(
        &self,
        mut die_ref: DieRef,
        ctx: &mut ExtractCtx,
    ) -> Result<Option<TypeShape>, DwarfGuardError> {
        die_ref = self.resolve_forward_decl(die_ref)?;
        let unit = &self.units[die_ref.0];
        let entry = unit
            .entry(die_ref.1)
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
        let tag = entry.tag();

        match tag {
            gimli::DW_TAG_structure_type | gimli::DW_TAG_union_type => {
                let is_union = tag == gimli::DW_TAG_union_type;
                let kind_str = if is_union { "union" } else { "struct" };
                let Some(name) = attr_string(self.dwarf, unit, &entry, gimli::DW_AT_name)? else {
                    return Ok(None);
                };
                let byte_size = attr_u64(&entry, gimli::DW_AT_byte_size)?;
                let is_declaration = attr_flag(&entry, gimli::DW_AT_declaration);

                let mut members = Vec::new();
                let mut tree = unit
                    .entries_tree(Some(die_ref.1))
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let root = tree
                    .root()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let mut children = root.children();
                while let Some(child) = children
                    .next()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
                {
                    let c_entry = child.entry();
                    if c_entry.tag() != gimli::DW_TAG_member {
                        continue;
                    }
                    let m_name = attr_string(self.dwarf, unit, c_entry, gimli::DW_AT_name)?
                        .unwrap_or_else(|| "<anon-field>".into());
                    let offset = attr_member_location(unit, c_entry)?;
                    let bit_size = attr_u64(c_entry, gimli::DW_AT_bit_size)?;
                    let bit_offset = attr_i64(c_entry, gimli::DW_AT_bit_offset)?;
                    let data_bit_offset = attr_u64(c_entry, gimli::DW_AT_data_bit_offset)?;
                    let ty = if let Some(tref) =
                        self.die_attr_ref(die_ref.0, c_entry, gimli::DW_AT_type)?
                    {
                        self.extract_type_shape(tref, &mut Vec::new(), ctx)?
                    } else {
                        TypeShape::Void
                    };
                    members.push(MemberShape {
                        name: m_name,
                        offset,
                        bit_size,
                        bit_offset,
                        data_bit_offset,
                        ty,
                    });
                }

                let shape = TypeShape::StructOrUnion {
                    is_union,
                    name: name.clone(),
                    byte_size,
                    is_declaration,
                    members,
                };
                if !is_declaration {
                    ctx.aggregates
                        .entry(format!("{kind_str} {name}"))
                        .or_insert_with(|| shape.clone());
                }
                Ok(Some(shape))
            }
            gimli::DW_TAG_enumeration_type => {
                let Some(name) = attr_string(self.dwarf, unit, &entry, gimli::DW_AT_name)? else {
                    return Ok(None);
                };
                let byte_size = attr_u64(&entry, gimli::DW_AT_byte_size)?;
                let underlying = if let Some(tref) =
                    self.die_attr_ref(die_ref.0, &entry, gimli::DW_AT_type)?
                {
                    self.extract_type_shape(tref, &mut Vec::new(), ctx)?
                } else {
                    TypeShape::Void
                };
                let mut enumerators = Vec::new();
                let mut tree = unit
                    .entries_tree(Some(die_ref.1))
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let root = tree
                    .root()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let mut children = root.children();
                while let Some(child) = children
                    .next()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
                {
                    let c_entry = child.entry();
                    if c_entry.tag() != gimli::DW_TAG_enumerator {
                        continue;
                    }
                    let e_name = attr_string(self.dwarf, unit, c_entry, gimli::DW_AT_name)?
                        .unwrap_or_else(|| "<enumerator>".into());
                    let val = attr_i128(c_entry, gimli::DW_AT_const_value)?.unwrap_or(0);
                    enumerators.push((e_name, val));
                }

                let shape = TypeShape::Enum {
                    name: name.clone(),
                    byte_size,
                    underlying: Box::new(underlying),
                    enumerators,
                };
                ctx.aggregates
                    .entry(format!("enum {name}"))
                    .or_insert_with(|| shape.clone());
                Ok(Some(shape))
            }
            _ => Ok(None),
        }
    }

    fn resolve_forward_decl(&self, die_ref: DieRef) -> Result<DieRef, DwarfGuardError> {
        let unit = &self.units[die_ref.0];
        let entry = unit
            .entry(die_ref.1)
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
        let tag = entry.tag();
        if matches!(
            tag,
            gimli::DW_TAG_structure_type
                | gimli::DW_TAG_union_type
                | gimli::DW_TAG_enumeration_type
        ) && attr_flag(&entry, gimli::DW_AT_declaration)
        {
            let kind = match tag {
                gimli::DW_TAG_structure_type => "struct",
                gimli::DW_TAG_union_type => "union",
                _ => "enum",
            };
            if let Some(name) = attr_string(self.dwarf, unit, &entry, gimli::DW_AT_name)? {
                if let Some(&full_ref) = self.named_aggregates.get(&(kind, name)) {
                    return Ok(full_ref);
                }
            }
        }
        Ok(die_ref)
    }

    fn extract_type_shape(
        &self,
        die_ref: DieRef,
        active_stack: &mut Vec<DieRef>,
        ctx: &mut ExtractCtx,
    ) -> Result<TypeShape, DwarfGuardError> {
        let die_ref = self.resolve_forward_decl(die_ref)?;
        if active_stack.is_empty() {
            if let Some(cached) = ctx.memo.get(&die_ref) {
                return Ok(cached.clone());
            }
        }

        let unit = &self.units[die_ref.0];
        let entry = unit
            .entry(die_ref.1)
            .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
        let tag = entry.tag();

        let shape = match tag {
            gimli::DW_TAG_base_type => {
                let name = attr_string(self.dwarf, unit, &entry, gimli::DW_AT_name)?
                    .unwrap_or_else(|| "<base>".into());
                let byte_size = attr_u64(&entry, gimli::DW_AT_byte_size)?;
                let encoding = match entry.attr_value(gimli::DW_AT_encoding) {
                    Some(AttributeValue::Encoding(e)) => Some(e.0),
                    _ => None,
                };
                TypeShape::Base {
                    name,
                    byte_size,
                    encoding,
                }
            }
            gimli::DW_TAG_pointer_type | gimli::DW_TAG_reference_type => {
                let byte_size = attr_u64(&entry, gimli::DW_AT_byte_size)?.unwrap_or(8);
                let pointee = if let Some(inner) =
                    self.die_attr_ref(die_ref.0, &entry, gimli::DW_AT_type)?
                {
                    self.extract_type_shape(inner, active_stack, ctx)?
                } else {
                    TypeShape::Void
                };
                TypeShape::Pointer {
                    byte_size,
                    pointee: Box::new(pointee),
                }
            }
            gimli::DW_TAG_typedef => {
                let name = attr_string(self.dwarf, unit, &entry, gimli::DW_AT_name)?
                    .unwrap_or_else(|| "<typedef>".into());
                let inner = if let Some(inner_ref) =
                    self.die_attr_ref(die_ref.0, &entry, gimli::DW_AT_type)?
                {
                    self.extract_type_shape(inner_ref, active_stack, ctx)?
                } else {
                    TypeShape::Void
                };
                TypeShape::Typedef {
                    name,
                    inner: Box::new(inner),
                }
            }
            gimli::DW_TAG_const_type | gimli::DW_TAG_volatile_type | gimli::DW_TAG_restrict_type => {
                let qtag = match tag {
                    gimli::DW_TAG_const_type => "const",
                    gimli::DW_TAG_volatile_type => "volatile",
                    _ => "restrict",
                };
                let inner = if let Some(inner_ref) =
                    self.die_attr_ref(die_ref.0, &entry, gimli::DW_AT_type)?
                {
                    self.extract_type_shape(inner_ref, active_stack, ctx)?
                } else {
                    TypeShape::Void
                };
                TypeShape::Qualifier {
                    tag: qtag,
                    inner: Box::new(inner),
                }
            }
            gimli::DW_TAG_array_type => {
                let byte_size = attr_u64(&entry, gimli::DW_AT_byte_size)?;
                let element = if let Some(inner_ref) =
                    self.die_attr_ref(die_ref.0, &entry, gimli::DW_AT_type)?
                {
                    self.extract_type_shape(inner_ref, active_stack, ctx)?
                } else {
                    TypeShape::Void
                };
                let mut bounds = Vec::new();
                let mut tree = unit
                    .entries_tree(Some(die_ref.1))
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let root = tree
                    .root()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let mut children = root.children();
                while let Some(child) = children
                    .next()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
                {
                    if child.entry().tag() == gimli::DW_TAG_subrange_type {
                        let count = if let Some(c) =
                            attr_u64(child.entry(), gimli::DW_AT_count)?
                        {
                            Some(c)
                        } else {
                            attr_u64(child.entry(), gimli::DW_AT_upper_bound)?
                                .map(|ub| ub.saturating_add(1))
                        };
                        bounds.push(count);
                    }
                }
                TypeShape::Array {
                    byte_size,
                    element: Box::new(element),
                    bounds,
                }
            }
            gimli::DW_TAG_structure_type | gimli::DW_TAG_union_type => {
                let is_union = tag == gimli::DW_TAG_union_type;
                let kind_str = if is_union { "union" } else { "struct" };
                let byte_size = attr_u64(&entry, gimli::DW_AT_byte_size)?;

                // Named struct/union: short-circuit at reference site and queue full
                // extraction onto `ctx.worklist` (at most once per DieRef). This avoids
                // exponential blowup on cyclic kernel/VFS graphs while staying order-independent.
                if let Some(name) = attr_string(self.dwarf, unit, &entry, gimli::DW_AT_name)? {
                    if ctx.visited_named.insert(die_ref) {
                        ctx.worklist.push(die_ref);
                    }
                    TypeShape::CycleRef {
                        kind: kind_str,
                        name,
                        byte_size,
                    }
                } else {
                    // Anonymous struct/union: expand inline without offset-dependent name.
                    let is_declaration = attr_flag(&entry, gimli::DW_AT_declaration);
                    if active_stack.contains(&die_ref) {
                        return Ok(TypeShape::CycleRef {
                            kind: kind_str,
                            name: "<anonymous>".into(),
                            byte_size,
                        });
                    }
                    active_stack.push(die_ref);
                    let mut members = Vec::new();
                    let mut tree = unit
                        .entries_tree(Some(die_ref.1))
                        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                    let root = tree
                        .root()
                        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                    let mut children = root.children();
                    while let Some(child) = children
                        .next()
                        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
                    {
                        let c_entry = child.entry();
                        if c_entry.tag() != gimli::DW_TAG_member {
                            continue;
                        }
                        let m_name = attr_string(self.dwarf, unit, c_entry, gimli::DW_AT_name)?
                            .unwrap_or_else(|| "<anon-field>".into());
                        let offset = attr_member_location(unit, c_entry)?;
                        let bit_size = attr_u64(c_entry, gimli::DW_AT_bit_size)?;
                        let bit_offset = attr_i64(c_entry, gimli::DW_AT_bit_offset)?;
                        let data_bit_offset = attr_u64(c_entry, gimli::DW_AT_data_bit_offset)?;
                        let ty = if let Some(tref) =
                            self.die_attr_ref(die_ref.0, c_entry, gimli::DW_AT_type)?
                        {
                            self.extract_type_shape(tref, active_stack, ctx)?
                        } else {
                            TypeShape::Void
                        };
                        members.push(MemberShape {
                            name: m_name,
                            offset,
                            bit_size,
                            bit_offset,
                            data_bit_offset,
                            ty,
                        });
                    }
                    active_stack.pop();

                    TypeShape::StructOrUnion {
                        is_union,
                        name: "<anonymous>".into(),
                        byte_size,
                        is_declaration,
                        members,
                    }
                }
            }
            gimli::DW_TAG_enumeration_type => {
                let byte_size = attr_u64(&entry, gimli::DW_AT_byte_size)?;
                if let Some(name) = attr_string(self.dwarf, unit, &entry, gimli::DW_AT_name)? {
                    if ctx.visited_named.insert(die_ref) {
                        ctx.worklist.push(die_ref);
                    }
                    TypeShape::CycleRef {
                        kind: "enum",
                        name,
                        byte_size,
                    }
                } else {
                    let underlying = if let Some(tref) =
                        self.die_attr_ref(die_ref.0, &entry, gimli::DW_AT_type)?
                    {
                        self.extract_type_shape(tref, active_stack, ctx)?
                    } else {
                        TypeShape::Void
                    };
                    let mut enumerators = Vec::new();
                    let mut tree = unit
                        .entries_tree(Some(die_ref.1))
                        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                    let root = tree
                        .root()
                        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                    let mut children = root.children();
                    while let Some(child) = children
                        .next()
                        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
                    {
                        let c_entry = child.entry();
                        if c_entry.tag() != gimli::DW_TAG_enumerator {
                            continue;
                        }
                        let e_name = attr_string(self.dwarf, unit, c_entry, gimli::DW_AT_name)?
                            .unwrap_or_else(|| "<enumerator>".into());
                        let val = attr_i128(c_entry, gimli::DW_AT_const_value)?.unwrap_or(0);
                        enumerators.push((e_name, val));
                    }
                    TypeShape::Enum {
                        name: "<anonymous-enum>".into(),
                        byte_size,
                        underlying: Box::new(underlying),
                        enumerators,
                    }
                }
            }
            gimli::DW_TAG_subroutine_type => {
                if active_stack.contains(&die_ref) {
                    return Ok(TypeShape::Opaque("subroutine-cycle".into()));
                }
                active_stack.push(die_ref);
                let ret = if let Some(tref) =
                    self.die_attr_ref(die_ref.0, &entry, gimli::DW_AT_type)?
                {
                    self.extract_type_shape(tref, active_stack, ctx)?
                } else {
                    TypeShape::Void
                };
                let mut params = Vec::new();
                let mut tree = unit
                    .entries_tree(Some(die_ref.1))
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let root = tree
                    .root()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
                let mut children = root.children();
                while let Some(child) = children
                    .next()
                    .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?
                {
                    if child.entry().tag() == gimli::DW_TAG_formal_parameter {
                        let pty = if let Some(tref) =
                            self.die_attr_ref(die_ref.0, child.entry(), gimli::DW_AT_type)?
                        {
                            self.extract_type_shape(tref, active_stack, ctx)?
                        } else {
                            TypeShape::Void
                        };
                        params.push(pty);
                    }
                }
                active_stack.pop();
                TypeShape::Subroutine {
                    ret: Box::new(ret),
                    params,
                }
            }
            other => TypeShape::Opaque(format!("{other:?}")),
        };

        if active_stack.is_empty() {
            ctx.memo.insert(die_ref, shape.clone());
        }
        Ok(shape)
    }
}

#[derive(Default)]
struct ExtractCtx {
    aggregates: BTreeMap<String, TypeShape>,
    visited_named: HashSet<DieRef>,
    worklist: Vec<DieRef>,
    memo: HashMap<DieRef, TypeShape>,
}

fn attr_flag(
    entry: &gimli::DebuggingInformationEntry<DwarfReader<'_>>,
    attr: gimli::DwAt,
) -> bool {
    matches!(entry.attr_value(attr), Some(AttributeValue::Flag(true)))
}

fn attr_string(
    dwarf: &Dwarf<DwarfReader<'_>>,
    unit: &Unit<DwarfReader<'_>>,
    entry: &gimli::DebuggingInformationEntry<DwarfReader<'_>>,
    attr: gimli::DwAt,
) -> Result<Option<String>, DwarfGuardError> {
    let Some(val) = entry.attr_value(attr) else {
        return Ok(None);
    };
    let slice = dwarf
        .attr_string(unit, val)
        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
    let bytes = slice
        .to_slice()
        .map_err(|e| DwarfGuardError::Dwarf(e.to_string()))?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn attr_u64(
    entry: &gimli::DebuggingInformationEntry<DwarfReader<'_>>,
    attr: gimli::DwAt,
) -> Result<Option<u64>, DwarfGuardError> {
    let Some(val) = entry.attr_value(attr) else {
        return Ok(None);
    };
    Ok(val.udata_value())
}

fn attr_i64(
    entry: &gimli::DebuggingInformationEntry<DwarfReader<'_>>,
    attr: gimli::DwAt,
) -> Result<Option<i64>, DwarfGuardError> {
    let Some(val) = entry.attr_value(attr) else {
        return Ok(None);
    };
    Ok(val.sdata_value())
}

fn attr_i128(
    entry: &gimli::DebuggingInformationEntry<DwarfReader<'_>>,
    attr: gimli::DwAt,
) -> Result<Option<i128>, DwarfGuardError> {
    let Some(val) = entry.attr_value(attr) else {
        return Ok(None);
    };
    if let Some(s) = val.sdata_value() {
        return Ok(Some(i128::from(s)));
    }
    if let Some(u) = val.udata_value() {
        return Ok(Some(i128::from(u)));
    }
    Ok(None)
}

fn attr_member_location(
    unit: &Unit<DwarfReader<'_>>,
    entry: &gimli::DebuggingInformationEntry<DwarfReader<'_>>,
) -> Result<Option<u64>, DwarfGuardError> {
    let Some(val) = entry.attr_value(gimli::DW_AT_data_member_location) else {
        return Ok(None);
    };
    if let Some(u) = val.udata_value() {
        return Ok(Some(u));
    }
    if let AttributeValue::Exprloc(expr) = val {
        let mut ops = expr.operations(unit.encoding());
        if let Ok(Some(Operation::PlusConstant { value })) = ops.next() {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// Compare DWARF type layouts and signatures for every changed function between
/// baseline `.o` and patched `.o`. Fails closed on missing DWARF or any ABI/layout delta.
pub fn verify_dwarf_abi_unchanged(
    base_obj_bytes: &[u8],
    patched_obj_bytes: &[u8],
    changed_functions: &[String],
    base_reloc_syms: &HashMap<String, HashSet<String>>,
    patched_reloc_syms: &HashMap<String, HashSet<String>>,
) -> Result<(), DwarfGuardError> {
    if changed_functions.is_empty() {
        return Ok(());
    }

    let base_elf =
        object::File::parse(base_obj_bytes).map_err(|e| DwarfGuardError::Elf(e.to_string()))?;
    let patched_elf =
        object::File::parse(patched_obj_bytes).map_err(|e| DwarfGuardError::Elf(e.to_string()))?;

    let base_secs = OwnedDwarfSections::load(&base_elf)?;
    let patched_secs = OwnedDwarfSections::load(&patched_elf)?;

    let base_dwarf = base_secs.as_dwarf()?;
    let patched_dwarf = patched_secs.as_dwarf()?;

    let base_index = DwarfIndex::build(&base_dwarf)?;
    let patched_index = DwarfIndex::build(&patched_dwarf)?;

    for fn_name in changed_functions {
        let base_syms = base_reloc_syms
            .get(fn_name)
            .cloned()
            .unwrap_or_default();
        let patched_syms = patched_reloc_syms
            .get(fn_name)
            .cloned()
            .unwrap_or_default();

        let base_abi = base_index
            .collect_function_abi(fn_name, &base_syms)?
            .ok_or_else(|| DwarfGuardError::MissingFunctionDebugInfo(fn_name.clone()))?;
        let patched_abi = patched_index
            .collect_function_abi(fn_name, &patched_syms)?
            .ok_or_else(|| DwarfGuardError::MissingFunctionDebugInfo(fn_name.clone()))?;

        // 1. Check all referenced struct/union/enum aggregates present in either side
        let all_agg_names: BTreeSet<&String> = base_abi
            .referenced_aggregates
            .keys()
            .chain(patched_abi.referenced_aggregates.keys())
            .collect();

        for type_name in all_agg_names {
            match (
                base_abi.referenced_aggregates.get(type_name),
                patched_abi.referenced_aggregates.get(type_name),
            ) {
                (Some(b_shape), Some(p_shape)) => {
                    if let Some(detail) = diff_type_shape(b_shape, p_shape) {
                        return Err(DwarfGuardError::AbiLayoutChanged {
                            type_name: type_name.clone(),
                            detail,
                        });
                    }
                }
                (None, Some(_)) => {
                    // Patched function started referencing an aggregate not present
                    // in baseline function's DWARF. Check if that aggregate exists in
                    // baseline CU at all; if it does and changed, fail closed.
                    if let Some(detail) =
                        check_named_aggregate_across_units(&base_index, &patched_abi.referenced_aggregates[type_name])?
                    {
                        return Err(DwarfGuardError::AbiLayoutChanged {
                            type_name: type_name.clone(),
                            detail,
                        });
                    }
                }
                (Some(_), None) => {
                    // Baseline aggregate dropped from patched function; check if its
                    // definition in patched CU changed anyway.
                    if let Some(detail) =
                        check_named_aggregate_across_units(&patched_index, &base_abi.referenced_aggregates[type_name])?
                    {
                        return Err(DwarfGuardError::AbiLayoutChanged {
                            type_name: type_name.clone(),
                            detail,
                        });
                    }
                }
                (None, None) => {}
            }
        }

        // 2. Check function signature (return type + formal parameter count & types)
        if let Some(detail) = diff_type_shape(&base_abi.ret, &patched_abi.ret) {
            return Err(DwarfGuardError::AbiLayoutChanged {
                type_name: format!("function {fn_name} return type"),
                detail,
            });
        }
        if base_abi.params.len() != patched_abi.params.len() {
            return Err(DwarfGuardError::AbiLayoutChanged {
                type_name: format!("function {fn_name} signature"),
                detail: format!(
                    "parameter count changed from {} to {}",
                    base_abi.params.len(),
                    patched_abi.params.len()
                ),
            });
        }
        for (idx, (bp, pp)) in base_abi.params.iter().zip(patched_abi.params.iter()).enumerate() {
            if let Some(detail) = diff_type_shape(bp, pp) {
                return Err(DwarfGuardError::AbiLayoutChanged {
                    type_name: format!("function {fn_name} parameter #{idx}"),
                    detail,
                });
            }
        }
    }

    Ok(())
}

fn check_named_aggregate_across_units(
    other_index: &DwarfIndex<'_>,
    shape: &TypeShape,
) -> Result<Option<String>, DwarfGuardError> {
    let (kind, name) = match shape {
        TypeShape::StructOrUnion { is_union, name, .. } => {
            (if *is_union { "union" } else { "struct" }, name.as_str())
        }
        TypeShape::Enum { name, .. } => ("enum", name.as_str()),
        _ => return Ok(None),
    };
    if let Some(&other_ref) = other_index.named_aggregates.get(&(kind, name.to_owned())) {
        let mut dummy = ExtractCtx::default();
        if let Some(other_shape) = other_index.extract_aggregate_definition(other_ref, &mut dummy)? {
            return Ok(diff_type_shape(&other_shape, shape));
        }
    }
    Ok(None)
}

fn diff_type_shape(a: &TypeShape, b: &TypeShape) -> Option<String> {
    if a == b {
        return None;
    }
    match (a, b) {
        (
            TypeShape::StructOrUnion {
                is_union: ua,
                name: na,
                byte_size: sa,
                is_declaration: da,
                members: ma,
            },
            TypeShape::StructOrUnion {
                is_union: ub,
                name: nb,
                byte_size: sb,
                is_declaration: db,
                members: mb,
            },
        ) => {
            if ua != ub {
                return Some(format!("struct/union kind changed for '{na}'"));
            }
            if na != nb {
                return Some(format!("record name changed: '{na}' vs '{nb}'"));
            }
            if da != db {
                return Some(format!("declaration completeness changed for '{na}'"));
            }
            if sa != sb {
                return Some(format!(
                    "DW_AT_byte_size changed from {sa:?} to {sb:?}"
                ));
            }
            if ma.len() != mb.len() {
                return Some(format!(
                    "field count changed from {} to {}",
                    ma.len(),
                    mb.len()
                ));
            }
            for (i, (fa, fb)) in ma.iter().zip(mb.iter()).enumerate() {
                if fa.name != fb.name {
                    return Some(format!(
                        "field #{i} renamed from '{}' to '{}'",
                        fa.name, fb.name
                    ));
                }
                if fa.offset != fb.offset {
                    return Some(format!(
                        "field '{}' DW_AT_data_member_location changed from {:?} to {:?}",
                        fa.name, fa.offset, fb.offset
                    ));
                }
                if fa.bit_size != fb.bit_size
                    || fa.bit_offset != fb.bit_offset
                    || fa.data_bit_offset != fb.data_bit_offset
                {
                    return Some(format!(
                        "bitfield layout changed for field '{}'",
                        fa.name
                    ));
                }
                if let Some(d) = diff_type_shape(&fa.ty, &fb.ty) {
                    return Some(format!("field '{}' type changed: {d}", fa.name));
                }
            }
            None
        }
        (
            TypeShape::Enum {
                name: na,
                byte_size: sa,
                underlying: ua,
                enumerators: ea,
            },
            TypeShape::Enum {
                name: nb,
                byte_size: sb,
                underlying: ub,
                enumerators: eb,
            },
        ) => {
            if na != nb {
                return Some(format!("enum name changed: '{na}' vs '{nb}'"));
            }
            if sa != sb {
                return Some(format!("enum byte_size changed from {sa:?} to {sb:?}"));
            }
            if let Some(d) = diff_type_shape(ua, ub) {
                return Some(format!("enum underlying type changed: {d}"));
            }
            if ea != eb {
                return Some(format!("enum values changed: {ea:?} vs {eb:?}"));
            }
            None
        }
        (
            TypeShape::Typedef { name: na, inner: ia },
            TypeShape::Typedef { name: nb, inner: ib },
        ) => {
            if na != nb {
                return Some(format!("typedef changed from '{na}' to '{nb}'"));
            }
            diff_type_shape(ia, ib)
        }
        (
            TypeShape::Pointer {
                byte_size: sa,
                pointee: pa,
            },
            TypeShape::Pointer {
                byte_size: sb,
                pointee: pb,
            },
        ) => {
            if sa != sb {
                return Some(format!("pointer size changed: {sa} vs {sb}"));
            }
            diff_type_shape(pa, pb)
        }
        (
            TypeShape::Qualifier { tag: ta, inner: ia },
            TypeShape::Qualifier { tag: tb, inner: ib },
        ) => {
            if ta != tb {
                return Some(format!("qualifier changed: {ta} vs {tb}"));
            }
            diff_type_shape(ia, ib)
        }
        (
            TypeShape::Array {
                byte_size: sa,
                element: ea,
                bounds: ba,
            },
            TypeShape::Array {
                byte_size: sb,
                element: eb,
                bounds: bb,
            },
        ) => {
            if sa != sb || ba != bb {
                return Some(format!(
                    "array bounds/size changed: ({sa:?}, {ba:?}) vs ({sb:?}, {bb:?})"
                ));
            }
            diff_type_shape(ea, eb)
        }
        (
            TypeShape::CycleRef {
                kind: ka,
                name: na,
                byte_size: sa,
            },
            TypeShape::CycleRef {
                kind: kb,
                name: nb,
                byte_size: sb,
            },
        ) => Some(format!(
            "{ka} {na} vs {kb} {nb}: DW_AT_byte_size changed from {sa:?} to {sb:?}"
        )),
        (
            TypeShape::Base {
                name: na,
                byte_size: sa,
                encoding: ea,
            },
            TypeShape::Base {
                name: nb,
                byte_size: sb,
                encoding: eb,
            },
        ) => Some(format!(
            "base type changed: ({na}, size={sa:?}, enc={ea:?}) vs ({nb}, size={sb:?}, enc={eb:?})"
        )),
        _ => Some(format!("type mismatch: {a:?} vs {b:?}")),
    }
}
