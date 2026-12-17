//! Persistent cross-submit resource residency, shader/pipeline caches,
//! and bounded eviction/invalidation state for `atrium-vk-icd` (Phase 2).

use std::collections::{BTreeMap, HashMap, VecDeque};

use aqueduct_gpu::ids::ResourceId;
use sha2::{Digest, Sha256};

/// Maximum cached shader modules kept per `AtriumDevice`.
pub const MAX_DEVICE_SHADER_CACHE: usize = 256;
/// Maximum `VkPipelineCache` handles per `AtriumDevice`.
pub const MAX_PIPELINE_CACHES: usize = 64;
/// Maximum compiled pipeline entries in a single `VkPipelineCache`.
pub const MAX_PIPELINE_CACHE_ENTRIES: usize = 256;
/// Maximum serialized state-blob payload bytes in a single `VkPipelineCache`.
pub const MAX_PIPELINE_CACHE_BYTES: usize = 1024 * 1024;
/// Maximum live deduplicated pipeline keys per `AtriumDevice`.
pub const MAX_LIVE_PIPELINE_KEYS: usize = 256;
/// Maximum push-constant bytes tracked per command buffer (matches `maxPushConstantsSize`).
pub const MAX_PUSH_CONSTANT_BYTES: usize = 128;
/// Maximum specialization map entries accepted from a caller.
pub const MAX_SPEC_MAP_ENTRIES: u32 = 1024;
/// Maximum specialization data buffer bytes accepted from a caller.
pub const MAX_SPEC_DATA_BYTES: usize = 64 * 1024;
/// Maximum ranges accepted by `vkFlushMappedMemoryRanges` / `vkInvalidateMappedMemoryRanges`.
pub const MAX_MAPPED_MEMORY_RANGES: u32 = 1024;
/// Maximum `VkSubmitInfo` / `VkSubmitInfo2` items accepted per queue submit call.
pub const MAX_SUBMIT_COUNT: u32 = 1024;
/// Maximum command buffers accepted per `VkSubmitInfo` / `VkSubmitInfo2`.
pub const MAX_CMDBUFS_PER_SUBMIT: u32 = 1024;
/// Maximum tracked resource handles recorded inside a single command buffer.
pub const MAX_CB_TRACKED_RESOURCES: usize = 4096;
/// Maximum vertex input bindings accepted in `build_tier2_pipeline_blob`.
pub const MAX_VERTEX_BINDINGS: u32 = 32;
/// Maximum vertex input attributes accepted in `build_tier2_pipeline_blob`.
pub const MAX_VERTEX_ATTRIBUTES: u32 = 64;
/// Maximum color blend attachments accepted in `build_tier2_pipeline_blob`.
pub const MAX_COLOR_ATTACHMENTS: u32 = 16;
/// Maximum shader stages accepted in `build_tier2_pipeline_blob`.
pub const MAX_SHADER_STAGES: u32 = 16;
/// Maximum framebuffer attachments accepted in `vkCreateFramebuffer`.
pub const MAX_FRAMEBUFFER_ATTACHMENTS: u32 = 16;
/// Maximum source caches accepted in `vkMergePipelineCaches`.
pub const MAX_MERGE_PIPELINE_CACHES: u32 = 64;
/// Maximum descriptor writes accepted per `vkUpdateDescriptorSets` / `vkCmdPushDescriptorSet`.
pub const MAX_DESCRIPTOR_WRITES: u32 = 4096;
/// Maximum descriptor copies accepted per `vkUpdateDescriptorSets`.
pub const MAX_DESCRIPTOR_COPIES: u32 = 4096;
/// Maximum copy regions accepted per `vkCmdCopyBuffer` / `vkCmdCopyImage`.
pub const MAX_COPY_REGIONS: u32 = 4096;
/// Maximum clear attachments accepted per `vkCmdClearAttachments`.
pub const MAX_CLEAR_ATTACHMENTS: u32 = 64;
/// Maximum clear rects accepted per `vkCmdClearAttachments`.
pub const MAX_CLEAR_RECTS: u32 = 4096;
/// Maximum acceleration structure build infos per `vkCmdBuildAccelerationStructuresKHR`.
pub const MAX_AS_BUILD_INFOS: u32 = 256;
/// Maximum geometries per acceleration structure build info.
pub const MAX_AS_GEOMETRIES: u32 = 4096;
/// Maximum total geometries across all build infos in one `vkCmdBuildAccelerationStructuresKHR` call.
pub const MAX_AS_TOTAL_GEOMETRIES: usize = 8192;
/// Maximum shader stages per `vkCreateRayTracingPipelinesKHR`.
pub const MAX_RT_STAGES: u32 = 256;
/// Maximum shader groups per `vkCreateRayTracingPipelinesKHR` / handle query.
pub const MAX_RT_GROUPS: u32 = 4096;
/// Maximum byte buffer size accepted in `vkGetRayTracingShaderGroupHandlesKHR`.
pub const MAX_RT_HANDLES_BYTES: usize = 256 * 1024;
/// Ray-tracing shader group handle size in bytes.
pub const RT_SHADER_GROUP_HANDLE_SIZE: u32 = 32;
/// Maximum live `VkBufferView` handles per `AtriumDevice`.
pub const MAX_BUFFER_VIEWS: usize = 65_536;

