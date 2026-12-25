//! Per-session resource tables.
//!
//! Each connecting client gets its own [`ResourceTable`]. The tables
//! are keyed by `ResourceId`'s namespace + local-ID and isolate
//! one connection's resources from another. This is the host-side
//! enforcement counterpart of the kmod's per-fd resource isolation
//! (`aqueduct-gpu.md` §12.3 step 5).
//!
//! Phase 1.3a stores resource metadata only — what the backend
//! makes of them comes in 1.3b. Even at the stub-backend layer, the
//! table lets us validate that:
//!
//! - Resources are addressable only within their issuing connection
//! - Destroyed resources are unaddressable on subsequent ops
//! - Resource leak detection (`unused_local_ids` returns the count
//!   of allocations not paired with destruction).

use std::collections::HashMap;

use aqueduct_gpu::ids::{IdNamespace, ResourceId};

/// Tracks per-connection resources by kind. Each kind has its own
/// table — looking up a buffer_id in the image table is a typed
/// error, not silent confusion.
#[derive(Debug, Default)]
pub struct ResourceTable {
    memories:    HashMap<ResourceId, MemoryRecord>,
    images:      HashMap<ResourceId, ImageRecord>,
    image_views: HashMap<ResourceId, ImageViewRecord>,
    buffers:     HashMap<ResourceId, BufferRecord>,
    samplers:  HashMap<ResourceId, SamplerRecord>,
    fences:    HashMap<ResourceId, FenceRecord>,
    shaders:   HashMap<ResourceId, ShaderRecord>,
    pipelines: HashMap<ResourceId, PipelineRecord>,
    accel_structs: HashMap<ResourceId, AsRecord>,
    query_pools: HashMap<ResourceId, QueryPoolRecord>,
}

/// Query pool book-keeping (`OP_GPU_QUERY_POOL_*`).
#[derive(Debug, Clone, Copy)]
pub struct QueryPoolRecord {
    /// Query type (`Occlusion` or `Timestamp`).
    pub query_type: aqueduct_gpu::payloads::QueryType,
    /// Number of queries in the pool.
    pub query_count: u32,
}

/// Acceleration structure book-keeping.
#[derive(Debug, Clone)]
pub struct AsRecord {
    /// Backing buffer ID.
    pub buffer_id: ResourceId,
    /// Byte offset inside the backing buffer.
    pub offset: u64,
    /// Storage byte size.
    pub size: u64,
}

/// Memory region book-keeping. The actual SHM-fd lives in the
/// backend; this record tracks ownership + size for quota
/// enforcement and address-space accounting.
#[derive(Debug, Clone)]
pub struct MemoryRecord {
    /// Page-aligned size that was actually allocated.
    pub size: u64,
    /// Usage tag from the create payload.
    pub usage: u8,
    /// Token returned to the guest.
    pub atrium_gpu_token: [u8; 32],
}

/// Image book-keeping. Backend handles materialisation; this is the
/// host-endpoint-side identity.
#[derive(Debug, Clone)]
pub struct ImageRecord {
    /// Backing memory region ID.
    pub backing_region: ResourceId,
    /// Width × height × depth, mip levels, array layers.
    pub width:  u32,
    /// Height in pixels.
    pub height: u32,
    /// Depth in pixels (1 for 2D images).
    pub depth:  u32,
    /// Number of mip levels (>= 1).
    pub mip_levels: u32,
    /// Number of array layers (>= 1).
    pub array_layers: u32,
    /// Vulkan-encoded format value.
    pub format: u32,
}

/// Image view book-keeping (`OP_GPU_IMAGE_VIEW_CREATE`).
#[derive(Debug, Clone)]
pub struct ImageViewRecord {
    /// Target image ID.
    pub image_id: ResourceId,
    /// View dimensionality.
    pub view_type: aqueduct_gpu::payloads::WireImageViewType,
    /// Vulkan format (0 inherits image format).
    pub format: u32,
    /// First accessible mip level.
    pub base_mip_level: u32,
    /// Accessible mip count.
    pub level_count: u32,
    /// First accessible array layer.
    pub base_array_layer: u32,
    /// Accessible layer count.
    pub layer_count: u32,
    /// Component swizzle `[r, g, b, a]` encoded as `VkComponentSwizzle` (`0` = identity).
    pub components: [u8; 4],
    /// `VkImageAspectFlags` raw value (`0` = default, `2` = depth, `4` = stencil).
    pub aspect_mask: u32,
}

