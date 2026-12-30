//! Executor-owned validated shader binary cache built on `atrium-shader-cache`.
//!
//! `atrium-gpu-native-executor` never compiles SPIR-V (`compiles` is
//! structurally always `0`). System AOT shaders (`ShaderRef::SystemAot`) are
//! served directly from the read-only in-memory `AotArchive`. Wire-delivered
//! compiled shaders (`ShaderRef::Compiled`) pass through this bounded,
//! self-describing `AGNC` record cache so repeated sessions on the same
//! executor-owned `dirfd` verify and reuse cached binaries without touching any
//! client-accessible paths.

#![forbid(unsafe_code)]

use std::os::unix::io::{OwnedFd, RawFd};
use std::path::Path;

use atrium_gpu_native_proto::{CompiledShader, ShaderTarget, MAX_BINARY_BYTES};
use atrium_shader_cache::{ByteDiskCache, CacheError, CacheStats};

/// Magic header for self-describing executor shader cache records.
const RECORD_MAGIC: [u8; 4] = *b"AGNC";
/// Record envelope version.
const RECORD_VERSION: u16 = 1;
/// Header size: magic(4) + version(2) + key(32) + target(1) = 39 bytes.
const RECORD_HEADER_BYTES: usize = 4 + 2 + 32 + 1;
/// Maximum cached record bytes (`MAX_BINARY_BYTES` + manifest/envelope headroom).
const MAX_CACHE_ENTRY_BYTES: usize = MAX_BINARY_BYTES + 65_536;

/// Executor-owned shader cache wrapping `atrium_shader_cache::ByteDiskCache`.
pub struct ExecutorShaderCache {
    inner: ByteDiskCache,
}

impl Default for ExecutorShaderCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutorShaderCache {
    /// Construct a new executor shader cache with strict size and occupancy caps.
    pub fn new() -> Self {
        Self {
            inner: ByteDiskCache::new(
                "ATRIUM_GPU_NATIVE_CACHE_DIR",
                "ATRIUM_GPU_NATIVE_CACHE_DISABLE",
                "/nonexistent/atrium-gpu-native-cache",
                b"atrium-gpu-native-cache-v1",
                128,
                256,
                MAX_CACHE_ENTRY_BYTES,
            ),
        }
    }

    /// Adopt an owned pre-opened cache directory descriptor (e.g. fd 4 from portcullisd).
    pub fn adopt_owned_dirfd(&self, fd: OwnedFd) -> Result<(), CacheError> {
        self.inner.adopt_owned_dirfd(fd)
    }

    /// Borrow and atomically duplicate a pre-opened cache directory descriptor.
    pub fn adopt_dirfd(&self, fd: RawFd) -> Result<(), CacheError> {
        self.inner.adopt_dirfd(fd)
    }

    /// Open a cache directory path safely (`O_NOFOLLOW | O_CLOEXEC | O_DIRECTORY`, `0700`).
    pub fn open_dirfd_path(dir: &Path) -> Option<RawFd> {
        ByteDiskCache::open_dirfd_path(dir)
    }

    /// Permanently disable path-based fallback so missing/invalid `dirfd` fails closed to memory.
    pub fn disable_path_fallback(&self) {
        self.inner.disable_path_fallback();
    }

    /// Return true if a validated disk cache `dirfd` is active.
    pub fn has_dirfd(&self) -> bool {
        self.inner.has_dirfd()
    }

    /// Snapshot current cache statistics (`compiles` is structurally always `0`).
    pub fn stats(&self) -> CacheStats {
        self.inner.stats()
    }

    /// Format the exact broker/gate `isa-cache:` diagnostic line.
    pub fn format_stats_line(&self) -> String {
        format_cache_stats(self.stats())
    }

    /// Compute the domain-separated 32-byte cache key over the full canonical
    /// unauthenticated `(manifest || code)` bytes and target so no two distinct
    /// `CompiledShader`s or `ShaderManifest`s can ever collide, while allowing
    /// verified executor-owned on-disk entries to persist across reboots.
    pub fn key_for_compiled(&self, cs: &CompiledShader) -> Option<[u8; 32]> {
        let canonical = cs.encode_unauthenticated_bytes().ok()?;
        Some(self.inner.compute_key(
            b"compiled-shader-v2",
            &[&[cs.manifest.target as u8], &canonical],
        ))
    }