const PCACHE_MAGIC: &[u8; 8] = b"ATRPC001";
const PCACHE_HEADER_SIZE: u32 = 32;
const PCACHE_HEADER_VERSION_ONE: u32 = 1;
const PCACHE_PREFIX_LEN: usize = 44;

/// Validate a serialized `VkPipelineCache` header + entry count before allocation/iteration.
pub(crate) fn validate_pipeline_cache_header(
    vendor_id: u32,
    device_id: u32,
    uuid: &[u8; 16],
    hdr: &[u8],
) -> Option<usize> {
    if hdr.len() < PCACHE_PREFIX_LEN {
        return None;
    }
    let header_size = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let header_ver = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let blob_vendor = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let blob_device = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    if header_size != PCACHE_HEADER_SIZE
        || header_ver != PCACHE_HEADER_VERSION_ONE
        || blob_vendor != vendor_id
        || blob_device != device_id
        || hdr[16..32] != *uuid
        || hdr[32..40] != *PCACHE_MAGIC
    {
        return None;
    }
    let count = u32::from_le_bytes([hdr[40], hdr[41], hdr[42], hdr[43]]) as usize;
    if count > MAX_PIPELINE_CACHE_ENTRIES {
        return None;
    }
    Some(count)
}

/// Checked end offset for one serialized pipeline cache entry within `body_len`.
pub(crate) fn checked_cache_entry_end(
    cursor: usize,
    blob_len: usize,
    body_len: usize,
) -> Option<usize> {
    if blob_len > MAX_PIPELINE_CACHE_BYTES {
        return None;
    }
    let end = cursor.checked_add(blob_len)?;
    (end <= body_len).then_some(end)
}

/// Observable counters for cross-submit resource reuse and cache hits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResidencyStats {
    pub buffer_uploads_sent: u64,
    pub buffer_uploads_skipped: u64,
    pub shader_cache_hits: u64,
    pub shader_cache_misses: u64,
    pub pipeline_cache_hits: u64,
    pub pipeline_cache_misses: u64,
    pub daemon_pipeline_reuses: u64,
    pub push_constant_reuses: u64,
}

/// Cached SPIR-V shader reflection and daemon `ResourceId` keyed by `(sha256, code_size)`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CachedShaderEntry {
    pub code_size: u64,
    pub shader_id: ResourceId,
    pub local_size: Option<(u32, u32, u32)>,
    pub ssbo_binding_count: u32,
    pub workgroup_size: u32,
    pub uses_barrier: bool,
    pub vs_varying_bytes: u32,
    pub uses_implicit_lod: bool,
    pub uses_derivatives: bool,
    pub writes_frag_depth: bool,
}

/// Bounded FIFO-evicting device shader cache.
#[derive(Debug, Default)]
pub(crate) struct DeviceShaderCache {
    entries: HashMap<[u8; 32], CachedShaderEntry>,
    order: VecDeque<[u8; 32]>,
}

impl DeviceShaderCache {
    pub fn get(&self, hash: &[u8; 32], code_size: u64) -> Option<CachedShaderEntry> {
        self.entries
            .get(hash)
            .filter(|e| e.code_size == code_size)
            .copied()
    }

