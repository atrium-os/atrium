//! Bounded, checksum-keyed compiled-ISA pipeline cache for Tier-3 RDNA4 shaders.
//!
//! Avoids repeating SPIR-V translation, GIR optimization, and RDNA4 codegen
//! across pipelines/processes while keeping every on-disk entry strictly
//! bounded and validated before deserialization.

#![cfg_attr(not(target_os = "freebsd"), allow(dead_code))]

use crate::tier3_common::isa_cache::ByteDiskCache;
use atrium_gir::{DescriptorArrayDecl, DescriptorArrayKind, Interp, Stage};
use atrium_rdna4_compiler::{vertex_fetch::VertexAttribute, Abi, Binary};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const CACHE_VERSION_TAG: &[u8] = b"atrium-rdna4-isa-w39-v4";
const MAX_MEM_ENTRIES: usize = 256;
const MAX_DISK_ENTRIES: usize = 256;
const MAX_ENTRY_BYTES: usize = 1024 * 1024;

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
                        DescriptorArrayKind::CombinedImageSampler => SerDescKind::CombinedImageSampler,
                        DescriptorArrayKind::AccelerationStructure => SerDescKind::AccelerationStructure,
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
                    SerDescKind::AccelerationStructure => DescriptorArrayKind::AccelerationStructure,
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
        // The record's own layout wins over what from_parts derived for
        // an RDNA4 layout (it may have promoted the descriptor table).
        abi.gfx10 = s.gfx10;
        abi.descriptor_table = s.descriptor_table;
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
            ps_inputs: s.ps_inputs.into_iter().map(|(l, i)| (l, i.into())).collect(),
            ps_primitive_id: s.ps_primitive_id,
            gs_prim_export: s.gs_prim_export,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedRecord {
    magic: [u8; 4],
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

const RECORD_MAGIC: [u8; 4] = *b"AT12";

fn byte_cache() -> &'static ByteDiskCache {
    static BYTE_CACHE: OnceLock<ByteDiskCache> = OnceLock::new();
    BYTE_CACHE.get_or_init(|| {
        ByteDiskCache::new(
            "ATRIUM_RDNA4_ISA_CACHE_DIR",
            "ATRIUM_RDNA4_DISABLE_ISA_CACHE",
            "/tmp/atrium-rdna4-isa-cache",
            CACHE_VERSION_TAG,
            MAX_MEM_ENTRIES,
            MAX_DISK_ENTRIES,
            MAX_ENTRY_BYTES,
        )
    })
}

fn mem_cache() -> &'static Mutex<HashMap<[u8; 32], CachedIsaHit>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], CachedIsaHit>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(unix)]
fn open_dirfd_path(dir: &Path) -> Option<RawFd> {
    ByteDiskCache::open_dirfd_path(dir)
}

/// Pre-open the on-disk ISA cache directory before entering Capsicum capability mode.
pub(crate) fn init_dirfd() {
    byte_cache().init_dirfd();
}

fn hex_key(key: &[u8; 32]) -> String {
    ByteDiskCache::hex_key(key)
}

pub(crate) fn compute_cache_key(kind_tag: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    // GFX12 keys stay as they were; another target's binaries never share one.
    if super::target::is_gfx10() {
        let mut v: Vec<&[u8]> = Vec::with_capacity(parts.len() + 1);
        v.push(if super::target::rdna2_no_msg() { &b"gfx1036-no-msg"[..] } else { &b"gfx1036"[..] });
        v.extend_from_slice(parts);
        return byte_cache().compute_key(kind_tag, &v);
    }
    byte_cache().compute_key(kind_tag, parts)
}

fn decode_and_cache(key: &[u8; 32], buf: &[u8]) -> Option<CachedIsaHit> {
    if buf.len() > MAX_ENTRY_BYTES {
        return None;
    }
    let rec: CachedRecord = postcard::from_bytes(buf).ok()?;
    if rec.magic != RECORD_MAGIC || rec.binary.code.is_empty() {
        return None;
    }
    let hit = CachedIsaHit {
        binary: rec.binary.into(),
        extra_u32: rec.extra_u32,
        extra_u8: rec.extra_u8,
        extra_bool: rec.extra_bool,
    };
    insert_mem(*key, hit.clone());
    Some(hit)
}

fn encode_record(
    binary: &Binary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
) -> Option<Vec<u8>> {
    if binary.code.is_empty() {
        return None;
    }
    let rec = CachedRecord {
        magic: RECORD_MAGIC,
        binary: binary.into(),
        extra_u32,
        extra_u8,
        extra_bool,
    };
    let bytes = postcard::to_stdvec(&rec).ok()?;
    (bytes.len() <= MAX_ENTRY_BYTES).then_some(bytes)
}

pub(crate) fn lookup_dir(dir: &Path, key: &[u8; 32]) -> Option<CachedIsaHit> {
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            return Some(hit.clone());
        }
    }
    let bytes = byte_cache().lookup_dir_bytes(dir, key)?;
    decode_and_cache(key, &bytes)
}

#[cfg(unix)]
pub(crate) fn lookup_dirfd(dirfd: RawFd, key: &[u8; 32]) -> Option<CachedIsaHit> {
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            return Some(hit.clone());
        }
    }
    let bytes = byte_cache().lookup_dirfd_bytes(dirfd, key)?;
    decode_and_cache(key, &bytes)
}

fn insert_mem(key: [u8; 32], hit: CachedIsaHit) {
    if let Ok(mut guard) = mem_cache().lock() {
        if guard.len() >= MAX_MEM_ENTRIES && !guard.contains_key(&key) {
            guard.clear();
        }
        guard.insert(key, hit);
    }
}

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
    if let Some(bytes) = encode_record(binary, extra_u32, extra_u8, extra_bool) {
        byte_cache().store_dir_bytes(dir, key, &bytes);
    }
}

#[cfg(unix)]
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
    if let Some(bytes) = encode_record(binary, extra_u32, extra_u8, extra_bool) {
        byte_cache().store_dirfd_bytes(dirfd, key, &bytes);
    }
}

pub(crate) fn lookup(key: &[u8; 32]) -> Option<CachedIsaHit> {
    if byte_cache().is_disabled() {
        return None;
    }
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            return Some(hit.clone());
        }
    }
    let bytes = byte_cache().lookup_bytes(key)?;
    decode_and_cache(key, &bytes)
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
    if let Some(bytes) = encode_record(binary, extra_u32, extra_u8, extra_bool) {
        byte_cache().store_bytes(key, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_gir::{Function, Op};
    use std::fs;

    fn sample_binary() -> Binary {
        let mut f = Function {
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
        let _ = &mut f;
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

    #[test]
    fn gfx10_abi_survives_the_record() {
        let mut bin = sample_binary();
        bin.abi.stage = Stage::Vertex;
        bin.abi.vs_params = 2;
        bin.abi.gfx10 = true;
        assert_eq!(bin.abi.attr_ring_sgprs(), 0);
        let bytes = encode_record(&bin, 0, 0, false).expect("encode");
        let rec: CachedRecord = postcard::from_bytes(&bytes).expect("decode");
        let back: Binary = rec.binary.into();
        assert!(back.abi.gfx10, "a cached gfx10 binary came back with an RDNA4 ABI");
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
}