    /// Look up a validated `CompiledShader` in the cache, or persist it on miss.
    ///
    /// The incoming `cs` MUST already have passed `cs.validate(Some(expected_target))`
    /// and (when required) `cs.verify_attestation(key)`.
    /// Any tampered, truncated, wrong-key, wrong-target, manifest-mismatched, or
    /// corrupted on-disk record is safely rejected (`rejects += 1, misses += 1`)
    /// and replaced with the validated wire shader without panicking.
    pub fn lookup_or_store_compiled(
        &self,
        cs: &CompiledShader,
        expected_target: ShaderTarget,
    ) -> CompiledShader {
        let Some(key) = self.key_for_compiled(cs) else {
            return cs.clone();
        };

        if let Some(cached) = self.inner.lookup_validated(&key, |raw| {
            let decoded = decode_and_verify_record(raw, &key, expected_target, cs)?;
            let recomputed = self.key_for_compiled(&decoded)?;
            if recomputed != key {
                return None;
            }
            Some(decoded)
        }) {
            return cached;
        }

        let stripped = cs.without_attestation();
        if let Some(record) = encode_record(&key, expected_target, &stripped) {
            self.inner.store_bytes(key, &record);
        }
        cs.clone()
    }
}

/// Format `CacheStats` in the canonical `isa-cache:` line expected by gate harnesses.
pub fn format_cache_stats(s: CacheStats) -> String {
    format!(
        "isa-cache: hits_mem={} hits_disk={} misses={} compiles={} rejects={} stores={}",
        s.mem_hits, s.disk_hits, s.misses, s.compiles, s.rejects, s.stores
    )
}

/// Encode a self-describing `AGNC` record envelope.
pub fn encode_record(
    key: &[u8; 32],
    target: ShaderTarget,
    cs: &CompiledShader,
) -> Option<Vec<u8>> {
    let payload = cs.without_attestation().encode_bytes().ok()?;
    let total = RECORD_HEADER_BYTES.checked_add(payload.len())?;
    if total > MAX_CACHE_ENTRY_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&RECORD_MAGIC);
    out.extend_from_slice(&RECORD_VERSION.to_le_bytes());
    out.extend_from_slice(key);
    out.push(target as u8);
    out.extend_from_slice(&payload);
    Some(out)
}

/// Decode and rigorously verify an `AGNC` cache record envelope.
pub fn decode_and_verify_record(
    raw: &[u8],
    expected_key: &[u8; 32],
    expected_target: ShaderTarget,
    expected: &CompiledShader,
) -> Option<CompiledShader> {
    if raw.len() < RECORD_HEADER_BYTES || raw.len() > MAX_CACHE_ENTRY_BYTES {
        return None;
    }
    if raw.get(0..4)? != RECORD_MAGIC {
        return None;
    }
    let ver_bytes: [u8; 2] = raw.get(4..6)?.try_into().ok()?;
    if u16::from_le_bytes(ver_bytes) != RECORD_VERSION {
        return None;
    }
    if raw.get(6..38)? != expected_key {
        return None;
    }
    let target_byte = *raw.get(38)?;
    if target_byte != expected_target as u8 {
        return None;
    }
    let payload = raw.get(RECORD_HEADER_BYTES..)?;
    let decoded = CompiledShader::decode_bytes(payload).ok()?;
    decoded.validate(Some(expected_target)).ok()?;
    // On-disk records store canonical zeroed attestation_mac so every byte is
    // strictly verified and entries survive reboots across key rotations.
    if decoded.attestation_mac != [0u8; atrium_gpu_native_proto::ATTESTATION_MAC_BYTES] {
        return None;
    }
    if decoded.manifest.code_sha256 != expected.manifest.code_sha256 {
        return None;
    }
    if decoded.manifest != expected.manifest {
        return None;
    }
    Some(decoded)
}