    pub fn insert(&mut self, hash: [u8; 32], entry: CachedShaderEntry) {
        if let Some(existing) = self.entries.get_mut(&hash) {
            *existing = entry;
            return;
        }
        while self.entries.len() >= MAX_DEVICE_SHADER_CACHE {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(hash, entry);
        self.order.push_back(hash);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

/// Maximum concurrent `VkPrivateDataSlot` handles per device.
pub(crate) const MAX_PRIVATE_DATA_SLOTS: usize = 512;

/// Maximum total `(slot, object_type, object_handle)` private-data entries per device.
pub(crate) const MAX_PRIVATE_DATA_ENTRIES: usize = 65_536;

/// Maximum byte size of a single inline uniform block binding.
pub(crate) const MAX_INLINE_UNIFORM_BLOCK_SIZE: usize = 256;

/// Maximum distinct inline uniform block bindings tracked per descriptor set.
pub(crate) const MAX_INLINE_UNIFORM_BLOCKS_PER_SET: usize = 4;

/// Pipeline kind tag stored in serialized `VkPipelineCache` entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum CachedPipelineKind {
    Graphics = 0,
    Compute = 1,
    RayTracing = 2,
}

impl CachedPipelineKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Graphics),
            1 => Some(Self::Compute),
            2 => Some(Self::RayTracing),
            _ => None,
        }
    }
}

/// Compute canonical SHA-256 pipeline key hash for a ray-tracing pipeline.
pub(crate) fn rt_pipeline_key_hash(
    stage_entries: &[([u8; 32], u32, &[u8], &[(u32, u32)])],
    group_bytes: &[u8],
    max_recursion: u32,
    rt_skip_flags: u32,
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"atrium-pipe-rt-v2");
    h.update(rt_skip_flags.to_le_bytes());
    h.update((stage_entries.len() as u64).to_le_bytes());
    for (shader_hash, stage_flags, entry_name, spec_overrides) in stage_entries {
        h.update(shader_hash);
        h.update(stage_flags.to_le_bytes());
        h.update((entry_name.len() as u64).to_le_bytes());
        h.update(entry_name);
        h.update((spec_overrides.len() as u64).to_le_bytes());
        for &(id, val) in *spec_overrides {
            h.update(id.to_le_bytes());
            h.update(val.to_le_bytes());
        }
    }
    h.update((group_bytes.len() as u64).to_le_bytes());
    h.update(group_bytes);
    h.update(max_recursion.to_le_bytes());
    h.finalize().into()
}

/// Compute canonical SHA-256 pipeline key hash for a compute pipeline.
pub(crate) fn compute_pipeline_key_hash(
    cs_hash: &[u8; 32],
    entry_name: &[u8],
    spec_overrides: &[(u32, u32)],
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"atrium-pipe-compute-v1");
    h.update(cs_hash);
    h.update((entry_name.len() as u64).to_le_bytes());
    h.update(entry_name);
    h.update((spec_overrides.len() as u64).to_le_bytes());
    for &(id, val) in spec_overrides {
        h.update(id.to_le_bytes());
        h.update(val.to_le_bytes());
    }
    h.finalize().into()
}

/// Compute canonical SHA-256 pipeline key hash for a graphics pipeline.
pub(crate) fn graphics_pipeline_key_hash(
    vs_hash: &[u8; 32],
    fs_hash: &[u8; 32],
    vs_entry: &[u8],
    fs_entry: &[u8],
    state_blob: &[u8],
) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"atrium-pipe-graphics-v1");
    h.update(vs_hash);
    h.update(fs_hash);
    h.update((vs_entry.len() as u64).to_le_bytes());
    h.update(vs_entry);
    h.update((fs_entry.len() as u64).to_le_bytes());
    h.update(fs_entry);
    h.update((state_blob.len() as u64).to_le_bytes());
    h.update(state_blob);
    h.finalize().into()
}

/// Canonicalize specialization entries: sorted by `constant_id`, last-writer wins.
pub(crate) fn canonicalize_spec_overrides(entries: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut map = BTreeMap::new();
    for &(id, val) in entries {
        map.insert(id, val);
    }
    map.into_iter().collect()
}

/// Per-handle entry in `LivePipelineRegistry`.
#[derive(Debug, Clone, Copy)]
struct PipelineHandleEntry {
    daemon_id: ResourceId,
    key_hash: Option<[u8; 32]>,
}

