//! Bounded, checksum-keyed compiled-ISA pipeline cache for Tier-3 RDNA4 shaders.
//!
//! Avoids repeating SPIR-V translation, GIR optimization, and RDNA4 codegen
//! across pipelines/processes while keeping every on-disk entry strictly
//! bounded and validated before deserialization.

#![cfg_attr(not(target_os = "freebsd"), allow(dead_code))]

use crate::tier3_common::isa_cache::{ByteDiskCache, CacheError, CacheStats};
use atrium_gir::{DescriptorArrayDecl, DescriptorArrayKind, Interp, Stage};
use atrium_rdna4_compiler::{
    vertex_fetch::{VertexAttribute, VertexFormat, MAX_VERTEX_BINDINGS},
    Abi, Binary, MAX_DESC_ACCEL_STRUCTS, MAX_DESC_ARRAYS, MAX_DESC_BUFFERS, MAX_DESC_IMAGES,
    MAX_DESC_SAMPLERS,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::io::RawFd;
#[cfg(test)]
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const CACHE_VERSION_TAG: &[u8] = b"atrium-rdna4-isa-m2-v8";
const RECORD_MAGIC: [u8; 4] = *b"AT13";
const RECORD_VERSION: u16 = 2;
/// Bump whenever shader codegen or ABI layout changes so stale entries are never loaded.
const COMPILER_VERSION: u32 = 8;

const MAX_MEM_ENTRIES: usize = 256;
const MAX_DISK_ENTRIES: usize = 256;
const MAX_ENTRY_BYTES: usize = 1024 * 1024;
const MAX_CODE_DWORDS: usize = MAX_ENTRY_BYTES / 4;
const MAX_VGPRS: u32 = 256;
const MAX_SGPRS: u32 = 106;
const MAX_LDS_BYTES: u32 = 64 * 1024;
const MAX_GFX12_SCRATCH_DWORDS: u32 = 65_536;
const MAX_EXPORTS: usize = 32;
const MAX_VARYINGS: usize = 16;
const MAX_VERTEX_ATTRIBUTES: usize = 32;
const VALID_PS_INPUT_ENA_MASK: u32 = (1 << 1) | (1 << 5) | (0xf << 8) | (1 << 12);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum SerStage {
    Compute,
    Vertex,
    Fragment,
    RayGeneration,
    Intersection,
    AnyHit,
    ClosestHit,
    Miss,
    Callable,
}

impl From<Stage> for SerStage {
    fn from(s: Stage) -> Self {
        match s {
            Stage::Compute => Self::Compute,
            Stage::Vertex => Self::Vertex,
            Stage::Fragment => Self::Fragment,
            Stage::RayGeneration => Self::RayGeneration,
            Stage::Intersection => Self::Intersection,
            Stage::AnyHit => Self::AnyHit,
            Stage::ClosestHit => Self::ClosestHit,
            Stage::Miss => Self::Miss,
            Stage::Callable => Self::Callable,
        }
    }
}

impl From<SerStage> for Stage {
    fn from(s: SerStage) -> Self {
        match s {
            SerStage::Compute => Self::Compute,
            SerStage::Vertex => Self::Vertex,
            SerStage::Fragment => Self::Fragment,
            SerStage::RayGeneration => Self::RayGeneration,
            SerStage::Intersection => Self::Intersection,
            SerStage::AnyHit => Self::AnyHit,
            SerStage::ClosestHit => Self::ClosestHit,
            SerStage::Miss => Self::Miss,
            SerStage::Callable => Self::Callable,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum SerInterp {
    Smooth,
    NoPerspective,
    Flat,
}

impl From<Interp> for SerInterp {
    fn from(i: Interp) -> Self {
        match i {
            Interp::Smooth => Self::Smooth,
            Interp::NoPerspective => Self::NoPerspective,
            Interp::Flat => Self::Flat,
        }
    }
}

impl From<SerInterp> for Interp {
    fn from(i: SerInterp) -> Self {
        match i {
            SerInterp::Smooth => Self::Smooth,
            SerInterp::NoPerspective => Self::NoPerspective,
            SerInterp::Flat => Self::Flat,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum SerDescKind {
    Buffer,
    SampledImage,
    StorageImage,
    Sampler,
    CombinedImageSampler,
    AccelerationStructure,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerDescArrayDecl {
    set: u32,
    binding: u32,
    kind: SerDescKind,
    max_count: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerVertexAttr {
    location: u32,
    binding: u32,
    format: u32,
    offset: u32,
    stride: u32,
    per_instance: bool,
    divisor: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerAbi {
    stage: SerStage,
    buffers: Vec<(u32, u32)>,
    images: Vec<(u32, u32)>,
    samplers: Vec<(u32, u32)>,
    accel_structs: Vec<(u32, u32)>,
    descriptor_arrays: Vec<SerDescArrayDecl>,
    push: bool,
    #[serde(default)]
    inline_push_dwords: u8,
    num_workgroups: bool,
    draw_index: bool,
    view_index: bool,
    descriptor_table: bool,
    buffer_sizes: bool,
    #[serde(default)]
    vertex_buffer_sizes: bool,
    vs_params: u8,
    gs_prim_export: bool,
    vertex_attributes: Vec<SerVertexAttr>,
    /// GFX10.3 code: its user-SGPR layout has no attribute-ring SGPRs.
    #[serde(default)]
    gfx10: bool,
}

impl From<&Abi> for SerAbi {
    fn from(a: &Abi) -> Self {
        Self {
            stage: a.stage.into(),
            buffers: a.buffers.clone(),
            images: a.images.clone(),
            samplers: a.samplers.clone(),
            accel_structs: a.accel_structs.clone(),
            descriptor_arrays: a
                .descriptor_arrays
                .iter()
                .map(|d| SerDescArrayDecl {
                    set: d.set,
                    binding: d.binding,
                    kind: match d.kind {
                        DescriptorArrayKind::Buffer => SerDescKind::Buffer,
                        DescriptorArrayKind::SampledImage => SerDescKind::SampledImage,
                        DescriptorArrayKind::StorageImage => SerDescKind::StorageImage,
                        DescriptorArrayKind::Sampler => SerDescKind::Sampler,
                        DescriptorArrayKind::CombinedImageSampler => {
                            SerDescKind::CombinedImageSampler
                        }
                        DescriptorArrayKind::AccelerationStructure => {
                            SerDescKind::AccelerationStructure
                        }
                    },
                    max_count: d.max_count,
                })
                .collect(),
            push: a.push,
            inline_push_dwords: a.inline_push_dwords,
            num_workgroups: a.num_workgroups,
            draw_index: a.draw_index,
            view_index: a.view_index,
            descriptor_table: a.descriptor_table,
            buffer_sizes: a.buffer_sizes,
            vertex_buffer_sizes: a.vertex_buffer_sizes,
            vs_params: a.vs_params,
            gs_prim_export: a.gs_prim_export,
            gfx10: a.gfx10,
            vertex_attributes: a
                .vertex_attributes()
                .iter()
                .map(|v| SerVertexAttr {
                    location: v.location,
                    binding: v.binding,
                    format: v.format,
                    offset: v.offset,
                    stride: v.stride,
                    per_instance: v.per_instance,
                    divisor: v.divisor,
                })
                .collect(),
        }
    }
}

impl From<SerAbi> for Abi {
    fn from(s: SerAbi) -> Self {
        let descriptor_arrays = s
            .descriptor_arrays
            .into_iter()
            .map(|d| DescriptorArrayDecl {
                set: d.set,
                binding: d.binding,
                kind: match d.kind {
                    SerDescKind::Buffer => DescriptorArrayKind::Buffer,
                    SerDescKind::SampledImage => DescriptorArrayKind::SampledImage,
                    SerDescKind::StorageImage => DescriptorArrayKind::StorageImage,
                    SerDescKind::Sampler => DescriptorArrayKind::Sampler,
                    SerDescKind::CombinedImageSampler => DescriptorArrayKind::CombinedImageSampler,
                    SerDescKind::AccelerationStructure => {
                        DescriptorArrayKind::AccelerationStructure
                    }
                },
                max_count: d.max_count,
            })
            .collect();
        let attrs = s
            .vertex_attributes
            .into_iter()
            .map(|v| VertexAttribute {
                location: v.location,
                binding: v.binding,
                format: v.format,
                offset: v.offset,
                stride: v.stride,
                per_instance: v.per_instance,
                divisor: v.divisor,
            })
            .collect();
        let mut abi = Abi::from_parts(
            s.stage.into(),
            s.buffers,
            s.images,
            s.samplers,
            s.accel_structs,
            descriptor_arrays,
            s.push,
            s.num_workgroups,
            s.draw_index,
            s.view_index,
            s.descriptor_table,
            s.vs_params,
            s.gs_prim_export,
            attrs,
        )
        .with_buffer_sizes(s.buffer_sizes)
        .with_vertex_buffer_sizes(s.vertex_buffer_sizes)
        .with_inline_push_dwords(s.inline_push_dwords);
        // The record's own layout wins over what from_parts / builder helpers
        // derived (such as promoting descriptor_table or forcing push = true).
        abi.gfx10 = s.gfx10;
        abi.descriptor_table = s.descriptor_table;
        abi.push = s.push;
        abi
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerBinary {
    code: Vec<u32>,
    vgprs: u32,
    sgprs: u32,
    abi: SerAbi,
    local_size: [u32; 3],
    lds_bytes: u32,
    scratch_dwords: u32,
    uses_barrier: bool,
    wave64_safe: bool,
    ps_input_ena: u32,
    exports: Vec<(u8, u8)>,
    vs_params: Vec<u32>,
    ps_inputs: Vec<(u32, SerInterp)>,
    ps_primitive_id: bool,
    gs_prim_export: bool,
}

impl From<&Binary> for SerBinary {
    fn from(b: &Binary) -> Self {
        Self {
            code: b.code.clone(),
            vgprs: b.vgprs,
            sgprs: b.sgprs,
            abi: (&b.abi).into(),
            local_size: b.local_size,
            lds_bytes: b.lds_bytes,
            scratch_dwords: b.scratch_dwords,
            uses_barrier: b.uses_barrier,
            wave64_safe: b.wave64_safe,
            ps_input_ena: b.ps_input_ena,
            exports: b.exports.clone(),
            vs_params: b.vs_params.clone(),
            ps_inputs: b.ps_inputs.iter().map(|&(l, i)| (l, i.into())).collect(),
            ps_primitive_id: b.ps_primitive_id,
            gs_prim_export: b.gs_prim_export,
        }
    }
}

impl From<SerBinary> for Binary {
    fn from(s: SerBinary) -> Self {
        Self {
            code: s.code,
            vgprs: s.vgprs,
            sgprs: s.sgprs,
            abi: s.abi.into(),
            local_size: s.local_size,
            lds_bytes: s.lds_bytes,
            scratch_dwords: s.scratch_dwords,
            uses_barrier: s.uses_barrier,
            wave64_safe: s.wave64_safe,
            ps_input_ena: s.ps_input_ena,
            exports: s.exports,
            vs_params: s.vs_params,
            ps_inputs: s
                .ps_inputs
                .into_iter()
                .map(|(l, i)| (l, i.into()))
                .collect(),
            ps_primitive_id: s.ps_primitive_id,
            gs_prim_export: s.gs_prim_export,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedRecord {
    magic: [u8; 4],
    record_version: u16,
    compiler_version: u32,
    target_is_gfx10: bool,
    key: [u8; 32],
    binary: SerBinary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedIsaHit {
    pub binary: Binary,
    pub extra_u32: u32,
    pub extra_u8: u8,
    pub extra_bool: bool,
}

fn byte_cache() -> &'static ByteDiskCache {
    static BYTE_CACHE: OnceLock<ByteDiskCache> = OnceLock::new();
    BYTE_CACHE.get_or_init(|| {
        // Decoded `CachedIsaHit` entries live once in `mem_cache()`; keep `max_mem_entries = 0`
        // inside `ByteDiskCache` to avoid duplicate raw byte copies and double-counting.
        ByteDiskCache::new(
            "ATRIUM_RDNA4_ISA_CACHE_DIR",
            "ATRIUM_RDNA4_DISABLE_ISA_CACHE",
            "/tmp/atrium-rdna4-isa-cache",
            CACHE_VERSION_TAG,
            0,
            MAX_DISK_ENTRIES,
            MAX_ENTRY_BYTES,
        )
    })
}

fn mem_cache() -> &'static Mutex<HashMap<[u8; 32], CachedIsaHit>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], CachedIsaHit>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(all(unix, test))]
fn open_dirfd_path(dir: &Path) -> Option<RawFd> {
    ByteDiskCache::open_dirfd_path(dir)
}

/// Adopt a pre-opened persistent shader cache directory descriptor by borrowing and duplicating it.
#[cfg(unix)]
pub(crate) fn adopt_dirfd(fd: RawFd) -> Result<(), CacheError> {
    byte_cache().adopt_dirfd(fd)
}

/// Adopt an already-owned persistent shader cache directory descriptor (e.g. fd 4 from `main.rs`).
#[cfg(unix)]
pub(crate) fn adopt_owned_dirfd(fd: std::os::unix::io::OwnedFd) -> Result<(), CacheError> {
    byte_cache().adopt_owned_dirfd(fd)
}

/// Disable path-based fallback so jailed executors never open `/tmp` or any default path.
pub(crate) fn disable_path_fallback() {
    byte_cache().disable_path_fallback();
}

/// True if path-based fallback has been disabled.
pub(crate) fn path_fallback_disabled() -> bool {
    byte_cache().path_fallback_disabled()
}

/// True if a cache directory descriptor has already been adopted or initialized.
#[cfg(unix)]
pub(crate) fn has_dirfd() -> bool {
    byte_cache().has_dirfd()
}

/// Pre-open the on-disk ISA cache directory before entering Capsicum capability mode.
pub(crate) fn init_dirfd() {
    let _ = byte_cache().init_dirfd();
}

/// Record a shader compilation performed after a cache miss.
pub(crate) fn record_compile() {
    byte_cache().record_compile();
}

/// Snapshot current ISA cache activity counters.
pub(crate) fn stats() -> CacheStats {
    byte_cache().stats()
}

#[cfg(test)]
fn hex_key(key: &[u8; 32]) -> String {
    ByteDiskCache::hex_key(key)
}

pub(crate) fn compute_cache_key(kind_tag: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    compute_cache_key_for(
        super::target::is_gfx10(),
        COMPILER_VERSION,
        kind_tag,
        parts,
    )
}

pub(crate) fn compute_cache_key_for(
    is_gfx10: bool,
    compiler_version: u32,
    kind_tag: &[u8],
    parts: &[&[u8]],
) -> [u8; 32] {
    let target_tag: &[u8] = if is_gfx10 {
        b"target:gfx1036"
    } else {
        b"target:gfx12"
    };
    let ver_le = compiler_version.to_le_bytes();
    let mut v: Vec<&[u8]> = Vec::with_capacity(parts.len() + 2);
    v.push(target_tag);
    v.push(&ver_le);
    v.extend_from_slice(parts);
    byte_cache().compute_key(kind_tag, &v)
}

/// Verify all hardware, compiler, and ABI bounds on a deserialized `Binary`.
///
/// Prevents cross-target ISA confusion, malformed PM4 register fields, and panics
/// such as `Scratch::wave_bytes` overflow.
fn validate_binary(b: &Binary, expected_gfx10: bool) -> bool {
    if b.abi.gfx10 != expected_gfx10 {
        return false;
    }
    if b.code.is_empty() || b.code.len() > MAX_CODE_DWORDS {
        return false;
    }
    if b.vgprs > MAX_VGPRS {
        return false;
    }
    if matches!(b.abi.stage, Stage::Compute | Stage::Vertex) && b.vgprs == 0 {
        return false;
    }
    if b.sgprs > MAX_SGPRS {
        return false;
    }
    if b.lds_bytes > MAX_LDS_BYTES {
        return false;
    }
    if expected_gfx10 {
        if !matches!(b.abi.stage, Stage::Compute | Stage::Vertex | Stage::Fragment) {
            return false;
        }
        if b.scratch_dwords != 0 {
            return false;
        }
        if b.abi.gs_prim_export || b.gs_prim_export || b.ps_primitive_id {
            return false;
        }
        if b.abi.stage == Stage::Vertex && b.lds_bytes != 0 {
            return false;
        }
    } else {
        if b.scratch_dwords > MAX_GFX12_SCRATCH_DWORDS {
            return false;
        }
        if b.scratch_dwords != 0
            && b.scratch_dwords
                .checked_mul(128)
                .and_then(|v| v.checked_next_multiple_of(256))
                .is_none()
        {
            return false;
        }
    }
    if !matches!(b.abi.stage, Stage::Vertex | Stage::Fragment) {
        if b.local_size.contains(&0) {
            return false;
        }
        let lx = b.local_size[0];
        let ly = b.local_size[1];
        let lz = b.local_size[2];
        if lx
            .checked_mul(ly)
            .and_then(|t| t.checked_mul(lz))
            .and_then(|t| t.checked_mul(4))
            .is_none()
        {
            return false;
        }
    }
    if (b.ps_input_ena & !VALID_PS_INPUT_ENA_MASK) != 0 {
        return false;
    }
    if b.abi.stage != Stage::Fragment && b.ps_input_ena != 0 {
        return false;
    }
    if b.exports.len() > MAX_EXPORTS {
        return false;
    }
    for &(tgt, mask) in &b.exports {
        if mask > 0x0f || !matches!(tgt, 0..=9 | 12 | 20 | 32..=47) {
            return false;
        }
    }
    if b.vs_params.len() > MAX_VARYINGS || usize::from(b.abi.vs_params) > MAX_VARYINGS {
        return false;
    }
    if b.ps_inputs.len() > MAX_VARYINGS {
        return false;
    }
    if b.abi.gs_prim_export != b.gs_prim_export {
        return false;
    }
    if b.abi.stage != Stage::Vertex && b.gs_prim_export {
        return false;
    }
    if b.abi.stage != Stage::Fragment && b.ps_primitive_id {
        return false;
    }
    if b.abi.buffers.len() > MAX_DESC_BUFFERS
        || b.abi.images.len() > MAX_DESC_IMAGES
        || b.abi.samplers.len() > MAX_DESC_SAMPLERS
        || b.abi.accel_structs.len() > MAX_DESC_ACCEL_STRUCTS
        || b.abi.descriptor_arrays.len() > MAX_DESC_ARRAYS
        || (!b.abi.descriptor_table
            && (b.abi.buffers.len() > 8
                || !b.abi.images.is_empty()
                || !b.abi.samplers.is_empty()
                || !b.abi.accel_structs.is_empty()
                || !b.abi.descriptor_arrays.is_empty()
                || b.abi.buffer_sizes))
        || b.abi.inline_push_dwords > 16
        || (b.abi.inline_push_dwords > 0 && !b.abi.push)
        || b.abi.user_sgprs_usize() > 16
        || b.abi.desc_table_bytes() >= (1 << 23)
    {
        return false;
    }
    let attrs = b.abi.vertex_attributes();
    if attrs.len() > MAX_VERTEX_ATTRIBUTES {
        return false;
    }
    let mut seen_locs = HashSet::with_capacity(attrs.len());
    for a in attrs {
        if a.binding >= MAX_VERTEX_BINDINGS {
            return false;
        }
        let Some(fmt) = VertexFormat::from_vk_format(a.format) else {
            return false;
        };
        let align = fmt.min_align();
        if a.offset % align != 0 || a.stride % align != 0 {
            return false;
        }
        if u64::from(a.offset) + u64::from(fmt.byte_size()) > (1u64 << 31) {
            return false;
        }
        if !seen_locs.insert(a.location) {
            return false;
        }
    }
    true
}

fn decode_record_for(
    expected_key: &[u8; 32],
    expected_compiler_version: u32,
    expected_gfx10: bool,
    buf: &[u8],
) -> Option<CachedIsaHit> {
    if buf.is_empty() || buf.len() > MAX_ENTRY_BYTES {
        return None;
    }
    let (rec, trailing) = postcard::take_from_bytes::<CachedRecord>(buf).ok()?;
    if !trailing.is_empty() {
        return None;
    }
    if rec.magic != RECORD_MAGIC
        || rec.record_version != RECORD_VERSION
        || rec.compiler_version != expected_compiler_version
        || rec.target_is_gfx10 != expected_gfx10
        || rec.key != *expected_key
    {
        return None;
    }
    let binary: Binary = rec.binary.into();
    if !validate_binary(&binary, expected_gfx10) {
        return None;
    }
    Some(CachedIsaHit {
        binary,
        extra_u32: rec.extra_u32,
        extra_u8: rec.extra_u8,
        extra_bool: rec.extra_bool,
    })
}

fn encode_record_for(
    key: &[u8; 32],
    compiler_version: u32,
    target_is_gfx10: bool,
    binary: &Binary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
) -> Option<Vec<u8>> {
    if !validate_binary(binary, target_is_gfx10) {
        return None;
    }
    let rec = CachedRecord {
        magic: RECORD_MAGIC,
        record_version: RECORD_VERSION,
        compiler_version,
        target_is_gfx10,
        key: *key,
        binary: binary.into(),
        extra_u32,
        extra_u8,
        extra_bool,
    };
    let bytes = postcard::to_stdvec(&rec).ok()?;
    (bytes.len() <= MAX_ENTRY_BYTES).then_some(bytes)
}

fn encode_record(
    key: &[u8; 32],
    binary: &Binary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
) -> Option<Vec<u8>> {
    encode_record_for(
        key,
        COMPILER_VERSION,
        super::target::is_gfx10(),
        binary,
        extra_u32,
        extra_u8,
        extra_bool,
    )
}

#[cfg(test)]
pub(crate) fn lookup_dir(dir: &Path, key: &[u8; 32]) -> Option<CachedIsaHit> {
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            byte_cache().record_mem_hit();
            return Some(hit.clone());
        }
    }
    let expected_gfx10 = super::target::is_gfx10();
    let hit = byte_cache().lookup_dir_validated(dir, key, |buf| {
        decode_record_for(key, COMPILER_VERSION, expected_gfx10, buf)
    })?;
    insert_mem(*key, hit.clone());
    Some(hit)
}

#[cfg(all(unix, test))]
pub(crate) fn lookup_dirfd(dirfd: RawFd, key: &[u8; 32]) -> Option<CachedIsaHit> {
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            byte_cache().record_mem_hit();
            return Some(hit.clone());
        }
    }
    let expected_gfx10 = super::target::is_gfx10();
    let hit = byte_cache().lookup_dirfd_validated(dirfd, key, |buf| {
        decode_record_for(key, COMPILER_VERSION, expected_gfx10, buf)
    })?;
    insert_mem(*key, hit.clone());
    Some(hit)
}

fn insert_mem(key: [u8; 32], hit: CachedIsaHit) {
    if let Ok(mut guard) = mem_cache().lock() {
        if guard.len() >= MAX_MEM_ENTRIES && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, hit);
    }
}

#[cfg(test)]
pub(crate) fn store_dir(
    dir: &Path,
    key: [u8; 32],
    binary: &Binary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
) {
    let hit = CachedIsaHit {
        binary: binary.clone(),
        extra_u32,
        extra_u8,
        extra_bool,
    };
    insert_mem(key, hit);
    if let Some(bytes) = encode_record(&key, binary, extra_u32, extra_u8, extra_bool) {
        byte_cache().store_dir_bytes(dir, key, &bytes);
    }
}

#[cfg(all(unix, test))]
pub(crate) fn store_dirfd(
    dirfd: RawFd,
    key: [u8; 32],
    binary: &Binary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
) {
    let hit = CachedIsaHit {
        binary: binary.clone(),
        extra_u32,
        extra_u8,
        extra_bool,
    };
    insert_mem(key, hit);
    if let Some(bytes) = encode_record(&key, binary, extra_u32, extra_u8, extra_bool) {
        byte_cache().store_dirfd_bytes(dirfd, key, &bytes);
    }
}

pub(crate) fn lookup(key: &[u8; 32]) -> Option<CachedIsaHit> {
    if byte_cache().is_disabled() {
        byte_cache().record_miss();
        return None;
    }
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            byte_cache().record_mem_hit();
            return Some(hit.clone());
        }
    }
    let expected_gfx10 = super::target::is_gfx10();
    let hit = byte_cache().lookup_validated(key, |buf| {
        decode_record_for(key, COMPILER_VERSION, expected_gfx10, buf)
    })?;
    insert_mem(*key, hit.clone());
    Some(hit)
}

pub(crate) fn store(
    key: [u8; 32],
    binary: &Binary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
) {
    if byte_cache().is_disabled() {
        return;
    }
    let hit = CachedIsaHit {
        binary: binary.clone(),
        extra_u32,
        extra_u8,
        extra_bool,
    };
    insert_mem(key, hit);
    if let Some(bytes) = encode_record(&key, binary, extra_u32, extra_u8, extra_bool) {
        byte_cache().store_bytes(key, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_gir::{Function, Op};
    use atrium_rdna4_compiler::vertex_fetch::FORMAT_R32G32B32_SFLOAT;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;

    fn sample_binary() -> Binary {
        let f = Function {
            name: "sample_cache".into(),
            stage: Stage::Compute,
            inputs: vec![],
            outputs: vec![],
            local_size: [64, 1, 1],
            types: vec![],
            privates: vec![],
            workgroup_bytes: 0,
            buffers: vec![],
            push_bytes: 0,
            descriptor_arrays: vec![],
            ray_query_arrays: vec![],
            incoming_ray_payload: None,
            incoming_callable_data: None,
            has_explicit_rt_storage_classes: false,
            body: vec![atrium_gir::Node::Inst(atrium_gir::Inst {
                result: None,
                op: Op::Return,
            })],
        };
        Binary {
            code: vec![0xbf81_0000, 0xbf80_0000],
            vgprs: 4,
            sgprs: 6,
            abi: Abi::for_function(&f),
            local_size: [64, 1, 1],
            lds_bytes: 0,
            scratch_dwords: 0,
            uses_barrier: false,
            wave64_safe: true,
            ps_input_ena: 0,
            exports: vec![],
            vs_params: vec![],
            ps_inputs: vec![],
            ps_primitive_id: false,
            gs_prim_export: false,
        }
    }

    fn sample_vertex_binary() -> Binary {
        let mut bin = sample_binary();
        bin.code = vec![0xbf81_0000, 0xbf82_0000, 0xbf80_0000];
        bin.vgprs = 12;
        bin.sgprs = 14;
        bin.local_size = [1, 1, 1];
        bin.exports = vec![(12, 0x0f), (32, 0x0f)];
        bin.vs_params = vec![0];
        let attrs = vec![VertexAttribute {
            location: 0,
            binding: 0,
            format: FORMAT_R32G32B32_SFLOAT,
            offset: 0,
            stride: 12,
            per_instance: false,
            divisor: 0,
        }];
        bin.abi = Abi::from_parts(
            Stage::Vertex,
            vec![(0, 0)],
            vec![],
            vec![],
            vec![],
            vec![],
            true,
            false,
            false,
            false,
            true,
            1,
            false,
            attrs,
        );
        bin
    }

    fn sample_fragment_binary() -> Binary {
        let mut bin = sample_binary();
        bin.code = vec![0xbf81_0000, 0xbf83_0000, 0xbf80_0000];
        bin.vgprs = 8;
        bin.sgprs = 10;
        bin.local_size = [1, 1, 1];
        bin.ps_input_ena = 1 << 1;
        bin.exports = vec![(0, 0x0f)];
        bin.ps_inputs = vec![(0, Interp::Smooth)];
        bin.abi = Abi::from_parts(
            Stage::Fragment,
            vec![],
            vec![(0, 1)],
            vec![(0, 2)],
            vec![],
            vec![],
            false,
            false,
            false,
            false,
            true,
            0,
            false,
            vec![],
        );
        bin
    }

    fn raw_record_bytes(rec: &CachedRecord) -> Vec<u8> {
        postcard::to_stdvec(rec).expect("serialize raw record")
    }

    fn valid_record(key: [u8; 32], gfx10: bool, bin: &Binary) -> CachedRecord {
        CachedRecord {
            magic: RECORD_MAGIC,
            record_version: RECORD_VERSION,
            compiler_version: COMPILER_VERSION,
            target_is_gfx10: gfx10,
            key,
            binary: bin.into(),
            extra_u32: 7,
            extra_u8: 0b101,
            extra_bool: true,
        }
    }

    #[test]
    fn key_differentiates_target_and_compiler_version() {
        let k_g10 = compute_cache_key_for(true, COMPILER_VERSION, b"compute", &[b"spv"]);
        let k_g12 = compute_cache_key_for(false, COMPILER_VERSION, b"compute", &[b"spv"]);
        let k_vnext = compute_cache_key_for(false, COMPILER_VERSION + 1, b"compute", &[b"spv"]);
        assert_ne!(k_g10, k_g12, "gfx1036 and gfx12 keys must differ");
        assert_ne!(k_g12, k_vnext, "compiler version bump must change cache key");
    }

    #[test]
    fn gfx10_abi_survives_the_record() {
        let mut bin = sample_binary();
        bin.abi.stage = Stage::Vertex;
        bin.abi.vs_params = 2;
        bin.abi.gfx10 = true;
        bin.abi.descriptor_table = true;
        assert_eq!(bin.abi.attr_ring_sgprs(), 0);
        let key = compute_cache_key_for(true, COMPILER_VERSION, b"vs", &[b"gfx10-spv"]);
        let bytes = encode_record_for(&key, COMPILER_VERSION, true, &bin, 0, 0, false)
            .expect("encode gfx10 record");
        let hit = decode_record_for(&key, COMPILER_VERSION, true, &bytes)
            .expect("decode gfx10 record");
        let back = hit.binary;
        assert!(
            back.abi.gfx10,
            "a cached gfx10 binary came back with an RDNA4 ABI"
        );
        assert_eq!(back.abi.attr_ring_sgprs(), 0);
        assert_eq!(back.abi.base_vertex_sgpr(), bin.abi.base_vertex_sgpr());
        assert_eq!(back.abi.descriptor_table, bin.abi.descriptor_table);
    }

    #[test]
    fn disk_roundtrip_survives_mem_eviction_and_rejects_corrupt_and_oversize() {
        let dir = std::env::temp_dir().join(format!("atrium-isa-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key = compute_cache_key(b"test-compute", &[b"spirv-bytes"]);
        let bin = sample_binary();

        store_dir(&dir, key, &bin, 42, 0b101, true);
        if let Ok(mut g) = mem_cache().lock() {
            g.remove(&key);
        }
        byte_cache().evict_mem(&key);
        let hit = lookup_dir(&dir, &key).expect("on-disk hit after mem clear");
        assert_eq!(hit.binary.code, bin.code);
        assert_eq!(hit.extra_u32, 42);
        assert_eq!(hit.extra_u8, 0b101);
        assert!(hit.extra_bool);

        // Corrupt entry degrades to cache miss cleanly.
        let corrupt_key = compute_cache_key(b"test-corrupt", &[b"bad"]);
        let corrupt_path = dir.join(format!("{}.bin", hex_key(&corrupt_key)));
        fs::write(&corrupt_path, b"not-a-valid-postcard-payload").unwrap();
        assert!(lookup_dir(&dir, &corrupt_key).is_none());

        // Oversize (> 1 MiB) entry is refused before reading.
        let big_key = compute_cache_key(b"test-big", &[b"big"]);
        let big_path = dir.join(format!("{}.bin", hex_key(&big_key)));
        fs::write(&big_path, vec![0xabu8; MAX_ENTRY_BYTES + 16]).unwrap();
        assert!(lookup_dir(&dir, &big_key).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dirfd_roundtrip_survives_mem_eviction_and_rejects_corrupt_and_oversize() {
        let dir = std::env::temp_dir().join(format!(
            "atrium-isa-cache-dirfd-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let dirfd = open_dirfd_path(&dir).expect("open pre-opened dirfd");
        let key = compute_cache_key(b"test-dirfd-compute", &[b"spirv-bytes"]);
        let bin = sample_binary();

        store_dirfd(dirfd, key, &bin, 77, 0b11, true);
        if let Ok(mut g) = mem_cache().lock() {
            g.remove(&key);
        }
        byte_cache().evict_mem(&key);
        let hit = lookup_dirfd(dirfd, &key).expect("dirfd hit after mem clear");
        assert_eq!(hit.binary.code, bin.code);
        assert_eq!(hit.extra_u32, 77);
        assert_eq!(hit.extra_u8, 0b11);
        assert!(hit.extra_bool);

        let corrupt_key = compute_cache_key(b"test-dirfd-corrupt", &[b"bad"]);
        fs::write(dir.join(format!("{}.bin", hex_key(&corrupt_key))), b"corrupt").unwrap();
        assert!(lookup_dirfd(dirfd, &corrupt_key).is_none());

        let big_key = compute_cache_key(b"test-dirfd-big", &[b"big"]);
        fs::write(
            dir.join(format!("{}.bin", hex_key(&big_key))),
            vec![0xabu8; MAX_ENTRY_BYTES + 16],
        )
        .unwrap();
        assert!(lookup_dirfd(dirfd, &big_key).is_none());

        // Retry with buffer_sizes enabled in Abi and verify round-trip.
        let mut bs_bin = sample_binary();
        bs_bin.abi = bs_bin.abi.with_buffer_sizes(true);
        let bs_key = compute_cache_key(b"test-dirfd-buf-sizes", &[b"spirv-bs"]);
        store_dirfd(dirfd, bs_key, &bs_bin, 99, 0b01, false);
        if let Ok(mut g) = mem_cache().lock() {
            g.remove(&bs_key);
        }
        byte_cache().evict_mem(&bs_key);
        let bs_hit = lookup_dirfd(dirfd, &bs_key).expect("dirfd buf_sizes hit");
        assert!(bs_hit.binary.abi.buffer_sizes);
        assert!(bs_hit.binary.abi.descriptor_table);

        // SAFETY: `dirfd` was opened above and is no longer used after this line.
        unsafe { libc::close(dirfd) };
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_validation_rejects_full_corruption_and_attack_matrix() {
        let key_a = compute_cache_key_for(false, COMPILER_VERSION, b"attack", &[b"a"]);
        let key_b = compute_cache_key_for(false, COMPILER_VERSION, b"attack", &[b"b"]);
        let bin_g12 = sample_binary();
        let valid_bytes = encode_record_for(&key_a, COMPILER_VERSION, false, &bin_g12, 1, 2, true)
            .expect("valid g12 encode");
        assert!(decode_record_for(&key_a, COMPILER_VERSION, false, &valid_bytes).is_some());

        // 1. Truncated records.
        for cut in [0usize, 1, 4, valid_bytes.len() / 2, valid_bytes.len() - 1] {
            assert!(
                decode_record_for(&key_a, COMPILER_VERSION, false, &valid_bytes[..cut]).is_none(),
                "truncated len {cut} must be rejected"
            );
        }

        // 2. Trailing garbage bytes rejected by postcard::take_from_bytes.
        let mut with_trailing = valid_bytes.clone();
        with_trailing.push(0x42);
        assert!(
            decode_record_for(&key_a, COMPILER_VERSION, false, &with_trailing).is_none(),
            "trailing garbage must be rejected"
        );

        // 3. Key mismatch (renamed file attack: valid record for key_a looked up as key_b).
        assert!(
            decode_record_for(&key_b, COMPILER_VERSION, false, &valid_bytes).is_none(),
            "header key mismatch must be rejected"
        );

        // 4. Legacy AT12 magic & wrong record_version & wrong compiler_version.
        let mut bad_magic = valid_record(key_a, false, &bin_g12);
        bad_magic.magic = *b"AT12";
        assert!(decode_record_for(&key_a, COMPILER_VERSION, false, &raw_record_bytes(&bad_magic)).is_none());

        let mut bad_rver = valid_record(key_a, false, &bin_g12);
        bad_rver.record_version = 1;
        assert!(decode_record_for(&key_a, COMPILER_VERSION, false, &raw_record_bytes(&bad_rver)).is_none());

        let mut bad_cver = valid_record(key_a, false, &bin_g12);
        bad_cver.compiler_version = COMPILER_VERSION + 1;
        assert!(decode_record_for(&key_a, COMPILER_VERSION, false, &raw_record_bytes(&bad_cver)).is_none());

        // 5. Target ISA mismatch (both directions: gfx10 vs gfx12).
        let mut bin_g10 = sample_binary();
        bin_g10.abi.gfx10 = true;
        let bytes_g10 = encode_record_for(&key_a, COMPILER_VERSION, true, &bin_g10, 0, 0, false)
            .expect("valid g10 encode");
        assert!(decode_record_for(&key_a, COMPILER_VERSION, false, &bytes_g10).is_none());
        assert!(decode_record_for(&key_a, COMPILER_VERSION, true, &valid_bytes).is_none());

        // 6. Out-of-bounds shader metadata attacks.
        let mut cases: Vec<(&str, bool, Binary)> = Vec::new();
        let mut b = sample_binary();
        b.code.clear();
        cases.push(("empty code", false, b));

        let mut b = sample_binary();
        b.vgprs = 0; // invalid for Compute
        cases.push(("compute vgprs=0", false, b));

        let mut b = sample_binary();
        b.vgprs = MAX_VGPRS + 1;
        cases.push(("vgprs>256", false, b));

        let mut b = sample_binary();
        b.sgprs = MAX_SGPRS + 1;
        cases.push(("sgprs>106", false, b));

        let mut b = sample_binary();
        b.lds_bytes = MAX_LDS_BYTES + 1;
        cases.push(("lds>64KiB", false, b));

        let mut b = sample_binary();
        b.abi.gfx10 = true;
        b.scratch_dwords = 1;
        cases.push(("gfx10 nonzero scratch", true, b));

        let mut b = sample_binary();
        b.scratch_dwords = u32::MAX; // would panic in Scratch::wave_bytes!
        cases.push(("gfx12 scratch overflow", false, b));

        let mut b = sample_binary();
        b.scratch_dwords = MAX_GFX12_SCRATCH_DWORDS + 1;
        cases.push(("gfx12 scratch>cap", false, b));

        let mut b = sample_binary();
        b.exports = vec![(99, 0x0f)];
        cases.push(("invalid export target", false, b));

        let mut b = sample_binary();
        b.exports = vec![(0, 0x1f)];
        cases.push(("invalid export mask", false, b));

        let mut b = sample_binary();
        b.vs_params = vec![0; MAX_VARYINGS + 1];
        cases.push(("vs_params>16", false, b));

        let mut b = sample_binary();
        b.ps_inputs = vec![(0, Interp::Smooth); MAX_VARYINGS + 1];
        cases.push(("ps_inputs>16", false, b));

        let mut b = sample_binary();
        b.abi.buffers = vec![(0, 0); MAX_DESC_BUFFERS + 1];
        b.abi.descriptor_table = true;
        cases.push(("buffers>512", false, b));

        let mut b = sample_binary();
        b.abi.inline_push_dwords = 17;
        b.abi.push = true;
        cases.push(("inline_push>16", false, b));

        let mut b = sample_binary();
        b.abi.push = false;
        b.abi.inline_push_dwords = 4;
        cases.push(("inline_push>0 without push", false, b));

        let mut b = sample_binary();
        b.abi.descriptor_table = false;
        b.abi.images = vec![(0, 1)];
        cases.push(("images without descriptor_table", false, b));

        let mut b = sample_binary();
        b.abi.descriptor_table = false;
        b.abi.samplers = vec![(0, 1)];
        cases.push(("samplers without descriptor_table", false, b));

        let mut b = sample_binary();
        b.abi.descriptor_table = false;
        b.abi.accel_structs = vec![(0, 1)];
        cases.push(("accel_structs without descriptor_table", false, b));

        let mut b = sample_binary();
        b.abi.descriptor_table = false;
        b.abi.descriptor_arrays = vec![DescriptorArrayDecl {
            set: 0,
            binding: 1,
            kind: DescriptorArrayKind::Buffer,
            max_count: Some(4),
        }];
        cases.push(("descriptor_arrays without descriptor_table", false, b));

        let mut b = sample_binary();
        b.abi.descriptor_table = false;
        b.abi.buffer_sizes = true;
        cases.push(("buffer_sizes without descriptor_table", false, b));

        let mut b = sample_binary();
        b.local_size = [0, 0, 0];
        cases.push(("compute local_size=[0,0,0]", false, b));

        let mut b = sample_binary();
        b.local_size = [64, 0, 1];
        cases.push(("compute local_size=[64,0,1]", false, b));

        let mut b = sample_vertex_binary();
        let bad_binding_attr = vec![VertexAttribute {
            location: 0,
            binding: MAX_VERTEX_BINDINGS,
            format: FORMAT_R32G32B32_SFLOAT,
            offset: 0,
            stride: 12,
            per_instance: false,
            divisor: 0,
        }];
        b.abi = Abi::from_parts(
            Stage::Vertex,
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            false,
            false,
            false,
            false,
            true,
            0,
            false,
            bad_binding_attr,
        );
        cases.push(("vertex attr binding>=4", false, b));

        let mut b = sample_vertex_binary();
        let bad_fmt_attr = vec![VertexAttribute {
            location: 0,
            binding: 0,
            format: 0xdead_beef,
            offset: 0,
            stride: 12,
            per_instance: false,
            divisor: 0,
        }];
        b.abi = Abi::from_parts(
            Stage::Vertex,
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            false,
            false,
            false,
            false,
            true,
            0,
            false,
            bad_fmt_attr,
        );
        cases.push(("vertex attr bad format", false, b));

        for (label, gfx10, bad_bin) in cases {
            let rec = valid_record(key_a, gfx10, &bad_bin);
            let raw = raw_record_bytes(&rec);
            assert!(
                decode_record_for(&key_a, COMPILER_VERSION, gfx10, &raw).is_none(),
                "attack case '{label}' must be rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn on_disk_symlink_and_key_mismatch_increment_rejects_and_allow_clean_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "atrium-isa-cache-attack-disk-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let dirfd = open_dirfd_path(&dir).expect("open dirfd");
        let dedicated = ByteDiskCache::new(
            "ATRIUM_ISA_ATTACK_DIR_UNSET",
            "ATRIUM_ISA_ATTACK_DIS_UNSET",
            "/nonexistent",
            CACHE_VERSION_TAG,
            0,
            MAX_DISK_ENTRIES,
            MAX_ENTRY_BYTES,
        );

        let key_a = compute_cache_key_for(false, COMPILER_VERSION, b"disk-atk", &[b"a"]);
        let key_b = compute_cache_key_for(false, COMPILER_VERSION, b"disk-atk", &[b"b"]);
        let bin = sample_binary();
        let bytes_a = encode_record_for(&key_a, COMPILER_VERSION, false, &bin, 1, 2, false)
            .expect("encode a");

        // Renamed file attack: write key_a's valid bytes under key_b's filename.
        fs::write(dir.join(format!("{}.bin", hex_key(&key_b))), &bytes_a).unwrap();
        let hit = dedicated.lookup_dirfd_validated(dirfd, &key_b, |buf| {
            decode_record_for(&key_b, COMPILER_VERSION, false, buf)
        });
        assert!(hit.is_none());
        assert_eq!(dedicated.stats().disk_hits, 0);
        assert_eq!(dedicated.stats().rejects, 1);

        // Symlink attack under key_a.
        let outside = dir.join("outside.bin");
        fs::write(&outside, &bytes_a).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(format!("{}.bin", hex_key(&key_a)))).unwrap();
        let hit_sym = dedicated.lookup_dirfd_validated(dirfd, &key_a, |buf| {
            decode_record_for(&key_a, COMPILER_VERSION, false, buf)
        });
        assert!(hit_sym.is_none());
        assert_eq!(dedicated.stats().disk_hits, 0);
        assert_eq!(dedicated.stats().rejects, 2);

        // Clean recompile & atomic overwrite replaces the rejected entry and subsequently hits!
        let bytes_b = encode_record_for(&key_b, COMPILER_VERSION, false, &bin, 9, 3, true)
            .expect("encode b");
        dedicated.store_dirfd_bytes(dirfd, key_b, &bytes_b);
        let recovered = dedicated
            .lookup_dirfd_validated(dirfd, &key_b, |buf| {
                decode_record_for(&key_b, COMPILER_VERSION, false, buf)
            })
            .expect("overwritten entry must hit cleanly");
        assert_eq!(recovered.extra_u32, 9);
        assert_eq!(dedicated.stats().disk_hits, 1);
        assert_eq!(dedicated.stats().rejects, 2);

        // SAFETY: `dirfd` opened above.
        unsafe { libc::close(dirfd) };
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn multiprocess_isa_cache_child_entrypoint() {
        let Ok(role) = std::env::var("ATRIUM_ISA_CHILD_ROLE") else {
            return;
        };
        let fd: RawFd = std::env::var("ATRIUM_ISA_CACHE_FD")
            .expect("ATRIUM_ISA_CACHE_FD")
            .parse()
            .expect("valid fd");
        disable_path_fallback();
        adopt_dirfd(fd).expect("adopt inherited dirfd");
        // SAFETY: `adopt_dirfd` borrows and duplicates `fd`; closing inherited `fd`
        // verifies the ISA cache uses its private duplicate.
        assert_eq!(unsafe { libc::close(fd) }, 0);

        let fixtures: Vec<(&[u8], Binary, u32, u8, bool)> = vec![
            (b"mp-compute", sample_binary(), 11, 0b01, false),
            (b"mp-vertex", sample_vertex_binary(), 22, 0b10, true),
            (b"mp-fragment", sample_fragment_binary(), 33, 0b11, false),
        ];

        match role.as_str() {
            "cold" => {
                for (tag, bin, eu32, eu8, ebool) in &fixtures {
                    let key = compute_cache_key(tag, &[b"spirv-body"]);
                    assert!(lookup(&key).is_none(), "cold child unexpectedly hit {tag:?}");
                    record_compile();
                    store(key, bin, *eu32, *eu8, *ebool);
                }
                let s = stats();
                assert_eq!(s.compiles, 3);
                assert_eq!(s.disk_hits, 0);
                assert_eq!(s.stores, 3);
                assert_eq!(s.rejects, 0);
            }
            "warm" => {
                for (tag, expected, eu32, eu8, ebool) in &fixtures {
                    let key = compute_cache_key(tag, &[b"spirv-body"]);
                    let hit = lookup(&key).expect("warm child missed persisted ISA binary");
                    assert_eq!(hit.binary.code, expected.code);
                    assert_eq!(hit.binary.vgprs, expected.vgprs);
                    assert_eq!(hit.binary.sgprs, expected.sgprs);
                    assert_eq!(hit.binary.lds_bytes, expected.lds_bytes);
                    assert_eq!(hit.binary.abi.gfx10, expected.abi.gfx10);
                    assert_eq!(hit.binary.abi.descriptor_table, expected.abi.descriptor_table);
                    assert_eq!(
                        hit.binary.abi.vertex_attributes().len(),
                        expected.abi.vertex_attributes().len()
                    );
                    assert_eq!(hit.extra_u32, *eu32);
                    assert_eq!(hit.extra_u8, *eu8);
                    assert_eq!(hit.extra_bool, *ebool);
                }
                let s = stats();
                assert_eq!(s.compiles, 0);
                assert_eq!(s.disk_hits, 3);
                assert_eq!(s.misses, 0);
                assert_eq!(s.rejects, 0);
            }
            other => panic!("unexpected ATRIUM_ISA_CHILD_ROLE={other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn multiprocess_cold_then_warm_isa_cache_via_inherited_dirfd() {
        let dir = std::env::temp_dir().join(format!(
            "atrium-isa-cache-mp-dirfd-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

        let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path opened as directory.
        let dirfd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        assert!(dirfd >= 0);

        let run_role = |role: &str| {
            let exe = std::env::current_exe().expect("current_exe");
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--exact")
                .arg("tier3_rdna4::isa_cache::tests::multiprocess_isa_cache_child_entrypoint")
                .arg("--nocapture")
                .env("ATRIUM_ISA_CHILD_ROLE", role)
                .env("ATRIUM_ISA_CACHE_FD", "4");
            // SAFETY: `pre_exec` uses only async-signal-safe `dup2` / `fcntl` to hand
            // `dirfd` to child at fd 4 with `FD_CLOEXEC` cleared.
            unsafe {
                cmd.pre_exec(move || {
                    if dirfd != 4 {
                        if libc::dup2(dirfd, 4) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    if libc::fcntl(4, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let out = cmd.output().expect("spawn ISA cache child");
            assert!(
                out.status.success(),
                "ISA cache child {role} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_role("cold");
        run_role("warm");

        // SAFETY: `dirfd` was opened above.
        assert_eq!(unsafe { libc::close(dirfd) }, 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