/// Buffer book-keeping.
#[derive(Debug, Clone)]
pub struct BufferRecord {
    /// Backing memory region ID.
    pub backing_region: ResourceId,
    /// Offset of the buffer within its backing memory region.
    pub region_offset: u64,
    /// Buffer size in bytes.
    pub size: u64,
}

/// Sampler book-keeping.
#[derive(Debug, Clone)]
pub struct SamplerRecord {
    /// Marker; actual state lives on the backend.
    pub _placeholder: (),
}

/// Fence state — whether it's been signalled and at what timeline.
#[derive(Debug, Clone, Default)]
pub struct FenceRecord {
    /// Has the host signalled this fence?
    pub signalled: bool,
    /// Timeline of the frame that signalled it (if `signalled`).
    pub timeline: u64,
}

/// Shader book-keeping — references the bytecode hash and the
/// compiled binary (held by the backend's shader cache).
#[derive(Debug, Clone)]
pub struct ShaderRecord {
    /// SHA-256 of the source bytecode.
    pub bytecode_hash: [u8; 32],
    /// If the session has a `Tier2Registry` attached and
    /// this shader compiled successfully through the
    /// atrium-spv pipeline, the registry id that
    /// downstream pipeline + draw ops use to look up the
    /// compiled `atrium_fs_main` / `atrium_vs_main`
    /// function pointer. None for sessions without
    /// Tier-2 enabled or for shaders that failed Tier-2
    /// compile (the upload still succeeds; only Tier-2
    /// execution is unavailable).
    pub tier2_id: Option<crate::tier2_registry::Tier2ShaderId>,
    /// Why the Tier-2 compile of this shader failed, when it ran and
    /// failed; a backend that executes Tier-2 code refuses a pipeline
    /// that uses it, so the client sees the failure.
    pub tier2_error: Option<String>,
    /// Raw (validated/annotated) SPIR-V bytecode, retained so a
    /// hardware backend (Tier-3 / MoltenVK) can build a `VkPipeline`
    /// from it at pipeline-create. Empty for non-SPIR-V shaders.
    pub spirv: Vec<u8>,
}

/// Pipeline book-keeping.
#[derive(Debug, Clone)]
pub struct PipelineRecord {
    /// IDs of the shaders this pipeline references.
    pub shaders: Vec<ResourceId>,
}

impl ResourceTable {
    /// Construct an empty table for a new session.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a memory record.
    pub fn insert_memory(&mut self, id: ResourceId, rec: MemoryRecord) {
        self.memories.insert(id, rec);
    }
    /// Remove a memory record. Returns `true` if the ID was present.
    pub fn remove_memory(&mut self, id: ResourceId) -> bool {
        self.memories.remove(&id).is_some()
    }
    /// Look up a memory record.
    pub fn get_memory(&self, id: ResourceId) -> Option<&MemoryRecord> {
        self.memories.get(&id)
    }

    /// The native worker allocates images separately from buffers.
    pub fn image_in_region(&self, region: ResourceId) -> bool {
        self.images.values().any(|image| image.backing_region == region)
    }

    /// Insert an image record.
    pub fn insert_image(&mut self, id: ResourceId, rec: ImageRecord) {
        self.images.insert(id, rec);
    }
    /// Remove an image record.
    pub fn remove_image(&mut self, id: ResourceId) -> bool {
        self.images.remove(&id).is_some()
    }
    /// Look up an image record.
    pub fn get_image(&self, id: ResourceId) -> Option<&ImageRecord> {
        self.images.get(&id)
    }