/// Refcounted live daemon pipeline entry.
#[derive(Debug, Clone, Copy)]
struct LiveKeyEntry {
    daemon_id: ResourceId,
    refcount: u64,
}

/// Maps `VkPipeline` handles to daemon `ResourceId`s with refcounted deduplication
/// so identical live pipelines reuse the same daemon pipeline slot and are only
/// destroyed on the daemon when the final handle referencing them is destroyed.
#[derive(Debug, Default)]
pub(crate) struct LivePipelineRegistry {
    by_handle: HashMap<u64, PipelineHandleEntry>,
    by_key: HashMap<[u8; 32], LiveKeyEntry>,
}

impl LivePipelineRegistry {
    pub fn contains_handle(&self, handle: u64) -> bool {
        self.by_handle.contains_key(&handle)
    }

    pub fn daemon_id_for(&self, handle: u64) -> Option<ResourceId> {
        self.by_handle.get(&handle).map(|e| e.daemon_id)
    }

    /// Acquire a live daemon `ResourceId` matching `key_hash`, incrementing its refcount.
    pub fn acquire_live(&mut self, key_hash: &[u8; 32]) -> Option<ResourceId> {
        let entry = self.by_key.get_mut(key_hash)?;
        entry.refcount = entry.refcount.checked_add(1)?;
        Some(entry.daemon_id)
    }

    /// Record a freshly allocated daemon pipeline handle (and optionally index by `key_hash`).
    pub fn insert_new(&mut self, handle: u64, daemon_id: ResourceId, key_hash: Option<[u8; 32]>) {
        let indexed_key = key_hash.filter(|_| self.by_key.len() < MAX_LIVE_PIPELINE_KEYS);
        if let Some(kh) = indexed_key {
            self.by_key.insert(
                kh,
                LiveKeyEntry {
                    daemon_id,
                    refcount: 1,
                },
            );
        }
        self.by_handle.insert(
            handle,
            PipelineHandleEntry {
                daemon_id,
                key_hash: indexed_key,
            },
        );
    }

    /// Record an alias `VkPipeline` handle after `acquire_live` already bumped refcount.
    pub fn insert_alias(&mut self, handle: u64, daemon_id: ResourceId, key_hash: [u8; 32]) {
        self.by_handle.insert(
            handle,
            PipelineHandleEntry {
                daemon_id,
                key_hash: Some(key_hash),
            },
        );
    }

    /// Remove a `VkPipeline` handle. Returns `Some(daemon_id)` only when the last live
    /// handle referencing that daemon pipeline is destroyed.
    pub fn remove(&mut self, handle: u64) -> Option<ResourceId> {
        let entry = self.by_handle.remove(&handle)?;
        if let Some(kh) = entry.key_hash {
            if let Some(live) = self.by_key.get_mut(&kh) {
                live.refcount = live.refcount.saturating_sub(1);
                if live.refcount == 0 {
                    self.by_key.remove(&kh);
                    return Some(entry.daemon_id);
                }
                return None;
            }
        }
        Some(entry.daemon_id)
    }

