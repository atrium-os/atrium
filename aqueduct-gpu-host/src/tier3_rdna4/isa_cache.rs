//! Bounded, checksum-keyed compiled-ISA pipeline cache for Tier-3 RDNA4 shaders.
//!
//! Avoids repeating SPIR-V translation, GIR optimization, and RDNA4 codegen
//! across pipelines/processes while keeping every on-disk entry strictly
//! bounded and validated before deserialization.

#![cfg_attr(not(target_os = "freebsd"), allow(dead_code))]

use atrium_gir::{DescriptorArrayDecl, DescriptorArrayKind, Interp, Stage};
use atrium_rdna4_compiler::{vertex_fetch::VertexAttribute, Abi, Binary};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const CACHE_VERSION_TAG: &[u8] = b"atrium-rdna4-isa-w39-v3";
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
        Abi::from_parts(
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
        .with_inline_push_dwords(s.inline_push_dwords)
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

fn mem_cache() -> &'static Mutex<HashMap<[u8; 32], CachedIsaHit>> {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], CachedIsaHit>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(unix)]
static CACHE_DIRFD: OnceLock<RawFd> = OnceLock::new();

fn cache_disabled() -> bool {
    std::env::var_os("ATRIUM_RDNA4_DISABLE_ISA_CACHE").is_some_and(|v| v == "1")
}

fn cache_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("ATRIUM_RDNA4_ISA_CACHE_DIR") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from("/tmp/atrium-rdna4-isa-cache")
}

#[cfg(unix)]
fn open_dirfd_path(dir: &Path) -> Option<RawFd> {
    let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    let c_path = CString::new(dir.as_os_str().to_str()?).ok()?;
    // SAFETY: `c_path` is a NUL-terminated directory path; opens it read-only
    // with `O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW` for Capsicum-safe `*at()` ops.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd >= 0 {
        Some(fd)
    } else {
        None
    }
}

/// Pre-open the on-disk ISA cache directory before entering Capsicum capability mode.
pub(crate) fn init_dirfd() {
    if cache_disabled() {
        return;
    }
    #[cfg(unix)]
    {
        if CACHE_DIRFD.get().is_none() {
            if let Some(fd) = open_dirfd_path(&cache_dir()) {
                if CACHE_DIRFD.set(fd).is_err() {
                    // SAFETY: another thread won the race cleanly; close our duplicate fd.
                    unsafe { libc::close(fd) };
                }
            }
        }
    }
}