    /// Insert an image view record.
    pub fn insert_image_view(&mut self, id: ResourceId, rec: ImageViewRecord) {
        self.image_views.insert(id, rec);
    }
    /// Remove an image view record.
    pub fn remove_image_view(&mut self, id: ResourceId) -> bool {
        self.image_views.remove(&id).is_some()
    }
    /// Look up an image view record.
    pub fn get_image_view(&self, id: ResourceId) -> Option<&ImageViewRecord> {
        self.image_views.get(&id)
    }
    /// Iterate over every image view id this table tracks.
    pub fn image_view_ids(&self) -> impl Iterator<Item = ResourceId> + '_ {
        self.image_views.keys().copied()
    }
    /// Remove all image views referencing `image_id` and return their IDs.
    pub fn remove_image_views_for_image(&mut self, image_id: ResourceId) -> Vec<ResourceId> {
        let ids: Vec<ResourceId> = self
            .image_views
            .iter()
            .filter_map(|(&vid, rec)| (rec.image_id == image_id).then_some(vid))
            .collect();
        for vid in &ids {
            self.image_views.remove(vid);
        }
        ids
    }

    /// Insert a buffer record.
    pub fn insert_buffer(&mut self, id: ResourceId, rec: BufferRecord) {
        self.buffers.insert(id, rec);
    }
    /// Native buffers have distinct GPU allocations, so overlapping Vulkan
    /// bindings cannot yet provide shared storage.
    pub fn buffer_overlaps(&self, region: ResourceId, start: u64, end: u64) -> bool {
        self.buffers.values().any(|b| b.backing_region == region && b.region_offset < end
            && start < b.region_offset.saturating_add(b.size))
    }

    /// Remove a buffer record.
    pub fn remove_buffer(&mut self, id: ResourceId) -> bool {
        self.buffers.remove(&id).is_some()
    }
    /// Look up a buffer record.
    pub fn get_buffer(&self, id: ResourceId) -> Option<&BufferRecord> {
        self.buffers.get(&id)
    }
    /// Iterate over every buffer id this table tracks.  Used by
    /// `Session::cleanup` to notify the backend on disconnect so
    /// daemon-side buffer state doesn't leak across sessions.
    pub fn buffer_ids(&self) -> impl Iterator<Item = ResourceId> + '_ {
        self.buffers.keys().copied()
    }

    /// Iterate over every image id and format this table tracks.
    pub fn image_entries(&self) -> impl Iterator<Item = (ResourceId, u32)> + '_ {
        self.images.iter().map(|(&id, rec)| (id, rec.format))
    }

    /// Insert a sampler record.
    pub fn insert_sampler(&mut self, id: ResourceId, rec: SamplerRecord) {
        self.samplers.insert(id, rec);
    }
    /// Remove a sampler record.
    pub fn remove_sampler(&mut self, id: ResourceId) -> bool {
        self.samplers.remove(&id).is_some()
    }
    /// Iterate over every sampler id this table tracks.
    pub fn sampler_ids(&self) -> impl Iterator<Item = ResourceId> + '_ {
        self.samplers.keys().copied()
    }

    /// Insert a fence record (initially unsignalled).
    pub fn insert_fence(&mut self, id: ResourceId) {
        self.fences.insert(id, FenceRecord::default());
    }
    /// Mark a fence as signalled at the given timeline.
    pub fn signal_fence(&mut self, id: ResourceId, timeline: u64) -> bool {
        match self.fences.get_mut(&id) {
            Some(rec) => { rec.signalled = true; rec.timeline = timeline; true }
            None => false,
        }
    }
    /// Look up a fence's signal state. Missing fence → `None`.
    pub fn fence_signalled(&self, id: ResourceId) -> Option<bool> {
        self.fences.get(&id).map(|r| r.signalled)
    }
    /// Remove a fence record.
    pub fn remove_fence(&mut self, id: ResourceId) -> bool {
        self.fences.remove(&id).is_some()
    }

    /// Insert a shader record.
    pub fn insert_shader(&mut self, id: ResourceId, rec: ShaderRecord) {
        self.shaders.insert(id, rec);
    }
    /// Look up a shader record.
    pub fn get_shader(&self, id: ResourceId) -> Option<&ShaderRecord> {
        self.shaders.get(&id)
    }

    /// Insert a pipeline record.
    pub fn insert_pipeline(&mut self, id: ResourceId, rec: PipelineRecord) {
        self.pipelines.insert(id, rec);
    }
    /// Remove a pipeline record.
    pub fn remove_pipeline(&mut self, id: ResourceId) -> bool {
        self.pipelines.remove(&id).is_some()
    }
    /// Look up a pipeline record.
    pub fn get_pipeline(&self, id: ResourceId) -> Option<&PipelineRecord> {
        self.pipelines.get(&id)
    }
    /// Iterate over every pipeline id this table tracks.
    pub fn pipeline_ids(&self) -> impl Iterator<Item = ResourceId> + '_ {
        self.pipelines.keys().copied()
    }

    /// Insert an acceleration structure record.
    pub fn insert_as(&mut self, id: ResourceId, rec: AsRecord) {
        self.accel_structs.insert(id, rec);
    }
    /// Remove an acceleration structure record.
    pub fn remove_as(&mut self, id: ResourceId) -> bool {
        self.accel_structs.remove(&id).is_some()
    }
    /// Look up an acceleration structure record.
    pub fn get_as(&self, id: ResourceId) -> Option<&AsRecord> {
        self.accel_structs.get(&id)
    }
    /// Iterate over every acceleration structure id in this table.
    pub fn as_ids(&self) -> impl Iterator<Item = ResourceId> + '_ {
        self.accel_structs.keys().copied()
    }
    /// True if any live acceleration structure references `buffer_id`.
    pub fn as_references_buffer(&self, buffer_id: ResourceId) -> bool {
        self.accel_structs
            .values()
            .any(|a| a.buffer_id == buffer_id)
    }
    /// True if any live acceleration structure overlaps `[start, end)` in `buffer_id`.
    pub fn as_overlaps(&self, buffer_id: ResourceId, start: u64, end: u64) -> bool {
        self.accel_structs.values().any(|a| {
            a.buffer_id == buffer_id && a.offset < end && start < a.offset.saturating_add(a.size)
        })
    }

    /// Insert a query pool record.
    pub fn insert_query_pool(&mut self, id: ResourceId, rec: QueryPoolRecord) {
        self.query_pools.insert(id, rec);
    }
    /// Remove a query pool record.
    pub fn remove_query_pool(&mut self, id: ResourceId) -> bool {
        self.query_pools.remove(&id).is_some()
    }
    /// Look up a query pool record.
    pub fn get_query_pool(&self, id: ResourceId) -> Option<&QueryPoolRecord> {
        self.query_pools.get(&id)
    }
    /// Iterate over every query pool id in this table.
    pub fn query_pool_ids(&self) -> impl Iterator<Item = ResourceId> + '_ {
        self.query_pools.keys().copied()
    }
    /// Number of live query pools in this session.
    pub fn query_pool_count(&self) -> usize {
        self.query_pools.len()
    }
    /// Total query slots allocated across all live query pools in this session.
    pub fn total_query_count(&self) -> u64 {
        self.query_pools
            .values()
            .map(|q| u64::from(q.query_count))
            .sum()
    }

    /// Total live resource count (for telemetry / leak detection).
    pub fn live_count(&self) -> usize {
        self.memories.len()
            + self.images.len()
            + self.image_views.len()
            + self.buffers.len()
            + self.samplers.len()
            + self.fences.len()
            + self.shaders.len()
            + self.pipelines.len()
            + self.accel_structs.len()
            + self.query_pools.len()
    }

    /// Validate that an ID's namespace is consumable on this
    /// connection for client-created resources. Accepts `IcdRuntime`
    /// only; rejects `Builtin` and `Bundle(_)` from untrusted clients.
    pub fn validate_namespace(id: ResourceId) -> Result<IdNamespace, &'static str> {
        match id.namespace() {
            Some(IdNamespace::IcdRuntime) => Ok(IdNamespace::IcdRuntime),
            Some(IdNamespace::Bundle(_))  => Err("bundle namespace not valid for client-created resources"),
            Some(IdNamespace::Builtin)    => Err("builtin namespace reserved for Atrium internals"),
            None => Err("invalid namespace tag"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u32) -> ResourceId {
        ResourceId::new(IdNamespace::IcdRuntime, n)
    }

    #[test]
    fn insert_remove_roundtrip() {
        let mut t = ResourceTable::new();
        let i = id(0x10);
        assert!(t.get_buffer(i).is_none());
        t.insert_buffer(i, BufferRecord { backing_region: id(0x1), region_offset: 0, size: 64 });
        assert!(t.get_buffer(i).is_some());
        assert!(t.remove_buffer(i));
        assert!(!t.remove_buffer(i), "double-remove returns false");
    }

    #[test]
    fn fence_signal_state() {
        let mut t = ResourceTable::new();
        let f = id(0x100);
        t.insert_fence(f);
        assert_eq!(t.fence_signalled(f), Some(false));
        assert!(t.signal_fence(f, 42));
        assert_eq!(t.fence_signalled(f), Some(true));
        assert!(!t.signal_fence(id(0x999), 0), "signaling unknown fence returns false");
    }

    #[test]
    fn live_count_sums_all_kinds() {
        let mut t = ResourceTable::new();
        t.insert_memory(id(1), MemoryRecord { size: 4096, usage: 1, atrium_gpu_token: [0; 32] });
        t.insert_buffer(id(2), BufferRecord { backing_region: id(1), region_offset: 0, size: 64 });
        t.insert_fence(id(3));
        assert_eq!(t.live_count(), 3);
    }

    #[test]
    fn validate_namespace_rejects_builtin_and_bundle() {
        let builtin = ResourceId::new(IdNamespace::Builtin, 1);
        assert!(ResourceTable::validate_namespace(builtin).is_err());
        let icd = ResourceId::new(IdNamespace::IcdRuntime, 1);
        assert!(ResourceTable::validate_namespace(icd).is_ok());
        let bundle = ResourceId::new(IdNamespace::Bundle(0x3), 1);
        assert!(ResourceTable::validate_namespace(bundle).is_err());
    }
}