    /// Drain all unique live daemon `ResourceId`s (for `vkDestroyDevice` teardown).
    pub fn drain_daemon_ids(&mut self) -> Vec<ResourceId> {
        let mut seen = HashMap::new();
        for entry in self.by_handle.drain().map(|(_, v)| v) {
            seen.insert(entry.daemon_id, ());
        }
        self.by_key.clear();
        seen.into_keys().collect()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CachedPipelineBlob {
    pub kind: CachedPipelineKind,
    pub key_hash: [u8; 32],
    pub state_blob: Vec<u8>,
}

/// Bounded, serializable `VkPipelineCache` backing store.
#[derive(Debug, Clone)]
pub(crate) struct AtriumPipelineCache {
    vendor_id: u32,
    device_id: u32,
    uuid: [u8; 16],
    entries: HashMap<[u8; 32], CachedPipelineBlob>,
    order: VecDeque<[u8; 32]>,
    total_bytes: usize,
}

impl AtriumPipelineCache {
    pub fn new(vendor_id: u32, device_id: u32, uuid: [u8; 16]) -> Self {
        Self {
            vendor_id,
            device_id,
            uuid,
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    pub fn get(&self, kind: CachedPipelineKind, key_hash: &[u8; 32]) -> Option<&[u8]> {
        self.entries
            .get(key_hash)
            .filter(|e| e.kind == kind)
            .map(|e| e.state_blob.as_slice())
    }

    pub fn insert(&mut self, kind: CachedPipelineKind, key_hash: [u8; 32], state_blob: Vec<u8>) {
        if state_blob.len() > MAX_PIPELINE_CACHE_BYTES {
            return;
        }
        if let Some(existing) = self.entries.get(&key_hash) {
            if existing.kind == kind && existing.state_blob == state_blob {
                return;
            }
            self.total_bytes = self.total_bytes.saturating_sub(existing.state_blob.len());
            self.entries.remove(&key_hash);
            self.order.retain(|k| k != &key_hash);
        }
        while self.entries.len() >= MAX_PIPELINE_CACHE_ENTRIES
            || self.total_bytes.saturating_add(state_blob.len()) > MAX_PIPELINE_CACHE_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.state_blob.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(state_blob.len());
        self.entries.insert(
            key_hash,
            CachedPipelineBlob {
                kind,
                key_hash,
                state_blob,
            },
        );
        self.order.push_back(key_hash);
    }

    pub fn merge_from(&mut self, other: &Self) {
        if self.vendor_id != other.vendor_id
            || self.device_id != other.device_id
            || self.uuid != other.uuid
        {
            return;
        }
        for key in &other.order {
            if let Some(entry) = other.entries.get(key) {
                self.insert(entry.kind, entry.key_hash, entry.state_blob.clone());
            }
        }
    }

    #[cfg(test)]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Serialize into Vulkan `VkPipelineCacheHeaderVersionOne` + Atrium entry table + SHA-256 trailer.
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            PCACHE_HEADER_SIZE as usize + PCACHE_MAGIC.len() + 4 + self.total_bytes + 32,
        );
        out.extend_from_slice(&PCACHE_HEADER_SIZE.to_le_bytes());
        out.extend_from_slice(&PCACHE_HEADER_VERSION_ONE.to_le_bytes());
        out.extend_from_slice(&self.vendor_id.to_le_bytes());
        out.extend_from_slice(&self.device_id.to_le_bytes());
        out.extend_from_slice(&self.uuid);

        out.extend_from_slice(PCACHE_MAGIC);
        out.extend_from_slice(&(self.order.len() as u32).to_le_bytes());
        for key in &self.order {
            if let Some(entry) = self.entries.get(key) {
                out.push(entry.kind as u8);
                out.extend_from_slice(&entry.key_hash);
                out.extend_from_slice(&(entry.state_blob.len() as u32).to_le_bytes());
                out.extend_from_slice(&entry.state_blob);
            }
        }
        let checksum: [u8; 32] = Sha256::digest(&out).into();
        out.extend_from_slice(&checksum);
        out
    }

    /// Deserialize a caller-supplied `pInitialData` blob. Any header mismatch,
    /// truncation, bound violation, or checksum mismatch safely yields an empty cache.
    pub fn deserialize(vendor_id: u32, device_id: u32, uuid: [u8; 16], bytes: &[u8]) -> Self {
        let empty = Self::new(vendor_id, device_id, uuid);
        let min_len = PCACHE_HEADER_SIZE as usize + PCACHE_MAGIC.len() + 4 + 32;
        if bytes.len() < min_len || bytes.len() > MAX_PIPELINE_CACHE_BYTES + 64 * 1024 {
            return empty;
        }
        let body_len = bytes.len() - 32;
        let expected_digest: [u8; 32] = Sha256::digest(&bytes[..body_len]).into();
        if bytes[body_len..] != expected_digest {
            return empty;
        }
        let Some(count) = validate_pipeline_cache_header(vendor_id, device_id, &uuid, bytes) else {
            return empty;
        };
        let mut cursor = PCACHE_PREFIX_LEN;
        let mut parsed = Self::new(vendor_id, device_id, uuid);
        for _ in 0..count {
            let Some(&kind_raw) = bytes.get(cursor) else {
                return empty;
            };
            let Some(kind) = CachedPipelineKind::from_u8(kind_raw) else {
                return empty;
            };
            cursor += 1;
            let Some(kh_slice) = bytes.get(cursor..cursor + 32) else {
                return empty;
            };
            let mut key_hash = [0u8; 32];
            key_hash.copy_from_slice(kh_slice);
            cursor += 32;
            let Some(len_slice) = bytes.get(cursor..cursor + 4) else {
                return empty;
            };
            let blob_len = u32::from_le_bytes([
                len_slice[0],
                len_slice[1],
                len_slice[2],
                len_slice[3],
            ]) as usize;
            cursor += 4;
            let Some(end) = checked_cache_entry_end(cursor, blob_len, body_len) else {
                return empty;
            };
            let Some(blob) = bytes.get(cursor..end) else {
                return empty;
            };
            parsed.insert(kind, key_hash, blob.to_vec());
            cursor = end;
        }
        if cursor != body_len {
            return empty;
        }
        parsed
    }
}

/// Push a handle into a bounded deduplicated command-buffer tracking list.
pub(crate) fn push_unique_bounded<T: PartialEq + Copy>(list: &mut Vec<T>, item: T) {
    if list.len() >= MAX_CB_TRACKED_RESOURCES || list.contains(&item) {
        return;
    }
    list.push(item);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_shader_cache_evicts_bounded_fifo() {
        let mut cache = DeviceShaderCache::default();
        for i in 0..(MAX_DEVICE_SHADER_CACHE + 5) {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&(i as u64).to_le_bytes());
            cache.insert(
                hash,
                CachedShaderEntry {
                    code_size: 20,
                    shader_id: ResourceId((i + 1) as u32),
                    local_size: None,
                    ssbo_binding_count: 0,
                    workgroup_size: 0,
                    uses_barrier: false,
                    vs_varying_bytes: 0,
                    uses_implicit_lod: false,
                    uses_derivatives: false,
                    writes_frag_depth: false,
                },
            );
        }
        let evicted = [0u8; 32];
        assert!(cache.get(&evicted, 20).is_none());
        let mut kept = [0u8; 32];
        kept[..8].copy_from_slice(&((MAX_DEVICE_SHADER_CACHE + 4) as u64).to_le_bytes());
        assert!(cache.get(&kept, 20).is_some());
        assert!(cache.get(&kept, 24).is_none(), "code_size mismatch must miss");
    }

    #[test]
    fn live_pipeline_registry_refcounts_and_destroys_only_on_zero() {
        let mut reg = LivePipelineRegistry::default();
        let key = compute_pipeline_key_hash(&[1u8; 32], b"main", &[(0, 42)]);
        let rid = ResourceId(10);
        reg.insert_new(10, rid, Some(key));
        assert_eq!(reg.acquire_live(&key), Some(rid));
        reg.insert_alias(1u64 << 32, rid, key);

        assert_eq!(reg.remove(10), None, "alias still holds refcount");
        assert_eq!(reg.daemon_id_for(1u64 << 32), Some(rid));
        assert_eq!(reg.remove(1u64 << 32), Some(rid), "last handle releases daemon id");
        assert!(reg.acquire_live(&key).is_none());
    }

    #[test]
    fn pipeline_cache_roundtrip_rejects_corruption_and_mismatched_uuid() {
        let uuid = [0x5a; 16];
        let mut cache = AtriumPipelineCache::new(1, 2, uuid);
        let key = [0x11; 32];
        cache.insert(CachedPipelineKind::Compute, key, vec![1, 2, 3, 4]);
        let bytes = cache.serialize();

        let restored = AtriumPipelineCache::deserialize(1, 2, uuid, &bytes);
        assert_eq!(restored.entry_count(), 1);
        assert_eq!(
            restored.get(CachedPipelineKind::Compute, &key),
            Some([1u8, 2, 3, 4].as_slice())
        );

        let mut corrupted = bytes.clone();
        corrupted[36] ^= 0xff;
        assert_eq!(
            AtriumPipelineCache::deserialize(1, 2, uuid, &corrupted).entry_count(),
            0
        );
        assert_eq!(
            AtriumPipelineCache::deserialize(1, 2, [0x99; 16], &bytes).entry_count(),
            0
        );
    }

    #[test]
    fn spec_overrides_canonicalize_order_and_last_writer() {
        let a = canonicalize_spec_overrides(&[(2, 20), (0, 10), (2, 30)]);
        let b = canonicalize_spec_overrides(&[(0, 10), (2, 30)]);
        assert_eq!(a, vec![(0, 10), (2, 30)]);
        assert_eq!(a, b);
        assert_eq!(
            compute_pipeline_key_hash(&[7; 32], b"main", &a),
            compute_pipeline_key_hash(&[7; 32], b"main", &b),
        );
    }
}

#[cfg(test)]
mod w23_tests {
    use super::*;