fn hex_key(key: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in key {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub(crate) fn compute_cache_key(kind_tag: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(CACHE_VERSION_TAG);
    h.update(&(kind_tag.len() as u64).to_le_bytes());
    h.update(kind_tag);
    for p in parts {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(p);
    }
    h.finalize().into()
}

fn decode_and_cache(key: &[u8; 32], mut file: fs::File, hint_len: usize) -> Option<CachedIsaHit> {
    let mut buf = Vec::with_capacity(hint_len.min(MAX_ENTRY_BYTES));
    (&mut file)
        .take((MAX_ENTRY_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_ENTRY_BYTES {
        return None;
    }
    let rec: CachedRecord = postcard::from_bytes(&buf).ok()?;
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

pub(crate) fn lookup_dir(dir: &Path, key: &[u8; 32]) -> Option<CachedIsaHit> {
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            return Some(hit.clone());
        }
    }
    let path = dir.join(format!("{}.bin", hex_key(key)));
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_ENTRY_BYTES as u64 {
        return None;
    }
    let file = fs::File::open(&path).ok()?;
    decode_and_cache(key, file, meta.len() as usize)
}

#[cfg(unix)]
pub(crate) fn lookup_dirfd(dirfd: RawFd, key: &[u8; 32]) -> Option<CachedIsaHit> {
    if let Ok(guard) = mem_cache().lock() {
        if let Some(hit) = guard.get(key) {
            return Some(hit.clone());
        }
    }
    let c_name = CString::new(format!("{}.bin", hex_key(key))).ok()?;
    // SAFETY: `c_name` is a single-component NUL-terminated filename relative to `dirfd`,
    // opened with `O_NOFOLLOW | O_CLOEXEC`.
    let fd = unsafe {
        libc::openat(
            dirfd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` was returned by `openat` above and is owned uniquely by `file`.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `file` holds a valid fd and `st` points to writable `libc::stat` storage.
    if unsafe { libc::fstat(file.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `fstat` returned 0, so `st` is initialized.
    let st = unsafe { st.assume_init() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || st.st_size < 0
        || (st.st_size as u64) > (MAX_ENTRY_BYTES as u64)
    {
        return None;
    }
    decode_and_cache(key, file, st.st_size as usize)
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

    if binary.code.is_empty() {
        return;
    }
    let rec = CachedRecord {
        magic: RECORD_MAGIC,
        binary: binary.into(),
        extra_u32,
        extra_u8,
        extra_bool,
    };
    let Ok(bytes) = postcard::to_stdvec(&rec) else {
        return;
    };
    if bytes.len() > MAX_ENTRY_BYTES {
        return;
    }

    #[cfg(unix)]
    let mk = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    #[cfg(not(unix))]
    let mk = fs::create_dir_all(dir);
    if mk.is_err() {
        return;
    }

    if let Ok(rd) = fs::read_dir(dir) {
        if rd.take(MAX_DISK_ENTRIES).count() >= MAX_DISK_ENTRIES {
            return;
        }
    }

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!("tmp.{}.{}.bin", std::process::id(), seq));
    let final_path = dir.join(format!("{}.bin", hex_key(&key)));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let Ok(mut f) = opts.open(&tmp_path) else {
        return;
    };
    if f.write_all(&bytes).is_err() || f.flush().is_err() {
        drop(f);
        let _ = fs::remove_file(&tmp_path);
        return;
    }
    drop(f);
    if fs::rename(&tmp_path, &final_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
}

#[cfg(unix)]
fn dirfd_at_limit(dirfd: RawFd, limit: usize) -> bool {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates valid pre-opened `dirfd`.
    let dup_fd = unsafe { libc::fcntl(dirfd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return false;
    }
    // SAFETY: `dup_fd` is a valid directory fd and ownership transfers to `fdopendir`.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        // SAFETY: `fdopendir` failed, so we still own and must close `dup_fd`.
        unsafe { libc::close(dup_fd) };
        return false;
    }
    let mut count = 0usize;
    loop {
        // SAFETY: `dirp` is a live `DIR*` opened by `fdopendir`.
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        count += 1;
        if count >= limit + 2 {
            break;
        }
    }
    // SAFETY: `closedir` closes `dirp` and its underlying `dup_fd`.
    unsafe { libc::closedir(dirp) };
    count >= limit + 2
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

    if binary.code.is_empty() {
        return;
    }
    let rec = CachedRecord {
        magic: RECORD_MAGIC,
        binary: binary.into(),
        extra_u32,
        extra_u8,
        extra_bool,
    };
    let Ok(bytes) = postcard::to_stdvec(&rec) else {
        return;
    };
    if bytes.len() > MAX_ENTRY_BYTES || dirfd_at_limit(dirfd, MAX_DISK_ENTRIES) {
        return;
    }

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let Ok(c_tmp) = CString::new(format!("tmp.{}.{}.bin", std::process::id(), seq)) else {
        return;
    };
    let Ok(c_final) = CString::new(format!("{}.bin", hex_key(&key))) else {
        return;
    };

    // SAFETY: `c_tmp` is a fresh single-segment filename opened with `O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC`.
    let fd = unsafe {
        libc::openat(
            dirfd,
            c_tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return;
    }
    // SAFETY: `fd` was just opened exclusively by `openat` above.
    let mut f = unsafe { fs::File::from_raw_fd(fd) };
    if f.write_all(&bytes).is_err() || f.flush().is_err() {
        drop(f);
        // SAFETY: `c_tmp` is our temporary filename inside `dirfd`.
        unsafe { libc::unlinkat(dirfd, c_tmp.as_ptr(), 0) };
        return;
    }
    drop(f);
    // SAFETY: atomic POSIX `renameat` within pre-opened `dirfd`.
    if unsafe { libc::renameat(dirfd, c_tmp.as_ptr(), dirfd, c_final.as_ptr()) } != 0 {
        // SAFETY: clean up temporary file if `renameat` failed.
        unsafe { libc::unlinkat(dirfd, c_tmp.as_ptr(), 0) };
    }
}

pub(crate) fn lookup(key: &[u8; 32]) -> Option<CachedIsaHit> {
    if cache_disabled() {
        return None;
    }
    #[cfg(unix)]
    if let Some(&dirfd) = CACHE_DIRFD.get() {
        return lookup_dirfd(dirfd, key);
    }
    lookup_dir(&cache_dir(), key)
}

pub(crate) fn store(
    key: [u8; 32],
    binary: &Binary,
    extra_u32: u32,
    extra_u8: u8,
    extra_bool: bool,
) {
    if cache_disabled() {
        return;
    }
    #[cfg(unix)]
    if let Some(&dirfd) = CACHE_DIRFD.get() {
        store_dirfd(dirfd, key, binary, extra_u32, extra_u8, extra_bool);
        return;
    }
    store_dir(&cache_dir(), key, binary, extra_u32, extra_u8, extra_bool);
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_gir::{Function, Op};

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
    fn disk_roundtrip_survives_mem_eviction_and_rejects_corrupt_and_oversize() {
        let dir = std::env::temp_dir().join(format!("atrium-isa-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let key = compute_cache_key(b"test-compute", &[b"spirv-bytes"]);
        let bin = sample_binary();

        store_dir(&dir, key, &bin, 42, 0b101, true);
        if let Ok(mut g) = mem_cache().lock() {
            g.remove(&key);
        }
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
        let bs_hit = lookup_dirfd(dirfd, &bs_key).expect("dirfd buf_sizes hit");
        assert!(bs_hit.binary.abi.buffer_sizes);
        assert!(bs_hit.binary.abi.descriptor_table);

        // SAFETY: `dirfd` was opened above and is no longer used after this line.
        unsafe { libc::close(dirfd) };
        let _ = fs::remove_dir_all(&dir);
    }
}