    #[test]
    fn header_and_entry_bounds_reject_malformed_and_overflow() {
        assert_eq!(CachedPipelineKind::from_u8(0), Some(CachedPipelineKind::Graphics));
        assert_eq!(CachedPipelineKind::from_u8(1), Some(CachedPipelineKind::Compute));
        assert_eq!(CachedPipelineKind::from_u8(2), Some(CachedPipelineKind::RayTracing));
        assert_eq!(CachedPipelineKind::from_u8(3), None);

        let uuid = [0x42u8; 16];
        let mut cache = AtriumPipelineCache::new(7, 9, uuid);
        cache.insert(CachedPipelineKind::Graphics, [1u8; 32], vec![5, 6]);
        let mut bytes = cache.serialize();
        assert_eq!(validate_pipeline_cache_header(7, 9, &uuid, &bytes), Some(1));
        assert_eq!(validate_pipeline_cache_header(7, 9, &uuid, &bytes[..43]), None);
        assert_eq!(validate_pipeline_cache_header(8, 9, &uuid, &bytes), None);
        // Set entry count beyond MAX_PIPELINE_CACHE_ENTRIES.
        bytes[40..44].copy_from_slice(&((MAX_PIPELINE_CACHE_ENTRIES as u32) + 1).to_le_bytes());
        assert_eq!(validate_pipeline_cache_header(7, 9, &uuid, &bytes), None);

        assert_eq!(checked_cache_entry_end(44, 16, 60), Some(60));
        assert_eq!(checked_cache_entry_end(44, 17, 60), None);
        assert_eq!(checked_cache_entry_end(usize::MAX - 2, 10, usize::MAX), None);
        assert_eq!(checked_cache_entry_end(0, MAX_PIPELINE_CACHE_BYTES + 1, usize::MAX), None);

        let mut small = Vec::new();
        push_unique_bounded(&mut small, 10usize);
        push_unique_bounded(&mut small, 10usize);
        push_unique_bounded(&mut small, 20usize);
        assert_eq!(small, vec![10, 20]);

        let mut capped: Vec<usize> = (0..MAX_CB_TRACKED_RESOURCES).collect();
        push_unique_bounded(&mut capped, MAX_CB_TRACKED_RESOURCES + 1);
        assert_eq!(capped.len(), MAX_CB_TRACKED_RESOURCES);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_cached_pipeline_kind_from_u8() {
        let v: u8 = kani::any();
        match CachedPipelineKind::from_u8(v) {
            Some(k) => {
                assert!(v <= 2);
                assert_eq!(k as u8, v);
            }
            None => assert!(v > 2),
        }
    }

    #[kani::proof]
    fn verify_checked_cache_entry_end() {
        let cursor: usize = kani::any();
        let blob_len: usize = kani::any();
        let body_len: usize = kani::any();
        match checked_cache_entry_end(cursor, blob_len, body_len) {
            None => assert!(
                blob_len > MAX_PIPELINE_CACHE_BYTES
                    || cursor.checked_add(blob_len).is_none_or(|end| end > body_len)
            ),
            Some(end) => {
                assert!(blob_len <= MAX_PIPELINE_CACHE_BYTES);
                assert!(end >= cursor && end <= body_len);
                assert_eq!(end - cursor, blob_len);
            }
        }
    }

    #[kani::proof]
    fn verify_validate_pipeline_cache_header() {
        let hdr: [u8; 44] = kani::any();
        let vendor: u32 = kani::any();
        let device: u32 = kani::any();
        let uuid: [u8; 16] = kani::any();
        if let Some(count) = validate_pipeline_cache_header(vendor, device, &uuid, &hdr) {
            assert!(count <= MAX_PIPELINE_CACHE_ENTRIES);
            assert_eq!(&hdr[32..40], PCACHE_MAGIC);
            assert_eq!(&hdr[16..32], &uuid);
        }
    }
}
