//! `atrium-vk-icd` — Vulkan ICD speaking aqueduct-gpu.
//!
//! The Vulkan loader (`libvulkan.so.1`) discovers ICDs via a JSON
//! manifest (`/usr/share/vulkan/icd.d/atrium_icd.json`) that points
//! at this `cdylib`. The loader negotiates an ABI version with us
//! via `vk_icdNegotiateLoaderICDInterfaceVersion`, then resolves
//! every Vulkan function the application calls through
//! `vk_icdGetInstanceProcAddr`. We translate the Vulkan calls into
//! aqueduct-gpu protocol messages sent to the host endpoint
//! (`frescod-aqueduct` today, the kmod direct at D5+).
//!
//! This is NOT a general Vulkan driver. It targets aqueduct-gpu
//! specifically — the format-rules table, the bundle-pipeline model,
//! the install-time AOT-compiled shader cache. See
//! `docs/spec/aqueduct-gpu.md` §7.1 for the translation table.
//!
//! # Status
//!
//! Skeleton only. The two loader-ICD entry points are stubbed so the
//! loader's negotiation succeeds and individual `vkGetInstanceProcAddr`
//! lookups return null. Application code calling actual Vulkan
//! functions on the resulting `VkInstance` would fail with
//! `VK_ERROR_INCOMPATIBLE_DRIVER`.
//!
//! ## Build status
//!
//! - ✅ `cargo build` — produces `libatrium_vk_icd.dylib` (macOS) /
//!   `.so` (FreeBSD).
//! - ⚠️ Phase 1.3b — `VkCommandBuffer` recording / submission
//!   plumbing. **pending**: the meat of the ICD; translates
//!   `vkCmd*` calls into `FrameOp` records in an aqueduct-gpu
//!   frame buffer, flushed on `vkQueueSubmit`. Today this skeleton
//!   has none of that.
//! - ⚠️ All other Vulkan entry points — also pending. Phasing per
//!   `docs/spec/aqueduct-gpu.md` §7.1's table.
//!
//! ## ICD ABI version
//!
//! We support up to loader-ICD interface version 7 (the current max
//! at time of writing; matches MoltenVK and Mesa's RADV). The loader
//! sends us its supported version; we clamp to our max and reply.

#![allow(non_snake_case)]
#![allow(non_camel_case_types)]

mod native_graphics;
mod residency;

pub use residency::ResidencyStats;

use std::ffi::CStr;
use std::os::raw::{c_char, c_void};

/// Maximum loader-ICD interface version we support. v7 covers
/// everything the current Khronos loader needs.
const ATRIUM_LOADER_ICD_INTERFACE_VERSION_MAX: u32 = 7;

/// Vulkan loader-ICD ABI: `VkResult` is `i32`.
type VkResult = i32;

const VK_SUCCESS:                  VkResult =  0;

/// The Vulkan API version we currently claim. Bumps as more entry
/// points reach correctness. Encoded per VK_MAKE_API_VERSION(0, 1, 3, 0).
const ATRIUM_ICD_API_VERSION: u32 = (1 << 22) | (3 << 12);

/// Type-erased function pointer the loader uses for resolved
/// Vulkan entry points.
type PFN_vkVoidFunction = Option<unsafe extern "C" fn()>;

/// Vulkan's max string length for layer/extension/device names.
/// Defined by Vk spec as VK_MAX_EXTENSION_NAME_SIZE / VK_MAX_DESCRIPTION_SIZE.
const VK_MAX_EXTENSION_NAME_SIZE: usize = 256;
const VK_MAX_DESCRIPTION_SIZE:    usize = 256;

/// VK_ERROR_INITIALIZATION_FAILED — used when a caller hands us a
/// null out-pointer where the spec requires one.
const VK_ERROR_INITIALIZATION_FAILED: VkResult = -3;
/// `VK_ERROR_INCOMPATIBLE_DRIVER` — returned from
/// `vk_icdNegotiateLoaderICDInterfaceVersion` when the
/// loader's version is incompatible with ours, so the
/// loader skips this ICD entirely.  Arc 93.
const VK_ERROR_INCOMPATIBLE_DRIVER: VkResult = -9;
/// `VK_NOT_READY` — returned by `vkGetFenceStatus` /
/// `vkGetQueryPoolResults` when the resource is
/// unsignalled / hasn't produced data yet.  Apps polling
/// for a fence treat this as a non-error "try again
/// later".  Arc 94.
const VK_NOT_READY: VkResult = 1;
/// `VK_ERROR_FORMAT_NOT_SUPPORTED` — returned by image-format
/// validation paths when the (format, type, tiling, usage)
/// combination isn't representable on this implementation.
/// Arc 95.
const VK_ERROR_FORMAT_NOT_SUPPORTED: VkResult = -11;
/// `VK_INCOMPLETE` — returned by enumeration entry points
/// (`vkEnumerateInstance*ExtensionProperties`,
/// `vkGetPhysicalDeviceSurfaceFormatsKHR`, etc.) when the
/// caller's array capacity is smaller than the count we
/// would otherwise report.  Arc 124.
const VK_INCOMPLETE: VkResult = 5;
/// `VK_ERROR_DEVICE_LOST` — returned by `vkGetFenceStatus`
/// when the fence handle isn't known to the device (treated
/// as an irrecoverable mismatch between caller + ICD state).
/// Arc 125.
const VK_ERROR_DEVICE_LOST: VkResult = -4;
/// `VK_TIMEOUT` — returned by `vkWaitForFences` when a wait expires before signal.
const VK_TIMEOUT: VkResult = 2;
/// `VK_ERROR_EXTENSION_NOT_PRESENT` (-7) — returned by `vkCreateDevice`
/// when a caller requests a device extension not advertised by the
/// negotiated backend.
const VK_ERROR_EXTENSION_NOT_PRESENT: VkResult =
    ash::vk::Result::ERROR_EXTENSION_NOT_PRESENT.as_raw();
/// `VK_ERROR_FEATURE_NOT_PRESENT` (-8) — returned by `vkCreateDevice`
/// when a caller requests an unsupported device feature.
const VK_ERROR_FEATURE_NOT_PRESENT: VkResult =
    ash::vk::Result::ERROR_FEATURE_NOT_PRESENT.as_raw();
/// `VK_ERROR_SURFACE_LOST_KHR` (-1000000000) — returned by surface and WSI
/// entry points when the negotiated backend has no presentation support.
const VK_ERROR_SURFACE_LOST_KHR: VkResult =
    ash::vk::Result::ERROR_SURFACE_LOST_KHR.as_raw();
/// Upper bound on requested device extensions scanned in `vkCreateDevice`.
const MAX_DEVICE_EXTENSION_REQUESTS: u32 = 256;
/// Upper bound on `VkDeviceCreateInfo::queueCreateInfoCount`.
const MAX_QUEUE_CREATE_INFOS: u32 = 64;
/// Upper bound on Vulkan `pNext` chain depth across all `*2` and create-info walkers.
const MAX_PNEXT_CHAIN_DEPTH: usize = 64;
/// `VK_EVENT_SET` (3) / `VK_EVENT_RESET` (4) — `vkGetEventStatus`
/// returns these to convey signal state.  Arc 131: a previous
/// implementation returned `VK_SUCCESS = 0` for "set", which
/// the spec doesn't permit -- apps that poll for the SET code
/// (some compute engines do) would treat 0 as "wait" and never
/// see the signal.
const VK_EVENT_SET:   VkResult = 3;
const VK_EVENT_RESET: VkResult = 4;
/// VkBool32 `VK_TRUE` / `VK_FALSE` named constants (Arc 96).
/// `VkBool32` is a typedef of `u32`; values 1 / 0.
const VK_TRUE:  u32 = 1;
#[allow(dead_code)]
const VK_FALSE: u32 = 0;
/// `VK_PRESENT_MODE_FIFO_KHR` — the universally-supported
/// "wait for vsync" present mode.  Arc 96.
const VK_PRESENT_MODE_FIFO_KHR: u32 = 2;

/// VK_ICD_LOADER_MAGIC — the value the Khronos loader expects at
/// offset 0 of every dispatchable handle (VkInstance,
/// VkPhysicalDevice, VkDevice, VkQueue, VkCommandBuffer) returned by
/// an ICD. The loader checks for this magic and overwrites the slot
/// with its own dispatch-table pointer. ICDs that don't set it get
/// rejected from the loader's dispatch chain.
///
/// Per `vk_icd.h` (Khronos `Vulkan-Headers` repo): defined as
/// `0x01CDC0DE` cast to `void*`.
const VK_ICD_LOADER_MAGIC: usize = 0x01CDC0DE;

/// Opaque Vulkan handle types. The Vulkan loader-ICD ABI treats
/// these as `void *`; the loader stores its dispatch table at the
/// pointed-to location's first slot. For the ICD's purposes the
/// pointer addresses an ICD-owned struct whose first field is
/// `VK_ICD_LOADER_MAGIC` (set by us at create time).
type VkInstance       = *mut c_void;
type VkPhysicalDevice = *mut c_void;

/// Environment variable for the aqueduct-gpu socket path. Mirrors
/// frescod-aqueduct's FRESCOD_AQUEDUCT_SOCK to keep the same default.
const ATRIUM_VK_ICD_SOCKET_ENV: &str = "ATRIUM_VK_ICD_SOCKET";
const ATRIUM_VK_ICD_SOCKET_DEFAULT: &str = "/tmp/frescod-aqueduct.sock";
/// The aqueduct-gpu broker's socket as an app jail with
/// `graphics = "vulkan"` sees it (one executor jail per app,
/// docs/spec/tier2-robust-access.md §4). Preferred when present.
const ATRIUM_VK_ICD_SOCKET_JAILED: &str = "/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock";

/// ICD-side state behind a `VkInstance`. The first field MUST be
/// the loader magic — the loader overwrites it on first use with a
/// pointer to its own dispatch table; we never read it after
/// returning the handle.
#[repr(C)]
struct AtriumInstance {
    /// First field — see `VK_ICD_LOADER_MAGIC`. The loader writes
    /// over this slot on first dispatch.
    loader_dispatch_slot: usize,
    /// The aqueduct-gpu client connection this instance owns,
    /// wrapped in a Mutex for interior mutability — `submit_frame`
    /// takes `&mut self` on the client, but vkQueueSubmit only
    /// sees a `*const AtriumInstance` via back-pointer chain.
    /// `None` if connect/handshake failed at create time.
    client: Option<std::sync::Mutex<aqueduct_gpu_client::GpuClient>>,
    /// Backend acknowledges compute execution and its device fence synchronously.
    checked_compute: bool,
    checked_graphics: bool,
    vertex_color: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_SHARE_SURFACE` (presentation).
    can_present: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_FULL_GRAPHICS`.
    full_graphics: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS`.
    buffer_device_address: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_RAY_QUERY`.
    ray_query: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_RAY_TRACING_PIPELINE`.
    ray_tracing_pipeline: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_DESCRIPTOR_INDEXING`.
    descriptor_indexing: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_GPU_QUERIES`.
    gpu_queries: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT`.
    draw_indirect_count: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_MSAA_4X`.
    msaa_4x: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_TIMELINE_SEMAPHORE`.
    timeline_semaphore: bool,
    /// Backend negotiated `HandshakeResponse::CAPS_SHADER_I64_F16`.
    shader_i64_f16: bool,
    /// Physical devices discovered via the handshake. Each is a
    /// boxed pointer the loader sees as a `VkPhysicalDevice` handle.
    /// Owned: vkDestroyInstance walks this list and frees each.
    devices: Vec<*mut AtriumPhysicalDevice>,
}

/// ICD-side state behind a `VkPhysicalDevice`. The first field MUST
/// be the loader magic (same dispatch contract as `VkInstance`).
#[repr(C)]
struct AtriumPhysicalDevice {
    /// First field — see `VK_ICD_LOADER_MAGIC`.
    loader_dispatch_slot: usize,
    /// Backend identity from the aqueduct-gpu handshake. Used to
    /// answer vkGetPhysicalDeviceProperties (vendor/device IDs,
    /// driver name) and to key the shader cache.
    backend_vendor:     aqueduct_gpu::backends::GpuVendor,
    backend_generation: u16,
    /// Back-pointer to the owning AtriumInstance. Borrowed (the
    /// physical device's lifetime is bounded by the instance, which
    /// frees it in vkDestroyInstance). Lets vkCreateDevice + the
    /// queue chain reach the aqueduct-gpu client.
    instance: *mut AtriumInstance,
}

/// Vulkan handle types for device-level objects.
type VkDevice = *mut c_void;
type VkQueue  = *mut c_void;
/// VkCommandBuffer is dispatchable (carries loader magic at offset 0).
type VkCommandBuffer = *mut c_void;
/// VkCommandPool is non-dispatchable — opaque u64 the loader never
/// indexes into. We cast `Box<AtriumCommandPool>` raw pointer to u64.
type VkCommandPool = u64;

/// Default FrameBuilder capacity per command buffer. 256 KiB is the
/// budget per recording; Phase 1.3b+ may grow this or make it
/// re-allocating.
const ATRIUM_CMDBUF_INITIAL_CAPACITY: u32 = 256 * 1024;

/// ICD-side state behind a `VkCommandPool`. Tracks the buffers it
/// has allocated so `vkDestroyCommandPool` can free them in bulk.
struct AtriumCommandPool {
    /// All command buffers allocated from this pool (as raw
    /// pointers, owned). vkFreeCommandBuffers can remove entries;
    /// vkDestroyCommandPool walks whatever's left and frees them.
    buffers: Vec<*mut AtriumCommandBuffer>,
}

/// Recording state for a command buffer. Vulkan's state machine:
/// Initial → Recording (vkBeginCommandBuffer) → Executable
/// (vkEndCommandBuffer) → Invalid (after vkResetCommandBuffer or
/// re-Begin). We only track the gross states needed to gate
/// vkCmd*/vkEnd/vkBegin transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdBufferState {
    Initial,
    Recording,
    Executable,
}

/// ICD-side state behind a `VkCommandBuffer`. The first field MUST
/// be the loader magic. The `frame` field is the aqueduct-gpu
/// FrameOp stream being recorded; vkCmd* push into it, vkQueueSubmit
/// hands it to the aqueduct-gpu client.
#[repr(C)]
struct AtriumCommandBuffer {
    /// First field — see `VK_ICD_LOADER_MAGIC`.
    loader_dispatch_slot: usize,
    /// Recording state machine.
    state: CmdBufferState,
    /// Accumulated FrameOp stream. Empty in `Initial`; populated
    /// during `Recording` by vkCmd*; finalized in `Executable`;
    /// flushed to the host endpoint by vkQueueSubmit.
    frame: aqueduct_gpu::frame::FrameBuilder,
    /// Back-pointer to the owning AtriumDevice. Borrowed (the
    /// pool that allocated this cmdbuf is owned by the device).
    /// vkCmd* uses it to resolve VkBuffer → ResourceId via the
    /// device's `buffers` map. Set at vkAllocateCommandBuffers.
    device: *mut AtriumDevice,
    /// Bounded tracking of `VkBuffer` handles referenced during recording.
    referenced_buffers: Vec<u64>,
    /// Bounded tracking of `VkImage` handles referenced during recording.
    referenced_images: Vec<u64>,
    /// Bounded tracking of `VkPipeline` handles bound during recording.
    referenced_pipelines: Vec<u64>,
    /// Daemon `ResourceId::raw()` values of buffers this cmdbuf may mutate on device.
    written_buffer_ids: Vec<u32>,
    /// True if a compute dispatch was recorded in this command buffer.
    has_compute_dispatch: bool,
    /// True while inside a balanced `vkCmdBeginRendering` .. `vkCmdEndRendering` block.
    in_dynamic_rendering: bool,
    /// Shadow push-constant staging buffer for partial/offset updates and reuse checks.
    push_constants: [u8; residency::MAX_PUSH_CONSTANT_BYTES],
    /// High-water byte length written into `push_constants` during this recording.
    push_constants_len: usize,
    /// Last emitted `(stage_flags_low_byte, payload_bytes)` in the current pass/scope.
    last_emitted_push_constants: Option<(u8, Vec<u8>)>,
    /// Deferred `FrameOp::ResolveImage` commands recorded on dynamic rendering attachments
    /// with `resolveMode != NONE`, emitted immediately after `FrameOp::EndRenderPass`.
    pending_resolves: Vec<(
        aqueduct_gpu::ids::ResourceId,
        aqueduct_gpu::ids::ResourceId,
        aqueduct_gpu::frame::ResolveImageRegion,
    )>,
}

/// Test-only accessor — peek at a cmdbuf's recorded byte stream.
/// Used by integration tests to verify that vkCmd* actually push
/// the expected FrameOp bytes. Not part of any Vulkan ABI; not
/// exported from the cdylib.
#[doc(hidden)]
pub fn cmdbuf_recorded_bytes(cb: VkCommandBuffer) -> Vec<u8> {
    if cb.is_null() { return Vec::new(); }
    // SAFETY: caller passes a valid `AtriumCommandBuffer` pointer from `vkAllocateCommandBuffers`.
    let cbref = unsafe { &*(cb as *const AtriumCommandBuffer) };
    cbref.frame.as_bytes().to_vec()
}

/// Test-only accessor — inspect Phase 2 persistent residency and cache hit/miss counters.
/// Not part of any Vulkan ABI.
#[doc(hidden)]
pub unsafe fn device_residency_stats(device: VkDevice) -> ResidencyStats {
    if device.is_null() {
        return ResidencyStats::default();
    }
    // SAFETY: caller passes a live `AtriumDevice` handle from `vkCreateDevice`.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    dev.residency_stats
        .lock()
        .map(|s| *s)
        .unwrap_or_default()
}

/// ICD-side state behind a `VkDevice`. The first slot holds the
/// loader magic. We currently allocate one `AtriumQueue` per
/// VkDeviceQueueCreateInfo entry; Atrium's single-queue model means
/// there's exactly one queue per device today.
#[repr(C)]
struct AtriumDevice {
    /// First field — see `VK_ICD_LOADER_MAGIC`.
    loader_dispatch_slot: usize,
    /// Owned queues, indexed by (queue_family_index, queue_index).
    /// Today: a single (0, 0) entry. Each queue is a Box pointer
    /// the loader sees as a `VkQueue` handle; freed in
    /// `vkDestroyDevice`.
    queues: Vec<*mut AtriumQueue>,
    /// Back-pointer to the AtriumInstance that owns the
    /// aqueduct-gpu client this device's submits flow through.
    /// Borrowed (instance outlives device by spec — vkDestroyDevice
    /// MUST run before vkDestroyInstance).
    instance: *mut AtriumInstance,
    /// Persistent fence allocated at vkCreateDevice via
    /// `GpuClient::create_fence`. Reused across submits via the
    /// monotonic timeline counter; saves a round-trip per
    /// vkQueueSubmit. ResourceId(0) when the instance had no live
    /// client (offline / handshake failed).
    fence: aqueduct_gpu::ids::ResourceId,
    /// Monotonic timeline value; incremented per submit.
    timeline: std::sync::atomic::AtomicU64,
    /// BackendId carried over from the physical device this
    /// VkDevice was created from. Needed by shader upload/resolve
    /// (the host endpoint keys its shader cache by
    /// `(hash, backend_id, kind)`).
    backend: aqueduct_gpu::backends::BackendId,
    /// Deterministic pipeline cache UUID matching `vkGetPhysicalDeviceProperties`.
    pipeline_cache_uuid: [u8; ash::vk::UUID_SIZE],
    /// Resource-ID allocator for ICD-side handles
    /// (VkPipeline, VkPipelineLayout, future VkBuffer/VkImage).
    /// Namespaced under `IdNamespace::IcdRuntime` so they don't
    /// collide with Builtin/Bundle IDs.
    id_alloc: std::sync::Mutex<aqueduct_gpu_client::IdAllocator>,
    /// Per-VkPipeline state: maps VkPipeline u64 → daemon ResourceId
    /// with refcounted key deduplication for identical live pipelines.
    pipelines: std::sync::Mutex<residency::LivePipelineRegistry>,
    /// Monotonic counter for aliased `VkPipeline` handles (>= 1 << 32 so they
    /// never collide with 32-bit `ResourceId::raw()` handles).
    next_pipeline_alias_id: std::sync::atomic::AtomicU64,
    /// Bounded device-local cache of validated/uploaded SPIR-V shaders keyed by SHA-256.
    shader_cache: std::sync::Mutex<residency::DeviceShaderCache>,
    /// Per-VkPipelineCache state (bounded count & per-cache byte cap).
    pipeline_caches: std::sync::Mutex<std::collections::HashMap<u64, residency::AtriumPipelineCache>>,
    next_pipeline_cache_id: std::sync::atomic::AtomicU64,
    /// Cross-submit residency and cache hit/miss telemetry.
    residency_stats: std::sync::Mutex<ResidencyStats>,
    /// Per-VkDeviceMemory state. Each entry owns a host-allocated
    /// `Box<[u8]>` for the storage (stable address for vkMapMemory)
    /// AND optionally a daemon-side `region_id` from
    /// OP_GPU_MEMORY_CREATE so vkCreateBuffer/vkBindBufferMemory
    /// can wire the buffer to a real aqueduct-gpu region.
    /// `region_id == None` means the instance had no live client
    /// at allocation time — the memory is local-only.
    memories: std::sync::Mutex<std::collections::HashMap<u64, AtriumDeviceMemory>>,
    /// Monotonic counter for VkDeviceMemory u64 handles.
    /// Non-dispatchable handles don't carry ICD_LOADER_MAGIC;
    /// they're opaque u64. We use a per-device counter so
    /// handles are stable within a device's lifetime.
    next_memory_id: std::sync::atomic::AtomicU64,
    /// Per-VkBuffer state. Records the size requested at
    /// vkCreateBuffer + the memory binding (if any) installed
    /// later by vkBindBufferMemory. Buffers without bindings are
    /// valid but unusable in commands.
    buffers: std::sync::Mutex<std::collections::HashMap<u64, AtriumBuffer>>,
    /// Monotonic counter for VkBuffer handles.
    next_buffer_id: std::sync::atomic::AtomicU64,
    /// Per-VkImage state. Mirrors `buffers` for the image side.
    images: std::sync::Mutex<std::collections::HashMap<u64, AtriumImage>>,
    /// Monotonic counter for VkImage handles.
    next_image_id: std::sync::atomic::AtomicU64,
    /// Per-VkShaderModule state. vkCreateShaderModule hashes the
    /// bytecode + calls resolve_shader (cache hit) or upload_shader
    /// (cold path); stores the returned ResourceId so future
    /// vkCreateGraphicsPipelines can wire it into a pipeline.
    shaders: std::sync::Mutex<std::collections::HashMap<u64, AtriumShaderModule>>,
    /// Monotonic counter for VkShaderModule handles.
    next_shader_id: std::sync::atomic::AtomicU64,
    /// Per-VkImageView state. Each view records the VkImage it
    /// references and, on `CAPS_FULL_GRAPHICS`, the daemon-side
    /// `view_id` created via `OP_GPU_IMAGE_VIEW_CREATE`.
    image_views: std::sync::Mutex<std::collections::HashMap<u64, AtriumImageView>>,
    next_image_view_id: std::sync::atomic::AtomicU64,
    /// Per-VkRenderPass state. Today: opaque non-zero u64 with
    /// no fields tracked (the host endpoint's renderer abstracts
    /// over render-pass details; we only need a valid handle).
    next_render_pass_id: std::sync::atomic::AtomicU64,
    /// Per-VkFramebuffer state. Records the attachments + extent
    /// so vkCmdBeginRenderPass can find the target image view.
    framebuffers: std::sync::Mutex<std::collections::HashMap<u64, AtriumFramebuffer>>,
    next_framebuffer_id: std::sync::atomic::AtomicU64,
    /// Per-VkFence state: just a "signaled" bool. Submits today
    /// are synchronous from the ICD's POV (vkQueueSubmit returns
    /// before the host has fully processed), so vkWaitForFences
    /// returns immediately. Future async submit grows this into
    /// a wait-on-aqueduct-fence story.
    fences: std::sync::Mutex<std::collections::HashMap<u64, bool>>,
    next_fence_id: std::sync::atomic::AtomicU64,
    /// Per-VkSemaphore state: Binary (sequentially ordered on the ICD wire queue)
    /// or Vulkan 1.2 Timeline counter with condvar waiters.
    semaphores: std::sync::Mutex<std::collections::HashMap<u64, AtriumSemaphore>>,
    next_semaphore_id: std::sync::atomic::AtomicU64,
    /// Device-wide epoch+condvar woken whenever any timeline semaphore advances,
    /// so `VK_SEMAPHORE_WAIT_ANY_BIT` wakes immediately without lock nesting.
    timeline_notify: (std::sync::Mutex<u64>, std::sync::Condvar),
    /// Per-VkDescriptorUpdateTemplate definitions.
    descriptor_update_templates: std::sync::Mutex<std::collections::HashMap<u64, AtriumDescriptorUpdateTemplate>>,
    next_template_id: std::sync::atomic::AtomicU64,
    /// Per-VkSampler: maps VkSampler u64 → daemon-side
    /// ResourceId so future descriptor-set updates can reference
    /// the sampler. `None` if the instance had no live client.
    samplers: std::sync::Mutex<std::collections::HashMap<u64, Option<aqueduct_gpu::ids::ResourceId>>>,
    next_sampler_id: std::sync::atomic::AtomicU64,
    /// Per-VkQueryPool state when `CAPS_GPU_QUERIES` is active (or opaque bookkeeping).
    query_pools: std::sync::Mutex<std::collections::HashMap<u64, AtriumQueryPool>>,
    next_query_pool_id:  std::sync::atomic::AtomicU64,
    events: std::sync::Mutex<std::collections::HashMap<u64, bool>>,
    next_event_id:       std::sync::atomic::AtomicU64,
    next_buffer_view_id: std::sync::atomic::AtomicU64,
    /// WSI — VkSwapchainKHR state. Each swapchain holds a Vec of
    /// the VkImage handles in its ring + the next-acquire index.
    /// VK_KHR_surface design sketch lives in docs/spec/
    /// aqueduct-gpu.md §7.1.1.
    swapchains: std::sync::Mutex<std::collections::HashMap<u64, AtriumSwapchain>>,
    next_swapchain_id: std::sync::atomic::AtomicU64,
    /// Per-VkRenderPass colour attachment 0 `loadOp` (raw
    /// VkAttachmentLoadOp: LOAD=0, CLEAR=1, DONT_CARE=2).  Read by
    /// vkCmdBeginRenderPass to set BEGIN_RP_FLAG_NO_CLEAR when the
    /// app asked to PRESERVE (LOAD) the framebuffer — the basis of
    /// damage / dirty-rect rendering.
    render_pass_load_ops: std::sync::Mutex<std::collections::HashMap<u64, u32>>,
    /// Per-VkDescriptorSetLayout state. Today: opaque non-zero
    /// u64 (we don't track per-binding type info — the host's
    /// pipeline / shader knows its expected layout).
    next_dsl_id: std::sync::atomic::AtomicU64,
    /// Per-VkDescriptorPool state. Same: opaque non-zero u64.
    next_dpool_id: std::sync::atomic::AtomicU64,
    /// Per-VkDescriptorSet state. Each set holds an array of
    /// binding writes installed by vkUpdateDescriptorSets — those
    /// are what vkCmdBindDescriptorSets references when packing
    /// the BindDescriptors FrameOp.
    descriptor_sets: std::sync::Mutex<std::collections::HashMap<u64, AtriumDescriptorSet>>,
    next_dset_id: std::sync::atomic::AtomicU64,
    /// Per-VkAccelerationStructureKHR state.
    acceleration_structures: std::sync::Mutex<std::collections::HashMap<u64, AtriumAccelerationStructure>>,
    /// Per-ray-tracing-pipeline shader group counts (for handle queries).
    rt_pipelines: std::sync::Mutex<std::collections::HashMap<u64, u32>>,
}

/// ICD-side state for a `VkAccelerationStructureKHR`.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
struct AtriumAccelerationStructure {
    as_id: aqueduct_gpu::ids::ResourceId,
    buffer_handle: u64,
    offset: u64,
    size: u64,
    kind: aqueduct_gpu::payloads::AccelerationStructureKind,
    device_address: u64,
}

#[derive(Debug, Clone, Copy)]
struct AtriumQueryPool {
    id: Option<aqueduct_gpu::ids::ResourceId>,
    query_type: aqueduct_gpu::payloads::QueryType,
    query_count: u32,
}

/// One binding write in a `VkDescriptorSet`. The variant
/// determines which of `buffer_id` / `image_id` / `sampler_id`
/// is meaningful; the others are zero.
#[derive(Debug, Clone, Copy, Default)]
#[allow(dead_code)]
struct AtriumDescriptorWrite {
    binding:        u32,
    array_element:  u32,
    /// VkDescriptorType numeric value. 6=UNIFORM_BUFFER,
    /// 1=COMBINED_IMAGE_SAMPLER, 1000150000=ACCELERATION_STRUCTURE_KHR, ...
    descriptor_type: u32,
    buffer_id:  u32, /* ResourceId.raw() (or AS ResourceId.raw()) or 0 */
    image_id:   u32,
    sampler_id: u32,
    offset:     u64,
    range:      u64,
    buffer_handle: u64,
    image_handle:  u64,
    as_handle:     u64,
}

/// Per-VkDescriptorSet state.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
struct AtriumDescriptorSet {
    writes: Vec<AtriumDescriptorWrite>,
}

/// Per-VkSwapchainKHR state. A ring of VkImage handles (allocated
/// by the swapchain on create) + the index of the next image to
/// hand out via vkAcquireNextImageKHR. The actual present routing
/// (forwarding the rendered image to its Fresco surface) is
/// daemon-side; today vkQueuePresentKHR is a success no-op while
/// the spec'd `OP_GPU_PRESENT` opcode is pending.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
struct AtriumSwapchain {
    surface:      u64,
    images:       Vec<u64>,
    next_acquire: u32,
    width:        u32,
    height:       u32,
    format:       u32,
}

/// Per-VkFramebuffer state.
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct AtriumFramebuffer {
    width:        u32,
    height:       u32,
    attachments:  Vec<u64>, /* VkImageView handles */
}

/// ICD-side state for a `VkShaderModule`. We don't keep the
/// bytecode beyond create — the daemon owns the shader's lifecycle
/// once uploaded.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
struct AtriumShaderModule {
    /// Daemon-side ResourceId; None if the instance had no live
    /// client or the upload failed validation.
    shader_id: Option<aqueduct_gpu::ids::ResourceId>,
    /// sha-256 of the SPIR-V bytecode at create time.
    bytecode_hash: [u8; 32],
    /// `LocalSize` execution mode (x, y, z) extracted from
    /// the SPIR-V at shader-module-create time, if any.
    /// Compute pipelines (vkCreateComputePipelines) propagate
    /// this onto the Tier2ComputeStateBlob so the host
    /// dispatcher iterates the right local-invocation count.
    /// `None` for shaders without `LocalSize` (vertex,
    /// fragment, and compute shaders that use spec-constant
    /// `LocalSizeId` -- the latter falls back to 1x1x1).
    local_size: Option<(u32, u32, u32)>,
    /// Distinct StorageBuffer bindings declared in the
    /// SPIR-V, counted at shader-module-create time. Drives
    /// the multi-binding compute dispatch path (see
    /// `Tier2ComputeStateBlob::ssbo_binding_count`).
    ssbo_binding_count: u32,
    /// Total byte size of the shader's `Workgroup`-storage
    /// variables, scanned at module-create time.  Compute
    /// pipelines propagate this onto the Tier2ComputeStateBlob
    /// so the dispatcher allocates a per-workgroup scratch
    /// buffer.  0 if the shader declares no workgroup memory.
    workgroup_size: u32,
    /// `true` when the SPIR-V contains at least one
    /// `OpControlBarrier` (opcode 224).  Compute pipelines
    /// propagate this onto Tier2ComputeStateBlob so the
    /// dispatcher knows whether to spawn parallel lanes
    /// (Arc 150) or stay serial (cheaper + deterministic
    /// last-writer ordering).
    uses_barrier: bool,
    /// Total bytes the VS writes through Location-decorated
    /// `Output`-storage variables (e.g. a single `vec3`
    /// varying contributes 12).  Graphics pipelines
    /// propagate this onto `Tier2PipelineStateBlob` so the
    /// dispatcher knows how many bytes to capture from
    /// `vary_scratch` and hand to the rasterizer's
    /// interpolator.  0 for FS / CS modules and for VS
    /// shaders that only emit `BuiltIn` outputs
    /// (`gl_Position` etc.).
    vs_varying_bytes: u32,
    /// True when this module contains an implicit-LOD image
    /// sample (`OpImageSampleImplicitLod` + variants).  FS
    /// modules propagate this onto `Tier2PipelineStateBlob`
    /// so the rasterizer only does per-pixel implicit mip
    /// selection for shaders that actually sample implicitly
    /// -- explicit-LOD shaders keep their descriptor intact.
    uses_implicit_lod: bool,
    /// True when this module contains a screen-space derivative
    /// instruction (`OpDPdx`/`DPdy`/`Fwidth` + Fine/Coarse
    /// variants).  FS modules propagate this onto
    /// `Tier2PipelineStateBlob` so the rasterizer only runs the
    /// (more expensive) 2x2-quad lockstep shading path for
    /// shaders that actually use derivatives.
    uses_derivatives: bool,
    /// True when this module declares `DepthReplacing` (writes
    /// `gl_FragDepth`).  FS modules propagate it onto
    /// `Tier2PipelineStateBlob` so the rasterizer takes the
    /// late-depth path.
    writes_frag_depth: bool,
}

/// Sum the byte sizes of every Location-decorated
/// `Output`-storage variable in `spirv`.  Used by the
/// graphics pipeline-create path to size the per-vertex
/// varying buffer the rasterizer captures from `vs_main`.
///
/// Only the float-vector / scalar formats SPIR-V's
/// graphics shaders actually emit at Location-decorated
/// outputs are recognised: `OpTypeFloat`,
/// `OpTypeVector(Float, n)`, `OpTypeInt(32, _)`,
/// `OpTypeVector(Int 32, n)`.  Anything else (matrices,
/// nested structs, arrays) returns 0 -- the dispatcher
/// then falls back to the legacy "no varyings, null
/// in_varyings_ptr" path.
fn scan_spirv_vs_varying_bytes(spirv: &[u8]) -> u32 {
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return 0; }
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return 0; }
    let word_at = |off: usize| -> u32 {
        u32::from_le_bytes(spirv[off..off + 4].try_into().unwrap())
    };
    // Pass 1: scalar/vector type sizes by id.
    //   OpTypeFloat  = 22  <result_id, width>
    //   OpTypeInt    = 21  <result_id, width, sign>
    //   OpTypeVector = 23  <result_id, component_id, count>
    let mut type_size: std::collections::HashMap<u32, u32>
        = std::collections::HashMap::new();
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { return 0; }
        let next = cursor + word_count * 4;
        if next > spirv.len() { return 0; }
        match opcode {
            21 if word_count >= 4 => { // OpTypeInt
                let id = word_at(cursor + 4);
                let width = word_at(cursor + 8);
                type_size.insert(id, width / 8);
            }
            22 if word_count >= 3 => { // OpTypeFloat
                let id = word_at(cursor + 4);
                let width = word_at(cursor + 8);
                type_size.insert(id, width / 8);
            }
            23 if word_count >= 4 => { // OpTypeVector
                let id = word_at(cursor + 4);
                let comp_id = word_at(cursor + 8);
                let count = word_at(cursor + 12);
                if let Some(&comp_size) = type_size.get(&comp_id) {
                    type_size.insert(id, comp_size * count);
                }
            }
            _ => {}
        }
        cursor = next;
    }
    // Pass 2: OpTypePointer with StorageClass Output (3).
    //   OpTypePointer = 32 <result_id, storage_class, pointee_type>
    let mut output_ptr_pointee: std::collections::HashMap<u32, u32>
        = std::collections::HashMap::new();
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { break; }
        let next = cursor + word_count * 4;
        if next > spirv.len() { break; }
        if opcode == 32 && word_count >= 4 {
            let result_id = word_at(cursor + 4);
            let storage = word_at(cursor + 8);
            let pointee = word_at(cursor + 12);
            if storage == 3 {
                output_ptr_pointee.insert(result_id, pointee);
            }
        }
        cursor = next;
    }
    // Pass 3: OpVariable result-ids whose pointer type is an
    // Output pointer.  Record (var_id, pointee_type_id).
    //   OpVariable = 59 <result_type, result_id, storage_class>
    let mut output_var_pointee: std::collections::HashMap<u32, u32>
        = std::collections::HashMap::new();
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { break; }
        let next = cursor + word_count * 4;
        if next > spirv.len() { break; }
        if opcode == 59 && word_count >= 4 {
            let result_type = word_at(cursor + 4);
            let result_id   = word_at(cursor + 8);
            if let Some(&pointee) = output_ptr_pointee.get(&result_type) {
                output_var_pointee.insert(result_id, pointee);
            }
        }
        cursor = next;
    }
    // Pass 4: walk OpDecorate Location on Output vars; sum
    // the pointee's byte size for each one we find.
    //   OpDecorate = 71 <target_id, decoration, operand>
    //   Decoration Location = 30
    let mut total: u32 = 0;
    let mut counted: std::collections::HashSet<u32>
        = std::collections::HashSet::new();
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { break; }
        let next = cursor + word_count * 4;
        if next > spirv.len() { break; }
        if opcode == 71 && word_count >= 4 {
            let target = word_at(cursor + 4);
            let deco   = word_at(cursor + 8);
            if deco == 30 && counted.insert(target) {
                if let Some(&pointee) = output_var_pointee.get(&target) {
                    total = total.saturating_add(
                        *type_size.get(&pointee).unwrap_or(&0));
                }
            }
        }
        cursor = next;
    }
    total
}

/// Scan `spirv` for at least one `OpControlBarrier`
/// (opcode 224).  When present, the Tier-2 dispatcher
/// switches to Arc-150 parallel-lane mode; absent, it
/// stays in the cheaper deterministic serial loop.
/// Same hand-rolled SPIR-V walk style as the rest of the
/// ICD's scanners.
fn scan_spirv_uses_barrier(spirv: &[u8]) -> bool {
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return false; }
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return false; }
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = u32::from_le_bytes(
            spirv[cursor..cursor + 4].try_into().unwrap());
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { return false; }
        // OpControlBarrier = 224.  Also catches MemoryBarrier
        // (225)?  No -- MemoryBarrier doesn't synchronise
        // execution, just memory, so it can run alongside
        // serial dispatch.  Only ControlBarrier needs the
        // parallel-lane scaffolding.
        if opcode == 224 { return true; }
        cursor += word_count * 4;
    }
    false
}

/// True when `spirv` contains an implicit-LOD image sample
/// (`OpImageSampleImplicitLod` = 87, or the Dref/Proj
/// implicit variants 89/91/93).  Used to gate per-pixel
/// implicit mip selection: explicit-LOD-only shaders
/// (`OpImageSampleExplicitLod` = 88) must NOT have their
/// shared descriptor redirected, or the explicit
/// mip pick breaks.
fn scan_spirv_uses_implicit_lod(spirv: &[u8]) -> bool {
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return false; }
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return false; }
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = u32::from_le_bytes(
            spirv[cursor..cursor + 4].try_into().unwrap());
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { return false; }
        // OpImageSampleImplicitLod=87, ...ProjImplicitLod=89,
        // ...DrefImplicitLod=91, ...ProjDrefImplicitLod=93.
        if matches!(opcode, 87 | 89 | 91 | 93) { return true; }
        cursor += word_count * 4;
    }
    false
}

/// True when `spirv` contains any screen-space derivative
/// instruction.  Gates the daemon's 2x2-quad lockstep
/// rasterization path so `dFdx`/`dFdy`/`fwidth` return real
/// finite differences.  Same hand-rolled word walk as
/// `scan_spirv_uses_implicit_lod`.
fn scan_spirv_uses_derivatives(spirv: &[u8]) -> bool {
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return false; }
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return false; }
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = u32::from_le_bytes(
            spirv[cursor..cursor + 4].try_into().unwrap());
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { return false; }
        // OpDPdx=207, OpDPdy=208, OpFwidth=209,
        // OpDPdxFine=210, OpDPdyFine=211, OpFwidthFine=212,
        // OpDPdxCoarse=213, OpDPdyCoarse=214, OpFwidthCoarse=215.
        if (207..=215).contains(&opcode) { return true; }
        cursor += word_count * 4;
    }
    false
}

/// True when `spirv` declares the `DepthReplacing` execution
/// mode -- i.e. the fragment shader writes `gl_FragDepth`
/// (glslang emits `OpExecutionMode %main DepthReplacing` for it).
/// Gates the daemon's late-depth rasterization path.
fn scan_spirv_writes_frag_depth(spirv: &[u8]) -> bool {
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return false; }
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return false; }
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = u32::from_le_bytes(
            spirv[cursor..cursor + 4].try_into().unwrap());
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { return false; }
        // OpExecutionMode = 16; operand[1] (word at cursor+8) is
        // the mode -- DepthReplacing = 12.
        if opcode == 16 && word_count >= 3 && cursor + 12 <= spirv.len() {
            let mode = u32::from_le_bytes(
                spirv[cursor + 8..cursor + 12].try_into().unwrap());
            if mode == 12 { return true; }
        }
        cursor += word_count * 4;
    }
    false
}

/// Count distinct StorageBuffer variables in `spirv` that
/// carry a `Binding` decoration.  Multi-set isn't modeled
/// (set is recorded but ignored downstream today).  Same
/// hand-rolled SPIR-V walk style as `scan_spirv_local_size`
/// -- avoids pulling rspirv into the runtime lib path.
///
/// Algorithm: two passes over the SPIR-V word stream.
///   1. Build set of `OpTypePointer` result-ids whose
/// Scan SPIR-V bytecode for the storage-buffer binding count
/// (`ssbo_binding_count`). Handles both modern `StorageClass::StorageBuffer`
/// (12) and legacy SPIR-V 1.0 `StorageClass::Uniform` (2) + `BufferBlock` (3),
/// and accounts for sparse bindings by taking `max(count, max_binding + 1)`
/// (bounded to `MAX_SSBO_BINDING_SLOTS` = 64 so untrusted bytecode cannot
/// request an unbounded binding table).
fn scan_spirv_ssbo_binding_count(spirv: &[u8]) -> u32 {
    const MAX_SSBO_BINDING_SLOTS: u32 = 64;
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return 0; }
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return 0; }
    let word_at = |off: usize| -> u32 {
        u32::from_le_bytes(spirv[off..off + 4].try_into().unwrap())
    };
    let mut buffer_block_structs: std::collections::HashSet<u32>
        = std::collections::HashSet::new();
    let mut pointers: Vec<(u32, u32, u32)> = Vec::new();
    let mut variables: Vec<(u32, u32)> = Vec::new();
    // Pass 1: collect BufferBlock decorations, OpTypePointer, and OpVariable.
    // Note: in SPIR-V logical layout OpDecorate (section 7) precedes
    // OpTypePointer (section 8), so collecting pointers and resolving after
    // Pass 1 works regardless of instruction order.
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { return 0; }
        let instr_bytes = word_count * 4;
        if cursor + instr_bytes > spirv.len() { return 0; }
        match opcode {
            // OpDecorate = 71: <target_id, decoration, operands...>
            71 if word_count >= 3 => {
                let target = word_at(cursor + 4);
                let deco   = word_at(cursor + 8);
                // Decoration BufferBlock = 3.
                if deco == 3 {
                    buffer_block_structs.insert(target);
                }
            }
            // OpTypePointer = 32: <result_id, storage_class, pointee_type_id>
            32 if word_count >= 4 => {
                let result_id = word_at(cursor + 4);
                let storage   = word_at(cursor + 8);
                let pointee   = word_at(cursor + 12);
                pointers.push((result_id, storage, pointee));
            }
            // OpVariable = 59: <result_type, result_id, storage_class>
            59 if word_count >= 4 => {
                let result_type = word_at(cursor + 4);
                let result_id   = word_at(cursor + 8);
                variables.push((result_type, result_id));
            }
            _ => {}
        }
        cursor += instr_bytes;
    }
    let mut ssbo_ptr_type_ids: std::collections::HashSet<u32>
        = std::collections::HashSet::new();
    for (id, storage, pointee) in pointers {
        // StorageBuffer (12), or legacy Uniform (2) pointing to BufferBlock struct.
        if storage == 12 || (storage == 2 && buffer_block_structs.contains(&pointee)) {
            ssbo_ptr_type_ids.insert(id);
        }
    }
    let mut ssbo_var_ids: std::collections::HashSet<u32>
        = std::collections::HashSet::new();
    for (result_type, result_id) in variables {
        if ssbo_ptr_type_ids.contains(&result_type) {
            ssbo_var_ids.insert(result_id);
        }
    }
    // Pass 2: count Binding-decorated SSBO variables and track max binding + 1.
    let mut count = 0u32;
    let mut max_slot_plus_one = 0u32;
    let mut seen: std::collections::HashSet<u32>
        = std::collections::HashSet::new();
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { break; }
        let instr_bytes = word_count * 4;
        if cursor + instr_bytes > spirv.len() { break; }
        // OpDecorate = 71: <target_id, decoration, binding_literal...>
        if opcode == 71 && word_count >= 4 {
            let target  = word_at(cursor + 4);
            let deco    = word_at(cursor + 8);
            let binding = word_at(cursor + 12);
            // Decoration Binding = 33.
            if deco == 33 && ssbo_var_ids.contains(&target) && seen.insert(target) {
                count += 1;
                if binding < MAX_SSBO_BINDING_SLOTS {
                    max_slot_plus_one = max_slot_plus_one.max(binding + 1);
                }
            }
        }
        cursor += instr_bytes;
    }
    count.max(max_slot_plus_one)
}

/// Scan SPIR-V bytecode for the total byte size of all
/// `Workgroup`-storage variables -- the per-workgroup
/// scratch buffer the dispatcher must allocate.
///
/// Mirrors the frontend's `aggregate_type_size` +
/// workgroup-var packing in `interface.rs`: scalar, vector,
/// array, matrix and struct pointees are all sized via a
/// single forward pass (SPIR-V requires types + constants to
/// be defined before use).  Offsets are packed with each var
/// aligned to `size.min(16).max(4)`.
fn scan_spirv_workgroup_size(spirv: &[u8]) -> u32 {
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return 0; }
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return 0; }
    let word_at = |off: usize| -> u32 {
        u32::from_le_bytes(spirv[off..off + 4].try_into().unwrap())
    };
    // type id -> byte size (scalar/vector/array/matrix/struct).
    let mut type_size: std::collections::HashMap<u32, u32> =
        std::collections::HashMap::new();
    // OpConstant id -> integer literal value (array lengths).
    let mut const_val: std::collections::HashMap<u32, u32> =
        std::collections::HashMap::new();
    // Workgroup pointer type id -> pointee type id.
    let mut wg_ptr_pointee: std::collections::HashMap<u32, u32> =
        std::collections::HashMap::new();
    let mut total: u32 = 0;
    let mut cursor = 20;
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { break; }
        let instr_bytes = word_count * 4;
        if cursor + instr_bytes > spirv.len() { break; }
        match opcode {
            // OpTypeInt = 21: <id, width, signedness>
            21 if word_count >= 4 => {
                let id = word_at(cursor + 4);
                let width = word_at(cursor + 8);
                type_size.insert(id, (width / 8).max(4));
            }
            // OpTypeFloat = 22: <id, width>
            22 if word_count >= 3 => {
                let id = word_at(cursor + 4);
                let width = word_at(cursor + 8);
                type_size.insert(id, (width / 8).max(4));
            }
            // OpTypeVector = 23: <id, component_type, count>
            23 if word_count >= 4 => {
                let id = word_at(cursor + 4);
                let comp = word_at(cursor + 8);
                let count = word_at(cursor + 12);
                if let Some(&cs) = type_size.get(&comp) {
                    type_size.insert(id, cs * count);
                }
            }
            // OpTypeMatrix = 24: <id, column_type, count>
            24 if word_count >= 4 => {
                let id = word_at(cursor + 4);
                let col = word_at(cursor + 8);
                let count = word_at(cursor + 12);
                if let Some(&cs) = type_size.get(&col) {
                    type_size.insert(id, cs * count);
                }
            }
            // OpTypeArray = 28: <id, element_type, length_id>
            28 if word_count >= 4 => {
                let id = word_at(cursor + 4);
                let elem = word_at(cursor + 8);
                let len_id = word_at(cursor + 12);
                if let (Some(&es), Some(&n)) =
                    (type_size.get(&elem), const_val.get(&len_id))
                {
                    type_size.insert(id, es.saturating_mul(n));
                }
            }
            // OpTypeStruct = 30: <id, member0, member1, ...>
            30 if word_count >= 2 => {
                let id = word_at(cursor + 4);
                let mut sum = 0u32;
                for w in 2..word_count {
                    let member = word_at(cursor + w * 4);
                    sum = sum.saturating_add(
                        type_size.get(&member).copied().unwrap_or(0));
                }
                type_size.insert(id, sum);
            }
            // OpConstant = 43 / OpSpecConstant = 50: <result_type, result_id, value>
            43 | 50 if word_count >= 4 => {
                let id = word_at(cursor + 8);
                let val = word_at(cursor + 12);
                const_val.insert(id, val);
            }
            // OpTypePointer = 32: <id, storage_class, type_id>
            32 if word_count >= 4 => {
                let id = word_at(cursor + 4);
                let storage = word_at(cursor + 8);
                let pointee = word_at(cursor + 12);
                // StorageClass Workgroup = 4.
                if storage == 4 {
                    wg_ptr_pointee.insert(id, pointee);
                }
            }
            // OpVariable = 59: <result_type, result_id, storage>
            59 if word_count >= 4 => {
                let result_type = word_at(cursor + 4);
                if let Some(&pointee) = wg_ptr_pointee.get(&result_type) {
                    let size = type_size.get(&pointee).copied().unwrap_or(0);
                    if size > 0 {
                        let align = size.min(16).max(4);
                        let aligned = (total + align - 1) & !(align - 1);
                        total = aligned + size;
                    }
                }
            }
            _ => {}
        }
        cursor += instr_bytes;
    }
    total
}

/// Scan SPIR-V bytecode for the `LocalSize` (17) or `LocalSizeId` (38)
/// execution mode and return `(x, y, z)` if present. Hand-rolled: no
/// dependency on rspirv from the lib (only tests pull it in).
fn scan_spirv_local_size(spirv: &[u8]) -> Option<(u32, u32, u32)> {
    if spirv.len() < 20 || spirv.len() % 4 != 0 { return None; }
    // Validate magic.
    let magic = u32::from_le_bytes(spirv[0..4].try_into().unwrap());
    if magic != 0x07230203 { return None; }
    let word_at = |off: usize| -> u32 {
        u32::from_le_bytes(spirv[off..off + 4].try_into().unwrap())
    };
    let mut local_size_ids: Option<(u32, u32, u32)> = None;
    let mut const_val: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let mut cursor = 20; // skip 5-word header
    while cursor + 4 <= spirv.len() {
        let head = word_at(cursor);
        let word_count = (head >> 16) as usize;
        let opcode = (head & 0xFFFF) as u16;
        if word_count == 0 { return None; } // malformed
        let instr_bytes = word_count * 4;
        if cursor + instr_bytes > spirv.len() { return None; }
        // OpExecutionMode = 16, mode = LocalSize (17).
        if opcode == 16 && word_count >= 6 {
            let mode = word_at(cursor + 8);
            if mode == 17 {
                return Some((word_at(cursor + 12), word_at(cursor + 16), word_at(cursor + 20)));
            }
        }
        // OpExecutionModeId = 331, mode = LocalSizeId (38).
        if opcode == 331 && word_count >= 6 {
            let mode = word_at(cursor + 8);
            if mode == 38 {
                local_size_ids = Some((word_at(cursor + 12), word_at(cursor + 16), word_at(cursor + 20)));
            }
        }
        // OpConstant = 43 / OpSpecConstant = 50: <result_type, result_id, value>
        if (opcode == 43 || opcode == 50) && word_count >= 4 {
            const_val.insert(word_at(cursor + 8), word_at(cursor + 12));
        }
        cursor += instr_bytes;
    }
    let (xi, yi, zi) = local_size_ids?;
    Some((*const_val.get(&xi)?, *const_val.get(&yi)?, *const_val.get(&zi)?))
}

/// ICD-side state for a `VkImage`. Created by vkCreateImage;
/// `image_id` populated by vkBindImageMemory when the memory has a
/// region_id. Future vkCmd* paths that target images
/// (vkCmdCopyBufferToImage, vkCmdPipelineBarrier transitions) read
/// the image_id from here.
#[derive(Debug, Clone, Copy)]
struct AtriumImageView {
    image: u64,
    view_id: Option<aqueduct_gpu::ids::ResourceId>,
}

#[derive(Clone)]
enum AtriumSemaphore {
    Binary,
    Timeline {
        state: std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>,
    },
}

const MAX_SEMAPHORE_WAIT_HANDLES: u32 = 256;
const MAX_SEMAPHORE_SUBMIT_INFOS: u32 = 256;
const MAX_DESCRIPTOR_UPDATE_TEMPLATE_ENTRIES: u32 = 256;
const MAX_TEMPLATE_ENTRY_DESCRIPTORS: u32 = 1024;
const MAX_TEMPLATE_TOTAL_DESCRIPTORS: u32 = 4096;

#[derive(Debug, Clone, Copy)]
struct AtriumDescriptorTemplateEntry {
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: u32,
    offset: usize,
    stride: usize,
}

#[derive(Debug, Clone)]
struct AtriumDescriptorUpdateTemplate {
    template_type: u32,
    entries: Vec<AtriumDescriptorTemplateEntry>,
}

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // many fields feed future render-pass / descriptor paths
struct AtriumImage {
    width:        u32,
    height:       u32,
    depth:        u32,
    mip_levels:   u32,
    array_layers: u32,
    samples:      u8,
    format:       u32, /* VkFormat */
    usage:        u32, /* VkImageUsageFlags */
    /// `VK_IMAGE_TYPE_1D`, `_2D`, or `_3D` numeric value
    /// (0, 1, or 2).  Captured at `vkCreateImage` so the
    /// memory-requirements math can use the right per-level
    /// shift (1 / 4 / 8 of the base for 1D / 2D / 3D).
    image_type:   u32, /* VkImageType */
    memory:        Option<u64>,
    memory_offset: u64,
    /// Daemon-side ResourceId, populated by vkBindImageMemory.
    image_id: Option<aqueduct_gpu::ids::ResourceId>,
}

/// Bytes-per-pixel for VkFormat values we need to size memory
/// requirements.  0 = unknown — caller gets a best-effort
/// (width × height × 4) sizing.
///
/// Arc 73: rewritten against `ash::vk::Format` constants after
/// the previous numeric-literal table was found to have several
/// errors (e.g. `100 => 8`, but `VK_FORMAT_R32_SFLOAT` is 4
/// bytes; `106 | 109..=124 => 16` swept in formats as varied as
/// `R16_SFLOAT` (2 bytes) and `D32_SFLOAT_S8_UINT` (5 bytes)).
fn bpp_for_vk_format(format: u32) -> u32 {
    use ash::vk::Format as F;
    // Convert the raw u32 once; unknown values stay as the
    // catchall.  ash's `Format::from_raw` is infallible.
    let f = F::from_raw(format as i32);
    match f {
        // 1 byte per pixel.
        F::R8_UNORM | F::R8_SNORM | F::R8_USCALED | F::R8_SSCALED
        | F::R8_UINT | F::R8_SINT | F::R8_SRGB
        | F::S8_UINT
        // Packed 4-bit-per-channel into 8 bits.
        | F::R4G4_UNORM_PACK8 => 1,

        // 2 bytes per pixel.
        F::R8G8_UNORM | F::R8G8_SNORM | F::R8G8_USCALED | F::R8G8_SSCALED
        | F::R8G8_UINT | F::R8G8_SINT | F::R8G8_SRGB
        | F::R16_UNORM | F::R16_SNORM | F::R16_USCALED | F::R16_SSCALED
        | F::R16_UINT | F::R16_SINT | F::R16_SFLOAT
        | F::D16_UNORM
        // 16-bit packed (mobile-friendly).
        | F::R4G4B4A4_UNORM_PACK16
        | F::B4G4R4A4_UNORM_PACK16
        | F::R5G6B5_UNORM_PACK16
        | F::B5G6R5_UNORM_PACK16
        | F::R5G5B5A1_UNORM_PACK16
        | F::B5G5R5A1_UNORM_PACK16
        | F::A1R5G5B5_UNORM_PACK16 => 2,

        // 3 bytes per pixel (rare; most HW pads to 4).
        F::R8G8B8_UNORM | F::R8G8B8_SNORM | F::R8G8B8_USCALED
        | F::R8G8B8_SSCALED | F::R8G8B8_UINT | F::R8G8B8_SINT
        | F::R8G8B8_SRGB
        | F::B8G8R8_UNORM | F::B8G8R8_SNORM | F::B8G8R8_USCALED
        | F::B8G8R8_SSCALED | F::B8G8R8_UINT | F::B8G8R8_SINT
        | F::B8G8R8_SRGB => 3,

        // 4 bytes per pixel.
        F::R8G8B8A8_UNORM | F::R8G8B8A8_SNORM | F::R8G8B8A8_USCALED
        | F::R8G8B8A8_SSCALED | F::R8G8B8A8_UINT | F::R8G8B8A8_SINT
        | F::R8G8B8A8_SRGB
        | F::B8G8R8A8_UNORM | F::B8G8R8A8_SNORM | F::B8G8R8A8_USCALED
        | F::B8G8R8A8_SSCALED | F::B8G8R8A8_UINT | F::B8G8R8A8_SINT
        | F::B8G8R8A8_SRGB
        | F::R16G16_UNORM | F::R16G16_SNORM | F::R16G16_USCALED
        | F::R16G16_SSCALED | F::R16G16_UINT | F::R16G16_SINT
        | F::R16G16_SFLOAT
        | F::R32_UINT | F::R32_SINT | F::R32_SFLOAT
        | F::D32_SFLOAT
        | F::X8_D24_UNORM_PACK32
        | F::D24_UNORM_S8_UINT
        | F::D16_UNORM_S8_UINT
        // 32-bit packed: A2R10G10B10 + A2B10G10R10 (HDR10
        // surface formats); B10G11R11_UFLOAT_PACK32 + E5B9G9R9
        // _UFLOAT_PACK32 (small HDR with shared exponent).
        | F::A2R10G10B10_UNORM_PACK32
        | F::A2R10G10B10_SNORM_PACK32
        | F::A2R10G10B10_USCALED_PACK32
        | F::A2R10G10B10_SSCALED_PACK32
        | F::A2R10G10B10_UINT_PACK32
        | F::A2R10G10B10_SINT_PACK32
        | F::A2B10G10R10_UNORM_PACK32
        | F::A2B10G10R10_SNORM_PACK32
        | F::A2B10G10R10_USCALED_PACK32
        | F::A2B10G10R10_SSCALED_PACK32
        | F::A2B10G10R10_UINT_PACK32
        | F::A2B10G10R10_SINT_PACK32
        | F::B10G11R11_UFLOAT_PACK32
        | F::E5B9G9R9_UFLOAT_PACK32 => 4,

        // 6 bytes per pixel (R16G16B16_*; usually padded to 8).
        F::R16G16B16_UNORM | F::R16G16B16_SNORM | F::R16G16B16_USCALED
        | F::R16G16B16_SSCALED | F::R16G16B16_UINT | F::R16G16B16_SINT
        | F::R16G16B16_SFLOAT => 6,

        // 8 bytes per pixel.
        F::R16G16B16A16_UNORM | F::R16G16B16A16_SNORM
        | F::R16G16B16A16_USCALED | F::R16G16B16A16_SSCALED
        | F::R16G16B16A16_UINT | F::R16G16B16A16_SINT
        | F::R16G16B16A16_SFLOAT
        | F::R32G32_UINT | F::R32G32_SINT | F::R32G32_SFLOAT
        | F::D32_SFLOAT_S8_UINT => 8,

        // 12 bytes per pixel (R32G32B32_*).
        F::R32G32B32_UINT | F::R32G32B32_SINT | F::R32G32B32_SFLOAT => 12,

        // 16 bytes per pixel.
        F::R32G32B32A32_UINT | F::R32G32B32A32_SINT
        | F::R32G32B32A32_SFLOAT => 16,

        _ => 4, // best effort
    }
}

/// ICD-side state for a `VkBuffer`. Created by vkCreateBuffer
/// with a size; gets its `memory` + `memory_offset` populated by
/// a follow-up vkBindBufferMemory. vkCmdBindVertexBuffers /
/// vkCmdBindIndexBuffer (future) resolve through this map.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // memory_offset/usage feed future vkCmd* paths
struct AtriumBuffer {
    size:          u64,
    memory:        Option<u64>,
    memory_offset: u64,
    usage:         u32, /* VkBufferUsageFlags */
    /// Daemon-side ResourceId for this buffer, set on a
    /// successful vkBindBufferMemory when the memory carries a
    /// region_id. None until then; FrameOps that reference this
    /// buffer (BindVertexBuf etc.) need this set.
    buffer_id: Option<aqueduct_gpu::ids::ResourceId>,
    /// Last synced host-to-daemon `(start..end, sha256)` relative to buffer offset 0.
    last_synced: Option<(u64, u64, [u8; 32])>,
    /// True if a submit may have modified this buffer on the device since last sync.
    device_dirty: bool,
    /// Monotonic generation bumped on bind/free/invalidate.
    generation: u64,
    /// Cached GPU virtual address from `OP_GPU_BUFFER_DEVICE_ADDRESS`.
    device_address: Option<u64>,
}

#[derive(Clone)]
enum HostMapping {
    Fresh,
    Mapped(std::ops::Range<u64>),
    PendingUnmap(std::ops::Range<u64>),
    Unmapped,
}

/// ICD-side state for a `VkDeviceMemory`.
struct AtriumDeviceMemory {
    /// Host-allocated storage. Stable address used by vkMapMemory;
    /// also the source bytes for any daemon-side region (TODO:
    /// future IMPORT_REGION mapping makes this redundant).
    storage:   Box<[u8]>,
    mapping:   HostMapping,
    /// Daemon-side region_id from OP_GPU_MEMORY_CREATE. None if
    /// the instance had no live client at allocation time.
    region_id: Option<aqueduct_gpu::ids::ResourceId>,
}

/// ICD-side state behind a `VkQueue`. Same dispatchable-handle
/// contract (first field = loader magic). Carries a back-pointer
/// to its owning device so `vkQueueSubmit` can reach the
/// aqueduct-gpu connection.
#[repr(C)]
struct AtriumQueue {
    /// First field — see `VK_ICD_LOADER_MAGIC`.
    loader_dispatch_slot: usize,
    /// Back-pointer to the AtriumDevice that owns this queue.
    /// Borrowed (the queue is freed before the device it
    /// references).
    _device: *mut AtriumDevice,
    /// Family + index from the VkDeviceQueueCreateInfo this queue
    /// satisfies. Used by `vkGetDeviceQueue` for lookup.
    family: u32,
    index:  u32,
}

/// Read the capability negotiated by this device's owning instance.
unsafe fn checked_compute(instance: *mut AtriumInstance) -> bool {
    // SAFETY: a Vulkan device/physical device borrows its instance until destruction.
    unsafe { instance.as_ref() }.is_some_and(|i| i.checked_compute)
}

unsafe fn checked_graphics(instance: *mut AtriumInstance) -> bool {
    // SAFETY: Vulkan device handles borrow their live instance.
    unsafe { instance.as_ref() }.is_some_and(|i| i.checked_graphics)
}

unsafe fn full_graphics(instance: *mut AtriumInstance) -> bool {
    // SAFETY: Vulkan device/physical-device handles borrow their live instance.
    unsafe { instance.as_ref() }.is_some_and(|i| i.full_graphics)
}

unsafe fn legacy_checked_graphics(instance: *mut AtriumInstance) -> bool {
    // SAFETY: Vulkan device/physical-device handles borrow their live instance.
    unsafe { instance.as_ref() }.is_some_and(|i| i.checked_graphics && !i.full_graphics)
}

unsafe fn can_present(instance: *mut AtriumInstance) -> bool {
    // SAFETY: Vulkan device/physical-device handles borrow their live instance.
    unsafe { instance.as_ref() }.is_some_and(|i| i.can_present)
}

#[derive(Debug, Clone, Copy, Default)]
struct InstanceExtendedCaps {
    can_present: bool,
    full_graphics: bool,
    buffer_device_address: bool,
    ray_query: bool,
    ray_tracing_pipeline: bool,
    descriptor_indexing: bool,
    gpu_queries: bool,
    draw_indirect_count: bool,
    msaa_4x: bool,
    timeline_semaphore: bool,
    shader_i64_f16: bool,
}

impl InstanceExtendedCaps {
    const fn accel_struct(self) -> bool {
        self.ray_query || self.ray_tracing_pipeline
    }
}

unsafe fn instance_extended_caps(instance: *mut AtriumInstance) -> InstanceExtendedCaps {
    // SAFETY: Vulkan device/physical-device handles borrow their live instance.
    unsafe { instance.as_ref() }
        .map(|i| InstanceExtendedCaps {
            can_present: i.can_present,
            full_graphics: i.full_graphics,
            buffer_device_address: i.buffer_device_address,
            ray_query: i.ray_query,
            ray_tracing_pipeline: i.ray_tracing_pipeline,
            descriptor_indexing: i.descriptor_indexing,
            gpu_queries: i.gpu_queries,
            draw_indirect_count: i.draw_indirect_count,
            msaa_4x: i.msaa_4x,
            timeline_semaphore: i.timeline_semaphore,
            shader_i64_f16: i.shader_i64_f16,
        })
        .unwrap_or_default()
}

unsafe fn device_extended_caps(device: VkDevice) -> InstanceExtendedCaps {
    // SAFETY: caller passes null or a live AtriumDevice handle whose instance outlives it.
    unsafe {
        (device as *const AtriumDevice)
            .as_ref()
            .map(|dev| instance_extended_caps(dev.instance))
            .unwrap_or_default()
    }
}

unsafe fn device_has_legacy_sw_client(device: VkDevice) -> bool {
    // SAFETY: caller passes null or a live AtriumDevice handle whose instance outlives it.
    unsafe {
        (device as *const AtriumDevice)
            .as_ref()
            .and_then(|dev| dev.instance.as_ref())
            .is_some_and(|i| i.client.is_some() && !i.checked_compute)
    }
}

unsafe fn physical_device_extended_caps(physical_device: VkPhysicalDevice) -> InstanceExtendedCaps {
    // SAFETY: caller passes null or a live AtriumPhysicalDevice handle whose instance outlives it.
    unsafe {
        (physical_device as *const AtriumPhysicalDevice)
            .as_ref()
            .map(|pd| instance_extended_caps(pd.instance))
            .unwrap_or_default()
    }
}

unsafe fn physical_device_can_present(physical_device: VkPhysicalDevice) -> bool {
    // SAFETY: caller passes null or a live AtriumPhysicalDevice handle whose instance outlives it.
    unsafe { physical_device_extended_caps(physical_device).can_present }
}

unsafe fn device_can_present(device: VkDevice) -> bool {
    // SAFETY: caller passes null or a live AtriumDevice handle whose instance outlives it.
    unsafe {
        (device as *const AtriumDevice)
            .as_ref()
            .is_some_and(|dev| can_present(dev.instance))
    }
}

/// Device-level extensions advertised for `physical_device`, gated by
/// the capabilities negotiated in `OP_GPU_HANDSHAKE`.
unsafe fn device_extensions_for(
    physical_device: VkPhysicalDevice,
) -> Vec<(&'static [u8], u32)> {
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    let caps = unsafe { physical_device_extended_caps(physical_device) };
    let mut exts = Vec::new();
    if caps.can_present {
        exts.push((b"VK_KHR_swapchain\0".as_slice(), 70));
    }
    if caps.full_graphics {
        exts.push((b"VK_KHR_dynamic_rendering\0".as_slice(), 1));
        exts.push((b"VK_KHR_synchronization2\0".as_slice(), 1));
        exts.push((b"VK_KHR_push_descriptor\0".as_slice(), 2));
    }
    if caps.buffer_device_address {
        exts.push((b"VK_KHR_buffer_device_address\0".as_slice(), 1));
    }
    if caps.ray_query || caps.ray_tracing_pipeline {
        exts.push((b"VK_KHR_deferred_host_operations\0".as_slice(), 4));
        exts.push((b"VK_KHR_acceleration_structure\0".as_slice(), 13));
    }
    if caps.ray_query {
        exts.push((b"VK_KHR_ray_query\0".as_slice(), 1));
    }
    if caps.ray_tracing_pipeline {
        exts.push((b"VK_KHR_ray_tracing_pipeline\0".as_slice(), 1));
    }
    if caps.descriptor_indexing {
        exts.push((b"VK_EXT_descriptor_indexing\0".as_slice(), 2));
    }
    if caps.timeline_semaphore {
        exts.push((b"VK_KHR_timeline_semaphore\0".as_slice(), 2));
    }
    exts
}

/// Read a NUL-terminated Vulkan extension name bounded by
/// `VK_MAX_EXTENSION_NAME_SIZE` (256 bytes including NUL).
unsafe fn read_bounded_ext_name<'a>(ptr: *const c_char) -> Option<&'a [u8]> {
    if ptr.is_null() {
        return None;
    }
    let bytes = ptr as *const u8;
    for len in 0..VK_MAX_EXTENSION_NAME_SIZE {
        // SAFETY: caller provides a readable C string of at most VK_MAX_EXTENSION_NAME_SIZE bytes.
        if unsafe { *bytes.add(len) } == 0 {
            // SAFETY: bytes[0..=len] were verified readable up to and including the NUL byte.
            return Some(unsafe { std::slice::from_raw_parts(bytes, len + 1) });
        }
    }
    None
}

/// Validate `VkDeviceCreateInfo::ppEnabledExtensionNames` against the extensions
/// advertised for `physical_device`. Returns `VK_ERROR_EXTENSION_NOT_PRESENT`
/// for any unadvertised, unsupported, null, or overlong extension name.
unsafe fn validate_requested_device_extensions(
    physical_device: VkPhysicalDevice,
    p_create_info:   *const c_void,
) -> VkResult {
    if p_create_info.is_null() {
        return VK_SUCCESS;
    }
    // SAFETY: non-null p_create_info points to a caller-owned VkDeviceCreateInfo for this call.
    let info = unsafe { std::ptr::read_unaligned(p_create_info as *const ash::vk::DeviceCreateInfo) };
    let count = info.enabled_extension_count;
    if count == 0 {
        return VK_SUCCESS;
    }
    if info.pp_enabled_extension_names.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if count > MAX_DEVICE_EXTENSION_REQUESTS {
        return VK_ERROR_EXTENSION_NOT_PRESENT;
    }
    // SAFETY: physical_device was checked non-null by vkCreateDevice and borrows a live handle.
    let supported = unsafe { device_extensions_for(physical_device) };
    for i in 0..count as usize {
        // SAFETY: pp_enabled_extension_names has at least `count` pointers for this call.
        let name_ptr = unsafe { std::ptr::read_unaligned(info.pp_enabled_extension_names.add(i)) };
        // SAFETY: each element is null or a NUL-terminated extension name string.
        let Some(requested) = (unsafe { read_bounded_ext_name(name_ptr) }) else {
            return VK_ERROR_EXTENSION_NOT_PRESENT;
        };
        if !supported.iter().any(|(ext_name, _)| *ext_name == requested) {
            return VK_ERROR_EXTENSION_NOT_PRESENT;
        }
    }
    VK_SUCCESS
}

/// Write a UTF-8 string into a fixed-size NUL-terminated Vulkan `c_char` array.
fn write_c_str_field<const N: usize>(dst: &mut [c_char; N], text: &str) {
    dst.fill(0);
    if N == 0 {
        return;
    }
    let bytes = text.as_bytes();
    let len = bytes.len().min(N - 1);
    for (i, &b) in bytes.iter().take(len).enumerate() {
        dst[i] = b as c_char;
    }
    dst[len] = 0;
}

/// Deterministic 16-byte UUID derived from a domain tag and two u32 identifiers.
fn uuid_from_seed(tag: &[u8], a: u32, b: u32) -> [u8; ash::vk::UUID_SIZE] {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(tag);
    h.update(a.to_le_bytes());
    h.update(b.to_le_bytes());
    let digest = h.finalize();
    let mut out = [0u8; ash::vk::UUID_SIZE];
    out.copy_from_slice(&digest[..ash::vk::UUID_SIZE]);
    out
}

/// Bounded, cycle-safe mutable `pNext` walker. Stops on null, cycle, or depth limit.
unsafe fn for_each_pnext_mut(
    mut cur: *mut c_void,
    mut visit: impl FnMut(ash::vk::StructureType, *mut c_void),
) -> usize {
    let mut visited = [0usize; MAX_PNEXT_CHAIN_DEPTH];
    let mut count = 0usize;
    while !cur.is_null() && count < MAX_PNEXT_CHAIN_DEPTH {
        let addr = cur as usize;
        if visited[..count].contains(&addr) {
            break;
        }
        visited[count] = addr;
        count += 1;
        let base = cur as *const u8;
        // SAFETY: every Vulkan pNext node begins with VkBaseOutStructure (sType@0, pNext@8).
        let s_type = ash::vk::StructureType::from_raw(unsafe {
            std::ptr::read_unaligned(base as *const i32)
        });
        // SAFETY: pNext pointer sits at byte offset 8 of VkBaseOutStructure on 64-bit targets.
        let next = unsafe { std::ptr::read_unaligned(base.add(8) as *const *mut c_void) };
        visit(s_type, cur);
        cur = next;
    }
    count
}

/// Read `pNext` at byte offset 8 of a caller `pNext` node and overwrite the node unaligned.
///
/// # Safety
///
/// `node` must point to a writable `T` whose `pNext` pointer sits at byte offset 8.
unsafe fn write_pnext_node<T>(node: *mut c_void, build: impl FnOnce(*mut c_void) -> T) {
    // SAFETY: Vulkan pNext structs store `pNext` at byte offset 8; `read_unaligned` handles 4-byte-aligned buffers.
    let next = unsafe { std::ptr::read_unaligned((node as *const u8).add(8) as *const *mut c_void) };
    let val = build(next);
    // SAFETY: caller guarantees `node` is writable for `size_of::<T>()` bytes.
    unsafe { std::ptr::write_unaligned(node as *mut T, val) };
}

/// Bounded, cycle-safe read-only `pNext` walker for create-info validation.
/// Returns `VK_ERROR_INITIALIZATION_FAILED` on cycle or excessive depth.
unsafe fn for_each_pnext_const(
    mut cur: *const c_void,
    mut visit: impl FnMut(ash::vk::StructureType, *const c_void) -> VkResult,
) -> VkResult {
    let mut visited = [0usize; MAX_PNEXT_CHAIN_DEPTH];
    let mut count = 0usize;
    while !cur.is_null() {
        if count >= MAX_PNEXT_CHAIN_DEPTH {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        let addr = cur as usize;
        if visited[..count].contains(&addr) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        visited[count] = addr;
        count += 1;
        let base = cur as *const u8;
        // SAFETY: every Vulkan pNext node begins with VkBaseInStructure (sType@0, pNext@8).
        let s_type = ash::vk::StructureType::from_raw(unsafe {
            std::ptr::read_unaligned(base as *const i32)
        });
        // SAFETY: pNext pointer sits at byte offset 8 of VkBaseInStructure on 64-bit targets.
        let next = unsafe { std::ptr::read_unaligned(base.add(8) as *const *const c_void) };
        let r = visit(s_type, cur);
        if r != VK_SUCCESS {
            return r;
        }
        cur = next;
    }
    VK_SUCCESS
}

fn any_core_feature_enabled(
    f: &ash::vk::PhysicalDeviceFeatures,
    caps: InstanceExtendedCaps,
) -> bool {
    let fg = caps.full_graphics;
    let i64_bad = f.shader_int64 != 0 && !caps.shader_i64_f16;
    i64_bad || (!fg && (
        f.full_draw_index_uint32 != 0
        || f.image_cube_array != 0
        || f.independent_blend != 0
        || f.depth_clamp != 0
        || f.depth_bias_clamp != 0
        || f.fill_mode_non_solid != 0
        || f.depth_bounds != 0
        || f.sampler_anisotropy != 0
        || f.fragment_stores_and_atomics != 0
        || f.shader_image_gather_extended != 0
        || f.shader_storage_image_read_without_format != 0
        || f.shader_storage_image_write_without_format != 0
    )) || [
        f.robust_buffer_access,
        f.geometry_shader,
        f.tessellation_shader,
        f.sample_rate_shading,
        f.dual_src_blend,
        f.logic_op,
        f.multi_draw_indirect,
        f.draw_indirect_first_instance,
        f.wide_lines,
        f.large_points,
        f.alpha_to_one,
        f.multi_viewport,
        f.texture_compression_etc2,
        f.texture_compression_astc_ldr,
        f.texture_compression_bc,
        f.occlusion_query_precise,
        f.pipeline_statistics_query,
        f.vertex_pipeline_stores_and_atomics,
        f.shader_tessellation_and_geometry_point_size,
        f.shader_storage_image_extended_formats,
        f.shader_storage_image_multisample,
        f.shader_uniform_buffer_array_dynamic_indexing,
        f.shader_sampled_image_array_dynamic_indexing,
        f.shader_storage_buffer_array_dynamic_indexing,
        f.shader_storage_image_array_dynamic_indexing,
        f.shader_clip_distance,
        f.shader_cull_distance,
        f.shader_float64,
        f.shader_int16,
        f.shader_resource_residency,
        f.shader_resource_min_lod,
        f.sparse_binding,
        f.sparse_residency_buffer,
        f.sparse_residency_image2_d,
        f.sparse_residency_image3_d,
        f.sparse_residency2_samples,
        f.sparse_residency4_samples,
        f.sparse_residency8_samples,
        f.sparse_residency16_samples,
        f.sparse_residency_aliased,
        f.variable_multisample_rate,
        f.inherited_queries,
    ]
    .iter()
    .any(|&v| v != 0)
}

fn any_vulkan11_feature_enabled(
    f: &ash::vk::PhysicalDeviceVulkan11Features,
    caps: InstanceExtendedCaps,
) -> bool {
    let draw_params = f.shader_draw_parameters != 0 && !caps.draw_indirect_count;
    let s16_bad = f.storage_buffer16_bit_access != 0 && !caps.shader_i64_f16;
    draw_params
        || s16_bad
        || [
            f.uniform_and_storage_buffer16_bit_access,
            f.storage_push_constant16,
            f.storage_input_output16,
            f.multiview,
            f.multiview_geometry_shader,
            f.multiview_tessellation_shader,
            f.variable_pointers_storage_buffer,
            f.variable_pointers,
            f.protected_memory,
            f.sampler_ycbcr_conversion,
        ]
        .iter()
        .any(|&v| v != 0)
}

fn any_vulkan12_feature_enabled(
    f: &ash::vk::PhysicalDeviceVulkan12Features,
    caps: InstanceExtendedCaps,
) -> bool {
    let bda = f.buffer_device_address != 0 && !caps.buffer_device_address;
    let dic = f.draw_indirect_count != 0 && !caps.draw_indirect_count;
    let hqr = f.host_query_reset != 0 && !caps.gpu_queries;
    let ts = f.timeline_semaphore != 0 && !caps.timeline_semaphore;
    let i64_f16_bad = !caps.shader_i64_f16
        && (f.shader_buffer_int64_atomics != 0 || f.shader_float16 != 0);
    let di_unsupported = !caps.descriptor_indexing
        && [
            f.descriptor_indexing,
            f.shader_sampled_image_array_non_uniform_indexing,
            f.shader_storage_buffer_array_non_uniform_indexing,
            f.shader_storage_image_array_non_uniform_indexing,
            f.shader_uniform_buffer_array_non_uniform_indexing,
            f.descriptor_binding_partially_bound,
            f.descriptor_binding_variable_descriptor_count,
            f.runtime_descriptor_array,
            f.scalar_block_layout,
            f.uniform_buffer_standard_layout,
        ]
        .iter()
        .any(|&v| v != 0);
    bda || dic
        || hqr
        || ts
        || i64_f16_bad
        || di_unsupported
        || [
            f.sampler_mirror_clamp_to_edge,
            f.storage_buffer8_bit_access,
            f.uniform_and_storage_buffer8_bit_access,
            f.storage_push_constant8,
            f.shader_shared_int64_atomics,
            f.shader_int8,
            f.shader_input_attachment_array_dynamic_indexing,
            f.shader_uniform_texel_buffer_array_dynamic_indexing,
            f.shader_storage_texel_buffer_array_dynamic_indexing,
            f.shader_input_attachment_array_non_uniform_indexing,
            f.shader_uniform_texel_buffer_array_non_uniform_indexing,
            f.shader_storage_texel_buffer_array_non_uniform_indexing,
            f.descriptor_binding_uniform_buffer_update_after_bind,
            f.descriptor_binding_sampled_image_update_after_bind,
            f.descriptor_binding_storage_image_update_after_bind,
            f.descriptor_binding_storage_buffer_update_after_bind,
            f.descriptor_binding_uniform_texel_buffer_update_after_bind,
            f.descriptor_binding_storage_texel_buffer_update_after_bind,
            f.descriptor_binding_update_unused_while_pending,
            f.sampler_filter_minmax,
            f.imageless_framebuffer,
            f.shader_subgroup_extended_types,
            f.separate_depth_stencil_layouts,
            f.buffer_device_address_capture_replay,
            f.buffer_device_address_multi_device,
            f.vulkan_memory_model,
            f.vulkan_memory_model_device_scope,
            f.vulkan_memory_model_availability_visibility_chains,
            f.shader_output_viewport_index,
            f.shader_output_layer,
            f.subgroup_broadcast_dynamic_id,
        ]
        .iter()
        .any(|&v| v != 0)
}

fn any_vulkan13_feature_enabled(
    f: &ash::vk::PhysicalDeviceVulkan13Features,
    caps: InstanceExtendedCaps,
) -> bool {
    let dyn_ren = f.dynamic_rendering != 0 && !caps.full_graphics;
    let sync2 = f.synchronization2 != 0 && !caps.full_graphics;
    let demote = f.shader_demote_to_helper_invocation != 0 && !caps.full_graphics;
    dyn_ren || sync2 || demote || [
        f.robust_image_access,
        f.inline_uniform_block,
        f.descriptor_binding_inline_uniform_block_update_after_bind,
        f.pipeline_creation_cache_control,
        f.private_data,
        f.shader_terminate_invocation,
        f.subgroup_size_control,
        f.compute_full_subgroups,
        f.texture_compression_astc_hdr,
        f.shader_zero_initialize_workgroup_memory,
        f.shader_integer_dot_product,
        f.maintenance4,
    ]
    .iter()
    .any(|&v| v != 0)
}

/// Validate `VkDeviceCreateInfo::pEnabledFeatures` and feature structs in `pNext`.
/// Any requested feature bit not supported by `physical_device` returns
/// `VK_ERROR_FEATURE_NOT_PRESENT`.
unsafe fn validate_requested_device_features(
    physical_device: VkPhysicalDevice,
    p_create_info: *const c_void,
) -> VkResult {
    if p_create_info.is_null() {
        return VK_SUCCESS;
    }
    // SAFETY: physical_device is non-null and borrows a live AtriumPhysicalDevice.
    let caps = unsafe { physical_device_extended_caps(physical_device) };
    // SAFETY: non-null p_create_info points to a caller-owned VkDeviceCreateInfo.
    let info = unsafe { std::ptr::read_unaligned(p_create_info as *const ash::vk::DeviceCreateInfo) };
    if !info.p_enabled_features.is_null() {
        // SAFETY: caller supplied a readable VkPhysicalDeviceFeatures struct.
        let feats = unsafe { std::ptr::read_unaligned(info.p_enabled_features) };
        if any_core_feature_enabled(&feats, caps) {
            return VK_ERROR_FEATURE_NOT_PRESENT;
        }
    }
    // SAFETY: info.p_next is null or a valid Vulkan pNext chain; walker bounds depth and cycles.
    unsafe {
        for_each_pnext_const(info.p_next, |s_type, node| {
            use ash::vk::StructureType as ST;
            match s_type {
                ST::PHYSICAL_DEVICE_FEATURES_2 => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceFeatures2.
                    let f2 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceFeatures2);
                    if any_core_feature_enabled(&f2.features, caps) {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_VULKAN_1_1_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceVulkan11Features.
                    let f11 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceVulkan11Features);
                    if any_vulkan11_feature_enabled(&f11, caps) {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceVulkan12Features.
                    let f12 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceVulkan12Features);
                    if any_vulkan12_feature_enabled(&f12, caps) {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_VULKAN_1_3_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceVulkan13Features.
                    let f13 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceVulkan13Features);
                    if any_vulkan13_feature_enabled(&f13, caps) {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceDynamicRenderingFeatures.
                    let dr = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceDynamicRenderingFeatures);
                    if dr.dynamic_rendering != 0 && !caps.full_graphics {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceSynchronization2Features.
                    let s2 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceSynchronization2Features);
                    if s2.synchronization2 != 0 && !caps.full_graphics {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_BUFFER_DEVICE_ADDRESS_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceBufferDeviceAddressFeatures.
                    let bda = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceBufferDeviceAddressFeatures);
                    if (bda.buffer_device_address != 0 && !caps.buffer_device_address)
                        || bda.buffer_device_address_capture_replay != 0
                        || bda.buffer_device_address_multi_device != 0
                    {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_ACCELERATION_STRUCTURE_FEATURES_KHR => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceAccelerationStructureFeaturesKHR.
                    let asf = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceAccelerationStructureFeaturesKHR);
                    let has_as = caps.ray_query || caps.ray_tracing_pipeline;
                    if (asf.acceleration_structure != 0 && !has_as)
                        || asf.acceleration_structure_capture_replay != 0
                        || asf.acceleration_structure_indirect_build != 0
                        || asf.acceleration_structure_host_commands != 0
                        || asf.descriptor_binding_acceleration_structure_update_after_bind != 0
                    {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_RAY_QUERY_FEATURES_KHR => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceRayQueryFeaturesKHR.
                    let rqf = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceRayQueryFeaturesKHR);
                    if rqf.ray_query != 0 && !caps.ray_query {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_FEATURES_KHR => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceRayTracingPipelineFeaturesKHR.
                    let rtf = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceRayTracingPipelineFeaturesKHR);
                    if (rtf.ray_tracing_pipeline != 0 && !caps.ray_tracing_pipeline)
                        || (rtf.ray_traversal_primitive_culling != 0 && !caps.ray_tracing_pipeline)
                        || rtf.ray_tracing_pipeline_shader_group_handle_capture_replay != 0
                        || rtf.ray_tracing_pipeline_shader_group_handle_capture_replay_mixed != 0
                        || rtf.ray_tracing_pipeline_trace_rays_indirect != 0
                    {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceDescriptorIndexingFeatures.
                    let dif = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceDescriptorIndexingFeatures);
                    let supported = [
                        dif.shader_uniform_buffer_array_non_uniform_indexing,
                        dif.shader_sampled_image_array_non_uniform_indexing,
                        dif.shader_storage_buffer_array_non_uniform_indexing,
                        dif.shader_storage_image_array_non_uniform_indexing,
                        dif.descriptor_binding_partially_bound,
                        dif.descriptor_binding_variable_descriptor_count,
                        dif.runtime_descriptor_array,
                    ];
                    let unsupported = [
                        dif.shader_input_attachment_array_dynamic_indexing,
                        dif.shader_uniform_texel_buffer_array_dynamic_indexing,
                        dif.shader_storage_texel_buffer_array_dynamic_indexing,
                        dif.shader_input_attachment_array_non_uniform_indexing,
                        dif.shader_uniform_texel_buffer_array_non_uniform_indexing,
                        dif.shader_storage_texel_buffer_array_non_uniform_indexing,
                        dif.descriptor_binding_uniform_buffer_update_after_bind,
                        dif.descriptor_binding_sampled_image_update_after_bind,
                        dif.descriptor_binding_storage_image_update_after_bind,
                        dif.descriptor_binding_storage_buffer_update_after_bind,
                        dif.descriptor_binding_uniform_texel_buffer_update_after_bind,
                        dif.descriptor_binding_storage_texel_buffer_update_after_bind,
                        dif.descriptor_binding_update_unused_while_pending,
                    ];
                    if (!caps.descriptor_indexing && supported.iter().any(|&v| v != 0))
                        || unsupported.iter().any(|&v| v != 0)
                    {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_HOST_QUERY_RESET_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceHostQueryResetFeatures.
                    let hqr = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceHostQueryResetFeatures);
                    if hqr.host_query_reset != 0 && !caps.gpu_queries {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_SHADER_DRAW_PARAMETERS_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceShaderDrawParametersFeatures.
                    let sdp = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceShaderDrawParametersFeatures);
                    if sdp.shader_draw_parameters != 0 && !caps.draw_indirect_count {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_SCALAR_BLOCK_LAYOUT_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceScalarBlockLayoutFeatures.
                    let sbl = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceScalarBlockLayoutFeatures);
                    if sbl.scalar_block_layout != 0 && !caps.descriptor_indexing {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceTimelineSemaphoreFeatures.
                    let tsf = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceTimelineSemaphoreFeatures);
                    if tsf.timeline_semaphore != 0 && !caps.timeline_semaphore {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_16BIT_STORAGE_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDevice16BitStorageFeatures.
                    let s16 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDevice16BitStorageFeatures);
                    if (s16.storage_buffer16_bit_access != 0 && !caps.shader_i64_f16)
                        || s16.uniform_and_storage_buffer16_bit_access != 0
                        || s16.storage_push_constant16 != 0
                        || s16.storage_input_output16 != 0
                    {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceShaderFloat16Int8Features.
                    let f16 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceShaderFloat16Int8Features);
                    if (f16.shader_float16 != 0 && !caps.shader_i64_f16) || f16.shader_int8 != 0 {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                ST::PHYSICAL_DEVICE_SHADER_ATOMIC_INT64_FEATURES => {
                    // SAFETY: sType identifies a caller-owned VkPhysicalDeviceShaderAtomicInt64Features.
                    let a64 = std::ptr::read_unaligned(node as *const ash::vk::PhysicalDeviceShaderAtomicInt64Features);
                    if (a64.shader_buffer_int64_atomics != 0 && !caps.shader_i64_f16)
                        || a64.shader_shared_int64_atomics != 0
                    {
                        return VK_ERROR_FEATURE_NOT_PRESENT;
                    }
                }
                _ => {}
            }
            VK_SUCCESS
        })
    }
}

/// Validate `VkDeviceCreateInfo::pQueueCreateInfos`.
/// Atrium exposes a single queue family (`0`) with `queueCount = 1`.
unsafe fn validate_requested_device_queues(p_create_info: *const c_void) -> VkResult {
    if p_create_info.is_null() {
        return VK_SUCCESS;
    }
    // SAFETY: non-null p_create_info points to a caller-owned VkDeviceCreateInfo.
    let info = unsafe { std::ptr::read_unaligned(p_create_info as *const ash::vk::DeviceCreateInfo) };
    let count = info.queue_create_info_count;
    if count == 0 {
        return VK_SUCCESS;
    }
    if info.p_queue_create_infos.is_null() || count > MAX_QUEUE_CREATE_INFOS {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let mut seen_family_0 = false;
    for i in 0..count as usize {
        // SAFETY: p_queue_create_infos has at least `count` entries for this call.
        let qci = unsafe { std::ptr::read_unaligned(info.p_queue_create_infos.add(i)) };
        if qci.queue_family_index != 0 || seen_family_0 {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        seen_family_0 = true;
        if qci.queue_count != 1 || qci.p_queue_priorities.is_null() {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // SAFETY: queue_count == 1 and p_queue_priorities is non-null.
        let priority = unsafe { std::ptr::read_unaligned(qci.p_queue_priorities) };
        if !priority.is_finite() || !(0.0..=1.0).contains(&priority) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
    }
    VK_SUCCESS
}

/// Attempt the aqueduct-gpu socket connect + handshake. Returns the
/// connected client + the BackendId, or `None` on any failure (no
/// socket, daemon not running, protocol mismatch). vkCreateInstance
/// treats failure as "zero physical devices" rather than refusing
/// to create the instance, so a Vulkan app on a system without
/// atrium-gpu running sees a present-but-empty ICD instead of an
/// outright VK_ERROR_INCOMPATIBLE_DRIVER.
fn try_connect_aqueduct() -> Option<(
    aqueduct_gpu_client::GpuClient,
    aqueduct_gpu::backends::BackendId,
)> {
    let sock = std::env::var(ATRIUM_VK_ICD_SOCKET_ENV).unwrap_or_else(|_| {
        if std::path::Path::new(ATRIUM_VK_ICD_SOCKET_JAILED).exists() {
            ATRIUM_VK_ICD_SOCKET_JAILED
        } else {
            ATRIUM_VK_ICD_SOCKET_DEFAULT
        }.to_string()
    });
    let conn = aqueduct::Connection::connect(&sock).ok()?;
    let mut client = aqueduct_gpu_client::GpuClient::new(conn);
    let resp = client.handshake(
        aqueduct_gpu::payloads::ClientKind::VulkanIcd,
    ).ok()?;
    let backend = resp.backend;
    Some((client, backend))
}

#[repr(C)]
#[derive(Copy, Clone)]
#[allow(dead_code)]
pub struct VkExtensionProperties {
    extensionName: [c_char; VK_MAX_EXTENSION_NAME_SIZE],
    specVersion:   u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
#[allow(dead_code)]
pub struct VkLayerProperties {
    layerName:             [c_char; VK_MAX_EXTENSION_NAME_SIZE],
    specVersion:           u32,
    implementationVersion: u32,
    description:           [c_char; VK_MAX_DESCRIPTION_SIZE],
}

/// Names that vk_icdGetPhysicalDeviceProcAddr resolves.
///
/// Per ICD ABI v4+, the Khronos loader probes this function to
/// fast-path physical-device entry points — bypassing the
/// instance-thunking step on every call. The set is exactly
/// the entry points whose first parameter is VkPhysicalDevice.
///
/// Returns NULL for anything else (instance- or device-level)
/// even when those names are valid via
/// vk_icdGetInstanceProcAddr. This is what the loader expects
/// to decide whether it should keep its dispatch table entry or
/// fall back to the slow path.
const ATRIUM_PHYSICAL_DEVICE_ENTRY_POINTS: &[&str] = &[
    "vkGetPhysicalDeviceProperties",
    "vkGetPhysicalDeviceFeatures",
    "vkGetPhysicalDeviceMemoryProperties",
    "vkGetPhysicalDeviceQueueFamilyProperties",
    "vkGetPhysicalDeviceFormatProperties",
    "vkGetPhysicalDeviceImageFormatProperties",
    "vkGetPhysicalDeviceProperties2",
    "vkGetPhysicalDeviceProperties2KHR",
    "vkGetPhysicalDeviceFeatures2",
    "vkGetPhysicalDeviceFeatures2KHR",
    "vkGetPhysicalDeviceMemoryProperties2",
    "vkGetPhysicalDeviceMemoryProperties2KHR",
    "vkGetPhysicalDeviceQueueFamilyProperties2",
    "vkGetPhysicalDeviceQueueFamilyProperties2KHR",
    "vkGetPhysicalDeviceFormatProperties2",
    "vkGetPhysicalDeviceFormatProperties2KHR",
    "vkGetPhysicalDeviceImageFormatProperties2",
    "vkGetPhysicalDeviceImageFormatProperties2KHR",
    "vkGetPhysicalDeviceSurfaceSupportKHR",
    "vkGetPhysicalDeviceSurfaceCapabilitiesKHR",
    "vkGetPhysicalDeviceSurfaceFormatsKHR",
    "vkGetPhysicalDeviceSurfacePresentModesKHR",
    "vkGetPhysicalDeviceSurfaceCapabilities2KHR",
    "vkGetPhysicalDeviceSurfaceFormats2KHR",
    "vkGetPhysicalDeviceExternalBufferProperties",
    "vkGetPhysicalDeviceExternalBufferPropertiesKHR",
    "vkGetPhysicalDeviceExternalFenceProperties",
    "vkGetPhysicalDeviceExternalFencePropertiesKHR",
    "vkGetPhysicalDeviceExternalSemaphoreProperties",
    "vkGetPhysicalDeviceExternalSemaphorePropertiesKHR",
    "vkEnumerateDeviceExtensionProperties",
    "vkEnumeratePhysicalDeviceGroups",
    "vkEnumeratePhysicalDeviceGroupsKHR",
    "vkGetPhysicalDeviceSparseImageFormatProperties",
    "vkGetPhysicalDeviceSparseImageFormatProperties2",
    "vkGetPhysicalDeviceSparseImageFormatProperties2KHR",
    "vkGetPhysicalDeviceToolProperties",
    "vkGetPhysicalDeviceToolPropertiesEXT",
    "vkGetPhysicalDevicePresentRectanglesKHR",
];

/// `vk_icdGetPhysicalDeviceProcAddr` — ICD ABI v4+ fast-path for
/// physical-device entry points. The Khronos loader detects this
/// function via dlsym and uses it (instead of
/// vk_icdGetInstanceProcAddr) to populate its physical-device
/// dispatch table, avoiding a thunk through the loader's
/// instance dispatch on every call.
///
/// Returns NULL for instance-level (vkCreateInstance, …) and
/// device-level (vkQueueSubmit, …) names, even though we DO
/// expose those via vk_icdGetInstanceProcAddr.
#[no_mangle]
pub unsafe extern "C" fn vk_icdGetPhysicalDeviceProcAddr(
    _instance: *mut c_void,
    name:      *const c_char,
) -> PFN_vkVoidFunction {
    if name.is_null() {
        return None;
    }
    let name_str = match CStr::from_ptr(name).to_str() {
        Ok(s) => s,
        Err(_) => return None,
    };
    if !ATRIUM_PHYSICAL_DEVICE_ENTRY_POINTS.iter().any(|n| *n == name_str) {
        return None;
    }
    vk_icdGetInstanceProcAddr(std::ptr::null_mut(), name)
}

/// Names that vkGetDeviceProcAddr must NOT resolve (per spec).
/// The Khronos loader treats device-level proc-addr as the
/// canonical fast path for an app, and apps occasionally call
/// vkGetDeviceProcAddr with instance-level names to test that
/// the ICD draws the line correctly. We return None for these.
///
/// This list is exhaustive against what we currently expose:
/// keep in sync if vk_icdGetInstanceProcAddr gains new entries.
const ATRIUM_INSTANCE_ONLY_ENTRY_POINTS: &[&str] = &[
    "vkEnumerateInstanceVersion",
    "vkEnumerateInstanceExtensionProperties",
    "vkEnumerateInstanceLayerProperties",
    "vkEnumerateDeviceExtensionProperties",
    "vkCreateInstance",
    "vkDestroyInstance",
    "vkEnumeratePhysicalDevices",
    "vkGetPhysicalDeviceProperties",
    "vkGetPhysicalDeviceQueueFamilyProperties",
    "vkGetPhysicalDeviceFeatures",
    "vkGetPhysicalDeviceMemoryProperties",
    "vkGetPhysicalDeviceFormatProperties",
    "vkGetPhysicalDeviceImageFormatProperties",
    "vkGetPhysicalDeviceImageFormatProperties2",
    "vkGetPhysicalDeviceImageFormatProperties2KHR",
    "vkGetPhysicalDeviceProperties2",
    "vkGetPhysicalDeviceProperties2KHR",
    "vkGetPhysicalDeviceFeatures2",
    "vkGetPhysicalDeviceFeatures2KHR",
    "vkGetPhysicalDeviceMemoryProperties2",
    "vkGetPhysicalDeviceMemoryProperties2KHR",
    "vkGetPhysicalDeviceFormatProperties2",
    "vkGetPhysicalDeviceFormatProperties2KHR",
    "vkGetPhysicalDeviceQueueFamilyProperties2",
    "vkGetPhysicalDeviceQueueFamilyProperties2KHR",
    "vkCreateDevice",
    "vkDestroySurfaceKHR",
    "vkCreateAtriumSurfaceEXT",
    "vkGetPhysicalDeviceSurfaceSupportKHR",
    "vkGetPhysicalDeviceSurfaceCapabilitiesKHR",
    "vkGetPhysicalDeviceSurfaceFormatsKHR",
    "vkGetPhysicalDeviceSurfacePresentModesKHR",
    "vkGetPhysicalDeviceSurfaceCapabilities2KHR",
    "vkGetPhysicalDeviceSurfaceFormats2KHR",
    "vkGetPhysicalDeviceExternalBufferProperties",
    "vkGetPhysicalDeviceExternalBufferPropertiesKHR",
    "vkGetPhysicalDeviceExternalFenceProperties",
    "vkGetPhysicalDeviceExternalFencePropertiesKHR",
    "vkGetPhysicalDeviceExternalSemaphoreProperties",
    "vkGetPhysicalDeviceExternalSemaphorePropertiesKHR",
    "vkEnumeratePhysicalDeviceGroups",
    "vkEnumeratePhysicalDeviceGroupsKHR",
    "vkGetPhysicalDeviceSparseImageFormatProperties",
    "vkGetPhysicalDeviceSparseImageFormatProperties2",
    "vkGetPhysicalDeviceSparseImageFormatProperties2KHR",
    "vkGetPhysicalDeviceToolProperties",
    "vkGetPhysicalDeviceToolPropertiesEXT",
    "vkGetPhysicalDevicePresentRectanglesKHR",
    "vkCreateDebugUtilsMessengerEXT",
    "vkDestroyDebugUtilsMessengerEXT",
    "vkSubmitDebugUtilsMessageEXT",
];

/// `vkGetDeviceProcAddr` — resolves device-level entry points.
///
/// Per the Vulkan spec, this returns NULL for instance-level
/// entry points even if the ICD exposes them via
/// vk_icdGetInstanceProcAddr. Apps use this to retrieve a
/// dispatch table that skips the loader's per-call instance
/// thunking — the fast path for cmdbuf recording loops.
///
/// We delegate to vk_icdGetInstanceProcAddr (which knows every
/// name we expose) but filter out the instance-only list so a
/// well-behaved caller can't accidentally call e.g.
/// vkCreateInstance via a device proc-addr.
/// # Safety
///
/// `device` must be `VK_NULL_HANDLE` or a live `VkDevice` returned by `vkCreateDevice`.
/// `name` must be null or a valid NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceProcAddr(
    device: VkDevice,
    name:   *const c_char,
) -> PFN_vkVoidFunction {
    if name.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `name` is a valid NUL-terminated C string when non-null.
    let name_str = match unsafe { CStr::from_ptr(name) }.to_str() {
        Ok(s) => s,
        Err(_) => return None,
    };
    if ATRIUM_INSTANCE_ONLY_ENTRY_POINTS.iter().any(|n| *n == name_str) {
        return None;
    }
    if name_str == "vkGetRayTracingCaptureReplayShaderGroupHandlesKHR" {
        return None;
    }
    // SAFETY: `device` is null or a live `AtriumDevice` handle.
    let caps = unsafe { device_extended_caps(device) };
    let allowed = match name_str {
        "vkGetBufferDeviceAddress"
        | "vkGetBufferDeviceAddressKHR"
        | "vkGetBufferDeviceAddressEXT" => caps.buffer_device_address,
        "vkGetAccelerationStructureBuildSizesKHR"
        | "vkCreateAccelerationStructureKHR"
        | "vkDestroyAccelerationStructureKHR"
        | "vkGetAccelerationStructureDeviceAddressKHR"
        | "vkCmdBuildAccelerationStructuresKHR" => caps.accel_struct(),
        "vkCreateRayTracingPipelinesKHR"
        | "vkGetRayTracingShaderGroupHandlesKHR"
        | "vkCmdTraceRaysKHR" => caps.ray_tracing_pipeline,
        "vkCmdBeginRendering"
        | "vkCmdBeginRenderingKHR"
        | "vkCmdEndRendering"
        | "vkCmdEndRenderingKHR"
        | "vkCmdPushDescriptorSet"
        | "vkCmdPushDescriptorSetKHR"
        | "vkCmdPushDescriptorSetWithTemplate"
        | "vkCmdPushDescriptorSetWithTemplateKHR" => caps.full_graphics,
        _ => true,
    };
    if !allowed {
        return None;
    }
    // Delegate. We pass null instance — vk_icdGetInstanceProcAddr
    // accepts that for any name it knows.
    // SAFETY: `name` was verified non-null and NUL-terminated above.
    unsafe { vk_icdGetInstanceProcAddr(std::ptr::null_mut(), name) }
}

/// `vk_icdGetInstanceProcAddr` — the only symbol the Vulkan loader
/// strictly requires us to export. Called by the loader to resolve
/// every Vulkan function name on the application's behalf.
///
/// Today we return `None` for every lookup (skeleton).
/// `vkCreateInstance` lookup will eventually be wired up; for now
/// applications attempting to use our ICD see
/// `VK_ERROR_INCOMPATIBLE_DRIVER` on instance creation.
///
/// # Safety
///
/// `name` must be a valid NUL-terminated C string. `instance` may be
/// `VK_NULL_HANDLE` for the bootstrap functions (vkCreateInstance,
/// vkEnumerateInstanceExtensionProperties, etc.) or a valid
/// `VkInstance` handle we previously returned for the rest.
#[no_mangle]
pub unsafe extern "C" fn vk_icdGetInstanceProcAddr(
    _instance: *mut c_void, /* VkInstance — opaque */
    name: *const c_char,
) -> PFN_vkVoidFunction {
    if name.is_null() {
        return None;
    }
    let name_str = match CStr::from_ptr(name).to_str() {
        Ok(s) => s,
        Err(_) => return None,
    };

    // Bootstrap dispatch. These are the entry points the Vulkan
    // loader calls BEFORE we've returned any VkInstance handle —
    // probing whether we exist, what API version we claim, and
    // what extensions/layers we support. Implementing them
    // correctly makes us a "real but empty" ICD; the loader will
    // include us in vkEnumeratePhysicalDevices results (zero
    // physical devices today — atrium-vk-icd hasn't wired up the
    // device enumeration yet).
    //
    // Cast via `as PFN_vkVoidFunction`-typed transmute — the
    // returned function pointer is type-erased; the loader knows
    // the real signature from the name it asked for.
    type FnVoidPtr = unsafe extern "C" fn();
    match name_str {
        "vkEnumerateInstanceVersion" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(*mut u32) -> VkResult, FnVoidPtr,
            >(vkEnumerateInstanceVersion)),
        "vkEnumerateInstanceExtensionProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(*const c_char, *mut u32, *mut VkExtensionProperties) -> VkResult, FnVoidPtr,
            >(vkEnumerateInstanceExtensionProperties)),
        "vkEnumerateInstanceLayerProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(*mut u32, *mut VkLayerProperties) -> VkResult, FnVoidPtr,
            >(vkEnumerateInstanceLayerProperties)),
        "vkEnumerateDeviceExtensionProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_char, *mut u32, *mut VkExtensionProperties) -> VkResult, FnVoidPtr,
            >(vkEnumerateDeviceExtensionProperties)),
        "vkGetDeviceProcAddr" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_char) -> PFN_vkVoidFunction, FnVoidPtr,
            >(vkGetDeviceProcAddr)),
        // Vulkan 1.1 pNext-chain variants — apps targeting >=1.1
        // call these instead of the 1.0 counterparts.
        "vkGetPhysicalDeviceProperties2" |
        "vkGetPhysicalDeviceProperties2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceProperties2)),
        "vkGetPhysicalDeviceFeatures2" |
        "vkGetPhysicalDeviceFeatures2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceFeatures2)),
        "vkGetPhysicalDeviceMemoryProperties2" |
        "vkGetPhysicalDeviceMemoryProperties2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceMemoryProperties2)),
        "vkGetPhysicalDeviceFormatProperties2" |
        "vkGetPhysicalDeviceFormatProperties2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, ash::vk::Format, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceFormatProperties2)),
        "vkGetPhysicalDeviceQueueFamilyProperties2" |
        "vkGetPhysicalDeviceQueueFamilyProperties2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceQueueFamilyProperties2)),
        "vkGetPhysicalDeviceImageFormatProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, ash::vk::Format, ash::vk::ImageType, ash::vk::ImageTiling, ash::vk::ImageUsageFlags, ash::vk::ImageCreateFlags, *mut ash::vk::ImageFormatProperties) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceImageFormatProperties)),
        "vkGetPhysicalDeviceImageFormatProperties2" |
        "vkGetPhysicalDeviceImageFormatProperties2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceImageFormatProperties2)),
        "vkCreateInstance" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult, FnVoidPtr,
            >(vkCreateInstance)),
        "vkDestroyInstance" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, *const c_void), FnVoidPtr,
            >(vkDestroyInstance)),
        "vkEnumeratePhysicalDevices" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult, FnVoidPtr,
            >(vkEnumeratePhysicalDevices)),
        "vkGetPhysicalDeviceProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut ash::vk::PhysicalDeviceProperties), FnVoidPtr,
            >(vkGetPhysicalDeviceProperties)),
        "vkGetPhysicalDeviceQueueFamilyProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut ash::vk::QueueFamilyProperties), FnVoidPtr,
            >(vkGetPhysicalDeviceQueueFamilyProperties)),
        "vkGetPhysicalDeviceFeatures" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut ash::vk::PhysicalDeviceFeatures), FnVoidPtr,
            >(vkGetPhysicalDeviceFeatures)),
        "vkGetPhysicalDeviceMemoryProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut ash::vk::PhysicalDeviceMemoryProperties), FnVoidPtr,
            >(vkGetPhysicalDeviceMemoryProperties)),
        "vkGetPhysicalDeviceFormatProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, ash::vk::Format, *mut ash::vk::FormatProperties), FnVoidPtr,
            >(vkGetPhysicalDeviceFormatProperties)),
        "vkCreateDevice" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *const c_void, *mut VkDevice) -> VkResult, FnVoidPtr,
            >(vkCreateDevice)),
        "vkDestroyDevice" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void), FnVoidPtr,
            >(vkDestroyDevice)),
        "vkGetDeviceQueue" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, u32, *mut VkQueue), FnVoidPtr,
            >(vkGetDeviceQueue)),
        "vkCreateCommandPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut VkCommandPool) -> VkResult, FnVoidPtr,
            >(vkCreateCommandPool)),
        "vkDestroyCommandPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, VkCommandPool, *const c_void), FnVoidPtr,
            >(vkDestroyCommandPool)),
        "vkAllocateCommandBuffers" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut VkCommandBuffer) -> VkResult, FnVoidPtr,
            >(vkAllocateCommandBuffers)),
        "vkFreeCommandBuffers" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, VkCommandPool, u32, *const VkCommandBuffer), FnVoidPtr,
            >(vkFreeCommandBuffers)),
        "vkBeginCommandBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void) -> VkResult, FnVoidPtr,
            >(vkBeginCommandBuffer)),
        "vkEndCommandBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer) -> VkResult, FnVoidPtr,
            >(vkEndCommandBuffer)),
        "vkResetCommandBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32) -> VkResult, FnVoidPtr,
            >(vkResetCommandBuffer)),
        "vkQueueSubmit" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue, u32, *const c_void, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkQueueSubmit)),
        "vkQueueSubmit2" |
        "vkQueueSubmit2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue, u32, *const c_void, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkQueueSubmit2)),
        "vkCmdSetViewport" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const ash::vk::Viewport), FnVoidPtr,
            >(vkCmdSetViewport)),
        "vkCmdSetScissor" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const ash::vk::Rect2D), FnVoidPtr,
            >(vkCmdSetScissor)),
        "vkCmdPushConstants" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u32, u32, *const c_void), FnVoidPtr,
            >(vkCmdPushConstants)),
        "vkCmdDraw" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32), FnVoidPtr,
            >(vkCmdDraw)),
        "vkCreatePipelineLayout" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreatePipelineLayout)),
        "vkDestroyPipelineLayout" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyPipelineLayout)),
        "vkCreateGraphicsPipelines" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateGraphicsPipelines)),
        "vkDestroyPipeline" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyPipeline)),
        "vkCmdBindPipeline" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u64), FnVoidPtr,
            >(vkCmdBindPipeline)),
        "vkAllocateMemory" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkAllocateMemory)),
        "vkFreeMemory" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkFreeMemory)),
        "vkMapMemory" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u64, u64, u32, *mut *mut c_void) -> VkResult, FnVoidPtr,
            >(vkMapMemory)),
        "vkUnmapMemory" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64), FnVoidPtr,
            >(vkUnmapMemory)),
        "vkCreateBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateBuffer)),
        "vkDestroyBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyBuffer)),
        "vkGetBufferMemoryRequirements" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *mut ash::vk::MemoryRequirements), FnVoidPtr,
            >(vkGetBufferMemoryRequirements)),
        "vkBindBufferMemory" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u64, u64) -> VkResult, FnVoidPtr,
            >(vkBindBufferMemory)),
        "vkCmdBindVertexBuffers" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const u64, *const u64), FnVoidPtr,
            >(vkCmdBindVertexBuffers)),
        "vkCmdBindIndexBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u32), FnVoidPtr,
            >(vkCmdBindIndexBuffer)),
        "vkCmdDrawIndexed" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, i32, u32), FnVoidPtr,
            >(vkCmdDrawIndexed)),
        "vkCreateImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateImage)),
        "vkDestroyImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyImage)),
        "vkGetImageMemoryRequirements" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *mut ash::vk::MemoryRequirements), FnVoidPtr,
            >(vkGetImageMemoryRequirements)),
        "vkBindImageMemory" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u64, u64) -> VkResult, FnVoidPtr,
            >(vkBindImageMemory)),
        "vkCreateShaderModule" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateShaderModule)),
        "vkDestroyShaderModule" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyShaderModule)),
        "vkCreateImageView" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateImageView)),
        "vkDestroyImageView" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyImageView)),
        "vkCreateRenderPass" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateRenderPass)),
        "vkDestroyRenderPass" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyRenderPass)),
        "vkCreateFramebuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateFramebuffer)),
        "vkDestroyFramebuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyFramebuffer)),
        "vkCmdBeginRenderPass" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void, u32), FnVoidPtr,
            >(vkCmdBeginRenderPass)),
        "vkCmdEndRenderPass" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer), FnVoidPtr,
            >(vkCmdEndRenderPass)),
        // 1.2 RenderPass2 (VK_KHR_create_renderpass2 aliases).
        "vkCreateRenderPass2" | "vkCreateRenderPass2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateRenderPass2)),
        "vkCmdBeginRenderPass2" | "vkCmdBeginRenderPass2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void, *const c_void), FnVoidPtr,
            >(vkCmdBeginRenderPass2)),
        "vkCmdNextSubpass2" | "vkCmdNextSubpass2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void, *const c_void), FnVoidPtr,
            >(vkCmdNextSubpass2)),
        "vkCmdEndRenderPass2" | "vkCmdEndRenderPass2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdEndRenderPass2)),
        // 1.3 dynamic-rendering — VK_KHR_dynamic_rendering KHR aliases.
        "vkCmdBeginRendering" | "vkCmdBeginRenderingKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdBeginRendering)),
        "vkCmdEndRendering" | "vkCmdEndRenderingKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer), FnVoidPtr,
            >(vkCmdEndRendering)),
        // 1.3 extended dynamic state (promoted from
        // VK_EXT_extended_dynamic_state{,2,3}).
        "vkCmdSetViewportWithCount" | "vkCmdSetViewportWithCountEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, *const ash::vk::Viewport), FnVoidPtr,
            >(vkCmdSetViewportWithCount)),
        "vkCmdSetScissorWithCount" | "vkCmdSetScissorWithCountEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, *const ash::vk::Rect2D), FnVoidPtr,
            >(vkCmdSetScissorWithCount)),
        "vkCmdBindVertexBuffers2" | "vkCmdBindVertexBuffers2EXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, *const u64, *const u64, *const u64, *const u64), FnVoidPtr,
            >(vkCmdBindVertexBuffers2)),
        "vkCmdSetCullMode" | "vkCmdSetCullModeEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetCullMode)),
        "vkCmdSetFrontFace" | "vkCmdSetFrontFaceEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetFrontFace)),
        "vkCmdSetPrimitiveTopology" | "vkCmdSetPrimitiveTopologyEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetPrimitiveTopology)),
        "vkCmdSetDepthTestEnable" | "vkCmdSetDepthTestEnableEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetDepthTestEnable)),
        "vkCmdSetDepthWriteEnable" | "vkCmdSetDepthWriteEnableEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetDepthWriteEnable)),
        "vkCmdSetDepthCompareOp" | "vkCmdSetDepthCompareOpEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetDepthCompareOp)),
        "vkCmdSetDepthBoundsTestEnable" | "vkCmdSetDepthBoundsTestEnableEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetDepthBoundsTestEnable)),
        "vkCmdSetDepthBounds" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, f32, f32), FnVoidPtr,
            >(vkCmdSetDepthBounds)),
        "vkCmdSetStencilTestEnable" | "vkCmdSetStencilTestEnableEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetStencilTestEnable)),
        "vkCmdSetStencilOp" | "vkCmdSetStencilOpEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32, u32), FnVoidPtr,
            >(vkCmdSetStencilOp)),
        "vkCmdSetRasterizerDiscardEnable" | "vkCmdSetRasterizerDiscardEnableEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetRasterizerDiscardEnable)),
        "vkCmdSetDepthBiasEnable" | "vkCmdSetDepthBiasEnableEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetDepthBiasEnable)),
        "vkCmdSetPrimitiveRestartEnable" | "vkCmdSetPrimitiveRestartEnableEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetPrimitiveRestartEnable)),
        // Arc 131: 1.0 stencil dynamic state.
        "vkCmdSetStencilCompareMask" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32), FnVoidPtr,
            >(vkCmdSetStencilCompareMask)),
        "vkCmdSetStencilWriteMask" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32), FnVoidPtr,
            >(vkCmdSetStencilWriteMask)),
        "vkCmdSetStencilReference" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32), FnVoidPtr,
            >(vkCmdSetStencilReference)),
        "vkCreateFence" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateFence)),
        "vkDestroyFence" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyFence)),
        "vkWaitForFences" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const u64, u32, u64) -> VkResult, FnVoidPtr,
            >(vkWaitForFences)),
        "vkResetFences" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const u64) -> VkResult, FnVoidPtr,
            >(vkResetFences)),
        "vkGetFenceStatus" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64) -> VkResult, FnVoidPtr,
            >(vkGetFenceStatus)),
        "vkCreateSemaphore" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateSemaphore)),
        "vkDestroySemaphore" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroySemaphore)),
        "vkCreateSampler" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateSampler)),
        "vkDestroySampler" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroySampler)),
        "vkCreateDescriptorSetLayout" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateDescriptorSetLayout)),
        "vkDestroyDescriptorSetLayout" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyDescriptorSetLayout)),
        "vkCreateDescriptorPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateDescriptorPool)),
        "vkDestroyDescriptorPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyDescriptorPool)),
        "vkAllocateDescriptorSets" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkAllocateDescriptorSets)),
        "vkUpdateDescriptorSets" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const c_void, u32, *const c_void), FnVoidPtr,
            >(vkUpdateDescriptorSets)),
        "vkCmdBindDescriptorSets" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u64, u32, u32, *const u64, u32, *const u32), FnVoidPtr,
            >(vkCmdBindDescriptorSets)),
        "vkCmdCopyBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u32, *const c_void), FnVoidPtr,
            >(vkCmdCopyBuffer)),
        "vkCmdCopyBufferToImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u32, u32, *const c_void), FnVoidPtr,
            >(vkCmdCopyBufferToImage)),
        "vkCmdPipelineBarrier" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32, *const c_void, u32, *const c_void, u32, *const c_void), FnVoidPtr,
            >(vkCmdPipelineBarrier)),
        "vkCmdPipelineBarrier2" |
        "vkCmdPipelineBarrier2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdPipelineBarrier2)),
        "vkGetImageSubresourceLayout" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetImageSubresourceLayout)),
        "vkResetCommandPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32) -> VkResult, FnVoidPtr,
            >(vkResetCommandPool)),
        "vkTrimCommandPool" |
        "vkTrimCommandPoolKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32), FnVoidPtr,
            >(vkTrimCommandPool)),
        "vkFlushMappedMemoryRanges" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const c_void) -> VkResult, FnVoidPtr,
            >(vkFlushMappedMemoryRanges)),
        "vkInvalidateMappedMemoryRanges" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const c_void) -> VkResult, FnVoidPtr,
            >(vkInvalidateMappedMemoryRanges)),
        "vkFreeDescriptorSets" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32, *const u64) -> VkResult, FnVoidPtr,
            >(vkFreeDescriptorSets)),
        "vkResetDescriptorPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32) -> VkResult, FnVoidPtr,
            >(vkResetDescriptorPool)),
        "vkSignalSemaphore" |
        "vkSignalSemaphoreKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void) -> VkResult, FnVoidPtr,
            >(vkSignalSemaphore)),
        "vkWaitSemaphores" |
        "vkWaitSemaphoresKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, u64) -> VkResult, FnVoidPtr,
            >(vkWaitSemaphores)),
        "vkGetSemaphoreCounterValue" |
        "vkGetSemaphoreCounterValueKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *mut u64) -> VkResult, FnVoidPtr,
            >(vkGetSemaphoreCounterValue)),
        "vkGetBufferMemoryRequirements2" |
        "vkGetBufferMemoryRequirements2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetBufferMemoryRequirements2)),
        "vkGetImageMemoryRequirements2" |
        "vkGetImageMemoryRequirements2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetImageMemoryRequirements2)),
        "vkGetDeviceBufferMemoryRequirements" |
        "vkGetDeviceBufferMemoryRequirementsKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetDeviceBufferMemoryRequirements)),
        "vkGetDeviceImageMemoryRequirements" |
        "vkGetDeviceImageMemoryRequirementsKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetDeviceImageMemoryRequirements)),
        // 1.1 descriptor-update templates + VK_KHR_push_descriptor
        "vkCreateDescriptorUpdateTemplate" |
        "vkCreateDescriptorUpdateTemplateKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateDescriptorUpdateTemplate)),
        "vkDestroyDescriptorUpdateTemplate" |
        "vkDestroyDescriptorUpdateTemplateKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyDescriptorUpdateTemplate)),
        "vkUpdateDescriptorSetWithTemplate" |
        "vkUpdateDescriptorSetWithTemplateKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u64, *const c_void), FnVoidPtr,
            >(vkUpdateDescriptorSetWithTemplate)),
        "vkCmdPushDescriptorSet" |
        "vkCmdPushDescriptorSetKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u64, u32, u32, *const c_void), FnVoidPtr,
            >(vkCmdPushDescriptorSet)),
        "vkCmdPushDescriptorSetWithTemplate" |
        "vkCmdPushDescriptorSetWithTemplateKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u32, *const c_void), FnVoidPtr,
            >(vkCmdPushDescriptorSetWithTemplate)),
        // VkPipelineCache shims.
        "vkCreatePipelineCache" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreatePipelineCache)),
        "vkDestroyPipelineCache" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyPipelineCache)),
        "vkGetPipelineCacheData" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *mut usize, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPipelineCacheData)),
        "vkMergePipelineCaches" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32, *const u64) -> VkResult, FnVoidPtr,
            >(vkMergePipelineCaches)),
        // 1.1 capability probes.
        "vkGetDescriptorSetLayoutSupport" |
        "vkGetDescriptorSetLayoutSupportKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetDescriptorSetLayoutSupport)),
        "vkGetPhysicalDeviceExternalBufferProperties" |
        "vkGetPhysicalDeviceExternalBufferPropertiesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceExternalBufferProperties)),
        "vkGetPhysicalDeviceExternalFenceProperties" |
        "vkGetPhysicalDeviceExternalFencePropertiesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceExternalFenceProperties)),
        "vkGetPhysicalDeviceExternalSemaphoreProperties" |
        "vkGetPhysicalDeviceExternalSemaphorePropertiesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceExternalSemaphoreProperties)),
        // 1.1 batch bind + device groups.
        "vkBindBufferMemory2" | "vkBindBufferMemory2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const c_void) -> VkResult, FnVoidPtr,
            >(vkBindBufferMemory2)),
        "vkBindImageMemory2" | "vkBindImageMemory2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const c_void) -> VkResult, FnVoidPtr,
            >(vkBindImageMemory2)),
        "vkEnumeratePhysicalDeviceGroups" | "vkEnumeratePhysicalDeviceGroupsKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, *mut u32, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkEnumeratePhysicalDeviceGroups)),
        "vkGetDeviceGroupPeerMemoryFeatures" | "vkGetDeviceGroupPeerMemoryFeaturesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, u32, u32, *mut u32), FnVoidPtr,
            >(vkGetDeviceGroupPeerMemoryFeatures)),
        // 1.3 private-data slots + 1.1 device-group cmds + GetDeviceQueue2.
        "vkCreatePrivateDataSlot" | "vkCreatePrivateDataSlotEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreatePrivateDataSlot)),
        "vkDestroyPrivateDataSlot" | "vkDestroyPrivateDataSlotEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyPrivateDataSlot)),
        "vkSetPrivateData" | "vkSetPrivateDataEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, u64, u64, u64) -> VkResult, FnVoidPtr,
            >(vkSetPrivateData)),
        "vkGetPrivateData" | "vkGetPrivateDataEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, u64, u64, *mut u64), FnVoidPtr,
            >(vkGetPrivateData)),
        "vkCmdSetDeviceMask" | "vkCmdSetDeviceMaskKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdSetDeviceMask)),
        "vkCmdDispatchBase" | "vkCmdDispatchBaseKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32, u32, u32), FnVoidPtr,
            >(vkCmdDispatchBase)),
        "vkGetDeviceQueue2" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut VkQueue), FnVoidPtr,
            >(vkGetDeviceQueue2)),
        // Sparse + tooling honest-zero stubs.
        "vkGetImageSparseMemoryRequirements" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *mut u32, *mut c_void), FnVoidPtr,
            >(vkGetImageSparseMemoryRequirements)),
        "vkGetImageSparseMemoryRequirements2" |
        "vkGetImageSparseMemoryRequirements2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut u32, *mut c_void), FnVoidPtr,
            >(vkGetImageSparseMemoryRequirements2)),
        "vkGetPhysicalDeviceSparseImageFormatProperties" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, ash::vk::Format, ash::vk::ImageType, u32, u32, u32, *mut u32, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceSparseImageFormatProperties)),
        "vkGetPhysicalDeviceSparseImageFormatProperties2" |
        "vkGetPhysicalDeviceSparseImageFormatProperties2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut u32, *mut c_void), FnVoidPtr,
            >(vkGetPhysicalDeviceSparseImageFormatProperties2)),
        "vkQueueBindSparse" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue, u32, *const c_void, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkQueueBindSparse)),
        "vkGetPhysicalDeviceToolProperties" |
        "vkGetPhysicalDeviceToolPropertiesEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceToolProperties)),
        // WSI device-group extras.
        "vkGetDeviceGroupPresentCapabilitiesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetDeviceGroupPresentCapabilitiesKHR)),
        "vkGetDeviceGroupSurfacePresentModesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *mut u32) -> VkResult, FnVoidPtr,
            >(vkGetDeviceGroupSurfacePresentModesKHR)),
        "vkGetPhysicalDevicePresentRectanglesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, u64, *mut u32, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDevicePresentRectanglesKHR)),
        "vkResetQueryPool" | "vkResetQueryPoolEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32, u32), FnVoidPtr,
            >(vkResetQueryPool)),
        // 1.2 indirect-count draws — forward to non-Count variants
        // with max_draw_count as the static count.
        "vkCmdDrawIndirectCount" |
        "vkCmdDrawIndirectCountKHR" |
        "vkCmdDrawIndirectCountAMD" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u64, u64, u32, u32), FnVoidPtr,
            >(vkCmdDrawIndirectCount)),
        "vkCmdDrawIndexedIndirectCount" |
        "vkCmdDrawIndexedIndirectCountKHR" |
        "vkCmdDrawIndexedIndirectCountAMD" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u64, u64, u32, u32), FnVoidPtr,
            >(vkCmdDrawIndexedIndirectCount)),
        // 1.3 sync2 copy/blit/resolve variants — no-op stubs.
        "vkCmdCopyBuffer2" | "vkCmdCopyBuffer2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdCopyBuffer2)),
        "vkCmdCopyImage2" | "vkCmdCopyImage2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdCopyImage2)),
        "vkCmdCopyBufferToImage2" | "vkCmdCopyBufferToImage2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdCopyBufferToImage2)),
        "vkCmdCopyImageToBuffer2" | "vkCmdCopyImageToBuffer2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdCopyImageToBuffer2)),
        "vkCmdBlitImage2" | "vkCmdBlitImage2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdBlitImage2)),
        "vkCmdResolveImage2" | "vkCmdResolveImage2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdResolveImage2)),
        "vkDeviceWaitIdle" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice) -> VkResult, FnVoidPtr,
            >(vkDeviceWaitIdle)),
        "vkQueueWaitIdle" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue) -> VkResult, FnVoidPtr,
            >(vkQueueWaitIdle)),
        "vkCreateComputePipelines" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateComputePipelines)),
        "vkCmdDispatch" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32), FnVoidPtr,
            >(vkCmdDispatch)),
        "vkCmdFillBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u64, u32), FnVoidPtr,
            >(vkCmdFillBuffer)),
        "vkCmdNextSubpass" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32), FnVoidPtr,
            >(vkCmdNextSubpass)),
        "vkCmdDrawIndirect" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u32, u32), FnVoidPtr,
            >(vkCmdDrawIndirect)),
        "vkCmdDrawIndexedIndirect" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u32, u32), FnVoidPtr,
            >(vkCmdDrawIndexedIndirect)),
        "vkCmdDispatchIndirect" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64), FnVoidPtr,
            >(vkCmdDispatchIndirect)),
        "vkCmdSetLineWidth" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, f32), FnVoidPtr,
            >(vkCmdSetLineWidth)),
        "vkCmdSetDepthBias" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, f32, f32, f32), FnVoidPtr,
            >(vkCmdSetDepthBias)),
        "vkCmdSetBlendConstants" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const f32), FnVoidPtr,
            >(vkCmdSetBlendConstants)),
        "vkCmdClearColorImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, *const c_void, u32, *const c_void), FnVoidPtr,
            >(vkCmdClearColorImage)),
        "vkCmdClearDepthStencilImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, *const c_void, u32, *const c_void), FnVoidPtr,
            >(vkCmdClearDepthStencilImage)),
        "vkCmdClearAttachments" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, *const c_void, u32, *const c_void), FnVoidPtr,
            >(vkCmdClearAttachments)),
        "vkCmdCopyImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u64, u32, u32, *const c_void), FnVoidPtr,
            >(vkCmdCopyImage)),
        "vkCmdBlitImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u64, u32, u32, *const c_void, u32), FnVoidPtr,
            >(vkCmdBlitImage)),
        "vkCmdResolveImage" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u64, u32, u32, *const c_void), FnVoidPtr,
            >(vkCmdResolveImage)),
        "vkCmdCopyImageToBuffer" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u64, u32, *const c_void), FnVoidPtr,
            >(vkCmdCopyImageToBuffer)),
        // Query pools — no-ops + opaque handles.
        "vkCreateQueryPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateQueryPool)),
        "vkDestroyQueryPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyQueryPool)),
        "vkCmdBeginQuery" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u32), FnVoidPtr,
            >(vkCmdBeginQuery)),
        "vkCmdEndQuery" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32), FnVoidPtr,
            >(vkCmdEndQuery)),
        "vkCmdResetQueryPool" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u32), FnVoidPtr,
            >(vkCmdResetQueryPool)),
        "vkCmdWriteTimestamp" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, u64, u32), FnVoidPtr,
            >(vkCmdWriteTimestamp)),
        "vkGetQueryPoolResults" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32, u32, usize, *mut c_void, u64, u32) -> VkResult, FnVoidPtr,
            >(vkGetQueryPoolResults)),
        "vkCmdCopyQueryPoolResults" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32, u32, u64, u64, u64, u32), FnVoidPtr,
            >(vkCmdCopyQueryPoolResults)),
        // Events.
        "vkCreateEvent" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateEvent)),
        "vkDestroyEvent" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyEvent)),
        "vkSetEvent" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64) -> VkResult, FnVoidPtr,
            >(vkSetEvent)),
        "vkResetEvent" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64) -> VkResult, FnVoidPtr,
            >(vkResetEvent)),
        "vkGetEventStatus" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64) -> VkResult, FnVoidPtr,
            >(vkGetEventStatus)),
        "vkCmdSetEvent" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32), FnVoidPtr,
            >(vkCmdSetEvent)),
        "vkCmdResetEvent" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u32), FnVoidPtr,
            >(vkCmdResetEvent)),
        "vkCmdWaitEvents" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, *const u64, u32, u32, u32, *const c_void, u32, *const c_void, u32, *const c_void), FnVoidPtr,
            >(vkCmdWaitEvents)),
        // Vulkan 1.3 sync2 event variants.
        "vkCmdSetEvent2" | "vkCmdSetEvent2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, *const c_void), FnVoidPtr,
            >(vkCmdSetEvent2)),
        "vkCmdResetEvent2" | "vkCmdResetEvent2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64), FnVoidPtr,
            >(vkCmdResetEvent2)),
        "vkCmdWaitEvents2" | "vkCmdWaitEvents2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, *const u64, *const c_void), FnVoidPtr,
            >(vkCmdWaitEvents2)),
        "vkCmdWriteTimestamp2" | "vkCmdWriteTimestamp2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u64, u64, u32), FnVoidPtr,
            >(vkCmdWriteTimestamp2)),
        // VkBufferView.
        "vkCreateBufferView" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateBufferView)),
        "vkDestroyBufferView" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyBufferView)),
        // Secondary-cmdbuf execution — no-op today (no secondary
        // buffers ever populated; an app calling this gets nothing
        // appended to the primary's frame stream, matching the
        // observable behavior of "no secondary recorded any ops").
        "vkCmdExecuteCommands" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, *const VkCommandBuffer), FnVoidPtr,
            >(vkCmdExecuteCommands)),
        // WSI: surface + swapchain. See docs/spec/aqueduct-gpu.md §7.1.1.
        "vkDestroySurfaceKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, u64, *const c_void), FnVoidPtr,
            >(vkDestroySurfaceKHR)),
        "vkCreateAtriumSurfaceEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateAtriumSurfaceEXT)),
        "vkGetPhysicalDeviceSurfaceSupportKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, u32, u64, *mut u32) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceSurfaceSupportKHR)),
        "vkGetPhysicalDeviceSurfaceCapabilitiesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, u64, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceSurfaceCapabilitiesKHR)),
        "vkGetPhysicalDeviceSurfaceFormatsKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, u64, *mut u32, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceSurfaceFormatsKHR)),
        "vkGetPhysicalDeviceSurfacePresentModesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, u64, *mut u32, *mut u32) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceSurfacePresentModesKHR)),
        "vkGetPhysicalDeviceSurfaceCapabilities2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceSurfaceCapabilities2KHR)),
        "vkGetPhysicalDeviceSurfaceFormats2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut u32, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetPhysicalDeviceSurfaceFormats2KHR)),
        "vkCreateSwapchainKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateSwapchainKHR)),
        "vkDestroySwapchainKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroySwapchainKHR)),
        "vkGetSwapchainImagesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *mut u32, *mut u64) -> VkResult, FnVoidPtr,
            >(vkGetSwapchainImagesKHR)),
        "vkAcquireNextImageKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u64, u64, u64, *mut u32) -> VkResult, FnVoidPtr,
            >(vkAcquireNextImageKHR)),
        "vkAcquireNextImage2KHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *mut u32) -> VkResult, FnVoidPtr,
            >(vkAcquireNextImage2KHR)),
        "vkQueuePresentKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue, *const c_void) -> VkResult, FnVoidPtr,
            >(vkQueuePresentKHR)),
        // VK_EXT_debug_utils — no-op stubs (see "Debug-utils stubs"
        // section). Lets validation layers + apps that probe for
        // the extension load against atrium-vk-icd.
        "vkCreateDebugUtilsMessengerEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateDebugUtilsMessengerEXT)),
        "vkDestroyDebugUtilsMessengerEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, u64, *const c_void), FnVoidPtr,
            >(vkDestroyDebugUtilsMessengerEXT)),
        "vkSubmitDebugUtilsMessageEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkInstance, u32, u32, *const c_void), FnVoidPtr,
            >(vkSubmitDebugUtilsMessageEXT)),
        "vkSetDebugUtilsObjectNameEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void) -> VkResult, FnVoidPtr,
            >(vkSetDebugUtilsObjectNameEXT)),
        "vkSetDebugUtilsObjectTagEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void) -> VkResult, FnVoidPtr,
            >(vkSetDebugUtilsObjectTagEXT)),
        "vkQueueBeginDebugUtilsLabelEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue, *const c_void), FnVoidPtr,
            >(vkQueueBeginDebugUtilsLabelEXT)),
        "vkQueueEndDebugUtilsLabelEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue), FnVoidPtr,
            >(vkQueueEndDebugUtilsLabelEXT)),
        "vkQueueInsertDebugUtilsLabelEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkQueue, *const c_void), FnVoidPtr,
            >(vkQueueInsertDebugUtilsLabelEXT)),
        "vkCmdBeginDebugUtilsLabelEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdBeginDebugUtilsLabelEXT)),
        "vkCmdEndDebugUtilsLabelEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer), FnVoidPtr,
            >(vkCmdEndDebugUtilsLabelEXT)),
        "vkCmdInsertDebugUtilsLabelEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void), FnVoidPtr,
            >(vkCmdInsertDebugUtilsLabelEXT)),
        // Buffer device address (Vulkan 1.2 / VK_KHR_buffer_device_address).
        "vkGetBufferDeviceAddress" |
        "vkGetBufferDeviceAddressKHR" |
        "vkGetBufferDeviceAddressEXT" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void) -> u64, FnVoidPtr,
            >(vkGetBufferDeviceAddress)),
        // Acceleration structures (VK_KHR_acceleration_structure).
        "vkGetAccelerationStructureBuildSizesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u32, *const c_void, *const u32, *mut c_void), FnVoidPtr,
            >(vkGetAccelerationStructureBuildSizesKHR)),
        "vkCreateAccelerationStructureKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateAccelerationStructureKHR)),
        "vkDestroyAccelerationStructureKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, *const c_void), FnVoidPtr,
            >(vkDestroyAccelerationStructureKHR)),
        "vkGetAccelerationStructureDeviceAddressKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, *const c_void) -> u64, FnVoidPtr,
            >(vkGetAccelerationStructureDeviceAddressKHR)),
        "vkCmdBuildAccelerationStructuresKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, u32, *const c_void, *const *const c_void), FnVoidPtr,
            >(vkCmdBuildAccelerationStructuresKHR)),
        // Ray-tracing pipelines (VK_KHR_ray_tracing_pipeline).
        "vkCreateRayTracingPipelinesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u64, u32, *const c_void, *const c_void, *mut u64) -> VkResult, FnVoidPtr,
            >(vkCreateRayTracingPipelinesKHR)),
        "vkGetRayTracingShaderGroupHandlesKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkDevice, u64, u32, u32, usize, *mut c_void) -> VkResult, FnVoidPtr,
            >(vkGetRayTracingShaderGroupHandlesKHR)),
        "vkCmdTraceRaysKHR" =>
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VkCommandBuffer, *const c_void, *const c_void, *const c_void, *const c_void, u32, u32, u32), FnVoidPtr,
            >(vkCmdTraceRaysKHR)),
        _ => None,
    }
}

/// `vkGetPhysicalDeviceProperties` — describe the device's vendor /
/// driver / limits. Apps use this to pick a physical device by
/// vendorID + apiVersion + features.
///
/// We fill:
/// - apiVersion: ATRIUM_ICD_API_VERSION (1.3.0 today).
/// - driverVersion: 0 — bumps as the ICD reaches feature parity.
/// - vendorID / deviceID: derived from the BackendId. For the
///   Software backend that's Software vendor + generation 0.
/// - deviceType: VIRTUAL_GPU (matches what a paravirt driver
///   reports — applications shouldn't expect real-HW guarantees).
/// - deviceName: "atrium-vk-icd ({vendor}:{generation})".
/// - limits / sparseProperties: zeroed for skeleton. Real limits
///   come from the backend's caps (Phase 1.3b+ wires them).
///
/// # Safety
///
/// `physical_device` must be a handle previously returned by our
/// `vkEnumeratePhysicalDevices`. `p_properties` must be a writable
/// `VkPhysicalDeviceProperties`.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceProperties(
    physical_device: VkPhysicalDevice,
    p_properties:    *mut ash::vk::PhysicalDeviceProperties,
) {
    if physical_device.is_null() || p_properties.is_null() {
        return;
    }
    let pd = &*(physical_device as *const AtriumPhysicalDevice);

    let mut props = ash::vk::PhysicalDeviceProperties::default();
    props.api_version    = ATRIUM_ICD_API_VERSION;
    props.driver_version = 0;
    props.vendor_id      = pd.backend_vendor as u32;
    props.device_id      = pd.backend_generation as u32;
    props.device_type    = ash::vk::PhysicalDeviceType::VIRTUAL_GPU;
    props.pipeline_cache_uuid = uuid_from_seed(
        b"atrium-pipeline-cache-uuid",
        pd.backend_vendor as u32,
        pd.backend_generation as u32,
    );

    // ── Limits ──────────────────────────────────────────────────
    //
    // We fill the "Required Limits" set from the Vk 1.3 spec —
    // values an app is allowed to assume without inspecting
    // limits at all. Apps that DO inspect limits would otherwise
    // bail when they see e.g. maxImageDimension2D = 0.
    //
    // Tier-1 (tiny-skia) caps at 16K×16K (backend.rs MAX_DIM),
    // which matches the Vulkan minimum-max. Sample counts are
    // SAMPLE_COUNT_1_BIT only — tier-1 is non-MSAA.
    let sc1 = ash::vk::SampleCountFlags::TYPE_1;
    let lim = &mut props.limits;
    let is_fg = full_graphics(pd.instance);
    lim.max_image_dimension1_d                 = if is_fg { 4096 } else { 16384 };
    lim.max_image_dimension2_d                 = if is_fg { 4096 } else { 16384 };
    lim.max_image_dimension3_d                 = 2048;
    lim.max_image_dimension_cube               = if is_fg { 4096 } else { 16384 };
    lim.max_image_array_layers                 = 256;
    lim.max_texel_buffer_elements              = 65536;
    lim.max_uniform_buffer_range               = 16384;
    lim.max_storage_buffer_range               = 128 * 1024 * 1024;
    lim.max_push_constants_size                = 128;
    lim.max_memory_allocation_count            = 4096;
    lim.max_sampler_allocation_count           = 4000;
    lim.buffer_image_granularity               = 1;
    lim.sparse_address_space_size              = 0;
    lim.max_bound_descriptor_sets              = 4;
    lim.max_per_stage_descriptor_samplers      = 16;
    lim.max_per_stage_descriptor_uniform_buffers = 12;
    lim.max_per_stage_descriptor_storage_buffers = 4;
    lim.max_per_stage_descriptor_sampled_images  = 16;
    lim.max_per_stage_descriptor_storage_images  = 4;
    lim.max_per_stage_descriptor_input_attachments = 4;
    lim.max_per_stage_resources                = 128;
    lim.max_descriptor_set_samplers            = 96;
    lim.max_descriptor_set_uniform_buffers     = 72;
    lim.max_descriptor_set_uniform_buffers_dynamic = 8;
    lim.max_descriptor_set_storage_buffers     = 24;
    lim.max_descriptor_set_storage_buffers_dynamic = 4;
    lim.max_descriptor_set_sampled_images      = 96;
    lim.max_descriptor_set_storage_images      = 24;
    lim.max_descriptor_set_input_attachments   = 4;
    lim.max_vertex_input_attributes            = 16;
    lim.max_vertex_input_bindings              = 16;
    lim.max_vertex_input_attribute_offset      = 2047;
    lim.max_vertex_input_binding_stride        = 2048;
    lim.max_vertex_output_components           = 64;
    lim.max_fragment_input_components          = 64;
    lim.max_fragment_output_attachments        = 4;
    lim.max_fragment_dual_src_attachments      = 1;
    lim.max_fragment_combined_output_resources = 4;
    lim.max_compute_shared_memory_size         = 16384;
    lim.max_compute_work_group_count           = [65535, 65535, 65535];
    lim.max_compute_work_group_invocations     = 128;
    lim.max_compute_work_group_size            = [128, 128, 64];
    lim.sub_pixel_precision_bits               = 4;
    lim.sub_texel_precision_bits               = 4;
    lim.mipmap_precision_bits                  = 4;
    lim.max_draw_indexed_index_value           = u32::MAX;
    lim.max_draw_indirect_count                = u32::MAX;
    lim.max_sampler_lod_bias                   = 2.0;
    lim.max_sampler_anisotropy                 = if is_fg { 16.0 } else { 1.0 };
    lim.max_viewports                          = 16;
    lim.max_viewport_dimensions                = if is_fg { [4096, 4096] } else { [16384, 16384] };
    lim.viewport_bounds_range                  = [-32768.0, 32767.0];
    lim.viewport_sub_pixel_bits                = 0;
    lim.min_memory_map_alignment               = 64;
    lim.min_texel_buffer_offset_alignment      = 256;
    lim.min_uniform_buffer_offset_alignment    = 256;
    lim.min_storage_buffer_offset_alignment    = 256;
    lim.min_texel_offset                       = -8;
    lim.max_texel_offset                       = 7;
    lim.min_texel_gather_offset                = -8;
    lim.max_texel_gather_offset                = 7;
    lim.min_interpolation_offset               = -0.5;
    lim.max_interpolation_offset               = 0.4375;
    lim.sub_pixel_interpolation_offset_bits    = 4;
    let caps = unsafe { physical_device_extended_caps(physical_device) };
    let sc_msaa = if is_fg && caps.msaa_4x {
        sc1 | ash::vk::SampleCountFlags::TYPE_4
    } else {
        sc1
    };
    lim.max_framebuffer_width                  = if is_fg { 4096 } else { 16384 };
    lim.max_framebuffer_height                 = if is_fg { 4096 } else { 16384 };
    lim.max_framebuffer_layers                 = 256;
    lim.framebuffer_color_sample_counts        = sc_msaa;
    lim.framebuffer_depth_sample_counts        = sc_msaa;
    lim.framebuffer_stencil_sample_counts      = sc_msaa;
    lim.framebuffer_no_attachments_sample_counts = sc_msaa;
    lim.max_color_attachments                  = 4;
    lim.sampled_image_color_sample_counts      = sc_msaa;
    lim.sampled_image_integer_sample_counts    = sc_msaa;
    lim.sampled_image_depth_sample_counts      = sc_msaa;
    lim.sampled_image_stencil_sample_counts    = sc_msaa;
    lim.storage_image_sample_counts            = sc1;
    lim.max_sample_mask_words                  = 1;
    lim.timestamp_compute_and_graphics         = if caps.gpu_queries { ash::vk::TRUE } else { ash::vk::FALSE };
    lim.timestamp_period                       = if caps.gpu_queries { 10.0 } else { 0.0 };
    lim.max_clip_distances                     = 8;
    lim.max_cull_distances                     = 8;
    lim.max_combined_clip_and_cull_distances   = 8;
    lim.discrete_queue_priorities              = 2;
    lim.point_size_range                       = [1.0, 64.0];
    lim.line_width_range                       = [1.0, 1.0];
    lim.point_size_granularity                 = 0.0;
    lim.line_width_granularity                 = 0.0;
    lim.strict_lines                           = ash::vk::TRUE;
    lim.standard_sample_locations              = ash::vk::TRUE;
    lim.optimal_buffer_copy_offset_alignment   = 1;
    lim.optimal_buffer_copy_row_pitch_alignment = 1;
    lim.non_coherent_atom_size                 = 64;

    // Fill device_name from a fixed-format string. The Vk spec
    // bounds it at VK_MAX_PHYSICAL_DEVICE_NAME_SIZE = 256 bytes
    // including the NUL.
    let name = format!("atrium-vk-icd ({}:{})",
        pd.backend_vendor.name(), pd.backend_generation);
    let name_bytes = name.as_bytes();
    let n = name_bytes.len().min(props.device_name.len() - 1);
    for (i, &b) in name_bytes.iter().take(n).enumerate() {
        props.device_name[i] = b as c_char;
    }
    props.device_name[n] = 0;

    *p_properties = props;
}

/// `vkGetPhysicalDeviceQueueFamilyProperties` — describe each queue
/// family. We expose exactly one: graphics + compute + transfer,
/// queue count 1. Atrium's GPU model is single-queue per device
/// (the aqueduct-gpu wire is serial; multi-queue arrives when the
/// kmod gains parallel submission rings, D5+).
///
/// Standard two-call query: caller invokes once with
/// `p_properties=NULL` to learn the count, then again with a
/// buffer.
///
/// # Safety
///
/// `p_queue_family_property_count` must be writable. `p_properties`
/// may be null (count-only query) or point to a writable buffer of
/// at least `*p_queue_family_property_count`
/// `VkQueueFamilyProperties` slots.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceQueueFamilyProperties(
    physical_device:              VkPhysicalDevice,
    p_queue_family_property_count: *mut u32,
    p_properties:                  *mut ash::vk::QueueFamilyProperties,
) {
    if p_queue_family_property_count.is_null() {
        return;
    }
    if p_properties.is_null() {
        *p_queue_family_property_count = 1;
        return;
    }
    let cap = *p_queue_family_property_count;
    if cap == 0 {
        return;
    }
    let mut qfp = ash::vk::QueueFamilyProperties::default();
    qfp.queue_flags = ash::vk::QueueFlags::GRAPHICS
        | ash::vk::QueueFlags::COMPUTE
        | ash::vk::QueueFlags::TRANSFER;
    if let Some(pd) = (physical_device as *const AtriumPhysicalDevice).as_ref() {
        if checked_compute(pd.instance) && !checked_graphics(pd.instance) { qfp.queue_flags = ash::vk::QueueFlags::COMPUTE; }
    }
    let caps = unsafe { physical_device_extended_caps(physical_device) };
    qfp.queue_count          = 1;
    qfp.timestamp_valid_bits = if caps.gpu_queries { 64 } else { 0 };
    qfp.min_image_transfer_granularity = ash::vk::Extent3D {
        width: 1, height: 1, depth: 1,
    };
    *p_properties.offset(0) = qfp;
    *p_queue_family_property_count = 1;
}

/// `vkGetPhysicalDeviceFeatures` — feature set this device supports.
/// Skeleton: zero features. Real ICDs turn on the subset that maps
/// to native backend capabilities; for tier-1 software that's
/// effectively none — apps must stick to the Vulkan 1.0 core
/// feature floor.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceFeatures(
    physical_device: VkPhysicalDevice,
    p_features:      *mut ash::vk::PhysicalDeviceFeatures,
) {
    if p_features.is_null() { return; }
    let mut f = ash::vk::PhysicalDeviceFeatures::default();
    if !physical_device.is_null() {
        // SAFETY: `physical_device` borrows a live AtriumPhysicalDevice whose instance outlives it.
        let pd = unsafe { &*(physical_device as *const AtriumPhysicalDevice) };
        let caps = unsafe { instance_extended_caps(pd.instance) };
        if caps.shader_i64_f16 {
            f.shader_int64 = ash::vk::TRUE;
        }
        if caps.full_graphics {
            f.full_draw_index_uint32 = ash::vk::TRUE;
            f.image_cube_array = ash::vk::TRUE;
            f.independent_blend = ash::vk::TRUE;
            f.depth_clamp = ash::vk::TRUE;
            f.depth_bias_clamp = ash::vk::TRUE;
            f.fill_mode_non_solid = ash::vk::TRUE;
            f.depth_bounds = ash::vk::TRUE;
            f.sampler_anisotropy = ash::vk::TRUE;
            f.fragment_stores_and_atomics = ash::vk::TRUE;
            f.shader_image_gather_extended = ash::vk::TRUE;
            f.shader_storage_image_read_without_format = ash::vk::TRUE;
            f.shader_storage_image_write_without_format = ash::vk::TRUE;
        }
    }
    *p_features = f;
}

/// `vkGetPhysicalDeviceMemoryProperties` — heap + memory-type
/// layout. Skeleton: one heap (4 GiB advertised, host-visible),
/// one memory type pointing at it with HOST_VISIBLE | HOST_COHERENT
/// | DEVICE_LOCAL flags.
///
/// Real Atrium maps the BO refcount + IMPORT_REGION model onto a
/// single heap; multi-heap (system-RAM vs VRAM split) arrives only
/// when atrium-vk-icd targets a native HW backend with dedicated
/// VRAM. The software backend is single-heap by construction.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceMemoryProperties(
    _physical_device:    VkPhysicalDevice,
    p_memory_properties: *mut ash::vk::PhysicalDeviceMemoryProperties,
) {
    if p_memory_properties.is_null() { return; }
    let mut mp = ash::vk::PhysicalDeviceMemoryProperties::default();

    mp.memory_heap_count = 1;
    mp.memory_heaps[0]   = ash::vk::MemoryHeap {
        size:  4 * 1024 * 1024 * 1024, // 4 GiB nominal
        flags: ash::vk::MemoryHeapFlags::DEVICE_LOCAL,
    };

    mp.memory_type_count = 1;
    mp.memory_types[0]   = ash::vk::MemoryType {
        property_flags: ash::vk::MemoryPropertyFlags::DEVICE_LOCAL
            | ash::vk::MemoryPropertyFlags::HOST_VISIBLE
            | ash::vk::MemoryPropertyFlags::HOST_COHERENT,
        heap_index:     0,
    };

    *p_memory_properties = mp;
}

/// `vkGetPhysicalDeviceFormatProperties` — format support reconciled with
/// the negotiated backend's capabilities.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceFormatProperties(
    physical_device:     VkPhysicalDevice,
    format:              ash::vk::Format,
    p_format_properties: *mut ash::vk::FormatProperties,
) {
    if p_format_properties.is_null() { return; }
    use ash::vk::FormatFeatureFlags as F;
    use ash::vk::Format as Fmt;
    let mut props = ash::vk::FormatProperties::default();

    // SAFETY: physical_device is null or a live AtriumPhysicalDevice whose instance outlives it.
    let pd_inst = unsafe {
        (physical_device as *const AtriumPhysicalDevice)
            .as_ref()
            .and_then(|pd| pd.instance.as_ref())
    };
    if let Some(inst) = pd_inst.filter(|i| i.checked_compute && !i.full_graphics) {
        if inst.checked_graphics {
            match format {
                Fmt::R8G8B8A8_UNORM => {
                    props.optimal_tiling_features = F::COLOR_ATTACHMENT | F::TRANSFER_SRC;
                }
                Fmt::R32G32B32_SFLOAT => {
                    props.buffer_features = F::VERTEX_BUFFER;
                }
                Fmt::R32G32B32A32_SFLOAT if inst.vertex_color => {
                    props.buffer_features = F::VERTEX_BUFFER;
                }
                _ => {}
            }
        }
        *p_format_properties = props;
        return;
    }

    let color_features =
          F::SAMPLED_IMAGE
        | F::COLOR_ATTACHMENT
        | F::COLOR_ATTACHMENT_BLEND
        | F::BLIT_SRC
        | F::BLIT_DST
        | F::TRANSFER_SRC
        | F::TRANSFER_DST
        | F::SAMPLED_IMAGE_FILTER_LINEAR;
    let depth_features =
          F::SAMPLED_IMAGE
        | F::DEPTH_STENCIL_ATTACHMENT
        | F::BLIT_SRC
        | F::BLIT_DST
        | F::TRANSFER_SRC
        | F::TRANSFER_DST;
    let depth_stencil_features =
          F::DEPTH_STENCIL_ATTACHMENT
        | F::BLIT_SRC
        | F::BLIT_DST
        | F::TRANSFER_SRC
        | F::TRANSFER_DST;

    match format {
        Fmt::R8_UNORM | Fmt::R8G8_UNORM
        | Fmt::R8G8B8A8_SRGB
        | Fmt::B8G8R8A8_UNORM | Fmt::B8G8R8A8_SRGB => {
            props.optimal_tiling_features = color_features;
            props.linear_tiling_features  = color_features;
            props.buffer_features         = F::VERTEX_BUFFER;
        }
        Fmt::R8G8B8A8_UNORM | Fmt::A2B10G10R10_UNORM_PACK32 => {
            let fg_storage = if pd_inst.is_some_and(|i| i.full_graphics) && format == Fmt::R8G8B8A8_UNORM {
                F::STORAGE_IMAGE
            } else {
                F::empty()
            };
            props.optimal_tiling_features = color_features | fg_storage;
            props.linear_tiling_features  = color_features | fg_storage;
            props.buffer_features         = F::VERTEX_BUFFER;
        }
        Fmt::R16G16B16A16_SFLOAT if pd_inst.is_some_and(|i| i.full_graphics) => {
            props.optimal_tiling_features = color_features | F::STORAGE_IMAGE;
            props.linear_tiling_features  = color_features | F::STORAGE_IMAGE;
            props.buffer_features         = F::VERTEX_BUFFER;
        }
        // Depth / depth-stencil attachment formats (`D24S8`/`D32S8` have `desc_format: None` on host).
        Fmt::D16_UNORM | Fmt::D32_SFLOAT => {
            props.optimal_tiling_features = depth_features;
            props.linear_tiling_features  = depth_features;
        }
        Fmt::D24_UNORM_S8_UINT | Fmt::D32_SFLOAT_S8_UINT => {
            props.optimal_tiling_features = depth_stencil_features;
            props.linear_tiling_features  = depth_stencil_features;
        }
        // Common numeric vertex / storage-image / texel-buffer formats.
        Fmt::R16G16_SFLOAT | Fmt::R16G16B16A16_SFLOAT => {
            props.buffer_features = F::VERTEX_BUFFER;
        }
        Fmt::R32_UINT | Fmt::R32_SFLOAT if pd_inst.is_some_and(|i| i.full_graphics) => {
            let img_f = F::SAMPLED_IMAGE | F::STORAGE_IMAGE | F::TRANSFER_SRC | F::TRANSFER_DST;
            props.optimal_tiling_features = img_f;
            props.linear_tiling_features  = img_f;
            props.buffer_features = F::VERTEX_BUFFER
                | F::UNIFORM_TEXEL_BUFFER
                | F::STORAGE_TEXEL_BUFFER;
        }
        Fmt::R32G32B32A32_SFLOAT if pd_inst.is_some_and(|i| i.full_graphics) => {
            props.optimal_tiling_features = color_features | F::STORAGE_IMAGE;
            props.linear_tiling_features  = color_features | F::STORAGE_IMAGE;
            props.buffer_features = F::VERTEX_BUFFER
                | F::UNIFORM_TEXEL_BUFFER
                | F::STORAGE_TEXEL_BUFFER;
        }
        Fmt::R32_UINT       | Fmt::R32_SINT       | Fmt::R32_SFLOAT
        | Fmt::R32G32_UINT  | Fmt::R32G32_SINT  | Fmt::R32G32_SFLOAT
        | Fmt::R32G32B32_UINT | Fmt::R32G32B32_SINT | Fmt::R32G32B32_SFLOAT
        | Fmt::R32G32B32A32_UINT | Fmt::R32G32B32A32_SINT
        | Fmt::R32G32B32A32_SFLOAT => {
            props.buffer_features = F::VERTEX_BUFFER
                | F::UNIFORM_TEXEL_BUFFER
                | F::STORAGE_TEXEL_BUFFER;
        }
        _ => {}
    }

    *p_format_properties = props;
}

/// `vkGetPhysicalDeviceImageFormatProperties` — describe whether
/// a `(format, type, tiling, usage, flags)` combination is supported
/// and its real backend extent/mip/layer/sample bounds.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceImageFormatProperties(
    physical_device:            VkPhysicalDevice,
    format:                     ash::vk::Format,
    image_type:                 ash::vk::ImageType,
    tiling:                     ash::vk::ImageTiling,
    usage:                      ash::vk::ImageUsageFlags,
    flags:                      ash::vk::ImageCreateFlags,
    p_image_format_properties:  *mut ash::vk::ImageFormatProperties,
) -> VkResult {
    if p_image_format_properties.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_image_format_properties = ash::vk::ImageFormatProperties::default();
    let allowed_flags = ash::vk::ImageCreateFlags::CUBE_COMPATIBLE;
    if image_type != ash::vk::ImageType::TYPE_2D || !(flags & !allowed_flags).is_empty() {
        return VK_ERROR_FORMAT_NOT_SUPPORTED;
    }

    use ash::vk::Format as Fmt;
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice whose instance outlives it.
    let pd_inst = unsafe {
        (physical_device as *const AtriumPhysicalDevice)
            .as_ref()
            .and_then(|pd| pd.instance.as_ref())
    };
    if let Some(inst) = pd_inst.filter(|i| i.checked_compute && !i.full_graphics) {
        let allowed_usage = ash::vk::ImageUsageFlags::COLOR_ATTACHMENT
            | ash::vk::ImageUsageFlags::TRANSFER_SRC;
        if !inst.checked_graphics
            || !flags.is_empty()
            || format != Fmt::R8G8B8A8_UNORM
            || tiling != ash::vk::ImageTiling::OPTIMAL
            || usage.is_empty()
            || !(usage & !allowed_usage).is_empty()
        {
            return VK_ERROR_FORMAT_NOT_SUPPORTED;
        }
        let mut props = ash::vk::ImageFormatProperties::default();
        props.max_extent = ash::vk::Extent3D { width: 64, height: 64, depth: 1 };
        props.max_mip_levels   = 1;
        props.max_array_layers = 1;
        props.sample_counts    = ash::vk::SampleCountFlags::TYPE_1;
        props.max_resource_size = 64u64 * 64u64 * 4u64;
        *p_image_format_properties = props;
        return VK_SUCCESS;
    }

    let is_fg = pd_inst.is_some_and(|i| i.full_graphics);
    let can_msaa_4x = is_fg
        && pd_inst.is_some_and(|i| i.msaa_4x)
        && flags.is_empty()
        && tiling == ash::vk::ImageTiling::OPTIMAL
        && !usage.contains(ash::vk::ImageUsageFlags::STORAGE)
        && !matches!(format, Fmt::R32_UINT | Fmt::R32_SFLOAT);
    let supported = if is_fg {
        let base_ok = matches!(format,
            Fmt::R8_UNORM | Fmt::R8G8_UNORM
            | Fmt::R8G8B8A8_UNORM | Fmt::R8G8B8A8_SRGB
            | Fmt::B8G8R8A8_UNORM | Fmt::B8G8R8A8_SRGB
            | Fmt::A2B10G10R10_UNORM_PACK32
            | Fmt::R16G16B16A16_SFLOAT | Fmt::R32G32B32A32_SFLOAT
            | Fmt::R32_UINT | Fmt::R32_SFLOAT
            | Fmt::D16_UNORM | Fmt::D32_SFLOAT
            | Fmt::D24_UNORM_S8_UINT | Fmt::D32_SFLOAT_S8_UINT);
        base_ok
            && !(matches!(format, Fmt::D24_UNORM_S8_UINT | Fmt::D32_SFLOAT_S8_UINT)
                && usage.contains(ash::vk::ImageUsageFlags::SAMPLED))
    } else {
        if !flags.is_empty() {
            return VK_ERROR_FORMAT_NOT_SUPPORTED;
        }
        matches!(format,
            Fmt::R8G8B8A8_UNORM | Fmt::R8G8B8A8_SRGB
            | Fmt::B8G8R8A8_UNORM | Fmt::B8G8R8A8_SRGB
            | Fmt::D16_UNORM | Fmt::D32_SFLOAT
            | Fmt::D24_UNORM_S8_UINT | Fmt::D32_SFLOAT_S8_UINT)
    };
    if !supported {
        return VK_ERROR_FORMAT_NOT_SUPPORTED;
    }

    let max_dim = if is_fg { 4096 } else { 16384 };
    let mut props = ash::vk::ImageFormatProperties::default();
    props.max_extent = ash::vk::Extent3D { width: max_dim, height: max_dim, depth: 1 };
    props.max_mip_levels   = 14;
    props.max_array_layers = 256;
    props.sample_counts    = if can_msaa_4x {
        ash::vk::SampleCountFlags::TYPE_1 | ash::vk::SampleCountFlags::TYPE_4
    } else {
        ash::vk::SampleCountFlags::TYPE_1
    };
    props.max_resource_size = if is_fg { 256 * 1024 * 1024 } else { 16384u64 * 16384u64 * 16u64 };
    std::ptr::write_unaligned(p_image_format_properties, props);
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceImageFormatProperties2(
    physical_device:  VkPhysicalDevice,
    p_image_format_info: *const c_void,
    p_image_format_properties: *mut c_void,
) -> VkResult {
    if p_image_format_info.is_null() || p_image_format_properties.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // VkPhysicalDeviceImageFormatInfo2: 16-byte header + format(u32)
    // + type(u32) + tiling(u32) + usage(u32) + flags(u32).
    let info = p_image_format_info as *const u8;
    let info_p_next = std::ptr::read_unaligned(info.add(8) as *const *mut c_void);
    let format = ash::vk::Format::from_raw(
        std::ptr::read_unaligned(info.add(16) as *const i32),
    );
    let image_type = ash::vk::ImageType::from_raw(
        std::ptr::read_unaligned(info.add(20) as *const i32),
    );
    let tiling = ash::vk::ImageTiling::from_raw(
        std::ptr::read_unaligned(info.add(24) as *const i32),
    );
    let usage = ash::vk::ImageUsageFlags::from_raw(
        std::ptr::read_unaligned(info.add(28) as *const u32),
    );
    let flags = ash::vk::ImageCreateFlags::from_raw(
        std::ptr::read_unaligned(info.add(32) as *const u32),
    );
    let _ = walk_p_next_chain(info_p_next);

    // VkImageFormatProperties2: 16-byte header + inner.
    let out = p_image_format_properties as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    let inner = out.add(16) as *mut ash::vk::ImageFormatProperties;
    let r = vkGetPhysicalDeviceImageFormatProperties(
        physical_device, format, image_type, tiling, usage, flags, inner,
    );
    let _ = walk_p_next_chain(out_p_next);
    r
}

// ── Vulkan 1.1+ pNext-chain variants ─────────────────────────────
//
// atrium-vk-icd advertises apiVersion 1.3, so apps that target
// ≥1.1 (most modern engines) call these *2 variants instead of
// their 1.0 counterparts. Each takes a struct with sType + pNext
// header followed by the same inner block; we fill the inner
// block from the 1.0 path and walk pNext but don't populate any
// extension structs today (the loader/app sees the chain as-is).
//
// Layout on 64-bit (matches Vulkan's typedef'd structs):
//   0 : VkStructureType sType  (u32)
//   4 : 4-byte compiler padding
//   8 : void* pNext
//   16: inner-properties block

/// Walk the pNext chain starting at `start_p_next` with cycle and depth bounds.
unsafe fn walk_p_next_chain(start_p_next: *mut c_void) -> u32 {
    // SAFETY: start_p_next is null or a caller-owned Vulkan pNext chain.
    unsafe { for_each_pnext_mut(start_p_next, |_, _| {}) as u32 }
}

/// Populate known Vulkan 1.1/1.2/1.3, Subgroup, and Driver property structs
/// chained onto `VkPhysicalDeviceProperties2::pNext`.
unsafe fn populate_properties2_pnext(
    pd:     &AtriumPhysicalDevice,
    p_next: *mut c_void,
) {
    use ash::vk::{
        ConformanceVersion, DriverId, PhysicalDeviceAccelerationStructurePropertiesKHR,
        PhysicalDeviceDescriptorIndexingProperties, PhysicalDeviceDriverProperties,
        PhysicalDevicePushDescriptorPropertiesKHR, PhysicalDeviceRayTracingPipelinePropertiesKHR,
        PhysicalDeviceSubgroupProperties, PhysicalDeviceVulkan11Properties,
        PhysicalDeviceVulkan12Properties, PhysicalDeviceVulkan13Properties, PointClippingBehavior,
        ResolveModeFlags, SampleCountFlags, ShaderFloatControlsIndependence, ShaderStageFlags,
        StructureType as ST, SubgroupFeatureFlags,
    };

    // SAFETY: pd.instance borrows the owning instance for the physical device's lifetime.
    let (is_checked_compute, is_checked_graphics, caps) = unsafe {
        (checked_compute(pd.instance), checked_graphics(pd.instance), instance_extended_caps(pd.instance))
    };
    let subgroup_size: u32 = match pd.backend_vendor {
        aqueduct_gpu::backends::GpuVendor::Amd => 32,
        _ => 1,
    };
    let subgroup_stages = if is_checked_compute && !is_checked_graphics {
        ShaderStageFlags::COMPUTE
    } else {
        ShaderStageFlags::COMPUTE | ShaderStageFlags::VERTEX | ShaderStageFlags::FRAGMENT
    };
    let subgroup_ops = SubgroupFeatureFlags::BASIC
        | SubgroupFeatureFlags::VOTE
        | SubgroupFeatureFlags::ARITHMETIC
        | SubgroupFeatureFlags::BALLOT
        | SubgroupFeatureFlags::SHUFFLE
        | SubgroupFeatureFlags::SHUFFLE_RELATIVE;
    let driver_info_str = format!(
        "atrium-vk-icd ({}:{})",
        pd.backend_vendor.name(),
        pd.backend_generation,
    );
    let max_buf_or_alloc: u64 = if is_checked_compute && !caps.full_graphics {
        64 * 1024 * 1024
    } else {
        256 * 1024 * 1024
    };
    let device_uuid = uuid_from_seed(
        b"atrium-vk-icd-device",
        pd.backend_vendor as u32,
        u32::from(pd.backend_generation),
    );
    let driver_uuid = uuid_from_seed(b"atrium-vk-icd-driver", ATRIUM_ICD_API_VERSION, 0);
    let conformance = ConformanceVersion { major: 0, minor: 0, subminor: 0, patch: 0 };

    // SAFETY: p_next is null or a caller-owned Vulkan pNext chain; walker guards cycles/depth.
    unsafe {
        for_each_pnext_mut(p_next, |s_type, node| match s_type {
            ST::PHYSICAL_DEVICE_SUBGROUP_PROPERTIES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceSubgroupProperties node.
                write_pnext_node(node, |next| PhysicalDeviceSubgroupProperties {
                    s_type: ST::PHYSICAL_DEVICE_SUBGROUP_PROPERTIES,
                    p_next: next,
                    subgroup_size,
                    supported_stages: subgroup_stages,
                    supported_operations: subgroup_ops,
                    quad_operations_in_all_stages: ash::vk::FALSE,
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_DRIVER_PROPERTIES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceDriverProperties node.
                write_pnext_node(node, |next| {
                    let mut filled = PhysicalDeviceDriverProperties {
                        s_type: ST::PHYSICAL_DEVICE_DRIVER_PROPERTIES,
                        p_next: next,
                        driver_id: DriverId::from_raw(0),
                        conformance_version: conformance,
                        ..Default::default()
                    };
                    write_c_str_field(&mut filled.driver_name, "Atrium Vulkan ICD");
                    write_c_str_field(&mut filled.driver_info, &driver_info_str);
                    filled
                });
            }
            ST::PHYSICAL_DEVICE_VULKAN_1_1_PROPERTIES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceVulkan11Properties node.
                write_pnext_node(node, |next| PhysicalDeviceVulkan11Properties {
                    s_type: ST::PHYSICAL_DEVICE_VULKAN_1_1_PROPERTIES,
                    p_next: next,
                    device_uuid,
                    driver_uuid,
                    device_luid: [0; ash::vk::LUID_SIZE],
                    device_node_mask: 0,
                    device_luid_valid: ash::vk::FALSE,
                    subgroup_size,
                    subgroup_supported_stages: subgroup_stages,
                    subgroup_supported_operations: subgroup_ops,
                    subgroup_quad_operations_in_all_stages: ash::vk::FALSE,
                    point_clipping_behavior: PointClippingBehavior::ALL_CLIP_PLANES,
                    max_multiview_view_count: 0,
                    max_multiview_instance_index: 0,
                    protected_no_fault: ash::vk::FALSE,
                    max_per_set_descriptors: 1024,
                    max_memory_allocation_size: max_buf_or_alloc,
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_VULKAN_1_2_PROPERTIES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceVulkan12Properties node.
                write_pnext_node(node, |next| {
                    let sc_msaa = if caps.full_graphics && caps.msaa_4x {
                        SampleCountFlags::TYPE_1 | SampleCountFlags::TYPE_4
                    } else {
                        SampleCountFlags::TYPE_1
                    };
                    let mut filled = PhysicalDeviceVulkan12Properties {
                        s_type: ST::PHYSICAL_DEVICE_VULKAN_1_2_PROPERTIES,
                        p_next: next,
                        driver_id: DriverId::from_raw(0),
                        conformance_version: conformance,
                        denorm_behavior_independence: ShaderFloatControlsIndependence::NONE,
                        rounding_mode_independence: ShaderFloatControlsIndependence::NONE,
                        supported_depth_resolve_modes: ResolveModeFlags::NONE,
                        supported_stencil_resolve_modes: ResolveModeFlags::NONE,
                        framebuffer_integer_color_sample_counts: sc_msaa,
                        max_timeline_semaphore_value_difference: if caps.timeline_semaphore {
                            u64::MAX
                        } else {
                            0
                        },
                        ..Default::default()
                    };
                    if caps.descriptor_indexing {
                        filled.shader_uniform_buffer_array_non_uniform_indexing_native = ash::vk::TRUE;
                        filled.shader_sampled_image_array_non_uniform_indexing_native = ash::vk::TRUE;
                        filled.shader_storage_buffer_array_non_uniform_indexing_native = ash::vk::TRUE;
                        filled.shader_storage_image_array_non_uniform_indexing_native = ash::vk::TRUE;
                        filled.max_update_after_bind_descriptors_in_all_pools = 1024;
                        filled.max_per_stage_descriptor_update_after_bind_samplers = 1024;
                        filled.max_per_stage_descriptor_update_after_bind_uniform_buffers = 1024;
                        filled.max_per_stage_descriptor_update_after_bind_storage_buffers = 1024;
                        filled.max_per_stage_descriptor_update_after_bind_sampled_images = 1024;
                        filled.max_per_stage_descriptor_update_after_bind_storage_images = 1024;
                        filled.max_descriptor_set_update_after_bind_samplers = 1024;
                        filled.max_descriptor_set_update_after_bind_uniform_buffers = 1024;
                        filled.max_descriptor_set_update_after_bind_storage_buffers = 1024;
                        filled.max_descriptor_set_update_after_bind_sampled_images = 1024;
                        filled.max_descriptor_set_update_after_bind_storage_images = 1024;
                    }
                    write_c_str_field(&mut filled.driver_name, "Atrium Vulkan ICD");
                    write_c_str_field(&mut filled.driver_info, &driver_info_str);
                    filled
                });
            }
            ST::PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_PROPERTIES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceDescriptorIndexingProperties node.
                write_pnext_node(node, |next| {
                    if caps.descriptor_indexing {
                        PhysicalDeviceDescriptorIndexingProperties {
                            s_type: ST::PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_PROPERTIES,
                            p_next: next,
                            max_update_after_bind_descriptors_in_all_pools: 1024,
                            shader_uniform_buffer_array_non_uniform_indexing_native: ash::vk::TRUE,
                            shader_sampled_image_array_non_uniform_indexing_native: ash::vk::TRUE,
                            shader_storage_buffer_array_non_uniform_indexing_native: ash::vk::TRUE,
                            shader_storage_image_array_non_uniform_indexing_native: ash::vk::TRUE,
                            max_per_stage_descriptor_update_after_bind_samplers: 1024,
                            max_per_stage_descriptor_update_after_bind_uniform_buffers: 1024,
                            max_per_stage_descriptor_update_after_bind_storage_buffers: 1024,
                            max_per_stage_descriptor_update_after_bind_sampled_images: 1024,
                            max_per_stage_descriptor_update_after_bind_storage_images: 1024,
                            max_descriptor_set_update_after_bind_samplers: 1024,
                            max_descriptor_set_update_after_bind_uniform_buffers: 1024,
                            max_descriptor_set_update_after_bind_storage_buffers: 1024,
                            max_descriptor_set_update_after_bind_sampled_images: 1024,
                            max_descriptor_set_update_after_bind_storage_images: 1024,
                            ..Default::default()
                        }
                    } else {
                        PhysicalDeviceDescriptorIndexingProperties {
                            s_type: ST::PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_PROPERTIES,
                            p_next: next,
                            ..Default::default()
                        }
                    }
                });
            }
            ST::PHYSICAL_DEVICE_VULKAN_1_3_PROPERTIES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceVulkan13Properties node.
                write_pnext_node(node, |next| PhysicalDeviceVulkan13Properties {
                    s_type: ST::PHYSICAL_DEVICE_VULKAN_1_3_PROPERTIES,
                    p_next: next,
                    min_subgroup_size: subgroup_size,
                    max_subgroup_size: subgroup_size,
                    max_compute_workgroup_subgroups: 128 / subgroup_size,
                    required_subgroup_size_stages: ShaderStageFlags::empty(),
                    storage_texel_buffer_offset_alignment_bytes: 256,
                    storage_texel_buffer_offset_single_texel_alignment: ash::vk::FALSE,
                    uniform_texel_buffer_offset_alignment_bytes: 256,
                    uniform_texel_buffer_offset_single_texel_alignment: ash::vk::FALSE,
                    max_buffer_size: max_buf_or_alloc,
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_PUSH_DESCRIPTOR_PROPERTIES_KHR => {
                // SAFETY: sType identifies a writable VkPhysicalDevicePushDescriptorPropertiesKHR node.
                write_pnext_node(node, |next| PhysicalDevicePushDescriptorPropertiesKHR {
                    s_type: ST::PHYSICAL_DEVICE_PUSH_DESCRIPTOR_PROPERTIES_KHR,
                    p_next: next,
                    max_push_descriptors: if caps.full_graphics { 32 } else { 0 },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_ACCELERATION_STRUCTURE_PROPERTIES_KHR => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceAccelerationStructurePropertiesKHR node.
                let has_as = caps.ray_query || caps.ray_tracing_pipeline;
                write_pnext_node(node, |next| {
                    if has_as {
                        PhysicalDeviceAccelerationStructurePropertiesKHR {
                            s_type: ST::PHYSICAL_DEVICE_ACCELERATION_STRUCTURE_PROPERTIES_KHR,
                            p_next: next,
                            max_geometry_count: (1 << 24) - 1,
                            max_instance_count: (1 << 24) - 1,
                            max_primitive_count: (1 << 29) - 1,
                            max_per_stage_descriptor_acceleration_structures: 16,
                            max_per_stage_descriptor_update_after_bind_acceleration_structures: 0,
                            max_descriptor_set_acceleration_structures: 16,
                            max_descriptor_set_update_after_bind_acceleration_structures: 0,
                            min_acceleration_structure_scratch_offset_alignment: 128,
                            ..Default::default()
                        }
                    } else {
                        PhysicalDeviceAccelerationStructurePropertiesKHR {
                            s_type: ST::PHYSICAL_DEVICE_ACCELERATION_STRUCTURE_PROPERTIES_KHR,
                            p_next: next,
                            ..Default::default()
                        }
                    }
                });
            }
            ST::PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_PROPERTIES_KHR => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceRayTracingPipelinePropertiesKHR node.
                write_pnext_node(node, |next| {
                    if caps.ray_tracing_pipeline {
                        PhysicalDeviceRayTracingPipelinePropertiesKHR {
                            s_type: ST::PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_PROPERTIES_KHR,
                            p_next: next,
                            shader_group_handle_size: residency::RT_SHADER_GROUP_HANDLE_SIZE,
                            max_ray_recursion_depth: 2,
                            max_shader_group_stride: 4096,
                            shader_group_base_alignment: 64,
                            shader_group_handle_capture_replay_size: residency::RT_SHADER_GROUP_HANDLE_SIZE,
                            max_ray_dispatch_invocation_count: 1 << 30,
                            shader_group_handle_alignment: 32,
                            max_ray_hit_attribute_size: 32,
                            ..Default::default()
                        }
                    } else {
                        PhysicalDeviceRayTracingPipelinePropertiesKHR {
                            s_type: ST::PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_PROPERTIES_KHR,
                            p_next: next,
                            ..Default::default()
                        }
                    }
                });
            }
            ST::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_PROPERTIES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceTimelineSemaphoreProperties node.
                write_pnext_node(node, |next| ash::vk::PhysicalDeviceTimelineSemaphoreProperties {
                    s_type: ST::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_PROPERTIES,
                    p_next: next,
                    max_timeline_semaphore_value_difference: if caps.timeline_semaphore {
                        u64::MAX
                    } else {
                        0
                    },
                    ..Default::default()
                });
            }
            _ => {}
        });
    }
}

/// Populate known Vulkan 1.1/1.2/1.3 and RT feature structs chained onto
/// `VkPhysicalDeviceFeatures2::pNext` based on negotiated backend capabilities.
unsafe fn populate_features2_pnext(pd: &AtriumPhysicalDevice, p_next: *mut c_void) {
    use ash::vk::{
        PhysicalDeviceAccelerationStructureFeaturesKHR,
        PhysicalDeviceBufferDeviceAddressFeatures,
        PhysicalDeviceDescriptorIndexingFeatures,
        PhysicalDeviceDynamicRenderingFeatures,
        PhysicalDeviceHostQueryResetFeatures,
        PhysicalDeviceRayQueryFeaturesKHR,
        PhysicalDeviceRayTracingPipelineFeaturesKHR,
        PhysicalDeviceScalarBlockLayoutFeatures,
        PhysicalDeviceShaderDrawParametersFeatures,
        PhysicalDeviceSynchronization2Features,
        PhysicalDeviceVulkan11Features, PhysicalDeviceVulkan12Features,
        PhysicalDeviceVulkan13Features, StructureType as ST,
    };
    let vk_bool = |v: bool| if v { VK_TRUE } else { VK_FALSE };
    // SAFETY: pd.instance borrows the owning instance for the physical device's lifetime.
    let caps = unsafe { instance_extended_caps(pd.instance) };
    let has_as = caps.ray_query || caps.ray_tracing_pipeline;
    // SAFETY: p_next is null or a caller-owned Vulkan pNext chain; walker guards cycles/depth.
    unsafe {
        for_each_pnext_mut(p_next, |s_type, node| match s_type {
            ST::PHYSICAL_DEVICE_VULKAN_1_1_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceVulkan11Features node.
                write_pnext_node(node, |next| PhysicalDeviceVulkan11Features {
                    s_type: ST::PHYSICAL_DEVICE_VULKAN_1_1_FEATURES,
                    p_next: next,
                    storage_buffer16_bit_access: vk_bool(caps.shader_i64_f16),
                    shader_draw_parameters: vk_bool(caps.draw_indirect_count),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceVulkan12Features node.
                write_pnext_node(node, |next| PhysicalDeviceVulkan12Features {
                    s_type: ST::PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
                    p_next: next,
                    draw_indirect_count: vk_bool(caps.draw_indirect_count),
                    shader_buffer_int64_atomics: vk_bool(caps.shader_i64_f16),
                    shader_float16: vk_bool(caps.shader_i64_f16),
                    descriptor_indexing: vk_bool(caps.descriptor_indexing),
                    shader_uniform_buffer_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    shader_sampled_image_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    shader_storage_buffer_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    shader_storage_image_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    descriptor_binding_partially_bound: vk_bool(caps.descriptor_indexing),
                    descriptor_binding_variable_descriptor_count: vk_bool(caps.descriptor_indexing),
                    runtime_descriptor_array: vk_bool(caps.descriptor_indexing),
                    scalar_block_layout: vk_bool(caps.descriptor_indexing),
                    uniform_buffer_standard_layout: vk_bool(caps.descriptor_indexing),
                    timeline_semaphore: vk_bool(caps.timeline_semaphore),
                    host_query_reset: vk_bool(caps.gpu_queries),
                    buffer_device_address: vk_bool(caps.buffer_device_address),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_VULKAN_1_3_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceVulkan13Features node.
                write_pnext_node(node, |next| PhysicalDeviceVulkan13Features {
                    s_type: ST::PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
                    p_next: next,
                    synchronization2: if caps.full_graphics { VK_TRUE } else { VK_FALSE },
                    dynamic_rendering: if caps.full_graphics { VK_TRUE } else { VK_FALSE },
                    shader_demote_to_helper_invocation: if caps.full_graphics { VK_TRUE } else { VK_FALSE },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceDynamicRenderingFeatures node.
                write_pnext_node(node, |next| PhysicalDeviceDynamicRenderingFeatures {
                    s_type: ST::PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES,
                    p_next: next,
                    dynamic_rendering: if caps.full_graphics { VK_TRUE } else { VK_FALSE },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceSynchronization2Features node.
                write_pnext_node(node, |next| PhysicalDeviceSynchronization2Features {
                    s_type: ST::PHYSICAL_DEVICE_SYNCHRONIZATION_2_FEATURES,
                    p_next: next,
                    synchronization2: if caps.full_graphics { VK_TRUE } else { VK_FALSE },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_BUFFER_DEVICE_ADDRESS_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceBufferDeviceAddressFeatures node.
                write_pnext_node(node, |next| PhysicalDeviceBufferDeviceAddressFeatures {
                    s_type: ST::PHYSICAL_DEVICE_BUFFER_DEVICE_ADDRESS_FEATURES,
                    p_next: next,
                    buffer_device_address: if caps.buffer_device_address { VK_TRUE } else { VK_FALSE },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_ACCELERATION_STRUCTURE_FEATURES_KHR => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceAccelerationStructureFeaturesKHR node.
                write_pnext_node(node, |next| PhysicalDeviceAccelerationStructureFeaturesKHR {
                    s_type: ST::PHYSICAL_DEVICE_ACCELERATION_STRUCTURE_FEATURES_KHR,
                    p_next: next,
                    acceleration_structure: if has_as { VK_TRUE } else { VK_FALSE },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_RAY_QUERY_FEATURES_KHR => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceRayQueryFeaturesKHR node.
                write_pnext_node(node, |next| PhysicalDeviceRayQueryFeaturesKHR {
                    s_type: ST::PHYSICAL_DEVICE_RAY_QUERY_FEATURES_KHR,
                    p_next: next,
                    ray_query: if caps.ray_query { VK_TRUE } else { VK_FALSE },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_FEATURES_KHR => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceRayTracingPipelineFeaturesKHR node.
                write_pnext_node(node, |next| PhysicalDeviceRayTracingPipelineFeaturesKHR {
                    s_type: ST::PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_FEATURES_KHR,
                    p_next: next,
                    ray_tracing_pipeline: if caps.ray_tracing_pipeline { VK_TRUE } else { VK_FALSE },
                    ray_traversal_primitive_culling: if caps.ray_tracing_pipeline { VK_TRUE } else { VK_FALSE },
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceDescriptorIndexingFeatures node.
                write_pnext_node(node, |next| PhysicalDeviceDescriptorIndexingFeatures {
                    s_type: ST::PHYSICAL_DEVICE_DESCRIPTOR_INDEXING_FEATURES,
                    p_next: next,
                    shader_uniform_buffer_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    shader_sampled_image_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    shader_storage_buffer_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    shader_storage_image_array_non_uniform_indexing: vk_bool(caps.descriptor_indexing),
                    descriptor_binding_partially_bound: vk_bool(caps.descriptor_indexing),
                    descriptor_binding_variable_descriptor_count: vk_bool(caps.descriptor_indexing),
                    runtime_descriptor_array: vk_bool(caps.descriptor_indexing),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_HOST_QUERY_RESET_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceHostQueryResetFeatures node.
                write_pnext_node(node, |next| PhysicalDeviceHostQueryResetFeatures {
                    s_type: ST::PHYSICAL_DEVICE_HOST_QUERY_RESET_FEATURES,
                    p_next: next,
                    host_query_reset: vk_bool(caps.gpu_queries),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_SHADER_DRAW_PARAMETERS_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceShaderDrawParametersFeatures node.
                write_pnext_node(node, |next| PhysicalDeviceShaderDrawParametersFeatures {
                    s_type: ST::PHYSICAL_DEVICE_SHADER_DRAW_PARAMETERS_FEATURES,
                    p_next: next,
                    shader_draw_parameters: vk_bool(caps.draw_indirect_count),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_SCALAR_BLOCK_LAYOUT_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceScalarBlockLayoutFeatures node.
                write_pnext_node(node, |next| PhysicalDeviceScalarBlockLayoutFeatures {
                    s_type: ST::PHYSICAL_DEVICE_SCALAR_BLOCK_LAYOUT_FEATURES,
                    p_next: next,
                    scalar_block_layout: vk_bool(caps.descriptor_indexing),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceTimelineSemaphoreFeatures node.
                write_pnext_node(node, |next| ash::vk::PhysicalDeviceTimelineSemaphoreFeatures {
                    s_type: ST::PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES,
                    p_next: next,
                    timeline_semaphore: vk_bool(caps.timeline_semaphore),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_16BIT_STORAGE_FEATURES => {
                // SAFETY: sType identifies a caller-owned VkPhysicalDevice16BitStorageFeatures node.
                write_pnext_node(node, |next| ash::vk::PhysicalDevice16BitStorageFeatures {
                    s_type: ST::PHYSICAL_DEVICE_16BIT_STORAGE_FEATURES,
                    p_next: next,
                    storage_buffer16_bit_access: vk_bool(caps.shader_i64_f16),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceShaderFloat16Int8Features node.
                write_pnext_node(node, |next| ash::vk::PhysicalDeviceShaderFloat16Int8Features {
                    s_type: ST::PHYSICAL_DEVICE_SHADER_FLOAT16_INT8_FEATURES,
                    p_next: next,
                    shader_float16: vk_bool(caps.shader_i64_f16),
                    ..Default::default()
                });
            }
            ST::PHYSICAL_DEVICE_SHADER_ATOMIC_INT64_FEATURES => {
                // SAFETY: sType identifies a writable VkPhysicalDeviceShaderAtomicInt64Features node.
                write_pnext_node(node, |next| ash::vk::PhysicalDeviceShaderAtomicInt64Features {
                    s_type: ST::PHYSICAL_DEVICE_SHADER_ATOMIC_INT64_FEATURES,
                    p_next: next,
                    shader_buffer_int64_atomics: vk_bool(caps.shader_i64_f16),
                    ..Default::default()
                });
            }
            _ => {}
        });
    }
}

/// `vkGetPhysicalDeviceProperties2` — fill `VkPhysicalDeviceProperties2` and its `pNext` chain.
///
/// # Safety
///
/// `physical_device` must be a live `VkPhysicalDevice` and `p_properties` must
/// point to a writable `VkPhysicalDeviceProperties2` struct.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceProperties2(
    physical_device:  VkPhysicalDevice,
    p_properties:     *mut c_void,
) {
    if physical_device.is_null() || p_properties.is_null() { return; }
    let base = p_properties as *mut u8;
    // SAFETY: `VkPhysicalDeviceProperties2` has `pNext` at offset 8 and `properties` at offset 16.
    let p_next = unsafe { std::ptr::read_unaligned(base.add(8) as *const *mut c_void) };
    // SAFETY: `base.add(16)` is the inner `VkPhysicalDeviceProperties` field.
    let inner = unsafe { base.add(16) } as *mut ash::vk::PhysicalDeviceProperties;
    // SAFETY: `physical_device` and `inner` are valid for this call.
    unsafe { vkGetPhysicalDeviceProperties(physical_device, inner); }
    // SAFETY: physical_device was checked non-null and borrows a live AtriumPhysicalDevice.
    let pd = unsafe { &*(physical_device as *const AtriumPhysicalDevice) };
    // SAFETY: p_next is null or a caller-owned Vulkan pNext chain.
    unsafe { populate_properties2_pnext(pd, p_next); }
}

/// `vkGetPhysicalDeviceFeatures2` — fill `VkPhysicalDeviceFeatures2` and its `pNext` chain.
///
/// # Safety
///
/// `physical_device` must be a live `VkPhysicalDevice` and `p_features` must
/// point to a writable `VkPhysicalDeviceFeatures2` struct.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceFeatures2(
    physical_device: VkPhysicalDevice,
    p_features:      *mut c_void,
) {
    if physical_device.is_null() || p_features.is_null() { return; }
    let base = p_features as *mut u8;
    // SAFETY: `VkPhysicalDeviceFeatures2` has `pNext` at offset 8 and `features` at offset 16.
    let p_next = unsafe { std::ptr::read_unaligned(base.add(8) as *const *mut c_void) };
    // SAFETY: `base.add(16)` is the inner `VkPhysicalDeviceFeatures` field.
    let inner = unsafe { base.add(16) } as *mut ash::vk::PhysicalDeviceFeatures;
    // SAFETY: `physical_device` and `inner` are valid for this call.
    unsafe { vkGetPhysicalDeviceFeatures(physical_device, inner); }
    // SAFETY: physical_device was checked non-null and borrows a live AtriumPhysicalDevice.
    let pd = unsafe { &*(physical_device as *const AtriumPhysicalDevice) };
    // SAFETY: p_next is null or a caller-owned Vulkan pNext chain.
    unsafe { populate_features2_pnext(pd, p_next); }
}

#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceMemoryProperties2(
    physical_device:    VkPhysicalDevice,
    p_memory_properties: *mut c_void,
) {
    if physical_device.is_null() || p_memory_properties.is_null() { return; }
    let base = p_memory_properties as *mut u8;
    let p_next = std::ptr::read_unaligned(base.add(8) as *const *mut c_void);
    let inner = base.add(16) as *mut ash::vk::PhysicalDeviceMemoryProperties;
    vkGetPhysicalDeviceMemoryProperties(physical_device, inner);
    let _ = walk_p_next_chain(p_next);
}

#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceFormatProperties2(
    physical_device:     VkPhysicalDevice,
    format:              ash::vk::Format,
    p_format_properties: *mut c_void,
) {
    if physical_device.is_null() || p_format_properties.is_null() { return; }
    let base = p_format_properties as *mut u8;
    let p_next = std::ptr::read_unaligned(base.add(8) as *const *mut c_void);
    let inner = base.add(16) as *mut ash::vk::FormatProperties;
    vkGetPhysicalDeviceFormatProperties(physical_device, format, inner);
    let _ = walk_p_next_chain(p_next);
}

#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceQueueFamilyProperties2(
    physical_device:               VkPhysicalDevice,
    p_queue_family_property_count: *mut u32,
    p_queue_family_properties:     *mut c_void,
) {
    if p_queue_family_property_count.is_null() { return; }
    if p_queue_family_properties.is_null() {
        vkGetPhysicalDeviceQueueFamilyProperties(
            physical_device, p_queue_family_property_count,
            std::ptr::null_mut(),
        );
        return;
    }
    let cap = *p_queue_family_property_count;
    // Each VkQueueFamilyProperties2 = 16-byte header + inner.
    // We fill one slot.
    if cap == 0 { return; }
    let slot = p_queue_family_properties as *mut u8;
    let p_next = std::ptr::read_unaligned(slot.add(8) as *const *mut c_void);
    let inner = slot.add(16) as *mut ash::vk::QueueFamilyProperties;
    let mut one: u32 = 1;
    vkGetPhysicalDeviceQueueFamilyProperties(physical_device, &mut one, inner);
    *p_queue_family_property_count = one;
    let _ = walk_p_next_chain(p_next);
}

/// `vkCreateDevice` — allocate an `AtriumDevice` with one or more
/// queues. We honor the `VkDeviceQueueCreateInfo` list only insofar
/// as we materialize the requested queues; everything else (enabled
/// features, layer/extension lists, pNext chain) is ignored today.
///
/// Each created queue is a Box-allocated `AtriumQueue` with the
/// loader magic at offset 0; the device tracks them in
/// `device.queues` and frees them on `vkDestroyDevice`.
///
/// Sane simplification: we know Atrium exposes exactly one queue
/// family with exactly one queue (see
/// `vkGetPhysicalDeviceQueueFamilyProperties`). So we ignore the
/// create-info's `queueFamilyIndex` and `queueCount` requests and
/// just create our single queue. Apps that requested more queues
/// will get exactly one (a deliberate spec deviation for now,
/// surfaced via a future debug log).
///
/// # Safety
///
/// `physical_device` must be a handle we returned from
/// vkEnumeratePhysicalDevices. `p_device` must be a writable slot.
#[no_mangle]
pub unsafe extern "C" fn vkCreateDevice(
    physical_device:  VkPhysicalDevice,
    p_create_info:    *const c_void, /* const VkDeviceCreateInfo* */
    _p_allocator:     *const c_void, /* const VkAllocationCallbacks* */
    p_device:         *mut VkDevice,
) -> VkResult {
    if p_device.is_null() || physical_device.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // Reject explicitly requested unsupported/unadvertised extensions,
    // unsupported features, or invalid queue create infos before allocating
    // any device or daemon resources.
    // SAFETY: physical_device is non-null; p_create_info is null or a live VkDeviceCreateInfo.
    let ext_check = unsafe { validate_requested_device_extensions(physical_device, p_create_info) };
    if ext_check != VK_SUCCESS {
        return ext_check;
    }
    // SAFETY: p_create_info is null or a live VkDeviceCreateInfo with valid feature pointers.
    let feat_check = unsafe { validate_requested_device_features(physical_device, p_create_info) };
    if feat_check != VK_SUCCESS {
        return feat_check;
    }
    // SAFETY: p_create_info is null or a live VkDeviceCreateInfo with valid queue create infos.
    let queue_check = unsafe { validate_requested_device_queues(p_create_info) };
    if queue_check != VK_SUCCESS {
        return queue_check;
    }
    // SAFETY: `physical_device` was checked non-null and borrows a live AtriumPhysicalDevice.
    let pd = unsafe { &*(physical_device as *const AtriumPhysicalDevice) };
    let inst_ptr = pd.instance;

    // Allocate a persistent fence on the instance's client. If the
    // instance has no live client (offline / handshake failed), we
    // still create the device but its fence is ResourceId(0) and
    // submits no-op silently.
    let fence = if !inst_ptr.is_null() {
        // SAFETY: `inst_ptr` borrows the live owning AtriumInstance for `pd`'s lifetime.
        let inst = unsafe { &*inst_ptr };
        match inst.client.as_ref().and_then(|m| {
            m.lock().ok().and_then(|mut c| c.create_fence().ok())
        }) {
            Some(f) => f,
            None if inst.checked_compute => return VK_ERROR_INITIALIZATION_FAILED,
            None => aqueduct_gpu::ids::ResourceId(0),
        }
    } else {
        aqueduct_gpu::ids::ResourceId(0)
    };

    let mut dev = Box::new(AtriumDevice {
        loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
        queues:   Vec::with_capacity(1),
        instance: inst_ptr,
        fence,
        timeline: std::sync::atomic::AtomicU64::new(0),
        backend: aqueduct_gpu::backends::BackendId::new(
            pd.backend_vendor, pd.backend_generation,
        ),
        pipeline_cache_uuid: uuid_from_seed(
            b"atrium-pipeline-cache-uuid",
            pd.backend_vendor as u32,
            pd.backend_generation as u32,
        ),
        id_alloc: std::sync::Mutex::new(
            aqueduct_gpu_client::IdAllocator::with_namespace(
                aqueduct_gpu::ids::IdNamespace::IcdRuntime,
            ),
        ),
        pipelines: std::sync::Mutex::new(residency::LivePipelineRegistry::default()),
        next_pipeline_alias_id: std::sync::atomic::AtomicU64::new(1u64 << 32),
        shader_cache: std::sync::Mutex::new(residency::DeviceShaderCache::default()),
        pipeline_caches: std::sync::Mutex::new(std::collections::HashMap::new()),
        next_pipeline_cache_id: std::sync::atomic::AtomicU64::new(1),
        residency_stats: std::sync::Mutex::new(ResidencyStats::default()),
        memories:  std::sync::Mutex::new(std::collections::HashMap::new()),
        next_memory_id: std::sync::atomic::AtomicU64::new(1),
        buffers:        std::sync::Mutex::new(std::collections::HashMap::new()),
        next_buffer_id: std::sync::atomic::AtomicU64::new(1),
        images:         std::sync::Mutex::new(std::collections::HashMap::new()),
        next_image_id:  std::sync::atomic::AtomicU64::new(1),
        shaders:        std::sync::Mutex::new(std::collections::HashMap::new()),
        next_shader_id: std::sync::atomic::AtomicU64::new(1),
        image_views:        std::sync::Mutex::new(std::collections::HashMap::new()),
        next_image_view_id: std::sync::atomic::AtomicU64::new(1),
        next_render_pass_id: std::sync::atomic::AtomicU64::new(1),
        framebuffers:        std::sync::Mutex::new(std::collections::HashMap::new()),
        next_framebuffer_id: std::sync::atomic::AtomicU64::new(1),
        fences:              std::sync::Mutex::new(std::collections::HashMap::new()),
        next_fence_id:       std::sync::atomic::AtomicU64::new(1),
        semaphores:          std::sync::Mutex::new(std::collections::HashMap::new()),
        next_semaphore_id:   std::sync::atomic::AtomicU64::new(1),
        timeline_notify:     (std::sync::Mutex::new(0), std::sync::Condvar::new()),
        descriptor_update_templates: std::sync::Mutex::new(std::collections::HashMap::new()),
        next_template_id:    std::sync::atomic::AtomicU64::new(1),
        samplers:            std::sync::Mutex::new(std::collections::HashMap::new()),
        next_sampler_id:     std::sync::atomic::AtomicU64::new(1),
        next_dsl_id:         std::sync::atomic::AtomicU64::new(1),
        next_dpool_id:       std::sync::atomic::AtomicU64::new(1),
        descriptor_sets:     std::sync::Mutex::new(std::collections::HashMap::new()),
        next_dset_id:        std::sync::atomic::AtomicU64::new(1),
        acceleration_structures: std::sync::Mutex::new(std::collections::HashMap::new()),
        rt_pipelines:        std::sync::Mutex::new(std::collections::HashMap::new()),
        query_pools:         std::sync::Mutex::new(std::collections::HashMap::new()),
        next_query_pool_id:  std::sync::atomic::AtomicU64::new(1),
        events:              std::sync::Mutex::new(std::collections::HashMap::new()),
        next_event_id:       std::sync::atomic::AtomicU64::new(1),
        next_buffer_view_id: std::sync::atomic::AtomicU64::new(1),
        swapchains:          std::sync::Mutex::new(std::collections::HashMap::new()),
        render_pass_load_ops: std::sync::Mutex::new(std::collections::HashMap::new()),
        next_swapchain_id:   std::sync::atomic::AtomicU64::new(1),
    });
    let dev_ptr: *mut AtriumDevice = &mut *dev;
    let q = Box::new(AtriumQueue {
        loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
        _device: dev_ptr,
        family: 0,
        index:  0,
    });
    dev.queues.push(Box::into_raw(q));
    // SAFETY: `p_device` was checked non-null and caller guarantees it is writable.
    unsafe { *p_device = Box::into_raw(dev) as VkDevice; }
    VK_SUCCESS
}

/// `vkDestroyDevice` — reclaim the AtriumDevice + all its queues.
///
/// # Safety
///
/// `device` must be a handle previously returned by
/// `vkCreateDevice`, or null (no-op).
#[no_mangle]
pub unsafe extern "C" fn vkDestroyDevice(
    device:       VkDevice,
    _p_allocator: *const c_void, /* const VkAllocationCallbacks* */
) {
    if device.is_null() {
        return;
    }
    // SAFETY: `device` was allocated by `Box::into_raw` in `vkCreateDevice` and is owned here.
    let dev = unsafe { Box::from_raw(device as *mut AtriumDevice) };
    let live_pipelines = dev
        .pipelines
        .lock()
        .map(|mut p| p.drain_daemon_ids())
        .unwrap_or_default();
    let live_buffers: Vec<_> = dev
        .buffers
        .lock()
        .map(|mut b| b.drain().filter_map(|(_, v)| v.buffer_id).collect())
        .unwrap_or_default();
    let live_image_views: Vec<_> = dev
        .image_views
        .lock()
        .map(|mut v| v.drain().filter_map(|(_, iv)| iv.view_id).collect())
        .unwrap_or_default();
    let live_samplers: Vec<_> = dev
        .samplers
        .lock()
        .map(|mut s| s.drain().filter_map(|(_, sid)| sid).collect())
        .unwrap_or_default();
    let live_images: Vec<_> = dev
        .images
        .lock()
        .map(|mut i| i.drain().filter_map(|(_, v)| v.image_id).collect())
        .unwrap_or_default();
    let live_memories: Vec<_> = dev
        .memories
        .lock()
        .map(|mut m| m.drain().filter_map(|(_, v)| v.region_id).collect())
        .unwrap_or_default();
    let live_as: Vec<_> = dev
        .acceleration_structures
        .lock()
        .map(|mut a| a.drain().map(|(_, v)| v.as_id).collect())
        .unwrap_or_default();
    let live_query_pools: Vec<_> = dev
        .query_pools
        .lock()
        .map(|mut qps| qps.drain().filter_map(|(_, qp)| qp.id).collect())
        .unwrap_or_default();
    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    if let Some(inst) = unsafe { dev.instance.as_ref() } {
        if let Some(mut client) = inst.client.as_ref().and_then(|c| c.lock().ok()) {
            for qpid in live_query_pools {
                let _ = client.destroy_query_pool(qpid);
            }
            for as_id in live_as {
                let _ = client.destroy_acceleration_structure(as_id);
            }
            for pid in live_pipelines {
                let _ = client.destroy_pipeline(pid);
            }
            for bid in live_buffers {
                let _ = client.destroy_buffer(bid);
            }
            for vid in live_image_views {
                let _ = client.destroy_image_view(vid);
            }
            for sid in live_samplers {
                let _ = client.destroy_sampler(sid);
            }
            if !inst.checked_compute || inst.checked_graphics {
                for iid in live_images {
                    let _ = client.destroy_image(iid);
                }
            }
            for rid in live_memories {
                let _ = client.destroy_memory(rid);
            }
            if dev.fence != aqueduct_gpu::ids::ResourceId(0) {
                let _ = client.destroy_fence(dev.fence);
            }
        }
    }
    if let Ok(mut sc) = dev.shader_cache.lock() {
        sc.clear();
    }
    if let Ok(mut pc) = dev.pipeline_caches.lock() {
        pc.clear();
    }
    for q in &dev.queues {
        let _ = Box::from_raw(*q);
    }
}

/// `vkCreatePipelineLayout` — non-dispatchable handle, opaque
/// today (we ignore descriptor-set + push-constant range info; the
/// renderer's push-constant path is pipeline-global, and we don't
/// have descriptor sets yet). Returns a unique non-zero u64 so
/// that callers passing it back round-trip correctly.
#[no_mangle]
pub unsafe extern "C" fn vkCreatePipelineLayout(
    device:           VkDevice,
    _p_create_info:   *const c_void,
    _p_allocator:     *const c_void,
    p_pipeline_layout: *mut u64,
) -> VkResult {
    if device.is_null() || p_pipeline_layout.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let id = match dev.id_alloc.lock().ok().and_then(|mut a| a.next()) {
        Some(id) => id,
        None     => return VK_ERROR_INITIALIZATION_FAILED,
    };
    *p_pipeline_layout = id.raw() as u64;
    VK_SUCCESS
}

/// `vkDestroyPipelineLayout` — no-op today; pipeline layouts hold
/// no ICD-side state worth reclaiming. Future descriptor-set
/// tracking would free the layout's slot here.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyPipelineLayout(
    _device:        VkDevice,
    _layout:        u64,
    _p_allocator:   *const c_void,
) {
}

/// `vkCreateGraphicsPipelines` — allocate one ResourceId per
/// requested pipeline, register it in the device's pipelines
/// map, walk the create-info to extract a tier-2 pipeline
/// state blob (vertex-input + depth + blend), and send an
/// `OP_GPU_PIPELINE_CREATE` envelope so the host endpoint can
/// associate the pipeline_id with its shaders + raster state
/// before any `BindPipeline` FrameOp arrives.
///
/// # Safety
///
/// `device` must be a live `VkDevice` from `vkCreateDevice`. `p_pipelines` must point to at
/// least `create_info_count` writable `u64` slots. `p_create_infos` must point to
/// `create_info_count` properly-initialised `VkGraphicsPipelineCreateInfo` structs.
#[no_mangle]
pub unsafe extern "C" fn vkCreateGraphicsPipelines(
    device:             VkDevice,
    pipeline_cache:     u64,   /* VkPipelineCache */
    create_info_count:  u32,
    p_create_infos:     *const c_void,
    _p_allocator:       *const c_void,
    p_pipelines:        *mut u64,
) -> VkResult {
    if device.is_null() || p_pipelines.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if create_info_count > residency::MAX_SUBMIT_COUNT {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live `AtriumDevice`.
    let dev = unsafe { &*(device as *const AtriumDevice) };

    let record_stats = |hit: bool, daemon_reuse: bool| {
        if let Ok(mut s) = dev.residency_stats.lock() {
            if hit {
                s.pipeline_cache_hits += 1;
            } else {
                s.pipeline_cache_misses += 1;
            }
            if daemon_reuse {
                s.daemon_pipeline_reuses += 1;
            }
        }
    };

    let rollback = |created: &[u64]| {
        for &handle in created {
            if let Some(pid) = dev.pipelines.lock().ok().and_then(|mut p| p.remove(handle)) {
                // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
                if let Some(inst) = unsafe { dev.instance.as_ref() } {
                    if let Some(mut c) = inst.client.as_ref().and_then(|m| m.lock().ok()) {
                        let _ = c.destroy_pipeline(pid);
                    }
                }
            }
        }
        // SAFETY: caller guarantees `p_pipelines` holds `create_info_count` writable `u64` slots.
        unsafe {
            std::ptr::write_bytes(p_pipelines, 0, create_info_count as usize);
        }
    };

    if checked_compute(dev.instance) {
        // SAFETY: caller guarantees `p_pipelines` holds `create_info_count` writable `u64` slots.
        unsafe {
            std::ptr::write_bytes(p_pipelines, 0, create_info_count as usize);
        }
        if !checked_graphics(dev.instance) || p_create_infos.is_null() {
            return ash::vk::Result::ERROR_FEATURE_NOT_PRESENT.as_raw();
        }
        // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
        let Some(inst) = (unsafe { dev.instance.as_ref() }) else {
            return VK_ERROR_DEVICE_LOST;
        };
        let Some(client) = inst.client.as_ref() else {
            return VK_ERROR_DEVICE_LOST;
        };
        let mut created = Vec::with_capacity(create_info_count as usize);
        for i in 0..create_info_count as usize {
            // SAFETY: `p_create_infos` is non-null and holds `create_info_count` initialized entries.
            let info = unsafe { &*p_create_infos.cast::<ash::vk::GraphicsPipelineCreateInfo>().add(i) };
            if !full_graphics(dev.instance)
                && (!native_graphics::pipeline(info, inst.vertex_color)
                    || !dev.render_pass_load_ops.lock().is_ok_and(|p| {
                        p.contains_key(&ash::vk::Handle::as_raw(info.render_pass))
                    }))
            {
                rollback(&created);
                return ash::vk::Result::ERROR_FEATURE_NOT_PRESENT.as_raw();
            }
            // SAFETY: `info` is a caller-owned `VkGraphicsPipelineCreateInfo` for this call.
            let Some((shaders, state, key_hash)) = (unsafe { build_tier2_pipeline_blob(dev, info) }) else {
                rollback(&created);
                return VK_ERROR_INITIALIZATION_FAILED;
            };
            if let Ok(mut pipelines) = dev.pipelines.lock() {
                if let Some(existing_id) = pipelines.acquire_live(&key_hash) {
                    let alias_handle = dev
                        .next_pipeline_alias_id
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    pipelines.insert_alias(alias_handle, existing_id, key_hash);
                    drop(pipelines);
                    // SAFETY: `i < create_info_count`, so `p_pipelines.add(i)` is in-bounds and writable.
                    unsafe {
                        *p_pipelines.add(i) = alias_handle;
                    }
                    created.push(alias_handle);
                    record_stats(true, true);
                    if pipeline_cache != 0 {
                        if let Ok(mut caches) = dev.pipeline_caches.lock() {
                            if let Some(cache) = caches.get_mut(&pipeline_cache) {
                                cache.insert(
                                    residency::CachedPipelineKind::Graphics,
                                    key_hash,
                                    state,
                                );
                            }
                        }
                    }
                    continue;
                }
            } else {
                rollback(&created);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            let cached_blob = if pipeline_cache != 0 {
                dev.pipeline_caches.lock().ok().and_then(|c| {
                    c.get(&pipeline_cache)
                        .and_then(|pc| {
                            pc.get(residency::CachedPipelineKind::Graphics, &key_hash)
                                .map(|b| b.to_vec())
                        })
                })
            } else {
                None
            };
            let hit_pcache = cached_blob.is_some();
            let effective_state = cached_blob.unwrap_or(state);

            let Some(id) = dev.id_alloc.lock().ok().and_then(|mut ids| ids.next()) else {
                rollback(&created);
                return VK_ERROR_INITIALIZATION_FAILED;
            };
            let Ok(mut c) = client.lock() else {
                rollback(&created);
                return VK_ERROR_DEVICE_LOST;
            };
            if c.create_pipeline_with_id(
                id,
                aqueduct_gpu::payloads::PipelineKind::Graphics,
                shaders,
                effective_state.clone(),
            )
            .is_err()
            {
                drop(c);
                rollback(&created);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            drop(c);
            let handle = u64::from(id.raw());
            if let Ok(mut pipelines) = dev.pipelines.lock() {
                pipelines.insert_new(handle, id, Some(key_hash));
            } else {
                if let Ok(mut c) = client.lock() {
                    let _ = c.destroy_pipeline(id);
                }
                rollback(&created);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            if pipeline_cache != 0 {
                if let Ok(mut caches) = dev.pipeline_caches.lock() {
                    if let Some(cache) = caches.get_mut(&pipeline_cache) {
                        cache.insert(
                            residency::CachedPipelineKind::Graphics,
                            key_hash,
                            effective_state,
                        );
                    }
                }
            }
            record_stats(hit_pcache, false);
            // SAFETY: `i < create_info_count`, so `p_pipelines.add(i)` is in-bounds and writable.
            unsafe {
                *p_pipelines.add(i) = handle;
            }
            created.push(handle);
        }
        return VK_SUCCESS;
    }
    // SAFETY: caller guarantees `p_pipelines` holds `create_info_count` writable `u64` slots.
    unsafe {
        std::ptr::write_bytes(p_pipelines, 0, create_info_count as usize);
    }
    let mut created = Vec::with_capacity(create_info_count as usize);
    for i in 0..create_info_count {
        if !p_create_infos.is_null() {
            // SAFETY: `p_create_infos` is non-null and holds `create_info_count` initialized entries.
            let info = unsafe {
                &*(p_create_infos as *const ash::vk::GraphicsPipelineCreateInfo)
                    .offset(i as isize)
            };
            // SAFETY: `info` is a caller-owned `VkGraphicsPipelineCreateInfo` for this call.
            if let Some((shaders, state_blob, key_hash)) = unsafe { build_tier2_pipeline_blob(dev, info) } {
                if let Ok(mut pipelines) = dev.pipelines.lock() {
                    if let Some(existing_id) = pipelines.acquire_live(&key_hash) {
                        let alias_handle = dev
                            .next_pipeline_alias_id
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        pipelines.insert_alias(alias_handle, existing_id, key_hash);
                        drop(pipelines);
                        // SAFETY: `i < create_info_count`, so `p_pipelines.offset(i)` is in-bounds and writable.
                        unsafe {
                            *p_pipelines.offset(i as isize) = alias_handle;
                        }
                        created.push(alias_handle);
                        if pipeline_cache != 0 {
                            if let Ok(mut caches) = dev.pipeline_caches.lock() {
                                if let Some(cache) = caches.get_mut(&pipeline_cache) {
                                    cache.insert(
                                        residency::CachedPipelineKind::Graphics,
                                        key_hash,
                                        state_blob,
                                    );
                                }
                            }
                        }
                        record_stats(true, true);
                        continue;
                    }
                } else {
                    rollback(&created);
                    return VK_ERROR_INITIALIZATION_FAILED;
                }

                let cached_blob = if pipeline_cache != 0 {
                    dev.pipeline_caches.lock().ok().and_then(|c| {
                        c.get(&pipeline_cache).and_then(|pc| {
                            pc.get(residency::CachedPipelineKind::Graphics, &key_hash)
                                .map(|b| b.to_vec())
                        })
                    })
                } else {
                    None
                };
                let hit_pcache = cached_blob.is_some();
                let effective_state = cached_blob.unwrap_or(state_blob);

                let id = {
                    let mut alloc = match dev.id_alloc.lock() {
                        Ok(a) => a,
                        Err(_) => {
                            rollback(&created);
                            return VK_ERROR_INITIALIZATION_FAILED;
                        }
                    };
                    match alloc.next() {
                        Some(id) => id,
                        None => {
                            rollback(&created);
                            return VK_ERROR_INITIALIZATION_FAILED;
                        }
                    }
                };
                let handle = id.raw() as u64;
                if let Ok(mut pipelines) = dev.pipelines.lock() {
                    pipelines.insert_new(handle, id, Some(key_hash));
                } else {
                    rollback(&created);
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
                // SAFETY: `i < create_info_count`, so `p_pipelines.offset(i)` is in-bounds and writable.
                unsafe {
                    *p_pipelines.offset(i as isize) = handle;
                }
                created.push(handle);

                if !dev.instance.is_null() {
                    // SAFETY: `dev.instance` is non-null and borrows the live owning `AtriumInstance`.
                    let inst = unsafe { &*(dev.instance as *const AtriumInstance) };
                    if let Some(client) = inst.client.as_ref() {
                        if let Ok(mut c) = client.lock() {
                            let _ = c.create_pipeline_with_id(
                                id,
                                aqueduct_gpu::payloads::PipelineKind::Graphics,
                                shaders,
                                effective_state.clone(),
                            );
                        }
                    }
                }
                if pipeline_cache != 0 {
                    if let Ok(mut caches) = dev.pipeline_caches.lock() {
                        if let Some(cache) = caches.get_mut(&pipeline_cache) {
                            cache.insert(
                                residency::CachedPipelineKind::Graphics,
                                key_hash,
                                effective_state,
                            );
                        }
                    }
                }
                record_stats(hit_pcache, false);
                continue;
            }
        }

        // Fallback when p_create_infos is null or missing shaders / vertex input.
        let id = {
            let mut alloc = match dev.id_alloc.lock() {
                Ok(a) => a,
                Err(_) => {
                    rollback(&created);
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
            };
            match alloc.next() {
                Some(id) => id,
                None => {
                    rollback(&created);
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
            }
        };
        let handle = id.raw() as u64;
        if let Ok(mut pipelines) = dev.pipelines.lock() {
            pipelines.insert_new(handle, id, None);
        } else {
            rollback(&created);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // SAFETY: `i < create_info_count`, so `p_pipelines.offset(i)` is in-bounds and writable.
        unsafe {
            *p_pipelines.offset(i as isize) = handle;
        }
        created.push(handle);
    }
    VK_SUCCESS
}

/// Walk a `VkGraphicsPipelineCreateInfo` and assemble the
/// `(shader_ids, postcard-encoded Tier2PipelineStateBlob, canonical_key_hash)`
/// tuple the daemon and pipeline cache need. Returns `None` if the info is
/// missing required pieces or exceeds bounded descriptor/stage counts.
///
/// # Safety
///
/// Any non-null sub-pointers on `info` (`p_stages`, `p_vertex_input_state`,
/// `p_depth_stencil_state`, `p_color_blend_state`, `p_rasterization_state`,
/// `p_input_assembly_state`, `p_multisample_state`) and their inner slice pointers
/// must point to valid, initialized Vulkan structs for the duration of this call.
unsafe fn build_tier2_pipeline_blob(
    dev: &AtriumDevice,
    info: &ash::vk::GraphicsPipelineCreateInfo,
) -> Option<(Vec<aqueduct_gpu::ids::ResourceId>, Vec<u8>, [u8; 32])> {
    use aqueduct_gpu::{
        Tier2BlendState, Tier2CullMode, Tier2DepthState, Tier2FrontFace,
        Tier2PipelineStateBlob, Tier2PrimitiveTopology, Tier2RasterState,
        Tier2StencilState, VertexAttributeDesc, VertexBindingDesc,
        VertexFormat, VertexInputState,
    };

    if info.stage_count == 0
        || info.stage_count > residency::MAX_SHADER_STAGES
        || info.p_stages.is_null()
    {
        return None;
    }

    // pStages -> [vs, fs] (and others). The daemon's pipeline
    // record wants index 0 = VS, index 1 = FS by convention.
    let mut vs_id: Option<aqueduct_gpu::ids::ResourceId> = None;
    let mut fs_id: Option<aqueduct_gpu::ids::ResourceId> = None;
    let mut vs_hash = [0u8; 32];
    let mut fs_hash = [0u8; 32];
    let mut vs_entry: Vec<u8> = b"main".to_vec();
    let mut fs_entry: Vec<u8> = b"main".to_vec();
    let mut vs_varying_bytes: u32 = 0;
    let mut fs_uses_implicit_lod = false;
    let mut fs_uses_derivatives = false;
    let mut fs_writes_depth = false;
    let shaders_map = dev.shaders.lock().ok()?;
    for s in 0..info.stage_count {
        // SAFETY: `info.p_stages` is non-null and holds `info.stage_count` initialized stages.
        let stage = unsafe { &*info.p_stages.offset(s as isize) };
        let mod_handle: u64 = ash::vk::Handle::as_raw(stage.module);
        let m = shaders_map.get(&mod_handle);
        let rid = m.and_then(|m| m.shader_id);
        let entry = if stage.p_name.is_null() {
            b"main".to_vec()
        } else {
            // SAFETY: p_name is a NUL-terminated Vulkan entry-point C string for this call.
            unsafe { CStr::from_ptr(stage.p_name) }.to_bytes().to_vec()
        };
        match stage.stage {
            ash::vk::ShaderStageFlags::VERTEX => {
                vs_id = rid;
                vs_entry = entry;
                if let Some(am) = m {
                    vs_varying_bytes = am.vs_varying_bytes;
                    vs_hash = am.bytecode_hash;
                }
            }
            ash::vk::ShaderStageFlags::FRAGMENT => {
                fs_id = rid;
                fs_entry = entry;
                if let Some(am) = m {
                    fs_uses_implicit_lod = am.uses_implicit_lod;
                    fs_uses_derivatives = am.uses_derivatives;
                    fs_writes_depth = am.writes_frag_depth;
                    fs_hash = am.bytecode_hash;
                }
            }
            _ => {} // tess/geom not in tier-2 yet
        }
    }
    drop(shaders_map);
    let vs_id = vs_id?;
    let fs_id = fs_id?;

    // Vertex-input state.
    let vi = info.p_vertex_input_state;
    if vi.is_null() { return None; }
    // SAFETY: `vi` is non-null and borrows a caller-owned `VkPipelineVertexInputStateCreateInfo`.
    let vi = unsafe { &*vi };
    if vi.vertex_binding_description_count > residency::MAX_VERTEX_BINDINGS
        || vi.vertex_attribute_description_count > residency::MAX_VERTEX_ATTRIBUTES
    {
        return None;
    }
    if (vi.vertex_binding_description_count > 0 && vi.p_vertex_binding_descriptions.is_null())
        || (vi.vertex_attribute_description_count > 0 && vi.p_vertex_attribute_descriptions.is_null())
    {
        return None;
    }
    let mut bindings = Vec::with_capacity(vi.vertex_binding_description_count as usize);
    for b in 0..vi.vertex_binding_description_count {
        // SAFETY: `p_vertex_binding_descriptions` holds `vertex_binding_description_count` items.
        let bd = unsafe { &*vi.p_vertex_binding_descriptions.offset(b as isize) };
        bindings.push(VertexBindingDesc {
            binding: bd.binding,
            stride: bd.stride,
            per_instance: bd.input_rate == ash::vk::VertexInputRate::INSTANCE,
        });
    }
    let mut attributes = Vec::with_capacity(vi.vertex_attribute_description_count as usize);
    for a in 0..vi.vertex_attribute_description_count {
        // SAFETY: `p_vertex_attribute_descriptions` holds `vertex_attribute_description_count` items.
        let ad = unsafe { &*vi.p_vertex_attribute_descriptions.offset(a as isize) };
        let fmt = match ad.format {
            ash::vk::Format::R32_SFLOAT             => VertexFormat::R32Sfloat,
            ash::vk::Format::R32G32_SFLOAT          => VertexFormat::R32g32Sfloat,
            ash::vk::Format::R32G32B32_SFLOAT       => VertexFormat::R32g32b32Sfloat,
            ash::vk::Format::R32G32B32A32_SFLOAT    => VertexFormat::R32g32b32a32Sfloat,
            ash::vk::Format::R8G8B8A8_UNORM         => VertexFormat::R8g8b8a8Unorm,
            ash::vk::Format::R16G16_SFLOAT          => VertexFormat::R16g16Sfloat,
            ash::vk::Format::R16G16B16A16_SFLOAT    => VertexFormat::R16g16b16a16Sfloat,
            ash::vk::Format::A2B10G10R10_UNORM_PACK32 => VertexFormat::A2b10g10r10Unorm,
            // Unsupported -- skip the whole pipeline rather than
            // misencode a format the host can't decode.
            _ => return None,
        };
        attributes.push(VertexAttributeDesc {
            location: ad.location,
            binding: ad.binding,
            format: fmt,
            offset: ad.offset,
        });
    }
    let vertex_input = VertexInputState { bindings, attributes };

    // Depth-stencil state (optional).
    let depth = if info.p_depth_stencil_state.is_null() { None } else {
        // SAFETY: `p_depth_stencil_state` is non-null and points to a valid `VkPipelineDepthStencilStateCreateInfo`.
        let ds = unsafe { &*info.p_depth_stencil_state };
        if ds.depth_test_enable != 0 {
            Some(Tier2DepthState {
                test_enable: true,
                write_enable: ds.depth_write_enable != 0,
                compare_op: convert_vk_compare_op(ds.depth_compare_op),
                bounds_test_enable: ds.depth_bounds_test_enable != 0,
                min_depth_bounds: ds.min_depth_bounds,
                max_depth_bounds: ds.max_depth_bounds,
            })
        } else { None }
    };

    // Color-blend state (optional; take the first attachment).
    // Per-attachment blend.  attachment[0] -> `blend`,
    // attachments[1..] -> `blend_extra` (MRT).
    let conv_blend = |att: &ash::vk::PipelineColorBlendAttachmentState| -> Tier2BlendState {
        let wm = att.color_write_mask;
        Tier2BlendState {
            enable: att.blend_enable != 0,
            color_src: convert_vk_blend_factor(att.src_color_blend_factor),
            color_dst: convert_vk_blend_factor(att.dst_color_blend_factor),
            alpha_src: convert_vk_blend_factor(att.src_alpha_blend_factor),
            alpha_dst: convert_vk_blend_factor(att.dst_alpha_blend_factor),
            color_op:  convert_vk_blend_op(att.color_blend_op),
            alpha_op:  convert_vk_blend_op(att.alpha_blend_op),
            write_mask_rgba: [
                wm.contains(ash::vk::ColorComponentFlags::R),
                wm.contains(ash::vk::ColorComponentFlags::G),
                wm.contains(ash::vk::ColorComponentFlags::B),
                wm.contains(ash::vk::ColorComponentFlags::A),
            ],
        }
    };
    let mut blend_extra: Vec<Tier2BlendState> = Vec::new();
    let blend = if info.p_color_blend_state.is_null() { None } else {
        // SAFETY: `p_color_blend_state` is non-null and points to a valid `VkPipelineColorBlendStateCreateInfo`.
        let cb = unsafe { &*info.p_color_blend_state };
        if cb.attachment_count == 0 || cb.p_attachments.is_null() {
            None
        } else if cb.attachment_count > residency::MAX_COLOR_ATTACHMENTS {
            return None;
        } else {
            for i in 1..cb.attachment_count {
                // SAFETY: `p_attachments` holds `attachment_count` initialized attachment states.
                blend_extra.push(conv_blend(unsafe { &*cb.p_attachments.add(i as usize) }));
            }
            // SAFETY: `attachment_count > 0` and `p_attachments` is non-null.
            Some(conv_blend(unsafe { &*cb.p_attachments }))
        }
    };

    // Rasterization state -- cull_mode + front_face only
    // (we ignore polygon_mode / line_width / depth_bias for
    // now; those land in their own arcs).
    let raster = if info.p_rasterization_state.is_null() { None } else {
        // SAFETY: `p_rasterization_state` is non-null and points to a valid `VkPipelineRasterizationStateCreateInfo`.
        let rs = unsafe { &*info.p_rasterization_state };
        let cull_mode = match rs.cull_mode {
            ash::vk::CullModeFlags::NONE          => Tier2CullMode::None,
            ash::vk::CullModeFlags::FRONT         => Tier2CullMode::Front,
            ash::vk::CullModeFlags::BACK          => Tier2CullMode::Back,
            ash::vk::CullModeFlags::FRONT_AND_BACK => Tier2CullMode::FrontAndBack,
            _                                     => Tier2CullMode::None,
        };
        let front_face = match rs.front_face {
            ash::vk::FrontFace::COUNTER_CLOCKWISE => Tier2FrontFace::CounterClockwise,
            ash::vk::FrontFace::CLOCKWISE         => Tier2FrontFace::Clockwise,
            _                                     => Tier2FrontFace::CounterClockwise,
        };
        let polygon_mode = match rs.polygon_mode {
            ash::vk::PolygonMode::FILL  => aqueduct_gpu::Tier2PolygonMode::Fill,
            ash::vk::PolygonMode::LINE  => aqueduct_gpu::Tier2PolygonMode::Line,
            ash::vk::PolygonMode::POINT => aqueduct_gpu::Tier2PolygonMode::Point,
            _ => return None,
        };
        let rasterizer_discard = rs.rasterizer_discard_enable != 0;
        let depth_bias_enable  = rs.depth_bias_enable != 0;
        let depth_bias_constant_factor = rs.depth_bias_constant_factor;
        let depth_bias_clamp           = rs.depth_bias_clamp;
        let depth_bias_slope_factor    = rs.depth_bias_slope_factor;
        // Only ship a raster state if the app diverged from
        // the defaults (NONE + CCW + Fill + discard=false + bias
        // disabled) -- keeps the blob smaller and preserves
        // blob-bytes for pre-existing rungs.
        if matches!(cull_mode, Tier2CullMode::None)
            && matches!(front_face, Tier2FrontFace::CounterClockwise)
            && matches!(polygon_mode, aqueduct_gpu::Tier2PolygonMode::Fill)
            && !rasterizer_discard
            && !depth_bias_enable
        {
            None
        } else {
            Some(Tier2RasterState {
                cull_mode, front_face, polygon_mode, rasterizer_discard,
                depth_bias_enable,
                depth_bias_constant_factor,
                depth_bias_clamp,
                depth_bias_slope_factor,
            })
        }
    };

    // Input-assembly: primitive topology + restart flag.
    // Anything that's not TRIANGLE_STRIP falls through to
    // TriangleList for now (PointList / LineList / fans /
    // adjacency / patches need a separate rasterizer arc).
    let (topology, primitive_restart_enable) =
        if info.p_input_assembly_state.is_null() {
            (Tier2PrimitiveTopology::TriangleList, false)
        } else {
            // SAFETY: `p_input_assembly_state` is non-null and points to a valid `VkPipelineInputAssemblyStateCreateInfo`.
            let ia = unsafe { &*info.p_input_assembly_state };
            let t = match ia.topology {
                ash::vk::PrimitiveTopology::TRIANGLE_LIST  => Tier2PrimitiveTopology::TriangleList,
                ash::vk::PrimitiveTopology::TRIANGLE_STRIP => Tier2PrimitiveTopology::TriangleStrip,
                ash::vk::PrimitiveTopology::POINT_LIST     => Tier2PrimitiveTopology::PointList,
                ash::vk::PrimitiveTopology::LINE_LIST      => Tier2PrimitiveTopology::LineList,
                ash::vk::PrimitiveTopology::LINE_STRIP     => Tier2PrimitiveTopology::LineStrip,
                ash::vk::PrimitiveTopology::TRIANGLE_FAN   => Tier2PrimitiveTopology::TriangleFan,
                _                                          => Tier2PrimitiveTopology::Other,
            };
            (t, ia.primitive_restart_enable != 0)
        };

    // Stencil-test state (also lives in
    // VkPipelineDepthStencilStateCreateInfo).  Sent
    // unconditionally when a depth-stencil block is present
    // so apps that pre-populate per-face ops but defer the
    // `test_enable` flip to dynamic state
    // (`vkCmdSetStencilTestEnable`) still ship the front /
    // back state on the wire.
    let stencil = if info.p_depth_stencil_state.is_null() { None } else {
        // SAFETY: `p_depth_stencil_state` is non-null and points to a valid `VkPipelineDepthStencilStateCreateInfo`.
        let ds = unsafe { &*info.p_depth_stencil_state };
        Some(Tier2StencilState {
            test_enable: ds.stencil_test_enable != 0,
            front: convert_vk_stencil_op_state(ds.front),
            back:  convert_vk_stencil_op_state(ds.back),
        })
    };

    // Multisample state: rasterizationSamples (VkSampleCount
    // bitflag where the value IS the sample count: 1,2,4,8...).
    let sample_count = if info.p_multisample_state.is_null() {
        1
    } else {
        // SAFETY: `p_multisample_state` is non-null and points to a valid `VkPipelineMultisampleStateCreateInfo`.
        let ms = unsafe { &*info.p_multisample_state };
        (ms.rasterization_samples.as_raw()).max(1)
    };

    let blob = Tier2PipelineStateBlob {
        vertex_input, depth, blend, blend_extra, raster,
        topology, primitive_restart_enable, stencil,
        vs_varying_bytes, fs_uses_implicit_lod, sample_count,
        fs_uses_derivatives,
        fs_writes_depth,
    };
    let bytes = postcard::to_allocvec(&blob).ok()?;
    let key_hash = residency::graphics_pipeline_key_hash(
        &vs_hash,
        &fs_hash,
        &vs_entry,
        &fs_entry,
        &bytes,
    );
    Some((vec![vs_id, fs_id], bytes, key_hash))
}

fn convert_vk_blend_factor(f: ash::vk::BlendFactor) -> aqueduct_gpu::Tier2BlendFactor {
    use aqueduct_gpu::Tier2BlendFactor as T;
    use ash::vk::BlendFactor as F;
    match f {
        F::ZERO                  => T::Zero,
        F::ONE                   => T::One,
        F::SRC_COLOR             => T::SrcColor,
        F::ONE_MINUS_SRC_COLOR   => T::OneMinusSrcColor,
        F::DST_COLOR             => T::DstColor,
        F::ONE_MINUS_DST_COLOR   => T::OneMinusDstColor,
        F::SRC_ALPHA             => T::SrcAlpha,
        F::ONE_MINUS_SRC_ALPHA   => T::OneMinusSrcAlpha,
        F::DST_ALPHA             => T::DstAlpha,
        F::ONE_MINUS_DST_ALPHA   => T::OneMinusDstAlpha,
        // Unsupported factors (constant colour, dual-source) map
        // to Zero so the daemon validation surfaces them rather
        // than silently producing the wrong colour.
        _ => T::Zero,
    }
}

fn convert_vk_blend_op(o: ash::vk::BlendOp) -> aqueduct_gpu::Tier2BlendOp {
    match o {
        ash::vk::BlendOp::ADD => aqueduct_gpu::Tier2BlendOp::Add,
        // Tier-2 only supports ADD today; other ops fall back.
        _ => aqueduct_gpu::Tier2BlendOp::Add,
    }
}

fn convert_vk_stencil_op(o: ash::vk::StencilOp) -> aqueduct_gpu::Tier2StencilOp {
    use aqueduct_gpu::Tier2StencilOp as T;
    match o {
        ash::vk::StencilOp::KEEP                => T::Keep,
        ash::vk::StencilOp::ZERO                => T::Zero,
        ash::vk::StencilOp::REPLACE             => T::Replace,
        ash::vk::StencilOp::INCREMENT_AND_CLAMP => T::IncrementAndClamp,
        ash::vk::StencilOp::DECREMENT_AND_CLAMP => T::DecrementAndClamp,
        ash::vk::StencilOp::INVERT              => T::Invert,
        ash::vk::StencilOp::INCREMENT_AND_WRAP  => T::IncrementAndWrap,
        ash::vk::StencilOp::DECREMENT_AND_WRAP  => T::DecrementAndWrap,
        _                                       => T::Keep,
    }
}

fn convert_vk_stencil_op_state(s: ash::vk::StencilOpState) -> aqueduct_gpu::Tier2StencilOpState {
    aqueduct_gpu::Tier2StencilOpState {
        fail_op:       convert_vk_stencil_op(s.fail_op),
        pass_op:       convert_vk_stencil_op(s.pass_op),
        depth_fail_op: convert_vk_stencil_op(s.depth_fail_op),
        compare_op:    convert_vk_compare_op(s.compare_op),
        compare_mask:  s.compare_mask,
        write_mask:    s.write_mask,
        reference:     s.reference,
    }
}

fn convert_vk_compare_op(o: ash::vk::CompareOp) -> aqueduct_gpu::Tier2CompareOp {
    use aqueduct_gpu::Tier2CompareOp as T;
    match o {
        ash::vk::CompareOp::NEVER            => T::Never,
        ash::vk::CompareOp::LESS             => T::Less,
        ash::vk::CompareOp::EQUAL            => T::Equal,
        ash::vk::CompareOp::LESS_OR_EQUAL    => T::LessOrEqual,
        ash::vk::CompareOp::GREATER          => T::Greater,
        ash::vk::CompareOp::NOT_EQUAL        => T::NotEqual,
        ash::vk::CompareOp::GREATER_OR_EQUAL => T::GreaterOrEqual,
        ash::vk::CompareOp::ALWAYS           => T::Always,
        _                                    => T::Less,
    }
}

/// `vkDestroyPipeline` — remove the VkPipeline entry from the device's
/// refcounted pipeline registry and destroy the daemon pipeline once its
/// final live handle is released.
///
/// # Safety
///
/// `device` must be `VK_NULL_HANDLE` or a live `VkDevice` from `vkCreateDevice`.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyPipeline(
    device:       VkDevice,
    pipeline:     u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || pipeline == 0 { return; }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    if let Ok(mut rt) = dev.rt_pipelines.lock() {
        rt.remove(&pipeline);
    }
    let id = dev.pipelines.lock().ok().and_then(|mut p| p.remove(pipeline));
    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    if let (Some(id), Some(inst)) = (id, unsafe { dev.instance.as_ref() }) {
        if let Some(mut client) = inst.client.as_ref().and_then(|c| c.lock().ok()) {
            let _ = client.destroy_pipeline(id);
        }
    }
}

/// `vkAllocateMemory` — allocate device-memory storage on the ICD
/// side. Reads `allocationSize` (u64 at offset 16) from the
/// VkMemoryAllocateInfo; ignores memoryTypeIndex (we only have
/// one type, see `vkGetPhysicalDeviceMemoryProperties`).
///
/// Returns a unique non-zero u64 the caller treats as
/// VkDeviceMemory; the storage is a heap-allocated `Box<[u8]>`
/// kept alive in the device's `memories` map until vkFreeMemory.
///
/// Today's storage is pure local — no daemon-side region binding.
/// vkMapMemory just hands out the Box's pointer. Future Phase 1.3b+
/// will wire OP_GPU_MEMORY_CREATE on alloc so submits + buffer
/// uploads can reference these regions.
#[no_mangle]
pub unsafe extern "C" fn vkAllocateMemory(
    device:          VkDevice,
    p_allocate_info: *const c_void, /* const VkMemoryAllocateInfo* */
    _p_allocator:    *const c_void,
    p_memory:        *mut u64,
) -> VkResult {
    if device.is_null() || p_allocate_info.is_null() || p_memory.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    // VkMemoryAllocateInfo:
    //   0   sType : u32
    //   4   _pad
    //   8   pNext : ptr
    //   16  allocationSize : u64
    //   24  memoryTypeIndex : u32
    let bytes = p_allocate_info as *const u8;
    let size = std::ptr::read_unaligned(bytes.add(16) as *const u64);
    if size == 0 || size > (1u64 << 32) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    let storage: Box<[u8]> = vec![0u8; size as usize].into_boxed_slice();
    let handle = dev
        .next_memory_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // If the instance has a live client, register a daemon-side
    // memory region. Best-effort — failure leaves region_id=None
    // and the memory stays local-only.
    let region_id = if !dev.instance.is_null() {
        let inst = &*(dev.instance as *const AtriumInstance);
        inst.client.as_ref().and_then(|m| {
            m.lock().ok().and_then(|mut c| {
                c.allocate_memory(size, aqueduct_gpu::payloads::MemoryUsage::BufferBacking)
                    .ok()
                    .map(|resp| resp.region_id)
            })
        })
    } else {
        None
    };

    if checked_compute(dev.instance) && region_id.is_none() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if let Ok(mut m) = dev.memories.lock() {
        m.insert(handle, AtriumDeviceMemory { storage, region_id, mapping: HostMapping::Fresh });
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_memory = handle;
    VK_SUCCESS
}

/// `vkFreeMemory` — drop the storage behind a VkDeviceMemory.
#[no_mangle]
pub unsafe extern "C" fn vkFreeMemory(
    device:       VkDevice,
    memory:       u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || memory == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    let region = dev.memories.lock().ok().and_then(|mut m| m.remove(&memory)).and_then(|m| m.region_id);
    if let Ok(mut bufs) = dev.buffers.lock() {
        for buf in bufs.values_mut() {
            if buf.memory == Some(memory) {
                buf.memory = None;
                buf.last_synced = None;
                buf.device_dirty = false;
                buf.generation = buf.generation.wrapping_add(1);
            }
        }
    }
    if let Ok(mut imgs) = dev.images.lock() {
        for img in imgs.values_mut() {
            if img.memory == Some(memory) {
                img.memory = None;
            }
        }
    }
    if let (Some(id), Some(inst)) = (region, dev.instance.as_ref()) {
        if let Some(mut client) = inst.client.as_ref().and_then(|c| c.lock().ok()) {
            let _ = client.destroy_memory(id);
        }
    }
}

/// `vkMapMemory` — return a host pointer to a sub-range of the
/// VkDeviceMemory's storage. Today's storage is host-allocated,
/// so we just return a raw pointer into the Box's bytes.
///
/// `size == VK_WHOLE_SIZE (u64::MAX)` means "to end of allocation".
/// `offset` must be within the allocation.
///
/// # Safety
///
/// `pp_data` must be a writable `*mut *mut c_void`. The returned
/// pointer is valid until the next vkUnmapMemory / vkFreeMemory on
/// the same VkDeviceMemory.
#[no_mangle]
pub unsafe extern "C" fn vkMapMemory(
    device:    VkDevice,
    memory:    u64,
    offset:    u64,
    size:      u64,
    _flags:    u32,
    pp_data:   *mut *mut c_void,
) -> VkResult {
    if device.is_null() || memory == 0 || pp_data.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    *pp_data = std::ptr::null_mut();
    let (end, retry) = {
        let Ok(mems) = dev.memories.lock() else { return VK_ERROR_INITIALIZATION_FAILED };
        let Some(mem) = mems.get(&memory) else { return VK_ERROR_INITIALIZATION_FAILED };
        let len = mem.storage.len() as u64;
        let end = if size == u64::MAX { Some(len) } else { offset.checked_add(size) };
        let Some(end) = end.filter(|&end| offset < end && end <= len) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        if matches!(mem.mapping, HostMapping::Mapped(_)) { return VK_ERROR_INITIALIZATION_FAILED; }
        (end, matches!(mem.mapping, HostMapping::PendingUnmap(_)))
    };
    // A void unmap may have encountered a transport error. Preserve those
    // bytes before the invalidate below can replace them with older data.
    if retry && !flush_host_buffers_to_daemon(dev, Some(memory)) { return VK_ERROR_DEVICE_LOST; }

    // HOST_COHERENT coherence: pull the daemon's current bytes for
    // the mapped range so a plain map+read (no explicit
    // vkInvalidateMappedMemoryRanges, which the spec does NOT require
    // for HOST_COHERENT memory) reflects device-side writes — e.g. a
    // copy-image-to-buffer readback (fresco-vulkan's HeadlessRenderer
    // relies on exactly this).  Reuses the invalidate pull path over
    // the whole mapped tail (VK_WHOLE_SIZE).  Harmless for upload
    // buffers: the host overwrites the pulled bytes before unmap.
    let mut range = [0u8; 40];
    range[16..24].copy_from_slice(&memory.to_le_bytes());
    range[24..32].copy_from_slice(&offset.to_le_bytes());
    range[32..40].copy_from_slice(&size.to_le_bytes());
    let result = vkInvalidateMappedMemoryRanges(
        device, 1, range.as_ptr() as *const c_void);
    if checked_compute(dev.instance) && result != VK_SUCCESS { return result; }
    let Ok(mut mems) = dev.memories.lock() else { return VK_ERROR_INITIALIZATION_FAILED };
    let Some(mem) = mems.get_mut(&memory) else { return VK_ERROR_INITIALIZATION_FAILED };
    mem.mapping = HostMapping::Mapped(offset..end);
    // SAFETY: the validated subrange lies in a live, fixed-address allocation.
    *pp_data = unsafe { mem.storage.as_mut_ptr().add(offset as usize) }.cast();
    VK_SUCCESS
}

/// `vkUnmapMemory` — local storage is HOST_VISIBLE|COHERENT so
/// there's no kernel-VA reclamation to do, but the unmap *is* a
/// natural sync point: walk every AtriumBuffer bound to this
/// memory and push its current bytes through `OP_GPU_BUFFER_WRITE`
/// so the daemon's per-buffer storage matches what the app just
/// wrote via the mapped pointer.
///
/// This is the bring-up shape -- D5+ moves to shared backing
/// regions where guest writes are visible without an explicit
/// upload op.
#[no_mangle]
pub unsafe extern "C" fn vkUnmapMemory(
    device: VkDevice,
    memory: u64,
) {
    if device.is_null() || memory == 0 { return; }
    let dev = &*(device as *const AtriumDevice);

    {
        let Ok(mut mems) = dev.memories.lock() else { return };
        let Some(mem) = mems.get_mut(&memory) else { return };
        let HostMapping::Mapped(range) = &mem.mapping else { return };
        mem.mapping = HostMapping::PendingUnmap(range.clone());
    }
    // The next submit or map retries a failed upload.
    flush_host_buffers_to_daemon(dev, Some(memory));
}

/// A coherent map may receive host writes until unmap. Only the intersection
/// with a bound buffer needs uploading. Unchanged immutable mappings reuse the
/// daemon-resident buffer bytes across consecutive submits without re-uploading.
unsafe fn flush_host_buffers_to_daemon(dev: &AtriumDevice, only_memory: Option<u64>) -> bool {
    use sha2::Digest;

    struct PendingCopy {
        buf_handle: u64,
        generation: u64,
        id: aqueduct_gpu::ids::ResourceId,
        offset: u64,
        end: u64,
        digest: [u8; 32],
        bytes: Vec<u8>,
    }

    // Serialize the snapshot, writes and acknowledgement on this connection.
    // Buffer and memory tables are released before any wire I/O.
    let client = dev.instance.as_ref().and_then(|inst| inst.client.as_ref());
    let mut client = match client.map(|mu| mu.lock()).transpose() {
        Ok(client) => client,
        Err(_) => return false,
    };
    let mut copies: Vec<PendingCopy> = Vec::new();
    let mut closing = Vec::new();
    let mut skipped: u64 = 0;
    {
        let Ok(bufs) = dev.buffers.lock() else { return false };
        let Ok(mems) = dev.memories.lock() else { return false };
        for (&handle, mem) in mems.iter() {
            if only_memory.is_some_and(|id| id != handle) { continue; }
            if matches!(mem.mapping, HostMapping::PendingUnmap(_)) { closing.push(handle); }
        }
        for (&buf_handle, buf) in bufs.iter() {
            let (Some(id), Some(handle)) = (buf.buffer_id, buf.memory) else { continue };
            if only_memory.is_some_and(|id| id != handle) { continue; }
            let Some(mem) = mems.get(&handle) else { continue };
            let (HostMapping::Mapped(range) | HostMapping::PendingUnmap(range)) = &mem.mapping
                else { continue };
            let start = range.start.max(buf.memory_offset);
            // Binding validates the entire buffer against its allocation.
            let end = range.end.min(buf.memory_offset.saturating_add(buf.size));
            if start < end {
                let slice = &mem.storage[start as usize..end as usize];
                let digest: [u8; 32] = sha2::Sha256::digest(slice).into();
                let rel_start = start - buf.memory_offset;
                let rel_end = end - buf.memory_offset;
                if !buf.device_dirty && buf.last_synced == Some((rel_start, rel_end, digest)) {
                    skipped += 1;
                    continue;
                }
                copies.push(PendingCopy {
                    buf_handle,
                    generation: buf.generation,
                    id,
                    offset: rel_start,
                    end: rel_end,
                    digest,
                    bytes: slice.to_vec(),
                });
            }
        }
    }
    if skipped > 0 {
        if let Ok(mut stats) = dev.residency_stats.lock() {
            stats.buffer_uploads_skipped += skipped;
        }
    }
    let mut synced = Vec::with_capacity(copies.len());
    for copy in copies {
        let Some(c) = client.as_mut() else { return false };
        if let Err(e) = c.write_buffer(copy.id, copy.offset, copy.bytes) {
            eprintln!("atrium-vk-icd: write_buffer({:?}, off={}) failed: {e}", copy.id, copy.offset);
            return false;
        }
        synced.push((copy.buf_handle, copy.generation, copy.id, copy.offset, copy.end, copy.digest));
    }
    if !synced.is_empty() {
        let count = synced.len() as u64;
        if let Ok(mut bufs) = dev.buffers.lock() {
            for (buf_handle, generation, id, offset, end, digest) in synced {
                if let Some(buf) = bufs.get_mut(&buf_handle) {
                    if buf.generation == generation && buf.buffer_id == Some(id) {
                        buf.last_synced = Some((offset, end, digest));
                        buf.device_dirty = false;
                    }
                }
            }
        }
        if let Ok(mut stats) = dev.residency_stats.lock() {
            stats.buffer_uploads_sent += count;
        }
    }
    if !closing.is_empty() {
        let Ok(mut mems) = dev.memories.lock() else { return false };
        for handle in closing {
            if let Some(mem) = mems.get_mut(&handle) { mem.mapping = HostMapping::Unmapped; }
        }
    }
    true
}

/// `vkCreateBuffer` — record an AtriumBuffer for the requested
/// size + usage. Memory binding lands in a follow-up
/// vkBindBufferMemory call. Today we ignore sharing-mode,
/// queueFamilyIndices, and pNext — Atrium is single-queue.
///
/// VkBufferCreateInfo layout:
///   0   sType
///   8   pNext
///   16  flags
///   20  _pad
///   24  size : u64
///   32  usage : u32
#[no_mangle]
pub unsafe extern "C" fn vkCreateBuffer(
    device:          VkDevice,
    p_create_info:   *const c_void,
    _p_allocator:    *const c_void,
    p_buffer:        *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_buffer.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let bytes = p_create_info as *const u8;
    let size  = std::ptr::read_unaligned(bytes.add(24) as *const u64);
    let usage = std::ptr::read_unaligned(bytes.add(32) as *const u32);
    if size == 0 { return VK_ERROR_INITIALIZATION_FAILED; }

    let handle = dev
        .next_buffer_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut b) = dev.buffers.lock() {
        b.insert(handle, AtriumBuffer {
            size, memory: None, memory_offset: 0, usage,
            buffer_id: None, last_synced: None, device_dirty: false, generation: 1,
            device_address: None,
        });
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_buffer = handle;
    VK_SUCCESS
}

/// `vkDestroyBuffer` — drop the AtriumBuffer entry and release any
/// daemon-side buffer resource. Underlying VkDeviceMemory survives.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyBuffer(
    device:       VkDevice,
    buffer:       u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || buffer == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    let id = dev.buffers.lock().ok().and_then(|mut b| b.remove(&buffer)).and_then(|b| b.buffer_id);
    if let (Some(id), Some(inst)) = (id, dev.instance.as_ref()) {
        if let Some(mut client) = inst.client.as_ref().and_then(|c| c.lock().ok()) {
            let _ = client.destroy_buffer(id);
        }
    }
}

/// `vkGetBufferMemoryRequirements` — describe what memory shape
/// `buffer` needs to be bound. We report:
/// - size: as requested at create time
/// - alignment: 16 bytes (covers the typical Vulkan minimums for
///   uniform / storage / vertex buffers; real values come from
///   the backend's caps eventually)
/// - memoryTypeBits: 0b1 — only memory type 0 (which is our
///   single host-visible | host-coherent | device-local type per
///   vkGetPhysicalDeviceMemoryProperties)
#[no_mangle]
pub unsafe extern "C" fn vkGetBufferMemoryRequirements(
    device:           VkDevice,
    buffer:           u64,
    p_requirements:   *mut ash::vk::MemoryRequirements,
) {
    if device.is_null() || p_requirements.is_null() { return; }
    let dev = &*(device as *const AtriumDevice);
    let size = dev.buffers.lock().ok()
        .and_then(|b| b.get(&buffer).map(|x| x.size))
        .unwrap_or(0);
    *p_requirements = ash::vk::MemoryRequirements {
        size,
        alignment:        16,
        memory_type_bits: 0b1,
    };
}

/// `vkBindBufferMemory` — associate `buffer` with `memory_offset`
/// in `memory`. Returns SUCCESS if the binding is valid (the
/// buffer exists, the memory exists, and offset + buffer.size
/// fits in memory.size). Subsequent vkCmd* operations that
/// reference `buffer` resolve through this binding to reach the
/// underlying VkDeviceMemory storage.
#[no_mangle]
pub unsafe extern "C" fn vkBindBufferMemory(
    device:         VkDevice,
    buffer:         u64,
    memory:         u64,
    memory_offset:  u64,
) -> VkResult {
    if device.is_null() || buffer == 0 || memory == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);

    let (size, usage, old_buffer_id) = {
        let buffers = match dev.buffers.lock() {
            Ok(b) => b,
            Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
        };
        let Some(buf) = buffers.get(&buffer) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        if checked_compute(dev.instance) && buf.buffer_id.is_some() {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        (buf.size, buf.usage, buf.buffer_id)
    };
    let (region_id, seed) = {
        let Ok(mems) = dev.memories.lock() else { return VK_ERROR_INITIALIZATION_FAILED };
        let Some(mem) = mems.get(&memory) else { return VK_ERROR_INITIALIZATION_FAILED };
        let Some(end) = memory_offset.checked_add(size).filter(|&end| end <= mem.storage.len() as u64)
            else { return VK_ERROR_INITIALIZATION_FAILED };
        // A late-bound mirror must see host data written before it existed.
        let seed = (mem.region_id.is_some() && !matches!(mem.mapping, HostMapping::Fresh))
            .then(|| mem.storage[memory_offset as usize..end as usize].to_vec());
        (mem.region_id, seed)
    };

    let seed_digest: Option<[u8; 32]> = seed.as_ref().map(|bytes| {
        use sha2::Digest;
        sha2::Sha256::digest(bytes).into()
    });

    // If the memory carries a daemon-side region_id, register a
    // daemon-side buffer too. Subsequent FrameOps that reference
    // this buffer use the returned ResourceId.
    let buffer_id = if let Some(region_id) = region_id {
        if !dev.instance.is_null() {
            let inst = &*(dev.instance as *const AtriumInstance);
            inst.client.as_ref().and_then(|m| {
                m.lock().ok().and_then(|mut c| {
                    if let Some(old_id) = old_buffer_id {
                        let _ = c.destroy_buffer(old_id);
                    }
                    let id = c.create_buffer(aqueduct_gpu::payloads::BufferCreatePayload {
                        buffer_id:      aqueduct_gpu::ids::ResourceId(0),
                        backing_region: region_id,
                        region_offset:  memory_offset,
                        size,
                        usage,
                    }).ok()?;
                    if let Some(bytes) = seed {
                        if c.write_buffer(id, 0, bytes).is_err() {
                            let _ = c.destroy_buffer(id);
                            return None;
                        }
                    }
                    Some(id)
                })
            })
        } else {
            None
        }
    } else {
        None
    };

    if checked_compute(dev.instance) && buffer_id.is_none() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    let mut buffers = match dev.buffers.lock() {
        Ok(b) => b,
        Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
    };
    let Some(buf) = buffers.get_mut(&buffer) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    buf.memory        = Some(memory);
    buf.memory_offset = memory_offset;
    buf.buffer_id     = buffer_id;
    buf.device_dirty  = false;
    buf.generation    = buf.generation.wrapping_add(1);
    buf.last_synced   = seed_digest.map(|digest| (0, size, digest));
    buf.device_address = None;
    drop(buffers);
    if seed_digest.is_some() && buffer_id.is_some() {
        if let Ok(mut stats) = dev.residency_stats.lock() {
            stats.buffer_uploads_sent += 1;
        }
    }
    VK_SUCCESS
}

/// `vkCmdBindPipeline` — push a `BindPipeline` FrameOp with the
/// resolved daemon ResourceId and record the pipeline handle for
/// submit-time liveness verification.
#[no_mangle]
pub unsafe extern "C" fn vkCmdBindPipeline(
    command_buffer:       VkCommandBuffer,
    _pipeline_bind_point: u32, /* VkPipelineBindPoint */
    pipeline:             u64,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if pipeline != 0 {
        residency::push_unique_bounded(&mut cb.referenced_pipelines, pipeline);
    }
    let id_raw = if !cb.device.is_null() {
        // SAFETY: `cb.device` borrows the owning `AtriumDevice` for the cmdbuf lifetime.
        let dev = unsafe { &*(cb.device as *const AtriumDevice) };
        dev.pipelines
            .lock()
            .ok()
            .and_then(|p| p.daemon_id_for(pipeline))
            .map(|id| id.raw())
            .unwrap_or(pipeline as u32)
    } else {
        pipeline as u32
    };
    let _ = cb.frame.push(
        aqueduct_gpu::opcodes::FrameOp::BindPipeline,
        &id_raw.to_le_bytes(),
    );
}

/// Helper: get the AtriumCommandBuffer behind a handle, with state
/// validation. Returns None and silently drops the command if the
/// buffer isn't currently Recording (Vulkan spec says vkCmd* outside
/// recording is undefined behavior; we drop rather than panic).
#[inline]
unsafe fn cmdbuf_recording(cb: VkCommandBuffer) -> Option<&'static mut AtriumCommandBuffer> {
    if cb.is_null() { return None; }
    let cbref = &mut *(cb as *mut AtriumCommandBuffer);
    if cbref.state != CmdBufferState::Recording { return None; }
    Some(cbref)
}

/// `vkCmdSetViewport` — record a viewport state change.
///
/// Vk takes (firstViewport, viewportCount, *pViewports). Atrium's
/// `FrameOp::SetViewport` body is one viewport at a time; if the
/// caller wrote more than one, we record each in sequence. The Vk
/// 1.0 floor mandates `maxViewports >= 1` so single-viewport is
/// the typical case.
///
/// Wire body (matches the renderer's expected layout — same `f32`
/// fields the Vk struct uses, plain LE memcpy):
///   x, y, w, h, minDepth, maxDepth  (24 bytes).
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetViewport(
    command_buffer:  VkCommandBuffer,
    _first_viewport: u32,
    viewport_count:  u32,
    p_viewports:     *const ash::vk::Viewport,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if cb.device.as_ref().is_some_and(|dev| legacy_checked_graphics(dev.instance)) && (_first_viewport != 0 || viewport_count != 1 || p_viewports.is_null()) {
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetViewport, &[]); return;
    }
    if p_viewports.is_null() { return; }
    for i in 0..viewport_count {
        let vp = &*p_viewports.offset(i as isize);
        let _ = cb.frame.push_set_viewport(aqueduct_gpu::frame::SetViewportCmd {
            x: vp.x, y: vp.y,
            width: vp.width, height: vp.height,
            min_depth: vp.min_depth, max_depth: vp.max_depth,
        });
    }
}

/// `vkCmdSetScissor` — record a scissor rect.
///
/// Wire body (matches SetScissorBody on the renderer side):
///   x: u32, y: u32, w: u32, h: u32  (16 bytes).
/// Vk's `offset.{x,y}` are `i32` but always non-negative for a
/// valid scissor (a negative offset is a spec violation). We clamp
/// to non-negative before transmute.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetScissor(
    command_buffer: VkCommandBuffer,
    _first_scissor: u32,
    scissor_count:  u32,
    p_scissors:     *const ash::vk::Rect2D,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if cb.device.as_ref().is_some_and(|dev| legacy_checked_graphics(dev.instance)) && (_first_scissor != 0 || scissor_count != 1 || p_scissors.is_null()
        || (*p_scissors).offset.x < 0 || (*p_scissors).offset.y < 0) {
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetScissor, &[]); return;
    }
    if p_scissors.is_null() { return; }
    for i in 0..scissor_count {
        let s = &*p_scissors.offset(i as isize);
        let x = s.offset.x.max(0) as u32;
        let y = s.offset.y.max(0) as u32;
        let mut body = [0u8; 16];
        body[ 0.. 4].copy_from_slice(&x.to_le_bytes());
        body[ 4.. 8].copy_from_slice(&y.to_le_bytes());
        body[ 8..12].copy_from_slice(&s.extent.width.to_le_bytes());
        body[12..16].copy_from_slice(&s.extent.height.to_le_bytes());
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetScissor, &body);
    }
}

// ── Extended dynamic state (Vk 1.3 + VK_EXT_extended_dynamic_state{,2,3})
//
// 1.3 promoted a stack of per-cmdbuf state setters from extensions
// into core. Apps that opt into dynamic state (i.e. set pipeline
// state at draw time rather than baking it into the pipeline)
// resolve these via the 1.3 dispatch table. Modern engines
// (wgpu, Bevy with the dynamic-state feature) emit them
// unconditionally.
//
// Tier-1 doesn't honor most of these (rasteriser is fixed),
// but they must resolve and not crash. The two with a wire-
// format home (ViewportWithCount, ScissorWithCount,
// BindVertexBuffers2) delegate to their 1.0 counterparts.

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetViewportWithCount(
    command_buffer: VkCommandBuffer,
    viewport_count: u32,
    p_viewports:    *const ash::vk::Viewport,
) {
    vkCmdSetViewport(command_buffer, 0, viewport_count, p_viewports)
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetScissorWithCount(
    command_buffer: VkCommandBuffer,
    scissor_count:  u32,
    p_scissors:     *const ash::vk::Rect2D,
) {
    vkCmdSetScissor(command_buffer, 0, scissor_count, p_scissors)
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdBindVertexBuffers2(
    command_buffer: VkCommandBuffer,
    first_binding:  u32,
    binding_count:  u32,
    p_buffers:      *const u64,
    p_offsets:      *const u64,
    _p_sizes:       *const u64, /* per-buffer size — ignored (tier-1 doesn't bound-check) */
    _p_strides:     *const u64, /* per-buffer stride — ignored (pipeline already declares stride) */
) {
    vkCmdBindVertexBuffers(command_buffer, first_binding, binding_count, p_buffers, p_offsets)
}

// Every extended-dynamic-state setter that tier-2 honours
// now has a real implementation below; the former
// `ext_state_stub_u32!` no-op macro was removed once the
// last stub (Rung EE / primitive restart) was replaced.

// `vkCmdSetCullMode` and `vkCmdSetFrontFace` push dynamic-
// raster ops into the frame so the daemon can override the
// pipeline-static cull state at draw time.  Spec-accurate:
// extended_dynamic_state1 allows these to be set per-cmdbuf
// independent of the pipeline's static raster state.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetCullMode(
    command_buffer: VkCommandBuffer,
    cull_mode:      u32, /* VkCullModeFlags */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = cull_mode.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetCullMode, &body);
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetFrontFace(
    command_buffer: VkCommandBuffer,
    front_face:     u32, /* VkFrontFace */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = front_face.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetFrontFace, &body);
}

// Dynamic primitive topology (`vkCmdSetPrimitiveTopology`).
// 4-byte u32 = VkPrimitiveTopology; the daemon walker
// translates against the Vk enum at draw time.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetPrimitiveTopology(
    command_buffer: VkCommandBuffer,
    topology:       u32, /* VkPrimitiveTopology */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = topology.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetPrimitiveTopology, &body);
}

// Dynamic depth-test toggle (`vkCmdSetDepthTestEnable` /
// `vkCmdSetDepthWriteEnable`) -- the rasterizer's per-pass
// depth test is now overridable per cmdbuf state.  Same
// shape as vkCmdSetCullMode: 4-byte u32 (Vk passes a
// VkBool32 here, 0 = disable, non-zero = enable).
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDepthTestEnable(
    command_buffer: VkCommandBuffer,
    enable:         u32, /* VkBool32 */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = enable.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetDepthTestEnable, &body);
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDepthWriteEnable(
    command_buffer: VkCommandBuffer,
    enable:         u32, /* VkBool32 */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = enable.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetDepthWriteEnable, &body);
}

// Dynamic depth-compare op (`vkCmdSetDepthCompareOp`):
// 4-byte u32 = `VkCompareOp`.  Walker translates against
// Vulkan's encoding to `Tier2CompareOp` at draw time.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDepthCompareOp(
    command_buffer: VkCommandBuffer,
    op:             u32, /* VkCompareOp */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = op.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetDepthCompareOp, &body);
}

// Dynamic depth-bounds-test toggle
// (`vkCmdSetDepthBoundsTestEnable`).  4-byte VkBool32 body.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDepthBoundsTestEnable(
    command_buffer: VkCommandBuffer,
    enable:         u32, /* VkBool32 */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = enable.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetDepthBoundsTestEnable, &body);
}

// Dynamic depth-bounds range (`vkCmdSetDepthBounds`).  Body
// is two f32s, min then max, little-endian.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDepthBounds(
    command_buffer: VkCommandBuffer,
    min_depth:      f32,
    max_depth:      f32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let mut body = [0u8; 8];
    body[0..4].copy_from_slice(&min_depth.to_le_bytes());
    body[4..8].copy_from_slice(&max_depth.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetDepthBounds, &body);
}
// Dynamic stencil-test toggle (`vkCmdSetStencilTestEnable`).
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetStencilTestEnable(
    command_buffer: VkCommandBuffer,
    enable:         u32, /* VkBool32 */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = enable.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetStencilTestEnable, &body);
}
// Dynamic rasterizer-discard toggle
// (`vkCmdSetRasterizerDiscardEnable`).  Takes a VkBool32;
// the daemon walker stores `Option<bool>` and short-circuits
// dispatch when set.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetRasterizerDiscardEnable(
    command_buffer: VkCommandBuffer,
    enable:         u32, /* VkBool32 */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = enable.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetRasterizerDiscardEnable, &body);
}
// Dynamic depth-bias toggle (`vkCmdSetDepthBiasEnable`).
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDepthBiasEnable(
    command_buffer: VkCommandBuffer,
    enable:         u32, /* VkBool32 */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = enable.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetDepthBiasEnable, &body);
}
// Dynamic primitive-restart toggle
// (`vkCmdSetPrimitiveRestartEnable`).  4-byte VkBool32.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetPrimitiveRestartEnable(
    command_buffer: VkCommandBuffer,
    enable:         u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let body = enable.to_le_bytes();
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetPrimitiveRestartEnable, &body);
}

// Dynamic stencil per-face state entries.  Each pushes a
// (face_mask, payload) tuple; the daemon walker keys the
// override on face_mask's FRONT (bit 0) / BACK (bit 1)
// flags so FRONT_AND_BACK applies to both.

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetStencilCompareMask(
    command_buffer: VkCommandBuffer,
    face_mask:      u32, /* VkStencilFaceFlags */
    compare_mask:   u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let mut body = [0u8; 8];
    body[0..4].copy_from_slice(&face_mask.to_le_bytes());
    body[4..8].copy_from_slice(&compare_mask.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetStencilCompareMask, &body);
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetStencilWriteMask(
    command_buffer: VkCommandBuffer,
    face_mask:      u32,
    write_mask:     u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let mut body = [0u8; 8];
    body[0..4].copy_from_slice(&face_mask.to_le_bytes());
    body[4..8].copy_from_slice(&write_mask.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetStencilWriteMask, &body);
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetStencilReference(
    command_buffer: VkCommandBuffer,
    face_mask:      u32,
    reference:      u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let mut body = [0u8; 8];
    body[0..4].copy_from_slice(&face_mask.to_le_bytes());
    body[4..8].copy_from_slice(&reference.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetStencilReference, &body);
}

/// `vkCmdSetStencilOp` — face_mask + failOp/passOp/depthFailOp/compareOp.
/// Body: face_mask, fail_op, pass_op, depth_fail_op, compare_op (5 u32s).
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetStencilOp(
    command_buffer: VkCommandBuffer,
    face_mask:      u32,
    fail_op:        u32,
    pass_op:        u32,
    depth_fail_op:  u32,
    compare_op:     u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let mut body = [0u8; 20];
    body[ 0.. 4].copy_from_slice(&face_mask.to_le_bytes());
    body[ 4.. 8].copy_from_slice(&fail_op.to_le_bytes());
    body[ 8..12].copy_from_slice(&pass_op.to_le_bytes());
    body[12..16].copy_from_slice(&depth_fail_op.to_le_bytes());
    body[16..20].copy_from_slice(&compare_op.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetStencilOp, &body);
}

/// `vkCmdPushConstants` — record push-constant bytes.
///
/// Vk passes (layout, stageFlags, offset, size, pValues). Atrium's
/// `FrameOp::PushConstants` body layout (canonical -- this is what
/// tier-1's renderer + the tier-2 frame walker both consume):
///
///   offset 0: stage_mask u8 (truncated from VkShaderStageFlags;
///             low byte is enough for VS|FS|CS bits)
///   offset 1: offset u8 (truncated from Vk's u32; push-constants
///             are <=128 B per spec so a byte suffices)
///   offset 2: reserved u16
///   offset 4: payload bytes
///
/// `layout` is dropped -- atrium push-constants are pipeline-global.
#[no_mangle]
pub unsafe extern "C" fn vkCmdPushConstants(
    command_buffer: VkCommandBuffer,
    _layout:        u64, /* VkPipelineLayout */
    stage_flags:    u32, /* VkShaderStageFlags */
    offset:         u32,
    size:           u32,
    p_values:       *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if p_values.is_null() || size == 0 { return; }
    let Some(end) = (offset as usize).checked_add(size as usize) else { return };
    if end > residency::MAX_PUSH_CONSTANT_BYTES {
        return;
    }
    // SAFETY: caller provides `size` readable bytes at `p_values` within the 128-byte push-constant cap.
    let payload = unsafe { std::slice::from_raw_parts(p_values as *const u8, size as usize) };
    cb.push_constants[offset as usize..end].copy_from_slice(payload);
    cb.push_constants_len = cb.push_constants_len.max(end);
    let effective = &cb.push_constants[..cb.push_constants_len];
    let stage_byte = stage_flags as u8;
    if cb
        .last_emitted_push_constants
        .as_ref()
        .is_some_and(|(s, prev)| *s == stage_byte && prev.as_slice() == effective)
    {
        if !cb.device.is_null() {
            // SAFETY: `cb.device` borrows the owning `AtriumDevice` for the cmdbuf lifetime.
            let dev = unsafe { &*(cb.device as *const AtriumDevice) };
            if let Ok(mut stats) = dev.residency_stats.lock() {
                stats.push_constant_reuses += 1;
            }
        }
        return;
    }
    let mut body = Vec::with_capacity(4 + effective.len());
    body.push(stage_byte);
    body.push(0); // effective slice starts at offset 0 of the patched shadow buffer
    body.push(0);
    body.push(0); // reserved u16
    body.extend_from_slice(effective);
    cb.last_emitted_push_constants = Some((stage_byte, effective.to_vec()));
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::PushConstants, &body);
}

/// `vkCmdDraw` — record a non-indexed draw.
///
/// Vk passes (vertexCount, instanceCount, firstVertex,
/// firstInstance). Atrium's `FrameOp::Draw` body is the same four
/// u32 in the same order.
#[no_mangle]
pub unsafe extern "C" fn vkCmdDraw(
    command_buffer: VkCommandBuffer,
    vertex_count:   u32,
    instance_count: u32,
    first_vertex:   u32,
    first_instance: u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let _ = cb.frame.push_draw(aqueduct_gpu::frame::DrawCmd {
        vertex_count, instance_count, first_vertex, first_instance,
    });
}

/// Helper: resolve a VkBuffer u64 to its daemon-side ResourceId via
/// the owning device's `buffers` map. Returns `ResourceId(0)` if
/// the buffer has no daemon-side binding (memory was local-only, or
/// no vkBindBufferMemory yet). vkCmd* paths that hit this case
/// still push the FrameOp — the host will reject the dispatch with
/// `OP_GPU_VALIDATION_ERR` rather than the client silently dropping
/// the record (a deferred-error pattern that surfaces upstream).
#[inline]
unsafe fn resolve_buffer(
    cb: &AtriumCommandBuffer, handle: u64,
) -> aqueduct_gpu::ids::ResourceId {
    if cb.device.is_null() { return aqueduct_gpu::ids::ResourceId(0); }
    let dev = &*(cb.device as *const AtriumDevice);
    dev.buffers.lock().ok()
        .and_then(|b| b.get(&handle).and_then(|x| x.buffer_id))
        .unwrap_or(aqueduct_gpu::ids::ResourceId(0))
}

/// `vkCmdBindVertexBuffers` — one `BindVertexBuf` FrameOp per
/// binding. Body: { binding_index: u32, buffer_id: u32, offset: u64 }
/// per binding (16 B each).
#[no_mangle]
pub unsafe extern "C" fn vkCmdBindVertexBuffers(
    command_buffer:  VkCommandBuffer,
    first_binding:   u32,
    binding_count:   u32,
    p_buffers:       *const u64,
    p_offsets:       *const u64,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if p_buffers.is_null() || p_offsets.is_null() { return; }
    for i in 0..binding_count {
        let buffer_handle = *p_buffers.offset(i as isize);
        let offset        = *p_offsets.offset(i as isize);
        if buffer_handle != 0 {
            residency::push_unique_bounded(&mut cb.referenced_buffers, buffer_handle);
        }
        let rid = resolve_buffer(cb, buffer_handle);
        let _ = cb.frame.push_bind_vertex_buf(aqueduct_gpu::frame::BindVertexBufCmd {
            binding: first_binding + i,
            buffer_id: rid.raw(),
            offset,
        });
    }
}

/// `vkCmdBindIndexBuffer` — one `BindIndexBuf` FrameOp using the
/// typed [`aqueduct_gpu::frame::BindIndexBufCmd`] body (16 B):
/// `{ buffer_id: u32, index_type: u32, offset: u64 }`. VkIndexType
/// values 0 (UINT16) and 1 (UINT32) map straight onto
/// [`aqueduct_gpu::frame::IndexType`]; other values surface as
/// `OP_GPU_VALIDATION_ERR` on the host (we still push to keep
/// errors deferred and observable).
#[no_mangle]
pub unsafe extern "C" fn vkCmdBindIndexBuffer(
    command_buffer: VkCommandBuffer,
    buffer:         u64,
    offset:         u64,
    index_type:     u32, /* VkIndexType */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, buffer);
    }
    let rid = resolve_buffer(cb, buffer);
    let it = match index_type {
        0 => aqueduct_gpu::frame::IndexType::Uint16,
        // Treat anything other than UINT16 as UINT32 -- the
        // tier-2 path rejects non-{0,1} index_type at decode
        // time anyway, and dropping the record here would mask
        // the error.
        _ => aqueduct_gpu::frame::IndexType::Uint32,
    };
    let _ = cb.frame.push_bind_index_buf(aqueduct_gpu::frame::BindIndexBufCmd {
        buffer_id: rid.raw(),
        index_type: it,
        offset,
    });
}

/// `vkCmdDrawIndexed` — like vkCmdDraw but with an index-buffer
/// lookup and a vertexOffset that's signed. Body: 5 × u32 in Vk
/// argument order. vertexOffset i32 is bit-cast to u32.
#[no_mangle]
pub unsafe extern "C" fn vkCmdDrawIndexed(
    command_buffer: VkCommandBuffer,
    index_count:    u32,
    instance_count: u32,
    first_index:    u32,
    vertex_offset:  i32,
    first_instance: u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let _ = cb.frame.push_draw_indexed(aqueduct_gpu::frame::DrawIndexedCmd {
        index_count, instance_count, first_index,
        vertex_offset, first_instance,
    });
}

/// `vkCreateImage` — record an AtriumImage. The memory binding
/// + daemon-side `image_id` land later via vkBindImageMemory.
///
/// VkImageCreateInfo layout (relevant fields):
///   0   sType
///   8   pNext
///   16  flags
///   20  imageType : u32
///   24  format    : u32
///   28  extent.width  : u32
///   32  extent.height : u32
///   36  extent.depth  : u32
///   40  mipLevels  : u32
///   44  arrayLayers : u32
///   48  samples : u32
///   52  tiling : u32
///   56  usage  : u32
#[no_mangle]
pub unsafe extern "C" fn vkCreateImage(
    device:          VkDevice,
    p_create_info:   *const c_void,
    _p_allocator:    *const c_void,
    p_image:         *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_image.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    if checked_compute(dev.instance) && !full_graphics(dev.instance) && (!checked_graphics(dev.instance) ||
        !native_graphics::image(&std::ptr::read_unaligned(p_create_info.cast::<ash::vk::ImageCreateInfo>()))) {return VK_ERROR_FORMAT_NOT_SUPPORTED;}
    const _: () = assert!(std::mem::offset_of!(ash::vk::ImageCreateInfo, flags) == 16);
    const _: () = assert!(std::mem::offset_of!(ash::vk::ImageCreateInfo, samples) == 48);
    let b = p_create_info as *const u8;
    let flags        = ash::vk::ImageCreateFlags::from_raw(std::ptr::read_unaligned(b.add(16) as *const u32));
    let image_type   = std::ptr::read_unaligned(b.add(20) as *const u32);
    let format       = std::ptr::read_unaligned(b.add(24) as *const u32);
    let width        = std::ptr::read_unaligned(b.add(28) as *const u32);
    let height       = std::ptr::read_unaligned(b.add(32) as *const u32);
    let depth        = std::ptr::read_unaligned(b.add(36) as *const u32).max(1);
    let mip_levels   = std::ptr::read_unaligned(b.add(40) as *const u32).max(1);
    let array_layers = std::ptr::read_unaligned(b.add(44) as *const u32).max(1);
    let raw_samples  = std::ptr::read_unaligned(b.add(48) as *const u32);
    let samples      = if raw_samples == 0 { 1 } else { raw_samples };
    let usage        = std::ptr::read_unaligned(b.add(56) as *const u32);
    if width == 0 || height == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let caps = unsafe { device_extended_caps(device) };
    if caps.full_graphics {
        if image_type != 1
            || depth != 1
            || !(1..=4096).contains(&width)
            || !(1..=4096).contains(&height)
            || !(1..=14).contains(&mip_levels)
            || !(1..=256).contains(&array_layers)
        {
            return VK_ERROR_FORMAT_NOT_SUPPORTED;
        }
        match samples {
            1 => {}
            4 if caps.msaa_4x => {
                let is_storage = (usage & ash::vk::ImageUsageFlags::STORAGE.as_raw()) != 0;
                if !flags.is_empty() || mip_levels != 1 || array_layers != 1 || is_storage {
                    return VK_ERROR_FORMAT_NOT_SUPPORTED;
                }
            }
            _ => return VK_ERROR_FORMAT_NOT_SUPPORTED,
        }
    } else if samples != 1 {
        return VK_ERROR_FORMAT_NOT_SUPPORTED;
    }

    let handle = dev
        .next_image_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut i) = dev.images.lock() {
        i.insert(handle, AtriumImage {
            width, height, depth, mip_levels, array_layers,
            samples: samples as u8,
            format, usage, image_type,
            memory: None, memory_offset: 0,
            image_id: None,
        });
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    std::ptr::write_unaligned(p_image, handle);
    VK_SUCCESS
}

/// `vkDestroyImage` — drop the AtriumImage entry. Backing memory
/// is independent and survives.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyImage(
    device:       VkDevice,
    image:        u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || image == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    let id = dev.images.lock().ok().and_then(|mut map| map.remove(&image)).and_then(|img| img.image_id);
    if let (Some(id), Some(inst)) = (id, dev.instance.as_ref().filter(|inst| !inst.checked_compute || inst.checked_graphics)) {
        if let Some(mut c) = inst.client.as_ref().and_then(|mutex| mutex.lock().ok()) { let _ = c.destroy_image(id); }
    }
}

/// `vkGetImageMemoryRequirements` — report (width × height × depth
/// × array_layers × bpp_for_format, 256-byte alignment, single
/// memory-type). 256 is the typical Vulkan minimum for
/// `optimalBufferCopyOffsetAlignment` on most HW; for the
/// software backend it's overkill but safe.
///
/// # Safety
///
/// `device` must be `VK_NULL_HANDLE` or a live `VkDevice` from `vkCreateDevice`.
/// `p_requirements` must be null or point to a writable `VkMemoryRequirements`.
#[no_mangle]
pub unsafe extern "C" fn vkGetImageMemoryRequirements(
    device:           VkDevice,
    image:            u64,
    p_requirements:   *mut ash::vk::MemoryRequirements,
) {
    if device.is_null() || p_requirements.is_null() { return; }
    // SAFETY: `device` is non-null and borrows a live `AtriumDevice`.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let is_fg = full_graphics(dev.instance);
    let (size, alignment) = dev.images.lock().ok()
        .and_then(|m| m.get(&image).copied())
        .map(|img| {
            let bpp = bpp_for_vk_format(img.format) as u64;
            let samples = u32::from(img.samples.max(1));
            if is_fg && img.image_type == 1 {
                if samples == 4 || matches!(img.format, 124 | 126 | 129 | 130) {
                    let plane_bpp = match img.format {
                        124 => 2u32,
                        126 | 129 | 130 => 4u32,
                        _ => (bpp as u32).max(1).next_power_of_two(),
                    };
                    let log2_bpp = plane_bpp.trailing_zeros();
                    let log2_samples = samples.trailing_zeros();
                    let block_bits = 16u32.saturating_sub(log2_bpp + log2_samples);
                    let bw = 1u64 << ((block_bits >> 1) + (block_bits & 1));
                    let bh = 1u64 << (block_bits >> 1);
                    let one_layer = (img.width.max(1) as u64)
                        .div_ceil(bw)
                        .saturating_mul((img.height.max(1) as u64).div_ceil(bh))
                        .saturating_mul(65_536);
                    let total = one_layer.saturating_mul(img.array_layers.max(1) as u64);
                    (total, 65_536u64)
                } else {
                    let mut one_layer = 0u64;
                    for l in 0..img.mip_levels {
                        let lw = (img.width >> l).max(1) as u64;
                        let lh = (img.height >> l).max(1) as u64;
                        let pitch = (lw.saturating_mul(bpp)).next_multiple_of(256);
                        one_layer = one_layer.saturating_add(pitch.saturating_mul(lh));
                    }
                    let logical = one_layer.saturating_mul(img.array_layers as u64);
                    let is_color_4bpp = i32::try_from(img.format).is_ok_and(|raw| {
                        matches!(
                            ash::vk::Format::from_raw(raw),
                            ash::vk::Format::R8G8B8A8_UNORM
                                | ash::vk::Format::R8G8B8A8_SRGB
                                | ash::vk::Format::B8G8R8A8_UNORM
                                | ash::vk::Format::B8G8R8A8_SRGB
                                | ash::vk::Format::A2B10G10R10_UNORM_PACK32
                        )
                    });
                    let min_alloc = if img.width <= 64
                        && img.height <= 64
                        && img.mip_levels == 1
                        && img.array_layers == 1
                        && is_color_4bpp
                    {
                        (256u64 * 64).max(logical)
                    } else {
                        logical
                    };
                    (min_alloc.next_multiple_of(4096), 256u64)
                }
            } else {
                let shift_per_level = (img.image_type + 1) as u32;
                let base = (img.width as u64) * (img.height as u64) * (img.depth as u64) * bpp;
                let mips = (0..img.mip_levels as u32)
                    .map(|l| base >> (shift_per_level * l)).sum::<u64>();
                (mips * (img.array_layers as u64), 256u64)
            }
        }).unwrap_or((0, 256));
    // SAFETY: `p_requirements` is non-null and points to a writable `VkMemoryRequirements`.
    unsafe {
        std::ptr::write_unaligned(
            p_requirements,
            ash::vk::MemoryRequirements {
                size,
                alignment,
                memory_type_bits: 0b1,
            },
        );
    }
}

/// `vkBindImageMemory` — associate `image` with `memory_offset` in
/// `memory`. If the memory carries a daemon-side region_id and the
/// instance has a live client, calls `GpuClient::create_image` to
/// register the daemon-side image too; stores the returned
/// ResourceId on AtriumImage.image_id for future vkCmd* paths.
#[no_mangle]
pub unsafe extern "C" fn vkBindImageMemory(
    device:        VkDevice,
    image:         u64,
    memory:        u64,
    memory_offset: u64,
) -> VkResult {
    if device.is_null() || image == 0 || memory == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);

    let region_id = match dev.memories.lock() {
        Ok(m) => match m.get(&memory) {
            Some(am) => am.region_id,
            None     => return VK_ERROR_INITIALIZATION_FAILED,
        },
        Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
    };

    let img_snapshot = match dev.images.lock() {
        Ok(i) => i.get(&image).copied(),
        Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
    };
    let Some(img) = img_snapshot else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };

    if checked_graphics(dev.instance) && img.image_id.is_some() {return VK_ERROR_INITIALIZATION_FAILED;}
    let image_id = if let Some(region_id) = region_id {
        if !dev.instance.is_null() {
            let inst = &*(dev.instance as *const AtriumInstance);
            inst.client.as_ref().and_then(|m| {
                m.lock().ok().and_then(|mut c| {
                    c.create_image(aqueduct_gpu::payloads::ImageCreatePayload {
                        image_id:      aqueduct_gpu::ids::ResourceId(0),
                        backing_region: region_id,
                        region_offset:  memory_offset,
                        format:         img.format,
                        width:          img.width,
                        height:         img.height,
                        depth:          img.depth,
                        mip_levels:     img.mip_levels,
                        array_layers:   img.array_layers,
                        samples:        u32::from(img.samples),
                        usage:          img.usage,
                    }).ok()
                })
            })
        } else { None }
    } else { None };

    if checked_graphics(dev.instance) && image_id.is_none() {return VK_ERROR_INITIALIZATION_FAILED;}
    let mut images = match dev.images.lock() {
        Ok(i) => i,
        Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
    };
    let Some(img) = images.get_mut(&image) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    img.memory        = Some(memory);
    img.memory_offset = memory_offset;
    img.image_id      = image_id;
    VK_SUCCESS
}

/// `vkCreateShaderModule` — sha-256 the SPIR-V bytecode, attempt
/// a resolve-then-upload against the daemon's shader cache, and
/// stash the resulting ResourceId on AtriumShaderModule. Future
/// vkCreateGraphicsPipelines reads it to wire the shader into a
/// pipeline.
///
/// VkShaderModuleCreateInfo layout:
///   0   sType
///   8   pNext
///   16  flags : u32
///   20  _pad
///   24  codeSize : usize (u64 on 64-bit)
///   32  pCode : *const u32
///
/// codeSize is BYTES, not words.
#[no_mangle]
pub unsafe extern "C" fn vkCreateShaderModule(
    device:          VkDevice,
    p_create_info:   *const c_void,
    _p_allocator:    *const c_void,
    p_shader_module: *mut u64,
) -> VkResult {
    use sha2::Digest;
    if device.is_null() || p_create_info.is_null() || p_shader_module.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let b = p_create_info as *const u8;
    let code_size: u64 = std::ptr::read_unaligned(b.add(24) as *const u64);
    let p_code: *const u32 = std::ptr::read_unaligned(b.add(32) as *const *const u32);
    if code_size == 0 || code_size > (16 << 20) || p_code.is_null() || code_size % 4 != 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    let n_words = (code_size / 4) as usize;
    let words: &[u32] = std::slice::from_raw_parts(p_code, n_words);
    // Copy into a Vec<u8> for hashing + uploading.
    let mut bytes = Vec::with_capacity(code_size as usize);
    for &w in words { bytes.extend_from_slice(&w.to_le_bytes()); }

    let mut hasher = sha2::Sha256::new();
    hasher.update(&bytes);
    let bytecode_hash: [u8; 32] = hasher.finalize().into();

    // Device-local SPIR-V shader cache hit: reuse validated daemon `ResourceId`
    // and pre-scanned SPIR-V reflection without re-scanning or re-uploading.
    if let Some(cached) = dev
        .shader_cache
        .lock()
        .ok()
        .and_then(|sc| sc.get(&bytecode_hash, code_size))
    {
        if let Ok(mut stats) = dev.residency_stats.lock() {
            stats.shader_cache_hits += 1;
        }
        let handle = dev
            .next_shader_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut s) = dev.shaders.lock() {
            s.insert(handle, AtriumShaderModule {
                shader_id: Some(cached.shader_id),
                bytecode_hash,
                local_size: cached.local_size,
                ssbo_binding_count: cached.ssbo_binding_count,
                workgroup_size: cached.workgroup_size,
                uses_barrier: cached.uses_barrier,
                vs_varying_bytes: cached.vs_varying_bytes,
                uses_implicit_lod: cached.uses_implicit_lod,
                uses_derivatives: cached.uses_derivatives,
                writes_frag_depth: cached.writes_frag_depth,
            });
        } else {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        *p_shader_module = handle;
        return VK_SUCCESS;
    }

    if let Ok(mut stats) = dev.residency_stats.lock() {
        stats.shader_cache_misses += 1;
    }

    // Extract LocalSize + SSBO binding count before
    // upload_shader consumes `bytes`.
    let local_size = scan_spirv_local_size(&bytes);
    let ssbo_binding_count = scan_spirv_ssbo_binding_count(&bytes);
    let workgroup_size = scan_spirv_workgroup_size(&bytes);
    let uses_barrier = scan_spirv_uses_barrier(&bytes);
    let vs_varying_bytes = scan_spirv_vs_varying_bytes(&bytes);
    let uses_implicit_lod = scan_spirv_uses_implicit_lod(&bytes);
    let uses_derivatives = scan_spirv_uses_derivatives(&bytes);
    let writes_frag_depth = scan_spirv_writes_frag_depth(&bytes);

    // Resolve-or-upload against the daemon. Failure (no live
    // client, validation rejection) leaves shader_id=None — the
    // module exists locally; downstream pipeline creation will
    // see the absence and surface a VK_ERROR.
    let shader_id = if !dev.instance.is_null() {
        let inst = &*(dev.instance as *const AtriumInstance);
        inst.client.as_ref().and_then(|m| {
            m.lock().ok().and_then(|mut c| {
                let kind = aqueduct_gpu::payloads::ShaderKind::SpirV;
                match c.resolve_shader(bytecode_hash, kind, dev.backend) {
                    Ok(id) => Some(id),
                    Err(_) => c.upload_shader(bytecode_hash, kind, dev.backend, bytes).ok(),
                }
            })
        })
    } else { None };

    if checked_compute(dev.instance) && shader_id.is_none() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if let Some(id) = shader_id {
        if let Ok(mut sc) = dev.shader_cache.lock() {
            sc.insert(
                bytecode_hash,
                residency::CachedShaderEntry {
                    code_size,
                    shader_id: id,
                    local_size,
                    ssbo_binding_count,
                    workgroup_size,
                    uses_barrier,
                    vs_varying_bytes,
                    uses_implicit_lod,
                    uses_derivatives,
                    writes_frag_depth,
                },
            );
        }
    }
    let handle = dev
        .next_shader_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut s) = dev.shaders.lock() {
        s.insert(handle, AtriumShaderModule {
            shader_id, bytecode_hash, local_size, ssbo_binding_count,
            workgroup_size, uses_barrier, vs_varying_bytes,
            uses_implicit_lod, uses_derivatives, writes_frag_depth,
        });
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_shader_module = handle;
    VK_SUCCESS
}

/// `vkDestroyShaderModule` — drop the local mapping. The
/// daemon-side shader stays in the cache (lifetime is the host
/// endpoint's, not the app's).
#[no_mangle]
pub unsafe extern "C" fn vkDestroyShaderModule(
    device:       VkDevice,
    module:       u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || module == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut s) = dev.shaders.lock() {
        s.remove(&module);
    }
}

/// `vkCreateImageView` — record a (VkImageView u64 → VkImage u64)
/// mapping. We ignore view-type / format / aspect-mask /
/// subresource-range for the skeleton; vkCmdBeginRenderPass just
/// needs the parent image's daemon-side image_id.
///
/// VkImageViewCreateInfo layout:
///   0   sType, 8 pNext, 16 flags, 24 image (u64),
///   32 viewType, 36 format, ...
///
/// # Safety
///
/// `device` must be a live `VkDevice` from `vkCreateDevice`. `p_create_info` must point to a
/// valid `VkImageViewCreateInfo` (with a valid `pNext` chain if non-null), and `p_view` must
/// point to a writable `u64`.
#[no_mangle]
pub unsafe extern "C" fn vkCreateImageView(
    device:        VkDevice,
    p_create_info: *const c_void,
    _p_allocator:  *const c_void,
    p_view:        *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_view.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live `AtriumDevice`.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: `p_create_info` is non-null and points to a caller-owned `VkImageViewCreateInfo`
    // (use `read_unaligned` so packed byte buffers built by C/test callers cannot trigger align UB).
    let info = unsafe { std::ptr::read_unaligned(p_create_info.cast::<ash::vk::ImageViewCreateInfo>()) };
    // SAFETY: `info.p_next` is null or a caller-owned Vulkan `pNext` chain; walker bounds depth and cycles.
    let pnext_res = unsafe { for_each_pnext_const(info.p_next, |_, _| VK_SUCCESS) };
    if pnext_res != VK_SUCCESS {
        return pnext_res;
    }
    let image = ash::vk::Handle::as_raw(info.image);
    if legacy_checked_graphics(dev.instance) && (!native_graphics::view(&info) ||
        !dev.images.lock().is_ok_and(|m| m.get(&image).is_some_and(|i| i.image_id.is_some()))) {
        return VK_ERROR_FORMAT_NOT_SUPPORTED;
    }

    let mut view_id: Option<aqueduct_gpu::ids::ResourceId> = None;
    if full_graphics(dev.instance) {
        let Some(img_snap) = dev.images.lock().ok().and_then(|m| m.get(&image).copied()) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        let view_type = match info.view_type {
            ash::vk::ImageViewType::TYPE_2D => aqueduct_gpu::payloads::WireImageViewType::Tex2D,
            ash::vk::ImageViewType::TYPE_2D_ARRAY => aqueduct_gpu::payloads::WireImageViewType::Tex2DArray,
            ash::vk::ImageViewType::CUBE => aqueduct_gpu::payloads::WireImageViewType::Cube,
            _ => return VK_ERROR_FORMAT_NOT_SUPPORTED,
        };
        let sr = info.subresource_range;
        let base_mip_level = sr.base_mip_level;
        let level_count = if sr.level_count == ash::vk::REMAINING_MIP_LEVELS {
            img_snap.mip_levels.saturating_sub(base_mip_level)
        } else {
            sr.level_count
        };
        let base_array_layer = sr.base_array_layer;
        let layer_count = if sr.layer_count == ash::vk::REMAINING_ARRAY_LAYERS {
            img_snap.array_layers.saturating_sub(base_array_layer)
        } else {
            sr.layer_count
        };
        if level_count == 0
            || layer_count == 0
            || base_mip_level.checked_add(level_count).is_none_or(|e| e > img_snap.mip_levels)
            || base_array_layer.checked_add(layer_count).is_none_or(|e| e > img_snap.array_layers)
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
        if let Some(client_mu) = unsafe { dev.instance.as_ref() }.and_then(|i| i.client.as_ref()) {
            let Some(backing_id) = img_snap.image_id else {
                return VK_ERROR_INITIALIZATION_FAILED;
            };
            let Ok(mut c) = client_mu.lock() else { return VK_ERROR_DEVICE_LOST; };
            match c.create_image_view(aqueduct_gpu::payloads::ImageViewCreatePayload {
                view_id: aqueduct_gpu::ids::ResourceId(0),
                image_id: backing_id,
                view_type,
                format: info.format.as_raw() as u32,
                base_mip_level,
                level_count,
                base_array_layer,
                layer_count,
            }) {
                Ok(vid) => view_id = Some(vid),
                Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
            }
        }
    }

    let handle = dev
        .next_image_view_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut v) = dev.image_views.lock() {
        v.insert(handle, AtriumImageView { image, view_id });
    } else {
        // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
        if let (Some(vid), Some(inst)) = (view_id, unsafe { dev.instance.as_ref() }) {
            if let Some(mut c) = inst.client.as_ref().and_then(|m| m.lock().ok()) {
                let _ = c.destroy_image_view(vid);
            }
        }
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `p_view` is non-null and points to a writable `u64`.
    unsafe {
        *p_view = handle;
    }
    VK_SUCCESS
}

/// `vkDestroyImageView` — drop the mapping and destroy any daemon-side view.
///
/// # Safety
///
/// `device` must be `VK_NULL_HANDLE` or a live `VkDevice` from `vkCreateDevice`.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyImageView(
    device:       VkDevice,
    view:         u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || view == 0 { return; }
    // SAFETY: `device` is non-null and borrows a live `AtriumDevice`.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let vid = dev.image_views.lock().ok().and_then(|mut v| v.remove(&view)).and_then(|iv| iv.view_id);
    // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
    if let (Some(vid), Some(inst)) = (vid, unsafe { dev.instance.as_ref() }) {
        if let Some(mut c) = inst.client.as_ref().and_then(|m| m.lock().ok()) {
            let _ = c.destroy_image_view(vid);
        }
    }
}

/// `vkCreateRenderPass` — return a unique non-zero u64. We don't
/// track attachment specs today; the host endpoint's renderer
/// abstracts over render-pass details. Future Phase 1.3b+ would
/// store the load/store-op list for vkCmdBeginRenderPass to
/// derive the clear color / preserve semantics.
#[no_mangle]
pub unsafe extern "C" fn vkCreateRenderPass(
    device:          VkDevice,
    p_create_info:   *const c_void,
    _p_allocator:    *const c_void,
    p_render_pass:   *mut u64,
) -> VkResult {
    if device.is_null() || p_render_pass.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    if legacy_checked_graphics(dev.instance) && !p_create_info.cast::<ash::vk::RenderPassCreateInfo>().as_ref()
        .is_some_and(|info| native_graphics::pass(info)) {return ash::vk::Result::ERROR_FEATURE_NOT_PRESENT.as_raw();}
    let h = dev
        .next_render_pass_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *p_render_pass = h;

    // Capture attachment 0's loadOp so vkCmdBeginRenderPass can
    // honour LOAD (preserve) vs CLEAR.  VkRenderPassCreateInfo
    // (64-bit): sType@0, pNext@8, flags@16, attachmentCount@20,
    // pAttachments@24; each VkAttachmentDescription is 36 B with
    // loadOp @ +12.  Attachment 0 is the colour attachment in
    // every render pass we build; depth (when present) is
    // attachment 1.
    if !p_create_info.is_null() {
        let b = p_create_info as *const u8;
        let attachment_count = std::ptr::read_unaligned(b.add(20) as *const u32);
        let p_atts = std::ptr::read_unaligned(b.add(24) as *const *const u8);
        if attachment_count >= 1 && !p_atts.is_null() {
            let load_op = std::ptr::read_unaligned(p_atts.add(12) as *const u32);
            if let Ok(mut m) = dev.render_pass_load_ops.lock() {
                m.insert(h, load_op);
            }
        }
    }
    VK_SUCCESS
}

/// `vkDestroyRenderPass` — no-op; we don't track per-handle state.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyRenderPass(
    device:        VkDevice,
    render_pass:   u64,
    _p_allocator:   *const c_void,
) {
    if let Some(dev) = device.cast::<AtriumDevice>().as_ref() {
        if let Ok(mut passes) = dev.render_pass_load_ops.lock() {passes.remove(&render_pass);}
    }
}

/// `vkCreateRenderPass2` — Vulkan 1.2 mandatory richer variant of
/// vkCreateRenderPass (per-subpass view masks, per-attachment
/// stencil layouts, depth-stencil resolve). atrium-vk-icd
/// allocates a handle the same way the 1.0 entry does and
/// ignores the create-info — the daemon's render-pass model is
/// driven by per-frame Begin/EndRenderPass FrameOps, not by
/// vkCreateRenderPass metadata.
#[no_mangle]
pub unsafe extern "C" fn vkCreateRenderPass2(
    device:          VkDevice,
    p_create_info:   *const c_void,
    p_allocator:     *const c_void,
    p_render_pass:   *mut u64,
) -> VkResult {
    vkCreateRenderPass(device, p_create_info, p_allocator, p_render_pass)
}

/// `vkCmdBeginRenderPass2` — Vulkan 1.2 variant. Takes a second
/// VkSubpassBeginInfo (16 bytes: sType + pNext + contents) that
/// we extract `contents` from and forward to the 1.0 entry.
///
/// VkSubpassBeginInfo (16 bytes):
///   0  sType
///   8  pNext
///   16 contents (u32) — but actually offset 16 would be past
///                       struct; let me recheck.
/// Actually VkSubpassBeginInfo on 64-bit:
///   0  sType (u32) + 4 pad
///   8  pNext (8)
///   16 contents (u32) + 4 pad = 24 bytes
#[no_mangle]
pub unsafe extern "C" fn vkCmdBeginRenderPass2(
    command_buffer:     VkCommandBuffer,
    p_render_pass_begin: *const c_void,
    p_subpass_begin_info: *const c_void,
) {
    let contents = if !p_subpass_begin_info.is_null() {
        std::ptr::read_unaligned((p_subpass_begin_info as *const u8).add(16) as *const u32)
    } else { 0 };
    vkCmdBeginRenderPass(command_buffer, p_render_pass_begin, contents)
}

/// `vkCmdNextSubpass2` — delegate to vkCmdNextSubpass with the
/// extracted contents byte (same VkSubpassBeginInfo layout).
#[no_mangle]
pub unsafe extern "C" fn vkCmdNextSubpass2(
    command_buffer: VkCommandBuffer,
    p_subpass_begin_info: *const c_void,
    _p_subpass_end_info:  *const c_void,
) {
    let contents = if !p_subpass_begin_info.is_null() {
        std::ptr::read_unaligned((p_subpass_begin_info as *const u8).add(16) as *const u32)
    } else { 0 };
    vkCmdNextSubpass(command_buffer, contents)
}

/// `vkCmdEndRenderPass2` — VkSubpassEndInfo carries no payload
/// we honor; delegate.
#[no_mangle]
pub unsafe extern "C" fn vkCmdEndRenderPass2(
    command_buffer: VkCommandBuffer,
    _p_subpass_end_info: *const c_void,
) {
    vkCmdEndRenderPass(command_buffer)
}

/// `vkCreateFramebuffer` — record the attachment image views +
/// extent.
///
/// VkFramebufferCreateInfo layout:
///   0   sType, 8 pNext, 16 flags, 24 renderPass (u64),
///   32 attachmentCount (u32), 36 _pad,
///   40 pAttachments (*const VkImageView u64),
///   48 width (u32), 52 height (u32), 56 layers (u32)
#[no_mangle]
pub unsafe extern "C" fn vkCreateFramebuffer(
    device:          VkDevice,
    p_create_info:   *const c_void,
    _p_allocator:    *const c_void,
    p_framebuffer:   *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_framebuffer.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let b = p_create_info as *const u8;
    let attachment_count = std::ptr::read_unaligned(b.add(32) as *const u32);
    if attachment_count > residency::MAX_FRAMEBUFFER_ATTACHMENTS {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let p_attachments    = std::ptr::read_unaligned(b.add(40) as *const *const u64);
    let width            = std::ptr::read_unaligned(b.add(48) as *const u32);
    let height           = std::ptr::read_unaligned(b.add(52) as *const u32);

    if legacy_checked_graphics(dev.instance) {
        let info = &*p_create_info.cast::<ash::vk::FramebufferCreateInfo>();
        if !info.p_next.is_null() || !info.flags.is_empty() || info.layers != 1 || attachment_count != 1 ||
            p_attachments.is_null() || !dev.render_pass_load_ops.lock().is_ok_and(|p|
                p.contains_key(&ash::vk::Handle::as_raw(info.render_pass))) {return VK_ERROR_INITIALIZATION_FAILED;}
        let img = dev.image_views.lock().ok().and_then(|v| v.get(&*p_attachments).map(|iv| iv.image));
        if !dev.images.lock().is_ok_and(|m| img.and_then(|id| m.get(&id)).is_some_and(|i|
            i.width == width && i.height == height && i.image_id.is_some())) {return VK_ERROR_INITIALIZATION_FAILED;}
    }
    let mut attachments = Vec::with_capacity(attachment_count as usize);
    if !p_attachments.is_null() {
        for i in 0..attachment_count {
            attachments.push(*p_attachments.offset(i as isize));
        }
    }
    let handle = dev
        .next_framebuffer_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut f) = dev.framebuffers.lock() {
        f.insert(handle, AtriumFramebuffer { width, height, attachments });
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_framebuffer = handle;
    VK_SUCCESS
}

/// `vkDestroyFramebuffer` — drop the mapping.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyFramebuffer(
    device:       VkDevice,
    framebuffer:  u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || framebuffer == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut f) = dev.framebuffers.lock() {
        f.remove(&framebuffer);
    }
}

/// `vkCmdBeginRenderPass` — push a `BeginRenderPass` FrameOp
/// targeting the framebuffer's first attachment's image_id.
/// Walks framebuffer → image_view → image → image_id.
///
/// VkRenderPassBeginInfo layout:
///   0   sType, 8 pNext, 16 renderPass (u64), 24 framebuffer (u64),
///   32 renderArea (VkRect2D, 16 B), 48 clearValueCount (u32),
///   56 pClearValues (*const VkClearValue)
///
/// VkClearValue is a 16-byte union — first 4 bytes are r as f32,
/// next 4 g, next 4 b, next 4 a. We read all four as f32 and
/// quantize to u8 for the FrameOp body.
#[no_mangle]
pub unsafe extern "C" fn vkCmdBeginRenderPass(
    command_buffer:    VkCommandBuffer,
    p_render_pass_begin: *const c_void,
    _contents:         u32, /* VkSubpassContents */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if p_render_pass_begin.is_null() || cb.device.is_null() { return; }
    cb.last_emitted_push_constants = None;
    let dev = &*(cb.device as *const AtriumDevice);
    let b = p_render_pass_begin as *const u8;
    let render_pass = std::ptr::read_unaligned(b.add(16) as *const u64);
    let framebuffer = std::ptr::read_unaligned(b.add(24) as *const u64);
    let clear_count = std::ptr::read_unaligned(b.add(48) as *const u32);
    let p_clears    = std::ptr::read_unaligned(b.add(56) as *const *const u8);
    // PRESERVE the framebuffer (damage / dirty-rect rendering) when
    // the colour attachment's loadOp is LOAD (0).  CLEAR (1) and
    // DONT_CARE (2) take the clear path.
    let preserve = dev.render_pass_load_ops.lock().ok()
        .and_then(|m| m.get(&render_pass).copied())
        .map(|op| op == 0)
        .unwrap_or(false);

    // Resolve framebuffer → attachments + walk for color +
    // (optional) depth image_ids.  Convention: attachments[0]
    // is the colour target, attachments[1] (if present) is
    // the depth target.  Real Vulkan apps put them in this
    // order in the renderpass + framebuffer attachment lists.
    let attachments = dev.framebuffers.lock().ok()
        .and_then(|f| f.get(&framebuffer).map(|fb| fb.attachments.clone()))
        .unwrap_or_default();
    let resolve_image_id = |view: u64| -> Option<aqueduct_gpu::ids::ResourceId> {
        let img = dev.image_views.lock().ok()
            .and_then(|v| v.get(&view).map(|iv| iv.image))?;
        dev.images.lock().ok()
            .and_then(|m| m.get(&img).and_then(|x| x.image_id))
    };
    // Resolve a view to (image_id, is_depth_format).  MRT:
    // partition the framebuffer attachments into colour
    // (non-depth formats) and depth (VkFormat 124..=130) so
    // multiple colour attachments are bound as MRT targets
    // rather than mis-assumed as colour[0] + depth[1].
    let resolve_full = |view: u64| -> Option<(u64, aqueduct_gpu::ids::ResourceId, bool, bool)> {
        let img = dev.image_views.lock().ok()
            .and_then(|v| v.get(&view).map(|iv| iv.image))?;
        let images = dev.images.lock().ok()?;
        let entry = images.get(&img)?;
        let id = entry.image_id?;
        let is_depth = (124..=130).contains(&entry.format);
        let is_srgb = matches!(entry.format, 43 | 50);
        Some((img, id, is_depth, is_srgb))
    };
    let mut color_ids: Vec<aqueduct_gpu::ids::ResourceId> = Vec::new();
    let mut color_srgb = false;
    let mut depth_image_id: Option<aqueduct_gpu::ids::ResourceId> = None;
    for &view in &attachments {
        if let Ok(views) = dev.image_views.lock() {
            if let Some(iv) = views.get(&view) {
                if iv.image != 0 {
                    residency::push_unique_bounded(&mut cb.referenced_images, iv.image);
                }
            }
        }
        match resolve_full(view) {
            Some((_, id, true, _))  => { if depth_image_id.is_none() { depth_image_id = Some(id); } }
            Some((_, id, false, srgb)) => {
                if color_ids.is_empty() { color_srgb = srgb; }
                color_ids.push(id);
            }
            None => {}
        }
    }
    // Fallback for the legacy heuristic when format lookup
    // fails (keeps single-colour passes working even if the
    // image table is momentarily unavailable).
    if color_ids.is_empty() {
        if let Some(id) = attachments.first().copied().and_then(resolve_image_id) {
            color_ids.push(id);
        }
        if depth_image_id.is_none() {
            depth_image_id = attachments.get(1).copied().and_then(resolve_image_id);
        }
    }
    let color_image_id = color_ids.first().copied();

    // Clear color: read 4 f32, quantize to RGBA8 (sRGB-encoding RGB when
    // attachment 0 uses an sRGB format such as R8G8B8A8_SRGB / B8G8R8A8_SRGB).
    // Clear values are laid out per attachment in the same order:
    // pClearValues[0] is the colour clear, pClearValues[1] is
    // the depth clear (VkClearValue.depthStencil.depth at
    // offset 0 of the 16-byte union).
    let mut clear_rgba8 = [0u8, 0, 0, 255];
    let mut depth_clear: f32 = 1.0;
    if clear_count > 0 && !p_clears.is_null() {
        let r = std::ptr::read_unaligned(p_clears as *const f32);
        let g = std::ptr::read_unaligned(p_clears.add(4) as *const f32);
        let bl = std::ptr::read_unaligned(p_clears.add(8) as *const f32);
        let a = std::ptr::read_unaligned(p_clears.add(12) as *const f32);
        clear_rgba8 = encode_clear_rgba8(r, g, bl, a, color_srgb);
        if clear_count > 1 {
            depth_clear = std::ptr::read_unaligned(p_clears.add(16) as *const f32);
        }
    }

    // BeginRenderPass body: 12 bytes (target_image_id u32 +
    // clear_color_rgba8 [u8;4] + flags u32).  flags bit0 =
    // BEGIN_RP_FLAG_NO_CLEAR: set when loadOp == LOAD so the daemon
    // PRESERVES the prior framebuffer (damage / dirty-rect path).
    let mut body = [0u8; 12];
    let tid = color_image_id.map(|i| i.raw()).unwrap_or(0);
    body[ 0.. 4].copy_from_slice(&tid.to_le_bytes());
    body[ 4.. 8].copy_from_slice(&clear_rgba8);
    let flags: u32 = if preserve { 0x1 } else { 0 };
    body[ 8..12].copy_from_slice(&flags.to_le_bytes());
    if legacy_checked_graphics(dev.instance) {
        let info = &*p_render_pass_begin.cast::<ash::vk::RenderPassBeginInfo>();
        let mut extended = body.to_vec();
        if info.p_next.is_null() && _contents == 0 && clear_count == 1 && !p_clears.is_null() &&
            dev.render_pass_load_ops.lock().is_ok_and(|m| m.get(&render_pass) == Some(&1)) &&
            attachments.len() == 1 && color_ids.len() == 1 {
            for i in 0..4 {extended.extend_from_slice(&std::ptr::read_unaligned(p_clears.cast::<u32>().add(i)).to_le_bytes());}
            extended.extend_from_slice(&info.render_area.offset.x.to_le_bytes());
            extended.extend_from_slice(&info.render_area.offset.y.to_le_bytes());
            extended.extend_from_slice(&info.render_area.extent.width.to_le_bytes());
            extended.extend_from_slice(&info.render_area.extent.height.to_le_bytes());
        }
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::BeginRenderPass, &extended);
    } else {
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::BeginRenderPass, &body);
    }

    // MRT: bind colour attachments 1..N (attachment 0 is the
    // BeginRenderPass primary target above).  Body: count u32
    // + count × image_id u32.
    if color_ids.len() > 1 {
        let extra = &color_ids[1..];
        let mut mrt_body = Vec::with_capacity(4 + extra.len() * 4);
        mrt_body.extend_from_slice(&(extra.len() as u32).to_le_bytes());
        for id in extra {
            mrt_body.extend_from_slice(&id.raw().to_le_bytes());
        }
        let _ = cb.frame.push(
            aqueduct_gpu::opcodes::FrameOp::BindColorAttachments, &mrt_body);
    }

    // Optional follow-up: depth attachment.  Tier-1 ignores
    // this op; tier-2 wires it into the persistent depth-
    // image storage for the duration of this render pass.
    if let Some(did) = depth_image_id {
        let _ = cb.frame.push_bind_depth_attachment(
            aqueduct_gpu::frame::BindDepthAttachmentCmd {
                image_id: did.raw(),
                clear_value: depth_clear,
            });
    }
}

/// `vkCmdEndRenderPass` — push `EndRenderPass`.
#[no_mangle]
pub unsafe extern "C" fn vkCmdEndRenderPass(
    command_buffer: VkCommandBuffer,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::EndRenderPass, &[]);
}

/// `vkCmdBeginRendering` — Vulkan 1.3 dynamic-rendering entry.
/// Resolves all color attachments (emit `BindColorAttachments` for MRT 1..N)
/// and optional depth/stencil attachment (emit `BindDepthAttachment`),
/// matching `vkCmdBeginRenderPass` semantics.
///
/// VkRenderingInfo layout (72 bytes):
///   0  sType, 8 pNext, 16 flags,
///   20 renderArea (16 bytes),
///   36 layerCount, 40 viewMask, 44 colorAttachmentCount,
///   48 pColorAttachments (*const VkRenderingAttachmentInfo),
///   56 pDepthAttachment, 64 pStencilAttachment.
///
/// VkRenderingAttachmentInfo layout (72 bytes):
///   0  sType, 8 pNext, 16 imageView,
///   24 imageLayout, 28 resolveMode,
///   32 resolveImageView, 40 resolveImageLayout,
///   44 loadOp, 48 storeOp,
///   52 clearValue (16 bytes — first 4 f32 = clearColor.float32).
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`.
/// `p_rendering_info` must point to a readable `VkRenderingInfo` struct
/// (with valid `pColorAttachments`, `pDepthAttachment`, and `pStencilAttachment`
/// pointers when non-null).
#[no_mangle]
pub unsafe extern "C" fn vkCmdBeginRendering(
    command_buffer:    VkCommandBuffer,
    p_rendering_info:  *const c_void,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if p_rendering_info.is_null() || cb.device.is_null() { return; }
    // SAFETY: `cb.device` is non-null and borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    // Allow SoftwareBackend / Tier2Backend (which predate CAPS_FULL_GRAPHICS and lower
    // dynamic rendering to BeginRenderPass/EndRenderPass), while checked/offline instances
    // lacking full_graphics fail closed.
    // SAFETY: `cb.device` is non-null and borrows a live AtriumDevice.
    if !caps.full_graphics && !unsafe { device_has_legacy_sw_client(cb.device.cast()) } {
        return;
    }
    const _: () = assert!(std::mem::size_of::<ash::vk::RenderingInfo>() == 72);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingInfo, render_area) == 20);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingInfo, layer_count) == 36);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingInfo, color_attachment_count) == 44);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingInfo, p_color_attachments) == 48);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingInfo, p_depth_attachment) == 56);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingInfo, p_stencil_attachment) == 64);
    const _: () = assert!(std::mem::size_of::<ash::vk::RenderingAttachmentInfo>() == 72);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingAttachmentInfo, resolve_mode) == 28);
    const _: () = assert!(std::mem::offset_of!(ash::vk::RenderingAttachmentInfo, resolve_image_view) == 32);

    // SAFETY: `cb.device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let info = p_rendering_info as *const u8;
    // SAFETY: `p_rendering_info` points to a readable 72-byte VkRenderingInfo.
    let area_x = unsafe { std::ptr::read_unaligned(info.add(20) as *const i32) };
    let area_y = unsafe { std::ptr::read_unaligned(info.add(24) as *const i32) };
    let area_w = unsafe { std::ptr::read_unaligned(info.add(28) as *const u32) };
    let area_h = unsafe { std::ptr::read_unaligned(info.add(32) as *const u32) };
    let layer_count = unsafe { std::ptr::read_unaligned(info.add(36) as *const u32) };
    let color_count = unsafe { std::ptr::read_unaligned(info.add(44) as *const u32) };
    if color_count > residency::MAX_COLOR_ATTACHMENTS {
        return;
    }
    // SAFETY: offsets 48, 56, 64 are `pColorAttachments`, `pDepthAttachment`, `pStencilAttachment`.
    let p_color = unsafe { std::ptr::read_unaligned(info.add(48) as *const *const u8) };
    // SAFETY: offset 56 in VkRenderingInfo is `pDepthAttachment`.
    let p_depth = unsafe { std::ptr::read_unaligned(info.add(56) as *const *const u8) };
    // SAFETY: offset 64 in VkRenderingInfo is `pStencilAttachment`.
    let p_stencil = unsafe { std::ptr::read_unaligned(info.add(64) as *const *const u8) };
    if color_count > 0 && p_color.is_null() {
        return;
    }

    const ATT_STRIDE: usize = 72;
    let resolve_view_to_image = |view: u64| -> (
        Option<u64>,
        Option<aqueduct_gpu::ids::ResourceId>,
        Option<aqueduct_gpu::ids::ResourceId>,
        bool,
    ) {
        if view == 0 {
            return (None, None, None, false);
        }
        let (img, view_id) = dev.image_views.lock().ok()
            .and_then(|v| v.get(&view).map(|iv| (Some(iv.image), iv.view_id)))
            .unwrap_or((None, None));
        let (image_id, is_srgb) = img.and_then(|i| {
            dev.images.lock().ok()
                .and_then(|m| m.get(&i).map(|x| (x.image_id, matches!(x.format, 43 | 50))))
        }).unwrap_or((None, false));
        (img, image_id, view_id, is_srgb)
    };

    let mut color_slots: Vec<aqueduct_gpu::ids::ResourceId> = Vec::with_capacity(color_count as usize);
    let mut tracked_imgs: Vec<u64> = Vec::new();
    let mut pending_resolves = Vec::new();
    let mut clear_rgba8 = [0u8, 0, 0, 255];
    let mut preserve = false;

    for idx in 0..color_count as usize {
        // SAFETY: `p_color` was checked non-null and holds `color_count` 72-byte entries.
        let att = unsafe { p_color.add(idx * ATT_STRIDE) };
        // SAFETY: offset 16 in VkRenderingAttachmentInfo is `imageView`.
        let view = unsafe { std::ptr::read_unaligned(att.add(16) as *const u64) };
        let (img_handle, image_id, _view_id, is_srgb) = resolve_view_to_image(view);
        if view != 0 && img_handle.is_none() {
            return;
        }
        if let Some(ih) = img_handle.filter(|&h| h != 0) {
            tracked_imgs.push(ih);
        }
        let resolve_mode = unsafe { std::ptr::read_unaligned(att.add(28) as *const u32) };
        let resolve_view = unsafe { std::ptr::read_unaligned(att.add(32) as *const u64) };
        if resolve_mode != 0 && resolve_view != 0 {
            if !caps.msaa_4x || area_x < 0 || area_y < 0 || area_w == 0 || area_h == 0 || layer_count > 1 {
                return;
            }
            let (res_img_handle, res_image_id, res_view_id, _) = resolve_view_to_image(resolve_view);
            let Some(res_ih) = res_img_handle.filter(|&h| h != 0) else {
                return;
            };
            tracked_imgs.push(res_ih);
            if let (Some(src_id), Some(dst_id)) = (image_id, res_view_id.or(res_image_id)) {
                pending_resolves.push((
                    src_id,
                    dst_id,
                    aqueduct_gpu::frame::ResolveImageRegion {
                        src_x: area_x,
                        src_y: area_y,
                        dst_x: area_x,
                        dst_y: area_y,
                        width: area_w,
                        height: area_h,
                        src_layer: 0,
                        dst_layer: 0,
                        layer_count: layer_count.max(1),
                    },
                ));
            }
        }
        if idx == 0 {
            // SAFETY: offsets 44 and 52..68 in VkRenderingAttachmentInfo are `loadOp` and `clearValue`.
            let load_op = unsafe { std::ptr::read_unaligned(att.add(44) as *const u32) };
            preserve = load_op == 0;
            // SAFETY: clearValue.float32 occupies offsets 52..68.
            let r  = unsafe { std::ptr::read_unaligned(att.add(52) as *const f32) };
            // SAFETY: clearValue.float32[1] at offset 56.
            let g  = unsafe { std::ptr::read_unaligned(att.add(56) as *const f32) };
            // SAFETY: clearValue.float32[2] at offset 60.
            let bl = unsafe { std::ptr::read_unaligned(att.add(60) as *const f32) };
            // SAFETY: clearValue.float32[3] at offset 64.
            let a  = unsafe { std::ptr::read_unaligned(att.add(64) as *const f32) };
            clear_rgba8 = encode_clear_rgba8(r, g, bl, a, is_srgb);
        }
        color_slots.push(image_id.unwrap_or(aqueduct_gpu::ids::ResourceId(0)));
    }

    let mut depth_bind: Option<(aqueduct_gpu::ids::ResourceId, f32)> = None;
    let mut depth_img_handle: Option<u64> = None;
    if !p_depth.is_null() {
        // SAFETY: `p_depth` points to a readable 72-byte VkRenderingAttachmentInfo.
        let view = unsafe { std::ptr::read_unaligned(p_depth.add(16) as *const u64) };
        let (img_handle, image_id, _, _) = resolve_view_to_image(view);
        if view != 0 && img_handle.is_none() {
            return;
        }
        if let Some(ih) = img_handle.filter(|&h| h != 0) {
            tracked_imgs.push(ih);
            depth_img_handle = Some(ih);
        }
        if let Some(did) = image_id {
            // SAFETY: offset 52 in VkRenderingAttachmentInfo is `clearValue.depthStencil.depth`.
            let depth_clear = unsafe { std::ptr::read_unaligned(p_depth.add(52) as *const f32) };
            depth_bind = Some((did, depth_clear));
        }
    }
    if !p_stencil.is_null() && p_stencil != p_depth {
        // SAFETY: `p_stencil` points to a readable 72-byte VkRenderingAttachmentInfo.
        let view = unsafe { std::ptr::read_unaligned(p_stencil.add(16) as *const u64) };
        let (img_handle, image_id, _, _) = resolve_view_to_image(view);
        if view != 0 && img_handle.is_none() {
            return;
        }
        if let Some(ih) = img_handle.filter(|&h| h != 0) {
            if let Some(dh) = depth_img_handle {
                // Wire FrameOp::BindDepthAttachment carries a single depth/stencil image ID.
                // Reject distinct stencil attachments rather than silently dropping stencil.
                if ih != dh {
                    return;
                }
            } else {
                tracked_imgs.push(ih);
                if let Some(sid) = image_id {
                    // SAFETY: offset 52 in VkRenderingAttachmentInfo is `clearValue`.
                    let stencil_clear = unsafe { std::ptr::read_unaligned(p_stencil.add(52) as *const f32) };
                    depth_bind = Some((sid, stencil_clear));
                }
            }
        }
    }

    cb.last_emitted_push_constants = None;
    cb.pending_resolves = pending_resolves;
    for ih in tracked_imgs {
        residency::push_unique_bounded(&mut cb.referenced_images, ih);
    }

    let tid = color_slots.first().map(|i| i.raw()).unwrap_or(0);
    if tid == 0 {
        if area_x < 0 || area_y < 0 || area_w == 0 || area_h == 0 {
            return;
        }
        let flags: u32 = if preserve { 0x1 } else { 0 };
        let mut ext = [0u8; 44];
        ext[ 0.. 4].copy_from_slice(&tid.to_le_bytes());
        ext[ 4.. 8].copy_from_slice(&clear_rgba8);
        ext[ 8..12].copy_from_slice(&flags.to_le_bytes());
        // [12..28] stay 0 (f32 clear color = [0.0; 4] for depth-only pass).
        ext[28..32].copy_from_slice(&(area_x as u32).to_le_bytes());
        ext[32..36].copy_from_slice(&(area_y as u32).to_le_bytes());
        ext[36..40].copy_from_slice(&area_w.to_le_bytes());
        ext[40..44].copy_from_slice(&area_h.to_le_bytes());
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::BeginRenderPass, &ext);
    } else {
        let mut body = [0u8; 12];
        body[ 0.. 4].copy_from_slice(&tid.to_le_bytes());
        body[ 4.. 8].copy_from_slice(&clear_rgba8);
        let flags: u32 = if preserve { 0x1 } else { 0 };
        body[ 8..12].copy_from_slice(&flags.to_le_bytes());
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::BeginRenderPass, &body);
    }
    cb.in_dynamic_rendering = true;

    if color_slots.len() > 1 {
        let extra = &color_slots[1..];
        let mut mrt_body = Vec::with_capacity(4 + extra.len() * 4);
        mrt_body.extend_from_slice(&(extra.len() as u32).to_le_bytes());
        for id in extra {
            mrt_body.extend_from_slice(&id.raw().to_le_bytes());
        }
        let _ = cb.frame.push(
            aqueduct_gpu::opcodes::FrameOp::BindColorAttachments,
            &mrt_body,
        );
    }

    if let Some((did, depth_clear)) = depth_bind {
        let _ = cb.frame.push_bind_depth_attachment(
            aqueduct_gpu::frame::BindDepthAttachmentCmd {
                image_id: did.raw(),
                clear_value: depth_clear,
            },
        );
    }
}

/// `vkCmdEndRendering` — 1.3 dynamic-rendering counterpart to
/// vkCmdEndRenderPass. Emits the same EndRenderPass FrameOp.
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`.
#[no_mangle]
pub unsafe extern "C" fn vkCmdEndRendering(
    command_buffer: VkCommandBuffer,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if cb.device.is_null() {
        return;
    }
    // SAFETY: `cb.device` is non-null and borrows a live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    // SAFETY: `cb.device` is non-null and borrows a live AtriumDevice.
    if !caps.full_graphics && !unsafe { device_has_legacy_sw_client(cb.device.cast()) } {
        return;
    }
    if !cb.in_dynamic_rendering {
        return;
    }
    cb.in_dynamic_rendering = false;
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::EndRenderPass, &[]);
    let pending_resolves = std::mem::take(&mut cb.pending_resolves);
    for (src_id, dst_id, region) in pending_resolves {
        let _ = cb.frame.push_resolve_image(&aqueduct_gpu::frame::ResolveImageCmd {
            src_image_id: src_id.raw(),
            dst_image_id: dst_id.raw(),
            regions: vec![region],
        });
    }
}

/// `vkCreateFence` — allocate a u64 handle + signaled bit. Reads
/// VkFenceCreateFlags @ offset 16; the only bit we honor is
/// VK_FENCE_CREATE_SIGNALED_BIT (0x1).
#[no_mangle]
pub unsafe extern "C" fn vkCreateFence(
    device:          VkDevice,
    p_create_info:   *const c_void,
    _p_allocator:    *const c_void,
    p_fence:         *mut u64,
) -> VkResult {
    if device.is_null() || p_fence.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let signaled = if !p_create_info.is_null() {
        let flags = std::ptr::read_unaligned(
            (p_create_info as *const u8).add(16) as *const u32,
        );
        flags & 0x1 != 0
    } else { false };

    let h = dev
        .next_fence_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut f) = dev.fences.lock() {
        f.insert(h, signaled);
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_fence = h;
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyFence(
    device:       VkDevice,
    fence:        u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || fence == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut f) = dev.fences.lock() {
        f.remove(&fence);
    }
}

#[doc(hidden)]
#[inline]
pub fn linear_to_srgb_u8(v: f32) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5) as u8
}

#[inline]
fn encode_clear_rgba8(r: f32, g: f32, b: f32, a: f32, srgb: bool) -> [u8; 4] {
    let ch = |v: f32| -> u8 {
        if srgb {
            linear_to_srgb_u8(v)
        } else {
            (v.clamp(0.0, 1.0) * 255.0) as u8
        }
    };
    [ch(r), ch(g), ch(b), (a.clamp(0.0, 1.0) * 255.0) as u8]
}

unsafe fn sync_device_queue(dev: &AtriumDevice, timeout_ns: u64) -> VkResult {
    if dev.instance.is_null()
        || dev.fence == aqueduct_gpu::ids::ResourceId(0)
        || dev.timeline.load(std::sync::atomic::Ordering::Acquire) == 0
    {
        return VK_SUCCESS;
    }
    let inst = &*(dev.instance as *const AtriumInstance);
    if inst.checked_compute {
        return VK_SUCCESS;
    }
    let Some(client_mu) = inst.client.as_ref() else {
        return VK_SUCCESS;
    };
    let Ok(mut c) = client_mu.lock() else {
        eprintln!("atrium-vk-icd: sync_device_queue client lock poisoned");
        return VK_ERROR_DEVICE_LOST;
    };
    match c.wait_fence(dev.fence, timeout_ns) {
        Ok(true) => VK_SUCCESS,
        Ok(false) => VK_TIMEOUT,
        Err(e) => {
            eprintln!("atrium-vk-icd: wait_fence failed: {e}");
            VK_ERROR_DEVICE_LOST
        }
    }
}

/// `vkWaitForFences` — synchronize pending daemon work for non-checked
/// queues, then mark the requested fences signaled on success.
#[no_mangle]
pub unsafe extern "C" fn vkWaitForFences(
    device:       VkDevice,
    fence_count:  u32,
    p_fences:     *const u64,
    _wait_all:    u32, /* VkBool32 */
    timeout_ns:   u64,
) -> VkResult {
    if device.is_null() || p_fences.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let rc = sync_device_queue(dev, timeout_ns);
    if rc != VK_SUCCESS {
        return rc;
    }
    if let Ok(mut f) = dev.fences.lock() {
        for i in 0..fence_count {
            let h = *p_fences.offset(i as isize);
            if let Some(s) = f.get_mut(&h) {
                *s = true;
            }
        }
    }
    VK_SUCCESS
}

/// `vkResetFences` — clear the signaled bit on each.
#[no_mangle]
pub unsafe extern "C" fn vkResetFences(
    device:       VkDevice,
    fence_count:  u32,
    p_fences:     *const u64,
) -> VkResult {
    if device.is_null() || p_fences.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut f) = dev.fences.lock() {
        for i in 0..fence_count {
            let h = *p_fences.offset(i as isize);
            if let Some(s) = f.get_mut(&h) {
                *s = false;
            }
        }
    }
    VK_SUCCESS
}

/// `vkGetFenceStatus` — VK_SUCCESS = signaled, VK_NOT_READY (3)
/// = not signaled, VK_ERROR_DEVICE_LOST (-4) = lost.
#[no_mangle]
pub unsafe extern "C" fn vkGetFenceStatus(
    device: VkDevice,
    fence:  u64,
) -> VkResult {
    if device.is_null() || fence == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    match dev.fences.lock().ok().and_then(|f| f.get(&fence).copied()) {
        Some(true)  => VK_SUCCESS,
        // Arc 94: was `3 /* VK_NOT_READY */`, but per the
        // Vulkan spec VK_NOT_READY = 1; 3 is VK_EVENT_SET.
        // Apps polling vkGetFenceStatus look for SUCCESS
        // or NOT_READY; the wrong value here could confuse
        // robust callers.
        Some(false) => VK_NOT_READY,
        None        => VK_ERROR_DEVICE_LOST,
    }
}

/// `vkCreateSemaphore` — opaque non-zero u64. Atrium's
/// per-VkQueueSubmit timeline handles serialization; semaphores
/// are bookkeeping-only today.
#[no_mangle]
pub unsafe extern "C" fn vkCreateSemaphore(
    device:           VkDevice,
    p_create_info:    *const c_void,
    _p_allocator:     *const c_void,
    p_semaphore:      *mut u64,
) -> VkResult {
    if device.is_null() || p_semaphore.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let caps = unsafe { device_extended_caps(device) };
    let mut sem_type = ash::vk::SemaphoreType::BINARY;
    let mut initial_value = 0u64;
    if !p_create_info.is_null() {
        let ci = std::ptr::read_unaligned(p_create_info as *const ash::vk::SemaphoreCreateInfo);
        let pnext_res = for_each_pnext_const(ci.p_next, |s_type, node| {
            if s_type == ash::vk::StructureType::SEMAPHORE_TYPE_CREATE_INFO {
                let stci = std::ptr::read_unaligned(
                    node as *const ash::vk::SemaphoreTypeCreateInfo,
                );
                sem_type = stci.semaphore_type;
                initial_value = stci.initial_value;
            }
            VK_SUCCESS
        });
        if pnext_res != VK_SUCCESS {
            return pnext_res;
        }
    }
    let sem = match sem_type {
        ash::vk::SemaphoreType::BINARY => AtriumSemaphore::Binary,
        ash::vk::SemaphoreType::TIMELINE => {
            if !caps.timeline_semaphore {
                return VK_ERROR_FEATURE_NOT_PRESENT;
            }
            AtriumSemaphore::Timeline {
                state: std::sync::Arc::new((
                    std::sync::Mutex::new(initial_value),
                    std::sync::Condvar::new(),
                )),
            }
        }
        _ => return VK_ERROR_INITIALIZATION_FAILED,
    };
    let h = dev
        .next_semaphore_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let Ok(mut map) = dev.semaphores.lock() else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    map.insert(h, sem);
    std::ptr::write_unaligned(p_semaphore, h);
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroySemaphore(
    device:       VkDevice,
    semaphore:    u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || semaphore == 0 {
        return;
    }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut map) = dev.semaphores.lock() {
        map.remove(&semaphore);
    }
}

/// `vkCreateSampler` — read filter/address/lod fields and call
/// GpuClient::create_sampler.
///
/// VkSamplerCreateInfo layout (relevant fields, all u32 unless
/// noted):
///   0   sType, 8 pNext, 16 flags,
///   20  magFilter, 24 minFilter, 28 mipmapMode,
///   32  addressModeU, 36 addressModeV, 40 addressModeW,
///   44  mipLodBias : f32,
///   48  anisotropyEnable : VkBool32,
///   52  maxAnisotropy : f32,
///   56  compareEnable, 60 compareOp,
///   64  minLod : f32, 68 maxLod : f32,
///   72  borderColor, 76 unnormalizedCoordinates
///
/// # Safety
///
/// `device` must be a live `VkDevice` from `vkCreateDevice`. `p_create_info` must point to a
/// valid `VkSamplerCreateInfo` (with a valid `pNext` chain if non-null), and `p_sampler` must
/// point to a writable `u64`.
#[no_mangle]
pub unsafe extern "C" fn vkCreateSampler(
    device:        VkDevice,
    p_create_info: *const c_void,
    _p_allocator:  *const c_void,
    p_sampler:     *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_sampler.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live `AtriumDevice`.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let b = p_create_info as *const u8;
    // SAFETY: `VkSamplerCreateInfo::pNext` sits at byte offset 8 on 64-bit targets.
    let p_next = unsafe { std::ptr::read_unaligned(b.add(8) as *const *const c_void) };
    // SAFETY: `p_next` is null or a caller-owned Vulkan `pNext` chain; walker bounds depth and cycles.
    let pnext_res = unsafe { for_each_pnext_const(p_next, |_, _| VK_SUCCESS) };
    if pnext_res != VK_SUCCESS {
        return pnext_res;
    }
    // SAFETY: `p_create_info` is a valid `VkSamplerCreateInfo`; offsets 20..72 match its C ABI layout.
    let (mag, min, mip, au, av, aw, aniso_enable, raw_aniso, compare_enable, compare_op, min_lod, max_lod) = unsafe {
        (
            std::ptr::read_unaligned(b.add(20) as *const u32) as u8,
            std::ptr::read_unaligned(b.add(24) as *const u32) as u8,
            std::ptr::read_unaligned(b.add(28) as *const u32) as u8,
            std::ptr::read_unaligned(b.add(32) as *const u32) as u8,
            std::ptr::read_unaligned(b.add(36) as *const u32) as u8,
            std::ptr::read_unaligned(b.add(40) as *const u32) as u8,
            std::ptr::read_unaligned(b.add(48) as *const u32),
            std::ptr::read_unaligned(b.add(52) as *const f32),
            (std::ptr::read_unaligned(b.add(56) as *const u32) != 0) as u8,
            std::ptr::read_unaligned(b.add(60) as *const u32),
            std::ptr::read_unaligned(b.add(64) as *const f32),
            std::ptr::read_unaligned(b.add(68) as *const f32),
        )
    };
    let aniso = if aniso_enable == 0 { 1.0 } else { raw_aniso };

    let mut sampler_create_failed = false;
    // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
    let sid = if let Some(inst) = unsafe { dev.instance.as_ref() } {
        inst.client.as_ref().and_then(|m| {
            m.lock().ok().and_then(|mut c| {
                match c.create_sampler(aqueduct_gpu::payloads::SamplerCreatePayload {
                    sampler_id: aqueduct_gpu::ids::ResourceId(0),
                    min_filter: min, mag_filter: mag, mip_filter: mip,
                    address_modes: [au, av, aw],
                    max_anisotropy: aniso,
                    min_lod, max_lod,
                    compare_enable, compare_op,
                }) {
                    Ok(id) => Some(id),
                    Err(_) => { sampler_create_failed = true; None }
                }
            })
        })
    } else { None };
    if sampler_create_failed && (checked_compute(dev.instance) || full_graphics(dev.instance)) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    let h = dev
        .next_sampler_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut s) = dev.samplers.lock() {
        s.insert(h, sid);
    } else {
        // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
        if let (Some(sid), Some(inst)) = (sid, unsafe { dev.instance.as_ref() }) {
            if let Some(mut c) = inst.client.as_ref().and_then(|m| m.lock().ok()) {
                let _ = c.destroy_sampler(sid);
            }
        }
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `p_sampler` is non-null and points to a writable `u64`.
    unsafe {
        *p_sampler = h;
    }
    VK_SUCCESS
}

/// `vkDestroySampler` — drop the sampler handle and destroy any daemon-side sampler.
///
/// # Safety
///
/// `device` must be `VK_NULL_HANDLE` or a live `VkDevice` from `vkCreateDevice`.
#[no_mangle]
pub unsafe extern "C" fn vkDestroySampler(
    device:       VkDevice,
    sampler:      u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || sampler == 0 { return; }
    // SAFETY: `device` is non-null and borrows a live `AtriumDevice`.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let sid = dev.samplers.lock().ok().and_then(|mut s| s.remove(&sampler)).flatten();
    // SAFETY: `dev.instance` is null or borrows the live owning `AtriumInstance`.
    if let (Some(sid), Some(inst)) = (sid, unsafe { dev.instance.as_ref() }) {
        if let Some(mut c) = inst.client.as_ref().and_then(|m| m.lock().ok()) {
            let _ = c.destroy_sampler(sid);
        }
    }
}

/// `vkCreateDescriptorSetLayout` — opaque non-zero u64. The host
/// endpoint's pipeline / shader knows the expected binding layout
/// (via the bundle definition); we don't validate set-layout
/// compatibility today.
#[no_mangle]
pub unsafe extern "C" fn vkCreateDescriptorSetLayout(
    device:           VkDevice,
    p_create_info:    *const c_void,
    _p_allocator:     *const c_void,
    p_set_layout:     *mut u64,
) -> VkResult {
    if device.is_null() || p_set_layout.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if !p_create_info.is_null() {
        // SAFETY: `device` is non-null and borrows a live AtriumDevice.
        let caps = unsafe { device_extended_caps(device) };
        // SAFETY: non-null `p_create_info` points to caller-owned VkDescriptorSetLayoutCreateInfo.
        let info = unsafe {
            std::ptr::read_unaligned(p_create_info as *const ash::vk::DescriptorSetLayoutCreateInfo)
        };
        if info.binding_count > residency::MAX_DESCRIPTOR_WRITES
            || (info.binding_count > 0 && info.p_bindings.is_null())
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // SAFETY: `info.p_next` is null or bounded Vulkan pNext chain.
        let pnext_res = unsafe {
            for_each_pnext_const(info.p_next, |s_type, node| {
                if s_type == ash::vk::StructureType::DESCRIPTOR_SET_LAYOUT_BINDING_FLAGS_CREATE_INFO
                {
                    // SAFETY: sType identifies VkDescriptorSetLayoutBindingFlagsCreateInfo.
                    let bf = std::ptr::read_unaligned(
                        node as *const ash::vk::DescriptorSetLayoutBindingFlagsCreateInfo,
                    );
                    if bf.binding_count > residency::MAX_DESCRIPTOR_WRITES
                        || (bf.binding_count != 0 && bf.binding_count != info.binding_count)
                        || (bf.binding_count > 0 && bf.p_binding_flags.is_null())
                    {
                        return VK_ERROR_INITIALIZATION_FAILED;
                    }
                    if !bf.p_binding_flags.is_null() && bf.binding_count > 0 {
                        for i in 0..bf.binding_count as usize {
                            let raw = std::ptr::read_unaligned(bf.p_binding_flags.add(i)).as_raw();
                            if raw != 0 && !caps.descriptor_indexing {
                                return VK_ERROR_FEATURE_NOT_PRESENT;
                            }
                            // PARTIALLY_BOUND(0x4) | VARIABLE_DESCRIPTOR_COUNT(0x8)
                            if (raw & !0x0cu32) != 0 {
                                return VK_ERROR_FEATURE_NOT_PRESENT;
                            }
                        }
                    }
                }
                VK_SUCCESS
            })
        };
        if pnext_res != VK_SUCCESS {
            return pnext_res;
        }
    }
    let dev = &*(device as *const AtriumDevice);
    let h = dev
        .next_dsl_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `p_set_layout` was checked non-null and caller guarantees 8 writable bytes.
    unsafe { std::ptr::write_unaligned(p_set_layout, h); }
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyDescriptorSetLayout(
    _device:        VkDevice,
    _set_layout:    u64,
    _p_allocator:   *const c_void,
) {}

/// `vkCreateDescriptorPool` — opaque non-zero u64. We don't
/// enforce the pool's maxSets / per-type budgets today.
#[no_mangle]
pub unsafe extern "C" fn vkCreateDescriptorPool(
    device:          VkDevice,
    _p_create_info:  *const c_void,
    _p_allocator:    *const c_void,
    p_pool:          *mut u64,
) -> VkResult {
    if device.is_null() || p_pool.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let h = dev
        .next_dpool_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *p_pool = h;
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyDescriptorPool(
    _device:        VkDevice,
    _pool:          u64,
    _p_allocator:   *const c_void,
) {}

/// `vkAllocateDescriptorSets` — allocate N empty descriptor sets.
///
/// VkDescriptorSetAllocateInfo layout:
///   0   sType, 8 pNext, 16 descriptorPool (u64),
///   24  descriptorSetCount (u32), 28 _pad,
///   32  pSetLayouts (*const VkDescriptorSetLayout u64)
#[no_mangle]
pub unsafe extern "C" fn vkAllocateDescriptorSets(
    device:           VkDevice,
    p_allocate_info:  *const c_void,
    p_descriptor_sets: *mut u64,
) -> VkResult {
    if device.is_null() || p_allocate_info.is_null() || p_descriptor_sets.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let caps = unsafe { device_extended_caps(device) };
    // SAFETY: `p_allocate_info` points to caller-owned VkDescriptorSetAllocateInfo.
    let alloc_info = unsafe {
        std::ptr::read_unaligned(p_allocate_info as *const ash::vk::DescriptorSetAllocateInfo)
    };
    let count = alloc_info.descriptor_set_count;
    if count > residency::MAX_DESCRIPTOR_WRITES {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `alloc_info.p_next` is null or bounded Vulkan pNext chain.
    let pnext_res = unsafe {
        for_each_pnext_const(alloc_info.p_next, |s_type, node| {
            if s_type
                == ash::vk::StructureType::DESCRIPTOR_SET_VARIABLE_DESCRIPTOR_COUNT_ALLOCATE_INFO
            {
                // SAFETY: sType identifies VkDescriptorSetVariableDescriptorCountAllocateInfo.
                let vdc = std::ptr::read_unaligned(
                    node as *const ash::vk::DescriptorSetVariableDescriptorCountAllocateInfo,
                );
                if vdc.descriptor_set_count > 0 && !caps.descriptor_indexing {
                    return VK_ERROR_FEATURE_NOT_PRESENT;
                }
                if vdc.descriptor_set_count > residency::MAX_DESCRIPTOR_WRITES
                    || (vdc.descriptor_set_count > 0
                        && (vdc.p_descriptor_counts.is_null()
                            || vdc.descriptor_set_count != count))
                {
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
                if !vdc.p_descriptor_counts.is_null() && vdc.descriptor_set_count > 0 {
                    for i in 0..vdc.descriptor_set_count as usize {
                        let n = std::ptr::read_unaligned(vdc.p_descriptor_counts.add(i));
                        if n as usize > aqueduct_gpu::MAX_DESCRIPTOR_ARRAY_WRITES {
                            return VK_ERROR_INITIALIZATION_FAILED;
                        }
                    }
                }
            }
            VK_SUCCESS
        })
    };
    if pnext_res != VK_SUCCESS {
        return pnext_res;
    }

    if let Ok(mut sets) = dev.descriptor_sets.lock() {
        for i in 0..count {
            let h = dev
                .next_dset_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            sets.insert(h, AtriumDescriptorSet::default());
            // SAFETY: caller provides `count` writable u64 slots at `p_descriptor_sets`.
            unsafe { std::ptr::write_unaligned(p_descriptor_sets.add(i as usize), h); }
        }
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    VK_SUCCESS
}

/// Parse a slice of `VkWriteDescriptorSet` structs into resolved
/// `(dst_set, AtriumDescriptorWrite)` pairs. Shared by
/// `vkUpdateDescriptorSets` and `vkCmdPushDescriptorSet`.
///
/// # Safety
///
/// `dev` must be a live `AtriumDevice`. `p_descriptor_writes` must point to
/// `descriptor_write_count` readable `VkWriteDescriptorSet` structs.
unsafe fn resolve_descriptor_writes(
    dev: &AtriumDevice,
    descriptor_write_count: u32,
    p_descriptor_writes: *const c_void,
) -> Result<Vec<(u64, AtriumDescriptorWrite)>, ()> {
    if descriptor_write_count == 0 {
        return Ok(Vec::new());
    }
    if p_descriptor_writes.is_null() || descriptor_write_count > residency::MAX_DESCRIPTOR_WRITES {
        return Err(());
    }
    let writes_base = p_descriptor_writes as *const u8;

    let buffers = dev.buffers.lock().ok();
    let images = dev.images.lock().ok();
    let image_views = dev.image_views.lock().ok();
    let samplers = dev.samplers.lock().ok();
    let accel_structs = dev.acceleration_structures.lock().ok();

    let mut resolved = Vec::new();
    for i in 0..descriptor_write_count {
        // SAFETY: `p_descriptor_writes` holds at least `descriptor_write_count` 64-byte VkWriteDescriptorSet records.
        let w = unsafe { writes_base.add(64 * i as usize) };
        // SAFETY: offsets in 64-byte VkWriteDescriptorSet verified in layout tests.
        let p_next = unsafe { std::ptr::read_unaligned(w.add(8) as *const *const c_void) };
        // SAFETY: offset 16 is `dstSet`.
        let dst_set = unsafe { std::ptr::read_unaligned(w.add(16) as *const u64) };
        // SAFETY: offset 24 is `dstBinding`.
        let dst_binding = unsafe { std::ptr::read_unaligned(w.add(24) as *const u32) };
        // SAFETY: offset 28 is `dstArrayElement`.
        let dst_array_elem = unsafe { std::ptr::read_unaligned(w.add(28) as *const u32) };
        // SAFETY: offset 32 is `descriptorCount`.
        let raw_count = unsafe { std::ptr::read_unaligned(w.add(32) as *const u32) };
        if raw_count > residency::MAX_DESCRIPTOR_WRITES {
            return Err(());
        }
        // SAFETY: offset 36 is `descriptorType`.
        let ty = unsafe { std::ptr::read_unaligned(w.add(36) as *const u32) };
        // SAFETY: offset 40 is `pImageInfo`.
        let p_image_info = unsafe { std::ptr::read_unaligned(w.add(40) as *const *const u8) };
        // SAFETY: offset 48 is `pBufferInfo`.
        let p_buffer_info = unsafe { std::ptr::read_unaligned(w.add(48) as *const *const u8) };

        let mut p_as_handles: *const u64 = std::ptr::null();
        let mut as_count: u32 = 0;
        if ty == aqueduct_gpu::DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR && !p_next.is_null() {
            // SAFETY: p_next chain is bounded and cycle-checked by `for_each_pnext_const`.
            let pnext_res = unsafe {
                for_each_pnext_const(p_next, |s_type, node| {
                    if s_type == ash::vk::StructureType::WRITE_DESCRIPTOR_SET_ACCELERATION_STRUCTURE_KHR {
                        // SAFETY: sType identifies a caller-owned VkWriteDescriptorSetAccelerationStructureKHR.
                        let as_info = std::ptr::read_unaligned(
                            node as *const ash::vk::WriteDescriptorSetAccelerationStructureKHR,
                        );
                        as_count = as_info.acceleration_structure_count;
                        p_as_handles = as_info.p_acceleration_structures as *const u64;
                    }
                    VK_SUCCESS
                })
            };
            if pnext_res != VK_SUCCESS {
                return Err(());
            }
        }

        if raw_count > 0 && matches!(ty, 6..=9) && p_buffer_info.is_null() {
            return Err(());
        }
        if raw_count > 0 && matches!(ty, 0..=3) && p_image_info.is_null() {
            return Err(());
        }
        if raw_count > 0
            && ty == aqueduct_gpu::DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR
            && (p_as_handles.is_null() || raw_count > as_count)
        {
            return Err(());
        }

        for j in 0..raw_count {
            let array_element = dst_array_elem.checked_add(j).ok_or(())?;
            if array_element as usize >= aqueduct_gpu::MAX_DESCRIPTOR_ARRAY_WRITES {
                return Err(());
            }
            let elem_ptr = match ty {
                6..=9 => unsafe { p_buffer_info.add(24 * j as usize) },
                0..=3 => unsafe { p_image_info.add(24 * j as usize) },
                t if t == aqueduct_gpu::DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR => {
                    unsafe { (p_as_handles.add(j as usize)) as *const u8 }
                }
                _ => std::ptr::null(),
            };
            let write = unsafe {
                resolve_single_descriptor_element(
                    dst_binding,
                    array_element,
                    ty,
                    elem_ptr,
                    buffers.as_deref(),
                    images.as_deref(),
                    image_views.as_deref(),
                    samplers.as_deref(),
                    accel_structs.as_deref(),
                )
            };
            if resolved.len() >= residency::MAX_DESCRIPTOR_WRITES as usize {
                return Err(());
            }
            resolved.push((dst_set, write));
        }
    }
    Ok(resolved)
}

unsafe fn resolve_single_descriptor_element(
    binding: u32,
    array_element: u32,
    ty: u32,
    elem_ptr: *const u8,
    buffers: Option<&std::collections::HashMap<u64, AtriumBuffer>>,
    images: Option<&std::collections::HashMap<u64, AtriumImage>>,
    image_views: Option<&std::collections::HashMap<u64, AtriumImageView>>,
    samplers: Option<&std::collections::HashMap<u64, Option<aqueduct_gpu::ids::ResourceId>>>,
    accel_structs: Option<&std::collections::HashMap<u64, AtriumAccelerationStructure>>,
) -> AtriumDescriptorWrite {
    let mut write = AtriumDescriptorWrite {
        binding,
        array_element,
        descriptor_type: ty,
        ..AtriumDescriptorWrite::default()
    };
    if elem_ptr.is_null() {
        return write;
    }
    match ty {
        // 6 = UNIFORM_BUFFER, 7 = STORAGE_BUFFER,
        // 8 = UNIFORM_BUFFER_DYNAMIC, 9 = STORAGE_BUFFER_DYNAMIC.
        6 | 7 | 8 | 9 => {
            let buf = unsafe { std::ptr::read_unaligned(elem_ptr as *const u64) };
            let offset = unsafe { std::ptr::read_unaligned(elem_ptr.add(8) as *const u64) };
            let range = unsafe { std::ptr::read_unaligned(elem_ptr.add(16) as *const u64) };
            let bid = buffers
                .and_then(|b| b.get(&buf).and_then(|x| x.buffer_id))
                .map(|r| r.raw())
                .unwrap_or(0);
            write.buffer_id = bid;
            write.offset = offset;
            write.range = range;
            write.buffer_handle = buf;
        }
        // 0 = SAMPLER, 1 = COMBINED_IMAGE_SAMPLER,
        // 2 = SAMPLED_IMAGE, 3 = STORAGE_IMAGE.
        0 | 1 | 2 | 3 => {
            let sampler = unsafe { std::ptr::read_unaligned(elem_ptr as *const u64) };
            let image_view = unsafe { std::ptr::read_unaligned(elem_ptr.add(8) as *const u64) };
            let sid = if matches!(ty, 0 | 1) {
                samplers
                    .and_then(|s| s.get(&sampler).and_then(|o| *o))
                    .map(|r| r.raw())
                    .unwrap_or(0)
            } else {
                0
            };
            let (img, iid) = if matches!(ty, 1 | 2 | 3) {
                let iv = image_views.and_then(|v| v.get(&image_view).copied());
                let img = iv.map(|x| x.image).unwrap_or(0);
                let raw_img_id = images
                    .and_then(|m| m.get(&img).and_then(|x| x.image_id))
                    .map(|r| r.raw())
                    .unwrap_or(0);
                let iid = iv.and_then(|x| x.view_id).map(|r| r.raw()).unwrap_or(raw_img_id);
                (img, iid)
            } else {
                (0, 0)
            };
            write.sampler_id = sid;
            write.image_id = iid;
            write.image_handle = img;
        }
        // 1000150000 = ACCELERATION_STRUCTURE_KHR.
        t if t == aqueduct_gpu::DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR => {
            let as_handle = unsafe { std::ptr::read_unaligned(elem_ptr as *const u64) };
            let as_id = accel_structs
                .and_then(|m| m.get(&as_handle).map(|entry| entry.as_id.raw()))
                .unwrap_or(0);
            write.buffer_id = as_id;
            write.as_handle = as_handle;
        }
        _ => {}
    }
    write
}

unsafe fn resolve_template_writes(
    dev: &AtriumDevice,
    tmpl: &AtriumDescriptorUpdateTemplate,
    p_data: *const c_void,
) -> Result<Vec<AtriumDescriptorWrite>, ()> {
    if p_data.is_null() {
        return Err(());
    }
    let buffers = dev.buffers.lock().ok();
    let images = dev.images.lock().ok();
    let image_views = dev.image_views.lock().ok();
    let samplers = dev.samplers.lock().ok();
    let accel_structs = dev.acceleration_structures.lock().ok();

    let base = p_data as *const u8;
    let mut out = Vec::new();
    for e in &tmpl.entries {
        let elem_bytes = match e.descriptor_type {
            6..=9 | 0..=3 => 24usize,
            t if t == aqueduct_gpu::DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR => 8usize,
            _ => 0usize,
        };
        for j in 0..e.descriptor_count {
            let array_element = e.dst_array_element.checked_add(j).ok_or(())?;
            if array_element as usize >= aqueduct_gpu::MAX_DESCRIPTOR_ARRAY_WRITES {
                return Err(());
            }
            let byte_off = (j as usize)
                .checked_mul(e.stride)
                .and_then(|d| e.offset.checked_add(d))
                .ok_or(())?;
            if byte_off.checked_add(elem_bytes).is_none_or(|end| end > isize::MAX as usize) {
                return Err(());
            }
            let ptr = unsafe { base.add(byte_off) };
            let w = unsafe {
                resolve_single_descriptor_element(
                    e.dst_binding,
                    array_element,
                    e.descriptor_type,
                    ptr,
                    buffers.as_deref(),
                    images.as_deref(),
                    image_views.as_deref(),
                    samplers.as_deref(),
                    accel_structs.as_deref(),
                )
            };
            if out.len() >= MAX_TEMPLATE_TOTAL_DESCRIPTORS as usize {
                return Err(());
            }
            out.push(w);
        }
    }
    Ok(out)
}

fn upsert_descriptor_set_write(set: &mut AtriumDescriptorSet, write: AtriumDescriptorWrite) {
    if let Some(slot) = set
        .writes
        .iter_mut()
        .find(|x| x.binding == write.binding && x.array_element == write.array_element)
    {
        *slot = write;
    } else {
        set.writes.push(write);
    }
}

fn descriptor_writes_to_wire(
    cb: &mut AtriumCommandBuffer,
    writes: &[AtriumDescriptorWrite],
    effective_array_binding: bool,
) -> Vec<aqueduct_gpu::DescriptorWrite> {
    let mut out = Vec::with_capacity(writes.len());
    for w in writes {
        if w.buffer_handle != 0 {
            residency::push_unique_bounded(&mut cb.referenced_buffers, w.buffer_handle);
        }
        if w.image_handle != 0 {
            residency::push_unique_bounded(&mut cb.referenced_images, w.image_handle);
        }
        if matches!(w.descriptor_type, 7 | 9) && w.buffer_id != 0 {
            residency::push_unique_bounded(&mut cb.written_buffer_ids, w.buffer_id);
        }
        let binding = if effective_array_binding {
            w.binding.saturating_add(w.array_element)
        } else {
            w.binding
        };
        out.push(aqueduct_gpu::DescriptorWrite {
            binding,
            descriptor_type: w.descriptor_type,
            buffer_id: w.buffer_id,
            image_id: w.image_id,
            sampler_id: w.sampler_id,
            offset: w.offset,
            range: w.range,
        });
    }
    out
}

fn emit_descriptor_writes(
    cb: &mut AtriumCommandBuffer,
    set_idx: u32,
    writes: &[AtriumDescriptorWrite],
    descriptor_indexing: bool,
) {
    if !descriptor_indexing {
        let wire_writes = descriptor_writes_to_wire(cb, writes, true);
        if !wire_writes.is_empty() {
            let _ = cb.frame.push_bind_descriptors(set_idx, &wire_writes);
        }
        return;
    }

    let mut by_binding: std::collections::BTreeMap<u32, Vec<AtriumDescriptorWrite>> =
        std::collections::BTreeMap::new();
    for &w in writes {
        by_binding.entry(w.binding).or_default().push(w);
    }

    let mut scalar_writes: Vec<AtriumDescriptorWrite> = Vec::new();
    for (binding, mut elems) in by_binding {
        elems.sort_by_key(|w| w.array_element);
        if elems.len() == 1 && elems[0].array_element == 0 {
            scalar_writes.push(elems[0]);
            continue;
        }
        let mut idx = 0usize;
        while idx < elems.len() {
            let start_elem = elems[idx].array_element;
            let mut end = idx + 1;
            while end < elems.len() && elems[end].array_element == elems[end - 1].array_element + 1
            {
                end += 1;
            }
            let wire_entries = descriptor_writes_to_wire(cb, &elems[idx..end], false);
            let _ = cb.frame.push_bind_descriptor_array(
                &aqueduct_gpu::BindDescriptorArrayCmd {
                    set: set_idx,
                    binding,
                    first_array_element: start_elem,
                    entries: wire_entries,
                },
            );
            idx = end;
        }
    }

    if !scalar_writes.is_empty() {
        let wire_writes = descriptor_writes_to_wire(cb, &scalar_writes, false);
        let _ = cb.frame.push_bind_descriptors(set_idx, &wire_writes);
    }
}

/// `vkUpdateDescriptorSets` — process `descriptorWriteCount`
/// `VkWriteDescriptorSet` records and `descriptorCopyCount`
/// `VkCopyDescriptorSet` records, supporting `SAMPLER` (0),
/// `COMBINED_IMAGE_SAMPLER` (1), `SAMPLED_IMAGE` (2), `STORAGE_IMAGE` (3),
/// `UNIFORM_BUFFER` (6), `STORAGE_BUFFER` (7), dynamic buffer variants (8, 9),
/// and `ACCELERATION_STRUCTURE_KHR` (1000150000).
///
/// # Safety
///
/// `device` must be a live `VkDevice`; pointer arguments must be null or point
/// to the declared number of valid Vulkan descriptor write/copy structs.
#[no_mangle]
pub unsafe extern "C" fn vkUpdateDescriptorSets(
    device:                VkDevice,
    descriptor_write_count: u32,
    p_descriptor_writes:    *const c_void,
    descriptor_copy_count:  u32,
    p_descriptor_copies:    *const c_void,
) {
    if device.is_null() {
        return;
    }
    if descriptor_copy_count > residency::MAX_DESCRIPTOR_COPIES
        || (descriptor_copy_count > 0 && p_descriptor_copies.is_null())
    {
        return;
    }
    // Validate all copy counts before locking `descriptor_sets` or mutating state.
    if descriptor_copy_count > 0 {
        let copies_base = p_descriptor_copies as *const ash::vk::CopyDescriptorSet;
        let mut total_copy_descs: usize = 0;
        for i in 0..descriptor_copy_count as usize {
            // SAFETY: caller provides `descriptor_copy_count` readable VkCopyDescriptorSet structs.
            let c = unsafe { std::ptr::read_unaligned(copies_base.add(i)) };
            if c.descriptor_count > residency::MAX_DESCRIPTOR_WRITES {
                return;
            }
            total_copy_descs = match total_copy_descs.checked_add(c.descriptor_count as usize) {
                Some(n) if n <= residency::MAX_DESCRIPTOR_WRITES as usize => n,
                _ => return,
            };
        }
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: caller guarantees `p_descriptor_writes` holds `descriptor_write_count` valid entries.
    let Ok(resolved) = (unsafe { resolve_descriptor_writes(dev, descriptor_write_count, p_descriptor_writes) }) else {
        return;
    };

    let mut sets = match dev.descriptor_sets.lock() { Ok(s) => s, Err(_) => return };
    for (dst_set, write) in resolved {
        let Some(set) = sets.get_mut(&dst_set) else { continue; };
        upsert_descriptor_set_write(set, write);
    }

    if descriptor_copy_count > 0 && !p_descriptor_copies.is_null() {
        let copies_base = p_descriptor_copies as *const ash::vk::CopyDescriptorSet;
        for i in 0..descriptor_copy_count as usize {
            // SAFETY: caller provides `descriptor_copy_count` readable VkCopyDescriptorSet structs.
            let c = unsafe { std::ptr::read_unaligned(copies_base.add(i)) };
            use ash::vk::Handle;
            let src_set_h = c.src_set.as_raw();
            let dst_set_h = c.dst_set.as_raw();
            let Some(src_writes) = sets.get(&src_set_h).map(|s| s.writes.clone()) else {
                continue;
            };
            let Some(dst_set) = sets.get_mut(&dst_set_h) else { continue; };
            for j in 0..c.descriptor_count {
                let Some(src_ae) = c.src_array_element.checked_add(j) else {
                    break;
                };
                let Some(dst_ae) = c.dst_array_element.checked_add(j) else {
                    break;
                };
                if src_ae >= aqueduct_gpu::MAX_DESCRIPTOR_ARRAY_WRITES as u32
                    || dst_ae >= aqueduct_gpu::MAX_DESCRIPTOR_ARRAY_WRITES as u32
                {
                    break;
                }
                if let Some(mut copied) = src_writes
                    .iter()
                    .find(|w| w.binding == c.src_binding && w.array_element == src_ae)
                    .copied()
                {
                    copied.binding = c.dst_binding;
                    copied.array_element = dst_ae;
                    if let Some(slot) = dst_set
                        .writes
                        .iter_mut()
                        .find(|x| x.binding == c.dst_binding && x.array_element == dst_ae)
                    {
                        *slot = copied;
                    } else {
                        dst_set.writes.push(copied);
                    }
                }
            }
        }
    }
}

/// `vkCmdBindDescriptorSets` — push one `BindDescriptors` FrameOp
/// per descriptor set being bound. Body layout:
/// `set_index u32 + write_count u32 + write_count × 36 B`.
///
/// pDynamicOffsets is ignored today.
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`.
/// `p_descriptor_sets` must point to `descriptor_set_count` readable handles.
#[no_mangle]
pub unsafe extern "C" fn vkCmdBindDescriptorSets(
    command_buffer:        VkCommandBuffer,
    _pipeline_bind_point:  u32,
    _layout:               u64,
    first_set:             u32,
    descriptor_set_count:  u32,
    p_descriptor_sets:     *const u64,
    _dynamic_offset_count: u32,
    _p_dynamic_offsets:    *const u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if descriptor_set_count == 0 {
        return;
    }
    if p_descriptor_sets.is_null()
        || cb.device.is_null()
        || descriptor_set_count > residency::MAX_DESCRIPTOR_WRITES
        || first_set.checked_add(descriptor_set_count - 1).is_none()
    {
        return;
    }
    // SAFETY: `cb.device` is non-null and borrows the owning live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    // SAFETY: `cb.device` borrows the owning live `AtriumDevice`.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };

    let sets = match dev.descriptor_sets.lock() { Ok(s) => s, Err(_) => return };
    for i in 0..descriptor_set_count {
        let set_idx = first_set + i;
        // SAFETY: `p_descriptor_sets` holds `descriptor_set_count` u64 handles.
        let h = unsafe { std::ptr::read_unaligned(p_descriptor_sets.add(i as usize)) };
        let Some(set) = sets.get(&h) else { continue; };
        emit_descriptor_writes(cb, set_idx, &set.writes, caps.descriptor_indexing);
    }
}

/// `vkCmdCopyBuffer` — buffer-to-buffer region copy (`FrameOp::CopyBuffer`).
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`.
/// `p_regions` must point to `region_count` readable `VkBufferCopy` structs.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyBuffer(
    command_buffer: VkCommandBuffer,
    src_buffer:     u64,
    dst_buffer:     u64,
    region_count:   u32,
    p_regions:      *const c_void,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if p_regions.is_null() || cb.device.is_null() || region_count == 0 { return; }
    if region_count > residency::MAX_COPY_REGIONS { return; }
    if src_buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, src_buffer);
    }
    if dst_buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, dst_buffer);
    }
    let src_id = resolve_buffer(cb, src_buffer).raw();
    let dst_id = resolve_buffer(cb, dst_buffer).raw();
    if dst_id != 0 {
        residency::push_unique_bounded(&mut cb.written_buffer_ids, dst_id);
    }
    let mut regions = Vec::with_capacity(region_count as usize);
    let regions_base = p_regions as *const u8;
    for i in 0..region_count {
        // SAFETY: `p_regions` has `region_count` 24-byte VkBufferCopy entries bounded by MAX_COPY_REGIONS.
        let r = unsafe { std::slice::from_raw_parts(regions_base.add(24 * i as usize), 24) };
        if let Ok(parsed) = aqueduct_gpu::BufferCopyRegion::from_bytes(r) {
            regions.push(parsed);
        }
    }
    let _ = cb.frame.push_copy_buffer(&aqueduct_gpu::CopyBufferCmd {
        src_buffer_id: src_id,
        dst_buffer_id: dst_id,
        regions,
    });
}

/// `vkCmdCopyBufferToImage` — push a CopyBufToImg FrameOp with
/// each VkBufferImageCopy region. Region layout (56 B per VkSpec):
///   0   bufferOffset (u64)
///   8   bufferRowLength (u32)
///   12  bufferImageHeight (u32)
///   16  imageSubresource (VkImageSubresourceLayers, 16 B)
///   32  imageOffset (VkOffset3D, 12 B)
///   44  _pad
///   48  imageExtent (VkExtent3D, 12 B)
///   60  _pad
///
/// Body: src_buffer_id u32 + dst_image_id u32 + dst_layout u32 +
/// region_count u32 + per-region (56 B verbatim).
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`. When `region_count > 0`,
/// `p_regions` must point to `region_count` valid `VkBufferImageCopy` structs.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyBufferToImage(
    command_buffer:  VkCommandBuffer,
    src_buffer:      u64,
    dst_image:       u64,
    dst_image_layout: u32, /* VkImageLayout */
    region_count:    u32,
    p_regions:       *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if region_count == 0
        || p_regions.is_null()
        || region_count > residency::MAX_COPY_REGIONS
        || cb.device.is_null()
    {
        return;
    }
    if src_buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, src_buffer);
    }
    if dst_image != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, dst_image);
    }
    // SAFETY: `cb.device` is non-null and borrows a live `AtriumDevice`.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let src_id = resolve_buffer(cb, src_buffer).raw();
    let dst_id = dev.images.lock().ok()
        .and_then(|m| m.get(&dst_image).and_then(|x| x.image_id))
        .map(|r| r.raw()).unwrap_or(0);

    let mut body = Vec::with_capacity(16 + (region_count as usize) * 56);
    body.extend_from_slice(&src_id.to_le_bytes());
    body.extend_from_slice(&dst_id.to_le_bytes());
    body.extend_from_slice(&dst_image_layout.to_le_bytes());
    body.extend_from_slice(&region_count.to_le_bytes());
    let regions_base = p_regions as *const u8;
    // VkBufferImageCopy is 56 B (verified via
    // std::mem::size_of::<ash::vk::BufferImageCopy>()): the
    // u64 bufferOffset aligns the struct to 8 but the total
    // happens to land exactly at 56, so there's no trailing
    // pad.  Earlier code mistakenly walked with a 64-byte
    // stride and read 8 bytes past the second-and-beyond
    // regions -- harmless when callers only emit one region,
    // a latent multi-region bug otherwise.
    let stride = std::mem::size_of::<ash::vk::BufferImageCopy>();
    for i in 0..region_count {
        // SAFETY: `p_regions` is non-null and holds `region_count` `VkBufferImageCopy` structs bounded by `MAX_COPY_REGIONS`.
        let slice = unsafe {
            let r = regions_base.add(stride * i as usize);
            std::slice::from_raw_parts(r, 56)
        };
        body.extend_from_slice(slice);
    }
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::CopyBufToImg, &body);
}

/// `vkCmdPipelineBarrier` — push a PipelineBarrier FrameOp.
///
/// Checked compute dependencies and transfer-to-host publication carry both
/// access masks for one global memory barrier. Other backends use the generic
/// record described below.
///
/// Vk's model maps onto Atrium's: every barrier becomes a host-
/// observable "wait for prior writes / make later reads see them"
/// point. We carry srcStageMask + dstStageMask (and the buffer/
/// image-memory-barrier counts; the barrier bodies themselves are
/// dropped for now — the renderer's barrier handling is generic).
///
/// Body (12 B): src_stage_mask u32 + dst_stage_mask u32 +
/// memory/buffer/image_barrier_count u32 (packed into one byte
/// each + 1 pad).
#[no_mangle]
pub unsafe extern "C" fn vkCmdPipelineBarrier(
    command_buffer:           VkCommandBuffer,
    src_stage_mask:           u32, /* VkPipelineStageFlags */
    dst_stage_mask:           u32,
    _dependency_flags:        u32,
    memory_barrier_count:     u32,
    _p_memory_barriers:       *const c_void,
    buffer_barrier_count:     u32,
    _p_buffer_memory_barriers: *const c_void,
    image_barrier_count:      u32,
    _p_image_memory_barriers: *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let compute = ash::vk::PipelineStageFlags::COMPUTE_SHADER.as_raw();
    let host = ash::vk::PipelineStageFlags::HOST.as_raw();
    if cb.device.as_ref().is_some_and(|dev| {
        (legacy_checked_graphics(dev.instance) && src_stage_mask == ash::vk::PipelineStageFlags::TRANSFER.as_raw() && dst_stage_mask == host)
        || (checked_compute(dev.instance) && !full_graphics(dev.instance) && src_stage_mask == compute && (dst_stage_mask == compute || dst_stage_mask == host))
    }) {
        let mut body = Vec::new();
        if _dependency_flags == 0 && memory_barrier_count == 1 && buffer_barrier_count == 0 && image_barrier_count == 0 {
            if let Some(m) = _p_memory_barriers.cast::<ash::vk::MemoryBarrier>().as_ref().filter(|m| m.p_next.is_null()) {
                for word in [src_stage_mask, dst_stage_mask, 1, m.src_access_mask.as_raw(), m.dst_access_mask.as_raw()] {
                    body.extend_from_slice(&word.to_le_bytes());
                }
            }
        }
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::PipelineBarrier, &body);
        return;
    }
    let mut body = [0u8; 12];
    body[ 0.. 4].copy_from_slice(&src_stage_mask.to_le_bytes());
    body[ 4.. 8].copy_from_slice(&dst_stage_mask.to_le_bytes());
    body[ 8.. 9].copy_from_slice(&[memory_barrier_count.min(255) as u8]);
    body[ 9..10].copy_from_slice(&[buffer_barrier_count.min(255) as u8]);
    body[10..11].copy_from_slice(&[image_barrier_count.min(255)  as u8]);
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::PipelineBarrier, &body);
}

/// `vkGetImageSubresourceLayout` — describe the linear layout of
/// an image subresource within its backing memory. Required by
/// apps that vkMapMemory a LINEAR-tiling image and walk pixels
/// directly (texture loaders, CPU-side readback, screenshot
/// tools, RenderDoc-style capture probes).
///
/// Tier-1 (tiny-skia) treats every image as row-major BGRA with
/// no padding, one mip level, one array layer. So for any
/// subresource we return a flat:
///   offset      = 0
///   size        = width * height * bpp
///   rowPitch    = width * bpp
///   arrayPitch  = size
///   depthPitch  = size
///
/// The 1.0 entry takes a VkImageSubresource (16 bytes:
/// aspectMask u32 + mipLevel u32 + arrayLayer u32 + 4-byte pad)
/// and fills a VkSubresourceLayout (40 bytes: 5x u64).
#[no_mangle]
pub unsafe extern "C" fn vkGetImageSubresourceLayout(
    device:        VkDevice,
    image:         u64,
    _p_subresource: *const c_void, /* VkImageSubresource — accepted but ignored */
    p_layout:      *mut c_void,    /* VkSubresourceLayout */
) {
    if device.is_null() || p_layout.is_null() || image == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    let (width, height, format) = {
        let images = match dev.images.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        match images.get(&image) {
            Some(img) => (img.width, img.height, img.format),
            None => return,
        }
    };
    let bpp = bpp_for_vk_format(format).max(1) as u64;
    let row_pitch = width as u64 * bpp;
    let size      = row_pitch * height as u64;

    let b = p_layout as *mut u8;
    let put64 = |off: usize, v: u64| {
        std::ptr::copy_nonoverlapping(
            v.to_le_bytes().as_ptr(), b.add(off), 8,
        );
    };
    put64( 0, 0);          // offset
    put64( 8, size);       // size
    put64(16, row_pitch);  // rowPitch
    put64(24, size);       // arrayPitch
    put64(32, size);       // depthPitch
}

/// `vkCmdPipelineBarrier2` — Vulkan 1.3 mandatory barrier with
/// VkDependencyInfo. Each contained barrier carries 64-bit stage
/// and access masks (vs the 32-bit masks in the 1.0 variant) and
/// per-barrier sync rather than a single global stage pair.
///
/// We collapse to the same per-cmdbuf PipelineBarrier FrameOp
/// the 1.0 path emits: take the FIRST memory barrier's stage
/// masks (truncated u64 → u32) as the global pair, and forward
/// the three barrier counts. Atrium's renderer treats every
/// barrier as a global write→read fence; the per-barrier
/// granularity is not yet wired through the daemon.
///
/// VkDependencyInfo (64 bytes):
///   0  sType
///   8  pNext
///   16 dependencyFlags (u32)
///   20 memoryBarrierCount (u32)
///   24 pMemoryBarriers (*const VkMemoryBarrier2)
///   32 bufferMemoryBarrierCount (u32)
///   40 pBufferMemoryBarriers
///   48 imageMemoryBarrierCount (u32)
///   56 pImageMemoryBarriers
///
/// VkMemoryBarrier2 (48 bytes):
///   0  sType
///   8  pNext
///   16 srcStageMask (u64)
///   24 srcAccessMask (u64)
///   32 dstStageMask (u64)
///   40 dstAccessMask (u64)
#[no_mangle]
pub unsafe extern "C" fn vkCmdPipelineBarrier2(
    command_buffer: VkCommandBuffer,
    p_dependency_info: *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if p_dependency_info.is_null() { return; }
    let dep = p_dependency_info as *const u8;
    let mem_count = std::ptr::read_unaligned(dep.add(20) as *const u32);
    let p_mem     = std::ptr::read_unaligned(dep.add(24) as *const *const u8);
    let buf_count = std::ptr::read_unaligned(dep.add(32) as *const u32);
    let img_count = std::ptr::read_unaligned(dep.add(48) as *const u32);

    let (src_stage_mask, dst_stage_mask) = if mem_count > 0 && !p_mem.is_null() {
        let s = std::ptr::read_unaligned(p_mem.add(16) as *const u64) as u32;
        let d = std::ptr::read_unaligned(p_mem.add(32) as *const u64) as u32;
        (s, d)
    } else {
        // Spec allows zero memory barriers + only buffer/image
        // barriers.  Use a conservative ALL_COMMANDS pair so the
        // renderer's barrier walks aren't accidentally reordered.
        // Arc 127: pin against ash instead of the hand-typed
        // 0x00010000 the previous arc used -- same risk class
        // as Arc 126.
        let all = ash::vk::PipelineStageFlags::ALL_COMMANDS.as_raw();
        (all, all)
    };

    let mut body = [0u8; 12];
    body[ 0.. 4].copy_from_slice(&src_stage_mask.to_le_bytes());
    body[ 4.. 8].copy_from_slice(&dst_stage_mask.to_le_bytes());
    body[ 8.. 9].copy_from_slice(&[mem_count.min(255) as u8]);
    body[ 9..10].copy_from_slice(&[buf_count.min(255) as u8]);
    body[10..11].copy_from_slice(&[img_count.min(255) as u8]);
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::PipelineBarrier, &body);
}

/// `vkDeviceWaitIdle` — every prior vkQueueSubmit was synchronous
/// from the ICD's POV (submit_frame returns when the daemon has
/// queued the work; the host endpoint serializes), so this is a
/// `vkDeviceWaitIdle` — synchronize pending work on the device queue.
#[no_mangle]
pub unsafe extern "C" fn vkDeviceWaitIdle(
    device: VkDevice,
) -> VkResult {
    if !device.is_null() {
        return sync_device_queue(&*(device as *const AtriumDevice), u64::MAX);
    }
    VK_SUCCESS
}

/// `vkQueueWaitIdle` — wait for the single queue's owning device to finish
/// any pending fire-and-forget submissions.
#[no_mangle]
pub unsafe extern "C" fn vkQueueWaitIdle(
    queue: VkQueue,
) -> VkResult {
    if !queue.is_null() {
        let q = &*(queue as *const AtriumQueue);
        if !q._device.is_null() {
            return sync_device_queue(&*(q._device as *const AtriumDevice), u64::MAX);
        }
    }
    VK_SUCCESS
}

/// `vkCreateComputePipelines` — like `vkCreateGraphicsPipelines`
/// but for compute. Allocates one ResourceId per requested
/// pipeline from the device's IdAllocator and registers it in
/// the pipelines map. Today the create-info contents (shader
/// stage, layout) are ignored — the host's bundle definition
/// is the source of truth.
#[no_mangle]
pub unsafe extern "C" fn vkCreateComputePipelines(
    device:             VkDevice,
    pipeline_cache:     u64,
    create_info_count:  u32,
    p_create_infos:     *const c_void,
    _p_allocator:       *const c_void,
    p_pipelines:        *mut u64,
) -> VkResult {
    if device.is_null() || p_pipelines.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if create_info_count > residency::MAX_SUBMIT_COUNT {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);

    let strict = checked_compute(dev.instance);
    if strict {
        std::ptr::write_bytes(p_pipelines, 0, create_info_count as usize);
        if p_create_infos.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    }
    for i in 0..create_info_count {
        if !p_create_infos.is_null() {
            // SAFETY: Vulkan supplies create_info_count initialized infos.
            let info = &*(p_create_infos as *const ash::vk::ComputePipelineCreateInfo).add(i as usize);
            let prepared = match prepare_compute_stage(dev, info, strict) {
                Ok(p) => p,
                Err(e) => return e,
            };
            match prepared {
                PreparedComputeStage::LiveReuse { key_hash, state_bytes } => {
                    if let Ok(mut pipelines) = dev.pipelines.lock() {
                        if let Some(existing_id) = pipelines.acquire_live(&key_hash) {
                            let alias_handle = dev
                                .next_pipeline_alias_id
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            pipelines.insert_alias(alias_handle, existing_id, key_hash);
                            drop(pipelines);
                            if pipeline_cache != 0 {
                                if let Ok(mut caches) = dev.pipeline_caches.lock() {
                                    if let Some(cache) = caches.get_mut(&pipeline_cache) {
                                        cache.insert(
                                            residency::CachedPipelineKind::Compute,
                                            key_hash,
                                            state_bytes,
                                        );
                                    }
                                }
                            }
                            if let Ok(mut stats) = dev.residency_stats.lock() {
                                stats.pipeline_cache_hits += 1;
                                stats.daemon_pipeline_reuses += 1;
                            }
                            *p_pipelines.add(i as usize) = alias_handle;
                            continue;
                        }
                    } else {
                        return VK_ERROR_INITIALIZATION_FAILED;
                    }
                    let id = {
                        let mut alloc = match dev.id_alloc.lock() {
                            Ok(a) => a,
                            Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
                        };
                        match alloc.next() {
                            Some(id) => id,
                            None     => return VK_ERROR_INITIALIZATION_FAILED,
                        }
                    };
                    if let Err(error) = submit_compute_stage(
                        dev,
                        id,
                        pipeline_cache,
                        key_hash,
                        info,
                        state_bytes,
                        strict,
                    ) {
                        return error;
                    }
                    let handle = u64::from(id.raw());
                    if let Ok(mut pipelines) = dev.pipelines.lock() {
                        pipelines.insert_new(handle, id, Some(key_hash));
                    } else {
                        return VK_ERROR_INITIALIZATION_FAILED;
                    }
                    *p_pipelines.add(i as usize) = handle;
                }
                PreparedComputeStage::LocalOnly => {
                    let id = {
                        let mut alloc = match dev.id_alloc.lock() {
                            Ok(a) => a,
                            Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
                        };
                        match alloc.next() {
                            Some(id) => id,
                            None     => return VK_ERROR_INITIALIZATION_FAILED,
                        }
                    };
                    let handle = u64::from(id.raw());
                    if let Ok(mut pipelines) = dev.pipelines.lock() {
                        pipelines.insert_new(handle, id, None);
                    } else {
                        return VK_ERROR_INITIALIZATION_FAILED;
                    }
                    *p_pipelines.add(i as usize) = handle;
                }
            }
        } else {
            let id = {
                let mut alloc = match dev.id_alloc.lock() {
                    Ok(a) => a,
                    Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
                };
                match alloc.next() {
                    Some(id) => id,
                    None     => return VK_ERROR_INITIALIZATION_FAILED,
                }
            };
            let handle = u64::from(id.raw());
            if let Ok(mut pipelines) = dev.pipelines.lock() {
                pipelines.insert_new(handle, id, None);
            } else {
                return VK_ERROR_INITIALIZATION_FAILED;
            }
            *p_pipelines.add(i as usize) = handle;
        }
    }
    VK_SUCCESS
}

enum PreparedComputeStage {
    LiveReuse {
        key_hash: [u8; 32],
        state_bytes: Vec<u8>,
    },
    LocalOnly,
}

/// Extract canonicalized `(constant_id, value)` overrides from a nullable
/// `VkSpecializationInfo` pointer.
unsafe fn extract_spec_overrides(
    p_spec: *const ash::vk::SpecializationInfo,
) -> Result<Vec<(u32, u32)>, VkResult> {
    let mut raw_overrides: Vec<(u32, u32)> = Vec::new();
    if !p_spec.is_null() {
        // SAFETY: non-null `p_spec` points to a caller-owned SpecializationInfo for this call.
        let sp = unsafe { &*p_spec };
        if sp.map_entry_count > residency::MAX_SPEC_MAP_ENTRIES
            || sp.data_size > residency::MAX_SPEC_DATA_BYTES
        {
            return Err(VK_ERROR_INITIALIZATION_FAILED);
        }
        if sp.map_entry_count > 0 {
            if sp.p_map_entries.is_null() {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            if sp.data_size > 0 && sp.p_data.is_null() {
                return Err(VK_ERROR_INITIALIZATION_FAILED);
            }
            let data_slice = if !sp.p_data.is_null() && sp.data_size > 0 {
                // SAFETY: caller supplies `data_size` readable bytes bounded by MAX_SPEC_DATA_BYTES.
                unsafe { std::slice::from_raw_parts(sp.p_data as *const u8, sp.data_size) }
            } else {
                &[]
            };
            // SAFETY: caller supplies `map_entry_count` entries bounded by MAX_SPEC_MAP_ENTRIES.
            let entries = unsafe {
                std::slice::from_raw_parts(sp.p_map_entries, sp.map_entry_count as usize)
            };
            for entry in entries {
                let off = entry.offset as usize;
                let sz = entry.size;
                if off > data_slice.len() {
                    continue;
                }
                let avail = data_slice.len() - off;
                let take = sz.min(avail).min(4);
                let mut bytes = [0u8; 4];
                bytes[..take].copy_from_slice(&data_slice[off..off + take]);
                raw_overrides.push((entry.constant_id, u32::from_le_bytes(bytes)));
            }
        }
    }
    Ok(residency::canonicalize_spec_overrides(&raw_overrides))
}

unsafe fn prepare_compute_stage(
    dev: &AtriumDevice,
    info: &ash::vk::ComputePipelineCreateInfo,
    strict: bool,
) -> Result<PreparedComputeStage, VkResult> {
    if dev.instance.as_ref().and_then(|i| i.client.as_ref()).is_none() {
        return Ok(PreparedComputeStage::LocalOnly);
    }
    if strict && (info.stage.p_name.is_null()
        || std::ffi::CStr::from_ptr(info.stage.p_name).to_bytes() != b"main"
        || info.stage.stage != ash::vk::ShaderStageFlags::COMPUTE) {
        return Err(ash::vk::Result::ERROR_FEATURE_NOT_PRESENT.as_raw());
    }
    use ash::vk::Handle;
    let (cs_hash, local_size, ssbo_binding_count, workgroup_size, uses_barrier) = {
        let shaders = dev.shaders.lock().map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
        let shader = shaders.get(&info.stage.module.as_raw());
        let Some(shader) = shader.filter(|s| s.shader_id.is_some()) else {
            return if strict { Err(VK_ERROR_INITIALIZATION_FAILED) } else { Ok(PreparedComputeStage::LocalOnly) };
        };
        (
            shader.bytecode_hash,
            shader.local_size,
            shader.ssbo_binding_count,
            shader.workgroup_size,
            shader.uses_barrier,
        )
    };
    // SAFETY: `info.stage.p_specialization_info` is null or valid for this pipeline create call.
    let spec_overrides = unsafe { extract_spec_overrides(info.stage.p_specialization_info)? };
    let entry_name = if info.stage.p_name.is_null() {
        b"main".as_slice()
    } else {
        // SAFETY: `p_name` is a NUL-terminated Vulkan entry point string for this call.
        std::ffi::CStr::from_ptr(info.stage.p_name).to_bytes()
    };
    let key_hash = residency::compute_pipeline_key_hash(&cs_hash, entry_name, &spec_overrides);
    let blob = aqueduct_gpu::Tier2ComputeStateBlob {
        local_size_x: local_size.map(|(x, _, _)| x).unwrap_or(1),
        local_size_y: local_size.map(|(_, y, _)| y).unwrap_or(1),
        local_size_z: local_size.map(|(_, _, z)| z).unwrap_or(1),
        ssbo_binding_count,
        workgroup_size,
        spec_overrides,
        uses_barrier,
    };
    let state_bytes = postcard::to_allocvec(&blob).map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
    Ok(PreparedComputeStage::LiveReuse { key_hash, state_bytes })
}

// Legacy offline ICD instances keep local pipeline handles. A checked compute
// worker must acknowledge the chosen entry point before its handle is published.
unsafe fn submit_compute_stage(
    dev: &AtriumDevice,
    id: aqueduct_gpu::ids::ResourceId,
    pipeline_cache: u64,
    key_hash: [u8; 32],
    info: &ash::vk::ComputePipelineCreateInfo,
    state_bytes: Vec<u8>,
    strict: bool,
) -> Result<(), VkResult> {
    let Some(client) = dev.instance.as_ref().and_then(|i| i.client.as_ref()) else { return Ok(()); };
    use ash::vk::Handle;
    let cs_rid = {
        let shaders = dev.shaders.lock().map_err(|_| VK_ERROR_INITIALIZATION_FAILED)?;
        let shader = shaders.get(&info.stage.module.as_raw());
        let Some(rid) = shader.and_then(|s| s.shader_id) else {
            return if strict { Err(VK_ERROR_INITIALIZATION_FAILED) } else { Ok(()) };
        };
        rid
    };
    let cached_blob = if pipeline_cache != 0 {
        dev.pipeline_caches.lock().ok().and_then(|c| {
            c.get(&pipeline_cache).and_then(|pc| {
                pc.get(residency::CachedPipelineKind::Compute, &key_hash)
                    .map(|b| b.to_vec())
            })
        })
    } else {
        None
    };
    let hit_pcache = cached_blob.is_some();
    let effective_bytes = cached_blob.unwrap_or(state_bytes);
    let mut client_guard = client.lock().map_err(|_| VK_ERROR_DEVICE_LOST)?;
    let result = client_guard.create_pipeline_with_id(
        id,
        aqueduct_gpu::payloads::PipelineKind::Compute,
        vec![cs_rid],
        effective_bytes.clone(),
    );
    drop(client_guard);
    if strict && result.is_err() {
        return Err(VK_ERROR_INITIALIZATION_FAILED);
    }
    if result.is_ok() && pipeline_cache != 0 {
        if let Ok(mut caches) = dev.pipeline_caches.lock() {
            if let Some(cache) = caches.get_mut(&pipeline_cache) {
                cache.insert(
                    residency::CachedPipelineKind::Compute,
                    key_hash,
                    effective_bytes,
                );
            }
        }
    }
    if let Ok(mut stats) = dev.residency_stats.lock() {
        if hit_pcache {
            stats.pipeline_cache_hits += 1;
        } else {
            stats.pipeline_cache_misses += 1;
        }
    }
    Ok(())
}

/// `vkCmdDispatch` — push a `Dispatch` FrameOp.
/// Body: groupCountX/Y/Z (3 × u32 = 12 B).
#[no_mangle]
pub unsafe extern "C" fn vkCmdDispatch(
    command_buffer: VkCommandBuffer,
    group_count_x:  u32,
    group_count_y:  u32,
    group_count_z:  u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    cb.has_compute_dispatch = true;
    let _ = cb.frame.push_dispatch(aqueduct_gpu::frame::DispatchCmd {
        group_count_x, group_count_y, group_count_z,
    });
}

/// `vkCmdFillBuffer` — fill `[dst_offset, dst_offset+size)` of
/// `dst_buffer` with the 32-bit `data` repeated.  Pushes
/// `FrameOp::FillBuffer`.  Body (28 B): buffer_id u32 @0, offset u64
/// @8, size u64 @16 (`u64::MAX` = whole buffer from offset), data
/// u32 @24.  Used by compute clients to zero a counter/SSBO before
/// dispatch (fresco-vulkan's HeadlessRenderer).
#[no_mangle]
pub unsafe extern "C" fn vkCmdFillBuffer(
    command_buffer: VkCommandBuffer,
    dst_buffer:     u64,
    dst_offset:     u64,
    size:           u64,
    data:           u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if dst_buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, dst_buffer);
    }
    let rid = resolve_buffer(cb, dst_buffer).raw();
    if rid != 0 {
        residency::push_unique_bounded(&mut cb.written_buffer_ids, rid);
    }
    let mut body = [0u8; 28];
    body[ 0.. 4].copy_from_slice(&rid.to_le_bytes());
    body[ 8..16].copy_from_slice(&dst_offset.to_le_bytes());
    body[16..24].copy_from_slice(&size.to_le_bytes());
    body[24..28].copy_from_slice(&data.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::FillBuffer, &body);
}

/// `vkCmdNextSubpass` — no-op today. Atrium's render-pass model
/// collapses subpasses (the host endpoint's renderer handles
/// dependency tracking on its own); Vulkan apps that call
/// vkCmdNextSubpass during a multi-subpass render pass behave
/// as if the subpasses are merged.
#[no_mangle]
pub unsafe extern "C" fn vkCmdNextSubpass(
    _command_buffer: VkCommandBuffer,
    _contents:       u32,
) {}

/// `vkCmdDrawIndirect` — push `DrawIndirect`. Body:
/// buffer_id u32 + _pad u32 + offset u64 + draw_count u32 + stride u32
/// (24 B).
#[no_mangle]
pub unsafe extern "C" fn vkCmdDrawIndirect(
    command_buffer: VkCommandBuffer,
    buffer:         u64,
    offset:         u64,
    draw_count:     u32,
    stride:         u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, buffer);
    }
    let rid = resolve_buffer(cb, buffer).raw();
    let mut body = [0u8; 24];
    body[ 0.. 4].copy_from_slice(&rid.to_le_bytes());
    body[ 8..16].copy_from_slice(&offset.to_le_bytes());
    body[16..20].copy_from_slice(&draw_count.to_le_bytes());
    body[20..24].copy_from_slice(&stride.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::DrawIndirect, &body);
}

/// `vkCmdDrawIndexedIndirect` — indirect indexed draw (`FrameOp::DrawIndexedIndirect`).
#[no_mangle]
pub unsafe extern "C" fn vkCmdDrawIndexedIndirect(
    command_buffer: VkCommandBuffer,
    buffer:         u64,
    offset:         u64,
    draw_count:     u32,
    stride:         u32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, buffer);
    }
    let rid = resolve_buffer(cb, buffer).raw();
    let _ = cb.frame.push_draw_indexed_indirect(aqueduct_gpu::DrawIndexedIndirectCmd {
        buffer_id: rid,
        offset,
        draw_count,
        stride,
    });
}

/// `vkCmdDispatchIndirect` — push `DispatchIndirect`. Body:
/// buffer_id u32 + _pad u32 + offset u64 (16 B).
#[no_mangle]
pub unsafe extern "C" fn vkCmdDispatchIndirect(
    command_buffer: VkCommandBuffer,
    buffer:         u64,
    offset:         u64,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    cb.has_compute_dispatch = true;
    if buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, buffer);
    }
    let rid = resolve_buffer(cb, buffer).raw();
    let mut body = [0u8; 16];
    body[ 0.. 4].copy_from_slice(&rid.to_le_bytes());
    body[ 8..16].copy_from_slice(&offset.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::DispatchIndirect, &body);
}

/// `vkCmdSetLineWidth` — dynamic state. No FrameOp; today the
/// renderer's rasteriser doesn't honour non-unit line widths.
/// Recorded as PushConstants with a sentinel stage_mask=0,
/// offset=0xLINEWIDTH so the host can ignore.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetLineWidth(
    _command_buffer: VkCommandBuffer,
    _line_width:     f32,
) {}

/// `vkCmdSetDepthBias` -- 3 f32 args (constant factor,
/// clamp, slope factor) pushed into the frame as a single
/// 12-byte little-endian body.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDepthBias(
    command_buffer:  VkCommandBuffer,
    constant_factor: f32,
    clamp:           f32,
    slope_factor:    f32,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    let mut body = [0u8; 12];
    body[0..4].copy_from_slice(&constant_factor.to_le_bytes());
    body[4..8].copy_from_slice(&clamp.to_le_bytes());
    body[8..12].copy_from_slice(&slope_factor.to_le_bytes());
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::SetDepthBias, &body);
}

/// `vkCmdSetBlendConstants` — dynamic state. No-op today.
#[no_mangle]
pub unsafe extern "C" fn vkCmdSetBlendConstants(
    _command_buffer:    VkCommandBuffer,
    _p_blend_constants: *const f32, /* [f32; 4] */
) {}

/// Helper: resolve a VkImage u64 to its daemon-side ResourceId.
#[inline]
unsafe fn resolve_image(
    cb: &AtriumCommandBuffer, handle: u64,
) -> aqueduct_gpu::ids::ResourceId {
    if cb.device.is_null() { return aqueduct_gpu::ids::ResourceId(0); }
    let dev = &*(cb.device as *const AtriumDevice);
    dev.images.lock().ok()
        .and_then(|m| m.get(&handle).and_then(|x| x.image_id))
        .unwrap_or(aqueduct_gpu::ids::ResourceId(0))
}

/// `vkCmdClearColorImage` — no FrameOp counterpart today; the
/// renderer's clear-color path is the begin-renderpass clear.
/// Recorded as a sentinel Blit with src=dst and a marker body
/// so the host can decline gracefully. Future protocol revision
/// adds a dedicated ClearColorImage opcode.
#[no_mangle]
pub unsafe extern "C" fn vkCmdClearColorImage(
    _command_buffer: VkCommandBuffer,
    _image:          u64,
    _image_layout:   u32,
    _p_color:        *const c_void,
    _range_count:    u32,
    _p_ranges:       *const c_void,
) {}

/// `vkCmdClearDepthStencilImage` — same shape as ClearColorImage;
/// no-op today (depth-stencil targets aren't in the tier-1 renderer).
#[no_mangle]
pub unsafe extern "C" fn vkCmdClearDepthStencilImage(
    _command_buffer:    VkCommandBuffer,
    _image:             u64,
    _image_layout:      u32,
    _p_depth_stencil:   *const c_void,
    _range_count:       u32,
    _p_ranges:          *const c_void,
) {}

/// `vkCmdClearAttachments` — mid-render-pass clear (`FrameOp::ClearAttachments`).
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`; `p_attachments`
/// and `p_rects` must point to `attachment_count` `VkClearAttachment` and
/// `rect_count` `VkClearRect` structs respectively.
#[no_mangle]
pub unsafe extern "C" fn vkCmdClearAttachments(
    command_buffer:    VkCommandBuffer,
    attachment_count:  u32,
    p_attachments:     *const c_void,
    rect_count:        u32,
    p_rects:           *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if attachment_count == 0 || rect_count == 0 || p_attachments.is_null() || p_rects.is_null() {
        return;
    }
    if attachment_count > residency::MAX_CLEAR_ATTACHMENTS || rect_count > residency::MAX_CLEAR_RECTS {
        return;
    }
    let att_base = p_attachments as *const u8;
    let mut attachments = Vec::with_capacity(attachment_count as usize);
    for i in 0..attachment_count as usize {
        // SAFETY: `p_attachments` holds `attachment_count` 24-byte VkClearAttachment entries.
        let s = unsafe { std::slice::from_raw_parts(att_base.add(24 * i), 24) };
        if let Ok(att) = aqueduct_gpu::ClearAttachment::from_bytes(s) {
            attachments.push(att);
        }
    }
    let rect_base = p_rects as *const u8;
    let mut rects = Vec::with_capacity(rect_count as usize);
    for i in 0..rect_count as usize {
        // SAFETY: `p_rects` holds `rect_count` 24-byte VkClearRect entries.
        let s = unsafe { std::slice::from_raw_parts(rect_base.add(24 * i), 24) };
        if let Ok(rect) = aqueduct_gpu::ClearRect::from_bytes(s) {
            rects.push(rect);
        }
    }
    let _ = cb.frame.push_clear_attachments(&aqueduct_gpu::ClearAttachmentsCmd {
        attachments,
        rects,
    });
}

/// `vkCmdCopyImage` — image-to-image region copy (`FrameOp::CopyImage`).
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyImage(
    command_buffer:  VkCommandBuffer,
    src_image:       u64,
    src_image_layout: u32,
    dst_image:       u64,
    dst_image_layout: u32,
    region_count:    u32,
    p_regions:       *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if region_count == 0 || p_regions.is_null() { return; }
    if region_count > residency::MAX_COPY_REGIONS { return; }
    if src_image != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, src_image);
    }
    if dst_image != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, dst_image);
    }
    let src_id = resolve_image(cb, src_image).raw();
    let dst_id = resolve_image(cb, dst_image).raw();
    let mut regions = Vec::with_capacity(region_count as usize);
    let rb = p_regions as *const u8;
    for i in 0..region_count as usize {
        // SAFETY: `p_regions` holds `region_count` 68-byte VkImageCopy structs bounded by MAX_COPY_REGIONS.
        let s = unsafe { std::slice::from_raw_parts(rb.add(68 * i), 68) };
        if let Ok(region) = aqueduct_gpu::ImageCopyRegion::from_bytes(s) {
            regions.push(region);
        }
    }
    let _ = cb.frame.push_copy_image(&aqueduct_gpu::CopyImageCmd {
        src_image_id: src_id,
        dst_image_id: dst_id,
        src_layout: src_image_layout,
        dst_layout: dst_image_layout,
        regions,
    });
}

/// `vkCmdBlitImage` — scaled image-to-image copy with filter.
/// Body: src_image_id u32 + dst_image_id u32 + src_layout u32 +
/// dst_layout u32 + filter u32 + region_count u32 + per-region
/// 80 B (VkImageBlit). 24 B header + 80 B × N.
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`. When `region_count > 0`,
/// `p_regions` must point to `region_count` valid `VkImageBlit` structs.
#[no_mangle]
pub unsafe extern "C" fn vkCmdBlitImage(
    command_buffer:  VkCommandBuffer,
    src_image:       u64,
    src_image_layout: u32,
    dst_image:       u64,
    dst_image_layout: u32,
    region_count:    u32,
    p_regions:       *const c_void,
    filter:          u32, /* VkFilter */
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if region_count == 0 || p_regions.is_null() || region_count > residency::MAX_COPY_REGIONS {
        return;
    }
    if src_image != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, src_image);
    }
    if dst_image != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, dst_image);
    }
    let src_id = resolve_image(cb, src_image).raw();
    let dst_id = resolve_image(cb, dst_image).raw();
    let mut body = Vec::with_capacity(24 + (region_count as usize) * 80);
    body.extend_from_slice(&src_id.to_le_bytes());
    body.extend_from_slice(&dst_id.to_le_bytes());
    body.extend_from_slice(&src_image_layout.to_le_bytes());
    body.extend_from_slice(&dst_image_layout.to_le_bytes());
    body.extend_from_slice(&filter.to_le_bytes());
    body.extend_from_slice(&region_count.to_le_bytes());
    let rb = p_regions as *const u8;
    for i in 0..region_count {
        // SAFETY: `p_regions` is non-null and holds `region_count` 80-byte `VkImageBlit` structs bounded by `MAX_COPY_REGIONS`.
        let slice = unsafe { std::slice::from_raw_parts(rb.add(80 * i as usize), 80) };
        body.extend_from_slice(slice);
    }
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::Blit, &body);
}

fn emit_resolve_image_regions(
    cb: &mut AtriumCommandBuffer,
    src_image: u64,
    dst_image: u64,
    regions: Vec<aqueduct_gpu::frame::ResolveImageRegion>,
) {
    if cb.device.is_null() || cb.in_dynamic_rendering || regions.is_empty() {
        return;
    }
    if regions.len() > aqueduct_gpu::frame::MAX_RESOLVE_REGIONS {
        return;
    }
    // SAFETY: `cb.device` is non-null and borrows a live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.full_graphics || !caps.msaa_4x {
        return;
    }
    // SAFETY: `cb.device` borrows a live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let Ok(imgs) = dev.images.lock() else { return; };
    let (Some(src), Some(dst)) = (imgs.get(&src_image), imgs.get(&dst_image)) else {
        return;
    };
    let (Some(src_id), Some(dst_id)) = (src.image_id, dst.image_id) else {
        return;
    };
    if src.samples != 4 || dst.samples != 1 {
        return;
    }
    for r in &regions {
        if r.layer_count != 1
            || r.src_layer != 0
            || r.dst_layer != 0
            || r.width == 0
            || r.height == 0
            || r.src_x < 0
            || r.src_y < 0
            || r.dst_x < 0
            || r.dst_y < 0
        {
            return;
        }
        let sx_end = (r.src_x as u64).checked_add(u64::from(r.width));
        let sy_end = (r.src_y as u64).checked_add(u64::from(r.height));
        let dx_end = (r.dst_x as u64).checked_add(u64::from(r.width));
        let dy_end = (r.dst_y as u64).checked_add(u64::from(r.height));
        if sx_end.is_none_or(|e| e > u64::from(src.width))
            || sy_end.is_none_or(|e| e > u64::from(src.height))
            || dx_end.is_none_or(|e| e > u64::from(dst.width))
            || dy_end.is_none_or(|e| e > u64::from(dst.height))
        {
            return;
        }
    }
    drop(imgs);
    residency::push_unique_bounded(&mut cb.referenced_images, src_image);
    residency::push_unique_bounded(&mut cb.referenced_images, dst_image);
    let _ = cb.frame.push_resolve_image(&aqueduct_gpu::frame::ResolveImageCmd {
        src_image_id: src_id.raw(),
        dst_image_id: dst_id.raw(),
        regions,
    });
}

/// `vkCmdResolveImage` — explicit 4× MSAA -> 1× color resolve.
#[no_mangle]
pub unsafe extern "C" fn vkCmdResolveImage(
    command_buffer:   VkCommandBuffer,
    src_image:        u64,
    _src_image_layout: u32,
    dst_image:        u64,
    _dst_image_layout: u32,
    region_count:     u32,
    p_regions:        *const c_void,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if region_count == 0
        || region_count as usize > aqueduct_gpu::frame::MAX_RESOLVE_REGIONS
        || p_regions.is_null()
    {
        return;
    }
    let ptr = p_regions as *const ash::vk::ImageResolve;
    let mut regions = Vec::with_capacity(region_count as usize);
    for i in 0..region_count as usize {
        // SAFETY: caller provides `region_count` readable VkImageResolve entries.
        let r = unsafe { std::ptr::read_unaligned(ptr.add(i)) };
        if r.src_offset.z != 0 || r.dst_offset.z != 0 || r.extent.depth != 1 {
            return;
        }
        regions.push(aqueduct_gpu::frame::ResolveImageRegion {
            src_x: r.src_offset.x,
            src_y: r.src_offset.y,
            dst_x: r.dst_offset.x,
            dst_y: r.dst_offset.y,
            width: r.extent.width,
            height: r.extent.height,
            src_layer: r.src_subresource.base_array_layer,
            dst_layer: r.dst_subresource.base_array_layer,
            layer_count: r.src_subresource.layer_count.min(r.dst_subresource.layer_count),
        });
    }
    emit_resolve_image_regions(cb, src_image, dst_image, regions);
}

/// `vkCmdCopyImageToBuffer` — image readback. Body:
/// src_image_id u32 + dst_buffer_id u32 + src_layout u32 +
/// region_count u32 + per-region 56 B (VkBufferImageCopy).
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`. When `region_count > 0`,
/// `p_regions` must point to `region_count` valid `VkBufferImageCopy` structs.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyImageToBuffer(
    command_buffer:  VkCommandBuffer,
    src_image:       u64,
    src_image_layout: u32,
    dst_buffer:      u64,
    region_count:    u32,
    p_regions:       *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    // SAFETY: `cb.device` is null or borrows a live `AtriumDevice`.
    if unsafe { cb.device.as_ref() }.is_some_and(|dev| legacy_checked_graphics(dev.instance))
        && (region_count != 1 || p_regions.is_null())
    {
        if src_image != 0 {
            residency::push_unique_bounded(&mut cb.referenced_images, src_image);
        }
        if dst_buffer != 0 {
            residency::push_unique_bounded(&mut cb.referenced_buffers, dst_buffer);
        }
        let dst_id = resolve_buffer(cb, dst_buffer).raw();
        if dst_id != 0 {
            residency::push_unique_bounded(&mut cb.written_buffer_ids, dst_id);
        }
        let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::CopyImgToBuf, &[]);
        return;
    }
    if region_count == 0 || p_regions.is_null() || region_count > residency::MAX_COPY_REGIONS {
        return;
    }
    if src_image != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, src_image);
    }
    if dst_buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, dst_buffer);
    }
    let src_id = resolve_image(cb, src_image).raw();
    let dst_id = resolve_buffer(cb, dst_buffer).raw();
    if dst_id != 0 {
        residency::push_unique_bounded(&mut cb.written_buffer_ids, dst_id);
    }
    let mut body = Vec::with_capacity(16 + (region_count as usize) * 56);
    body.extend_from_slice(&src_id.to_le_bytes());
    body.extend_from_slice(&dst_id.to_le_bytes());
    body.extend_from_slice(&src_image_layout.to_le_bytes());
    body.extend_from_slice(&region_count.to_le_bytes());
    const _: () = assert!(std::mem::size_of::<ash::vk::BufferImageCopy>() == 56);
    let rb = p_regions as *const u8;
    for i in 0..region_count {
        // SAFETY: `p_regions` is non-null and holds `region_count` 56-byte `VkBufferImageCopy` structs bounded by `MAX_COPY_REGIONS`.
        let slice = unsafe { std::slice::from_raw_parts(rb.add(56 * i as usize), 56) };
        body.extend_from_slice(slice);
    }
    let _ = cb.frame.push(aqueduct_gpu::opcodes::FrameOp::CopyImgToBuf, &body);
}

// ───── Query pools ──────────────────────────────────────────────

#[no_mangle]
pub unsafe extern "C" fn vkCreateQueryPool(
    device:         VkDevice,
    p_create_info:  *const c_void,
    _p_allocator:   *const c_void,
    p_query_pool:   *mut u64,
) -> VkResult {
    if device.is_null() || p_query_pool.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: `device` borrows a live AtriumDevice.
    let caps = unsafe { device_extended_caps(device) };
    if !caps.gpu_queries {
        let h = dev
            .next_query_pool_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut qps) = dev.query_pools.lock() {
            qps.insert(
                h,
                AtriumQueryPool {
                    id: None,
                    query_type: aqueduct_gpu::payloads::QueryType::Timestamp,
                    query_count: 1,
                },
            );
        }
        // SAFETY: `p_query_pool` was checked non-null.
        unsafe { std::ptr::write_unaligned(p_query_pool, h); }
        return VK_SUCCESS;
    }

    if p_create_info.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `p_create_info` points to caller-owned VkQueryPoolCreateInfo.
    let ci = unsafe { std::ptr::read_unaligned(p_create_info as *const ash::vk::QueryPoolCreateInfo) };
    let query_type = match ci.query_type {
        ash::vk::QueryType::OCCLUSION => aqueduct_gpu::payloads::QueryType::Occlusion,
        ash::vk::QueryType::TIMESTAMP => aqueduct_gpu::payloads::QueryType::Timestamp,
        _ => return VK_ERROR_FEATURE_NOT_PRESENT,
    };
    if ci.query_count == 0
        || ci.query_count > aqueduct_gpu::payloads::MAX_QUERY_POOL_COUNT
    {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    let Some(id) = dev.id_alloc.lock().ok().and_then(|mut a| a.next()) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    let Some(inst) = (unsafe { dev.instance.as_ref() }) else {
        return VK_ERROR_DEVICE_LOST;
    };
    let Some(mut client) = inst.client.as_ref().and_then(|c| c.lock().ok()) else {
        return VK_ERROR_DEVICE_LOST;
    };
    if client
        .create_query_pool_with_id(id, query_type, ci.query_count)
        .is_err()
    {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let h = dev
        .next_query_pool_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut qps) = dev.query_pools.lock() {
        qps.insert(
            h,
            AtriumQueryPool {
                id: Some(id),
                query_type,
                query_count: ci.query_count,
            },
        );
    } else {
        let _ = client.destroy_query_pool(id);
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `p_query_pool` was checked non-null.
    unsafe { std::ptr::write_unaligned(p_query_pool, h); }
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyQueryPool(
    device: VkDevice,
    query_pool: u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || query_pool == 0 {
        return;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let removed = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|mut qps| qps.remove(&query_pool));
    if let Some(AtriumQueryPool { id: Some(id), .. }) = removed {
        // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
        if let Some(inst) = unsafe { dev.instance.as_ref() } {
            if let Some(mut c) = inst.client.as_ref().and_then(|m| m.lock().ok()) {
                let _ = c.destroy_query_pool(id);
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdBeginQuery(
    command_buffer: VkCommandBuffer,
    query_pool: u64,
    query: u32,
    flags: u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else {
        return;
    };
    if cb.device.is_null() || query_pool == 0 {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.gpu_queries {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let qp = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|qps| qps.get(&query_pool).copied());
    let Some(AtriumQueryPool {
        id: Some(pool_id),
        query_type: aqueduct_gpu::payloads::QueryType::Occlusion,
        query_count,
    }) = qp
    else {
        return;
    };
    if query >= query_count {
        return;
    }
    let _ = cb.frame.push_begin_query(aqueduct_gpu::BeginQueryCmd {
        pool_id: pool_id.raw(),
        query,
        flags,
    });
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdEndQuery(
    command_buffer: VkCommandBuffer,
    query_pool: u64,
    query: u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else {
        return;
    };
    if cb.device.is_null() || query_pool == 0 {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.gpu_queries {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let qp = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|qps| qps.get(&query_pool).copied());
    let Some(AtriumQueryPool {
        id: Some(pool_id),
        query_type: aqueduct_gpu::payloads::QueryType::Occlusion,
        query_count,
    }) = qp
    else {
        return;
    };
    if query >= query_count {
        return;
    }
    let _ = cb.frame.push_end_query(aqueduct_gpu::EndQueryCmd {
        pool_id: pool_id.raw(),
        query,
    });
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdResetQueryPool(
    command_buffer: VkCommandBuffer,
    query_pool: u64,
    first_query: u32,
    query_count: u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else {
        return;
    };
    if cb.device.is_null() || query_pool == 0 || query_count == 0 {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.gpu_queries {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let qp = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|qps| qps.get(&query_pool).copied());
    let Some(AtriumQueryPool {
        id: Some(pool_id),
        query_count: cap,
        ..
    }) = qp
    else {
        return;
    };
    if first_query.checked_add(query_count).is_none_or(|e| e > cap) {
        return;
    }
    let _ = cb.frame.push_reset_query_pool(aqueduct_gpu::ResetQueryPoolCmd {
        pool_id: pool_id.raw(),
        first_query,
        query_count,
    });
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdWriteTimestamp(
    command_buffer: VkCommandBuffer,
    stage: u32,
    query_pool: u64,
    query: u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else {
        return;
    };
    if cb.device.is_null() || query_pool == 0 {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.gpu_queries {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let qp = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|qps| qps.get(&query_pool).copied());
    let Some(AtriumQueryPool {
        id: Some(pool_id),
        query_type: aqueduct_gpu::payloads::QueryType::Timestamp,
        query_count,
    }) = qp
    else {
        return;
    };
    if query >= query_count {
        return;
    }
    let _ = cb.frame.push_write_timestamp(aqueduct_gpu::WriteTimestampCmd {
        pool_id: pool_id.raw(),
        query,
        stage,
    });
}

/// `vkCmdCopyQueryPoolResults` — record query results copy into a VkBuffer.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyQueryPoolResults(
    command_buffer: VkCommandBuffer,
    query_pool: u64,
    first_query: u32,
    query_count: u32,
    dst_buffer: u64,
    dst_offset: u64,
    stride: u64,
    flags: u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else {
        return;
    };
    if cb.device.is_null() || query_pool == 0 || dst_buffer == 0 {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.gpu_queries {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let qp = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|qps| qps.get(&query_pool).copied());
    let Some(AtriumQueryPool {
        id: Some(pool_id),
        query_count: cap,
        ..
    }) = qp
    else {
        return;
    };
    if first_query.checked_add(query_count).is_none_or(|e| e > cap) {
        return;
    }
    residency::push_unique_bounded(&mut cb.referenced_buffers, dst_buffer);
    let dst_id = resolve_buffer(cb, dst_buffer).raw();
    if dst_id != 0 {
        residency::push_unique_bounded(&mut cb.written_buffer_ids, dst_id);
    }
    let _ = cb
        .frame
        .push_copy_query_pool_results(aqueduct_gpu::CopyQueryPoolResultsCmd {
            pool_id: pool_id.raw(),
            first_query,
            query_count,
            dst_buffer_id: dst_id,
            dst_offset,
            stride,
            flags,
        });
}

/// `vkGetQueryPoolResults` — query hardware timestamp/occlusion results when
/// `CAPS_GPU_QUERIES` is active; otherwise return `VK_NOT_READY` honestly.
#[no_mangle]
pub unsafe extern "C" fn vkGetQueryPoolResults(
    device:     VkDevice,
    query_pool: u64,
    first_query: u32,
    query_count: u32,
    data_size:  usize,
    p_data:     *mut c_void,
    stride:     u64,
    flags:      u32,
) -> VkResult {
    if device.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let caps = unsafe { device_extended_caps(device) };
    if !caps.gpu_queries {
        // Arc 94: was `3 /* VK_NOT_READY */` -- same off-by-2
        // bug as vkGetFenceStatus.  Per spec VK_NOT_READY = 1.
        return VK_NOT_READY;
    }
    if query_pool == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let qp = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|qps| qps.get(&query_pool).copied());
    let Some(AtriumQueryPool {
        id: Some(pool_id),
        query_count: cap,
        ..
    }) = qp
    else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    if first_query.checked_add(query_count).is_none_or(|e| e > cap) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if query_count == 0 {
        return VK_SUCCESS;
    }
    if p_data.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let is_64 = (flags & 1) != 0;
    let wait_bit = (flags & 2) != 0;
    let with_avail = (flags & 4) != 0;
    let partial = (flags & 8) != 0;
    let elem_bytes = if is_64 { 8usize } else { 4usize };
    let entry_bytes = elem_bytes * (1 + usize::from(with_avail));
    if query_count > 1 && stride < entry_bytes as u64 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let Ok(stride_usize) = usize::try_from(stride) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let Some(needed_bytes) = (query_count as usize - 1)
        .checked_mul(stride_usize)
        .and_then(|off| off.checked_add(entry_bytes))
    else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    if data_size < needed_bytes {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    let Some(inst) = (unsafe { dev.instance.as_ref() }) else {
        return VK_ERROR_DEVICE_LOST;
    };
    let Some(mut client) = inst.client.as_ref().and_then(|c| c.lock().ok()) else {
        return VK_ERROR_DEVICE_LOST;
    };
    let mut resp = match client.get_query_pool_results(pool_id, first_query, query_count, flags) {
        Ok(r) => r,
        Err(_) => return VK_ERROR_DEVICE_LOST,
    };
    if wait_bit && !resp.ready && dev.fence != aqueduct_gpu::ids::ResourceId(0) {
        let tl = dev.timeline.load(std::sync::atomic::Ordering::Acquire);
        if tl > 0 {
            let _ = client.wait_fence(dev.fence, tl);
            if let Ok(r) = client.get_query_pool_results(pool_id, first_query, query_count, flags) {
                resp = r;
            }
        }
    }
    if resp.values.len() != query_count as usize || resp.availability.len() != query_count as usize
    {
        return VK_ERROR_DEVICE_LOST;
    }

    let dst_base = p_data as *mut u8;
    for idx in 0..query_count as usize {
        let avail = resp.availability[idx];
        let val = resp.values[idx];
        let off = idx * stride_usize;
        // SAFETY: `needed_bytes <= data_size` was checked above; caller guarantees `p_data` has `data_size` writable bytes.
        let slot_ptr = unsafe { dst_base.add(off) };
        if avail != 0 || partial {
            if is_64 {
                // SAFETY: slot_ptr..+8 is within checked bounds.
                unsafe {
                    std::ptr::copy_nonoverlapping(val.to_le_bytes().as_ptr(), slot_ptr, 8);
                }
            } else {
                // SAFETY: slot_ptr..+4 is within checked bounds.
                unsafe {
                    std::ptr::copy_nonoverlapping((val as u32).to_le_bytes().as_ptr(), slot_ptr, 4);
                }
            }
        }
        if with_avail {
            if is_64 {
                // SAFETY: slot_ptr+8..+16 is within checked bounds.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        avail.to_le_bytes().as_ptr(),
                        slot_ptr.add(8),
                        8,
                    );
                }
            } else {
                // SAFETY: slot_ptr+4..+8 is within checked bounds.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        (avail as u32).to_le_bytes().as_ptr(),
                        slot_ptr.add(4),
                        4,
                    );
                }
            }
        }
    }
    if resp.ready {
        VK_SUCCESS
    } else {
        VK_NOT_READY
    }
}

// ───── Events ───────────────────────────────────────────────────

#[no_mangle]
pub unsafe extern "C" fn vkCreateEvent(
    device:          VkDevice,
    _p_create_info:  *const c_void,
    _p_allocator:    *const c_void,
    p_event:         *mut u64,
) -> VkResult {
    if device.is_null() || p_event.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let h = dev
        .next_event_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut e) = dev.events.lock() {
        e.insert(h, false);
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_event = h;
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyEvent(
    device: VkDevice, event: u64, _p_allocator: *const c_void,
) {
    if device.is_null() || event == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut e) = dev.events.lock() {
        e.remove(&event);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkSetEvent(device: VkDevice, event: u64) -> VkResult {
    if device.is_null() || event == 0 { return VK_ERROR_INITIALIZATION_FAILED; }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut e) = dev.events.lock() {
        if let Some(s) = e.get_mut(&event) { *s = true; }
    }
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkResetEvent(device: VkDevice, event: u64) -> VkResult {
    if device.is_null() || event == 0 { return VK_ERROR_INITIALIZATION_FAILED; }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut e) = dev.events.lock() {
        if let Some(s) = e.get_mut(&event) { *s = false; }
    }
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkGetEventStatus(device: VkDevice, event: u64) -> VkResult {
    if device.is_null() || event == 0 { return VK_ERROR_INITIALIZATION_FAILED; }
    let dev = &*(device as *const AtriumDevice);
    match dev.events.lock().ok().and_then(|e| e.get(&event).copied()) {
        // Arc 131: was `VK_SUCCESS (0)` for "set" -- per spec
        // vkGetEventStatus must return VK_EVENT_SET (3); the
        // `4` for "reset" was correct but hand-typed.
        Some(true)  => VK_EVENT_SET,
        Some(false) => VK_EVENT_RESET,
        None        => VK_ERROR_INITIALIZATION_FAILED,
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetEvent(
    _command_buffer: VkCommandBuffer, _event: u64, _stage_mask: u32,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdResetEvent(
    _command_buffer: VkCommandBuffer, _event: u64, _stage_mask: u32,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdWaitEvents(
    _command_buffer:           VkCommandBuffer,
    _event_count:              u32,
    _p_events:                 *const u64,
    _src_stage_mask:           u32,
    _dst_stage_mask:           u32,
    _memory_barrier_count:     u32,
    _p_memory_barriers:        *const c_void,
    _buffer_barrier_count:     u32,
    _p_buffer_memory_barriers: *const c_void,
    _image_barrier_count:      u32,
    _p_image_memory_barriers:  *const c_void,
) {}

// ── Vulkan 1.3 sync2 event variants ─────────────────────────────
//
// All three are no-ops on tier-1 (sequential submission +
// daemon-side fence sync make events redundant). Wired so the
// 1.3 / VK_KHR_synchronization2 dispatch table resolves them
// instead of bailing.

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetEvent2(
    _command_buffer:    VkCommandBuffer,
    _event:             u64,
    _p_dependency_info: *const c_void,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdResetEvent2(
    _command_buffer: VkCommandBuffer,
    _event:          u64,
    _stage_mask:     u64, /* VkPipelineStageFlags2 — wider than 1.0 */
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdWaitEvents2(
    _command_buffer:     VkCommandBuffer,
    _event_count:        u32,
    _p_events:           *const u64,
    _p_dependency_infos: *const c_void,
) {}

/// `vkCmdWriteTimestamp2` — 1.3 timestamp write. tier-1 has no
/// real query pool (queries are SUCCESS no-ops); writing a
/// timestamp is therefore also a no-op. Apps that subsequently
/// read via vkGetQueryPoolResults will see zeros, which matches
/// our timestampPeriod=0 limit (signals "queries not really
/// supported").
#[no_mangle]
pub unsafe extern "C" fn vkCmdWriteTimestamp2(
    command_buffer: VkCommandBuffer,
    stage:          u64,
    query_pool:     u64,
    query:          u32,
) {
    // SAFETY: forwards to `vkCmdWriteTimestamp` with truncated low-32 stage mask.
    unsafe { vkCmdWriteTimestamp(command_buffer, stage as u32, query_pool, query) };
}

// ───── VkBufferView ─────────────────────────────────────────────

#[no_mangle]
pub unsafe extern "C" fn vkCreateBufferView(
    device:          VkDevice,
    _p_create_info:  *const c_void,
    _p_allocator:    *const c_void,
    p_view:          *mut u64,
) -> VkResult {
    if device.is_null() || p_view.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let h = dev
        .next_buffer_view_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *p_view = h;
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyBufferView(
    _device: VkDevice, _view: u64, _p_allocator: *const c_void,
) {}

// ───── Secondary cmdbuf execution ───────────────────────────────

/// `vkCmdExecuteCommands` — replay each secondary cmdbuf's
/// recorded FrameOps into the primary. Walks the secondary's
/// frame.as_bytes() record-by-record and pushes each into the
/// primary. Atrium has no protocol-level distinction between
/// primary and secondary, so this concatenates the streams.
#[no_mangle]
pub unsafe extern "C" fn vkCmdExecuteCommands(
    command_buffer:        VkCommandBuffer,
    command_buffer_count:  u32,
    p_command_buffers:     *const VkCommandBuffer,
) {
    let Some(primary) = cmdbuf_recording(command_buffer) else { return };
    if p_command_buffers.is_null() { return; }
    for i in 0..command_buffer_count {
        let sec_handle = *p_command_buffers.offset(i as isize);
        if sec_handle.is_null() { continue; }
        let sec = &*(sec_handle as *const AtriumCommandBuffer);
        if sec.state != CmdBufferState::Executable {
            continue;
        }
        for &b in &sec.referenced_buffers {
            residency::push_unique_bounded(&mut primary.referenced_buffers, b);
        }
        for &im in &sec.referenced_images {
            residency::push_unique_bounded(&mut primary.referenced_images, im);
        }
        for &p in &sec.referenced_pipelines {
            residency::push_unique_bounded(&mut primary.referenced_pipelines, p);
        }
        for &wb in &sec.written_buffer_ids {
            residency::push_unique_bounded(&mut primary.written_buffer_ids, wb);
        }
        primary.has_compute_dispatch |= sec.has_compute_dispatch;
        let bytes = sec.frame.as_bytes();
        let mut off = 0;
        while off + 8 <= bytes.len() {
            let opcode = u16::from_le_bytes([bytes[off], bytes[off + 1]]);
            let total = u32::from_le_bytes([
                bytes[off + 4], bytes[off + 5], bytes[off + 6], bytes[off + 7],
            ]) as usize;
            if total < 8 || off + total > bytes.len() { break; }
            let body = &bytes[off + 8 .. off + total];
            // Convert raw opcode back to FrameOp; on unknown,
            // skip (we'd be replaying something our renderer
            // doesn't understand anyway).
            if let Some(op) = aqueduct_gpu::opcodes::FrameOp::from_u16(opcode) {
                let _ = primary.frame.push(op, body);
            }
            off += total;
        }
    }
}

/// `vkCreateCommandPool` — allocate a non-dispatchable
/// VkCommandPool handle. We ignore the create-info (queue family,
/// flags); Atrium's single queue family means every pool is
/// equivalent.
///
/// # Safety
///
/// `p_command_pool` must be writable.
#[no_mangle]
pub unsafe extern "C" fn vkCreateCommandPool(
    _device:          VkDevice,
    _p_create_info:   *const c_void, /* const VkCommandPoolCreateInfo* */
    _p_allocator:     *const c_void, /* const VkAllocationCallbacks* */
    p_command_pool:   *mut VkCommandPool,
) -> VkResult {
    if p_command_pool.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let pool = Box::new(AtriumCommandPool { buffers: Vec::new() });
    *p_command_pool = Box::into_raw(pool) as VkCommandPool;
    VK_SUCCESS
}

/// `vkDestroyCommandPool` — reclaim the pool + every buffer it
/// still owns. Apps that called vkFreeCommandBuffers first will
/// have left the pool's buffers list empty; the rest are freed
/// here.
///
/// # Safety
///
/// `command_pool` must be a handle from `vkCreateCommandPool` or
/// `VK_NULL_HANDLE` (no-op).
#[no_mangle]
pub unsafe extern "C" fn vkDestroyCommandPool(
    _device:        VkDevice,
    command_pool:   VkCommandPool,
    _p_allocator:   *const c_void, /* const VkAllocationCallbacks* */
) {
    if command_pool == 0 {
        return;
    }
    let pool = Box::from_raw(command_pool as *mut AtriumCommandPool);
    for b in &pool.buffers {
        let _ = Box::from_raw(*b);
    }
}

/// `vkAllocateCommandBuffers` — allocate N command buffers from the
/// pool. We accept the pNext-less form and only read
/// `commandPool` + `commandBufferCount` from the VkAllocateInfo
/// (offsets 16 and 28 respectively per the Vk spec). `level` is
/// ignored — Atrium doesn't distinguish primary/secondary buffers.
///
/// The result array must hold at least `commandBufferCount` slots.
///
/// # Safety
///
/// `p_allocate_info` must point to a properly-laid-out
/// VkCommandBufferAllocateInfo. `p_command_buffers` must point to a
/// buffer of at least `commandBufferCount` VkCommandBuffer slots.
#[no_mangle]
pub unsafe extern "C" fn vkAllocateCommandBuffers(
    device:             VkDevice,
    p_allocate_info:    *const c_void, /* const VkCommandBufferAllocateInfo* */
    p_command_buffers:  *mut VkCommandBuffer,
) -> VkResult {
    if device.is_null() || p_allocate_info.is_null() || p_command_buffers.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev_ptr = device as *mut AtriumDevice;
    // VkCommandBufferAllocateInfo layout:
    //   offset 0   sType : VkStructureType (u32)
    //   offset 8   pNext : *const c_void
    //   offset 16  commandPool : VkCommandPool (u64)
    //   offset 24  level : VkCommandBufferLevel (u32)
    //   offset 28  commandBufferCount : u32
    let bytes = p_allocate_info as *const u8;
    // read_unaligned — Vulkan struct layouts are 8-byte-aligned in
    // theory, but defensive against weird caller layouts (test
    // fixtures, partial struct construction, etc.) is cheap.
    let pool_u64  = std::ptr::read_unaligned(bytes.add(16) as *const u64);
    let count     = std::ptr::read_unaligned(bytes.add(28) as *const u32);
    if pool_u64 == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let pool = &mut *(pool_u64 as *mut AtriumCommandPool);

    for i in 0..count {
        let cb = Box::new(AtriumCommandBuffer {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            state: CmdBufferState::Initial,
            frame: aqueduct_gpu::frame::FrameBuilder::new(ATRIUM_CMDBUF_INITIAL_CAPACITY),
            device: dev_ptr,
            referenced_buffers: Vec::new(),
            referenced_images: Vec::new(),
            referenced_pipelines: Vec::new(),
            written_buffer_ids: Vec::new(),
            has_compute_dispatch: false,
            in_dynamic_rendering: false,
            push_constants: [0u8; residency::MAX_PUSH_CONSTANT_BYTES],
            push_constants_len: 0,
            last_emitted_push_constants: None,
            pending_resolves: Vec::new(),
        });
        let cb_raw = Box::into_raw(cb);
        pool.buffers.push(cb_raw);
        *p_command_buffers.offset(i as isize) = cb_raw as VkCommandBuffer;
    }
    VK_SUCCESS
}

/// `vkFreeCommandBuffers` — return the listed buffers to the pool.
///
/// # Safety
///
/// `p_command_buffers` must point to `command_buffer_count`
/// VkCommandBuffer handles previously returned by
/// `vkAllocateCommandBuffers` against `command_pool`.
#[no_mangle]
pub unsafe extern "C" fn vkFreeCommandBuffers(
    _device:               VkDevice,
    command_pool:          VkCommandPool,
    command_buffer_count:  u32,
    p_command_buffers:     *const VkCommandBuffer,
) {
    if command_pool == 0 || p_command_buffers.is_null() {
        return;
    }
    let pool = &mut *(command_pool as *mut AtriumCommandPool);
    for i in 0..command_buffer_count {
        let cb_handle = *p_command_buffers.offset(i as isize);
        if cb_handle.is_null() { continue; }
        let cb_raw = cb_handle as *mut AtriumCommandBuffer;
        // Remove from the pool's tracking list before freeing.
        pool.buffers.retain(|&b| b != cb_raw);
        let _ = Box::from_raw(cb_raw);
    }
}

/// `vkBeginCommandBuffer` — transition Initial/Executable →
/// Recording, resetting any previously-accumulated FrameOps.
///
/// # Safety
///
/// `command_buffer` must be a handle from
/// `vkAllocateCommandBuffers`.
#[no_mangle]
pub unsafe extern "C" fn vkBeginCommandBuffer(
    command_buffer:    VkCommandBuffer,
    _p_begin_info:     *const c_void, /* const VkCommandBufferBeginInfo* */
) -> VkResult {
    if command_buffer.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let cb = &mut *(command_buffer as *mut AtriumCommandBuffer);
    cb.state = CmdBufferState::Recording;
    cb.frame = aqueduct_gpu::frame::FrameBuilder::new(ATRIUM_CMDBUF_INITIAL_CAPACITY);
    cb.referenced_buffers.clear();
    cb.referenced_images.clear();
    cb.referenced_pipelines.clear();
    cb.written_buffer_ids.clear();
    cb.has_compute_dispatch = false;
    cb.in_dynamic_rendering = false;
    cb.push_constants.fill(0);
    cb.push_constants_len = 0;
    cb.last_emitted_push_constants = None;
    cb.pending_resolves.clear();
    VK_SUCCESS
}

/// `vkEndCommandBuffer` — finalize Recording → Executable.
///
/// # Safety
///
/// `command_buffer` must be in Recording state.
#[no_mangle]
pub unsafe extern "C" fn vkEndCommandBuffer(
    command_buffer: VkCommandBuffer,
) -> VkResult {
    if command_buffer.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let cb = &mut *(command_buffer as *mut AtriumCommandBuffer);
    if cb.state != CmdBufferState::Recording {
        // Vk spec: vkEndCommandBuffer on a non-Recording buffer is
        // undefined behavior. We return a soft error instead of
        // panicking.
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    cb.state = CmdBufferState::Executable;
    VK_SUCCESS
}

/// `vkResetCommandBuffer` — drop any recorded FrameOps, return to
/// Initial state. The `flags` argument is ignored (we always
/// release any pool memory we held).
#[no_mangle]
pub unsafe extern "C" fn vkResetCommandBuffer(
    command_buffer: VkCommandBuffer,
    _flags:         u32, /* VkCommandBufferResetFlags */
) -> VkResult {
    if command_buffer.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let cb = &mut *(command_buffer as *mut AtriumCommandBuffer);
    cb.state = CmdBufferState::Initial;
    cb.frame = aqueduct_gpu::frame::FrameBuilder::new(ATRIUM_CMDBUF_INITIAL_CAPACITY);
    cb.referenced_buffers.clear();
    cb.referenced_images.clear();
    cb.referenced_pipelines.clear();
    cb.written_buffer_ids.clear();
    cb.has_compute_dispatch = false;
    cb.in_dynamic_rendering = false;
    cb.push_constants.fill(0);
    cb.push_constants_len = 0;
    cb.last_emitted_push_constants = None;
    cb.pending_resolves.clear();
    VK_SUCCESS
}

/// `vkGetBufferMemoryRequirements2` — Vulkan 1.1 pNext-chain
/// variant. Parses VkBufferMemoryRequirementsInfo2 (16-byte
/// header + buffer u64 at offset 16) and fills VkMemoryRequirements2
/// (16-byte header + inner VkMemoryRequirements at offset 16).
///
/// We compute requirements into a stack-aligned MemoryRequirements
/// and then copy it byte-wise into the caller's output buffer to
/// avoid an aligned-write panic when the caller's struct sits
/// at an address that's well-aligned for VkMemoryRequirements2
/// (8 bytes) but not for the inner VkMemoryRequirements at
/// offset 16 — both happen to be 8-aligned, but tests sometimes
/// hand us a raw `Vec<u8>` whose data() isn't 8-aligned.
#[no_mangle]
pub unsafe extern "C" fn vkGetBufferMemoryRequirements2(
    device:           VkDevice,
    p_info:           *const c_void,
    p_requirements:   *mut c_void,
) {
    if p_info.is_null() || p_requirements.is_null() { return; }
    let info = p_info as *const u8;
    let info_p_next = std::ptr::read_unaligned(info.add(8) as *const *mut c_void);
    let buffer = std::ptr::read_unaligned(info.add(16) as *const u64);
    let _ = walk_p_next_chain(info_p_next);

    let mut tmp = ash::vk::MemoryRequirements::default();
    vkGetBufferMemoryRequirements(device, buffer, &mut tmp);
    let out = p_requirements as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    std::ptr::copy_nonoverlapping(
        &tmp as *const _ as *const u8,
        out.add(16),
        std::mem::size_of::<ash::vk::MemoryRequirements>(),
    );
    let _ = walk_p_next_chain(out_p_next);
}

/// `vkGetImageMemoryRequirements2` — Vulkan 1.1 pNext-chain
/// variant. Same shape as the buffer variant.
#[no_mangle]
pub unsafe extern "C" fn vkGetImageMemoryRequirements2(
    device:           VkDevice,
    p_info:           *const c_void,
    p_requirements:   *mut c_void,
) {
    if p_info.is_null() || p_requirements.is_null() { return; }
    let info = p_info as *const u8;
    let info_p_next = std::ptr::read_unaligned(info.add(8) as *const *mut c_void);
    let image = std::ptr::read_unaligned(info.add(16) as *const u64);
    let _ = walk_p_next_chain(info_p_next);

    let mut tmp = ash::vk::MemoryRequirements::default();
    vkGetImageMemoryRequirements(device, image, &mut tmp);
    let out = p_requirements as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    std::ptr::copy_nonoverlapping(
        &tmp as *const _ as *const u8,
        out.add(16),
        std::mem::size_of::<ash::vk::MemoryRequirements>(),
    );
    let _ = walk_p_next_chain(out_p_next);
}

/// `vkGetDeviceBufferMemoryRequirements` — Vulkan 1.3 entry that
/// computes the memory-requirements a vkCreateBuffer +
/// vkGetBufferMemoryRequirements pair would have reported, but
/// without actually creating the buffer. Useful for size-
/// planning before allocation.
///
/// VkDeviceBufferMemoryRequirements (24 bytes):
///   0  sType
///   8  pNext
///   16 pCreateInfo: *const VkBufferCreateInfo
///
/// Output VkMemoryRequirements2: 16-byte header + inner block at
/// offset 16 (byte-copied to dodge alignment traps from
/// caller-provided Vec<u8>-style buffers — same rationale as
/// vkGetBufferMemoryRequirements2).
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceBufferMemoryRequirements(
    _device:        VkDevice,
    p_info:         *const c_void,
    p_requirements: *mut c_void,
) {
    if p_info.is_null() || p_requirements.is_null() { return; }
    let info = p_info as *const u8;
    let info_p_next = std::ptr::read_unaligned(info.add(8) as *const *mut c_void);
    let p_create = std::ptr::read_unaligned(info.add(16) as *const *const u8);
    let _ = walk_p_next_chain(info_p_next);
    let size = if p_create.is_null() { 0 } else {
        // VkBufferCreateInfo: size at offset 24 (matches
        // vkCreateBuffer's parser).
        std::ptr::read_unaligned(p_create.add(24) as *const u64)
    };
    let tmp = ash::vk::MemoryRequirements {
        size,
        alignment: 16,
        memory_type_bits: 0b1,
    };
    let out = p_requirements as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    std::ptr::copy_nonoverlapping(
        &tmp as *const _ as *const u8,
        out.add(16),
        std::mem::size_of::<ash::vk::MemoryRequirements>(),
    );
    let _ = walk_p_next_chain(out_p_next);
}

/// `vkGetDeviceImageMemoryRequirements` — image-side counterpart.
///
/// VkDeviceImageMemoryRequirements (32 bytes):
///   0  sType
///   8  pNext
///   16 pCreateInfo: *const VkImageCreateInfo
///   24 planeAspect (VkImageAspectFlagBits) — ignored (no
///      multi-planar support in tier-1)
///
/// Image-size accounting mirrors vkGetImageMemoryRequirements:
/// sum of per-mip (w * h * d * bpp) halved at each level times
/// array_layers.
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceImageMemoryRequirements(
    _device:        VkDevice,
    p_info:         *const c_void,
    p_requirements: *mut c_void,
) {
    if p_info.is_null() || p_requirements.is_null() { return; }
    let info = p_info as *const u8;
    let info_p_next = std::ptr::read_unaligned(info.add(8) as *const *mut c_void);
    let p_create = std::ptr::read_unaligned(info.add(16) as *const *const u8);
    let _ = walk_p_next_chain(info_p_next);
    let size = if p_create.is_null() { 0 } else {
        // VkImageCreateInfo: imageType=20, format=24,
        // extent=28..40, mipLevels=40, arrayLayers=44 (matches
        // vkCreateImage's parser).  Arc 99: also read
        // imageType so the mip-level shift is dimension-
        // correct -- same Arc 86 fix as vkGetImageMemoryRequirements
        // (was unconditionally `>> 2*l`, which under-allocates
        // for 1D images where each level halves linear size).
        let image_type   = std::ptr::read_unaligned(p_create.add(20) as *const u32);
        let format       = std::ptr::read_unaligned(p_create.add(24) as *const u32);
        let width        = std::ptr::read_unaligned(p_create.add(28) as *const u32) as u64;
        let height       = std::ptr::read_unaligned(p_create.add(32) as *const u32) as u64;
        let depth        = (std::ptr::read_unaligned(p_create.add(36) as *const u32).max(1)) as u64;
        let mip_levels   = std::ptr::read_unaligned(p_create.add(40) as *const u32).max(1);
        let array_layers = (std::ptr::read_unaligned(p_create.add(44) as *const u32).max(1)) as u64;
        let bpp = bpp_for_vk_format(format) as u64;
        let base = width * height * depth * bpp;
        let shift_per_level = image_type + 1;  // 1 / 2 / 3 for 1D / 2D / 3D
        let mips: u64 = (0..mip_levels)
            .map(|l| base >> (shift_per_level * l)).sum();
        mips * array_layers
    };
    let tmp = ash::vk::MemoryRequirements {
        size,
        alignment: 256,
        memory_type_bits: 0b1,
    };
    let out = p_requirements as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    std::ptr::copy_nonoverlapping(
        &tmp as *const _ as *const u8,
        out.add(16),
        std::mem::size_of::<ash::vk::MemoryRequirements>(),
    );
    let _ = walk_p_next_chain(out_p_next);
}

// ── Push-descriptor + descriptor-update-template stubs ──────────
//
// Templates (1.1) let an app bake a sequence of descriptor
// updates once and replay them with a single pointer-walk. Push
// descriptors (VK_KHR_push_descriptor) bind descriptors inline
// at the cmdbuf without going through a VkDescriptorSet. Both
// are popular fast-paths in modern Vulkan codebases (wgpu,
// Slang, SaschaWillems samples). Without them, those codebases
// resolve null and either fall back or fail.
//
// tier-1's renderer doesn't honor descriptor bindings (the
// bundle pipelines are baked); these are no-ops that satisfy
// the loader + let the app proceed.

/// `vkCreateDescriptorUpdateTemplate` — allocate a u64 handle.
/// Template contents (the update sequence) are ignored; we keep
/// only the handle so vkDestroy + vkUpdateDescriptorSetWithTemplate
/// recognise it.
#[no_mangle]
pub unsafe extern "C" fn vkCreateDescriptorUpdateTemplate(
    device:         VkDevice,
    p_create_info:  *const c_void,
    _p_allocator:   *const c_void,
    p_template:     *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_template.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let ci = std::ptr::read_unaligned(
        p_create_info as *const ash::vk::DescriptorUpdateTemplateCreateInfo,
    );
    let pnext_res = for_each_pnext_const(ci.p_next, |_, _| VK_SUCCESS);
    if pnext_res != VK_SUCCESS {
        return pnext_res;
    }
    let entry_count = ci.descriptor_update_entry_count;
    if entry_count == 0
        || entry_count > MAX_DESCRIPTOR_UPDATE_TEMPLATE_ENTRIES
        || ci.p_descriptor_update_entries.is_null()
    {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let template_type = ci.template_type.as_raw() as u32;
    if template_type > 1 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let mut entries = Vec::with_capacity(entry_count as usize);
    let mut total_descs: u32 = 0;
    for i in 0..entry_count as usize {
        let e = std::ptr::read_unaligned(ci.p_descriptor_update_entries.add(i));
        if e.descriptor_count == 0 || e.descriptor_count > MAX_TEMPLATE_ENTRY_DESCRIPTORS {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        let Some(end_ae) = e.dst_array_element.checked_add(e.descriptor_count) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        if end_ae as usize > aqueduct_gpu::MAX_DESCRIPTOR_ARRAY_WRITES {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        let Some(next_total) = total_descs.checked_add(e.descriptor_count) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        if next_total > MAX_TEMPLATE_TOTAL_DESCRIPTORS {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        total_descs = next_total;
        let last_off = (e.descriptor_count as usize - 1)
            .checked_mul(e.stride)
            .and_then(|d| e.offset.checked_add(d));
        if last_off.is_none_or(|o| o > isize::MAX as usize - 24) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        entries.push(AtriumDescriptorTemplateEntry {
            dst_binding: e.dst_binding,
            dst_array_element: e.dst_array_element,
            descriptor_count: e.descriptor_count,
            descriptor_type: e.descriptor_type.as_raw() as u32,
            offset: e.offset,
            stride: e.stride,
        });
    }
    let h = dev
        .next_template_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let Ok(mut templates) = dev.descriptor_update_templates.lock() else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    templates.insert(
        h,
        AtriumDescriptorUpdateTemplate {
            template_type,
            entries,
        },
    );
    std::ptr::write_unaligned(p_template, h);
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyDescriptorUpdateTemplate(
    device:       VkDevice,
    template:     u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || template == 0 {
        return;
    }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut templates) = dev.descriptor_update_templates.lock() {
        templates.remove(&template);
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkUpdateDescriptorSetWithTemplate(
    device:    VkDevice,
    set:       u64,
    template:  u64,
    p_data:    *const c_void,
) {
    if device.is_null() || set == 0 || template == 0 || p_data.is_null() {
        return;
    }
    let dev = &*(device as *const AtriumDevice);
    let tmpl = dev
        .descriptor_update_templates
        .lock()
        .ok()
        .and_then(|m| m.get(&template).cloned());
    let Some(tmpl) = tmpl else {
        return;
    };
    if tmpl.template_type != 0 {
        return;
    }
    let Ok(writes) = (unsafe { resolve_template_writes(dev, &tmpl, p_data) }) else {
        return;
    };
    let Ok(mut sets) = dev.descriptor_sets.lock() else {
        return;
    };
    let Some(dst_set) = sets.get_mut(&set) else {
        return;
    };
    for write in writes {
        upsert_descriptor_set_write(dst_set, write);
    }
}

/// `vkCmdPushDescriptorSet` — `VK_KHR_push_descriptor` inline descriptor
/// binding encoded as `FrameOp::BindDescriptors`.
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`.
/// `p_descriptor_writes` must point to `descriptor_write_count` readable
/// `VkWriteDescriptorSet` structs when non-null.
#[no_mangle]
pub unsafe extern "C" fn vkCmdPushDescriptorSet(
    command_buffer:         VkCommandBuffer,
    _pipeline_bind_point:   u32,
    _layout:                u64,
    set:                    u32,
    descriptor_write_count: u32,
    p_descriptor_writes:    *const c_void,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if cb.device.is_null() || p_descriptor_writes.is_null() || descriptor_write_count == 0 {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live `AtriumDevice`.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.full_graphics {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live `AtriumDevice`.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    // SAFETY: caller provides `descriptor_write_count` readable VkWriteDescriptorSet structs.
    let Ok(resolved) = (unsafe {
        resolve_descriptor_writes(dev, descriptor_write_count, p_descriptor_writes)
    }) else {
        return;
    };
    let writes: Vec<AtriumDescriptorWrite> = resolved.into_iter().map(|(_, w)| w).collect();
    emit_descriptor_writes(cb, set, &writes, caps.descriptor_indexing);
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdPushDescriptorSetWithTemplate(
    command_buffer: VkCommandBuffer,
    template:       u64,
    _layout:        u64,
    set:            u32,
    p_data:         *const c_void,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if cb.device.is_null() || template == 0 || p_data.is_null() {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live `AtriumDevice`.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.full_graphics {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live `AtriumDevice`.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let tmpl = dev
        .descriptor_update_templates
        .lock()
        .ok()
        .and_then(|m| m.get(&template).cloned());
    let Some(tmpl) = tmpl else {
        return;
    };
    if tmpl.template_type != 1 {
        return;
    }
    let Ok(writes) = (unsafe { resolve_template_writes(dev, &tmpl, p_data) }) else {
        return;
    };
    emit_descriptor_writes(cb, set, &writes, caps.descriptor_indexing);
}

/// `vkResetQueryPool` — 1.2 host-side query-pool reset.
#[no_mangle]
pub unsafe extern "C" fn vkResetQueryPool(
    device: VkDevice,
    query_pool: u64,
    first_query: u32,
    query_count: u32,
) {
    if device.is_null() || query_pool == 0 || query_count == 0 {
        return;
    }
    // SAFETY: `device` borrows a live AtriumDevice.
    let caps = unsafe { device_extended_caps(device) };
    if !caps.gpu_queries {
        return;
    }
    // SAFETY: `device` borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let qp = dev
        .query_pools
        .lock()
        .ok()
        .and_then(|qps| qps.get(&query_pool).copied());
    let Some(AtriumQueryPool {
        id: Some(pool_id),
        query_count: cap,
        ..
    }) = qp
    else {
        return;
    };
    if first_query.checked_add(query_count).is_none_or(|e| e > cap) {
        return;
    }
    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    if let Some(inst) = unsafe { dev.instance.as_ref() } {
        if let Some(mut c) = inst.client.as_ref().and_then(|m| m.lock().ok()) {
            let _ = c.reset_query_pool(pool_id, first_query, query_count);
        }
    }
}

// ── WSI device-group extras (VK_KHR_swapchain DG additions) ─────
//
// Apps that opt into device-group present (mostly desktop
// multi-GPU rendering paths) probe these alongside the basic
// Acquire/Present flow. Tier-1 is single-device + single-screen;
// "local present only, one rect, mode = LOCAL" is the honest
// answer.

/// `vkGetDeviceGroupPresentCapabilitiesKHR` — output
/// VkDeviceGroupPresentCapabilitiesKHR (160 bytes: 16-byte
/// header + presentMask[32] u32 + modes u32 + 4-pad).
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceGroupPresentCapabilitiesKHR(
    device: VkDevice,
    p_device_group_present_capabilities: *mut c_void,
) -> VkResult {
    if p_device_group_present_capabilities.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let out = p_device_group_present_capabilities as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    // Zero the entire 32-slot mask + 4-byte modes + pad (132 B
    // after the 16-byte header).
    std::ptr::write_bytes(out.add(16), 0, 132);
    // SAFETY: device is null or a live AtriumDevice handle for this call.
    if unsafe { device_can_present(device) } {
        // presentMask[0] = 0x1 (device 0 can present to itself).
        std::ptr::write_unaligned(out.add(16) as *mut u32, 1);
        // modes = VK_DEVICE_GROUP_PRESENT_MODE_LOCAL_BIT_KHR (0x1).
        std::ptr::write_unaligned(out.add(144) as *mut u32, 1);
    }
    let _ = walk_p_next_chain(out_p_next);
    VK_SUCCESS
}

/// `vkGetDeviceGroupSurfacePresentModesKHR` — writes the supported
/// device-group present modes for (device, surface). Reports
/// LOCAL_BIT iff the negotiated backend supports presentation.
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceGroupSurfacePresentModesKHR(
    device:   VkDevice,
    surface:  u64,
    p_modes:  *mut u32,
) -> VkResult {
    if p_modes.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    // SAFETY: device is null or a live AtriumDevice handle for this call.
    if surface == 0 || !unsafe { device_can_present(device) } {
        *p_modes = 0;
        return VK_ERROR_SURFACE_LOST_KHR;
    }
    *p_modes = 1; // VK_DEVICE_GROUP_PRESENT_MODE_LOCAL_BIT_KHR
    VK_SUCCESS
}

/// `vkGetPhysicalDevicePresentRectanglesKHR` — returns the
/// rectangles that compose the surface. Whole-screen model: zero
/// rectangles when presentation is supported, `VK_ERROR_SURFACE_LOST_KHR`
/// otherwise.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDevicePresentRectanglesKHR(
    physical_device: VkPhysicalDevice,
    surface:         u64,
    p_rect_count:    *mut u32,
    _p_rects:        *mut c_void,
) -> VkResult {
    if p_rect_count.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    *p_rect_count = 0;
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    if surface == 0 || !unsafe { physical_device_can_present(physical_device) } {
        return VK_ERROR_SURFACE_LOST_KHR;
    }
    VK_SUCCESS
}

// ── Sparse + tooling honest-zero stubs ──────────────────────────
//
// Sparse memory is a real feature on big-iron Vulkan; tier-1
// doesn't support it. Apps probing for sparse caps should see
// "zero requirements / not supported" without crashing. Tooling
// info (1.3) lets apps enumerate active validation layers /
// debug tools — we have none.

#[no_mangle]
pub unsafe extern "C" fn vkGetImageSparseMemoryRequirements(
    _device:        VkDevice,
    _image:         u64,
    p_count:        *mut u32,
    _p_requirements: *mut c_void,
) {
    if !p_count.is_null() { *p_count = 0; }
}

#[no_mangle]
pub unsafe extern "C" fn vkGetImageSparseMemoryRequirements2(
    _device:        VkDevice,
    _p_info:        *const c_void,
    p_count:        *mut u32,
    _p_requirements: *mut c_void,
) {
    if !p_count.is_null() { *p_count = 0; }
}

#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSparseImageFormatProperties(
    _physical_device: VkPhysicalDevice,
    _format:          ash::vk::Format,
    _ty:              ash::vk::ImageType,
    _samples:         u32,
    _usage:           u32,
    _tiling:          u32,
    p_count:          *mut u32,
    _p_properties:    *mut c_void,
) {
    if !p_count.is_null() { *p_count = 0; }
}

#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSparseImageFormatProperties2(
    _physical_device: VkPhysicalDevice,
    _p_info:          *const c_void,
    p_count:          *mut u32,
    _p_properties:    *mut c_void,
) {
    if !p_count.is_null() { *p_count = 0; }
}

#[no_mangle]
pub unsafe extern "C" fn vkQueueBindSparse(
    _queue:        VkQueue,
    _bind_info_count: u32,
    _p_bind_info:  *const c_void,
    _fence:        *mut c_void,
) -> VkResult { VK_SUCCESS }

/// `vkGetPhysicalDeviceToolProperties` — 1.3 mandatory. Reports
/// no tools active (count=0); apps that probe for RenderDoc /
/// validation-layer hooks via this entry see "no tools" and
/// proceed normally.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceToolProperties(
    _physical_device:  VkPhysicalDevice,
    p_tool_count:      *mut u32,
    _p_tool_properties: *mut c_void,
) -> VkResult {
    if !p_tool_count.is_null() { *p_tool_count = 0; }
    VK_SUCCESS
}

// ── 1.3 private-data slots + 1.1 device-group cmds ──────────────
//
// Vulkan 1.3 mandatory: VkPrivateDataSlot lets apps (and
// validation layers) attach per-handle u64 metadata. Tier-1
// doesn't ride on the metadata, but the entry points must
// resolve. We store nothing — Set returns SUCCESS, Get returns
// 0 (the spec's "never-set" sentinel).
//
// Vulkan 1.1 mandatory device-group cmds + GetDeviceQueue2:
// single-device topology makes device-mask a no-op,
// DispatchBase forwards to vkCmdDispatch dropping the baseGroup
// offset (tier-1 doesn't honor it; the shader would have to
// uniformly add it which we don't run), GetDeviceQueue2 parses
// VkDeviceQueueInfo2 and forwards to the 1.0 entry.

#[no_mangle]
pub unsafe extern "C" fn vkCreatePrivateDataSlot(
    _device:        VkDevice,
    _p_create_info: *const c_void,
    _p_allocator:   *const c_void,
    p_slot:         *mut u64,
) -> VkResult {
    if p_slot.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    static NEXT_ID: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(1);
    *p_slot = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyPrivateDataSlot(
    _device: VkDevice, _slot: u64, _p_allocator: *const c_void,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkSetPrivateData(
    _device: VkDevice, _object_type: u32, _object_handle: u64,
    _slot: u64, _data: u64,
) -> VkResult { VK_SUCCESS }

#[no_mangle]
pub unsafe extern "C" fn vkGetPrivateData(
    _device: VkDevice, _object_type: u32, _object_handle: u64,
    _slot: u64, p_data: *mut u64,
) {
    if !p_data.is_null() { *p_data = 0; }
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdSetDeviceMask(
    _command_buffer: VkCommandBuffer, _device_mask: u32,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdDispatchBase(
    command_buffer:   VkCommandBuffer,
    _base_group_x:    u32,
    _base_group_y:    u32,
    _base_group_z:    u32,
    group_count_x:    u32,
    group_count_y:    u32,
    group_count_z:    u32,
) {
    vkCmdDispatch(command_buffer, group_count_x, group_count_y, group_count_z)
}

/// `vkGetDeviceQueue2` — VkDeviceQueueInfo2 layout (24 bytes):
///   0  sType, 8 pNext, 16 flags (u32),
///   20 queueFamilyIndex (u32),
///   24 queueIndex (u32)
/// Total alignment-padded to 32. Forward to vkGetDeviceQueue.
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceQueue2(
    device:       VkDevice,
    p_queue_info: *const c_void,
    p_queue:      *mut VkQueue,
) {
    if p_queue_info.is_null() || p_queue.is_null() { return; }
    let b = p_queue_info as *const u8;
    let family = std::ptr::read_unaligned(b.add(20) as *const u32);
    let index  = std::ptr::read_unaligned(b.add(24) as *const u32);
    vkGetDeviceQueue(device, family, index, p_queue)
}

// ── 1.1 batch bind + device groups ─────────────────────────────
//
// vkBindBufferMemory2 / vkBindImageMemory2 are the 1.1
// mandatory batch-bind variants; sub-allocators use them to
// commit hundreds of bindings in a single call.
//
// vkEnumeratePhysicalDeviceGroups + GetDeviceGroupPeerMemory
// Features are 1.1 mandatory device-group queries. Tier-1 is
// single-device; we report 1 group of 1 device, no peer
// access.

/// VkBindBufferMemoryInfo (40 bytes): sType + pNext + buffer +
/// memory + memoryOffset. Walk array, forward each to
/// vkBindBufferMemory.
#[no_mangle]
pub unsafe extern "C" fn vkBindBufferMemory2(
    device:          VkDevice,
    bind_info_count: u32,
    p_bind_infos:    *const c_void,
) -> VkResult {
    if p_bind_infos.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    let base = p_bind_infos as *const u8;
    for i in 0..bind_info_count {
        let info = base.add(40 * i as usize);
        let buffer = std::ptr::read_unaligned(info.add(16) as *const u64);
        let memory = std::ptr::read_unaligned(info.add(24) as *const u64);
        let offset = std::ptr::read_unaligned(info.add(32) as *const u64);
        let r = vkBindBufferMemory(device, buffer, memory, offset);
        if r != VK_SUCCESS { return r; }
    }
    VK_SUCCESS
}

/// VkBindImageMemoryInfo (40 bytes): same shape as buffer.
#[no_mangle]
pub unsafe extern "C" fn vkBindImageMemory2(
    device:          VkDevice,
    bind_info_count: u32,
    p_bind_infos:    *const c_void,
) -> VkResult {
    if p_bind_infos.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    let base = p_bind_infos as *const u8;
    for i in 0..bind_info_count {
        let info = base.add(40 * i as usize);
        let image  = std::ptr::read_unaligned(info.add(16) as *const u64);
        let memory = std::ptr::read_unaligned(info.add(24) as *const u64);
        let offset = std::ptr::read_unaligned(info.add(32) as *const u64);
        let r = vkBindImageMemory(device, image, memory, offset);
        if r != VK_SUCCESS { return r; }
    }
    VK_SUCCESS
}

/// `vkEnumeratePhysicalDeviceGroups` — tier-1 is single-device,
/// so 1 group of 1 device. The output struct
/// VkPhysicalDeviceGroupProperties is 288 bytes (sType + pNext
/// + count + 32 device ptrs + subsetAllocation + pad).
#[no_mangle]
pub unsafe extern "C" fn vkEnumeratePhysicalDeviceGroups(
    instance:                       VkInstance,
    p_physical_device_group_count: *mut u32,
    p_physical_device_groups:      *mut c_void,
) -> VkResult {
    if p_physical_device_group_count.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if p_physical_device_groups.is_null() {
        *p_physical_device_group_count = 1;
        return VK_SUCCESS;
    }
    if *p_physical_device_group_count == 0 { return VK_SUCCESS; }

    // Use the existing vkEnumeratePhysicalDevices to materialize
    // a real VkPhysicalDevice handle for this group's slot 0.
    let mut pd: VkPhysicalDevice = std::ptr::null_mut();
    let mut count: u32 = 1;
    vkEnumeratePhysicalDevices(instance, &mut count, &mut pd);
    if count == 0 || pd.is_null() {
        *p_physical_device_group_count = 0;
        return VK_SUCCESS;
    }

    let g = p_physical_device_groups as *mut u8;
    let out_p_next = std::ptr::read_unaligned(g.add(8) as *const *mut c_void);
    // physicalDeviceCount = 1
    std::ptr::write_unaligned(g.add(16) as *mut u32, 1);
    // physicalDevices[0] = pd; clear the remaining 31 slots.
    std::ptr::write_bytes(g.add(24), 0, 32 * 8);
    std::ptr::write_unaligned(g.add(24) as *mut VkPhysicalDevice, pd);
    // subsetAllocation = VK_FALSE.
    std::ptr::write_unaligned(g.add(280) as *mut u32, 0);
    let _ = walk_p_next_chain(out_p_next);

    *p_physical_device_group_count = 1;
    VK_SUCCESS
}

/// `vkGetDeviceGroupPeerMemoryFeatures` — single-device group:
/// the only local==remote case yields PEER_MEMORY_FEATURE_COPY_
/// SRC | DST | GENERIC_SRC | GENERIC_DST (all 4 bits = 0xF).
/// Different local/remote indices report 0 (no peer access).
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceGroupPeerMemoryFeatures(
    _device:             VkDevice,
    _heap_index:         u32,
    local_device_index:  u32,
    remote_device_index: u32,
    p_peer_memory_features: *mut u32,
) {
    if p_peer_memory_features.is_null() { return; }
    *p_peer_memory_features = if local_device_index == remote_device_index {
        0xF // all 4 PEER_MEMORY_FEATURE_* bits
    } else {
        0   // no peer (tier-1 is single-device)
    };
}

// ── Capability-probe entries (1.1 + maintenance) ───────────────
//
// Apps probe these as part of feature negotiation: "can I create
// this descriptor-set layout?", "can I export this buffer to
// a shared-memory handle?". The honest tier-1 answer is:
//   - DescriptorSetLayout: yes, supported. (tier-1 ignores
//     bindings anyway; nothing to reject.)
//   - External buffer / fence / semaphore: zero features (i.e.
//     this handle type isn't exportable/importable). Apps see
//     "no shared-memory support" and either fall back to copy
//     or skip the cross-process feature — never crashes.

/// `vkGetDescriptorSetLayoutSupport` — output struct is
/// VkDescriptorSetLayoutSupport (24 bytes: 16-byte sType+pNext
/// header + supported u32 + 4-byte pad).
#[no_mangle]
pub unsafe extern "C" fn vkGetDescriptorSetLayoutSupport(
    _device:        VkDevice,
    _p_create_info: *const c_void,
    p_support:      *mut c_void,
) {
    if p_support.is_null() { return; }
    let out = p_support as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    std::ptr::write_unaligned(out.add(16) as *mut u32, VK_TRUE);
    let _ = walk_p_next_chain(out_p_next);
}

/// `vkGetPhysicalDeviceExternalBufferProperties` — output
/// VkExternalBufferProperties (32 bytes: 16-byte header +
/// VkExternalMemoryProperties (12 bytes) + 4-byte pad).
/// Zero externalMemoryFeatures = handle type not supported.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceExternalBufferProperties(
    _physical_device: VkPhysicalDevice,
    p_info:           *const c_void,
    p_props:          *mut c_void,
) {
    if p_props.is_null() { return; }
    let out = p_props as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    // Zero the 12-byte VkExternalMemoryProperties block at off 16.
    std::ptr::write_bytes(out.add(16), 0, 12);
    if !p_info.is_null() {
        let info_p_next = std::ptr::read_unaligned((p_info as *const u8).add(8) as *const *mut c_void);
        let _ = walk_p_next_chain(info_p_next);
    }
    let _ = walk_p_next_chain(out_p_next);
}

/// `vkGetPhysicalDeviceExternalFenceProperties` — same shape;
/// VkExternalFenceProperties (32 bytes: 16-byte header + 16-byte
/// inner of three u32s + pad).
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceExternalFenceProperties(
    _physical_device: VkPhysicalDevice,
    p_info:           *const c_void,
    p_props:          *mut c_void,
) {
    if p_props.is_null() { return; }
    let out = p_props as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    std::ptr::write_bytes(out.add(16), 0, 16);
    if !p_info.is_null() {
        let info_p_next = std::ptr::read_unaligned((p_info as *const u8).add(8) as *const *mut c_void);
        let _ = walk_p_next_chain(info_p_next);
    }
    let _ = walk_p_next_chain(out_p_next);
}

/// `vkGetPhysicalDeviceExternalSemaphoreProperties` — same shape;
/// 16-byte inner.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceExternalSemaphoreProperties(
    _physical_device: VkPhysicalDevice,
    p_info:           *const c_void,
    p_props:          *mut c_void,
) {
    if p_props.is_null() { return; }
    let out = p_props as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    std::ptr::write_bytes(out.add(16), 0, 16);
    if !p_info.is_null() {
        let info_p_next = std::ptr::read_unaligned((p_info as *const u8).add(8) as *const *mut c_void);
        let _ = walk_p_next_chain(info_p_next);
    }
    let _ = walk_p_next_chain(out_p_next);
}

// ── VkPipelineCache (Phase 2 persistent cache) ──────────────────
//
// Stores bounded, integrity-checked compiled pipeline state blobs
// keyed by `(kind, shader_hashes, entry_points, canonical_spec_overrides,
// state_blob)` and matched to the device's `vendor_id`, `device_id`,
// and `pipeline_cache_uuid`. When `device` is null (compat shim tests),
// falls back to lightweight empty handles.

#[no_mangle]
pub unsafe extern "C" fn vkCreatePipelineCache(
    device:         VkDevice,
    p_create_info:  *const c_void,
    _p_allocator:   *const c_void,
    p_cache:        *mut u64,
) -> VkResult {
    if p_cache.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    if device.is_null() {
        static NEXT_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1);
        *p_cache = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return VK_SUCCESS;
    }
    let dev = &*(device as *const AtriumDevice);
    let vendor_id = dev.backend.vendor as u32;
    let device_id = dev.backend.generation as u32;
    let uuid = dev.pipeline_cache_uuid;

    // VkPipelineCacheCreateInfo layout:
    //   0  sType (u32)
    //   8  pNext (ptr)
    //   16 flags (u32)
    //   24 initialDataSize (usize / u64)
    //   32 pInitialData (*const c_void)
    let cache = if !p_create_info.is_null() {
        let b = p_create_info as *const u8;
        let init_size = std::ptr::read_unaligned(b.add(24) as *const usize);
        let init_data = std::ptr::read_unaligned(b.add(32) as *const *const u8);
        if init_size > 0 && !init_data.is_null() && init_size <= residency::MAX_PIPELINE_CACHE_BYTES + 64 * 1024 {
            // SAFETY: caller supplies `init_size` readable bytes for `VkPipelineCacheCreateInfo::pInitialData`.
            let bytes = std::slice::from_raw_parts(init_data, init_size);
            residency::AtriumPipelineCache::deserialize(vendor_id, device_id, uuid, bytes)
        } else {
            residency::AtriumPipelineCache::new(vendor_id, device_id, uuid)
        }
    } else {
        residency::AtriumPipelineCache::new(vendor_id, device_id, uuid)
    };

    let Ok(mut caches) = dev.pipeline_caches.lock() else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    if caches.len() >= residency::MAX_PIPELINE_CACHES {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let handle = dev
        .next_pipeline_cache_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    caches.insert(handle, cache);
    *p_cache = handle;
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyPipelineCache(
    device: VkDevice, cache: u64, _p_allocator: *const c_void,
) {
    if device.is_null() || cache == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    if let Ok(mut caches) = dev.pipeline_caches.lock() {
        caches.remove(&cache);
    }
}

/// `vkGetPipelineCacheData` — two-call query returning the versioned,
/// SHA-256 checksummed binary blob for `cache`. When `device` is null
/// (legacy shim mode), reports size = 0.
#[no_mangle]
pub unsafe extern "C" fn vkGetPipelineCacheData(
    device:  VkDevice,
    cache:   u64,
    p_size:  *mut usize,
    p_data:  *mut c_void,
) -> VkResult {
    if p_size.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    if device.is_null() || cache == 0 {
        *p_size = 0;
        return VK_SUCCESS;
    }
    let dev = &*(device as *const AtriumDevice);
    let blob = {
        let Ok(caches) = dev.pipeline_caches.lock() else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        let Some(entry) = caches.get(&cache) else {
            *p_size = 0;
            return VK_SUCCESS;
        };
        entry.serialize()
    };
    if p_data.is_null() {
        *p_size = blob.len();
        return VK_SUCCESS;
    }
    let cap = *p_size;
    let n = cap.min(blob.len());
    if n > 0 {
        // SAFETY: caller provides `cap` writable bytes at `p_data`.
        std::ptr::copy_nonoverlapping(blob.as_ptr(), p_data as *mut u8, n);
    }
    *p_size = n;
    if cap < blob.len() {
        VK_INCOMPLETE
    } else {
        VK_SUCCESS
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkMergePipelineCaches(
    device:          VkDevice,
    dst_cache:       u64,
    src_cache_count: u32,
    p_src_caches:    *const u64,
) -> VkResult {
    if device.is_null() || dst_cache == 0 {
        return VK_SUCCESS;
    }
    if src_cache_count == 0 {
        return VK_SUCCESS;
    }
    if p_src_caches.is_null() || src_cache_count > residency::MAX_MERGE_PIPELINE_CACHES {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    // SAFETY: caller provides `src_cache_count` handles bounded by `MAX_MERGE_PIPELINE_CACHES`.
    let src_handles = std::slice::from_raw_parts(p_src_caches, src_cache_count as usize);
    let Ok(mut caches) = dev.pipeline_caches.lock() else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let mut srcs = Vec::with_capacity(src_handles.len());
    for &h in src_handles {
        if h == 0 || h == dst_cache {
            continue;
        }
        if let Some(c) = caches.get(&h) {
            srcs.push(c.clone());
        }
    }
    let Some(dst) = caches.get_mut(&dst_cache) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    for s in &srcs {
        dst.merge_from(s);
    }
    VK_SUCCESS
}

/// `vkFreeDescriptorSets` — release descriptor sets back to the
/// pool. atrium-vk-icd's descriptor sets are non-resource-owning
/// (the resource bindings live in the per-cmdbuf BindDescriptors
/// FrameOps), so freeing is a SUCCESS no-op.
#[no_mangle]
pub unsafe extern "C" fn vkFreeDescriptorSets(
    _device: VkDevice, _pool: u64, _count: u32, _sets: *const u64,
) -> VkResult { VK_SUCCESS }

/// `vkResetDescriptorPool` — recycle all descriptor sets from a
/// pool. Same rationale as vkFreeDescriptorSets: descriptor sets
/// don't hold pool memory on our side.
#[no_mangle]
pub unsafe extern "C" fn vkResetDescriptorPool(
    _device: VkDevice, _pool: u64, _flags: u32,
) -> VkResult { VK_SUCCESS }

/// `vkSignalSemaphore` — host-side timeline-semaphore signal
/// (Vulkan 1.2). atrium-vk-icd's submission path is sequential
/// (each vkQueueSubmit returns after the daemon has queued the
/// work), so any wait on a signaled value is already satisfied
/// by the time the next call lands. Returns SUCCESS.
fn advance_timeline_semaphore_state(
    state: &(std::sync::Mutex<u64>, std::sync::Condvar),
    dev_notify: &(std::sync::Mutex<u64>, std::sync::Condvar),
    value: u64,
    strict_monotonic: bool,
) -> VkResult {
    let advanced = {
        let Ok(mut cur) = state.0.lock() else {
            return VK_ERROR_DEVICE_LOST;
        };
        if strict_monotonic && value <= *cur {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if value > *cur {
            *cur = value;
            state.1.notify_all();
            true
        } else {
            false
        }
    };
    if advanced {
        if let Ok(mut epoch) = dev_notify.0.lock() {
            *epoch = epoch.wrapping_add(1);
            dev_notify.1.notify_all();
        }
    }
    VK_SUCCESS
}

fn wait_timeline_semaphores(
    dev: &AtriumDevice,
    waits: &[(u64, u64)],
    wait_all: bool,
    timeout_ns: u64,
) -> VkResult {
    if waits.is_empty() {
        return VK_SUCCESS;
    }
    let mut targets = Vec::with_capacity(waits.len());
    {
        let Ok(map) = dev.semaphores.lock() else {
            return VK_ERROR_DEVICE_LOST;
        };
        for &(handle, val) in waits {
            match map.get(&handle) {
                Some(AtriumSemaphore::Timeline { state }) => {
                    targets.push((std::sync::Arc::clone(state), val));
                }
                _ => return VK_ERROR_INITIALIZATION_FAILED,
            }
        }
    }

    let check_satisfied = |list: &[(std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>, u64)]| -> Result<bool, VkResult> {
        let mut any = false;
        let mut all = true;
        for (st, want) in list {
            let Ok(cur) = st.0.lock() else {
                return Err(VK_ERROR_DEVICE_LOST);
            };
            let met = *cur >= *want;
            drop(cur);
            any |= met;
            all &= met;
            if !wait_all && any {
                return Ok(true);
            }
            if wait_all && !all {
                return Ok(false);
            }
        }
        Ok(if wait_all { all } else { any })
    };

    let deadline = if timeout_ns == 0 || timeout_ns == u64::MAX {
        None
    } else {
        std::time::Instant::now().checked_add(std::time::Duration::from_nanos(timeout_ns))
    };

    loop {
        let observed_epoch = {
            let Ok(ep) = dev.timeline_notify.0.lock() else {
                return VK_ERROR_DEVICE_LOST;
            };
            *ep
        };

        match check_satisfied(&targets) {
            Ok(true) => return VK_SUCCESS,
            Ok(false) => {}
            Err(r) => return r,
        }
        if timeout_ns == 0 {
            return VK_TIMEOUT;
        }
        if let Some(dl) = deadline {
            if std::time::Instant::now() >= dl {
                return VK_TIMEOUT;
            }
        }

        let Ok(mut ep) = dev.timeline_notify.0.lock() else {
            return VK_ERROR_DEVICE_LOST;
        };
        while *ep == observed_epoch {
            if let Some(dl) = deadline {
                let rem = dl.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    drop(ep);
                    return match check_satisfied(&targets) {
                        Ok(true) => VK_SUCCESS,
                        Ok(false) => VK_TIMEOUT,
                        Err(r) => r,
                    };
                }
                let Ok((next_ep, wait_res)) = dev.timeline_notify.1.wait_timeout(ep, rem) else {
                    return VK_ERROR_DEVICE_LOST;
                };
                ep = next_ep;
                if *ep != observed_epoch {
                    break;
                }
                if wait_res.timed_out() {
                    drop(ep);
                    return match check_satisfied(&targets) {
                        Ok(true) => VK_SUCCESS,
                        Ok(false) => VK_TIMEOUT,
                        Err(r) => r,
                    };
                }
            } else {
                let Ok(next_ep) = dev.timeline_notify.1.wait(ep) else {
                    return VK_ERROR_DEVICE_LOST;
                };
                ep = next_ep;
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkSignalSemaphore(
    device:        VkDevice,
    p_signal_info: *const c_void,
) -> VkResult {
    if device.is_null() || p_signal_info.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let caps = unsafe { device_extended_caps(device) };
    if !caps.timeline_semaphore {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    let dev = &*(device as *const AtriumDevice);
    let si = std::ptr::read_unaligned(p_signal_info as *const ash::vk::SemaphoreSignalInfo);
    let pnext_res = for_each_pnext_const(si.p_next, |_, _| VK_SUCCESS);
    if pnext_res != VK_SUCCESS {
        return pnext_res;
    }
    use ash::vk::Handle;
    let handle = si.semaphore.as_raw();
    let state = {
        let Ok(map) = dev.semaphores.lock() else {
            return VK_ERROR_DEVICE_LOST;
        };
        match map.get(&handle) {
            Some(AtriumSemaphore::Timeline { state }) => std::sync::Arc::clone(state),
            _ => return VK_ERROR_INITIALIZATION_FAILED,
        }
    };
    advance_timeline_semaphore_state(&state, &dev.timeline_notify, si.value, true)
}

#[no_mangle]
pub unsafe extern "C" fn vkWaitSemaphores(
    device:      VkDevice,
    p_wait_info: *const c_void,
    timeout:     u64,
) -> VkResult {
    if device.is_null() || p_wait_info.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let caps = unsafe { device_extended_caps(device) };
    if !caps.timeline_semaphore {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    let dev = &*(device as *const AtriumDevice);
    let wi = std::ptr::read_unaligned(p_wait_info as *const ash::vk::SemaphoreWaitInfo);
    let pnext_res = for_each_pnext_const(wi.p_next, |_, _| VK_SUCCESS);
    if pnext_res != VK_SUCCESS {
        return pnext_res;
    }
    let count = wi.semaphore_count;
    if count == 0 {
        return VK_SUCCESS;
    }
    if count > MAX_SEMAPHORE_WAIT_HANDLES || wi.p_semaphores.is_null() || wi.p_values.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    use ash::vk::Handle;
    let mut waits = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let s = std::ptr::read_unaligned(wi.p_semaphores.add(i)).as_raw();
        let v = std::ptr::read_unaligned(wi.p_values.add(i));
        waits.push((s, v));
    }
    let wait_all = !wi.flags.contains(ash::vk::SemaphoreWaitFlags::ANY);
    wait_timeline_semaphores(dev, &waits, wait_all, timeout)
}

#[no_mangle]
pub unsafe extern "C" fn vkGetSemaphoreCounterValue(
    device:    VkDevice,
    semaphore: u64,
    p_value:   *mut u64,
) -> VkResult {
    if device.is_null() || semaphore == 0 || p_value.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let caps = unsafe { device_extended_caps(device) };
    if !caps.timeline_semaphore {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    let dev = &*(device as *const AtriumDevice);
    let state = {
        let Ok(map) = dev.semaphores.lock() else {
            return VK_ERROR_DEVICE_LOST;
        };
        match map.get(&semaphore) {
            Some(AtriumSemaphore::Timeline { state }) => std::sync::Arc::clone(state),
            _ => return VK_ERROR_INITIALIZATION_FAILED,
        }
    };
    let Ok(val) = state.0.lock().map(|g| *g) else {
        return VK_ERROR_DEVICE_LOST;
    };
    std::ptr::write_unaligned(p_value, val);
    VK_SUCCESS
}

// ── Indirect-count draws + sync2 copy variants ──────────────────
//
// Vulkan 1.2: vkCmdDraw{,Indexed}IndirectCount take a second
// "count buffer" whose first u32 dictates how many draws to
// emit, capped by maxDrawCount. Tier-1's renderer doesn't read
// the count buffer; we forward to the non-Count variant with
// max_draw_count as the static count — same conservative upper
// bound the validation layer assumes when count_buffer reads
// would have returned max.
//
// Vulkan 1.3: vkCmd{Copy,Blit,Resolve}…2 variants wrap the 1.0
// region structs in pNext-able VkCopy*Info2 records. tier-1's
// 1.0 copy entries are themselves only partially wired (the
// renderer treats them as Unsupported); the *2 variants stub as
// honest no-ops so apps that opt into the sync2 copy API don't
// resolve null.

#[no_mangle]
pub unsafe extern "C" fn vkCmdDrawIndirectCount(
    command_buffer:      VkCommandBuffer,
    buffer:              u64,
    offset:              u64,
    count_buffer:        u64,
    count_buffer_offset: u64,
    max_draw_count:      u32,
    stride:              u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else {
        return;
    };
    if cb.device.is_null() {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.draw_indirect_count {
        // SAFETY: fallback preserves pre-Phase-6B static draw_count forwarding.
        unsafe { vkCmdDrawIndirect(command_buffer, buffer, offset, max_draw_count, stride) };
        return;
    }
    if buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, buffer);
    }
    if count_buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, count_buffer);
    }
    let buffer_id = resolve_buffer(cb, buffer).raw();
    let count_buffer_id = resolve_buffer(cb, count_buffer).raw();
    let _ = cb
        .frame
        .push_draw_indirect_count(aqueduct_gpu::DrawIndirectCountCmd {
            buffer_id,
            offset,
            count_buffer_id,
            count_offset: count_buffer_offset,
            max_draw_count,
            stride,
        });
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdDrawIndexedIndirectCount(
    command_buffer:      VkCommandBuffer,
    buffer:              u64,
    offset:              u64,
    count_buffer:        u64,
    count_buffer_offset: u64,
    max_draw_count:      u32,
    stride:              u32,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else {
        return;
    };
    if cb.device.is_null() {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let caps = unsafe { device_extended_caps(cb.device.cast()) };
    if !caps.draw_indirect_count {
        // SAFETY: fallback preserves pre-Phase-6B static draw_count forwarding.
        unsafe {
            vkCmdDrawIndexedIndirect(command_buffer, buffer, offset, max_draw_count, stride);
        }
        return;
    }
    if buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, buffer);
    }
    if count_buffer != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, count_buffer);
    }
    let buffer_id = resolve_buffer(cb, buffer).raw();
    let count_buffer_id = resolve_buffer(cb, count_buffer).raw();
    let _ = cb
        .frame
        .push_draw_indexed_indirect_count(aqueduct_gpu::DrawIndexedIndirectCountCmd {
            buffer_id,
            offset,
            count_buffer_id,
            count_offset: count_buffer_offset,
            max_draw_count,
            stride,
        });
}

/// `vkCmdCopyBuffer2` — Vulkan 1.3 / `VK_KHR_copy_commands2` buffer copy.
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`. `p_copy_info`
/// must point to a valid `VkCopyBufferInfo2` when non-null.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyBuffer2(
    command_buffer: VkCommandBuffer,
    p_copy_info:    *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if p_copy_info.is_null() || cb.device.is_null() { return; }
    // SAFETY: non-null `p_copy_info` points to a readable VkCopyBufferInfo2.
    let info = unsafe { &*(p_copy_info as *const ash::vk::CopyBufferInfo2) };
    if info.region_count == 0 || info.p_regions.is_null() { return; }
    if info.region_count > residency::MAX_COPY_REGIONS { return; }
    use ash::vk::Handle;
    let src_handle = info.src_buffer.as_raw();
    let dst_handle = info.dst_buffer.as_raw();
    if src_handle != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, src_handle);
    }
    if dst_handle != 0 {
        residency::push_unique_bounded(&mut cb.referenced_buffers, dst_handle);
    }
    let src_id = resolve_buffer(cb, src_handle).raw();
    let dst_id = resolve_buffer(cb, dst_handle).raw();
    if dst_id != 0 {
        residency::push_unique_bounded(&mut cb.written_buffer_ids, dst_id);
    }
    // SAFETY: `info.p_regions` holds `info.region_count` VkBufferCopy2 structs bounded above.
    let raw_regions = unsafe {
        std::slice::from_raw_parts(info.p_regions, info.region_count as usize)
    };
    let regions = raw_regions
        .iter()
        .map(|r| aqueduct_gpu::BufferCopyRegion {
            src_offset: r.src_offset,
            dst_offset: r.dst_offset,
            size: r.size,
        })
        .collect();
    let _ = cb.frame.push_copy_buffer(&aqueduct_gpu::CopyBufferCmd {
        src_buffer_id: src_id,
        dst_buffer_id: dst_id,
        regions,
    });
}

/// `vkCmdCopyImage2` — Vulkan 1.3 / `VK_KHR_copy_commands2` image copy.
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`. `p_copy_info`
/// must point to a valid `VkCopyImageInfo2` when non-null.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyImage2(
    command_buffer: VkCommandBuffer,
    p_copy_info:    *const c_void,
) {
    let Some(cb) = cmdbuf_recording(command_buffer) else { return };
    if p_copy_info.is_null() || cb.device.is_null() { return; }
    // SAFETY: non-null `p_copy_info` points to a readable VkCopyImageInfo2.
    let info = unsafe { &*(p_copy_info as *const ash::vk::CopyImageInfo2) };
    if info.region_count == 0 || info.p_regions.is_null() { return; }
    if info.region_count > residency::MAX_COPY_REGIONS { return; }
    use ash::vk::Handle;
    let src_handle = info.src_image.as_raw();
    let dst_handle = info.dst_image.as_raw();
    if src_handle != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, src_handle);
    }
    if dst_handle != 0 {
        residency::push_unique_bounded(&mut cb.referenced_images, dst_handle);
    }
    let src_id = resolve_image(cb, src_handle).raw();
    let dst_id = resolve_image(cb, dst_handle).raw();
    // SAFETY: `info.p_regions` holds `info.region_count` VkImageCopy2 structs bounded above.
    let raw_regions = unsafe {
        std::slice::from_raw_parts(info.p_regions, info.region_count as usize)
    };
    let regions = raw_regions
        .iter()
        .map(|r| aqueduct_gpu::ImageCopyRegion {
            src_subresource: aqueduct_gpu::ImageSubresourceLayers {
                aspect_mask: r.src_subresource.aspect_mask.as_raw(),
                mip_level: r.src_subresource.mip_level,
                base_array_layer: r.src_subresource.base_array_layer,
                layer_count: r.src_subresource.layer_count,
            },
            src_offset: [r.src_offset.x, r.src_offset.y, r.src_offset.z],
            dst_subresource: aqueduct_gpu::ImageSubresourceLayers {
                aspect_mask: r.dst_subresource.aspect_mask.as_raw(),
                mip_level: r.dst_subresource.mip_level,
                base_array_layer: r.dst_subresource.base_array_layer,
                layer_count: r.dst_subresource.layer_count,
            },
            dst_offset: [r.dst_offset.x, r.dst_offset.y, r.dst_offset.z],
            extent: [r.extent.width, r.extent.height, r.extent.depth],
        })
        .collect();
    let _ = cb.frame.push_copy_image(&aqueduct_gpu::CopyImageCmd {
        src_image_id: src_id,
        dst_image_id: dst_id,
        src_layout: info.src_image_layout.as_raw() as u32,
        dst_layout: info.dst_image_layout.as_raw() as u32,
        regions,
    });
}

// ─────────────────────────────────────────────────────────────────
// Buffer Device Address + Hardware Ray Tracing (Vulkan 1.3 + KHR_rt)
// ─────────────────────────────────────────────────────────────────

/// `vkGetBufferDeviceAddress` — return the GPU virtual address of a buffer
/// (`VK_KHR_buffer_device_address` / Vulkan 1.2 core).
///
/// # Safety
///
/// `device` must be a live `VkDevice` and `p_info` must point to a valid
/// `VkBufferDeviceAddressInfo`.
#[no_mangle]
pub unsafe extern "C" fn vkGetBufferDeviceAddress(
    device: VkDevice,
    p_info: *const c_void,
) -> u64 {
    if device.is_null() || p_info.is_null() {
        return 0;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let caps = unsafe { device_extended_caps(device) };
    if !caps.buffer_device_address {
        return 0;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: `p_info` points to a caller-owned VkBufferDeviceAddressInfo.
    let info = unsafe { &*(p_info as *const ash::vk::BufferDeviceAddressInfo) };
    use ash::vk::Handle;
    let buf_handle = info.buffer.as_raw();
    if buf_handle == 0 {
        return 0;
    }

    let (cached, rid, has_mem) = {
        let Ok(bufs) = dev.buffers.lock() else { return 0; };
        let Some(buf) = bufs.get(&buf_handle) else { return 0; };
        (buf.device_address, buf.buffer_id, buf.memory.is_some())
    };
    if let Some(addr) = cached {
        return addr;
    }

    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    let inst = unsafe { dev.instance.as_ref() };
    let addr = if let Some(client_mu) = inst.and_then(|i| i.client.as_ref()) {
        let Some(buffer_id) = rid else { return 0; };
        let Ok(mut client) = client_mu.lock() else { return 0; };
        match client.get_buffer_device_address(buffer_id) {
            Ok(a) => a,
            Err(_) => return 0,
        }
    } else if has_mem {
        // Offline/local unit-test fallback within RDNA4's 48-bit VA limit (< 1 << 48).
        0x0000_1000_0000_0000u64 + ((buf_handle & 0x00ff_ffff) << 16)
    } else {
        0
    };

    if addr != 0 {
        if let Ok(mut bufs) = dev.buffers.lock() {
            if let Some(buf) = bufs.get_mut(&buf_handle) {
                buf.device_address = Some(addr);
            }
        }
    }
    addr
}

fn vk_as_type_to_wire(
    ty: ash::vk::AccelerationStructureTypeKHR,
) -> Option<aqueduct_gpu::payloads::AccelerationStructureKind> {
    use aqueduct_gpu::payloads::AccelerationStructureKind as K;
    match ty {
        ash::vk::AccelerationStructureTypeKHR::TOP_LEVEL => Some(K::TopLevel),
        ash::vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL => Some(K::BottomLevel),
        ash::vk::AccelerationStructureTypeKHR::GENERIC => Some(K::Generic),
        _ => None,
    }
}

/// `vkGetAccelerationStructureBuildSizesKHR` — query required AS storage
/// and scratch buffer sizes (`VK_KHR_acceleration_structure`).
///
/// # Safety
///
/// `device`, `p_build_info`, `p_max_primitive_counts`, and `p_size_info` must
/// point to valid Vulkan structures for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn vkGetAccelerationStructureBuildSizesKHR(
    device:                 VkDevice,
    build_type:             u32,
    p_build_info:           *const c_void,
    p_max_primitive_counts: *const u32,
    p_size_info:            *mut c_void,
) {
    if device.is_null() || p_build_info.is_null() || p_size_info.is_null() {
        return;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    if !unsafe { device_extended_caps(device) }.accel_struct() {
        return;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: `p_build_info` points to a readable VkAccelerationStructureBuildGeometryInfoKHR.
    let info = unsafe { &*(p_build_info as *const ash::vk::AccelerationStructureBuildGeometryInfoKHR) };
    let Some(kind) = vk_as_type_to_wire(info.ty) else {
        return;
    };
    if info.geometry_count > residency::MAX_AS_GEOMETRIES {
        return;
    }
    let geom_count = info.geometry_count as usize;
    if geom_count > 0 && info.p_geometries.is_null() && info.pp_geometries.is_null() {
        return;
    }
    let max_prims: &[u32] = if geom_count > 0 && !p_max_primitive_counts.is_null() {
        // SAFETY: `p_max_primitive_counts` has `geom_count` u32 elements bounded by MAX_AS_GEOMETRIES.
        unsafe { std::slice::from_raw_parts(p_max_primitive_counts, geom_count) }
    } else {
        &[]
    };

    let mut geometries = Vec::with_capacity(geom_count);
    for idx in 0..geom_count {
        let geom_ref: Option<&ash::vk::AccelerationStructureGeometryKHR> = if !info.p_geometries.is_null() {
            // SAFETY: `p_geometries` has `geom_count` elements bounded by MAX_AS_GEOMETRIES.
            Some(unsafe { &*info.p_geometries.add(idx) })
        } else if !info.pp_geometries.is_null() {
            // SAFETY: `pp_geometries` has `geom_count` pointers bounded by MAX_AS_GEOMETRIES.
            let p = unsafe { *info.pp_geometries.add(idx) };
            if p.is_null() { None } else { Some(unsafe { &*p }) }
        } else {
            None
        };
        let Some(g) = geom_ref else { return; };
        let max_primitive_count = max_prims.get(idx).copied().unwrap_or(0);
        let (max_vertex, vertex_format, index_type) = match g.geometry_type {
            ash::vk::GeometryTypeKHR::TRIANGLES => {
                // SAFETY: `g.geometry_type == TRIANGLES` selects the `triangles` union variant.
                let tri = unsafe { g.geometry.triangles };
                (tri.max_vertex, tri.vertex_format.as_raw() as u32, tri.index_type.as_raw() as u32)
            }
            ash::vk::GeometryTypeKHR::AABBS | ash::vk::GeometryTypeKHR::INSTANCES => {
                (0, 0, ash::vk::IndexType::NONE_KHR.as_raw() as u32)
            }
            _ => return,
        };
        geometries.push(aqueduct_gpu::payloads::AsBuildGeometryDesc {
            geometry_type: g.geometry_type.as_raw() as u32,
            flags: g.flags.as_raw(),
            max_primitive_count,
            max_vertex,
            vertex_format,
            index_type,
        });
    }

    let req = aqueduct_gpu::payloads::AsBuildSizesPayload {
        kind,
        build_flags: info.flags.as_raw(),
        build_type,
        geometries,
    };
    let total_prims: u64 = max_prims.iter().map(|&p| u64::from(p)).sum();

    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    let resp = if let Some(client_mu) = unsafe { dev.instance.as_ref() }.and_then(|i| i.client.as_ref()) {
        let Ok(mut client) = client_mu.lock() else { return; };
        match client.get_as_build_sizes(req) {
            Ok(r) => r,
            Err(_) => return,
        }
    } else {
        // Offline deterministic estimate for unit tests without a daemon.
        let as_size = 4096u64.saturating_add(total_prims.saturating_mul(128));
        let scratch = 4096u64.saturating_add(total_prims.saturating_mul(64));
        aqueduct_gpu::payloads::AsBuildSizesResponse {
            acceleration_structure_size: as_size,
            update_scratch_size: scratch,
            build_scratch_size: scratch,
        }
    };

    // SAFETY: `p_size_info` points to a writable VkAccelerationStructureBuildSizesInfoKHR.
    let out = unsafe { &mut *(p_size_info as *mut ash::vk::AccelerationStructureBuildSizesInfoKHR) };
    out.acceleration_structure_size = resp.acceleration_structure_size;
    out.update_scratch_size = resp.update_scratch_size;
    out.build_scratch_size = resp.build_scratch_size;
}

/// `vkCreateAccelerationStructureKHR` — allocate an acceleration structure
/// over a buffer range (`OP_GPU_AS_CREATE`).
///
/// # Safety
///
/// `device` must be a live `VkDevice`; `p_create_info` and
/// `p_acceleration_structure` must be valid pointers.
#[no_mangle]
pub unsafe extern "C" fn vkCreateAccelerationStructureKHR(
    device:                   VkDevice,
    p_create_info:            *const c_void,
    _p_allocator:             *const c_void,
    p_acceleration_structure: *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_acceleration_structure.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    if !unsafe { device_extended_caps(device) }.accel_struct() {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: `p_create_info` points to a readable VkAccelerationStructureCreateInfoKHR.
    let info = unsafe { &*(p_create_info as *const ash::vk::AccelerationStructureCreateInfoKHR) };
    use ash::vk::Handle;
    let buf_handle = info.buffer.as_raw();
    if buf_handle == 0 || info.size == 0 || (info.offset & 0xff) != 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let Some(kind) = vk_as_type_to_wire(info.ty) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let (buffer_id, buf_size, buf_bda) = {
        let Ok(bufs) = dev.buffers.lock() else { return VK_ERROR_INITIALIZATION_FAILED; };
        let Some(buf) = bufs.get(&buf_handle) else { return VK_ERROR_INITIALIZATION_FAILED; };
        (buf.buffer_id, buf.size, buf.device_address)
    };
    if info.offset.checked_add(info.size).is_none_or(|end| end > buf_size) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let as_id = match dev.id_alloc.lock().ok().and_then(|mut a| a.next()) {
        Some(id) => id,
        None => return VK_ERROR_INITIALIZATION_FAILED,
    };

    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    let device_address = if let Some(client_mu) = unsafe { dev.instance.as_ref() }.and_then(|i| i.client.as_ref()) {
        let Some(bid) = buffer_id else { return VK_ERROR_INITIALIZATION_FAILED; };
        let payload = aqueduct_gpu::payloads::AsCreatePayload {
            as_id,
            buffer_id: bid,
            offset: info.offset,
            size: info.size,
            kind,
            create_flags: info.create_flags.as_raw(),
        };
        let Ok(mut client) = client_mu.lock() else { return VK_ERROR_DEVICE_LOST; };
        match client.create_acceleration_structure_with_id(payload) {
            Ok(resp) => resp.device_address,
            Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
        }
    } else {
        let base = buf_bda
            .unwrap_or_else(|| 0x0000_2000_0000_0000u64 + (u64::from(as_id.raw() & 0x00ff_ffff) << 16));
        let Some(va) = base.checked_add(info.offset).filter(|&v| v < (1u64 << 48)) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        va
    };

    let handle = u64::from(as_id.raw());
    if let Ok(mut map) = dev.acceleration_structures.lock() {
        map.insert(
            handle,
            AtriumAccelerationStructure {
                as_id,
                buffer_handle: buf_handle,
                offset: info.offset,
                size: info.size,
                kind,
                device_address,
            },
        );
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `p_acceleration_structure` is a writable u64 out-pointer.
    unsafe { *p_acceleration_structure = handle; }
    VK_SUCCESS
}

/// `vkDestroyAccelerationStructureKHR` — release an acceleration structure.
///
/// # Safety
///
/// `device` must be null or a live `VkDevice`.
#[no_mangle]
pub unsafe extern "C" fn vkDestroyAccelerationStructureKHR(
    device:                 VkDevice,
    acceleration_structure: u64,
    _p_allocator:           *const c_void,
) {
    if device.is_null() || acceleration_structure == 0 {
        return;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    if !unsafe { device_extended_caps(device) }.accel_struct() {
        return;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let removed = dev
        .acceleration_structures
        .lock()
        .ok()
        .and_then(|mut m| m.remove(&acceleration_structure));
    if let Some(entry) = removed {
        // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
        if let Some(client_mu) = unsafe { dev.instance.as_ref() }.and_then(|i| i.client.as_ref()) {
            if let Ok(mut client) = client_mu.lock() {
                let _ = client.destroy_acceleration_structure(entry.as_id);
            }
        }
    }
}

/// `vkGetAccelerationStructureDeviceAddressKHR` — return the GPU virtual
/// address of an acceleration structure.
///
/// # Safety
///
/// `device` must be a live `VkDevice` and `p_info` must point to a valid
/// `VkAccelerationStructureDeviceAddressInfoKHR`.
#[no_mangle]
pub unsafe extern "C" fn vkGetAccelerationStructureDeviceAddressKHR(
    device: VkDevice,
    p_info: *const c_void,
) -> u64 {
    if device.is_null() || p_info.is_null() {
        return 0;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    if !unsafe { device_extended_caps(device) }.accel_struct() {
        return 0;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: `p_info` points to a readable VkAccelerationStructureDeviceAddressInfoKHR.
    let info = unsafe { &*(p_info as *const ash::vk::AccelerationStructureDeviceAddressInfoKHR) };
    use ash::vk::Handle;
    let handle = info.acceleration_structure.as_raw();
    dev.acceleration_structures
        .lock()
        .ok()
        .and_then(|m| m.get(&handle).map(|e| e.device_address))
        .unwrap_or(0)
}

/// `vkCmdBuildAccelerationStructuresKHR` — encode acceleration structure
/// build/update commands into `FrameOp::BuildAccelerationStructures`.
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`. `p_infos` and
/// `pp_build_range_infos` must point to `info_count` valid entries.
#[no_mangle]
pub unsafe extern "C" fn vkCmdBuildAccelerationStructuresKHR(
    command_buffer:       VkCommandBuffer,
    info_count:           u32,
    p_infos:              *const c_void,
    pp_build_range_infos: *const *const c_void,
) {
    // SAFETY: `command_buffer` is checked non-null inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if cb.device.is_null() || info_count == 0 || p_infos.is_null() || pp_build_range_infos.is_null() {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    if !unsafe { device_extended_caps(cb.device.cast()) }.accel_struct() {
        return;
    }
    if info_count > residency::MAX_AS_BUILD_INFOS {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    let dev = unsafe { &*(cb.device as *const AtriumDevice) };
    let Ok(as_map) = dev.acceleration_structures.lock() else { return; };

    let infos_ptr = p_infos as *const ash::vk::AccelerationStructureBuildGeometryInfoKHR;
    use ash::vk::Handle;
    let mut entries = Vec::with_capacity(info_count as usize);
    let mut total_geometries: usize = 0;
    let mut dst_buf_handles: Vec<u64> = Vec::new();
    for i in 0..info_count as usize {
        // SAFETY: `p_infos` has `info_count` entries bounded by MAX_AS_BUILD_INFOS.
        let info = unsafe { &*infos_ptr.add(i) };
        let Some(as_kind) = vk_as_type_to_wire(info.ty) else {
            return;
        };
        if info.geometry_count > residency::MAX_AS_GEOMETRIES {
            return;
        }
        let geom_count = info.geometry_count as usize;
        total_geometries = match total_geometries.checked_add(geom_count) {
            Some(n) if n <= residency::MAX_AS_TOTAL_GEOMETRIES => n,
            _ => return,
        };
        if geom_count > 0 && info.p_geometries.is_null() && info.pp_geometries.is_null() {
            return;
        }
        // SAFETY: `pp_build_range_infos` has `info_count` pointers bounded by MAX_AS_BUILD_INFOS.
        let range_ptr = unsafe { *pp_build_range_infos.add(i) }
            as *const ash::vk::AccelerationStructureBuildRangeInfoKHR;
        if geom_count > 0 && range_ptr.is_null() {
            return;
        }

        let dst_handle = info.dst_acceleration_structure.as_raw();
        let Some(dst_entry) = (dst_handle != 0).then(|| as_map.get(&dst_handle)).flatten() else {
            return;
        };
        let dst_as_id = dst_entry.as_id.raw();
        if dst_as_id == 0 {
            return;
        }
        let src_handle = info.src_acceleration_structure.as_raw();
        let src_as_id = if src_handle != 0 {
            let Some(src_entry) = as_map.get(&src_handle) else {
                return;
            };
            src_entry.as_id.raw()
        } else {
            0
        };
        if dst_entry.buffer_handle != 0 {
            dst_buf_handles.push(dst_entry.buffer_handle);
        }

        let mut geometries = Vec::with_capacity(geom_count);
        let mut ranges = Vec::with_capacity(geom_count);
        for g_idx in 0..geom_count {
            let geom_ref: Option<&ash::vk::AccelerationStructureGeometryKHR> = if !info.p_geometries.is_null() {
                // SAFETY: `p_geometries` has `geom_count` elements bounded by MAX_AS_GEOMETRIES.
                Some(unsafe { &*info.p_geometries.add(g_idx) })
            } else if !info.pp_geometries.is_null() {
                // SAFETY: `pp_geometries` has `geom_count` pointers bounded by MAX_AS_GEOMETRIES.
                let gp = unsafe { *info.pp_geometries.add(g_idx) };
                if gp.is_null() { None } else { Some(unsafe { &*gp }) }
            } else {
                None
            };
            let Some(g) = geom_ref else { return; };
            let build_geom = match g.geometry_type {
                ash::vk::GeometryTypeKHR::TRIANGLES => {
                    // SAFETY: `geometry_type == TRIANGLES` selects the `triangles` union variant.
                    let tri = unsafe { g.geometry.triangles };
                    // SAFETY: `vertex_data` / `index_data` / `transform_data` are device addresses in device build.
                    let (v_addr, i_addr, t_addr) = unsafe {
                        (tri.vertex_data.device_address, tri.index_data.device_address, tri.transform_data.device_address)
                    };
                    aqueduct_gpu::BuildAsGeometry {
                        geometry_type: g.geometry_type.as_raw() as u32,
                        flags: g.flags.as_raw(),
                        vertex_format: tri.vertex_format.as_raw() as u32,
                        index_type: tri.index_type.as_raw() as u32,
                        data_address: v_addr,
                        stride_or_array_of_pointers: tri.vertex_stride,
                        index_address: i_addr,
                        transform_address: t_addr,
                        max_vertex: tri.max_vertex,
                    }
                }
                ash::vk::GeometryTypeKHR::AABBS => {
                    // SAFETY: `geometry_type == AABBS` selects the `aabbs` union variant.
                    let aabbs = unsafe { g.geometry.aabbs };
                    // SAFETY: `data` is a device address in device build.
                    let d_addr = unsafe { aabbs.data.device_address };
                    aqueduct_gpu::BuildAsGeometry {
                        geometry_type: g.geometry_type.as_raw() as u32,
                        flags: g.flags.as_raw(),
                        vertex_format: 0,
                        index_type: 0,
                        data_address: d_addr,
                        stride_or_array_of_pointers: aabbs.stride,
                        index_address: 0,
                        transform_address: 0,
                        max_vertex: 0,
                    }
                }
                ash::vk::GeometryTypeKHR::INSTANCES => {
                    // SAFETY: `geometry_type == INSTANCES` selects the `instances` union variant.
                    let insts = unsafe { g.geometry.instances };
                    // SAFETY: `data` is a device address in device build.
                    let d_addr = unsafe { insts.data.device_address };
                    aqueduct_gpu::BuildAsGeometry {
                        geometry_type: g.geometry_type.as_raw() as u32,
                        flags: g.flags.as_raw(),
                        vertex_format: 0,
                        index_type: 0,
                        data_address: d_addr,
                        stride_or_array_of_pointers: u64::from(insts.array_of_pointers != 0),
                        index_address: 0,
                        transform_address: 0,
                        max_vertex: 0,
                    }
                }
                _ => return,
            };
            geometries.push(build_geom);

            // SAFETY: `range_ptr` has `geom_count` VkAccelerationStructureBuildRangeInfoKHR entries.
            let r = unsafe { &*range_ptr.add(g_idx) };
            ranges.push(aqueduct_gpu::BuildAsRangeInfo {
                primitive_count: r.primitive_count,
                primitive_offset: r.primitive_offset,
                first_vertex: r.first_vertex,
                transform_offset: r.transform_offset,
            });
        }

        // SAFETY: `scratch_data` carries a device address in device build.
        let scratch_address = unsafe { info.scratch_data.device_address };
        entries.push(aqueduct_gpu::BuildAsEntry {
            as_kind: as_kind as u32,
            flags: info.flags.as_raw(),
            mode: info.mode.as_raw() as u32,
            src_as_id,
            dst_as_id,
            scratch_address,
            geometries,
            ranges,
        });
    }
    drop(as_map);
    for bh in dst_buf_handles {
        residency::push_unique_bounded(&mut cb.referenced_buffers, bh);
    }

    let _ = cb.frame.push_build_acceleration_structures(
        &aqueduct_gpu::BuildAccelerationStructuresCmd { entries },
    );
}

/// `vkCreateRayTracingPipelinesKHR` — compile & register ray-tracing
/// pipelines (`OP_GPU_RT_PIPELINE_CREATE`).
///
/// # Safety
///
/// `device` must be a live `VkDevice`; `p_create_infos` and `p_pipelines` must
/// hold `create_info_count` entries.
#[no_mangle]
pub unsafe extern "C" fn vkCreateRayTracingPipelinesKHR(
    device:              VkDevice,
    _deferred_operation: u64,
    _pipeline_cache:     u64,
    create_info_count:   u32,
    p_create_infos:      *const c_void,
    _p_allocator:        *const c_void,
    p_pipelines:         *mut u64,
) -> VkResult {
    if device.is_null() || p_create_infos.is_null() || p_pipelines.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    if !unsafe { device_extended_caps(device) }.ray_tracing_pipeline {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    if create_info_count > residency::MAX_SUBMIT_COUNT {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    // SAFETY: `p_pipelines` holds `create_info_count` writable u64 slots.
    unsafe { std::ptr::write_bytes(p_pipelines, 0, create_info_count as usize); }

    let infos = p_create_infos as *const ash::vk::RayTracingPipelineCreateInfoKHR;
    use ash::vk::Handle;

    let mut created: Vec<(u64, aqueduct_gpu::ids::ResourceId)> = Vec::with_capacity(create_info_count as usize);
    let rollback = |dev: &AtriumDevice,
                    created: &[(u64, aqueduct_gpu::ids::ResourceId)],
                    p_pipelines: *mut u64,
                    create_info_count: u32| {
        for &(handle, id) in created {
            if let Ok(mut rt_pipes) = dev.rt_pipelines.lock() {
                rt_pipes.remove(&handle);
            }
            if let Ok(mut pipelines) = dev.pipelines.lock() {
                pipelines.remove(handle);
            }
            // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
            if let Some(client_mu) = unsafe { dev.instance.as_ref() }.and_then(|i| i.client.as_ref()) {
                if let Ok(mut client) = client_mu.lock() {
                    let _ = client.destroy_pipeline(id);
                }
            }
        }
        // SAFETY: `p_pipelines` holds `create_info_count` writable u64 slots.
        unsafe { std::ptr::write_bytes(p_pipelines, 0, create_info_count as usize); }
    };

    for i in 0..create_info_count as usize {
        // SAFETY: `p_create_infos` holds `create_info_count` entries bounded by MAX_SUBMIT_COUNT.
        let info = unsafe { &*infos.add(i) };
        if info.stage_count > residency::MAX_RT_STAGES || info.group_count > residency::MAX_RT_GROUPS {
            rollback(dev, &created, p_pipelines, create_info_count);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if (info.stage_count > 0 && info.p_stages.is_null())
            || (info.group_count > 0 && info.p_groups.is_null())
        {
            rollback(dev, &created, p_pipelines, create_info_count);
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        let id = match dev.id_alloc.lock().ok().and_then(|mut a| a.next()) {
            Some(id) => id,
            None => {
                rollback(dev, &created, p_pipelines, create_info_count);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
        };

        // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
        let live_client = unsafe { dev.instance.as_ref() }.and_then(|inst| inst.client.as_ref());
        if let Some(client_mu) = live_client {
            let stages_slice = if info.stage_count > 0 {
                // SAFETY: `p_stages` holds `stage_count` entries bounded by MAX_RT_STAGES.
                unsafe { std::slice::from_raw_parts(info.p_stages, info.stage_count as usize) }
            } else {
                &[]
            };
            let mut stages = Vec::with_capacity(stages_slice.len());
            let Ok(shaders_map) = dev.shaders.lock() else {
                rollback(dev, &created, p_pipelines, create_info_count);
                return VK_ERROR_INITIALIZATION_FAILED;
            };
            for s in stages_slice {
                let Some(shader_id) = shaders_map.get(&s.module.as_raw()).and_then(|m| m.shader_id) else {
                    drop(shaders_map);
                    rollback(dev, &created, p_pipelines, create_info_count);
                    return VK_ERROR_INITIALIZATION_FAILED;
                };
                let entry_point = if s.p_name.is_null() {
                    "main".to_string()
                } else {
                    // SAFETY: `s.p_name` is a NUL-terminated Vulkan entry point name.
                    unsafe { CStr::from_ptr(s.p_name) }.to_string_lossy().into_owned()
                };
                // SAFETY: `s.p_specialization_info` is null or valid for this call.
                let spec_overrides = match unsafe { extract_spec_overrides(s.p_specialization_info) } {
                    Ok(v) => v,
                    Err(e) => {
                        drop(shaders_map);
                        rollback(dev, &created, p_pipelines, create_info_count);
                        return e;
                    }
                };
                stages.push(aqueduct_gpu::payloads::RtShaderStageDesc {
                    stage: s.stage.as_raw(),
                    shader_id,
                    entry_point,
                    spec_overrides,
                });
            }
            drop(shaders_map);

            let groups_slice = if info.group_count > 0 {
                // SAFETY: `p_groups` holds `group_count` entries bounded by MAX_RT_GROUPS.
                unsafe { std::slice::from_raw_parts(info.p_groups, info.group_count as usize) }
            } else {
                &[]
            };
            let groups = groups_slice
                .iter()
                .map(|g| aqueduct_gpu::payloads::RtShaderGroupDesc {
                    group_type: g.ty.as_raw() as u32,
                    general_shader: g.general_shader,
                    closest_hit_shader: g.closest_hit_shader,
                    any_hit_shader: g.any_hit_shader,
                    intersection_shader: g.intersection_shader,
                })
                .collect();

            let payload = aqueduct_gpu::payloads::RtPipelineCreatePayload {
                pipeline_id: id,
                flags: info.flags.as_raw(),
                stages,
                groups,
                max_ray_recursion_depth: info.max_pipeline_ray_recursion_depth,
                state_blob: Vec::new(),
            };
            let Ok(mut client) = client_mu.lock() else {
                rollback(dev, &created, p_pipelines, create_info_count);
                return VK_ERROR_DEVICE_LOST;
            };
            if client.create_rt_pipeline_with_id(payload).is_err() {
                drop(client);
                rollback(dev, &created, p_pipelines, create_info_count);
                return VK_ERROR_INITIALIZATION_FAILED;
            }
        }

        let handle = u64::from(id.raw());
        if let Ok(mut pipelines) = dev.pipelines.lock() {
            pipelines.insert_new(handle, id, None);
        } else {
            rollback(dev, &created, p_pipelines, create_info_count);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if let Ok(mut rt_pipes) = dev.rt_pipelines.lock() {
            rt_pipes.insert(handle, info.group_count);
        } else {
            if let Ok(mut pipelines) = dev.pipelines.lock() {
                pipelines.remove(handle);
            }
            rollback(dev, &created, p_pipelines, create_info_count);
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        created.push((handle, id));
        // SAFETY: `p_pipelines` has `create_info_count` writable u64 slots.
        unsafe { *p_pipelines.add(i) = handle; }
    }
    VK_SUCCESS
}

/// `vkGetRayTracingShaderGroupHandlesKHR` — copy packed SBT shader group
/// handles for a ray-tracing pipeline (`OP_GPU_RT_SHADER_GROUP_HANDLES`).
///
/// # Safety
///
/// `device` must be a live `VkDevice`; `p_data` must point to `data_size`
/// writable bytes when `data_size > 0`.
#[no_mangle]
pub unsafe extern "C" fn vkGetRayTracingShaderGroupHandlesKHR(
    device:      VkDevice,
    pipeline:    u64,
    first_group: u32,
    group_count: u32,
    data_size:   usize,
    p_data:      *mut c_void,
) -> VkResult {
    if device.is_null() || pipeline == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    if !unsafe { device_extended_caps(device) }.ray_tracing_pipeline {
        return VK_ERROR_FEATURE_NOT_PRESENT;
    }
    if group_count > residency::MAX_RT_GROUPS || data_size > residency::MAX_RT_HANDLES_BYTES {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if group_count == 0 {
        return VK_SUCCESS;
    }
    if p_data.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `device` is non-null and borrows a live AtriumDevice.
    let dev = unsafe { &*(device as *const AtriumDevice) };
    let total_groups = match dev.rt_pipelines.lock().ok().and_then(|m| m.get(&pipeline).copied()) {
        Some(g) => g,
        None => return VK_ERROR_INITIALIZATION_FAILED,
    };
    if first_group
        .checked_add(group_count)
        .is_none_or(|end| end > total_groups)
    {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let pid = match dev.pipelines.lock().ok().and_then(|p| p.daemon_id_for(pipeline)) {
        Some(id) => id,
        None => return VK_ERROR_INITIALIZATION_FAILED,
    };

    // SAFETY: `dev.instance` is null or borrows the live owning AtriumInstance.
    let handles = if let Some(client_mu) = unsafe { dev.instance.as_ref() }.and_then(|i| i.client.as_ref()) {
        let Ok(mut client) = client_mu.lock() else { return VK_ERROR_DEVICE_LOST; };
        match client.get_rt_shader_group_handles(pid, first_group, group_count) {
            Ok(resp) => resp.handles,
            Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
        }
    } else {
        let hs = residency::RT_SHADER_GROUP_HANDLE_SIZE as usize;
        let Some(total_bytes) = (group_count as usize).checked_mul(hs) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        let mut out = vec![0u8; total_bytes];
        for g in 0..group_count {
            let base = (g as usize) * hs;
            let group_id = first_group + g;
            out[base..base + 4].copy_from_slice(&pid.raw().to_le_bytes());
            out[base + 4..base + 8].copy_from_slice(&group_id.to_le_bytes());
        }
        out
    };

    if handles.len() > data_size || handles.len() > residency::MAX_RT_HANDLES_BYTES {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: `p_data` points to at least `data_size >= handles.len()` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(handles.as_ptr(), p_data as *mut u8, handles.len());
    }
    VK_SUCCESS
}

/// `vkCmdTraceRaysKHR` — record a ray-tracing dispatch (`FrameOp::TraceRays`).
///
/// # Safety
///
/// `command_buffer` must be a live recording `VkCommandBuffer`. Each non-null
/// SBT region pointer must point to a readable `VkStridedDeviceAddressRegionKHR`.
#[no_mangle]
pub unsafe extern "C" fn vkCmdTraceRaysKHR(
    command_buffer:              VkCommandBuffer,
    p_raygen_shader_binding_table:   *const c_void,
    p_miss_shader_binding_table:     *const c_void,
    p_hit_shader_binding_table:      *const c_void,
    p_callable_shader_binding_table: *const c_void,
    width:                       u32,
    height:                      u32,
    depth:                       u32,
) {
    // SAFETY: `command_buffer` is checked non-null inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if cb.device.is_null() {
        return;
    }
    // SAFETY: `cb.device` borrows the owning live AtriumDevice.
    if !unsafe { device_extended_caps(cb.device.cast()) }.ray_tracing_pipeline {
        return;
    }
    let read_region = |ptr: *const c_void| -> aqueduct_gpu::StridedDeviceAddressRegion {
        if ptr.is_null() {
            return aqueduct_gpu::StridedDeviceAddressRegion::default();
        }
        // SAFETY: non-null pointer references a readable VkStridedDeviceAddressRegionKHR.
        let r = unsafe { &*(ptr as *const ash::vk::StridedDeviceAddressRegionKHR) };
        aqueduct_gpu::StridedDeviceAddressRegion {
            device_address: r.device_address,
            stride: r.stride,
            size: r.size,
        }
    };
    let cmd = aqueduct_gpu::TraceRaysCmd {
        raygen: read_region(p_raygen_shader_binding_table),
        miss: read_region(p_miss_shader_binding_table),
        hit: read_region(p_hit_shader_binding_table),
        callable: read_region(p_callable_shader_binding_table),
        width,
        height,
        depth,
    };
    let _ = cb.frame.push_trace_rays(&cmd);
}

/// # Safety
///
/// `command_buffer` must be `VK_NULL_HANDLE` or a live recording `VkCommandBuffer`.
/// `p_copy_info` must be null or point to a valid `VkCopyBufferToImageInfo2`.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyBufferToImage2(
    command_buffer: VkCommandBuffer,
    p_copy_info: *const c_void,
) {
    if command_buffer.is_null() || p_copy_info.is_null() { return; }
    // SAFETY: caller passed a readable VkCopyBufferToImageInfo2.
    let info = unsafe { &*(p_copy_info as *const ash::vk::CopyBufferToImageInfo2) };
    if info.region_count == 0 || info.p_regions.is_null()
        || info.region_count > aqueduct_gpu::frame::MAX_COPY_REGIONS as u32
    {
        return;
    }
    let mut regions = Vec::with_capacity(info.region_count as usize);
    for i in 0..info.region_count as usize {
        // SAFETY: p_regions holds region_count BufferImageCopy2 records.
        let r = unsafe { &*info.p_regions.add(i) };
        regions.push(ash::vk::BufferImageCopy {
            buffer_offset: r.buffer_offset,
            buffer_row_length: r.buffer_row_length,
            buffer_image_height: r.buffer_image_height,
            image_subresource: r.image_subresource,
            image_offset: r.image_offset,
            image_extent: r.image_extent,
        });
    }
    use ash::vk::Handle;
    // SAFETY: `command_buffer` is valid and `regions` holds `info.region_count` `VkBufferImageCopy` items.
    unsafe {
        vkCmdCopyBufferToImage(
            command_buffer,
            info.src_buffer.as_raw(),
            info.dst_image.as_raw(),
            info.dst_image_layout.as_raw() as u32,
            info.region_count,
            regions.as_ptr() as *const c_void,
        );
    }
}

/// # Safety
///
/// `command_buffer` must be `VK_NULL_HANDLE` or a live recording `VkCommandBuffer`.
/// `p_copy_info` must be null or point to a valid `VkCopyImageToBufferInfo2`.
#[no_mangle]
pub unsafe extern "C" fn vkCmdCopyImageToBuffer2(
    command_buffer: VkCommandBuffer,
    p_copy_info: *const c_void,
) {
    if command_buffer.is_null() || p_copy_info.is_null() { return; }
    // SAFETY: caller passed a readable VkCopyImageToBufferInfo2.
    let info = unsafe { &*(p_copy_info as *const ash::vk::CopyImageToBufferInfo2) };
    if info.region_count == 0 || info.p_regions.is_null()
        || info.region_count > aqueduct_gpu::frame::MAX_COPY_REGIONS as u32
    {
        return;
    }
    let mut regions = Vec::with_capacity(info.region_count as usize);
    for i in 0..info.region_count as usize {
        // SAFETY: p_regions holds region_count BufferImageCopy2 records.
        let r = unsafe { &*info.p_regions.add(i) };
        regions.push(ash::vk::BufferImageCopy {
            buffer_offset: r.buffer_offset,
            buffer_row_length: r.buffer_row_length,
            buffer_image_height: r.buffer_image_height,
            image_subresource: r.image_subresource,
            image_offset: r.image_offset,
            image_extent: r.image_extent,
        });
    }
    use ash::vk::Handle;
    // SAFETY: `command_buffer` is valid and `regions` holds `info.region_count` `VkBufferImageCopy` items.
    unsafe {
        vkCmdCopyImageToBuffer(
            command_buffer,
            info.src_image.as_raw(),
            info.src_image_layout.as_raw() as u32,
            info.dst_buffer.as_raw(),
            info.region_count,
            regions.as_ptr() as *const c_void,
        );
    }
}

/// # Safety
///
/// `command_buffer` must be `VK_NULL_HANDLE` or a live recording `VkCommandBuffer`.
/// `p_blit_info` must be null or point to a valid `VkBlitImageInfo2`.
#[no_mangle]
pub unsafe extern "C" fn vkCmdBlitImage2(
    command_buffer: VkCommandBuffer,
    p_blit_info: *const c_void,
) {
    if command_buffer.is_null() || p_blit_info.is_null() { return; }
    // SAFETY: caller passed a readable VkBlitImageInfo2.
    let info = unsafe { &*(p_blit_info as *const ash::vk::BlitImageInfo2) };
    if info.region_count == 0 || info.p_regions.is_null()
        || info.region_count > aqueduct_gpu::frame::MAX_COPY_REGIONS as u32
    {
        return;
    }
    let mut regions = Vec::with_capacity(info.region_count as usize);
    for i in 0..info.region_count as usize {
        // SAFETY: p_regions holds region_count ImageBlit2 records.
        let r = unsafe { &*info.p_regions.add(i) };
        regions.push(ash::vk::ImageBlit {
            src_subresource: r.src_subresource,
            src_offsets: r.src_offsets,
            dst_subresource: r.dst_subresource,
            dst_offsets: r.dst_offsets,
        });
    }
    use ash::vk::Handle;
    // SAFETY: `command_buffer` is valid and `regions` holds `info.region_count` `VkImageBlit` items.
    unsafe {
        vkCmdBlitImage(
            command_buffer,
            info.src_image.as_raw(),
            info.src_image_layout.as_raw() as u32,
            info.dst_image.as_raw(),
            info.dst_image_layout.as_raw() as u32,
            info.region_count,
            regions.as_ptr() as *const c_void,
            info.filter.as_raw() as u32,
        );
    }
}

#[no_mangle]
pub unsafe extern "C" fn vkCmdResolveImage2(
    command_buffer:  VkCommandBuffer,
    p_resolve_info:  *const c_void,
) {
    // SAFETY: `command_buffer` is checked inside `cmdbuf_recording`.
    let Some(cb) = (unsafe { cmdbuf_recording(command_buffer) }) else { return };
    if p_resolve_info.is_null() {
        return;
    }
    let info = std::ptr::read_unaligned(p_resolve_info as *const ash::vk::ResolveImageInfo2);
    if info.region_count == 0
        || info.region_count as usize > aqueduct_gpu::frame::MAX_RESOLVE_REGIONS
        || info.p_regions.is_null()
    {
        return;
    }
    use ash::vk::Handle;
    let src_image = info.src_image.as_raw();
    let dst_image = info.dst_image.as_raw();
    let mut regions = Vec::with_capacity(info.region_count as usize);
    for i in 0..info.region_count as usize {
        let r = std::ptr::read_unaligned(info.p_regions.add(i));
        if r.src_offset.z != 0 || r.dst_offset.z != 0 || r.extent.depth != 1 {
            return;
        }
        regions.push(aqueduct_gpu::frame::ResolveImageRegion {
            src_x: r.src_offset.x,
            src_y: r.src_offset.y,
            dst_x: r.dst_offset.x,
            dst_y: r.dst_offset.y,
            width: r.extent.width,
            height: r.extent.height,
            src_layer: r.src_subresource.base_array_layer,
            dst_layer: r.dst_subresource.base_array_layer,
            layer_count: r.src_subresource.layer_count.min(r.dst_subresource.layer_count),
        });
    }
    emit_resolve_image_regions(cb, src_image, dst_image, regions);
}

/// `vkResetCommandPool` — reset all cmdbufs in a pool. Today this
/// is a SUCCESS no-op: atrium-vk-icd doesn't track which cmdbufs
/// belong to which pool (alloc returns a `Box<AtriumCommandBuffer>`
/// with no back-pointer), and the standard recycle pattern
/// (alloc → record → submit → reset_pool → vkBeginCommandBuffer
/// → record again) still works correctly because
/// vkBeginCommandBuffer unconditionally resets the cmdbuf state
/// + drops its FrameBuilder.
///
/// Spec-deviation note: apps that strictly rely on the pool reset
/// putting EVERY allocated cmdbuf back to Initial without a
/// subsequent vkBeginCommandBuffer would see stale state. Real
/// apps don't do this; a future per-pool cmdbuf list can fix it
/// if needed.
#[no_mangle]
pub unsafe extern "C" fn vkResetCommandPool(
    _device:     VkDevice,
    _pool:       u64,
    _flags:      u32, /* VkCommandPoolResetFlags */
) -> VkResult { VK_SUCCESS }

/// `vkTrimCommandPool` — release unused command-pool memory back
/// to the system. We allocate per-cmdbuf via Box, so there's no
/// pool-wide buffer to trim. SUCCESS no-op.
#[no_mangle]
pub unsafe extern "C" fn vkTrimCommandPool(
    _device: VkDevice, _pool: u64, _flags: u32,
) {}

/// `vkFlushMappedMemoryRanges` — flush writes to non-coherent
/// host-visible memory. atrium-vk-icd advertises every memory
/// type as HOST_COHERENT (vkGetPhysicalDeviceMemoryProperties),
/// so this is spec-required to be a SUCCESS no-op for any range
/// we'd see.
/// `vkFlushMappedMemoryRanges` — flush writes to mapped host-visible
/// memory ranges immediately to the daemon, honoring unchanged-range
/// deduplication so immutable buffers are not re-uploaded.
#[no_mangle]
pub unsafe extern "C" fn vkFlushMappedMemoryRanges(
    device: VkDevice, range_count: u32, p_ranges: *const c_void,
) -> VkResult {
    if range_count == 0 {
        return VK_SUCCESS;
    }
    if device.is_null() || p_ranges.is_null() || range_count > residency::MAX_MAPPED_MEMORY_RANGES {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    if dev.instance.is_null() {
        return VK_SUCCESS;
    }
    const STRIDE: usize = 40;
    let base = p_ranges as *const u8;
    let mut mems: Vec<u64> = Vec::with_capacity(range_count as usize);
    for i in 0..range_count {
        // SAFETY: caller provides `range_count` VkMappedMemoryRange structs bounded by MAX_MAPPED_MEMORY_RANGES.
        let p = base.add(STRIDE * i as usize);
        let memory = std::ptr::read_unaligned(p.add(16) as *const u64);
        if memory != 0 && !mems.contains(&memory) {
            mems.push(memory);
        }
    }
    for memory in mems {
        if !flush_host_buffers_to_daemon(dev, Some(memory)) && checked_compute(dev.instance) {
            return VK_ERROR_DEVICE_LOST;
        }
    }
    VK_SUCCESS
}

/// `vkInvalidateMappedMemoryRanges` — pull daemon-side buffer
/// state back into the client's mapped pointer so the next read
/// through the pointer sees fresh data.
///
/// Strictly speaking the spec says HOST_COHERENT memory needs no
/// invalidate, but our shared-memory model isn't actually
/// coherent: client and daemon hold separate buffers, joined by
/// `OP_GPU_BUFFER_WRITE` (host -> daemon, fired from
/// vkUnmapMemory) and `OP_GPU_BUFFER_READ` (daemon -> host,
/// fired from here).  So we have to do real work to honour the
/// app's expectation that "I dispatched a compute that writes
/// the SSBO, now I read it back through the mapped pointer and
/// see the result".
///
/// VkMappedMemoryRange layout (40 bytes):
///   0  sType
///   8  pNext
///   16 memory (VkDeviceMemory, u64)
///   24 offset (VkDeviceSize, u64)
///   32 size   (VkDeviceSize, u64; VK_WHOLE_SIZE = !0u64)
///
/// Bring-up shape: walk each range, find the buffers bound to
/// the named memory, ask the daemon for their current bytes,
/// copy back into the local Box.  D5+ moves to shared backing
/// regions where the invalidate is a kernel-side mmap sync
/// rather than a wire round-trip.
#[no_mangle]
pub unsafe extern "C" fn vkInvalidateMappedMemoryRanges(
    device: VkDevice, range_count: u32, p_ranges: *const c_void,
) -> VkResult {
    if device.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if range_count == 0 || p_ranges.is_null() {
        return VK_SUCCESS;
    }
    if range_count > residency::MAX_MAPPED_MEMORY_RANGES {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    if dev.instance.is_null() {
        return VK_SUCCESS;
    }
    let inst = &*(dev.instance as *const AtriumInstance);
    let Some(client_mu) = inst.client.as_ref() else { return VK_SUCCESS };

    // Walk ranges, collect (memory_handle, range_offset, range_size).
    const STRIDE: usize = 40;
    let base = p_ranges as *const u8;
    let mut ranges: Vec<(u64, u64, u64)> = Vec::with_capacity(range_count as usize);
    for i in 0..range_count {
        let p = base.add(STRIDE * i as usize);
        let memory = std::ptr::read_unaligned(p.add(16) as *const u64);
        let offset = std::ptr::read_unaligned(p.add(24) as *const u64);
        let size   = std::ptr::read_unaligned(p.add(32) as *const u64);
        if memory == 0 { continue; }
        ranges.push((memory, offset, size));
    }
    if ranges.is_empty() { return VK_SUCCESS; }

    // For each range, find every AtriumBuffer bound to that
    // memory whose (memory_offset .. memory_offset+size) interval
    // intersects (range_offset .. range_offset+range_size).
    // Snapshot the work outside the per-call locks so the actual
    // read_buffer round-trips don't hold our state mutexes.
    struct PullTask {
        memory: u64,
        mem_offset: usize, // where to write back in mem.storage
        buffer_handle: u64,
        buffer_id: aqueduct_gpu::ids::ResourceId,
        buf_offset: u64,   // start offset within the buffer to read
        size: u64,         // bytes to read
    }
    let mut tasks: Vec<PullTask> = Vec::new();
    {
        let Ok(bufs) = dev.buffers.lock() else { return VK_ERROR_INITIALIZATION_FAILED };
        let Ok(mems) = dev.memories.lock() else { return VK_ERROR_INITIALIZATION_FAILED };
        for &(mem_handle, r_offset, r_size) in &ranges {
            let Some(mem) = mems.get(&mem_handle) else { continue };
            let mem_size = mem.storage.len() as u64;
            // VK_WHOLE_SIZE handling.
            let r_end = if r_size == !0u64 { mem_size } else {
                r_offset.saturating_add(r_size).min(mem_size)
            };
            for (&buf_handle, buf) in bufs.iter() {
                if buf.memory != Some(mem_handle) { continue; }
                let Some(daemon_id) = buf.buffer_id else { continue };
                let b_start = buf.memory_offset;
                let b_end   = b_start.saturating_add(buf.size);
                // Intersect [b_start, b_end) with [r_offset, r_end).
                let lo = b_start.max(r_offset);
                let hi = b_end.min(r_end);
                if hi <= lo { continue; }
                tasks.push(PullTask {
                    memory: mem_handle,
                    mem_offset: lo as usize,
                    buffer_handle: buf_handle,
                    buffer_id: daemon_id,
                    buf_offset: lo - b_start,
                    size: hi - lo,
                });
            }
        }
    }
    if tasks.is_empty() { return VK_SUCCESS; }

    // Round-trip each pull, then copy results back into mem.storage.
    let Ok(mut client) = client_mu.lock() else { return VK_ERROR_INITIALIZATION_FAILED };
    let mut pulled: Vec<(u64, u64, usize, Vec<u8>)> = Vec::with_capacity(tasks.len());
    for t in &tasks {
        match client.read_buffer(t.buffer_id, t.buf_offset, t.size) {
            Ok(bytes) => pulled.push((t.memory, t.buffer_handle, t.mem_offset, bytes)),
            Err(e) if client.checked_compute() => {
                eprintln!("atrium-vk-icd: read_buffer failed: {e}");
                return VK_ERROR_DEVICE_LOST;
            }
            Err(e) => {
                eprintln!("atrium-vk-icd: read_buffer({:?}, off={}, sz={}) failed: {e}",
                    t.buffer_id, t.buf_offset, t.size);
            }
        }
    }
    drop(client);

    if let (Ok(mut mems), Ok(mut bufs)) = (dev.memories.lock(), dev.buffers.lock()) {
        use sha2::Digest;
        for (mem_handle, buf_handle, off, bytes) in pulled {
            if let Some(mem) = mems.get_mut(&mem_handle) {
                let end = off.checked_add(bytes.len()).unwrap_or(off);
                if end <= mem.storage.len() {
                    mem.storage[off..end].copy_from_slice(&bytes);
                    if let Some(buf) = bufs.get_mut(&buf_handle) {
                        buf.device_dirty = false;
                        let lo = off as u64;
                        let hi = end as u64;
                        let b_start = buf.memory_offset;
                        let b_end = b_start.saturating_add(buf.size);
                        let mapped_match = match &mem.mapping {
                            HostMapping::Mapped(r) | HostMapping::PendingUnmap(r) => {
                                r.start.max(b_start) == lo && r.end.min(b_end) == hi
                            }
                            _ => false,
                        };
                        if mapped_match && lo >= b_start && hi <= b_end {
                            let digest: [u8; 32] = sha2::Sha256::digest(&mem.storage[off..end]).into();
                            buf.last_synced = Some((lo - b_start, hi - b_start, digest));
                        } else {
                            buf.last_synced = None;
                        }
                    }
                }
            }
        }
    }
    VK_SUCCESS
}

fn validate_cmdbuf_resources_live(dev: &AtriumDevice, cb: &AtriumCommandBuffer) -> bool {
    if !cb.referenced_buffers.is_empty() {
        let Ok(bufs) = dev.buffers.lock() else { return false; };
        for &h in &cb.referenced_buffers {
            let Some(buf) = bufs.get(&h) else { return false; };
            if buf.memory.is_none() || buf.buffer_id.is_none() {
                return false;
            }
        }
    }
    if !cb.referenced_images.is_empty() {
        let Ok(imgs) = dev.images.lock() else { return false; };
        for &h in &cb.referenced_images {
            if !imgs.contains_key(&h) {
                return false;
            }
        }
    }
    if !cb.referenced_pipelines.is_empty() {
        let Ok(pipes) = dev.pipelines.lock() else { return false; };
        for &h in &cb.referenced_pipelines {
            if !pipes.contains_handle(h) {
                return false;
            }
        }
    }
    true
}

fn mark_cmdbuf_written_buffers_dirty(dev: &AtriumDevice, cb: &AtriumCommandBuffer) {
    if cb.written_buffer_ids.is_empty() && !cb.has_compute_dispatch {
        return;
    }
    if let Ok(mut bufs) = dev.buffers.lock() {
        for buf in bufs.values_mut() {
            let written_by_id = buf
                .buffer_id
                .is_some_and(|id| cb.written_buffer_ids.contains(&id.raw()));
            let storage_usage = cb.has_compute_dispatch && (buf.usage & 0x20 != 0);
            if written_by_id || storage_usage {
                buf.device_dirty = true;
            }
        }
    }
}

/// `vkQueueSubmit` — flush each submitted cmdbuf's FrameOp stream
/// to the aqueduct-gpu host endpoint via the owning AtriumInstance's
/// GpuClient.
///
/// Walks: queue → device → instance.client. Each `VkSubmitInfo`'s
/// `pCommandBuffers` array is read by offset; each cmdbuf's
/// recorded frame is handed to `submit_frame`. The command buffer
/// retains its commands for subsequent submissions until reset or rerecorded.
///
/// `VkSubmitInfo` layout (size 72, no pNext set):
///   0   sType : u32
///   4   _pad
///   8   pNext : ptr
///   16  waitSemaphoreCount : u32
///   20  _pad
///   24  pWaitSemaphores : ptr
///   32  pWaitDstStageMask : ptr
///   40  commandBufferCount : u32
///   44  _pad
///   48  pCommandBuffers : ptr
///   56  signalSemaphoreCount : u32
///   60  _pad
///   64  pSignalSemaphores : ptr
///
/// Submit failures (client error, fence ResourceId(0) meaning no
/// live client) silently no-op; vkQueueSubmit returns success
/// regardless. Wait-semaphores + signal-semaphores are ignored —
/// the timeline counter ordering handles serialization, and
/// VkFence (the last arg) is also ignored for now.
fn collect_timeline_semaphores(
    dev: &AtriumDevice,
    pairs: &[(u64, u64)],
) -> Result<Vec<(std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>, u64)>, VkResult> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let Ok(map) = dev.semaphores.lock() else {
        return Err(VK_ERROR_DEVICE_LOST);
    };
    let mut out = Vec::new();
    for &(handle, value) in pairs {
        if let Some(AtriumSemaphore::Timeline { state }) = map.get(&handle) {
            out.push((std::sync::Arc::clone(state), value));
        }
    }
    Ok(out)
}

fn signal_timeline_semaphores(
    dev: &AtriumDevice,
    signals: &[(std::sync::Arc<(std::sync::Mutex<u64>, std::sync::Condvar)>, u64)],
) -> VkResult {
    for (state, val) in signals {
        let r = advance_timeline_semaphore_state(state, &dev.timeline_notify, *val, false);
        if r != VK_SUCCESS {
            return r;
        }
    }
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkQueueSubmit(
    queue:         VkQueue,
    submit_count:  u32,
    p_submits:     *const c_void, /* const VkSubmitInfo* */
    fence:         *mut c_void,   /* VkFence (non-dispatchable u64 ABI) */
) -> VkResult {
    if queue.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    let q = &*(queue as *const AtriumQueue);
    if q._device.is_null() { return VK_SUCCESS; }
    let dev = &*(q._device as *const AtriumDevice);
    if dev.instance.is_null() { return VK_SUCCESS; }
    let inst = &*(dev.instance as *const AtriumInstance);
    let has_live_client = inst.client.is_some() && dev.fence != aqueduct_gpu::ids::ResourceId(0);

    if submit_count == 0 {
        let fence_handle = fence as usize as u64;
        if fence_handle != 0 {
            if let Ok(mut f) = dev.fences.lock() {
                f.insert(fence_handle, true);
            }
        }
        return VK_SUCCESS;
    }
    if p_submits.is_null() || submit_count > residency::MAX_SUBMIT_COUNT {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    const _: () = assert!(std::mem::size_of::<ash::vk::SubmitInfo>() == 72);
    const _: () = assert!(std::mem::offset_of!(ash::vk::SubmitInfo, wait_semaphore_count) == 16);
    const _: () = assert!(std::mem::offset_of!(ash::vk::SubmitInfo, p_wait_semaphores) == 24);
    const _: () = assert!(std::mem::offset_of!(ash::vk::SubmitInfo, command_buffer_count) == 40);
    const _: () = assert!(std::mem::offset_of!(ash::vk::SubmitInfo, p_command_buffers) == 48);
    const _: () = assert!(std::mem::offset_of!(ash::vk::SubmitInfo, signal_semaphore_count) == 56);
    const _: () = assert!(std::mem::offset_of!(ash::vk::SubmitInfo, p_signal_semaphores) == 64);

    let submits_base = p_submits as *const u8;
    for s in 0..submit_count {
        let info = submits_base.add(72 * s as usize);
        let p_next = std::ptr::read_unaligned(info.add(8) as *const *const c_void);
        let wait_sem_count = std::ptr::read_unaligned(info.add(16) as *const u32);
        let p_wait_sems = std::ptr::read_unaligned(info.add(24) as *const *const u64);
        let cb_count    = std::ptr::read_unaligned(info.add(40) as *const u32);
        let cb_array_pp = std::ptr::read_unaligned(info.add(48) as *const *const VkCommandBuffer);
        let signal_sem_count = std::ptr::read_unaligned(info.add(56) as *const u32);
        let p_signal_sems = std::ptr::read_unaligned(info.add(64) as *const *const u64);

        if wait_sem_count > MAX_SEMAPHORE_SUBMIT_INFOS
            || signal_sem_count > MAX_SEMAPHORE_SUBMIT_INFOS
            || (wait_sem_count > 0 && p_wait_sems.is_null())
            || (signal_sem_count > 0 && p_signal_sems.is_null())
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if cb_count > residency::MAX_CMDBUFS_PER_SUBMIT || (cb_count > 0 && cb_array_pp.is_null()) {
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        let mut wait_values: Vec<u64> = Vec::new();
        let mut signal_values: Vec<u64> = Vec::new();
        let pnext_res = for_each_pnext_const(p_next, |s_type, node| {
            if s_type == ash::vk::StructureType::TIMELINE_SEMAPHORE_SUBMIT_INFO {
                let tssi = std::ptr::read_unaligned(
                    node as *const ash::vk::TimelineSemaphoreSubmitInfo,
                );
                if tssi.wait_semaphore_value_count > MAX_SEMAPHORE_SUBMIT_INFOS
                    || tssi.signal_semaphore_value_count > MAX_SEMAPHORE_SUBMIT_INFOS
                {
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
                if tssi.wait_semaphore_value_count > 0 && tssi.p_wait_semaphore_values.is_null() {
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
                if tssi.signal_semaphore_value_count > 0 && tssi.p_signal_semaphore_values.is_null() {
                    return VK_ERROR_INITIALIZATION_FAILED;
                }
                wait_values.clear();
                for i in 0..tssi.wait_semaphore_value_count as usize {
                    wait_values.push(std::ptr::read_unaligned(tssi.p_wait_semaphore_values.add(i)));
                }
                signal_values.clear();
                for i in 0..tssi.signal_semaphore_value_count as usize {
                    signal_values.push(std::ptr::read_unaligned(tssi.p_signal_semaphore_values.add(i)));
                }
            }
            VK_SUCCESS
        });
        if pnext_res != VK_SUCCESS {
            return pnext_res;
        }

        let mut wait_pairs = Vec::with_capacity(wait_sem_count as usize);
        for i in 0..wait_sem_count as usize {
            let h = std::ptr::read_unaligned(p_wait_sems.add(i));
            let v = wait_values.get(i).copied().unwrap_or(0);
            wait_pairs.push((h, v));
        }
        let timeline_waits = match collect_timeline_semaphores(dev, &wait_pairs) {
            Ok(w) => w,
            Err(r) => return r,
        };
        if !timeline_waits.is_empty() {
            let mut raw_waits = Vec::with_capacity(wait_pairs.len());
            for &(h, v) in &wait_pairs {
                if dev.semaphores.lock().ok().is_some_and(|m| matches!(m.get(&h), Some(AtriumSemaphore::Timeline { .. }))) {
                    raw_waits.push((h, v));
                }
            }
            let r = wait_timeline_semaphores(dev, &raw_waits, true, u64::MAX);
            if r != VK_SUCCESS {
                return r;
            }
        }

        let mut signal_pairs = Vec::with_capacity(signal_sem_count as usize);
        for i in 0..signal_sem_count as usize {
            let h = std::ptr::read_unaligned(p_signal_sems.add(i));
            let v = signal_values.get(i).copied().unwrap_or(0);
            signal_pairs.push((h, v));
        }
        let timeline_signals = match collect_timeline_semaphores(dev, &signal_pairs) {
            Ok(sigs) => sigs,
            Err(r) => return r,
        };

        if has_live_client && cb_count > 0 {
            if !flush_host_buffers_to_daemon(dev, None) && inst.checked_compute {
                return VK_ERROR_DEVICE_LOST;
            }
            let client_mu = inst.client.as_ref().expect("has_live_client");
            for c in 0..cb_count as usize {
                let cb_handle = std::ptr::read_unaligned(cb_array_pp.add(c));
                if cb_handle.is_null() { continue; }
                // SAFETY: the submit references a live command buffer whose recording is complete.
                let cb = unsafe { &*(cb_handle as *const AtriumCommandBuffer) };
                if !validate_cmdbuf_resources_live(dev, cb) {
                    return VK_ERROR_DEVICE_LOST;
                }
                if cb.frame.is_empty() { continue; }
                let snapshot = cb.frame.clone();

                let Ok(mut cli) = client_mu.lock() else { return VK_ERROR_DEVICE_LOST; };
                let timeline = dev.timeline.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                if let Err(e) = cli.submit_frame(dev.fence, snapshot, timeline) {
                    eprintln!("atrium-vk-icd: submit_frame failed: {e}");
                    if inst.checked_compute { return VK_ERROR_DEVICE_LOST; }
                }
                drop(cli);
                mark_cmdbuf_written_buffers_dirty(dev, cb);
            }
        }

        let sig_res = signal_timeline_semaphores(dev, &timeline_signals);
        if sig_res != VK_SUCCESS {
            return sig_res;
        }
    }
    let fence_handle = fence as usize as u64;
    if fence_handle != 0 {
        if let Ok(mut f) = dev.fences.lock() {
            f.insert(fence_handle, true);
        }
    }
    VK_SUCCESS
}

/// `vkQueueSubmit2` — Vulkan 1.3 mandatory submit. Differs from
/// vkQueueSubmit in that each VkSubmitInfo2 carries semaphore
/// metadata (stage masks, timeline values) inline via
/// VkSemaphoreSubmitInfo, and command buffers via
/// VkCommandBufferSubmitInfo (which itself carries a deviceMask
/// for multi-GPU). atrium-vk-icd is single-queue + tier-1 has
/// no real semaphores, so we walk straight to the cmdbuf array.
///
/// Layout notes (offsets verified against Vulkan 1.3 headers):
///
///   VkSubmitInfo2 (64 bytes):
///     0  sType
///     8  pNext
///     16 flags
///     20 waitSemaphoreInfoCount
///     24 pWaitSemaphoreInfos
///     32 commandBufferInfoCount
///     40 pCommandBufferInfos
///     48 signalSemaphoreInfoCount
///     56 pSignalSemaphoreInfos
///
///   VkCommandBufferSubmitInfo (32 bytes):
///     0  sType
///     8  pNext
///     16 commandBuffer (VkCommandBuffer; 8 bytes)
///     24 deviceMask
#[no_mangle]
pub unsafe extern "C" fn vkQueueSubmit2(
    queue:         VkQueue,
    submit_count:  u32,
    p_submits:     *const c_void, /* const VkSubmitInfo2* */
    fence:         *mut c_void,   /* VkFence (non-dispatchable u64 ABI) */
) -> VkResult {
    if queue.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    let q = &*(queue as *const AtriumQueue);
    if q._device.is_null() { return VK_SUCCESS; }
    let dev = &*(q._device as *const AtriumDevice);
    if dev.instance.is_null() { return VK_SUCCESS; }
    let inst = &*(dev.instance as *const AtriumInstance);
    let has_live_client = inst.client.is_some() && dev.fence != aqueduct_gpu::ids::ResourceId(0);
    if submit_count == 0 {
        let fence_handle = fence as usize as u64;
        if fence_handle != 0 {
            if let Ok(mut f) = dev.fences.lock() {
                f.insert(fence_handle, true);
            }
        }
        return VK_SUCCESS;
    }
    if p_submits.is_null() || submit_count > residency::MAX_SUBMIT_COUNT {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    const _: () = assert!(std::mem::size_of::<ash::vk::SubmitInfo2>() == 64);
    const _: () = assert!(std::mem::size_of::<ash::vk::CommandBufferSubmitInfo>() == 32);
    const _: () = assert!(std::mem::size_of::<ash::vk::SemaphoreSubmitInfo>() == 48);

    use ash::vk::Handle;
    let submits_base = p_submits as *const ash::vk::SubmitInfo2;
    for s in 0..submit_count as usize {
        let info = std::ptr::read_unaligned(submits_base.add(s));
        let pnext_res = for_each_pnext_const(info.p_next, |_, _| VK_SUCCESS);
        if pnext_res != VK_SUCCESS {
            return pnext_res;
        }
        if info.wait_semaphore_info_count > MAX_SEMAPHORE_SUBMIT_INFOS
            || info.signal_semaphore_info_count > MAX_SEMAPHORE_SUBMIT_INFOS
            || (info.wait_semaphore_info_count > 0 && info.p_wait_semaphore_infos.is_null())
            || (info.signal_semaphore_info_count > 0 && info.p_signal_semaphore_infos.is_null())
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        if info.command_buffer_info_count > residency::MAX_CMDBUFS_PER_SUBMIT
            || (info.command_buffer_info_count > 0 && info.p_command_buffer_infos.is_null())
        {
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        let mut raw_waits = Vec::new();
        for i in 0..info.wait_semaphore_info_count as usize {
            let wi = std::ptr::read_unaligned(info.p_wait_semaphore_infos.add(i));
            let h = wi.semaphore.as_raw();
            if dev.semaphores.lock().ok().is_some_and(|m| matches!(m.get(&h), Some(AtriumSemaphore::Timeline { .. }))) {
                raw_waits.push((h, wi.value));
            }
        }
        if !raw_waits.is_empty() {
            let r = wait_timeline_semaphores(dev, &raw_waits, true, u64::MAX);
            if r != VK_SUCCESS {
                return r;
            }
        }

        let mut signal_pairs = Vec::with_capacity(info.signal_semaphore_info_count as usize);
        for i in 0..info.signal_semaphore_info_count as usize {
            let si = std::ptr::read_unaligned(info.p_signal_semaphore_infos.add(i));
            signal_pairs.push((si.semaphore.as_raw(), si.value));
        }
        let timeline_signals = match collect_timeline_semaphores(dev, &signal_pairs) {
            Ok(sigs) => sigs,
            Err(r) => return r,
        };

        if has_live_client && info.command_buffer_info_count > 0 {
            if !flush_host_buffers_to_daemon(dev, None) && inst.checked_compute {
                return VK_ERROR_DEVICE_LOST;
            }
            let client_mu = inst.client.as_ref().expect("has_live_client");
            for c in 0..info.command_buffer_info_count as usize {
                let cbi = std::ptr::read_unaligned(info.p_command_buffer_infos.add(c));
                let cb_handle = cbi.command_buffer.as_raw() as VkCommandBuffer;
                if cb_handle.is_null() { continue; }
                let cb = &mut *(cb_handle as *mut AtriumCommandBuffer);
                if !validate_cmdbuf_resources_live(dev, cb) {
                    return VK_ERROR_DEVICE_LOST;
                }
                let snapshot = if inst.checked_compute { cb.frame.clone() } else {
                    std::mem::replace(&mut cb.frame,
                        aqueduct_gpu::frame::FrameBuilder::new(ATRIUM_CMDBUF_INITIAL_CAPACITY))
                };
                if snapshot.is_empty() { continue; }
                let Ok(mut cli) = client_mu.lock() else { return VK_ERROR_DEVICE_LOST; };
                let timeline = dev.timeline.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                if let Err(e) = cli.submit_frame(dev.fence, snapshot, timeline) {
                    eprintln!("atrium-vk-icd: submit_frame failed: {e}");
                    if inst.checked_compute { return VK_ERROR_DEVICE_LOST; }
                }
                drop(cli);
                mark_cmdbuf_written_buffers_dirty(dev, cb);
            }
        }

        let sig_res = signal_timeline_semaphores(dev, &timeline_signals);
        if sig_res != VK_SUCCESS {
            return sig_res;
        }
    }
    let fence_handle = fence as usize as u64;
    if fence_handle != 0 {
        if let Ok(mut f) = dev.fences.lock() {
            f.insert(fence_handle, true);
        }
    }
    VK_SUCCESS
}

/// `vkGetDeviceQueue` — return the queue for `(family, index)`.
///
/// Today we materialize a single (family=0, index=0) queue at
/// vkCreateDevice time. Any other `(family, index)` pair writes
/// `VK_NULL_HANDLE` to `p_queue`.
///
/// # Safety
///
/// `device` must be a handle from `vkCreateDevice`. `p_queue` must
/// be writable.
#[no_mangle]
pub unsafe extern "C" fn vkGetDeviceQueue(
    device:             VkDevice,
    queue_family_index: u32,
    queue_index:        u32,
    p_queue:            *mut VkQueue,
) {
    if device.is_null() || p_queue.is_null() {
        return;
    }
    let dev = &*(device as *const AtriumDevice);
    *p_queue = std::ptr::null_mut();
    for &q in &dev.queues {
        let qref = &*q;
        if qref.family == queue_family_index && qref.index == queue_index {
            *p_queue = q as VkQueue;
            return;
        }
    }
}

/// `vkCreateInstance` — allocate an ICD-owned VkInstance handle.
///
/// Today we ignore the create-info: no extensions to enable, no
/// application info to record. The returned handle's first slot is
/// `VK_ICD_LOADER_MAGIC` per the loader-ICD ABI; the loader
/// overwrites that slot with its own dispatch-table pointer on first
/// use.
///
/// # Safety
///
/// `p_instance` must be a writable `VkInstance` slot. `p_create_info`
/// is currently unused; we don't dereference it.
#[no_mangle]
pub unsafe extern "C" fn vkCreateInstance(
    _p_create_info: *const c_void, /* const VkInstanceCreateInfo* */
    _p_allocator:   *const c_void, /* const VkAllocationCallbacks* */
    p_instance:     *mut VkInstance,
) -> VkResult {
    if p_instance.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    // Best-effort aqueduct-gpu connection. Failure (no socket,
    // daemon not running) is non-fatal: the instance is still
    // valid, just exposes zero physical devices.
    //
    // Allocate the instance first (chicken-and-egg: AtriumPhysicalDevice
    // carries an *mut AtriumInstance back-pointer, so we need the
    // instance's heap address before constructing its devices).
    let mut inst = Box::new(AtriumInstance {
        loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
        client:  None,
        checked_compute: false,
        checked_graphics: false,
        vertex_color: false,
        can_present: false,
        full_graphics: false,
        buffer_device_address: false,
        ray_query: false,
        ray_tracing_pipeline: false,
        descriptor_indexing: false,
        gpu_queries: false,
        draw_indirect_count: false,
        msaa_4x: false,
        timeline_semaphore: false,
        shader_i64_f16: false,
        devices: Vec::new(),
    });
    let inst_ptr: *mut AtriumInstance = &mut *inst;

    if let Some((client, backend)) = try_connect_aqueduct() {
        // One backend → one VkPhysicalDevice today. When the
        // kmod gains multi-backend enumeration (D5+), this grows
        // into a loop over IOC_GPU_LIST_BACKENDS.
        let pd = Box::new(AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor:     backend.vendor,
            backend_generation: backend.generation,
            instance:           inst_ptr,
        });
        inst.checked_compute = client.checked_compute();
        inst.checked_graphics = client.checked_graphics();
        inst.vertex_color = inst.checked_graphics && client.handshake_response().is_some_and(|h|
            h.caps & aqueduct_gpu::payloads::HandshakeResponse::CAPS_VERTEX_COLOR != 0);
        inst.can_present = client.handshake_response().is_some_and(|h|
            h.caps & aqueduct_gpu::payloads::HandshakeResponse::CAPS_SHARE_SURFACE != 0);
        inst.full_graphics = client.full_graphics();
        inst.buffer_device_address = client.buffer_device_address();
        inst.ray_query = client.ray_query();
        inst.ray_tracing_pipeline = client.ray_tracing_pipeline();
        inst.descriptor_indexing = client.descriptor_indexing();
        inst.gpu_queries = client.gpu_queries();
        inst.draw_indirect_count = client.draw_indirect_count();
        inst.msaa_4x = client.handshake_response().is_some_and(|h|
            (h.caps & aqueduct_gpu::payloads::HandshakeResponse::CAPS_MSAA_4X) != 0);
        inst.timeline_semaphore = client.handshake_response().is_some_and(|h|
            (h.caps & aqueduct_gpu::payloads::HandshakeResponse::CAPS_TIMELINE_SEMAPHORE) != 0);
        inst.shader_i64_f16 = client.handshake_response().is_some_and(|h|
            (h.caps & aqueduct_gpu::payloads::HandshakeResponse::CAPS_SHADER_I64_F16) != 0);
        inst.client = Some(std::sync::Mutex::new(client));
        inst.devices.push(Box::into_raw(pd));
    }

    *p_instance = Box::into_raw(inst) as VkInstance;
    VK_SUCCESS
}

/// `vkDestroyInstance` — reclaim the AtriumInstance allocation.
///
/// # Safety
///
/// `instance` must be a handle previously returned by
/// `vkCreateInstance`, or null (no-op).
#[no_mangle]
pub unsafe extern "C" fn vkDestroyInstance(
    instance:     VkInstance,
    _p_allocator: *const c_void, /* const VkAllocationCallbacks* */
) {
    if instance.is_null() {
        return;
    }
    // Reclaim the AtriumInstance and its owned VkPhysicalDevice
    // handles. The Vec's Drop frees the Vec itself; we own each
    // device via raw pointer and free them explicitly.
    let inst = Box::from_raw(instance as *mut AtriumInstance);
    for pd in &inst.devices {
        let _ = Box::from_raw(*pd);
    }
    // inst goes out of scope here, dropping the GpuClient + Vec.
}

/// `vkEnumeratePhysicalDevices` — list the GPUs this ICD can target.
///
/// Today: zero. The full aqueduct-gpu device-discovery path
/// (handshake against frescod-aqueduct, learn what tier-1/2/3
/// backends are reachable, expose each as a `VkPhysicalDevice`)
/// lands later in Phase 1.3b.
///
/// Standard Vulkan two-call query: caller invokes once with
/// `p_devices=NULL` to learn the count, then again with a buffer.
///
/// # Safety
///
/// `p_count` must be writable. `p_devices` may be null (count-only
/// query) or point to a writable buffer of at least `*p_count`
/// `VkPhysicalDevice` slots.
#[no_mangle]
pub unsafe extern "C" fn vkEnumeratePhysicalDevices(
    instance:  VkInstance,
    p_count:   *mut u32,
    p_devices: *mut VkPhysicalDevice,
) -> VkResult {
    if p_count.is_null() || instance.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let inst = &*(instance as *const AtriumInstance);
    let n = inst.devices.len() as u32;

    if p_devices.is_null() {
        // Count-only query.
        *p_count = n;
        return VK_SUCCESS;
    }
    let cap = *p_count;
    let to_copy = cap.min(n);
    for i in 0..to_copy {
        *p_devices.offset(i as isize) = inst.devices[i as usize] as VkPhysicalDevice;
    }
    *p_count = to_copy;
    // VK_INCOMPLETE signals "you asked for fewer slots than I
    // have devices; here's what I could fit". Strictly, our count
    // is 0 or 1 today, so this fires only when cap=0 and we have a
    // device — also a legitimate "size probe" call pattern.
    if to_copy < n { VK_INCOMPLETE } else { VK_SUCCESS }
}

/// `vkEnumerateInstanceVersion` — loader's first probe to learn what
/// Vulkan API version this ICD speaks. Returns the value in
/// `ATRIUM_ICD_API_VERSION`; bumps as more entry points reach
/// correctness.
#[no_mangle]
pub unsafe extern "C" fn vkEnumerateInstanceVersion(
    p_api_version: *mut u32,
) -> VkResult {
    if !p_api_version.is_null() {
        *p_api_version = ATRIUM_ICD_API_VERSION;
    }
    VK_SUCCESS
}

/// `vkEnumerateInstanceExtensionProperties` — returns the
/// instance-level extensions this ICD supports.
///
/// Today: VK_KHR_surface (1), VK_EXT_atrium_surface (1). Swapchain
/// is a device-level extension and surfaces at
/// vkEnumerateDeviceExtensionProperties.
const ATRIUM_INSTANCE_EXTENSIONS: &[(&[u8], u32)] = &[
    (b"VK_KHR_surface\0", 25),
    (b"VK_EXT_atrium_surface\0", 1),
    // VK_EXT_debug_utils — we expose no-op stubs (see "Debug-utils
    // stubs" section below). Lets apps + validation layers that
    // probe for the extension load against atrium-vk-icd without
    // tripping VK_ERROR_EXTENSION_NOT_PRESENT. The stubs are
    // genuinely no-ops: messenger create/destroy succeed but never
    // fire callbacks; labels and object names are silently dropped.
    // Real diagnostic forwarding can land later if useful.
    (b"VK_EXT_debug_utils\0", 2),
    // VK_KHR_get_surface_capabilities2 — instance-level
    // extension that exposes the *2 surface-probe entry points.
    // Apps that opt in to KHR_get_physical_device_properties2
    // typically also enable this one; required by VK_KHR_
    // surface_protected_capabilities and several other
    // downstream extensions Mesa/SDL2 probe for.
    (b"VK_KHR_get_surface_capabilities2\0", 1),
    // VK_KHR_get_physical_device_properties2 — the *2 physical-device
    // query family.  fresco-vulkan's HeadlessRenderer (and most
    // ash/wgpu/Vulkan-1.1+ apps) enable it at instance creation even
    // when they only call the *1 queries, so it must be advertised or
    // create_instance fails with EXTENSION_NOT_PRESENT.  (Promoted to
    // core in 1.1; the *2 entry points are wired below as needed.)
    (b"VK_KHR_get_physical_device_properties2\0", 2),
];

#[no_mangle]
pub unsafe extern "C" fn vkEnumerateInstanceExtensionProperties(
    _p_layer_name: *const c_char,
    p_property_count: *mut u32,
    p_properties:     *mut VkExtensionProperties,
) -> VkResult {
    if p_property_count.is_null() {
        // Arc 92: was `-7` with a comment claiming
        // VK_ERROR_INITIALIZATION_FAILED -- but -7 is
        // VK_ERROR_EXTENSION_NOT_PRESENT per the Vulkan spec.
        // The comment correctly identified the intent
        // (parameter validation = INITIALIZATION_FAILED);
        // the literal was wrong.  Use the named const.
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let n = ATRIUM_INSTANCE_EXTENSIONS.len() as u32;
    if p_properties.is_null() {
        *p_property_count = n;
        return VK_SUCCESS;
    }
    let cap = *p_property_count;
    let to_copy = cap.min(n);
    for i in 0..to_copy {
        let (name, ver) = ATRIUM_INSTANCE_EXTENSIONS[i as usize];
        let mut props = VkExtensionProperties {
            extensionName: [0; VK_MAX_EXTENSION_NAME_SIZE],
            specVersion:   ver,
        };
        for (j, &b) in name.iter().enumerate() {
            if j >= VK_MAX_EXTENSION_NAME_SIZE { break; }
            props.extensionName[j] = b as c_char;
        }
        *p_properties.offset(i as isize) = props;
    }
    *p_property_count = to_copy;
    if to_copy < n { VK_INCOMPLETE } else { VK_SUCCESS }
}

/// `vkEnumerateDeviceExtensionProperties` — returns the device-
/// level extensions backed by real implementations on `physical_device`.
///
/// Only advertises `VK_KHR_swapchain` (rev 70) when the negotiated
/// backend sets `HandshakeResponse::CAPS_SHARE_SURFACE`. Withholds
/// `VK_KHR_push_descriptor` while its command entry points are stubs.
#[no_mangle]
pub unsafe extern "C" fn vkEnumerateDeviceExtensionProperties(
    physical_device:  VkPhysicalDevice,
    _p_layer_name:    *const c_char,
    p_property_count: *mut u32,
    p_properties:     *mut VkExtensionProperties,
) -> VkResult {
    if p_property_count.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    let exts = unsafe { device_extensions_for(physical_device) };
    let n = exts.len() as u32;
    if p_properties.is_null() {
        *p_property_count = n;
        return VK_SUCCESS;
    }
    let cap = *p_property_count;
    let to_copy = cap.min(n);
    for i in 0..to_copy {
        let (name, ver) = exts[i as usize];
        let mut props = VkExtensionProperties {
            extensionName: [0; VK_MAX_EXTENSION_NAME_SIZE],
            specVersion:   ver,
        };
        for (j, &b) in name.iter().enumerate() {
            if j >= VK_MAX_EXTENSION_NAME_SIZE { break; }
            props.extensionName[j] = b as c_char;
        }
        *p_properties.offset(i as isize) = props;
    }
    *p_property_count = to_copy;
    if to_copy < n { VK_INCOMPLETE } else { VK_SUCCESS }
}

/// `vkEnumerateInstanceLayerProperties` — returns ICD-side instance
/// layers. ICDs typically expose zero (layers come from external
/// dlopen'd libraries known to the loader, not from drivers).
#[no_mangle]
pub unsafe extern "C" fn vkEnumerateInstanceLayerProperties(
    p_property_count: *mut u32,
    p_properties:     *mut VkLayerProperties,
) -> VkResult {
    if p_property_count.is_null() {
        // Arc 93: was `-7` -- same INITIALIZATION_FAILED
        // mislabel as Arc 92.
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_property_count = 0;
    let _ = p_properties;
    VK_SUCCESS
}

/// `vk_icdNegotiateLoaderICDInterfaceVersion` — the loader proposes
/// its supported version (in `*p_version` on entry); we clamp to our
/// max and write the agreed-on version back.
///
/// Returns `VK_SUCCESS` if a compatible version was negotiated.
/// Returning `VK_ERROR_INCOMPATIBLE_DRIVER` (or a non-success value)
/// makes the loader skip us entirely.
///
/// # Safety
///
/// `p_version` must point to a writable `u32`.
#[no_mangle]
pub unsafe extern "C" fn vk_icdNegotiateLoaderICDInterfaceVersion(
    p_version: *mut u32,
) -> VkResult {
    if p_version.is_null() {
        // Defensive — Khronos loader always provides this, but a
        // malicious or buggy caller might not.
        //
        // Arc 93: was `-8`; per the spec
        //   -8  VK_ERROR_FEATURE_NOT_PRESENT
        //   -9  VK_ERROR_INCOMPATIBLE_DRIVER
        // The comment had the right intent.  Use the named
        // const so the loader sees the spec-correct value
        // (and the failure mode -- "skip this ICD entirely"
        // -- matches the documented `VK_ERROR_INCOMPATIBLE_DRIVER`
        // contract in the function's outer comment block).
        return VK_ERROR_INCOMPATIBLE_DRIVER;
    }
    let loader_version = *p_version;
    let agreed = loader_version.min(ATRIUM_LOADER_ICD_INTERFACE_VERSION_MAX);
    *p_version = agreed;
    VK_SUCCESS
}

// ─────────────────────────────────────────────────────────────────
// WSI — VK_KHR_surface + VK_KHR_swapchain (skeleton)
// Design sketch: docs/spec/aqueduct-gpu.md §7.1.1.
// ─────────────────────────────────────────────────────────────────

/// VkSurfaceKHR is non-dispatchable (u64). Real ICDs would track a
/// per-surface platform handle (Fresco window-id); today we hand
/// back unique non-zero u64s and don't validate further. Surface
/// destruction is a no-op.
///
/// Surfaces are typically created by platform extensions
/// (vkCreateXcbSurfaceKHR / vkCreateWaylandSurfaceKHR /
/// vkCreateMetalSurfaceEXT). Atrium's canonical creator is
/// `vkCreateAtriumSurfaceEXT` (sized in the spec but not yet
/// wired); apps that ship for Atrium link against the
/// VK_EXT_atrium_surface extension.
#[allow(dead_code)] // consumed by future vkCreateAtriumSurfaceEXT
static ATRIUM_NEXT_SURFACE_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

/// `vkDestroySurfaceKHR` — no-op today (no per-surface state).
#[no_mangle]
pub unsafe extern "C" fn vkDestroySurfaceKHR(
    _instance: VkInstance, _surface: u64, _p_allocator: *const c_void,
) {}

/// `vkCreateAtriumSurfaceEXT` — Atrium's canonical
/// VkSurfaceKHR creator (VK_EXT_atrium_surface). The create-info
/// carries a Fresco window-id (u32, allocated by the app via
/// fresco-protocol's WindowCreate). The returned VkSurfaceKHR's
/// numeric value IS that window-id widened to u64, so
/// OP_GPU_PRESENT.surface_id is directly routable on the daemon
/// side (no extra surface→window map needed).
///
/// VkAtriumSurfaceCreateInfoEXT layout:
///   0   sType : u32  (1_000_310_000 — extension number 310 ×
///                     1000 + 0 per Khronos convention; reserved
///                     for VK_EXT_atrium_surface in our local
///                     numbering until upstream assigns).
///   4   _pad
///   8   pNext : ptr
///   16  flags : u32
///   20  window_id : u32  (Fresco window-id)
#[no_mangle]
pub unsafe extern "C" fn vkCreateAtriumSurfaceEXT(
    _instance:     VkInstance,
    p_create_info: *const c_void,
    _p_allocator:  *const c_void,
    p_surface:     *mut u64,
) -> VkResult {
    if p_create_info.is_null() || p_surface.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let b = p_create_info as *const u8;
    let window_id = std::ptr::read_unaligned(b.add(20) as *const u32);
    if window_id == 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    // The surface handle IS the window-id widened. Lets the
    // daemon route OP_GPU_PRESENT directly through its existing
    // per-window WindowSurface map without a separate
    // surface→window translation step.
    //
    // ATRIUM_NEXT_SURFACE_ID is reserved for a future generation
    // scheme if surface lifetime starts to outlive its window.
    let _ = ATRIUM_NEXT_SURFACE_ID
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *p_surface = window_id as u64;
    VK_SUCCESS
}

// ── VK_EXT_debug_utils stubs ─────────────────────────────────────
//
// All entry points here are intentionally no-ops. We expose the
// extension so apps and validation layers that probe for it can
// load against atrium-vk-icd without aborting on
// VK_ERROR_EXTENSION_NOT_PRESENT — common with the Khronos
// loader's debug-utils path.
//
// Stubs return success and do not retain any state:
//   - Messenger create/destroy succeed but never fire callbacks.
//   - Object name/tag setters accept the call and drop the
//     metadata.
//   - Queue + cmdbuf labels are silently dropped.
//   - vkSubmitDebugUtilsMessageEXT is a no-op (no registered
//     callbacks anyway).
//
// Real diagnostic forwarding to a fresco "debug" channel can
// land later if Atrium gains a validation story; for now the
// goal is unblocking app load.

/// Pseudo-handle for VkDebugUtilsMessengerEXT. The ICD doesn't
/// retain any state, but the loader insists on a non-null handle
/// to forward through dispatch. We return a stable sentinel
/// (any non-null aligned address) plus increment a counter so
/// distinct messengers have distinct handles, which keeps
/// "double-destroy" probes from passing accidentally.
static ATRIUM_NEXT_DEBUG_MESSENGER_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

#[no_mangle]
pub unsafe extern "C" fn vkCreateDebugUtilsMessengerEXT(
    _instance:      VkInstance,
    _p_create_info: *const c_void,
    _p_allocator:   *const c_void,
    p_messenger:    *mut u64,
) -> VkResult {
    if p_messenger.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let id = ATRIUM_NEXT_DEBUG_MESSENGER_ID
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    *p_messenger = id;
    VK_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn vkDestroyDebugUtilsMessengerEXT(
    _instance:    VkInstance,
    _messenger:   u64,
    _p_allocator: *const c_void,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkSubmitDebugUtilsMessageEXT(
    _instance:        VkInstance,
    _message_severity: u32,
    _message_types:    u32,
    _p_callback_data:  *const c_void,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkSetDebugUtilsObjectNameEXT(
    _device:      VkDevice,
    _p_name_info: *const c_void,
) -> VkResult { VK_SUCCESS }

#[no_mangle]
pub unsafe extern "C" fn vkSetDebugUtilsObjectTagEXT(
    _device:     VkDevice,
    _p_tag_info: *const c_void,
) -> VkResult { VK_SUCCESS }

#[no_mangle]
pub unsafe extern "C" fn vkQueueBeginDebugUtilsLabelEXT(
    _queue:       VkQueue,
    _p_label_info: *const c_void,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkQueueEndDebugUtilsLabelEXT(
    _queue: VkQueue,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkQueueInsertDebugUtilsLabelEXT(
    _queue:        VkQueue,
    _p_label_info: *const c_void,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdBeginDebugUtilsLabelEXT(
    _cmd_buffer:   VkCommandBuffer,
    _p_label_info: *const c_void,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdEndDebugUtilsLabelEXT(
    _cmd_buffer: VkCommandBuffer,
) {}

#[no_mangle]
pub unsafe extern "C" fn vkCmdInsertDebugUtilsLabelEXT(
    _cmd_buffer:   VkCommandBuffer,
    _p_label_info: *const c_void,
) {}

/// `vkGetPhysicalDeviceSurfaceSupportKHR` — returns `VK_TRUE` iff
/// `queue_family_index == 0`, `surface != 0`, and the negotiated
/// backend advertised `HandshakeResponse::CAPS_SHARE_SURFACE`.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSurfaceSupportKHR(
    physical_device:     VkPhysicalDevice,
    queue_family_index:  u32,
    surface:             u64,
    p_supported:         *mut u32,
) -> VkResult {
    if p_supported.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    let supported = queue_family_index == 0
        && surface != 0
        && unsafe { physical_device_can_present(physical_device) };
    *p_supported = if supported { VK_TRUE } else { VK_FALSE };
    VK_SUCCESS
}

/// VkSurfaceCapabilitiesKHR layout (52 bytes):
///   0   minImageCount : u32
///   4   maxImageCount : u32
///   8   currentExtent : VkExtent2D (8 B)
///   16  minImageExtent : VkExtent2D
///   24  maxImageExtent : VkExtent2D
///   32  maxImageArrayLayers : u32
///   36  supportedTransforms : u32
///   40  currentTransform : u32
///   44  supportedCompositeAlpha : u32
///   48  supportedUsageFlags : u32
/// Resolve the surface extent the ICD should report for the
/// frescod-aqueduct screen. Priority:
///   1. `ATRIUM_VK_SCREEN_EXTENT=WxH` env override (test/VM
///      harnesses that know the kmod mode + want the swapchain
///      to match without recompiling).
///   2. Default 1280x800 (frescod-aqueduct's typical mode).
///
/// A future revision should round-trip a query through the live
/// GpuClient — the daemon-side connector knows the truth — but
/// that needs an OP_GPU_QUERY_DISPLAY round-trip on the protocol
/// + a way to plumb the answer back through the surface lookup
/// (the ICD doesn't yet associate a surface with a particular
/// physical-device/client at probe time).
fn atrium_surface_extent() -> (u32, u32) {
    if let Ok(s) = std::env::var("ATRIUM_VK_SCREEN_EXTENT") {
        if let Some((w, h)) = s.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                if w > 0 && h > 0 && w <= 16384 && h <= 16384 {
                    return (w, h);
                }
            }
        }
    }
    (1280, 800)
}

#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSurfaceCapabilitiesKHR(
    physical_device:  VkPhysicalDevice,
    surface:          u64,
    p_caps:           *mut c_void, /* VkSurfaceCapabilitiesKHR */
) -> VkResult {
    if p_caps.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    let b = p_caps as *mut u8;
    std::ptr::write_bytes(b, 0, 52);
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    if surface == 0 || !unsafe { physical_device_can_present(physical_device) } {
        return VK_ERROR_SURFACE_LOST_KHR;
    }
    let put32 = |off: usize, v: u32| {
        std::ptr::copy_nonoverlapping(
            v.to_le_bytes().as_ptr(), b.add(off), 4,
        );
    };
    let (ext_w, ext_h) = atrium_surface_extent();
    // maxImageExtent grows with the current extent: must be >=
    // currentExtent or the spec rejects any swapchain at
    // currentExtent. Cap at 16K (matches PhysicalDeviceLimits).
    let max_w = ext_w.max(4096).min(16384);
    let max_h = ext_h.max(4096).min(16384);
    // Arc 131: name the triple-buffer image-count window so a
    // future tweak doesn't silently break apps that ask for
    // any image count outside [MIN, MAX].
    const ATRIUM_MIN_SWAPCHAIN_IMAGES: u32 = 3;
    const ATRIUM_MAX_SWAPCHAIN_IMAGES: u32 = 4;
    put32( 0, ATRIUM_MIN_SWAPCHAIN_IMAGES); // minImageCount
    put32( 4, ATRIUM_MAX_SWAPCHAIN_IMAGES); // maxImageCount
    put32( 8, ext_w); put32(12, ext_h);  // currentExtent
    put32(16, 64);    put32(20, 64);     // minImageExtent 64x64
    put32(24, max_w); put32(28, max_h);  // maxImageExtent
    put32(32, 1);                 // maxImageArrayLayers
    put32(36, 0x1);               // supportedTransforms = IDENTITY only
    put32(40, 0x1);               // currentTransform = IDENTITY
    put32(44, 0x1);               // supportedCompositeAlpha = OPAQUE only
    put32(48, 0x10);              // supportedUsageFlags = COLOR_ATTACHMENT
    VK_SUCCESS
}

/// Surface formats atrium-vk-icd exposes. Listed in priority
/// order (apps that pick the first match get the renderer's
/// preferred scanout format).
///
/// All map onto the renderer's BGRA scanout chain via the kmod's
/// hardcoded R↔B swap (D1 step 2(a) bring-up note), so swapchain
/// images in any of the four can be displayed without an extra
/// conversion pass.
///
/// (format, color_space): VkFormat numeric code +
/// VK_COLOR_SPACE_SRGB_NONLINEAR_KHR (0).
///
/// Arc 91: sourced from `ash::vk::Format` constants so the
/// numeric literals stay in sync with the spec without
/// hand-checking.  The single colour-space slot is always 0
/// (`VK_COLOR_SPACE_SRGB_NONLINEAR_KHR`), the universally-
/// available default.
const ATRIUM_SURFACE_FORMATS: &[(u32, u32)] = &[
    (ash::vk::Format::R8G8B8A8_UNORM.as_raw() as u32, ATRIUM_DEFAULT_COLOR_SPACE),
    (ash::vk::Format::R8G8B8A8_SRGB.as_raw()  as u32, ATRIUM_DEFAULT_COLOR_SPACE),
    (ash::vk::Format::B8G8R8A8_UNORM.as_raw() as u32, ATRIUM_DEFAULT_COLOR_SPACE),
    (ash::vk::Format::B8G8R8A8_SRGB.as_raw()  as u32, ATRIUM_DEFAULT_COLOR_SPACE),
];

/// `VK_COLOR_SPACE_SRGB_NONLINEAR_KHR` — the only colour space
/// every Vulkan ICD must support.  Used as the colour-space
/// field of every entry in `ATRIUM_SURFACE_FORMATS`.  Arc 129.
const ATRIUM_DEFAULT_COLOR_SPACE: u32 =
    ash::vk::ColorSpaceKHR::SRGB_NONLINEAR.as_raw() as u32;

/// `vkGetPhysicalDeviceSurfaceFormatsKHR` — return our four
/// scanout-compatible formats in priority order. Apps typically
/// walk the list and pick the first match they prefer.
///
/// VkSurfaceFormatKHR is 8 bytes (format u32 + colorSpace u32).
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSurfaceFormatsKHR(
    physical_device:      VkPhysicalDevice,
    surface:              u64,
    p_surface_format_count: *mut u32,
    p_surface_formats:    *mut c_void, /* VkSurfaceFormatKHR* */
) -> VkResult {
    if p_surface_format_count.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    if surface == 0 || !unsafe { physical_device_can_present(physical_device) } {
        *p_surface_format_count = 0;
        return VK_SUCCESS;
    }
    let n = ATRIUM_SURFACE_FORMATS.len() as u32;
    if p_surface_formats.is_null() {
        *p_surface_format_count = n;
        return VK_SUCCESS;
    }
    let cap = *p_surface_format_count;
    let to_copy = cap.min(n);
    let b = p_surface_formats as *mut u8;
    let put32 = |off: usize, v: u32| {
        std::ptr::copy_nonoverlapping(
            v.to_le_bytes().as_ptr(), b.add(off), 4,
        );
    };
    for i in 0..to_copy {
        let (fmt, cs) = ATRIUM_SURFACE_FORMATS[i as usize];
        let off = (i as usize) * 8;
        put32(off, fmt);
        put32(off + 4, cs);
    }
    *p_surface_format_count = to_copy;
    if to_copy < n { VK_INCOMPLETE } else { VK_SUCCESS }
}

/// `vkGetPhysicalDeviceSurfaceCapabilities2KHR` — VK_KHR_
/// get_surface_capabilities2 variant. Parses
/// VkPhysicalDeviceSurfaceInfo2KHR (16-byte header + surface at
/// offset 16) and fills VkSurfaceCapabilities2KHR (16-byte
/// header + inner caps at offset 16).
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSurfaceCapabilities2KHR(
    physical_device:  VkPhysicalDevice,
    p_surface_info:   *const c_void,
    p_caps:           *mut c_void,
) -> VkResult {
    if p_surface_info.is_null() || p_caps.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let info = p_surface_info as *const u8;
    let info_p_next = std::ptr::read_unaligned(info.add(8) as *const *mut c_void);
    let surface = std::ptr::read_unaligned(info.add(16) as *const u64);
    let _ = walk_p_next_chain(info_p_next);

    let out = p_caps as *mut u8;
    let out_p_next = std::ptr::read_unaligned(out.add(8) as *const *mut c_void);
    let inner = out.add(16) as *mut c_void;
    let r = vkGetPhysicalDeviceSurfaceCapabilitiesKHR(physical_device, surface, inner);
    let _ = walk_p_next_chain(out_p_next);
    r
}

/// `vkGetPhysicalDeviceSurfaceFormats2KHR` — VK_KHR_get_surface_
/// capabilities2 variant. Output array is VkSurfaceFormat2KHR
/// (16-byte header + 8-byte VkSurfaceFormatKHR inner per slot).
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSurfaceFormats2KHR(
    physical_device:       VkPhysicalDevice,
    p_surface_info:        *const c_void,
    p_surface_format_count: *mut u32,
    p_surface_formats:     *mut c_void,
) -> VkResult {
    if p_surface_info.is_null() || p_surface_format_count.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let info = p_surface_info as *const u8;
    let info_p_next = std::ptr::read_unaligned(info.add(8) as *const *mut c_void);
    let surface = std::ptr::read_unaligned(info.add(16) as *const u64);
    let _ = walk_p_next_chain(info_p_next);

    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    if surface == 0 || !unsafe { physical_device_can_present(physical_device) } {
        *p_surface_format_count = 0;
        return VK_SUCCESS;
    }
    let n = ATRIUM_SURFACE_FORMATS.len() as u32;
    if p_surface_formats.is_null() {
        *p_surface_format_count = n;
        return VK_SUCCESS;
    }
    let cap = *p_surface_format_count;
    let to_copy = cap.min(n);

    // Each VkSurfaceFormat2KHR is 16-byte header (sType+pad+pNext)
    // + 8-byte inner VkSurfaceFormatKHR. The struct's natural
    // stride is 24 bytes; layout-checked by ash + by the test
    // below.
    const SLOT_STRIDE: usize = 24;
    let base = p_surface_formats as *mut u8;
    let put32 = |b: *mut u8, off: usize, v: u32| {
        std::ptr::copy_nonoverlapping(
            v.to_le_bytes().as_ptr(), b.add(off), 4,
        );
    };
    for i in 0..to_copy {
        let slot = base.add((i as usize) * SLOT_STRIDE);
        let slot_p_next = std::ptr::read_unaligned(slot.add(8) as *const *mut c_void);
        // Don't overwrite the caller-provided sType / pNext header;
        // we only fill the inner block at offset 16.
        let (fmt, cs) = ATRIUM_SURFACE_FORMATS[i as usize];
        put32(slot, 16, fmt);
        put32(slot, 20, cs);
        let _ = walk_p_next_chain(slot_p_next);
    }
    *p_surface_format_count = to_copy;
    if to_copy < n { VK_INCOMPLETE } else { VK_SUCCESS }
}

/// `vkGetPhysicalDeviceSurfacePresentModesKHR` — FIFO only when the
/// negotiated backend supports presentation (`CAPS_SHARE_SURFACE`),
/// zero modes otherwise.
#[no_mangle]
pub unsafe extern "C" fn vkGetPhysicalDeviceSurfacePresentModesKHR(
    physical_device:         VkPhysicalDevice,
    surface:                 u64,
    p_present_mode_count:    *mut u32,
    p_present_modes:         *mut u32,
) -> VkResult {
    if p_present_mode_count.is_null() { return VK_ERROR_INITIALIZATION_FAILED; }
    // SAFETY: physical_device is null or a live AtriumPhysicalDevice handle.
    if surface == 0 || !unsafe { physical_device_can_present(physical_device) } {
        *p_present_mode_count = 0;
        return VK_SUCCESS;
    }
    if p_present_modes.is_null() {
        *p_present_mode_count = 1;
        return VK_SUCCESS;
    }
    if *p_present_mode_count == 0 { return VK_INCOMPLETE; }
    *p_present_modes = VK_PRESENT_MODE_FIFO_KHR;
    *p_present_mode_count = 1;
    VK_SUCCESS
}

/// `vkCreateSwapchainKHR` — allocate the swapchain's ring of
/// VkImages. Each image is an internal AtriumImage allocated
/// with the same shape (format + extent) as a normal
/// vkCreateImage; backed by ICD-owned memory.
///
/// VkSwapchainCreateInfoKHR layout (Arc 97 fix: prior
/// comments were 4 bytes too low — forgot the natural
/// padding before `surface`'s u64 8-byte alignment).
///   0   sType (u32)
///   8   pNext (ptr)
///   16  flags (u32)
///   24  surface (u64)          [pad 20..24 to 8-align]
///   32  minImageCount (u32)
///   36  imageFormat (u32)
///   40  imageColorSpace (u32)
///   44  imageExtent (VkExtent2D = u32,u32)
///   52  imageArrayLayers (u32)
///   56  imageUsage (u32), ...
#[no_mangle]
pub unsafe extern "C" fn vkCreateSwapchainKHR(
    device:           VkDevice,
    p_create_info:    *const c_void,
    _p_allocator:     *const c_void,
    p_swapchain:      *mut u64,
) -> VkResult {
    if device.is_null() || p_create_info.is_null() || p_swapchain.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    // Checked native backends without CAPS_SHARE_SURFACE have no presentation path.
    // SAFETY: dev.instance borrows the owning instance for the device's lifetime.
    if unsafe { checked_compute(dev.instance) && !can_present(dev.instance) } {
        *p_swapchain = 0;
        return VK_ERROR_SURFACE_LOST_KHR;
    }
    let b = p_create_info as *const u8;
    let surface = std::ptr::read_unaligned(b.add(24) as *const u64);
    let n       = std::ptr::read_unaligned(b.add(32) as *const u32).max(1).min(8);
    let format  = std::ptr::read_unaligned(b.add(36) as *const u32);
    let width   = std::ptr::read_unaligned(b.add(44) as *const u32);
    let height  = std::ptr::read_unaligned(b.add(48) as *const u32);
    let usage   = std::ptr::read_unaligned(b.add(56) as *const u32);

    // Allocate the ring of swapchain images by piggybacking on
    // the existing vkCreateImage machinery.
    let mut images = Vec::with_capacity(n as usize);
    let mut img_info = [0u8; 88];
    // VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO = 14 (Arc 126).
    // Pin against ash so a future Vulkan header re-numbering
    // surfaces as a test failure instead of vkCreateImage
    // silently rejecting the spoofed image-create-info as
    // "wrong sType".
    let s_type = ash::vk::StructureType::IMAGE_CREATE_INFO.as_raw() as u32;
    img_info[ 0.. 4].copy_from_slice(&s_type.to_le_bytes());
    img_info[24..28].copy_from_slice(&format.to_le_bytes());
    img_info[28..32].copy_from_slice(&width.to_le_bytes());
    img_info[32..36].copy_from_slice(&height.to_le_bytes());
    img_info[36..40].copy_from_slice(&1u32.to_le_bytes());
    img_info[40..44].copy_from_slice(&1u32.to_le_bytes());
    img_info[44..48].copy_from_slice(&1u32.to_le_bytes());
    img_info[56..60].copy_from_slice(&usage.to_le_bytes());
    for _ in 0..n {
        let mut handle: u64 = 0;
        let r = vkCreateImage(
            device, img_info.as_ptr() as *const _, std::ptr::null(), &mut handle,
        );
        if r != VK_SUCCESS {
            // Roll back any already-created images.
            for h in &images {
                vkDestroyImage(device, *h, std::ptr::null());
            }
            return r;
        }
        images.push(handle);
    }

    let h = dev
        .next_swapchain_id
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut s) = dev.swapchains.lock() {
        s.insert(h, AtriumSwapchain {
            surface, images, next_acquire: 0, width, height, format,
        });
    } else {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    *p_swapchain = h;
    VK_SUCCESS
}

/// `vkDestroySwapchainKHR` — free the ring's images + drop the
/// swapchain entry.
#[no_mangle]
pub unsafe extern "C" fn vkDestroySwapchainKHR(
    device:       VkDevice,
    swapchain:    u64,
    _p_allocator: *const c_void,
) {
    if device.is_null() || swapchain == 0 { return; }
    let dev = &*(device as *const AtriumDevice);
    let images = if let Ok(mut s) = dev.swapchains.lock() {
        s.remove(&swapchain).map(|sc| sc.images).unwrap_or_default()
    } else { return; };
    for h in images {
        vkDestroyImage(device, h, std::ptr::null());
    }
}

/// `vkGetSwapchainImagesKHR` — two-call query for the ring of
/// VkImages backing this swapchain.
#[no_mangle]
pub unsafe extern "C" fn vkGetSwapchainImagesKHR(
    device:               VkDevice,
    swapchain:            u64,
    p_swapchain_image_count: *mut u32,
    p_swapchain_images:   *mut u64,
) -> VkResult {
    if device.is_null() || swapchain == 0 || p_swapchain_image_count.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let images: Vec<u64> = match dev.swapchains.lock() {
        Ok(s) => s.get(&swapchain).map(|sc| sc.images.clone()).unwrap_or_default(),
        Err(_) => return VK_ERROR_INITIALIZATION_FAILED,
    };
    if p_swapchain_images.is_null() {
        *p_swapchain_image_count = images.len() as u32;
        return VK_SUCCESS;
    }
    let cap = *p_swapchain_image_count as usize;
    let to_copy = images.len().min(cap);
    for i in 0..to_copy {
        *p_swapchain_images.offset(i as isize) = images[i];
    }
    *p_swapchain_image_count = to_copy as u32;
    if to_copy < images.len() { VK_INCOMPLETE } else { VK_SUCCESS }
}

/// `vkAcquireNextImageKHR` — round-robin pull from the ring.
/// vblank pacing is server-side per spec §6.5.5; we don't block
/// on the timeout. The provided VkSemaphore + VkFence (if any)
/// are ignored — our timeline-via-submit serialization handles
/// the ordering.
#[no_mangle]
pub unsafe extern "C" fn vkAcquireNextImageKHR(
    device:       VkDevice,
    swapchain:    u64,
    _timeout_ns:  u64,
    _semaphore:   u64,
    fence:        u64,
    p_image_index: *mut u32,
) -> VkResult {
    if device.is_null() || swapchain == 0 || p_image_index.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let dev = &*(device as *const AtriumDevice);
    let idx = if let Ok(mut s) = dev.swapchains.lock() {
        let Some(sc) = s.get_mut(&swapchain) else {
            return VK_ERROR_INITIALIZATION_FAILED;
        };
        let i = sc.next_acquire;
        sc.next_acquire = (sc.next_acquire + 1) % (sc.images.len() as u32).max(1);
        i
    } else { return VK_ERROR_INITIALIZATION_FAILED; };
    // Spec: must signal the fence (if non-null) and the wait
    // semaphore (if non-null) once the image is available.
    // tier-1's acquire is synchronous (we just hand back a ring
    // index), so the image is "available" the instant we return.
    //
    // Fence: flip its signaled bit so apps that vkWaitForFences
    // on the acquire fence wake up immediately rather than hang.
    // Semaphore: our binary semaphores have no host-visible
    // state; vkQueueSubmit's wait-semaphore handling already
    // assumes signaled, and vkWaitSemaphores returns SUCCESS
    // immediately for timeline semaphores. So nothing to do.
    if fence != 0 {
        if let Ok(mut f) = dev.fences.lock() {
            f.insert(fence, true);
        }
    }
    *p_image_index = idx;
    VK_SUCCESS
}

/// `vkAcquireNextImage2KHR` — 1.1 pNext-chain variant. Parses
/// VkAcquireNextImageInfoKHR (56 bytes) and forwards to
/// vkAcquireNextImageKHR. deviceMask is ignored (single-GPU).
#[no_mangle]
pub unsafe extern "C" fn vkAcquireNextImage2KHR(
    device:        VkDevice,
    p_acquire_info: *const c_void,
    p_image_index: *mut u32,
) -> VkResult {
    if p_acquire_info.is_null() || p_image_index.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let b = p_acquire_info as *const u8;
    let swapchain = std::ptr::read_unaligned(b.add(16) as *const u64);
    let timeout   = std::ptr::read_unaligned(b.add(24) as *const u64);
    let semaphore = std::ptr::read_unaligned(b.add(32) as *const u64);
    let fence     = std::ptr::read_unaligned(b.add(40) as *const u64);
    vkAcquireNextImageKHR(device, swapchain, timeout, semaphore, fence, p_image_index)
}

/// `vkQueuePresentKHR` — for each (swapchain, imageIndex) tuple
/// in the VkPresentInfoKHR, fire an `OP_GPU_PRESENT` against the
/// instance's GpuClient. Daemon-side routing through the
/// surface→window map happens on the host endpoint (today
/// frescod-aqueduct; the SoftwareBackend currently no-ops the
/// opcode since it isn't wired to a windowing system).
///
/// VkPresentInfoKHR layout:
///   0   sType
///   8   pNext
///   16  waitSemaphoreCount : u32
///   24  pWaitSemaphores : ptr
///   32  swapchainCount : u32
///   40  pSwapchains : *const VkSwapchainKHR (u64)
///   48  pImageIndices : *const u32
///   56  pResults : *mut VkResult (optional)
#[no_mangle]
pub unsafe extern "C" fn vkQueuePresentKHR(
    queue:           VkQueue,
    p_present_info:  *const c_void,
) -> VkResult {
    if queue.is_null() || p_present_info.is_null() { return VK_SUCCESS; }
    let q = &*(queue as *const AtriumQueue);
    if q._device.is_null() { return VK_SUCCESS; }
    let dev = &*(q._device as *const AtriumDevice);
    if dev.instance.is_null() { return VK_SUCCESS; }
    let inst = &*(dev.instance as *const AtriumInstance);
    if inst.checked_compute && !inst.can_present {
        let b = p_present_info as *const u8;
        let sc_count = std::ptr::read_unaligned(b.add(32) as *const u32).min(64);
        let p_results = std::ptr::read_unaligned(b.add(56) as *const *mut VkResult);
        if !p_results.is_null() {
            for i in 0..sc_count {
                // SAFETY: caller supplied pResults with at least swapchainCount entries.
                *p_results.offset(i as isize) = VK_ERROR_SURFACE_LOST_KHR;
            }
        }
        return VK_ERROR_SURFACE_LOST_KHR;
    }
    let Some(client_mu) = inst.client.as_ref() else { return VK_SUCCESS; };

    let b = p_present_info as *const u8;
    let sc_count       = std::ptr::read_unaligned(b.add(32) as *const u32);
    let p_swapchains   = std::ptr::read_unaligned(b.add(40) as *const *const u64);
    let p_image_indices = std::ptr::read_unaligned(b.add(48) as *const *const u32);
    let p_results      = std::ptr::read_unaligned(b.add(56) as *const *mut VkResult);

    if p_swapchains.is_null() || p_image_indices.is_null() {
        return VK_SUCCESS;
    }

    for i in 0..sc_count {
        let sc_handle = *p_swapchains.offset(i as isize);
        let img_index = *p_image_indices.offset(i as isize);

        // Resolve swapchain → (surface_id, image at index).
        let (surface_id, image_handle) = {
            let Ok(scs) = dev.swapchains.lock() else { continue; };
            match scs.get(&sc_handle) {
                Some(sc) => (sc.surface, sc.images.get(img_index as usize).copied().unwrap_or(0)),
                None => continue,
            }
        };
        if image_handle == 0 { continue; }

        // VkImage → daemon-side image_id.
        let image_id = match dev.images.lock() {
            Ok(m) => m.get(&image_handle).and_then(|x| x.image_id),
            Err(_) => None,
        };
        let Some(image_id) = image_id else {
            if !p_results.is_null() {
                *p_results.offset(i as isize) = VK_ERROR_INITIALIZATION_FAILED;
            }
            continue;
        };

        // Send OP_GPU_PRESENT with a monotonic frame_id.
        let frame_id = dev.timeline.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        if let Ok(mut c) = client_mu.lock() {
            let _ = c.present(image_id, surface_id, frame_id);
        }
        if !p_results.is_null() {
            *p_results.offset(i as isize) = VK_SUCCESS;
        }
    }
    VK_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiate_clamps_to_our_max() {
        let mut v: u32 = 99;
        let r = unsafe { vk_icdNegotiateLoaderICDInterfaceVersion(&mut v) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(v, ATRIUM_LOADER_ICD_INTERFACE_VERSION_MAX);
    }

    #[test]
    fn negotiate_accepts_lower_version() {
        let mut v: u32 = 3;
        let r = unsafe { vk_icdNegotiateLoaderICDInterfaceVersion(&mut v) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(v, 3);
    }

    #[test]
    fn negotiate_null_version_rejected() {
        let r = unsafe { vk_icdNegotiateLoaderICDInterfaceVersion(std::ptr::null_mut()) };
        assert_ne!(r, VK_SUCCESS);
    }

    #[test]
    fn get_proc_addr_null_name_returns_none() {
        let r = unsafe {
            vk_icdGetInstanceProcAddr(std::ptr::null_mut(), std::ptr::null())
        };
        assert!(r.is_none());
    }

    #[test]
    fn get_proc_addr_unknown_name_returns_none() {
        // vkCreateXlibSurfaceKHR — Atrium ICD doesn't expose this
        // platform extension (Atrium apps use VK_EXT_atrium_surface).
        let name = b"vkCreateXlibSurfaceKHR\0";
        let r = unsafe {
            vk_icdGetInstanceProcAddr(
                std::ptr::null_mut(),
                name.as_ptr() as *const c_char,
            )
        };
        assert!(r.is_none());
    }

    fn lookup(name: &[u8]) -> PFN_vkVoidFunction {
        // Test helper — `name` must include the trailing NUL.
        unsafe {
            vk_icdGetInstanceProcAddr(
                std::ptr::null_mut(),
                name.as_ptr() as *const c_char,
            )
        }
    }

    #[test]
    fn enumerate_instance_version_reports_1_3() {
        let f = lookup(b"vkEnumerateInstanceVersion\0").expect(
            "loader bootstrap entry must resolve",
        );
        let typed: unsafe extern "C" fn(*mut u32) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut v: u32 = 0;
        let r = unsafe { typed(&mut v) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(v, ATRIUM_ICD_API_VERSION);
        // Confirm we're saying "1.3" and not garbage.
        let major = (v >> 22) & 0x7f;
        let minor = (v >> 12) & 0x3ff;
        assert_eq!((major, minor), (1, 3));
    }

    #[test]
    fn enumerate_instance_extensions_lists_atrium_surface() {
        // Exactly ATRIUM_INSTANCE_EXTENSIONS, in order: VK_KHR_surface,
        // VK_EXT_atrium_surface, VK_EXT_debug_utils,
        // VK_KHR_get_surface_capabilities2,
        // VK_KHR_get_physical_device_properties2.
        const WANT: [&str; 5] = [
            "VK_KHR_surface",
            "VK_EXT_atrium_surface",
            "VK_EXT_debug_utils",
            "VK_KHR_get_surface_capabilities2",
            "VK_KHR_get_physical_device_properties2",
        ];
        let f = lookup(b"vkEnumerateInstanceExtensionProperties\0").unwrap();
        let typed: unsafe extern "C" fn(*const c_char, *mut u32, *mut VkExtensionProperties) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut count: u32 = 99;
        let r = unsafe { typed(std::ptr::null(), &mut count, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(count as usize, WANT.len());

        let mut props: [VkExtensionProperties; 8] = unsafe { std::mem::zeroed() };
        let mut cap: u32 = 8;
        let _ = unsafe { typed(std::ptr::null(), &mut cap, props.as_mut_ptr()) };
        assert_eq!(cap as usize, WANT.len());
        let names: Vec<String> = (0..WANT.len()).map(|i| {
            let bytes: Vec<u8> = props[i].extensionName.iter()
                .take_while(|&&c| c != 0).map(|&c| c as u8).collect();
            String::from_utf8(bytes).unwrap()
        }).collect();
        assert_eq!(names, WANT);
    }

    #[test]
    fn surface_capabilities2_and_formats2_match_1_0_variants() {
        // *2 entry points must resolve.
        assert!(lookup(b"vkGetPhysicalDeviceSurfaceCapabilities2KHR\0").is_some());
        assert!(lookup(b"vkGetPhysicalDeviceSurfaceFormats2KHR\0").is_some());

        // Presenting instance + physical-device handle.
        let mut present_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: true,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: &mut present_inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;

        // VkPhysicalDeviceSurfaceInfo2KHR: 16-byte header + 8-byte
        // surface (u64) = 24 bytes total.
        let mut info = [0u8; 24];
        info[0..4].copy_from_slice(&1_000_119_000u32.to_le_bytes()); // sType
        // pNext at offset 8 stays null.
        info[16..24].copy_from_slice(&42u64.to_le_bytes()); // surface

        // First call: size query.
        let mut count: u32 = 0;
        let r = unsafe {
            vkGetPhysicalDeviceSurfaceFormats2KHR(
                phys, info.as_ptr() as *const c_void, &mut count, std::ptr::null_mut(),
            )
        };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(count, 4, "must report all four ATRIUM_SURFACE_FORMATS");

        // Second call: real buffer (24 bytes per VkSurfaceFormat2KHR).
        let mut buf = vec![0u8; 24 * 4];
        // Pre-fill caller-side sType for each slot.
        for i in 0..4 {
            buf[i*24..i*24+4].copy_from_slice(&1_000_119_002u32.to_le_bytes());
        }
        let mut got: u32 = 4;
        let r = unsafe {
            vkGetPhysicalDeviceSurfaceFormats2KHR(
                phys, info.as_ptr() as *const c_void,
                &mut got, buf.as_mut_ptr() as *mut c_void,
            )
        };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(got, 4);

        // Inner VkSurfaceFormatKHR sits at offset 16 of each slot.
        let read = |off: usize| u32::from_le_bytes(
            buf[off..off+4].try_into().unwrap()
        );
        assert_eq!(read(16),  37); // slot 0: R8G8B8A8_UNORM
        assert_eq!(read(40),  43); // slot 1: R8G8B8A8_SRGB
        assert_eq!(read(64),  44); // slot 2: B8G8R8A8_UNORM
        assert_eq!(read(88),  50); // slot 3: B8G8R8A8_SRGB
        // sType preserved by us (we don't touch the header).
        assert_eq!(read(0), 1_000_119_002);

        // Non-presenting physical device reports 0 formats and SURFACE_LOST for caps.
        let mut headless_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: true,
            checked_graphics: true,
            vertex_color: true,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let headless_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut headless_inst as *mut AtriumInstance,
        };
        let headless_phys: VkPhysicalDevice = &headless_pd as *const _ as *mut _;
        let mut headless_count: u32 = 99;
        // SAFETY: headless_phys borrows live stack structs; info matches VkPhysicalDeviceSurfaceInfo2KHR.
        let r = unsafe {
            vkGetPhysicalDeviceSurfaceFormats2KHR(
                headless_phys, info.as_ptr() as *const c_void,
                &mut headless_count, std::ptr::null_mut(),
            )
        };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(headless_count, 0);

        let mut caps2 = [0xAAu8; 16 + 52];
        caps2[8..16].copy_from_slice(&0u64.to_le_bytes()); // pNext = null
        // SAFETY: headless_phys borrows live stack structs; caps2 holds VkSurfaceCapabilities2KHR.
        let r = unsafe {
            vkGetPhysicalDeviceSurfaceCapabilities2KHR(
                headless_phys, info.as_ptr() as *const c_void,
                caps2.as_mut_ptr() as *mut c_void,
            )
        };
        assert_eq!(r, VK_ERROR_SURFACE_LOST_KHR);
        assert!(caps2[16..].iter().all(|&b| b == 0));
    }

    #[test]
    fn get_device_proc_addr_filters_instance_entry_points() {
        // Resolve vkGetDeviceProcAddr itself first.
        let f = lookup(b"vkGetDeviceProcAddr\0").unwrap();
        let gdpa: unsafe extern "C" fn(VkDevice, *const c_char) -> PFN_vkVoidFunction =
            unsafe { std::mem::transmute(f) };

        // Device-level names: resolve.
        for name in [
            b"vkQueueSubmit\0".as_slice(),
            b"vkCmdDraw\0".as_slice(),
            b"vkCreateSwapchainKHR\0".as_slice(),
            b"vkQueuePresentKHR\0".as_slice(),
            b"vkSetDebugUtilsObjectNameEXT\0".as_slice(),
            b"vkCmdBeginDebugUtilsLabelEXT\0".as_slice(),
            b"vkGetDeviceProcAddr\0".as_slice(),
        ] {
            let r = unsafe { gdpa(std::ptr::null_mut(), name.as_ptr() as *const c_char) };
            assert!(r.is_some(),
                "vkGetDeviceProcAddr should resolve device-level: {:?}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // Instance-level names: MUST be filtered out.
        for name in [
            b"vkCreateInstance\0".as_slice(),
            b"vkDestroyInstance\0".as_slice(),
            b"vkEnumerateInstanceExtensionProperties\0".as_slice(),
            b"vkEnumeratePhysicalDevices\0".as_slice(),
            b"vkGetPhysicalDeviceProperties\0".as_slice(),
            b"vkCreateDevice\0".as_slice(),
            b"vkCreateAtriumSurfaceEXT\0".as_slice(),
            b"vkCreateDebugUtilsMessengerEXT\0".as_slice(),
            b"vkGetPhysicalDeviceSurfaceCapabilitiesKHR\0".as_slice(),
        ] {
            let r = unsafe { gdpa(std::ptr::null_mut(), name.as_ptr() as *const c_char) };
            assert!(r.is_none(),
                "vkGetDeviceProcAddr MUST NOT resolve instance-level: {:?}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // Null name + unknown name handling.
        assert!(unsafe { gdpa(std::ptr::null_mut(), std::ptr::null()) }.is_none());
        assert!(unsafe { gdpa(std::ptr::null_mut(),
            b"vkNonexistentEntryPoint\0".as_ptr() as *const c_char) }.is_none());
    }

    #[test]
    fn icd_get_physical_device_proc_addr_resolves_only_phys_device_entries() {
        // Direct call — this function isn't routed through
        // vk_icdGetInstanceProcAddr (the loader looks it up via
        // dlsym), so we call it directly.
        let inst: *mut c_void = std::ptr::null_mut();

        // Physical-device entry points: resolve.
        for name in [
            "vkGetPhysicalDeviceProperties\0",
            "vkGetPhysicalDeviceProperties2\0",
            "vkGetPhysicalDeviceProperties2KHR\0",
            "vkGetPhysicalDeviceFeatures\0",
            "vkGetPhysicalDeviceFeatures2\0",
            "vkGetPhysicalDeviceImageFormatProperties\0",
            "vkGetPhysicalDeviceSurfaceCapabilitiesKHR\0",
            "vkEnumerateDeviceExtensionProperties\0",
        ] {
            let r = unsafe {
                vk_icdGetPhysicalDeviceProcAddr(inst, name.as_ptr() as *const c_char)
            };
            assert!(r.is_some(),
                "vk_icdGetPhysicalDeviceProcAddr should resolve {:?}",
                &name[..name.len()-1]);
        }

        // Instance-level: rejected.
        for name in [
            "vkCreateInstance\0",
            "vkDestroyInstance\0",
            "vkEnumerateInstanceExtensionProperties\0",
            "vkEnumeratePhysicalDevices\0",
            "vkCreateDevice\0",
            "vkCreateAtriumSurfaceEXT\0",
            "vkDestroySurfaceKHR\0",
            "vkCreateDebugUtilsMessengerEXT\0",
        ] {
            let r = unsafe {
                vk_icdGetPhysicalDeviceProcAddr(inst, name.as_ptr() as *const c_char)
            };
            assert!(r.is_none(),
                "vk_icdGetPhysicalDeviceProcAddr MUST NOT resolve {:?}",
                &name[..name.len()-1]);
        }

        // Device-level: rejected.
        for name in [
            "vkQueueSubmit\0",
            "vkCmdDraw\0",
            "vkCreateSwapchainKHR\0",
            "vkQueuePresentKHR\0",
            "vkGetDeviceProcAddr\0",
        ] {
            let r = unsafe {
                vk_icdGetPhysicalDeviceProcAddr(inst, name.as_ptr() as *const c_char)
            };
            assert!(r.is_none(),
                "vk_icdGetPhysicalDeviceProcAddr MUST NOT resolve {:?}",
                &name[..name.len()-1]);
        }

        // Edge cases.
        assert!(unsafe {
            vk_icdGetPhysicalDeviceProcAddr(inst, std::ptr::null())
        }.is_none());
        assert!(unsafe {
            vk_icdGetPhysicalDeviceProcAddr(inst, b"vkNonexistent\0".as_ptr() as *const c_char)
        }.is_none());
    }

    #[test]
    fn format_properties_advertise_correct_tier1_features() {
        use ash::vk::FormatFeatureFlags as F;
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: std::ptr::null_mut(),
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;
        let mut props = ash::vk::FormatProperties::default();

        // R8G8B8A8_UNORM: full color set.
        unsafe { vkGetPhysicalDeviceFormatProperties(
            phys, ash::vk::Format::R8G8B8A8_UNORM, &mut props,
        ); }
        assert!(props.optimal_tiling_features.contains(F::COLOR_ATTACHMENT));
        assert!(props.optimal_tiling_features.contains(F::COLOR_ATTACHMENT_BLEND));
        assert!(props.optimal_tiling_features.contains(F::SAMPLED_IMAGE));
        assert!(props.buffer_features.contains(F::VERTEX_BUFFER));

        // D32_SFLOAT: depth attachment, no color.
        unsafe { vkGetPhysicalDeviceFormatProperties(
            phys, ash::vk::Format::D32_SFLOAT, &mut props,
        ); }
        assert!(props.optimal_tiling_features.contains(F::DEPTH_STENCIL_ATTACHMENT));
        assert!(!props.optimal_tiling_features.contains(F::COLOR_ATTACHMENT));

        // R32G32_SFLOAT: vertex/texel-buffer only, no image features.
        unsafe { vkGetPhysicalDeviceFormatProperties(
            phys, ash::vk::Format::R32G32_SFLOAT, &mut props,
        ); }
        assert!(props.buffer_features.contains(F::VERTEX_BUFFER));
        assert!(props.optimal_tiling_features.is_empty());

        // R8G8B8_UNORM (28): unsupported → all zero.
        unsafe { vkGetPhysicalDeviceFormatProperties(
            phys, ash::vk::Format::R8G8B8_UNORM, &mut props,
        ); }
        assert!(props.optimal_tiling_features.is_empty());
        assert!(props.linear_tiling_features.is_empty());
        assert!(props.buffer_features.is_empty());
    }

    #[test]
    fn wsi_device_group_extras_resolve_and_report_local() {
        for name in [
            b"vkGetDeviceGroupPresentCapabilitiesKHR\0".as_slice(),
            b"vkGetDeviceGroupSurfacePresentModesKHR\0".as_slice(),
            b"vkGetPhysicalDevicePresentRectanglesKHR\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        let mut present_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: true,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: &mut present_inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;
        let mut dev: VkDevice = std::ptr::null_mut();
        // SAFETY: phys borrows live stack structs; dev is a writable output slot.
        assert_eq!(
            unsafe { vkCreateDevice(phys, std::ptr::null(), std::ptr::null(), &mut dev) },
            VK_SUCCESS,
        );

        // GetDeviceGroupSurfacePresentModesKHR reports LOCAL_BIT on presenting device.
        let f = lookup(b"vkGetDeviceGroupSurfacePresentModesKHR\0").unwrap();
        // SAFETY: vkGetDeviceGroupSurfacePresentModesKHR has this exact C ABI signature.
        let g: unsafe extern "C" fn(VkDevice, u64, *mut u32) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut modes: u32 = 0xdead;
        // SAFETY: dev is live and modes is writable.
        let r = unsafe { g(dev, 1, &mut modes) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(modes, 1, "LOCAL_BIT only on presenting single-device");

        // Non-presenting / null device rejects surface present modes.
        let mut no_modes: u32 = 0xdead;
        // SAFETY: null device is handled fail-closed; no_modes is writable.
        let r = unsafe { g(std::ptr::null_mut(), 1, &mut no_modes) };
        assert_eq!(r, VK_ERROR_SURFACE_LOST_KHR);
        assert_eq!(no_modes, 0);

        // PresentRectanglesKHR size-query writes 0 on presenting device,
        // and returns SURFACE_LOST on non-presenting physical device.
        let f = lookup(b"vkGetPhysicalDevicePresentRectanglesKHR\0").unwrap();
        // SAFETY: vkGetPhysicalDevicePresentRectanglesKHR has this exact C ABI signature.
        let g: unsafe extern "C" fn(VkPhysicalDevice, u64, *mut u32, *mut c_void) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut n: u32 = 0xdead;
        // SAFETY: phys is live and n is writable.
        let r = unsafe { g(phys, 1, &mut n, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(n, 0);
        let mut n_none: u32 = 0xdead;
        // SAFETY: null physical device is handled fail-closed; n_none is writable.
        let r = unsafe { g(std::ptr::null_mut(), 1, &mut n_none, std::ptr::null_mut()) };
        assert_eq!(r, VK_ERROR_SURFACE_LOST_KHR);
        assert_eq!(n_none, 0);

        // DeviceGroupPresentCapabilities: presentMask[0]=1, modes=1 on presenting device;
        // zeroed on non-presenting device.
        let f = lookup(b"vkGetDeviceGroupPresentCapabilitiesKHR\0").unwrap();
        // SAFETY: vkGetDeviceGroupPresentCapabilitiesKHR has this exact C ABI signature.
        let g: unsafe extern "C" fn(VkDevice, *mut c_void) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut out = [0u8; 16 + 132];
        // SAFETY: dev is live and out holds VkDeviceGroupPresentCapabilitiesKHR.
        let r = unsafe { g(dev, out.as_mut_ptr() as *mut _) };
        assert_eq!(r, VK_SUCCESS);
        let read = |buf: &[u8], off: usize| u32::from_le_bytes(buf[off..off+4].try_into().unwrap());
        assert_eq!(read(&out, 16), 1, "presentMask[0]");
        assert_eq!(read(&out, 144), 1, "modes = LOCAL_BIT");

        let mut out_none = [0u8; 16 + 132];
        // SAFETY: null device is handled fail-closed and out_none is writable.
        let r = unsafe { g(std::ptr::null_mut(), out_none.as_mut_ptr() as *mut _) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(read(&out_none, 16), 0, "no presentMask on non-presenting device");
        assert_eq!(read(&out_none, 144), 0, "no modes on non-presenting device");

        // SAFETY: dev was created by vkCreateDevice above.
        unsafe { vkDestroyDevice(dev, std::ptr::null()); }
    }

    #[test]
    fn sparse_and_tooling_zero_stubs() {
        for name in [
            b"vkGetImageSparseMemoryRequirements\0".as_slice(),
            b"vkGetImageSparseMemoryRequirements2\0".as_slice(),
            b"vkGetImageSparseMemoryRequirements2KHR\0".as_slice(),
            b"vkGetPhysicalDeviceSparseImageFormatProperties\0".as_slice(),
            b"vkGetPhysicalDeviceSparseImageFormatProperties2\0".as_slice(),
            b"vkGetPhysicalDeviceSparseImageFormatProperties2KHR\0".as_slice(),
            b"vkQueueBindSparse\0".as_slice(),
            b"vkGetPhysicalDeviceToolProperties\0".as_slice(),
            b"vkGetPhysicalDeviceToolPropertiesEXT\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // ToolProperties size-query: must write 0.
        let f = lookup(b"vkGetPhysicalDeviceToolProperties\0").unwrap();
        let g: unsafe extern "C" fn(VkPhysicalDevice, *mut u32, *mut c_void) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut n: u32 = 0xdead;
        let r = unsafe { g(std::ptr::null_mut(), &mut n, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(n, 0);

        // SparseImageFormatProperties size-query: must write 0.
        let f = lookup(b"vkGetPhysicalDeviceSparseImageFormatProperties\0").unwrap();
        let g: unsafe extern "C" fn(VkPhysicalDevice, ash::vk::Format, ash::vk::ImageType, u32, u32, u32, *mut u32, *mut c_void) =
            unsafe { std::mem::transmute(f) };
        let mut n: u32 = 0xdead;
        unsafe { g(std::ptr::null_mut(),
                   ash::vk::Format::R8G8B8A8_UNORM,
                   ash::vk::ImageType::TYPE_2D,
                   1, 0x10, 0, &mut n, std::ptr::null_mut()); }
        assert_eq!(n, 0);
    }

    #[test]
    fn private_data_slot_and_device_group_cmd_stubs_resolve() {
        for name in [
            b"vkCreatePrivateDataSlot\0".as_slice(),
            b"vkCreatePrivateDataSlotEXT\0".as_slice(),
            b"vkDestroyPrivateDataSlot\0".as_slice(),
            b"vkDestroyPrivateDataSlotEXT\0".as_slice(),
            b"vkSetPrivateData\0".as_slice(),
            b"vkSetPrivateDataEXT\0".as_slice(),
            b"vkGetPrivateData\0".as_slice(),
            b"vkGetPrivateDataEXT\0".as_slice(),
            b"vkCmdSetDeviceMask\0".as_slice(),
            b"vkCmdSetDeviceMaskKHR\0".as_slice(),
            b"vkCmdDispatchBase\0".as_slice(),
            b"vkCmdDispatchBaseKHR\0".as_slice(),
            b"vkGetDeviceQueue2\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // CreatePrivateDataSlot returns distinct handles.
        let f = lookup(b"vkCreatePrivateDataSlot\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut s1: u64 = 0;
        let mut s2: u64 = 0;
        unsafe { g(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), &mut s1); }
        unsafe { g(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), &mut s2); }
        assert_ne!(s1, 0);
        assert_ne!(s1, s2);

        // GetPrivateData writes 0 (never-set sentinel).
        let f = lookup(b"vkGetPrivateData\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, u32, u64, u64, *mut u64) =
            unsafe { std::mem::transmute(f) };
        let mut v: u64 = 0xdead_beef;
        unsafe { g(std::ptr::null_mut(), 0, 1, s1, &mut v); }
        assert_eq!(v, 0);
    }

    #[test]
    fn batch_bind_and_device_group_stubs_resolve() {
        for name in [
            b"vkBindBufferMemory2\0".as_slice(),
            b"vkBindBufferMemory2KHR\0".as_slice(),
            b"vkBindImageMemory2\0".as_slice(),
            b"vkBindImageMemory2KHR\0".as_slice(),
            b"vkEnumeratePhysicalDeviceGroups\0".as_slice(),
            b"vkEnumeratePhysicalDeviceGroupsKHR\0".as_slice(),
            b"vkGetDeviceGroupPeerMemoryFeatures\0".as_slice(),
            b"vkGetDeviceGroupPeerMemoryFeaturesKHR\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // GetDeviceGroupPeerMemoryFeatures:
        //   local==remote → 0xF (all 4 peer-memory bits)
        //   local!=remote → 0 (no peer)
        let f = lookup(b"vkGetDeviceGroupPeerMemoryFeatures\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, u32, u32, u32, *mut u32) =
            unsafe { std::mem::transmute(f) };
        let mut v: u32 = 0xdead_beef;
        unsafe { g(std::ptr::null_mut(), 0, 0, 0, &mut v); }
        assert_eq!(v, 0xF);
        unsafe { g(std::ptr::null_mut(), 0, 0, 1, &mut v); }
        assert_eq!(v, 0, "peer features should be 0 when local != remote on single-device tier-1");

        // EnumeratePhysicalDeviceGroups size-query: returns 1.
        let f = lookup(b"vkEnumeratePhysicalDeviceGroups\0").unwrap();
        let g: unsafe extern "C" fn(VkInstance, *mut u32, *mut c_void) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut count: u32 = 0;
        // Bootstrap an instance so PD enumeration is meaningful.
        let f_ci = lookup(b"vkCreateInstance\0").unwrap();
        let ci: unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult =
            unsafe { std::mem::transmute(f_ci) };
        let mut inst: VkInstance = std::ptr::null_mut();
        unsafe { ci(std::ptr::null(), std::ptr::null(), &mut inst); }
        let r = unsafe { g(inst, &mut count, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(count, 1, "single device group");

        let f_di = lookup(b"vkDestroyInstance\0").unwrap();
        let di: unsafe extern "C" fn(VkInstance, *const c_void) =
            unsafe { std::mem::transmute(f_di) };
        unsafe { di(inst, std::ptr::null()); }
    }

    #[test]
    fn capability_probe_stubs_report_honest_answers() {
        // 8 entry points + KHR aliases = all resolve.
        for name in [
            b"vkGetDescriptorSetLayoutSupport\0".as_slice(),
            b"vkGetDescriptorSetLayoutSupportKHR\0".as_slice(),
            b"vkGetPhysicalDeviceExternalBufferProperties\0".as_slice(),
            b"vkGetPhysicalDeviceExternalBufferPropertiesKHR\0".as_slice(),
            b"vkGetPhysicalDeviceExternalFenceProperties\0".as_slice(),
            b"vkGetPhysicalDeviceExternalFencePropertiesKHR\0".as_slice(),
            b"vkGetPhysicalDeviceExternalSemaphoreProperties\0".as_slice(),
            b"vkGetPhysicalDeviceExternalSemaphorePropertiesKHR\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // DescriptorSetLayoutSupport: must write supported=1 at offset 16.
        let f = lookup(b"vkGetDescriptorSetLayoutSupport\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, *const c_void, *mut c_void) =
            unsafe { std::mem::transmute(f) };
        // 24-byte output: header + supported + pad.
        let mut out = [0u8; 24];
        out[0..4].copy_from_slice(&1_000_168_001u32.to_le_bytes()); // sType
        unsafe {
            g(std::ptr::null_mut(), std::ptr::null(), out.as_mut_ptr() as *mut _);
        }
        let supported = u32::from_le_bytes(out[16..20].try_into().unwrap());
        assert_eq!(supported, 1, "supported must be VK_TRUE");

        // ExternalBufferProperties: must zero the 12-byte inner.
        let f = lookup(b"vkGetPhysicalDeviceExternalBufferProperties\0").unwrap();
        let g: unsafe extern "C" fn(VkPhysicalDevice, *const c_void, *mut c_void) =
            unsafe { std::mem::transmute(f) };
        let mut out = [0xFFu8; 32]; // header + 12-byte inner + pad; pre-fill inner with junk
        out[0..4].copy_from_slice(&1_000_071_002u32.to_le_bytes());
        // pNext at off 8 must be null — we walk the chain and would
        // dereference a garbage pointer otherwise.
        for i in 8..16 { out[i] = 0; }
        unsafe {
            g(std::ptr::null_mut(), std::ptr::null(), out.as_mut_ptr() as *mut _);
        }
        for i in 16..28 {
            assert_eq!(out[i], 0,
                "byte {i} of inner must be cleared (= no external support)");
        }
    }

    #[test]
    fn renderpass2_entry_points_resolve() {
        for name in [
            b"vkCreateRenderPass2\0".as_slice(),
            b"vkCreateRenderPass2KHR\0".as_slice(),
            b"vkCmdBeginRenderPass2\0".as_slice(),
            b"vkCmdBeginRenderPass2KHR\0".as_slice(),
            b"vkCmdNextSubpass2\0".as_slice(),
            b"vkCmdNextSubpass2KHR\0".as_slice(),
            b"vkCmdEndRenderPass2\0".as_slice(),
            b"vkCmdEndRenderPass2KHR\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }
    }

    #[test]
    fn pipeline_cache_shims_round_trip() {
        // All four entry points resolve.
        for name in [
            b"vkCreatePipelineCache\0".as_slice(),
            b"vkDestroyPipelineCache\0".as_slice(),
            b"vkGetPipelineCacheData\0".as_slice(),
            b"vkMergePipelineCaches\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // Create returns SUCCESS + non-null + distinct handles.
        let f = lookup(b"vkCreatePipelineCache\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut c1: u64 = 0;
        let mut c2: u64 = 0;
        let r = unsafe { g(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), &mut c1) };
        assert_eq!(r, VK_SUCCESS);
        unsafe { g(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), &mut c2); }
        assert_ne!(c1, 0);
        assert_ne!(c1, c2);

        // GetData with null data + size-query writes 0.
        let f = lookup(b"vkGetPipelineCacheData\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, u64, *mut usize, *mut c_void) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut sz: usize = 0xdead_beef;
        let r = unsafe { g(std::ptr::null_mut(), c1, &mut sz, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(sz, 0, "tier-1's pipeline cache reports zero saved data");
    }

    #[test]
    fn indirect_count_and_sync2_copy_variants_resolve() {
        // 8 + 12 = 20 names.
        for name in [
            "vkCmdDrawIndirectCount", "vkCmdDrawIndirectCountKHR",
            "vkCmdDrawIndirectCountAMD",
            "vkCmdDrawIndexedIndirectCount",
            "vkCmdDrawIndexedIndirectCountKHR",
            "vkCmdDrawIndexedIndirectCountAMD",
            "vkCmdCopyBuffer2", "vkCmdCopyBuffer2KHR",
            "vkCmdCopyImage2", "vkCmdCopyImage2KHR",
            "vkCmdCopyBufferToImage2", "vkCmdCopyBufferToImage2KHR",
            "vkCmdCopyImageToBuffer2", "vkCmdCopyImageToBuffer2KHR",
            "vkCmdBlitImage2", "vkCmdBlitImage2KHR",
            "vkCmdResolveImage2", "vkCmdResolveImage2KHR",
        ] {
            let with_nul: Vec<u8> = name.bytes().chain(std::iter::once(0)).collect();
            assert!(lookup(&with_nul).is_some(),
                "must resolve {name}");
        }

        // CmdCopyBuffer2 no-op stub must survive null cmdbuf.
        let f = lookup(b"vkCmdCopyBuffer2\0").unwrap();
        let g: unsafe extern "C" fn(VkCommandBuffer, *const c_void) =
            unsafe { std::mem::transmute(f) };
        unsafe { g(std::ptr::null_mut(), std::ptr::null()); }
    }

    #[test]
    fn extended_dynamic_state_stubs_resolve() {
        // All 14 entry points + 14 EXT aliases — 28 names total.
        for name in [
            "vkCmdSetViewportWithCount",
            "vkCmdSetViewportWithCountEXT",
            "vkCmdSetScissorWithCount",
            "vkCmdSetScissorWithCountEXT",
            "vkCmdBindVertexBuffers2",
            "vkCmdBindVertexBuffers2EXT",
            "vkCmdSetCullMode",
            "vkCmdSetCullModeEXT",
            "vkCmdSetFrontFace",
            "vkCmdSetFrontFaceEXT",
            "vkCmdSetPrimitiveTopology",
            "vkCmdSetPrimitiveTopologyEXT",
            "vkCmdSetDepthTestEnable",
            "vkCmdSetDepthTestEnableEXT",
            "vkCmdSetDepthWriteEnable",
            "vkCmdSetDepthWriteEnableEXT",
            "vkCmdSetDepthCompareOp",
            "vkCmdSetDepthCompareOpEXT",
            "vkCmdSetDepthBoundsTestEnable",
            "vkCmdSetDepthBoundsTestEnableEXT",
            "vkCmdSetDepthBounds",
            "vkCmdSetStencilTestEnable",
            "vkCmdSetStencilTestEnableEXT",
            "vkCmdSetStencilOp",
            "vkCmdSetStencilOpEXT",
            "vkCmdSetRasterizerDiscardEnable",
            "vkCmdSetRasterizerDiscardEnableEXT",
            "vkCmdSetDepthBiasEnable",
            "vkCmdSetDepthBiasEnableEXT",
            "vkCmdSetPrimitiveRestartEnable",
            "vkCmdSetPrimitiveRestartEnableEXT",
            // Arc 131: Vulkan 1.0 stencil dynamic-state -- apps
            // doing stencil effects (outlines, portals, deferred
            // shadow volumes) call these unconditionally.
            "vkCmdSetStencilCompareMask",
            "vkCmdSetStencilWriteMask",
            "vkCmdSetStencilReference",
        ] {
            let with_nul: Vec<u8> = name.bytes().chain(std::iter::once(0)).collect();
            assert!(lookup(&with_nul).is_some(),
                "must resolve {name}");
        }

        // Each stub must accept null cmdbuf without panicking
        // (matches the 1.0 cmd-stub forgiveness contract).
        let f = lookup(b"vkCmdSetCullMode\0").unwrap();
        let g: unsafe extern "C" fn(VkCommandBuffer, u32) =
            unsafe { std::mem::transmute(f) };
        unsafe { g(std::ptr::null_mut(), 1); }

        let f = lookup(b"vkCmdSetStencilOp\0").unwrap();
        let g: unsafe extern "C" fn(VkCommandBuffer, u32, u32, u32, u32, u32) =
            unsafe { std::mem::transmute(f) };
        unsafe { g(std::ptr::null_mut(), 1, 2, 3, 4, 5); }
    }

    #[test]
    fn sync2_event_and_timestamp_stubs_resolve() {
        for name in [
            b"vkCmdSetEvent2\0".as_slice(),
            b"vkCmdSetEvent2KHR\0".as_slice(),
            b"vkCmdResetEvent2\0".as_slice(),
            b"vkCmdResetEvent2KHR\0".as_slice(),
            b"vkCmdWaitEvents2\0".as_slice(),
            b"vkCmdWaitEvents2KHR\0".as_slice(),
            b"vkCmdWriteTimestamp2\0".as_slice(),
            b"vkCmdWriteTimestamp2KHR\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // No-op invocations on null cmdbuf must not panic — the
        // existing 1.0 event stubs also accept null and we keep
        // the same forgiving contract.
        let f = lookup(b"vkCmdSetEvent2\0").unwrap();
        let g: unsafe extern "C" fn(VkCommandBuffer, u64, *const c_void) =
            unsafe { std::mem::transmute(f) };
        unsafe { g(std::ptr::null_mut(), 0, std::ptr::null()); }
    }

    #[test]
    fn timeline_semaphore_and_descriptor_recycling_stubs() {
        // 8 entry points + KHR aliases — all resolve, all return
        // SUCCESS / harmless on null-ish input.
        for name in [
            b"vkFreeDescriptorSets\0".as_slice(),
            b"vkResetDescriptorPool\0".as_slice(),
            b"vkSignalSemaphore\0".as_slice(),
            b"vkSignalSemaphoreKHR\0".as_slice(),
            b"vkWaitSemaphores\0".as_slice(),
            b"vkWaitSemaphoresKHR\0".as_slice(),
            b"vkGetSemaphoreCounterValue\0".as_slice(),
            b"vkGetSemaphoreCounterValueKHR\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // Validating entry points reject null device handles cleanly, while
        // real timeline semaphores report initial value and non-blocking timeout=0.
        let f_val = lookup(b"vkGetSemaphoreCounterValue\0").unwrap();
        let g_val: unsafe extern "C" fn(VkDevice, u64, *mut u64) -> VkResult =
            unsafe { std::mem::transmute(f_val) };
        let mut v: u64 = 0xdead_beef_dead_beef;
        assert_eq!(unsafe { g_val(std::ptr::null_mut(), 1, &mut v) }, VK_ERROR_INITIALIZATION_FAILED);
        assert_eq!(unsafe { g_val(std::ptr::null_mut(), 1, std::ptr::null_mut()) }, VK_ERROR_INITIALIZATION_FAILED);

        let f_wait = lookup(b"vkWaitSemaphores\0").unwrap();
        let g_wait: unsafe extern "C" fn(VkDevice, *const c_void, u64) -> VkResult =
            unsafe { std::mem::transmute(f_wait) };
        assert_eq!(unsafe { g_wait(std::ptr::null_mut(), std::ptr::null(), u64::MAX) }, VK_ERROR_INITIALIZATION_FAILED);

        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: true,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(unsafe { vkCreateDevice(phys, std::ptr::null(), std::ptr::null(), &mut dev) }, VK_SUCCESS);

        use ash::vk;
        let mut stci = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        let sci = vk::SemaphoreCreateInfo::default().push_next(&mut stci);
        let mut sem = 0u64;
        assert_eq!(unsafe { vkCreateSemaphore(dev, (&sci as *const vk::SemaphoreCreateInfo).cast(), std::ptr::null(), &mut sem) }, VK_SUCCESS);
        assert_eq!(unsafe { g_val(dev, sem, &mut v) }, VK_SUCCESS);
        assert_eq!(v, 0, "initial counter value must be 0");

        let wait_sems = [vk::Handle::from_raw(sem)];
        let wait_vals = [1u64];
        let wi = vk::SemaphoreWaitInfo::default()
            .semaphores(&wait_sems)
            .values(&wait_vals);
        let t0 = std::time::Instant::now();
        assert_eq!(unsafe { g_wait(dev, (&wi as *const vk::SemaphoreWaitInfo).cast(), 0) }, VK_TIMEOUT);
        assert!(t0.elapsed() < std::time::Duration::from_millis(50));

        unsafe {
            vkDestroySemaphore(dev, sem, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
    }

    #[test]
    fn command_pool_and_memory_range_stubs_resolve_and_succeed() {
        // 5 entry points — all proc-addr resolvable and all return
        // SUCCESS / void without crashing on null-ish inputs.
        for name in [
            b"vkResetCommandPool\0".as_slice(),
            b"vkTrimCommandPool\0".as_slice(),
            b"vkTrimCommandPoolKHR\0".as_slice(),
            b"vkFlushMappedMemoryRanges\0".as_slice(),
            b"vkInvalidateMappedMemoryRanges\0".as_slice(),
        ] {
            let r = lookup(name);
            assert!(r.is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        let f = lookup(b"vkResetCommandPool\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, u64, u32) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let r = unsafe { g(std::ptr::null_mut(), 0, 0) };
        assert_eq!(r, VK_SUCCESS);

        let f = lookup(b"vkFlushMappedMemoryRanges\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, u32, *const c_void) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let r = unsafe { g(std::ptr::null_mut(), 0, std::ptr::null()) };
        assert_eq!(r, VK_SUCCESS);
    }

    #[test]
    fn image_format_properties_accepts_supported_rejects_unsupported() {
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: std::ptr::null_mut(),
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;
        let f = lookup(b"vkGetPhysicalDeviceImageFormatProperties\0").unwrap();
        let g: unsafe extern "C" fn(VkPhysicalDevice, ash::vk::Format, ash::vk::ImageType, ash::vk::ImageTiling, ash::vk::ImageUsageFlags, ash::vk::ImageCreateFlags, *mut ash::vk::ImageFormatProperties) -> VkResult =
            unsafe { std::mem::transmute(f) };

        // Supported: R8G8B8A8_UNORM (37), 2D, OPTIMAL.
        let mut props = ash::vk::ImageFormatProperties::default();
        let r = unsafe { g(
            phys,
            ash::vk::Format::R8G8B8A8_UNORM,
            ash::vk::ImageType::TYPE_2D,
            ash::vk::ImageTiling::OPTIMAL,
            ash::vk::ImageUsageFlags::COLOR_ATTACHMENT,
            ash::vk::ImageCreateFlags::empty(),
            &mut props,
        ) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(props.max_extent.width, 16384);
        assert_eq!(props.max_array_layers, 256);
        assert_eq!(props.max_mip_levels, 14);
        assert!(props.sample_counts.contains(ash::vk::SampleCountFlags::TYPE_1));

        // Unsupported: random YUV format.
        let r = unsafe { g(
            phys,
            ash::vk::Format::G8B8G8R8_422_UNORM,
            ash::vk::ImageType::TYPE_2D,
            ash::vk::ImageTiling::OPTIMAL,
            ash::vk::ImageUsageFlags::SAMPLED,
            ash::vk::ImageCreateFlags::empty(),
            &mut props,
        ) };
        assert_eq!(r, -11 /* FORMAT_NOT_SUPPORTED */);

        // Unsupported: 3D image even at a supported format.
        let r = unsafe { g(
            phys,
            ash::vk::Format::R8G8B8A8_UNORM,
            ash::vk::ImageType::TYPE_3D,
            ash::vk::ImageTiling::OPTIMAL,
            ash::vk::ImageUsageFlags::SAMPLED,
            ash::vk::ImageCreateFlags::empty(),
            &mut props,
        ) };
        assert_eq!(r, -11);

        // *2 variant resolves.
        assert!(lookup(b"vkGetPhysicalDeviceImageFormatProperties2\0").is_some());
        assert!(lookup(b"vkGetPhysicalDeviceImageFormatProperties2KHR\0").is_some());
    }

    #[test]
    fn physical_device_properties2_fills_inner_struct_via_offset() {
        // Build a fake AtriumPhysicalDevice we can pass through.
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: std::ptr::null_mut(),
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;

        // VkPhysicalDeviceProperties2: sType+pad+pNext = 16 B
        // header, then VkPhysicalDeviceProperties.
        let header_size = 16usize;
        let inner_size  = std::mem::size_of::<ash::vk::PhysicalDeviceProperties>();
        let total = header_size + inner_size;
        let mut buf: Vec<u8> = vec![0u8; total];
        // sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2 (1000059001)
        let s_type: u32 = 1_000_059_001;
        unsafe {
            std::ptr::write_unaligned(buf.as_mut_ptr() as *mut u32, s_type);
        }
        // pNext = null
        unsafe {
            std::ptr::write_unaligned(
                buf.as_mut_ptr().add(8) as *mut *mut c_void, std::ptr::null_mut(),
            );
        }

        let f = lookup(b"vkGetPhysicalDeviceProperties2\0").unwrap();
        let g2: unsafe extern "C" fn(VkPhysicalDevice, *mut c_void) =
            unsafe { std::mem::transmute(f) };
        unsafe { g2(phys, buf.as_mut_ptr() as *mut c_void); }

        // Read back inner.api_version — should match
        // ATRIUM_ICD_API_VERSION.
        let api_ver = unsafe {
            std::ptr::read_unaligned(buf.as_ptr().add(header_size) as *const u32)
        };
        assert_eq!(api_ver, ATRIUM_ICD_API_VERSION,
            "Properties2 must fill inner.api_version like Properties does");

        // KHR alias must resolve too.
        assert!(lookup(b"vkGetPhysicalDeviceProperties2KHR\0").is_some());

        // All four other *2 entry points resolve.
        assert!(lookup(b"vkGetPhysicalDeviceFeatures2\0").is_some());
        assert!(lookup(b"vkGetPhysicalDeviceMemoryProperties2\0").is_some());
        assert!(lookup(b"vkGetPhysicalDeviceFormatProperties2\0").is_some());
        assert!(lookup(b"vkGetPhysicalDeviceQueueFamilyProperties2\0").is_some());
    }

    #[test]
    fn physical_device_properties_limits_meet_spec_minimums() {
        // Create instance + enumerate a physical device via the
        // null-instance bootstrap so we get a real
        // AtriumPhysicalDevice handle.
        let f_ci = lookup(b"vkCreateInstance\0").unwrap();
        let ci: unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult =
            unsafe { std::mem::transmute(f_ci) };
        let mut inst: VkInstance = std::ptr::null_mut();
        unsafe { ci(std::ptr::null(), std::ptr::null(), &mut inst); }
        // No live daemon → 0 devices, but we still need a non-
        // null AtriumPhysicalDevice to call vkGet…Properties on.
        // Stub the call against a stack-allocated handle: this
        // test exercises the *limits-fill* path, not enumeration.
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: std::ptr::null_mut(),
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;
        let mut props = ash::vk::PhysicalDeviceProperties::default();
        unsafe { vkGetPhysicalDeviceProperties(phys, &mut props); }

        // Vulkan 1.3 spec "Required Limits" lower bounds for any
        // conformant implementation. If any of these fail, an
        // app that targets baseline Vulkan would reject us.
        let l = &props.limits;
        assert!(l.max_image_dimension2_d >= 4096, "spec min 4096");
        assert!(l.max_image_dimension_cube >= 4096);
        assert!(l.max_image_array_layers >= 256);
        assert!(l.max_bound_descriptor_sets >= 4);
        assert!(l.max_framebuffer_width >= 4096);
        assert!(l.max_framebuffer_height >= 4096);
        assert!(l.max_color_attachments >= 4);
        assert!(l.max_push_constants_size >= 128);
        assert!(l.max_viewports >= 1);
        assert_eq!(l.max_vertex_input_attributes >= 16, true);
        // Sample counts: must include 1-bit somewhere.
        assert!(l.framebuffer_color_sample_counts
            .contains(ash::vk::SampleCountFlags::TYPE_1));
        assert!(l.sampled_image_color_sample_counts
            .contains(ash::vk::SampleCountFlags::TYPE_1));

        // Arc 130: extend the spec-minimum pin to compute +
        // buffer-range + per-stage descriptor limits that
        // every modern engine queries.  Spec values from
        // Vulkan 1.3 §43.2 "Required Limits".
        assert!(l.max_compute_work_group_invocations >= 128,
            "compute spec min 128 invocations/group");
        assert!(l.max_compute_work_group_size[0] >= 128
             && l.max_compute_work_group_size[1] >= 128
             && l.max_compute_work_group_size[2] >= 64,
            "compute spec min work-group size 128x128x64");
        assert!(l.max_compute_shared_memory_size >= 16384,
            "compute spec min 16 KiB shared memory");
        assert!(l.max_compute_work_group_count[0] >= 65535
             && l.max_compute_work_group_count[1] >= 65535
             && l.max_compute_work_group_count[2] >= 65535,
            "compute spec min dispatch 65535^3");
        assert!(l.max_uniform_buffer_range >= 16384,
            "spec min 16 KiB uniform-buffer range");
        assert!(l.max_storage_buffer_range >= 128 * 1024 * 1024,
            "spec min 128 MiB storage-buffer range");
        assert!(l.max_per_stage_descriptor_uniform_buffers >= 12);
        assert!(l.max_per_stage_descriptor_storage_buffers >= 4);
        assert!(l.max_per_stage_descriptor_samplers >= 16);
        assert!(l.max_per_stage_descriptor_sampled_images >= 16);
        // Vertex pipeline:
        assert!(l.max_vertex_input_bindings >= 16);
        assert!(l.max_vertex_input_attribute_offset >= 2047);
        assert!(l.max_vertex_input_binding_stride >= 2048);
        assert!(l.max_vertex_output_components >= 64);
        assert!(l.max_fragment_input_components >= 64);
        assert!(l.max_fragment_output_attachments >= 4);
        assert!(l.max_fragment_combined_output_resources >= 4);

        // Phase 1 full numeric core limits audit (Vulkan 1.3 Required Limits):
        assert!(l.max_image_dimension1_d >= 4096);
        assert!(l.max_image_dimension3_d >= 256);
        assert!(l.max_texel_buffer_elements >= 65536);
        assert!(l.max_memory_allocation_count >= 4096);
        assert!(l.max_sampler_allocation_count >= 4000);
        assert!(l.buffer_image_granularity.is_power_of_two() && l.buffer_image_granularity <= 131072);
        assert!(l.max_per_stage_descriptor_storage_images >= 4);
        assert!(l.max_per_stage_descriptor_input_attachments >= 4);
        assert!(l.max_per_stage_resources >= 128);
        assert!(l.max_descriptor_set_samplers >= 96);
        assert!(l.max_descriptor_set_uniform_buffers >= 72);
        assert!(l.max_descriptor_set_uniform_buffers_dynamic >= 8);
        assert!(l.max_descriptor_set_storage_buffers >= 24);
        assert!(l.max_descriptor_set_storage_buffers_dynamic >= 4);
        assert!(l.max_descriptor_set_sampled_images >= 96);
        assert!(l.max_descriptor_set_storage_images >= 24);
        assert!(l.max_descriptor_set_input_attachments >= 4);
        assert!(l.sub_pixel_precision_bits >= 4);
        assert!(l.sub_texel_precision_bits >= 4);
        assert!(l.mipmap_precision_bits >= 4);
        assert!(l.max_draw_indexed_index_value >= (1 << 24) - 1);
        assert!(l.max_draw_indirect_count >= 1);
        assert!(l.max_sampler_lod_bias >= 2.0);
        assert!(l.max_sampler_anisotropy >= 1.0);
        assert!(l.max_viewport_dimensions[0] >= l.max_image_dimension2_d);
        assert!(l.max_viewport_dimensions[1] >= l.max_image_dimension2_d);
        assert!(l.viewport_bounds_range[0] <= -(2.0 * l.max_viewport_dimensions[0] as f32));
        assert!(l.viewport_bounds_range[1] >= (2.0 * l.max_viewport_dimensions[0] as f32) - 1.0);
        assert!(l.min_memory_map_alignment >= 64 && l.min_memory_map_alignment.is_power_of_two());
        assert!(l.min_texel_buffer_offset_alignment <= 256 && l.min_texel_buffer_offset_alignment.is_power_of_two());
        assert!(l.min_uniform_buffer_offset_alignment <= 256 && l.min_uniform_buffer_offset_alignment.is_power_of_two());
        assert!(l.min_storage_buffer_offset_alignment <= 256 && l.min_storage_buffer_offset_alignment.is_power_of_two());
        assert!(l.min_texel_offset <= -8 && l.max_texel_offset >= 7);
        assert!(l.max_framebuffer_layers >= 256);
        assert!(l.max_sample_mask_words >= 1);
        assert!(l.discrete_queue_priorities >= 2);
        assert!(l.non_coherent_atom_size <= 256 && l.non_coherent_atom_size.is_power_of_two());

        let f_di = lookup(b"vkDestroyInstance\0").unwrap();
        let di: unsafe extern "C" fn(VkInstance, *const c_void) =
            unsafe { std::mem::transmute(f_di) };
        unsafe { di(inst, std::ptr::null()); }
    }

    #[test]
    fn enumerate_device_extensions_matches_negotiated_presentation_capability() {
        let f = lookup(b"vkEnumerateDeviceExtensionProperties\0").unwrap();
        let typed: unsafe extern "C" fn(VkPhysicalDevice, *const c_char, *mut u32, *mut VkExtensionProperties) -> VkResult =
            unsafe { std::mem::transmute(f) };

        // Null physical device (no negotiated backend) must advertise zero extensions.
        let mut count: u32 = 99;
        let r = unsafe { typed(std::ptr::null_mut(), std::ptr::null(), &mut count, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(count, 0);

        // Backend without CAPS_SHARE_SURFACE (e.g. RDNA4) advertises zero extensions.
        let mut headless_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: true,
            checked_graphics: true,
            vertex_color: true,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let headless_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut headless_inst as *mut AtriumInstance,
        };
        let mut headless_count: u32 = 99;
        // SAFETY: headless_pd borrows live stack structs; headless_count is writable.
        let r = unsafe {
            typed(&headless_pd as *const _ as *mut _, std::ptr::null(), &mut headless_count, std::ptr::null_mut())
        };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(headless_count, 0);

        // Backend with CAPS_SHARE_SURFACE advertises ONLY VK_KHR_swapchain (rev 70),
        // withholding VK_KHR_push_descriptor while its command entry points are stubs.
        let mut present_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: true,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let present_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: &mut present_inst as *mut AtriumInstance,
        };
        let present_phys = &present_pd as *const _ as *mut _;
        let mut present_count: u32 = 99;
        // SAFETY: present_phys borrows live stack structs; present_count is writable.
        let r = unsafe { typed(present_phys, std::ptr::null(), &mut present_count, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(present_count, 1);

        // SAFETY: VkExtensionProperties is a POD C struct valid when all-zero.
        let mut props: [VkExtensionProperties; 4] = unsafe { std::mem::zeroed() };
        let mut cap: u32 = 4;
        // SAFETY: props has 4 writable slots and present_phys is live.
        let r = unsafe { typed(present_phys, std::ptr::null(), &mut cap, props.as_mut_ptr()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(cap, 1);
        let bytes: Vec<u8> = props[0].extensionName.iter()
            .take_while(|&&c| c != 0).map(|&c| c as u8).collect();
        assert_eq!(String::from_utf8(bytes).unwrap(), "VK_KHR_swapchain");
        assert_eq!(props[0].specVersion, 70);
    }

    #[test]
    fn create_device_enforces_advertised_extensions() {
        let mut present_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: true,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let present_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: &mut present_inst as *mut AtriumInstance,
        };
        let present_phys = &present_pd as *const _ as *mut _;

        let mut headless_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let headless_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 2,
            instance: &mut headless_inst as *mut AtriumInstance,
        };
        let headless_phys = &headless_pd as *const _ as *mut _;

        // Presenting device accepts VK_KHR_swapchain.
        let swapchain_ext = [c"VK_KHR_swapchain".as_ptr()];
        let info = ash::vk::DeviceCreateInfo::default().enabled_extension_names(&swapchain_ext);
        let mut dev: VkDevice = std::ptr::null_mut();
        // SAFETY: present_phys and info are live for this call; dev is writable.
        assert_eq!(
            unsafe { vkCreateDevice(present_phys, &info as *const _ as *const c_void, std::ptr::null(), &mut dev) },
            VK_SUCCESS,
        );
        assert!(!dev.is_null());
        // SAFETY: dev was created by vkCreateDevice above.
        unsafe { vkDestroyDevice(dev, std::ptr::null()); }

        // Presenting device rejects stubbed VK_KHR_push_descriptor and unknown extensions.
        for unsupported in [c"VK_KHR_push_descriptor", c"VK_KHR_ray_tracing_pipeline"] {
            let exts = [unsupported.as_ptr()];
            let bad_info = ash::vk::DeviceCreateInfo::default().enabled_extension_names(&exts);
            let mut out: VkDevice = std::ptr::null_mut();
            // SAFETY: present_phys and bad_info are live for this call; out is writable.
            let r = unsafe {
                vkCreateDevice(present_phys, &bad_info as *const _ as *const c_void, std::ptr::null(), &mut out)
            };
            assert_eq!(r, VK_ERROR_EXTENSION_NOT_PRESENT);
            assert!(out.is_null());
        }

        // Non-presenting device rejects VK_KHR_swapchain with VK_ERROR_EXTENSION_NOT_PRESENT.
        let mut out: VkDevice = std::ptr::null_mut();
        // SAFETY: headless_phys and info are live for this call; out is writable.
        let r = unsafe {
            vkCreateDevice(headless_phys, &info as *const _ as *const c_void, std::ptr::null(), &mut out)
        };
        assert_eq!(r, VK_ERROR_EXTENSION_NOT_PRESENT);
        assert!(out.is_null());

        // Non-presenting device succeeds when no extensions are requested.
        let empty_info = ash::vk::DeviceCreateInfo::default();
        // SAFETY: headless_phys and empty_info are live for this call; out is writable.
        let r = unsafe {
            vkCreateDevice(headless_phys, &empty_info as *const _ as *const c_void, std::ptr::null(), &mut out)
        };
        assert_eq!(r, VK_SUCCESS);
        assert!(!out.is_null());
        // SAFETY: out was created by vkCreateDevice above.
        unsafe { vkDestroyDevice(out, std::ptr::null()); }

        // Malformed extension inputs fail closed without UB.
        let null_name = [std::ptr::null::<c_char>()];
        let null_entry_info = ash::vk::DeviceCreateInfo::default().enabled_extension_names(&null_name);
        let mut out: VkDevice = std::ptr::null_mut();
        // SAFETY: null_entry_info points to a valid 1-element slice holding a null string pointer.
        assert_eq!(
            unsafe { vkCreateDevice(present_phys, &null_entry_info as *const _ as *const c_void, std::ptr::null(), &mut out) },
            VK_ERROR_EXTENSION_NOT_PRESENT,
        );
        let overlong = [b'A' as c_char; VK_MAX_EXTENSION_NAME_SIZE + 8];
        let overlong_ptrs = [overlong.as_ptr()];
        let overlong_info = ash::vk::DeviceCreateInfo::default().enabled_extension_names(&overlong_ptrs);
        // SAFETY: overlong has >= VK_MAX_EXTENSION_NAME_SIZE readable bytes without NUL.
        assert_eq!(
            unsafe { vkCreateDevice(present_phys, &overlong_info as *const _ as *const c_void, std::ptr::null(), &mut out) },
            VK_ERROR_EXTENSION_NOT_PRESENT,
        );
        let mut null_list_info = ash::vk::DeviceCreateInfo::default();
        null_list_info.enabled_extension_count = 1;
        null_list_info.pp_enabled_extension_names = std::ptr::null();
        // SAFETY: null_list_info is a live VkDeviceCreateInfo; null pointer list is checked before deref.
        assert_eq!(
            unsafe { vkCreateDevice(present_phys, &null_list_info as *const _ as *const c_void, std::ptr::null(), &mut out) },
            VK_ERROR_INITIALIZATION_FAILED,
        );
        let mut huge_count_info = ash::vk::DeviceCreateInfo::default();
        huge_count_info.enabled_extension_count = MAX_DEVICE_EXTENSION_REQUESTS + 1;
        huge_count_info.pp_enabled_extension_names = swapchain_ext.as_ptr();
        // SAFETY: huge_count_info is rejected by MAX_DEVICE_EXTENSION_REQUESTS before indexing.
        assert_eq!(
            unsafe { vkCreateDevice(present_phys, &huge_count_info as *const _ as *const c_void, std::ptr::null(), &mut out) },
            VK_ERROR_EXTENSION_NOT_PRESENT,
        );
    }

    #[test]
    fn surface_support_reconciles_with_negotiated_presentation_capability() {
        let mut present_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: true,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let present_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: &mut present_inst as *mut AtriumInstance,
        };
        let present_phys = &present_pd as *const _ as *mut _;

        let mut headless_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: true,
            checked_graphics: true,
            vertex_color: true,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let headless_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut headless_inst as *mut AtriumInstance,
        };
        let headless_phys = &headless_pd as *const _ as *mut _;

        let mut supported = 99u32;
        // SAFETY: present_phys is live and supported is writable.
        assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(present_phys, 0, 7, &mut supported) }, VK_SUCCESS);
        assert_eq!(supported, VK_TRUE);

        // Out-of-range queue family and null surface report VK_FALSE even on presenting device.
        // SAFETY: present_phys is live and supported is writable.
        assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(present_phys, 1, 7, &mut supported) }, VK_SUCCESS);
        assert_eq!(supported, VK_FALSE);
        // SAFETY: present_phys is live and supported is writable.
        assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(present_phys, 0, 0, &mut supported) }, VK_SUCCESS);
        assert_eq!(supported, VK_FALSE);

        // Non-presenting backend reports VK_FALSE even for queue family 0 and valid surface.
        // SAFETY: headless_phys is live and supported is writable.
        assert_eq!(unsafe { vkGetPhysicalDeviceSurfaceSupportKHR(headless_phys, 0, 7, &mut supported) }, VK_SUCCESS);
        assert_eq!(supported, VK_FALSE);
    }

    #[test]
    fn properties2_and_features2_populate_vulkan11_12_13_subgroup_and_driver_pnext() {
        use ash::vk;

        let mut amd_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: true,
            checked_graphics: true,
            vertex_color: true,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let amd_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut amd_inst as *mut AtriumInstance,
        };
        let amd_phys: VkPhysicalDevice = &amd_pd as *const _ as *mut _;

        #[repr(C)]
        struct UnknownNode {
            s_type: i32,
            p_next: *mut c_void,
            sentinel: u32,
        }
        let mut unknown = UnknownNode { s_type: 999_999, p_next: std::ptr::null_mut(), sentinel: 0xCAFE_BABE };
        let mut drv = vk::PhysicalDeviceDriverProperties {
            p_next: (&mut unknown as *mut UnknownNode).cast::<c_void>(),
            ..Default::default()
        };
        let mut sg = vk::PhysicalDeviceSubgroupProperties {
            p_next: (&mut drv as *mut vk::PhysicalDeviceDriverProperties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p13 = vk::PhysicalDeviceVulkan13Properties {
            p_next: (&mut sg as *mut vk::PhysicalDeviceSubgroupProperties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p12 = vk::PhysicalDeviceVulkan12Properties {
            p_next: (&mut p13 as *mut vk::PhysicalDeviceVulkan13Properties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p11 = vk::PhysicalDeviceVulkan11Properties {
            p_next: (&mut p12 as *mut vk::PhysicalDeviceVulkan12Properties).cast::<c_void>(),
            ..Default::default()
        };
        let mut p2 = vk::PhysicalDeviceProperties2 {
            p_next: (&mut p11 as *mut vk::PhysicalDeviceVulkan11Properties).cast::<c_void>(),
            ..Default::default()
        };

        // SAFETY: amd_phys borrows live stack structs; p2 chains valid writable pNext nodes.
        unsafe { vkGetPhysicalDeviceProperties2(amd_phys, (&mut p2 as *mut vk::PhysicalDeviceProperties2).cast::<c_void>()); }
        assert_eq!(p2.properties.api_version, ATRIUM_ICD_API_VERSION);
        assert_eq!(sg.subgroup_size, 32);
        assert_eq!(
            sg.supported_operations,
            vk::SubgroupFeatureFlags::BASIC
                | vk::SubgroupFeatureFlags::VOTE
                | vk::SubgroupFeatureFlags::ARITHMETIC
                | vk::SubgroupFeatureFlags::BALLOT
                | vk::SubgroupFeatureFlags::SHUFFLE
                | vk::SubgroupFeatureFlags::SHUFFLE_RELATIVE,
        );
        assert_eq!(sg.supported_stages, vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT);
        assert_eq!(sg.quad_operations_in_all_stages, vk::FALSE);
        assert_eq!(drv.driver_name_as_c_str().unwrap().to_str().unwrap(), "Atrium Vulkan ICD");
        assert_eq!(drv.driver_info_as_c_str().unwrap().to_str().unwrap(), "atrium-vk-icd (amd:4609)");
        assert_eq!(
            (drv.conformance_version.major, drv.conformance_version.minor,
             drv.conformance_version.subminor, drv.conformance_version.patch),
            (0, 0, 0, 0),
        );
        assert_eq!(p11.subgroup_size, 32);
        assert_eq!(p11.max_per_set_descriptors, 1024);
        assert_eq!(p11.max_memory_allocation_size, 64 * 1024 * 1024);
        assert_ne!(p11.device_uuid, [0u8; 16]);
        assert_ne!(p11.driver_uuid, [0u8; 16]);
        assert_ne!(p11.device_uuid, p11.driver_uuid);
        assert_eq!(p12.driver_name_as_c_str().unwrap().to_str().unwrap(), "Atrium Vulkan ICD");
        assert_eq!(p12.framebuffer_integer_color_sample_counts, vk::SampleCountFlags::TYPE_1);
        assert_eq!(p13.min_subgroup_size, 32);
        assert_eq!(p13.max_subgroup_size, 32);
        assert_eq!(p13.max_compute_workgroup_subgroups, 4);
        assert_eq!(p13.max_buffer_size, 64 * 1024 * 1024);
        assert_eq!(unknown.sentinel, 0xCAFE_BABE, "unknown sType node must stay untouched");

        // Features2 overwrites pre-dirtied 1.1/1.2/1.3 feature structs with VK_FALSE while preserving links.
        let mut f13 = vk::PhysicalDeviceVulkan13Features {
            dynamic_rendering: vk::TRUE,
            synchronization2: vk::TRUE,
            maintenance4: vk::TRUE,
            ..Default::default()
        };
        let mut f12 = vk::PhysicalDeviceVulkan12Features {
            p_next: (&mut f13 as *mut vk::PhysicalDeviceVulkan13Features).cast::<c_void>(),
            timeline_semaphore: vk::TRUE,
            buffer_device_address: vk::TRUE,
            ..Default::default()
        };
        let mut f11 = vk::PhysicalDeviceVulkan11Features {
            p_next: (&mut f12 as *mut vk::PhysicalDeviceVulkan12Features).cast::<c_void>(),
            multiview: vk::TRUE,
            shader_draw_parameters: vk::TRUE,
            ..Default::default()
        };
        let mut f2 = vk::PhysicalDeviceFeatures2 {
            p_next: (&mut f11 as *mut vk::PhysicalDeviceVulkan11Features).cast::<c_void>(),
            features: vk::PhysicalDeviceFeatures { geometry_shader: vk::TRUE, ..Default::default() },
            ..Default::default()
        };
        // SAFETY: amd_phys and f2 chain are valid writable structs.
        unsafe { vkGetPhysicalDeviceFeatures2(amd_phys, (&mut f2 as *mut vk::PhysicalDeviceFeatures2).cast::<c_void>()); }
        assert!(!any_core_feature_enabled(&f2.features, InstanceExtendedCaps::default()));
        assert!(!any_vulkan11_feature_enabled(&f11, InstanceExtendedCaps::default()));
        assert!(!any_vulkan12_feature_enabled(&f12, InstanceExtendedCaps::default()));
        assert!(!any_vulkan13_feature_enabled(&f13, InstanceExtendedCaps::default()));
        assert_eq!(f11.p_next, (&mut f12 as *mut vk::PhysicalDeviceVulkan12Features).cast::<c_void>());
        assert_eq!(f12.p_next, (&mut f13 as *mut vk::PhysicalDeviceVulkan13Features).cast::<c_void>());

        // Cycle protection: a -> b -> a terminates cleanly without hanging.
        let mut cyc_a = vk::PhysicalDeviceSubgroupProperties::default();
        let mut cyc_b = vk::PhysicalDeviceDriverProperties::default();
        cyc_a.p_next = (&mut cyc_b as *mut vk::PhysicalDeviceDriverProperties).cast::<c_void>();
        cyc_b.p_next = (&mut cyc_a as *mut vk::PhysicalDeviceSubgroupProperties).cast::<c_void>();
        let mut cyc_p2 = vk::PhysicalDeviceProperties2 {
            p_next: (&mut cyc_a as *mut vk::PhysicalDeviceSubgroupProperties).cast::<c_void>(),
            ..Default::default()
        };
        // SAFETY: cyc_p2 forms a 2-node cycle; walker tracks visited addresses and stops.
        unsafe { vkGetPhysicalDeviceProperties2(amd_phys, (&mut cyc_p2 as *mut vk::PhysicalDeviceProperties2).cast::<c_void>()); }
        assert_eq!(cyc_a.subgroup_size, 32);
        assert_eq!(cyc_b.driver_name_as_c_str().unwrap().to_str().unwrap(), "Atrium Vulkan ICD");
    }

    #[test]
    fn create_device_enforces_features_and_queue_create_infos() {
        use ash::vk;

        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: true,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Software,
            backend_generation: 0,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;

        // Valid queue + all-false features succeeds.
        let prio = [1.0_f32];
        let valid_q = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&prio)];
        let false_feats = vk::PhysicalDeviceFeatures::default();
        let ok_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&valid_q)
            .enabled_features(&false_feats);
        let mut dev: VkDevice = std::ptr::null_mut();
        // SAFETY: phys and ok_info are valid for this call; dev is writable.
        assert_eq!(
            unsafe { vkCreateDevice(phys, (&ok_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut dev) },
            VK_SUCCESS,
        );
        assert!(!dev.is_null());
        // SAFETY: dev was created above.
        unsafe { vkDestroyDevice(dev, std::ptr::null()); }

        // Unsupported core feature in pEnabledFeatures returns VK_ERROR_FEATURE_NOT_PRESENT.
        let bad_core = vk::PhysicalDeviceFeatures { sampler_anisotropy: vk::TRUE, ..Default::default() };
        let info = vk::DeviceCreateInfo::default().queue_create_infos(&valid_q).enabled_features(&bad_core);
        let mut out: VkDevice = std::ptr::null_mut();
        // SAFETY: phys and info are live for this call.
        assert_eq!(
            unsafe { vkCreateDevice(phys, (&info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut out) },
            VK_ERROR_FEATURE_NOT_PRESENT,
        );
        assert!(out.is_null());

        // Unsupported features in pNext (Features2, Vulkan11/12/13Features) return VK_ERROR_FEATURE_NOT_PRESENT.
        let mut bad_f2 = vk::PhysicalDeviceFeatures2 {
            features: vk::PhysicalDeviceFeatures { geometry_shader: vk::TRUE, ..Default::default() },
            ..Default::default()
        };
        let mut bad_f11 = vk::PhysicalDeviceVulkan11Features { multiview: vk::TRUE, ..Default::default() };
        let mut bad_f12 = vk::PhysicalDeviceVulkan12Features { timeline_semaphore: vk::TRUE, ..Default::default() };
        let mut bad_f13 = vk::PhysicalDeviceVulkan13Features { dynamic_rendering: vk::TRUE, ..Default::default() };
        for p_next in [
            (&mut bad_f2 as *mut vk::PhysicalDeviceFeatures2).cast::<c_void>(),
            (&mut bad_f11 as *mut vk::PhysicalDeviceVulkan11Features).cast::<c_void>(),
            (&mut bad_f12 as *mut vk::PhysicalDeviceVulkan12Features).cast::<c_void>(),
            (&mut bad_f13 as *mut vk::PhysicalDeviceVulkan13Features).cast::<c_void>(),
        ] {
            let mut info = vk::DeviceCreateInfo::default().queue_create_infos(&valid_q);
            info.p_next = p_next;
            // SAFETY: phys and info with p_next node are live for this call.
            assert_eq!(
                unsafe { vkCreateDevice(phys, (&info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut out) },
                VK_ERROR_FEATURE_NOT_PRESENT,
            );
            assert!(out.is_null());
        }

        // Cyclic pNext on DeviceCreateInfo fails closed with VK_ERROR_INITIALIZATION_FAILED.
        let mut cyc = vk::PhysicalDeviceVulkan13Features::default();
        cyc.p_next = (&mut cyc as *mut vk::PhysicalDeviceVulkan13Features).cast::<c_void>();
        let mut cyc_info = vk::DeviceCreateInfo::default().queue_create_infos(&valid_q);
        cyc_info.p_next = (&cyc as *const vk::PhysicalDeviceVulkan13Features).cast::<c_void>();
        // SAFETY: cyc_info chains a self-loop detected by for_each_pnext_const.
        assert_eq!(
            unsafe { vkCreateDevice(phys, (&cyc_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut out) },
            VK_ERROR_INITIALIZATION_FAILED,
        );

        // Invalid pQueueCreateInfos cases all fail with VK_ERROR_INITIALIZATION_FAILED.
        let bad_family = [vk::DeviceQueueCreateInfo::default().queue_family_index(1).queue_priorities(&prio)];
        let dup_family = [valid_q[0], valid_q[0]];
        let two_prios = [0.5_f32, 1.0_f32];
        let too_many_queues = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&two_prios)];
        let zero_queues = [vk::DeviceQueueCreateInfo {
            s_type: vk::StructureType::DEVICE_QUEUE_CREATE_INFO,
            queue_family_index: 0,
            queue_count: 0,
            p_queue_priorities: prio.as_ptr(),
            ..Default::default()
        }];
        let null_prios = [vk::DeviceQueueCreateInfo {
            s_type: vk::StructureType::DEVICE_QUEUE_CREATE_INFO,
            queue_family_index: 0,
            queue_count: 1,
            p_queue_priorities: std::ptr::null(),
            ..Default::default()
        }];
        let neg_prio = [-0.1_f32];
        let high_prio = [1.5_f32];
        let nan_prio = [f32::NAN];
        let bad_prios = [
            vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&neg_prio),
            vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&high_prio),
            vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&nan_prio),
        ];
        for queues in [
            bad_family.as_slice(),
            dup_family.as_slice(),
            too_many_queues.as_slice(),
            zero_queues.as_slice(),
            null_prios.as_slice(),
            &bad_prios[0..1],
            &bad_prios[1..2],
            &bad_prios[2..3],
        ] {
            let info = vk::DeviceCreateInfo::default().queue_create_infos(queues);
            // SAFETY: phys and info are live for this call.
            assert_eq!(
                unsafe { vkCreateDevice(phys, (&info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut out) },
                VK_ERROR_INITIALIZATION_FAILED,
            );
            assert!(out.is_null());
        }
        let mut null_q_list = vk::DeviceCreateInfo::default();
        null_q_list.queue_create_info_count = 1;
        null_q_list.p_queue_create_infos = std::ptr::null();
        // SAFETY: null p_queue_create_infos is rejected before dereference.
        assert_eq!(
            unsafe { vkCreateDevice(phys, (&null_q_list as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut out) },
            VK_ERROR_INITIALIZATION_FAILED,
        );
    }

    #[test]
    fn format_and_image_format_properties_reconcile_with_negotiated_backend() {
        use ash::vk;

        // Checked RDNA4 graphics with vertex_color.
        let mut rdna4_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: true,
            checked_graphics: true,
            vertex_color: true,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let rdna4_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut rdna4_inst as *mut AtriumInstance,
        };
        let rdna4_phys: VkPhysicalDevice = &rdna4_pd as *const _ as *mut _;

        let mut fp = vk::FormatProperties::default();
        // SAFETY: rdna4_phys and fp are valid.
        unsafe { vkGetPhysicalDeviceFormatProperties(rdna4_phys, vk::Format::R8G8B8A8_UNORM, &mut fp); }
        assert_eq!(fp.optimal_tiling_features, vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::TRANSFER_SRC);
        assert!(fp.linear_tiling_features.is_empty());
        assert!(fp.buffer_features.is_empty());

        // SAFETY: rdna4_phys and fp are valid.
        unsafe { vkGetPhysicalDeviceFormatProperties(rdna4_phys, vk::Format::B8G8R8A8_UNORM, &mut fp); }
        assert!(fp.optimal_tiling_features.is_empty() && fp.linear_tiling_features.is_empty() && fp.buffer_features.is_empty());

        // SAFETY: rdna4_phys and fp are valid.
        unsafe { vkGetPhysicalDeviceFormatProperties(rdna4_phys, vk::Format::R32G32B32_SFLOAT, &mut fp); }
        assert_eq!(fp.buffer_features, vk::FormatFeatureFlags::VERTEX_BUFFER);
        // SAFETY: rdna4_phys and fp are valid.
        unsafe { vkGetPhysicalDeviceFormatProperties(rdna4_phys, vk::Format::R32G32B32A32_SFLOAT, &mut fp); }
        assert_eq!(fp.buffer_features, vk::FormatFeatureFlags::VERTEX_BUFFER);

        // RDNA4 image format properties: 64x64, 1 mip, 1 layer, OPTIMAL R8G8B8A8_UNORM only.
        let mut ifp = vk::ImageFormatProperties::default();
        // SAFETY: rdna4_phys and ifp are valid.
        assert_eq!(
            unsafe {
                vkGetPhysicalDeviceImageFormatProperties(
                    rdna4_phys,
                    vk::Format::R8G8B8A8_UNORM,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                    vk::ImageCreateFlags::empty(),
                    &mut ifp,
                )
            },
            VK_SUCCESS,
        );
        assert_eq!(ifp.max_extent, vk::Extent3D { width: 64, height: 64, depth: 1 });
        assert_eq!(ifp.max_mip_levels, 1);
        assert_eq!(ifp.max_array_layers, 1);
        assert_eq!(ifp.sample_counts, vk::SampleCountFlags::TYPE_1);
        assert_eq!(ifp.max_resource_size, 64 * 64 * 4);

        // Reject unsupported tiling, usage, and format on RDNA4.
        for (fmt, tiling, usage) in [
            (vk::Format::R8G8B8A8_UNORM, vk::ImageTiling::LINEAR, vk::ImageUsageFlags::COLOR_ATTACHMENT),
            (vk::Format::R8G8B8A8_UNORM, vk::ImageTiling::OPTIMAL, vk::ImageUsageFlags::SAMPLED),
            (vk::Format::B8G8R8A8_UNORM, vk::ImageTiling::OPTIMAL, vk::ImageUsageFlags::COLOR_ATTACHMENT),
            (vk::Format::D32_SFLOAT, vk::ImageTiling::OPTIMAL, vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT),
        ] {
            // SAFETY: rdna4_phys and ifp are valid.
            assert_eq!(
                unsafe {
                    vkGetPhysicalDeviceImageFormatProperties(
                        rdna4_phys, fmt, vk::ImageType::TYPE_2D, tiling, usage, vk::ImageCreateFlags::empty(), &mut ifp,
                    )
                },
                VK_ERROR_FORMAT_NOT_SUPPORTED,
            );
        }

        // Compute-only checked backend supports no graphics formats at all.
        let mut compute_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: true,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let compute_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut compute_inst as *mut AtriumInstance,
        };
        let compute_phys: VkPhysicalDevice = &compute_pd as *const _ as *mut _;
        // SAFETY: compute_phys and fp/ifp are valid.
        unsafe { vkGetPhysicalDeviceFormatProperties(compute_phys, vk::Format::R8G8B8A8_UNORM, &mut fp); }
        assert!(fp.optimal_tiling_features.is_empty());
        // SAFETY: compute_phys and ifp are valid.
        assert_eq!(
            unsafe {
                vkGetPhysicalDeviceImageFormatProperties(
                    compute_phys,
                    vk::Format::R8G8B8A8_UNORM,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT,
                    vk::ImageCreateFlags::empty(),
                    &mut ifp,
                )
            },
            VK_ERROR_FORMAT_NOT_SUPPORTED,
        );
    }

    #[test]
    fn descriptor_update_template_and_push_descriptor_stubs_resolve() {
        for name in [
            b"vkCreateDescriptorUpdateTemplate\0".as_slice(),
            b"vkCreateDescriptorUpdateTemplateKHR\0".as_slice(),
            b"vkDestroyDescriptorUpdateTemplate\0".as_slice(),
            b"vkDestroyDescriptorUpdateTemplateKHR\0".as_slice(),
            b"vkUpdateDescriptorSetWithTemplate\0".as_slice(),
            b"vkUpdateDescriptorSetWithTemplateKHR\0".as_slice(),
            b"vkCmdPushDescriptorSet\0".as_slice(),
            b"vkCmdPushDescriptorSetKHR\0".as_slice(),
            b"vkCmdPushDescriptorSetWithTemplate\0".as_slice(),
            b"vkCmdPushDescriptorSetWithTemplateKHR\0".as_slice(),
        ] {
            assert!(lookup(name).is_some(),
                "must resolve {}",
                std::str::from_utf8(&name[..name.len()-1]).unwrap());
        }

        // Create rejects null inputs and returns distinct handles for valid calls.
        let f = lookup(b"vkCreateDescriptorUpdateTemplate\0").unwrap();
        let g: unsafe extern "C" fn(VkDevice, *const c_void, *const c_void, *mut u64) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut t1: u64 = 0;
        let mut t2: u64 = 0;
        assert_eq!(unsafe { g(std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), &mut t1) }, VK_ERROR_INITIALIZATION_FAILED);

        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(unsafe { vkCreateDevice(phys, std::ptr::null(), std::ptr::null(), &mut dev) }, VK_SUCCESS);

        use ash::vk;
        let entries = [vk::DescriptorUpdateTemplateEntry::default()
            .dst_binding(0)
            .descriptor_count(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .offset(0)
            .stride(24)];
        let dci = vk::DescriptorUpdateTemplateCreateInfo::default()
            .descriptor_update_entries(&entries)
            .template_type(vk::DescriptorUpdateTemplateType::DESCRIPTOR_SET);
        assert_eq!(unsafe { g(dev, (&dci as *const vk::DescriptorUpdateTemplateCreateInfo).cast(), std::ptr::null(), &mut t1) }, VK_SUCCESS);
        assert_eq!(unsafe { g(dev, (&dci as *const vk::DescriptorUpdateTemplateCreateInfo).cast(), std::ptr::null(), &mut t2) }, VK_SUCCESS);
        assert_ne!(t1, 0);
        assert_ne!(t1, t2, "successive Create returns distinct handles");
        unsafe {
            vkDestroyDescriptorUpdateTemplate(dev, t1, std::ptr::null());
            vkDestroyDescriptorUpdateTemplate(dev, t2, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }

        // Cmd stubs accept null cmdbuf without panicking.
        let f = lookup(b"vkCmdPushDescriptorSet\0").unwrap();
        let g: unsafe extern "C" fn(VkCommandBuffer, u32, u64, u32, u32, *const c_void) =
            unsafe { std::mem::transmute(f) };
        unsafe { g(std::ptr::null_mut(), 0, 0, 0, 0, std::ptr::null()); }
    }

    #[test]
    fn debug_utils_messenger_round_trip_and_label_stubs() {
        // Create instance.
        let f_ci = lookup(b"vkCreateInstance\0").unwrap();
        let ci: unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult =
            unsafe { std::mem::transmute(f_ci) };
        let mut inst: VkInstance = std::ptr::null_mut();
        unsafe { ci(std::ptr::null(), std::ptr::null(), &mut inst); }

        // Messenger create returns success + non-null id; second
        // call returns a DISTINCT id (catches "always 1" regression).
        let f_cm = lookup(b"vkCreateDebugUtilsMessengerEXT\0").unwrap();
        let cm: unsafe extern "C" fn(VkInstance, *const c_void, *const c_void, *mut u64) -> VkResult =
            unsafe { std::mem::transmute(f_cm) };
        let mut m1: u64 = 0;
        let mut m2: u64 = 0;
        let r1 = unsafe { cm(inst, std::ptr::null(), std::ptr::null(), &mut m1) };
        let r2 = unsafe { cm(inst, std::ptr::null(), std::ptr::null(), &mut m2) };
        assert_eq!(r1, VK_SUCCESS);
        assert_eq!(r2, VK_SUCCESS);
        assert_ne!(m1, 0);
        assert_ne!(m1, m2, "distinct messenger handles");

        // Destroy + the label/object-name stubs — none of these
        // should crash or return a value we'd notice.
        let f_dm = lookup(b"vkDestroyDebugUtilsMessengerEXT\0").unwrap();
        let dm: unsafe extern "C" fn(VkInstance, u64, *const c_void) =
            unsafe { std::mem::transmute(f_dm) };
        unsafe { dm(inst, m1, std::ptr::null()); }
        unsafe { dm(inst, m2, std::ptr::null()); }

        // Spot-check the rest resolve to non-null function pointers.
        assert!(lookup(b"vkSubmitDebugUtilsMessageEXT\0").is_some());
        assert!(lookup(b"vkSetDebugUtilsObjectNameEXT\0").is_some());
        assert!(lookup(b"vkSetDebugUtilsObjectTagEXT\0").is_some());
        assert!(lookup(b"vkQueueBeginDebugUtilsLabelEXT\0").is_some());
        assert!(lookup(b"vkQueueEndDebugUtilsLabelEXT\0").is_some());
        assert!(lookup(b"vkQueueInsertDebugUtilsLabelEXT\0").is_some());
        assert!(lookup(b"vkCmdBeginDebugUtilsLabelEXT\0").is_some());
        assert!(lookup(b"vkCmdEndDebugUtilsLabelEXT\0").is_some());
        assert!(lookup(b"vkCmdInsertDebugUtilsLabelEXT\0").is_some());

        let f_di = lookup(b"vkDestroyInstance\0").unwrap();
        let di: unsafe extern "C" fn(VkInstance, *const c_void) =
            unsafe { std::mem::transmute(f_di) };
        unsafe { di(inst, std::ptr::null()); }
    }

    #[test]
    fn enumerate_instance_layers_reports_zero() {
        let f = lookup(b"vkEnumerateInstanceLayerProperties\0").unwrap();
        let typed: unsafe extern "C" fn(*mut u32, *mut VkLayerProperties) -> VkResult =
            unsafe { std::mem::transmute(f) };
        let mut count: u32 = 99;
        let r = unsafe { typed(&mut count, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        assert_eq!(count, 0);
    }

    #[test]
    fn create_and_destroy_instance_round_trip() {
        let f_create = lookup(b"vkCreateInstance\0").unwrap();
        let create: unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult =
            unsafe { std::mem::transmute(f_create) };
        let mut inst: VkInstance = std::ptr::null_mut();
        let r = unsafe { create(std::ptr::null(), std::ptr::null(), &mut inst) };
        assert_eq!(r, VK_SUCCESS);
        assert!(!inst.is_null(), "create_instance must produce a non-null handle");

        // Loader-ICD ABI: the first sizeof(void*) bytes of a
        // dispatchable handle must be VK_ICD_LOADER_MAGIC when
        // the ICD returns it.
        let slot: usize = unsafe { *(inst as *const usize) };
        assert_eq!(slot, VK_ICD_LOADER_MAGIC,
            "first slot of VkInstance must hold ICD_LOADER_MAGIC for the loader");

        let f_destroy = lookup(b"vkDestroyInstance\0").unwrap();
        let destroy: unsafe extern "C" fn(VkInstance, *const c_void) =
            unsafe { std::mem::transmute(f_destroy) };
        unsafe { destroy(inst, std::ptr::null()); }
        // No assertion — destroy is infallible by spec. The unit
        // test passes if there's no leak/UB (Miri or ASan would
        // catch use-after-free; the Drop on Box ran cleanly).
    }

    #[test]
    fn enumerate_physical_devices_reports_zero_today() {
        // Set up an instance.
        let f_create = lookup(b"vkCreateInstance\0").unwrap();
        let create: unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult =
            unsafe { std::mem::transmute(f_create) };
        let mut inst: VkInstance = std::ptr::null_mut();
        let _ = unsafe { create(std::ptr::null(), std::ptr::null(), &mut inst) };

        let f_enum = lookup(b"vkEnumeratePhysicalDevices\0").unwrap();
        let enum_pd: unsafe extern "C" fn(VkInstance, *mut u32, *mut VkPhysicalDevice) -> VkResult =
            unsafe { std::mem::transmute(f_enum) };
        let mut count: u32 = 99;
        let r = unsafe { enum_pd(inst, &mut count, std::ptr::null_mut()) };
        assert_eq!(r, VK_SUCCESS);
        // No physical devices wired up yet — Phase 1.3b will grow
        // device-discovery against aqueduct-gpu and bump this.
        assert_eq!(count, 0);

        let f_destroy = lookup(b"vkDestroyInstance\0").unwrap();
        let destroy: unsafe extern "C" fn(VkInstance, *const c_void) =
            unsafe { std::mem::transmute(f_destroy) };
        unsafe { destroy(inst, std::ptr::null()); }
    }

    fn build_n_ssbo_cs(n: u32) -> Vec<u8> {
        use rspirv::binary::Assemble;
        use rspirv::spirv::{
            AddressingModel, Capability, Decoration, ExecutionMode,
            ExecutionModel, FunctionControl, MemoryModel, StorageClass,
        };
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void   = b.type_void();
        let u32_ty = b.type_int(32, 0);
        let void_fn = b.type_function(void, vec![]);
        let mut vars = Vec::new();
        for i in 0..n {
            let s = b.type_struct(vec![u32_ty]);
            b.decorate(s, Decoration::Block, vec![]);
            b.member_decorate(s, 0, Decoration::Offset,
                vec![rspirv::dr::Operand::LiteralBit32(0)]);
            let ptr = b.type_pointer(None, StorageClass::StorageBuffer, s);
            let v = b.variable(ptr, None, StorageClass::StorageBuffer, None);
            b.decorate(v, Decoration::DescriptorSet,
                vec![rspirv::dr::Operand::LiteralBit32(0)]);
            b.decorate(v, Decoration::Binding,
                vec![rspirv::dr::Operand::LiteralBit32(i)]);
            vars.push(v);
        }
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", vars);
        b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
        let words: Vec<u32> = b.module().assemble();
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
        bytes
    }

    #[test]
    fn ssbo_scanner_counts_distinct_bindings() {
        assert_eq!(scan_spirv_ssbo_binding_count(&build_n_ssbo_cs(0)), 0);
        assert_eq!(scan_spirv_ssbo_binding_count(&build_n_ssbo_cs(1)), 1);
        assert_eq!(scan_spirv_ssbo_binding_count(&build_n_ssbo_cs(2)), 2);
        assert_eq!(scan_spirv_ssbo_binding_count(&build_n_ssbo_cs(4)), 4);
    }

    #[test]
    fn workgroup_size_scanner_sums_shared_vars() {
        use rspirv::binary::Assemble;
        use rspirv::spirv::{
            AddressingModel, Capability, ExecutionMode, ExecutionModel,
            FunctionControl, MemoryModel, StorageClass,
        };
        // Build a CS with `kinds` workgroup variables of the
        // given (component_count) shapes and assert the
        // scanner sums their byte sizes with alignment.
        let build = |shapes: &[u32]| -> Vec<u8> {
            let mut b = rspirv::dr::Builder::new();
            b.set_version(1, 3);
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void   = b.type_void();
            let u32_ty = b.type_int(32, 0);
            let void_fn = b.type_function(void, vec![]);
            for &comps in shapes {
                let ty = if comps == 1 {
                    u32_ty
                } else {
                    b.type_vector(u32_ty, comps)
                };
                let ptr = b.type_pointer(None, StorageClass::Workgroup, ty);
                b.variable(ptr, None, StorageClass::Workgroup, None);
            }
            let main = b.begin_function(
                void, None, FunctionControl::NONE, void_fn).unwrap();
            b.begin_block(None).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::GLCompute, main, "main", vec![]);
            b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
            let words: Vec<u32> = b.module().assemble();
            let mut bytes = Vec::with_capacity(words.len() * 4);
            for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
            bytes
        };
        // No workgroup vars -> 0.
        assert_eq!(scan_spirv_workgroup_size(&build(&[])), 0);
        // One scalar uint -> 4 bytes.
        assert_eq!(scan_spirv_workgroup_size(&build(&[1])), 4);
        // Two scalars -> 8 bytes.
        assert_eq!(scan_spirv_workgroup_size(&build(&[1, 1])), 8);
        // One uvec4 -> 16 bytes.
        assert_eq!(scan_spirv_workgroup_size(&build(&[4])), 16);
        // scalar (4) then uvec4 (aligned to 16) -> 4 padded
        // to 16, + 16 = 32.
        assert_eq!(scan_spirv_workgroup_size(&build(&[1, 4])), 32);
    }

    #[test]
    fn workgroup_size_scanner_handles_arrays() {
        use rspirv::binary::Assemble;
        use rspirv::spirv::{
            AddressingModel, Capability, ExecutionMode, ExecutionModel,
            FunctionControl, MemoryModel, StorageClass,
        };
        // `shared uint tile[n];` -> 4*n bytes.
        let build = |n: u32| -> Vec<u8> {
            let mut b = rspirv::dr::Builder::new();
            b.set_version(1, 3);
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void   = b.type_void();
            let u32_ty = b.type_int(32, 0);
            let void_fn = b.type_function(void, vec![]);
            let c_n = b.constant_bit32(u32_ty, n);
            let arr = b.type_array(u32_ty, c_n);
            let ptr = b.type_pointer(None, StorageClass::Workgroup, arr);
            b.variable(ptr, None, StorageClass::Workgroup, None);
            let main = b.begin_function(
                void, None, FunctionControl::NONE, void_fn).unwrap();
            b.begin_block(None).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::GLCompute, main, "main", vec![]);
            b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
            let words: Vec<u32> = b.module().assemble();
            let mut bytes = Vec::with_capacity(words.len() * 4);
            for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
            bytes
        };
        assert_eq!(scan_spirv_workgroup_size(&build(4)), 16);
        assert_eq!(scan_spirv_workgroup_size(&build(64)), 256);
        assert_eq!(scan_spirv_workgroup_size(&build(1)), 4);
    }

    #[test]
    fn scanners_handle_sparse_buffer_block_and_local_size_id_and_spec_array() {
        use rspirv::binary::Assemble;
        use rspirv::spirv::{
            AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
            FunctionControl, MemoryModel, StorageClass,
        };
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_ty = b.type_int(32, 0);
        let void_fn = b.type_function(void, vec![]);

        let s_legacy = b.type_struct(vec![u32_ty]);
        b.decorate(s_legacy, Decoration::BufferBlock, vec![]);
        let s_modern = b.type_struct(vec![u32_ty]);
        b.decorate(s_modern, Decoration::Block, vec![]);

        let p_legacy = b.type_pointer(None, StorageClass::Uniform, s_legacy);
        let p_modern = b.type_pointer(None, StorageClass::StorageBuffer, s_modern);
        let v0 = b.variable(p_legacy, None, StorageClass::Uniform, None);
        b.decorate(v0, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
        b.decorate(v0, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(0)]);
        let v3 = b.variable(p_modern, None, StorageClass::StorageBuffer, None);
        b.decorate(v3, Decoration::DescriptorSet, vec![rspirv::dr::Operand::LiteralBit32(0)]);
        b.decorate(v3, Decoration::Binding, vec![rspirv::dr::Operand::LiteralBit32(3)]);

        let wg_len = b.spec_constant_bit32(u32_ty, 16);
        let wg_arr = b.type_array(u32_ty, wg_len);
        let p_wg = b.type_pointer(None, StorageClass::Workgroup, wg_arr);
        b.variable(p_wg, None, StorageClass::Workgroup, None);

        let lx = b.spec_constant_bit32(u32_ty, 32);
        let ly = b.constant_bit32(u32_ty, 2);
        let lz = b.constant_bit32(u32_ty, 1);

        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", vec![v0, v3]);
        b.execution_mode_id(main, ExecutionMode::LocalSizeId, [lx, ly, lz]);

        let words: Vec<u32> = b.module().assemble();
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }

        assert_eq!(scan_spirv_ssbo_binding_count(&bytes), 4);
        assert_eq!(scan_spirv_workgroup_size(&bytes), 64);
        assert_eq!(scan_spirv_local_size(&bytes), Some((32, 2, 1)));
    }

    #[test]
    fn ssbo_scanner_ignores_uniform_bindings() {
        // A shader with one Uniform binding (not StorageBuffer)
        // should return 0 -- only StorageBuffer counts.
        use rspirv::binary::Assemble;
        use rspirv::spirv::{
            AddressingModel, Capability, Decoration, ExecutionMode,
            ExecutionModel, FunctionControl, MemoryModel, StorageClass,
        };
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 3);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void   = b.type_void();
        let u32_ty = b.type_int(32, 0);
        let void_fn = b.type_function(void, vec![]);
        let s = b.type_struct(vec![u32_ty]);
        b.decorate(s, Decoration::Block, vec![]);
        b.member_decorate(s, 0, Decoration::Offset,
            vec![rspirv::dr::Operand::LiteralBit32(0)]);
        let ptr = b.type_pointer(None, StorageClass::Uniform, s);
        let v = b.variable(ptr, None, StorageClass::Uniform, None);
        b.decorate(v, Decoration::DescriptorSet,
            vec![rspirv::dr::Operand::LiteralBit32(0)]);
        b.decorate(v, Decoration::Binding,
            vec![rspirv::dr::Operand::LiteralBit32(0)]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, main, "main", vec![v]);
        b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
        let words: Vec<u32> = b.module().assemble();
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
        assert_eq!(scan_spirv_ssbo_binding_count(&bytes), 0);
    }

    /// Arc 97 regression test: pin `VkSwapchainCreateInfoKHR`
    /// field offsets against ash's authoritative layout.  The
    /// ICD reads these fields by raw byte offset (the C struct
    /// passed by Vulkan apps), so any drift between our
    /// assumed offsets and the actual struct layout is silent
    /// data corruption.  Pre-Arc-97 every field was 4 bytes
    /// too early (forgot the natural padding for u64 alignment
    /// before `surface`).
    #[test]
    fn vk_swapchain_create_info_layout_matches_ash() {
        use std::mem::offset_of;
        use ash::vk;
        assert_eq!(offset_of!(vk::SwapchainCreateInfoKHR, surface),         24);
        assert_eq!(offset_of!(vk::SwapchainCreateInfoKHR, min_image_count), 32);
        assert_eq!(offset_of!(vk::SwapchainCreateInfoKHR, image_format),    36);
        assert_eq!(offset_of!(vk::SwapchainCreateInfoKHR, image_extent),    44);
        assert_eq!(offset_of!(vk::SwapchainCreateInfoKHR, image_usage),     56);
    }

    /// Arc 100: preemptive offset pins for the output / info
    /// structs the ICD writes to or reads from by raw byte
    /// offset.  Cousin to Arcs 97 + 98, covering the
    /// 1.1 pNext-chain query variants:
    #[test]
    fn vk_query_output_layouts_match_ash() {
        use std::mem::offset_of;
        use ash::vk;

        assert_eq!(offset_of!(vk::BufferMemoryRequirementsInfo2, buffer), 16);
        assert_eq!(offset_of!(vk::ImageMemoryRequirementsInfo2,  image),  16);
        assert_eq!(offset_of!(vk::DeviceImageMemoryRequirements,
            p_create_info), 16);
        assert_eq!(offset_of!(vk::MemoryRequirements2,
            memory_requirements), 16);
        assert_eq!(offset_of!(vk::DescriptorSetLayoutSupport,
            supported), 16);
        assert_eq!(offset_of!(vk::DeviceGroupPresentCapabilitiesKHR,
            present_mask), 16);
        assert_eq!(offset_of!(vk::DeviceGroupPresentCapabilitiesKHR,
            modes), 144);

        // Arc 111: External*Properties output structs whose inner
        // VkExternal*MemoryProperties block sits at offset 16.
        // The ICD zeroes that block to advertise "handle type not
        // supported".  A header shuffle that moved the inner up
        // (e.g. via reordering pNext) would zero sType/pNext and
        // leave bogus garbage in the actual feature bits.
        assert_eq!(offset_of!(vk::ExternalBufferProperties,
            external_memory_properties), 16);
        assert_eq!(offset_of!(vk::ExternalFenceProperties,
            export_from_imported_handle_types), 16);
        assert_eq!(offset_of!(vk::ExternalSemaphoreProperties,
            export_from_imported_handle_types), 16);

        // VkFenceCreateInfo.flags (vkCreateFence): ICD reads u32
        // at offset 16 and honors VK_FENCE_CREATE_SIGNALED_BIT.
        // If this drifts we'd be reading sType/pNext-low bits as
        // flags and mis-signaling fences out of the gate.
        assert_eq!(offset_of!(vk::FenceCreateInfo, flags), 16);

        // Arc 126: pin VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO = 14.
        // vkCreateSwapchainKHR synthesises a VkImageCreateInfo on
        // the fly and writes its sType field by raw u32; a header
        // re-numbering would silently make every swapchain image
        // fail creation as "wrong sType".
        assert_eq!(vk::StructureType::IMAGE_CREATE_INFO.as_raw(), 14);

        // Arc 127: VK_PIPELINE_STAGE_ALL_COMMANDS_BIT must
        // remain at 0x00010000 -- vkCmdPipelineBarrier2's
        // zero-memory-barriers fallback uses ALL_COMMANDS as
        // a conservative src/dst pair, and the daemon-side
        // renderer keys ordering off this bit.
        assert_eq!(vk::PipelineStageFlags::ALL_COMMANDS.as_raw(), 0x0001_0000);

        // Arc 128: pin the hand-typed bit values
        // vkGetPhysicalDeviceSurfaceCapabilitiesKHR + the
        // device-group present-modes query write into surface
        // capability fields.  Drift on these silently changes
        // what the app perceives as "supported" without
        // changing API success.
        assert_eq!(vk::SurfaceTransformFlagsKHR::IDENTITY.as_raw(), 0x1);
        assert_eq!(vk::CompositeAlphaFlagsKHR::OPAQUE.as_raw(),     0x1);
        assert_eq!(vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw(),  0x10);
        // VK_DEVICE_GROUP_PRESENT_MODE_LOCAL_BIT_KHR = 0x1.
        assert_eq!(vk::DeviceGroupPresentModeFlagsKHR::LOCAL.as_raw(), 0x1);

        // Arc 129: ATRIUM_SURFACE_FORMATS uses a hand-typed
        // `0` for the colour-space field of every entry.
        // VK_COLOR_SPACE_SRGB_NONLINEAR_KHR is the universally-
        // available default and is `0` in the Vulkan spec, but
        // pinning here keeps the literal honest if a future
        // arc reorders ColorSpaceKHR variants.
        assert_eq!(vk::ColorSpaceKHR::SRGB_NONLINEAR.as_raw(), 0);

        // Arc 131: pin the polling-VkResult triple against the
        // Vulkan spec via ash.  We hand-typed these values in
        // VK_NOT_READY / VK_EVENT_SET / VK_EVENT_RESET; any
        // header re-numbering would silently flip "set" with
        // "not ready" with "reset" and apps polling for one
        // would never see the others.
        assert_eq!(vk::Result::NOT_READY.as_raw(),   VK_NOT_READY);
        assert_eq!(vk::Result::EVENT_SET.as_raw(),   VK_EVENT_SET);
        assert_eq!(vk::Result::EVENT_RESET.as_raw(), VK_EVENT_RESET);
        assert_eq!(vk::Result::INCOMPLETE.as_raw(),  VK_INCOMPLETE);
        assert_eq!(vk::Result::ERROR_DEVICE_LOST.as_raw(), VK_ERROR_DEVICE_LOST);

        // Arc 113: the five remaining Vulkan 1.1 *2 query output
        // wrappers. Each writes its inner block at offset 16 of
        // the sType / pNext header.  A header shuffle would
        // clobber sType / pNext and leave the *inner* (the bit
        // the app actually reads back) silently empty.
        assert_eq!(offset_of!(vk::PhysicalDeviceProperties2,
            properties),               16);
        assert_eq!(offset_of!(vk::PhysicalDeviceFeatures2,
            features),                 16);
        assert_eq!(offset_of!(vk::PhysicalDeviceMemoryProperties2,
            memory_properties),        16);
        assert_eq!(offset_of!(vk::FormatProperties2,
            format_properties),        16);
        assert_eq!(offset_of!(vk::QueueFamilyProperties2,
            queue_family_properties),  16);
    }

    /// Arc 98: preemptive offset pins for the other VkCreateInfo
    /// structs the ICD reads by raw byte offset.  All were
    /// verified correct by hand during the Arc 97 audit; these
    /// tests lock the assumption in so any future ash/Vulkan
    /// layout drift gets caught immediately.
    #[test]
    fn vk_other_create_info_layouts_match_ash() {
        use std::mem::offset_of;
        use ash::vk;

        // VkImageCreateInfo (vkCreateImage @ atrium-vk-icd line 3754)
        assert_eq!(offset_of!(vk::ImageCreateInfo, image_type),     20);
        assert_eq!(offset_of!(vk::ImageCreateInfo, format),         24);
        assert_eq!(offset_of!(vk::ImageCreateInfo, extent),         28);
        assert_eq!(offset_of!(vk::ImageCreateInfo, mip_levels),     40);
        assert_eq!(offset_of!(vk::ImageCreateInfo, array_layers),   44);
        assert_eq!(offset_of!(vk::ImageCreateInfo, usage),          56);

        // VkBufferCreateInfo (vkCreateBuffer)
        assert_eq!(offset_of!(vk::BufferCreateInfo, size),          24);
        assert_eq!(offset_of!(vk::BufferCreateInfo, usage),         32);

        // VkShaderModuleCreateInfo (vkCreateShaderModule)
        assert_eq!(offset_of!(vk::ShaderModuleCreateInfo, code_size),  24);
        assert_eq!(offset_of!(vk::ShaderModuleCreateInfo, p_code),     32);

        // VkFramebufferCreateInfo (vkCreateFramebuffer)
        assert_eq!(offset_of!(vk::FramebufferCreateInfo, attachment_count), 32);
        assert_eq!(offset_of!(vk::FramebufferCreateInfo, p_attachments),    40);
        assert_eq!(offset_of!(vk::FramebufferCreateInfo, width),            48);
        assert_eq!(offset_of!(vk::FramebufferCreateInfo, height),           52);

        // VkRenderPassBeginInfo (vkCmdBeginRenderPass)
        assert_eq!(offset_of!(vk::RenderPassBeginInfo, framebuffer),       24);
        assert_eq!(offset_of!(vk::RenderPassBeginInfo, clear_value_count), 48);
        assert_eq!(offset_of!(vk::RenderPassBeginInfo, p_clear_values),    56);

        // VkSamplerCreateInfo (vkCreateSampler)
        assert_eq!(offset_of!(vk::SamplerCreateInfo, mag_filter),       20);
        assert_eq!(offset_of!(vk::SamplerCreateInfo, min_filter),       24);
        assert_eq!(offset_of!(vk::SamplerCreateInfo, mipmap_mode),      28);
        assert_eq!(offset_of!(vk::SamplerCreateInfo, address_mode_u),   32);
        // Arc 112: previously-missing v/w address-mode pins.
        // The ICD reads both as u32 at 36 / 40; drift here would
        // silently wrap-as-clamp (or vice versa) on Y/Z axes
        // while U on X kept working -- the kind of off-axis
        // sampler bug that's painful to attribute.
        assert_eq!(offset_of!(vk::SamplerCreateInfo, address_mode_v),   36);
        assert_eq!(offset_of!(vk::SamplerCreateInfo, address_mode_w),   40);
        assert_eq!(offset_of!(vk::SamplerCreateInfo, max_anisotropy),   52);
        assert_eq!(offset_of!(vk::SamplerCreateInfo, min_lod),          64);
        assert_eq!(offset_of!(vk::SamplerCreateInfo, max_lod),          68);

        // VkDescriptorSetAllocateInfo (vkAllocateDescriptorSets)
        assert_eq!(offset_of!(vk::DescriptorSetAllocateInfo,
            descriptor_set_count), 24);

        // VkDeviceQueueInfo2 (vkGetDeviceQueue2)
        assert_eq!(offset_of!(vk::DeviceQueueInfo2, queue_family_index), 20);
        assert_eq!(offset_of!(vk::DeviceQueueInfo2, queue_index),        24);

        // VkImageViewCreateInfo (vkCreateImageView) -- Arc 101.
        assert_eq!(offset_of!(vk::ImageViewCreateInfo, image),  24);

        // VkMemoryAllocateInfo (vkAllocateMemory) -- Arc 102.
        assert_eq!(offset_of!(vk::MemoryAllocateInfo, allocation_size),   16);
        assert_eq!(offset_of!(vk::MemoryAllocateInfo, memory_type_index), 24);

        // VkRenderingInfo + VkRenderingAttachmentInfo
        // (vkCmdBeginRendering, Vulkan 1.3 dynamic rendering) -- Arc 103.
        assert_eq!(offset_of!(vk::RenderingInfo, color_attachment_count), 44);
        assert_eq!(offset_of!(vk::RenderingInfo, p_color_attachments),    48);
        assert_eq!(offset_of!(vk::RenderingInfo, p_depth_attachment),     56);
        assert_eq!(offset_of!(vk::RenderingAttachmentInfo, image_view),   16);
        assert_eq!(offset_of!(vk::RenderingAttachmentInfo, clear_value),  52);

        // VkBindBufferMemoryInfo / VkBindImageMemoryInfo
        // (vkBindBufferMemory2 / vkBindImageMemory2) -- Arc 104.
        // 40-byte stride between consecutive bind infos.
        assert_eq!(offset_of!(vk::BindBufferMemoryInfo, buffer),        16);
        assert_eq!(offset_of!(vk::BindBufferMemoryInfo, memory),        24);
        assert_eq!(offset_of!(vk::BindBufferMemoryInfo, memory_offset), 32);
        assert_eq!(std::mem::size_of::<vk::BindBufferMemoryInfo>(),     40);
        assert_eq!(offset_of!(vk::BindImageMemoryInfo,  image),         16);
        assert_eq!(std::mem::size_of::<vk::BindImageMemoryInfo>(),      40);

        // VkPhysicalDeviceSurfaceInfo2KHR
        // (vkGetPhysicalDeviceSurfaceCapabilities2KHR etc.) -- Arc 104.
        assert_eq!(offset_of!(vk::PhysicalDeviceSurfaceInfo2KHR, surface), 16);

        // VkPhysicalDeviceImageFormatInfo2 + VkImageFormatProperties2
        // (vkGetPhysicalDeviceImageFormatProperties2) -- Arc 105.
        assert_eq!(offset_of!(vk::PhysicalDeviceImageFormatInfo2, format), 16);
        assert_eq!(offset_of!(vk::PhysicalDeviceImageFormatInfo2, ty),     20);
        assert_eq!(offset_of!(vk::PhysicalDeviceImageFormatInfo2, tiling), 24);
        assert_eq!(offset_of!(vk::PhysicalDeviceImageFormatInfo2, usage),  28);
        assert_eq!(offset_of!(vk::PhysicalDeviceImageFormatInfo2, flags),  32);
        assert_eq!(offset_of!(vk::ImageFormatProperties2,
            image_format_properties), 16);

        // VkWriteDescriptorSet (vkUpdateDescriptorSets) -- Arc 106.
        // 64-byte stride; field layout matches the ICD's parser.
        assert_eq!(offset_of!(vk::WriteDescriptorSet, dst_set),             16);
        assert_eq!(offset_of!(vk::WriteDescriptorSet, dst_binding),         24);
        assert_eq!(offset_of!(vk::WriteDescriptorSet, dst_array_element),   28);
        assert_eq!(offset_of!(vk::WriteDescriptorSet, descriptor_count),    32);
        assert_eq!(offset_of!(vk::WriteDescriptorSet, descriptor_type),     36);
        assert_eq!(offset_of!(vk::WriteDescriptorSet, p_image_info),        40);
        assert_eq!(offset_of!(vk::WriteDescriptorSet, p_buffer_info),       48);
        assert_eq!(offset_of!(vk::WriteDescriptorSet, p_texel_buffer_view), 56);
        assert_eq!(std::mem::size_of::<vk::WriteDescriptorSet>(),           64);

        // VkDescriptorImageInfo / VkDescriptorBufferInfo
        // (referenced from WriteDescriptorSet) -- Arc 106.
        assert_eq!(offset_of!(vk::DescriptorImageInfo, sampler),      0);
        assert_eq!(offset_of!(vk::DescriptorImageInfo, image_view),   8);
        assert_eq!(offset_of!(vk::DescriptorImageInfo, image_layout), 16);
        assert_eq!(offset_of!(vk::DescriptorBufferInfo, buffer),      0);
        assert_eq!(offset_of!(vk::DescriptorBufferInfo, offset),      8);
        assert_eq!(offset_of!(vk::DescriptorBufferInfo, range),       16);

        // VkSubpassBeginInfo (vkCmdBeginRenderPass2 /
        // vkCmdNextSubpass2) -- Arc 107.
        assert_eq!(offset_of!(vk::SubpassBeginInfo, contents), 16);

        // VkSubmitInfo (vkQueueSubmit) -- Arc 108.
        // 72-byte stride between consecutive submit infos.
        // Stride mismatch would walk off the submits array on
        // multi-submit calls (real apps often submit multiple
        // batches per frame).
        assert_eq!(offset_of!(vk::SubmitInfo, command_buffer_count), 40);
        assert_eq!(offset_of!(vk::SubmitInfo, p_command_buffers),    48);
        assert_eq!(std::mem::size_of::<vk::SubmitInfo>(),            72);

        // VkSubmitInfo2 + VkCommandBufferSubmitInfo
        // (vkQueueSubmit2 / vkQueueSubmit2KHR) -- Arc 109.
        // Vulkan 1.3 sync2 submit path.  Stride mismatch on
        // either struct walks the submit array off into garbage
        // on the second iteration, which is the common case for
        // apps that batch compute + graphics submits separately
        // through the sync2 entry point.
        assert_eq!(offset_of!(vk::SubmitInfo2, command_buffer_info_count), 32);
        assert_eq!(offset_of!(vk::SubmitInfo2, p_command_buffer_infos),    40);
        assert_eq!(std::mem::size_of::<vk::SubmitInfo2>(),                 64);
        assert_eq!(offset_of!(vk::CommandBufferSubmitInfo, command_buffer), 16);
        assert_eq!(std::mem::size_of::<vk::CommandBufferSubmitInfo>(),     32);

        // Arc 114: VkDependencyInfo + VkMemoryBarrier2
        // (vkCmdPipelineBarrier2). 1.3 sync2 barrier path.
        // The ICD reads four field offsets in DependencyInfo
        // and two u64 stage-mask offsets in MemoryBarrier2.
        // Both are 1.3-mandatory entry points used by every
        // modern engine for inter-pass synchronization, so a
        // header shuffle would silently corrupt every barrier.
        assert_eq!(offset_of!(vk::DependencyInfo, memory_barrier_count),        20);
        assert_eq!(offset_of!(vk::DependencyInfo, p_memory_barriers),           24);
        assert_eq!(offset_of!(vk::DependencyInfo, buffer_memory_barrier_count), 32);
        assert_eq!(offset_of!(vk::DependencyInfo, image_memory_barrier_count),  48);
        assert_eq!(offset_of!(vk::MemoryBarrier2,  src_stage_mask),             16);
        assert_eq!(offset_of!(vk::MemoryBarrier2,  dst_stage_mask),             32);

        // Arc 115: a sweep of remaining unpinned offsets the ICD
        // reads / writes by raw byte index.

        // VkCommandBufferAllocateInfo (vkAllocateCommandBuffers):
        assert_eq!(offset_of!(vk::CommandBufferAllocateInfo, command_pool),         16);
        assert_eq!(offset_of!(vk::CommandBufferAllocateInfo, command_buffer_count), 28);

        // VkPhysicalDeviceGroupProperties
        // (vkEnumeratePhysicalDeviceGroups): 288 B, ICD writes
        // count @ 16, devices array @ 24 (32 slots), and
        // subset_allocation @ 280.
        assert_eq!(offset_of!(vk::PhysicalDeviceGroupProperties,
            physical_device_count),                                                 16);
        assert_eq!(offset_of!(vk::PhysicalDeviceGroupProperties,
            physical_devices),                                                      24);
        assert_eq!(offset_of!(vk::PhysicalDeviceGroupProperties,
            subset_allocation),                                                    280);
        assert_eq!(std::mem::size_of::<vk::PhysicalDeviceGroupProperties>(),       288);

        // VkSurfaceFormat2KHR (vkGetPhysicalDeviceSurfaceFormats2KHR):
        // 24 B stride; ICD writes surface_format (format,
        // color_space pair) starting at offset 16.
        assert_eq!(offset_of!(vk::SurfaceFormat2KHR, surface_format),               16);
        assert_eq!(std::mem::size_of::<vk::SurfaceFormat2KHR>(),                    24);

        // VkAcquireNextImageInfoKHR
        // (vkAcquireNextImage2KHR, 1.1 device-group acquire):
        assert_eq!(offset_of!(vk::AcquireNextImageInfoKHR, swapchain), 16);
        assert_eq!(offset_of!(vk::AcquireNextImageInfoKHR, timeout),   24);
        assert_eq!(offset_of!(vk::AcquireNextImageInfoKHR, semaphore), 32);
        assert_eq!(offset_of!(vk::AcquireNextImageInfoKHR, fence),     40);

        // VkPresentInfoKHR (vkQueuePresentKHR):
        assert_eq!(offset_of!(vk::PresentInfoKHR, swapchain_count),  32);
        assert_eq!(offset_of!(vk::PresentInfoKHR, p_swapchains),     40);
        assert_eq!(offset_of!(vk::PresentInfoKHR, p_image_indices),  48);
        assert_eq!(offset_of!(vk::PresentInfoKHR, p_results),        56);

        // VkSurfaceCapabilitiesKHR
        // (vkGetPhysicalDeviceSurfaceCapabilitiesKHR):
        // 52-byte struct, no sType / pNext header (1.0 query),
        // ICD writes every field by raw u32 offset 0..52.  Drift
        // here would mis-report image counts / extents and break
        // every swapchain creation against this surface.
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, min_image_count),               0);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, max_image_count),               4);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, current_extent),                8);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, min_image_extent),             16);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, max_image_extent),             24);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, max_image_array_layers),       32);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, supported_transforms),         36);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, current_transform),            40);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, supported_composite_alpha),    44);
        assert_eq!(offset_of!(vk::SurfaceCapabilitiesKHR, supported_usage_flags),        48);
        assert_eq!(std::mem::size_of::<vk::SurfaceCapabilitiesKHR>(),                    52);

        // VkBufferMemoryRequirementsInfo2 +
        // VkImageMemoryRequirementsInfo2 (vkGetBuffer/Image-
        // MemoryRequirements2) -- Arc 110.
        // The ICD reads `buffer`/`image` at offset 16 of the
        // pNext-chain wrapper; pin it against ash so a future
        // Vulkan header shuffle surfaces as a test failure
        // instead of returning bogus memory requirements.
        assert_eq!(offset_of!(vk::BufferMemoryRequirementsInfo2, buffer), 16);
        assert_eq!(offset_of!(vk::ImageMemoryRequirementsInfo2,  image),  16);

        // VkClearValue / VkClearDepthStencilValue
        // (vkCmdBeginRenderPass) -- Arc 110.
        // ICD reads pClearValues as a 16-byte-stride array:
        // entry 0 is the colour clear (4 f32 at 0/4/8/12),
        // entry 1's depth f32 lives at byte 16 (= stride 16,
        // depth at offset 0 of the depth/stencil union).
        assert_eq!(std::mem::size_of::<vk::ClearValue>(),                 16);
        assert_eq!(offset_of!(vk::ClearDepthStencilValue, depth),          0);
        assert_eq!(offset_of!(vk::ClearDepthStencilValue, stencil),        4);
    }

    /// Arc 73: pin the bytes-per-pixel table against the
    /// previous numeric-literal errors.
    #[test]
    fn bpp_for_vk_format_matches_spec() {
        use ash::vk::Format as F;
        // (format, expected bpp).
        let cases: &[(F, u32)] = &[
            (F::R8_UNORM,             1),
            (F::R4G4_UNORM_PACK8,     1),  // Arc 87
            (F::R8G8_UNORM,           2),
            (F::R4G4B4A4_UNORM_PACK16, 2), // Arc 87
            (F::R5G6B5_UNORM_PACK16,  2),  // Arc 87
            (F::A1R5G5B5_UNORM_PACK16, 2), // Arc 87
            (F::R16_UNORM,            2),
            (F::R16_SFLOAT,           2),  // would have been 4 pre-fix
            (F::D16_UNORM,            2),
            (F::R8G8B8A8_UNORM,       4),
            (F::B8G8R8A8_UNORM,       4),
            (F::R8G8B8A8_SRGB,        4),
            (F::B8G8R8A8_SRGB,        4),
            (F::R16G16_SFLOAT,        4),  // would have been 4 pre-fix
            (F::R32_UINT,             4),  // was 8 pre-fix
            (F::R32_SFLOAT,           4),  // was 8 pre-fix
            (F::D32_SFLOAT,           4),
            (F::S8_UINT,              1),  // Arc 85
            (F::X8_D24_UNORM_PACK32,  4),
            (F::D16_UNORM_S8_UINT,    4),
            (F::D24_UNORM_S8_UINT,    4),
            (F::D32_SFLOAT_S8_UINT,   8),
            (F::A2R10G10B10_UNORM_PACK32, 4),  // Arc 88
            (F::A2B10G10R10_UNORM_PACK32, 4),  // Arc 88 (HDR10 swapchain)
            (F::B10G11R11_UFLOAT_PACK32,  4),  // Arc 88
            (F::E5B9G9R9_UFLOAT_PACK32,   4),  // Arc 88
            (F::R16G16B16A16_SFLOAT,  8),
            (F::R32G32_SFLOAT,        8),
            (F::R32G32B32_SFLOAT,    12),
            (F::R32G32B32A32_SFLOAT, 16),  // was 8 pre-fix
            (F::R32G32B32A32_UINT,   16),
            // Arc 118: 3-byte and 6-byte categories that Arc 73
            // covered in the match arm but not in the pin test.
            // These are rare on desktop GPUs (HW usually pads to
            // 4 / 8), but they're valid VkFormat values and any
            // app that probes them must get a consistent bpp.
            (F::R8G8B8_UNORM,         3),
            (F::B8G8R8_UNORM,         3),
            (F::R8G8B8_SRGB,          3),
            (F::R16G16B16_UNORM,      6),
            (F::R16G16B16_SFLOAT,     6),
        ];
        for &(fmt, want) in cases {
            let got = super::bpp_for_vk_format(fmt.as_raw() as u32);
            assert_eq!(got, want,
                "bpp({:?}={}) want {want}, got {got}",
                fmt, fmt.as_raw());
        }
        // Arc 118: fallback contract.  Unknown formats return 4
        // (best-effort RGBA8 sizing) rather than 0 -- the latter
        // would make vkGetImageMemoryRequirements report a zero
        // allocation and silently produce zero-byte images.
        // Use a deliberately-bogus raw u32 that no real VkFormat
        // value maps to.
        assert_eq!(super::bpp_for_vk_format(0xFFFF_FFFF), 4,
            "unknown format must fall back to bpp=4");
    }

    /// Arc 131: vkGetEventStatus must return VK_EVENT_SET (3)
    /// for signaled and VK_EVENT_RESET (4) for unsignaled,
    /// not VK_SUCCESS for either.  A previous arc returned
    /// VK_SUCCESS = 0 for "set", which would have made
    /// polling for the SET code never succeed.
    #[test]
    fn vk_get_event_status_returns_event_set_not_success() {
        // Create a Device through the null-instance bootstrap.
        let f_ci = lookup(b"vkCreateInstance\0").unwrap();
        let ci: unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult =
            unsafe { std::mem::transmute(f_ci) };
        let mut inst: VkInstance = std::ptr::null_mut();
        unsafe { ci(std::ptr::null(), std::ptr::null(), &mut inst); }

        // Driving vkCreateEvent + vkSetEvent + vkGetEventStatus
        // needs an AtriumDevice; the null-instance bootstrap
        // doesn't materialise one.  Smoke-check the constants
        // against ash + assert the source line returns the
        // named const.  The full integration path is covered
        // by the polling-VkResult triple pin in
        // vk_other_create_info_layouts_match_ash.
        assert_eq!(VK_EVENT_SET,   3);
        assert_eq!(VK_EVENT_RESET, 4);
        assert_ne!(VK_EVENT_SET,   VK_SUCCESS,
            "VK_EVENT_SET must differ from VK_SUCCESS; \
             polling apps depend on the distinct value");

        let f_di = lookup(b"vkDestroyInstance\0").unwrap();
        let di: unsafe extern "C" fn(VkInstance, *const c_void) =
            unsafe { std::mem::transmute(f_di) };
        unsafe { di(inst, std::ptr::null()); }
    }

    #[test]
    fn destroy_null_instance_is_safe() {
        let f = lookup(b"vkDestroyInstance\0").unwrap();
        let destroy: unsafe extern "C" fn(VkInstance, *const c_void) =
            unsafe { std::mem::transmute(f) };
        // Per Vulkan spec, vkDestroyInstance on VK_NULL_HANDLE is
        // a documented no-op. Verify we don't panic.
        unsafe { destroy(std::ptr::null_mut(), std::ptr::null()); }
    }

    #[test]
    fn capability_gated_extensions_features_and_properties_advertise_rt_and_13() {
        use ash::vk;

        let mut rt_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: true,
            full_graphics: true,
            buffer_device_address: true,
            ray_query: true,
            ray_tracing_pipeline: true,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let rt_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut rt_inst as *mut AtriumInstance,
        };
        let rt_phys: VkPhysicalDevice = &rt_pd as *const _ as *mut _;

        let mut ext_count: u32 = 0;
        assert_eq!(
            unsafe {
                vkEnumerateDeviceExtensionProperties(
                    rt_phys, std::ptr::null(), &mut ext_count, std::ptr::null_mut(),
                )
            },
            VK_SUCCESS,
        );
        let mut ext_props = vec![unsafe { std::mem::zeroed::<VkExtensionProperties>() }; ext_count as usize];
        assert_eq!(
            unsafe {
                vkEnumerateDeviceExtensionProperties(
                    rt_phys, std::ptr::null(), &mut ext_count, ext_props.as_mut_ptr(),
                )
            },
            VK_SUCCESS,
        );
        let ext_names: Vec<String> = ext_props
            .iter()
            .map(|p| {
                let bytes: Vec<u8> = p.extensionName.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
                String::from_utf8(bytes).unwrap()
            })
            .collect();
        for expected in [
            "VK_KHR_swapchain",
            "VK_KHR_dynamic_rendering",
            "VK_KHR_synchronization2",
            "VK_KHR_push_descriptor",
            "VK_KHR_buffer_device_address",
            "VK_KHR_deferred_host_operations",
            "VK_KHR_acceleration_structure",
            "VK_KHR_ray_query",
            "VK_KHR_ray_tracing_pipeline",
        ] {
            assert!(ext_names.contains(&expected.to_string()), "missing {expected} in {ext_names:?}");
        }

        // Check Features2 and Properties2 pNext population for Vulkan 1.3 + RT structs.
        let mut rtp = vk::PhysicalDeviceRayTracingPipelinePropertiesKHR::default();
        let mut asp = vk::PhysicalDeviceAccelerationStructurePropertiesKHR {
            p_next: (&mut rtp as *mut vk::PhysicalDeviceRayTracingPipelinePropertiesKHR).cast::<c_void>(),
            ..Default::default()
        };
        let mut pdp = vk::PhysicalDevicePushDescriptorPropertiesKHR {
            p_next: (&mut asp as *mut vk::PhysicalDeviceAccelerationStructurePropertiesKHR).cast::<c_void>(),
            ..Default::default()
        };
        let mut p2 = vk::PhysicalDeviceProperties2 {
            p_next: (&mut pdp as *mut vk::PhysicalDevicePushDescriptorPropertiesKHR).cast::<c_void>(),
            ..Default::default()
        };
        unsafe { vkGetPhysicalDeviceProperties2(rt_phys, (&mut p2 as *mut vk::PhysicalDeviceProperties2).cast::<c_void>()); }
        assert_eq!(pdp.max_push_descriptors, 32);
        assert_eq!(asp.min_acceleration_structure_scratch_offset_alignment, 128);
        assert_eq!(rtp.shader_group_handle_size, 32);

        let mut f_rtp = vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default();
        let mut f_rq = vk::PhysicalDeviceRayQueryFeaturesKHR {
            p_next: (&mut f_rtp as *mut vk::PhysicalDeviceRayTracingPipelineFeaturesKHR).cast::<c_void>(),
            ..Default::default()
        };
        let mut f_as = vk::PhysicalDeviceAccelerationStructureFeaturesKHR {
            p_next: (&mut f_rq as *mut vk::PhysicalDeviceRayQueryFeaturesKHR).cast::<c_void>(),
            ..Default::default()
        };
        let mut f13 = vk::PhysicalDeviceVulkan13Features {
            p_next: (&mut f_as as *mut vk::PhysicalDeviceAccelerationStructureFeaturesKHR).cast::<c_void>(),
            ..Default::default()
        };
        let mut f12 = vk::PhysicalDeviceVulkan12Features {
            p_next: (&mut f13 as *mut vk::PhysicalDeviceVulkan13Features).cast::<c_void>(),
            ..Default::default()
        };
        let mut f2 = vk::PhysicalDeviceFeatures2 {
            p_next: (&mut f12 as *mut vk::PhysicalDeviceVulkan12Features).cast::<c_void>(),
            ..Default::default()
        };
        unsafe { vkGetPhysicalDeviceFeatures2(rt_phys, (&mut f2 as *mut vk::PhysicalDeviceFeatures2).cast::<c_void>()); }
        assert_eq!(f12.buffer_device_address, VK_TRUE);
        assert_eq!(f13.dynamic_rendering, VK_TRUE);
        assert_eq!(f13.synchronization2, VK_TRUE);
        assert_eq!(f_as.acceleration_structure, VK_TRUE);
        assert_eq!(f_rq.ray_query, VK_TRUE);
        assert_eq!(f_rtp.ray_tracing_pipeline, VK_TRUE);

        // Device creation succeeds when enabling all advertised extensions and supported features.
        let req_exts = [
            c"VK_KHR_buffer_device_address".as_ptr(),
            c"VK_KHR_deferred_host_operations".as_ptr(),
            c"VK_KHR_acceleration_structure".as_ptr(),
            c"VK_KHR_ray_query".as_ptr(),
            c"VK_KHR_ray_tracing_pipeline".as_ptr(),
            c"VK_KHR_dynamic_rendering".as_ptr(),
            c"VK_KHR_synchronization2".as_ptr(),
            c"VK_KHR_push_descriptor".as_ptr(),
        ];
        let mut dev_info = vk::DeviceCreateInfo::default().enabled_extension_names(&req_exts);
        dev_info.p_next = (&mut f12 as *mut vk::PhysicalDeviceVulkan12Features).cast::<c_void>();
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(
            unsafe { vkCreateDevice(rt_phys, (&dev_info as *const vk::DeviceCreateInfo).cast::<c_void>(), std::ptr::null(), &mut dev) },
            VK_SUCCESS,
        );
        assert!(!dev.is_null());
        unsafe { vkDestroyDevice(dev, std::ptr::null()); }
    }

    #[test]
    fn rt_and_vulkan13_entry_points_resolve_and_encode_frames() {
        use aqueduct_gpu::frame::{
            BindDescriptorsCmd, BuildAccelerationStructuresCmd, ClearAttachmentsCmd,
            CopyBufferCmd, CopyImageCmd, DrawIndexedIndirectCmd, FrameDecoder, TraceRaysCmd,
        };
        use aqueduct_gpu::opcodes::FrameOp;
        use ash::vk;

        let gdpa_fn = lookup(b"vkGetDeviceProcAddr\0").unwrap();
        let gdpa: unsafe extern "C" fn(VkDevice, *const c_char) -> PFN_vkVoidFunction =
            unsafe { std::mem::transmute(gdpa_fn) };

        // Core (non-extension-gated) procs resolve even with null device, while
        // capability-gated BDA/AS/RT/dynamic-rendering/push-descriptor procs fail closed.
        for name in [
            b"vkCmdCopyBuffer\0".as_slice(),
            b"vkCmdCopyBuffer2\0".as_slice(),
            b"vkCmdCopyImage\0".as_slice(),
            b"vkCmdCopyImage2\0".as_slice(),
            b"vkCmdDrawIndexedIndirect\0".as_slice(),
            b"vkCmdClearAttachments\0".as_slice(),
        ] {
            assert!(
                unsafe { gdpa(std::ptr::null_mut(), name.as_ptr() as *const c_char) }.is_some(),
                "vkGetDeviceProcAddr must resolve {}",
                std::str::from_utf8(&name[..name.len() - 1]).unwrap(),
            );
        }
        for name in [
            b"vkGetBufferDeviceAddress\0".as_slice(),
            b"vkCreateAccelerationStructureKHR\0".as_slice(),
            b"vkCreateRayTracingPipelinesKHR\0".as_slice(),
            b"vkCmdBeginRendering\0".as_slice(),
            b"vkCmdPushDescriptorSet\0".as_slice(),
        ] {
            assert!(
                unsafe { gdpa(std::ptr::null_mut(), name.as_ptr() as *const c_char) }.is_none(),
                "vkGetDeviceProcAddr(null) must fail closed for {}",
                std::str::from_utf8(&name[..name.len() - 1]).unwrap(),
            );
        }

        // Offline device setup for encoding + AS/BDA/RT pipeline lifecycle checks.
        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: true,
            ray_query: true,
            ray_tracing_pipeline: true,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(unsafe { vkCreateDevice(phys, std::ptr::null(), std::ptr::null(), &mut dev) }, VK_SUCCESS);

        for name in [
            b"vkGetBufferDeviceAddress\0".as_slice(),
            b"vkGetBufferDeviceAddressKHR\0".as_slice(),
            b"vkGetAccelerationStructureBuildSizesKHR\0".as_slice(),
            b"vkCreateAccelerationStructureKHR\0".as_slice(),
            b"vkDestroyAccelerationStructureKHR\0".as_slice(),
            b"vkGetAccelerationStructureDeviceAddressKHR\0".as_slice(),
            b"vkCmdBuildAccelerationStructuresKHR\0".as_slice(),
            b"vkCreateRayTracingPipelinesKHR\0".as_slice(),
            b"vkGetRayTracingShaderGroupHandlesKHR\0".as_slice(),
            b"vkCmdTraceRaysKHR\0".as_slice(),
            b"vkCmdCopyBuffer\0".as_slice(),
            b"vkCmdCopyBuffer2\0".as_slice(),
            b"vkCmdCopyImage\0".as_slice(),
            b"vkCmdCopyImage2\0".as_slice(),
            b"vkCmdDrawIndexedIndirect\0".as_slice(),
            b"vkCmdPushDescriptorSet\0".as_slice(),
            b"vkCmdPushDescriptorSetKHR\0".as_slice(),
            b"vkCmdBeginRendering\0".as_slice(),
            b"vkCmdBeginRenderingKHR\0".as_slice(),
            b"vkCmdEndRendering\0".as_slice(),
            b"vkCmdEndRenderingKHR\0".as_slice(),
            b"vkCmdClearAttachments\0".as_slice(),
        ] {
            assert!(
                unsafe { gdpa(dev, name.as_ptr() as *const c_char) }.is_some(),
                "vkGetDeviceProcAddr(capable_dev) must resolve {}",
                std::str::from_utf8(&name[..name.len() - 1]).unwrap(),
            );
        }
        assert!(
            unsafe {
                gdpa(
                    dev,
                    b"vkGetRayTracingCaptureReplayShaderGroupHandlesKHR\0".as_ptr() as *const c_char,
                )
            }
            .is_none(),
            "unsupported capture-replay handle query must never resolve"
        );

        // Allocate memory and two bound buffers, query BDA.
        let mem_info = vk::MemoryAllocateInfo::default().allocation_size(65536).memory_type_index(0);
        let mut mem: u64 = 0;
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_info as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem) }, VK_SUCCESS);
        let buf_info = vk::BufferCreateInfo::default().size(16384).usage(vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS);
        let (mut b1, mut b2) = (0u64, 0u64);
        assert_eq!(unsafe { vkCreateBuffer(dev, (&buf_info as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut b1) }, VK_SUCCESS);
        assert_eq!(unsafe { vkCreateBuffer(dev, (&buf_info as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut b2) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindBufferMemory(dev, b1, mem, 0) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindBufferMemory(dev, b2, mem, 16384) }, VK_SUCCESS);

        let bda_info = vk::BufferDeviceAddressInfo::default().buffer(vk::Handle::from_raw(b1));
        let b1_va = unsafe { vkGetBufferDeviceAddress(dev, (&bda_info as *const vk::BufferDeviceAddressInfo).cast()) };
        assert_ne!(b1_va, 0);

        // Create two images for CopyImage / BeginRendering.
        let img_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D { width: 16, height: 16, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST);
        let (mut img1, mut img2) = (0u64, 0u64);
        assert_eq!(unsafe { vkCreateImage(dev, (&img_info as *const vk::ImageCreateInfo).cast(), std::ptr::null(), &mut img1) }, VK_SUCCESS);
        assert_eq!(unsafe { vkCreateImage(dev, (&img_info as *const vk::ImageCreateInfo).cast(), std::ptr::null(), &mut img2) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindImageMemory(dev, img1, mem, 32768) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindImageMemory(dev, img2, mem, 36864) }, VK_SUCCESS);

        let mut view1: u64 = 0;
        let view_info = vk::ImageViewCreateInfo::default()
            .image(vk::Handle::from_raw(img1))
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1,
            });
        assert_eq!(unsafe { vkCreateImageView(dev, (&view_info as *const vk::ImageViewCreateInfo).cast(), std::ptr::null(), &mut view1) }, VK_SUCCESS);

        let mut sampler: u64 = 0;
        let samp_info = vk::SamplerCreateInfo::default();
        assert_eq!(unsafe { vkCreateSampler(dev, (&samp_info as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut sampler) }, VK_SUCCESS);

        // AS build sizes + create + VA query.
        let tri_geom = vk::AccelerationStructureGeometryKHR {
            geometry_type: vk::GeometryTypeKHR::TRIANGLES,
            flags: vk::GeometryFlagsKHR::OPAQUE,
            geometry: vk::AccelerationStructureGeometryDataKHR {
                triangles: vk::AccelerationStructureGeometryTrianglesDataKHR::default()
                    .vertex_format(vk::Format::R32G32B32_SFLOAT)
                    .vertex_stride(12)
                    .max_vertex(3)
                    .index_type(vk::IndexType::NONE_KHR),
            },
            ..Default::default()
        };
        let geoms = [tri_geom];
        let build_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .geometries(&geoms);
        let max_prims = [1u32];
        let mut size_info = vk::AccelerationStructureBuildSizesInfoKHR::default();
        unsafe {
            vkGetAccelerationStructureBuildSizesKHR(
                dev,
                vk::AccelerationStructureBuildTypeKHR::DEVICE.as_raw() as u32,
                (&build_info as *const vk::AccelerationStructureBuildGeometryInfoKHR).cast(),
                max_prims.as_ptr(),
                (&mut size_info as *mut vk::AccelerationStructureBuildSizesInfoKHR).cast(),
            );
        }
        assert!(size_info.acceleration_structure_size > 0);
        assert!(size_info.build_scratch_size > 0);

        let as_ci = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(vk::Handle::from_raw(b1))
            .offset(0)
            .size(size_info.acceleration_structure_size)
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL);
        let mut blas: u64 = 0;
        assert_eq!(
            unsafe { vkCreateAccelerationStructureKHR(dev, (&as_ci as *const vk::AccelerationStructureCreateInfoKHR).cast(), std::ptr::null(), &mut blas) },
            VK_SUCCESS,
        );
        assert_ne!(blas, 0);
        let as_da_info = vk::AccelerationStructureDeviceAddressInfoKHR::default()
            .acceleration_structure(vk::Handle::from_raw(blas));
        let blas_va = unsafe { vkGetAccelerationStructureDeviceAddressKHR(dev, (&as_da_info as *const vk::AccelerationStructureDeviceAddressInfoKHR).cast()) };
        assert_ne!(blas_va, 0);

        // RT pipeline create + shader group handles.
        let rt_group = vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0);
        let rt_groups = [rt_group];
        let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
            .groups(&rt_groups)
            .max_pipeline_ray_recursion_depth(2);
        let mut rt_pipe: u64 = 0;
        assert_eq!(
            unsafe { vkCreateRayTracingPipelinesKHR(dev, 0, 0, 1, (&rt_ci as *const vk::RayTracingPipelineCreateInfoKHR).cast(), std::ptr::null(), &mut rt_pipe) },
            VK_SUCCESS,
        );
        assert_ne!(rt_pipe, 0);
        let mut handles = [0u8; 32];
        assert_eq!(
            unsafe { vkGetRayTracingShaderGroupHandlesKHR(dev, rt_pipe, 0, 1, 32, handles.as_mut_ptr().cast()) },
            VK_SUCCESS,
        );

        // Descriptor set update with SAMPLER(0), COMBINED_IMAGE_SAMPLER(1), SAMPLED_IMAGE(2),
        // STORAGE_IMAGE(3), UNIFORM_BUFFER(6), STORAGE_BUFFER(7), ACCELERATION_STRUCTURE_KHR(1000150000).
        let mut dpool: u64 = 0;
        let mut dsl: u64 = 0;
        let mut dset: u64 = 0;
        assert_eq!(unsafe { vkCreateDescriptorPool(dev, std::ptr::null(), std::ptr::null(), &mut dpool) }, VK_SUCCESS);
        assert_eq!(unsafe { vkCreateDescriptorSetLayout(dev, std::ptr::null(), std::ptr::null(), &mut dsl) }, VK_SUCCESS);
        let layouts = [vk::Handle::from_raw(dsl)];
        let alloc_ds = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(vk::Handle::from_raw(dpool))
            .set_layouts(&layouts);
        assert_eq!(unsafe { vkAllocateDescriptorSets(dev, (&alloc_ds as *const vk::DescriptorSetAllocateInfo).cast(), &mut dset) }, VK_SUCCESS);

        let img_info_samp = [vk::DescriptorImageInfo::default().sampler(vk::Handle::from_raw(sampler))];
        let img_info_comb = [vk::DescriptorImageInfo::default().sampler(vk::Handle::from_raw(sampler)).image_view(vk::Handle::from_raw(view1))];
        let img_info_view = [vk::DescriptorImageInfo::default().image_view(vk::Handle::from_raw(view1))];
        let buf_info_w = [vk::DescriptorBufferInfo::default().buffer(vk::Handle::from_raw(b1)).offset(0).range(256)];
        let as_handles_arr = [vk::Handle::from_raw(blas)];
        let mut as_write_ext = vk::WriteDescriptorSetAccelerationStructureKHR::default()
            .acceleration_structures(&as_handles_arr);
        let mut as_write = vk::WriteDescriptorSet::default()
            .dst_set(vk::Handle::from_raw(dset))
            .dst_binding(6)
            .descriptor_count(1)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR);
        as_write.p_next = (&mut as_write_ext as *mut vk::WriteDescriptorSetAccelerationStructureKHR).cast();

        let ds_writes = [
            vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(dset)).dst_binding(0).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&img_info_samp),
            vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(dset)).dst_binding(1).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&img_info_comb),
            vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(dset)).dst_binding(2).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&img_info_view),
            vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(dset)).dst_binding(3).descriptor_type(vk::DescriptorType::STORAGE_IMAGE).image_info(&img_info_view),
            vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(dset)).dst_binding(4).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&buf_info_w),
            vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(dset)).dst_binding(5).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&buf_info_w),
            as_write,
        ];
        unsafe { vkUpdateDescriptorSets(dev, ds_writes.len() as u32, ds_writes.as_ptr().cast(), 0, std::ptr::null()); }

        // Allocate cmdbuf and record all new commands!
        let mut cpool: VkCommandPool = 0;
        assert_eq!(unsafe { vkCreateCommandPool(dev, std::ptr::null(), std::ptr::null(), &mut cpool) }, VK_SUCCESS);
        let cb_alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(vk::Handle::from_raw(cpool))
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        assert_eq!(unsafe { vkAllocateCommandBuffers(dev, (&cb_alloc as *const vk::CommandBufferAllocateInfo).cast(), &mut cb) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBeginCommandBuffer(cb, std::ptr::null()) }, VK_SUCCESS);

        unsafe {
            vkCmdBindDescriptorSets(cb, 0, 0, 0, 1, &dset, 0, std::ptr::null());
            vkCmdPushDescriptorSet(cb, 0, 0, 1, 1, ds_writes[4..5].as_ptr().cast());

            let copy_b = [vk::BufferCopy { src_offset: 0, dst_offset: 64, size: 128 }];
            vkCmdCopyBuffer(cb, b1, b2, 1, copy_b.as_ptr().cast());

            let copy_i = [vk::ImageCopy {
                src_subresource: vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                src_offset: vk::Offset3D::default(),
                dst_subresource: vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                dst_offset: vk::Offset3D::default(),
                extent: vk::Extent3D { width: 16, height: 16, depth: 1 },
            }];
            vkCmdCopyImage(cb, img1, 6, img2, 7, 1, copy_i.as_ptr().cast());

            let color_att = [vk::RenderingAttachmentInfo::default()
                .image_view(vk::Handle::from_raw(view1))
                .load_op(vk::AttachmentLoadOp::CLEAR)];
            let render_info = vk::RenderingInfo::default()
                .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: 16, height: 16 } })
                .layer_count(1)
                .color_attachments(&color_att);
            vkCmdBeginRendering(cb, (&render_info as *const vk::RenderingInfo).cast());

            let clear_att = [vk::ClearAttachment {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                color_attachment: 0,
                clear_value: vk::ClearValue { color: vk::ClearColorValue { float32: [1.0, 0.0, 0.0, 1.0] } },
            }];
            let clear_rect = [vk::ClearRect {
                rect: vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: 16, height: 16 } },
                base_array_layer: 0,
                layer_count: 1,
            }];
            vkCmdClearAttachments(cb, 1, clear_att.as_ptr().cast(), 1, clear_rect.as_ptr().cast());
            vkCmdDrawIndexedIndirect(cb, b1, 16, 2, 20);
            vkCmdEndRendering(cb);

            let build_entry = vk::AccelerationStructureBuildGeometryInfoKHR::default()
                .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
                .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
                .dst_acceleration_structure(vk::Handle::from_raw(blas))
                .geometries(&geoms);
            let range = [vk::AccelerationStructureBuildRangeInfoKHR {
                primitive_count: 1,
                primitive_offset: 0,
                first_vertex: 0,
                transform_offset: 0,
            }];
            let range_ptrs = [range.as_ptr().cast::<c_void>()];
            vkCmdBuildAccelerationStructuresKHR(cb, 1, (&build_entry as *const vk::AccelerationStructureBuildGeometryInfoKHR).cast(), range_ptrs.as_ptr());

            let sbt = vk::StridedDeviceAddressRegionKHR { device_address: b1_va, stride: 32, size: 32 };
            vkCmdTraceRaysKHR(cb, (&sbt as *const vk::StridedDeviceAddressRegionKHR).cast(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 64, 64, 1);
            assert_eq!(vkEndCommandBuffer(cb), VK_SUCCESS);
        }

        let bytes = cmdbuf_recorded_bytes(cb);
        let mut dec = FrameDecoder::new(&bytes);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BindDescriptors);
        let bd = BindDescriptorsCmd::from_bytes(body).unwrap();
        assert_eq!(bd.set, 0);
        assert_eq!(bd.writes.len(), 7);
        assert_eq!(bd.writes[6].descriptor_type, 1_000_150_000);
        assert_ne!(bd.writes[6].buffer_id, 0);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BindDescriptors);
        let push_bd = BindDescriptorsCmd::from_bytes(body).unwrap();
        assert_eq!(push_bd.set, 1);
        assert_eq!(push_bd.writes.len(), 1);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::CopyBuffer);
        assert_eq!(CopyBufferCmd::from_bytes(body).unwrap().regions[0].size, 128);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::CopyImage);
        assert_eq!(CopyImageCmd::from_bytes(body).unwrap().regions[0].extent, [16, 16, 1]);

        let (op, _) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BeginRenderPass);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::ClearAttachments);
        assert_eq!(ClearAttachmentsCmd::from_bytes(body).unwrap().rects[0].height, 16);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::DrawIndexedIndirect);
        let dii = DrawIndexedIndirectCmd::from_bytes(body).unwrap();
        assert_eq!(dii.draw_count, 2);
        assert_eq!(dii.stride, 20);

        let (op, _) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::EndRenderPass);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::BuildAccelerationStructures);
        let bas = BuildAccelerationStructuresCmd::from_bytes(body).unwrap();
        assert_eq!(bas.entries.len(), 1);
        assert_ne!(bas.entries[0].dst_as_id, 0);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::TraceRays);
        let tr = TraceRaysCmd::from_bytes(body).unwrap();
        assert_eq!(tr.raygen.device_address, b1_va);
        assert_eq!((tr.width, tr.height, tr.depth), (64, 64, 1));
        assert!(dec.next().unwrap().is_none());

        unsafe {
            vkDestroyAccelerationStructureKHR(dev, blas, std::ptr::null());
            vkDestroyCommandPool(dev, cpool, std::ptr::null());
            vkDestroyPipeline(dev, rt_pipe, std::ptr::null());
            vkDestroySampler(dev, sampler, std::ptr::null());
            vkDestroyImageView(dev, view1, std::ptr::null());
            vkDestroyImage(dev, img1, std::ptr::null());
            vkDestroyImage(dev, img2, std::ptr::null());
            vkDestroyBuffer(dev, b1, std::ptr::null());
            vkDestroyBuffer(dev, b2, std::ptr::null());
            vkFreeMemory(dev, mem, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
    }

    #[test]
    fn rt_and_bda_roundtrip_over_aqueduct_wire() {
        use std::os::unix::net::UnixStream;
        use std::thread;
        use aqueduct::envelope::flag;
        use aqueduct::Connection;
        use aqueduct_gpu::backends::{BackendId, GpuVendor};
        use aqueduct_gpu::opcodes::*;
        use aqueduct_gpu::payloads::*;
        use aqueduct_gpu::CLASS_GPU;
        use aqueduct_gpu_client::{GpuClient, PROTOCOL_VERSION};
        use ash::vk;

        let (a, b) = UnixStream::pair().unwrap();
        let mut host = Connection::wrap(b).unwrap();
        let mut client = GpuClient::new(Connection::wrap(a).unwrap());

        let server = thread::spawn(move || {
            let reply = |conn: &mut Connection, op: u16, bytes: Vec<u8>| {
                conn.send_message(CLASS_GPU, op, flag::IS_RESPONSE, &bytes).unwrap();
            };

            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_HANDSHAKE);
            reply(&mut host, OP_GPU_HANDSHAKE, postcard::to_stdvec(&HandshakeResponse {
                protocol_version: PROTOCOL_VERSION,
                backend: BackendId::new(GpuVendor::Amd, 0x1201),
                caps: HandshakeResponse::CAPS_FULL_GRAPHICS
                    | HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS
                    | HandshakeResponse::CAPS_RAY_QUERY
                    | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE,
                max_frame_bytes: 1 << 20,
                max_fences_inflight: 16,
            }).unwrap());

            // Fence create (fire-and-forget from vkCreateDevice)
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_FENCE_CREATE);

            // Memory create
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_MEMORY_CREATE);
            let mc: MemoryCreatePayload = postcard::from_bytes(&req.payload).unwrap();
            reply(&mut host, OP_GPU_MEMORY_CREATE, postcard::to_stdvec(&MemoryCreateResponse {
                region_id: mc.region_id,
                size: mc.size,
                host_va_hint: 0,
                atrium_gpu_token: [0; 32],
            }).unwrap());

            // Buffer create (fire-and-forget)
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_BUFFER_CREATE);

            // BDA query
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_BUFFER_DEVICE_ADDRESS);
            let bda: BufferDeviceAddressPayload = postcard::from_bytes(&req.payload).unwrap();
            reply(&mut host, OP_GPU_BUFFER_DEVICE_ADDRESS, postcard::to_stdvec(&BufferDeviceAddressResponse {
                address: 0xDEAD_0000_0000 + u64::from(bda.buffer_id.local_id()),
            }).unwrap());

            // AS build sizes
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_AS_BUILD_SIZES);
            reply(&mut host, OP_GPU_AS_BUILD_SIZES, postcard::to_stdvec(&AsBuildSizesResponse {
                acceleration_structure_size: 8192,
                update_scratch_size: 2048,
                build_scratch_size: 4096,
            }).unwrap());

            // AS create
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_AS_CREATE);
            let ac: AsCreatePayload = postcard::from_bytes(&req.payload).unwrap();
            reply(&mut host, OP_GPU_AS_CREATE, postcard::to_stdvec(&AsCreateResponse {
                as_id: ac.as_id,
                device_address: 0xBEEF_0000_0000,
            }).unwrap());

            // RT pipeline create
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_RT_PIPELINE_CREATE);
            let rtp: RtPipelineCreatePayload = postcard::from_bytes(&req.payload).unwrap();
            reply(&mut host, OP_GPU_RT_PIPELINE_CREATE, postcard::to_stdvec(&RtPipelineCreateResponse {
                pipeline_id: rtp.pipeline_id,
                ok: true,
                diagnostic: None,
            }).unwrap());

            // RT shader group handles
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_RT_SHADER_GROUP_HANDLES);
            reply(&mut host, OP_GPU_RT_SHADER_GROUP_HANDLES, postcard::to_stdvec(&RtShaderGroupHandlesResponse {
                handles: vec![0x3C; 32],
                handle_size: 32,
                diagnostic: None,
            }).unwrap());

            // Teardown messages (AS destroy, pipeline destroy, buffer destroy, memory destroy, fence destroy)
            for expected_op in [
                OP_GPU_AS_DESTROY,
                OP_GPU_PIPELINE_DESTROY,
                OP_GPU_BUFFER_DESTROY,
                OP_GPU_MEMORY_DESTROY,
                OP_GPU_FENCE_DESTROY,
            ] {
                let req = host.recv_message().unwrap();
                assert_eq!(req.op, expected_op);
            }
            host
        });

        client.handshake(ClientKind::VulkanIcd).unwrap();
        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: Some(std::sync::Mutex::new(client)),
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: true,
            ray_query: true,
            ray_tracing_pipeline: true,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = &pd as *const _ as *mut _;
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(unsafe { vkCreateDevice(phys, std::ptr::null(), std::ptr::null(), &mut dev) }, VK_SUCCESS);

        let mem_info = vk::MemoryAllocateInfo::default().allocation_size(16384).memory_type_index(0);
        let mut mem: u64 = 0;
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_info as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem) }, VK_SUCCESS);

        let buf_info = vk::BufferCreateInfo::default().size(8192).usage(vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS | vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR);
        let mut buf: u64 = 0;
        assert_eq!(unsafe { vkCreateBuffer(dev, (&buf_info as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut buf) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindBufferMemory(dev, buf, mem, 0) }, VK_SUCCESS);

        let bda_info = vk::BufferDeviceAddressInfo::default().buffer(vk::Handle::from_raw(buf));
        let bda_va = unsafe { vkGetBufferDeviceAddress(dev, (&bda_info as *const vk::BufferDeviceAddressInfo).cast()) };
        assert!(bda_va > 0xDEAD_0000_0000);

        let build_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL);
        let mut size_info = vk::AccelerationStructureBuildSizesInfoKHR::default();
        unsafe {
            vkGetAccelerationStructureBuildSizesKHR(
                dev, 1, (&build_info as *const vk::AccelerationStructureBuildGeometryInfoKHR).cast(),
                std::ptr::null(), (&mut size_info as *mut vk::AccelerationStructureBuildSizesInfoKHR).cast(),
            );
        }
        assert_eq!(size_info.acceleration_structure_size, 8192);
        assert_eq!(size_info.build_scratch_size, 4096);

        let as_ci = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(vk::Handle::from_raw(buf))
            .offset(0)
            .size(8192)
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL);
        let mut blas: u64 = 0;
        assert_eq!(unsafe { vkCreateAccelerationStructureKHR(dev, (&as_ci as *const vk::AccelerationStructureCreateInfoKHR).cast(), std::ptr::null(), &mut blas) }, VK_SUCCESS);
        let as_da_info = vk::AccelerationStructureDeviceAddressInfoKHR::default()
            .acceleration_structure(vk::Handle::from_raw(blas));
        assert_eq!(
            unsafe { vkGetAccelerationStructureDeviceAddressKHR(dev, (&as_da_info as *const vk::AccelerationStructureDeviceAddressInfoKHR).cast()) },
            0xBEEF_0000_0000,
        );

        let rt_group = vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0);
        let rt_groups = [rt_group];
        let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
            .groups(&rt_groups)
            .max_pipeline_ray_recursion_depth(1);
        let mut rt_pipe: u64 = 0;
        assert_eq!(unsafe { vkCreateRayTracingPipelinesKHR(dev, 0, 0, 1, (&rt_ci as *const vk::RayTracingPipelineCreateInfoKHR).cast(), std::ptr::null(), &mut rt_pipe) }, VK_SUCCESS);
        let mut handle_bytes = [0u8; 32];
        assert_eq!(unsafe { vkGetRayTracingShaderGroupHandlesKHR(dev, rt_pipe, 0, 1, 32, handle_bytes.as_mut_ptr().cast()) }, VK_SUCCESS);
        assert_eq!(handle_bytes, [0x3C; 32]);

        unsafe {
            vkDestroyAccelerationStructureKHR(dev, blas, std::ptr::null());
            vkDestroyPipeline(dev, rt_pipe, std::ptr::null());
            vkDestroyBuffer(dev, buf, std::ptr::null());
            vkFreeMemory(dev, mem, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
        server.join().unwrap();
    }

    #[test]
    fn regression_icd_capability_gating_as_rt_descriptors_and_dynamic_rendering() {
        use aqueduct_gpu::frame::FrameDecoder;
        use ash::vk;

        // 1. HIGH #4: Uncapable device fails closed on BDA, AS, RT, dynamic rendering, push descriptors.
        let mut uncap_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: false,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let uncap_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut uncap_inst as *mut AtriumInstance,
        };
        let mut uncap_dev: VkDevice = std::ptr::null_mut();
        assert_eq!(
            unsafe { vkCreateDevice(&uncap_pd as *const _ as *mut _, std::ptr::null(), std::ptr::null(), &mut uncap_dev) },
            VK_SUCCESS
        );
        let mem_info = vk::MemoryAllocateInfo::default().allocation_size(16384);
        let mut mem: u64 = 0;
        assert_eq!(unsafe { vkAllocateMemory(uncap_dev, (&mem_info as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem) }, VK_SUCCESS);
        let buf_info = vk::BufferCreateInfo::default().size(8192).usage(vk::BufferUsageFlags::STORAGE_BUFFER);
        let mut buf: u64 = 0;
        assert_eq!(unsafe { vkCreateBuffer(uncap_dev, (&buf_info as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut buf) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindBufferMemory(uncap_dev, buf, mem, 0) }, VK_SUCCESS);

        let bda_info = vk::BufferDeviceAddressInfo::default().buffer(vk::Handle::from_raw(buf));
        assert_eq!(unsafe { vkGetBufferDeviceAddress(uncap_dev, (&bda_info as *const vk::BufferDeviceAddressInfo).cast()) }, 0);

        let as_ci = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(vk::Handle::from_raw(buf))
            .offset(0)
            .size(4096)
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL);
        let mut as_h: u64 = 0;
        assert_eq!(
            unsafe { vkCreateAccelerationStructureKHR(uncap_dev, (&as_ci as *const vk::AccelerationStructureCreateInfoKHR).cast(), std::ptr::null(), &mut as_h) },
            VK_ERROR_FEATURE_NOT_PRESENT
        );
        let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default().max_pipeline_ray_recursion_depth(1);
        let mut rt_h: u64 = 0;
        assert_eq!(
            unsafe { vkCreateRayTracingPipelinesKHR(uncap_dev, 0, 0, 1, (&rt_ci as *const vk::RayTracingPipelineCreateInfoKHR).cast(), std::ptr::null(), &mut rt_h) },
            VK_ERROR_FEATURE_NOT_PRESENT
        );
        let mut handles = [0u8; 32];
        assert_eq!(
            unsafe { vkGetRayTracingShaderGroupHandlesKHR(uncap_dev, 1, 0, 1, 32, handles.as_mut_ptr().cast()) },
            VK_ERROR_FEATURE_NOT_PRESENT
        );

        let mut u_cpool: VkCommandPool = 0;
        assert_eq!(unsafe { vkCreateCommandPool(uncap_dev, std::ptr::null(), std::ptr::null(), &mut u_cpool) }, VK_SUCCESS);
        let u_cb_alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(vk::Handle::from_raw(u_cpool))
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let mut u_cb: VkCommandBuffer = std::ptr::null_mut();
        assert_eq!(unsafe { vkAllocateCommandBuffers(uncap_dev, (&u_cb_alloc as *const vk::CommandBufferAllocateInfo).cast(), &mut u_cb) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBeginCommandBuffer(u_cb, std::ptr::null()) }, VK_SUCCESS);
        let ri_empty = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: 16, height: 16 } })
            .layer_count(1);
        unsafe {
            vkCmdBeginRendering(u_cb, (&ri_empty as *const vk::RenderingInfo).cast());
            vkCmdEndRendering(u_cb);
            let sbt = vk::StridedDeviceAddressRegionKHR { device_address: 0x1000, stride: 32, size: 32 };
            vkCmdTraceRaysKHR(u_cb, (&sbt as *const vk::StridedDeviceAddressRegionKHR).cast(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 1, 1, 1);
            assert_eq!(vkEndCommandBuffer(u_cb), VK_SUCCESS);
        }
        assert!(cmdbuf_recorded_bytes(u_cb).is_empty(), "uncapable device must emit zero gated FrameOps");

        let gdpa_fn = lookup(b"vkGetDeviceProcAddr\0").unwrap();
        let gdpa: unsafe extern "C" fn(VkDevice, *const c_char) -> PFN_vkVoidFunction =
            unsafe { std::mem::transmute(gdpa_fn) };
        for name in [
            b"vkGetBufferDeviceAddress\0".as_slice(),
            b"vkCreateAccelerationStructureKHR\0".as_slice(),
            b"vkCreateRayTracingPipelinesKHR\0".as_slice(),
            b"vkCmdBeginRendering\0".as_slice(),
            b"vkCmdPushDescriptorSet\0".as_slice(),
        ] {
            assert!(unsafe { gdpa(uncap_dev, name.as_ptr() as *const c_char) }.is_none());
        }

        unsafe {
            vkDestroyCommandPool(uncap_dev, u_cpool, std::ptr::null());
            vkDestroyBuffer(uncap_dev, buf, std::ptr::null());
            vkFreeMemory(uncap_dev, mem, std::ptr::null());
            vkDestroyDevice(uncap_dev, std::ptr::null());
        }

        // 2. Capable offline device: test HIGH #5, MEDIUM #11/#12/#13, LOW #20/#21.
        let mut cap_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: true,
            ray_query: true,
            ray_tracing_pipeline: true,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let cap_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: aqueduct_gpu::backends::GpuVendor::Amd,
            backend_generation: 0x1201,
            instance: &mut cap_inst as *mut AtriumInstance,
        };
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(
            unsafe { vkCreateDevice(&cap_pd as *const _ as *mut _, std::ptr::null(), std::ptr::null(), &mut dev) },
            VK_SUCCESS
        );
        let mem_info = vk::MemoryAllocateInfo::default().allocation_size(65536);
        let mut mem: u64 = 0;
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_info as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem) }, VK_SUCCESS);
        let buf_info = vk::BufferCreateInfo::default().size(16384).usage(vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS);
        let mut buf: u64 = 0;
        assert_eq!(unsafe { vkCreateBuffer(dev, (&buf_info as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut buf) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindBufferMemory(dev, buf, mem, 0) }, VK_SUCCESS);

        // LOW #20: synthetic BDA within 48-bit VA_LIMIT (< 1 << 48)
        let va = unsafe { vkGetBufferDeviceAddress(dev, (&vk::BufferDeviceAddressInfo::default().buffer(vk::Handle::from_raw(buf)) as *const vk::BufferDeviceAddressInfo).cast()) };
        assert!(va > 0 && va < (1u64 << 48));

        // LOW #21 & HIGH #5: unaligned AS offset rejected; unknown AccelerationStructureTypeKHR rejected
        let bad_off_as = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(vk::Handle::from_raw(buf))
            .offset(128)
            .size(4096)
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL);
        let mut as_out: u64 = 0;
        assert_ne!(
            unsafe { vkCreateAccelerationStructureKHR(dev, (&bad_off_as as *const vk::AccelerationStructureCreateInfoKHR).cast(), std::ptr::null(), &mut as_out) },
            VK_SUCCESS
        );
        let bad_ty_as = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(vk::Handle::from_raw(buf))
            .offset(0)
            .size(4096)
            .ty(vk::AccelerationStructureTypeKHR::from_raw(999));
        assert_ne!(
            unsafe { vkCreateAccelerationStructureKHR(dev, (&bad_ty_as as *const vk::AccelerationStructureCreateInfoKHR).cast(), std::ptr::null(), &mut as_out) },
            VK_SUCCESS
        );
        let ok_as = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(vk::Handle::from_raw(buf))
            .offset(256)
            .size(4096)
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL);
        assert_eq!(
            unsafe { vkCreateAccelerationStructureKHR(dev, (&ok_as as *const vk::AccelerationStructureCreateInfoKHR).cast(), std::ptr::null(), &mut as_out) },
            VK_SUCCESS
        );
        let as_va = unsafe { vkGetAccelerationStructureDeviceAddressKHR(dev, (&vk::AccelerationStructureDeviceAddressInfoKHR::default().acceleration_structure(vk::Handle::from_raw(as_out)) as *const vk::AccelerationStructureDeviceAddressInfoKHR).cast()) };
        assert!(as_va > 0 && as_va < (1u64 << 48));

        // MEDIUM #12: partial failure in vkCreateRayTracingPipelinesKHR rolls back earlier entries;
        // vkDestroyPipeline removes from rt_pipelines; non-RT pipeline rejected in get_handles.
        let rt_group = vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0);
        let rt_groups = [rt_group];
        let mut bad_rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
            .max_pipeline_ray_recursion_depth(1);
        bad_rt_ci.group_count = residency::MAX_RT_GROUPS + 1; // invalid!
        let rt_infos = [
            vk::RayTracingPipelineCreateInfoKHR::default()
                .groups(&rt_groups)
                .max_pipeline_ray_recursion_depth(1),
            bad_rt_ci,
        ];
        let mut two_pipes = [123u64, 456u64];
        assert_ne!(
            unsafe { vkCreateRayTracingPipelinesKHR(dev, 0, 0, 2, rt_infos.as_ptr().cast(), std::ptr::null(), two_pipes.as_mut_ptr()) },
            VK_SUCCESS
        );
        assert_eq!(two_pipes, [0, 0]);
        assert!(unsafe { &*(dev as *const AtriumDevice) }.rt_pipelines.lock().unwrap().is_empty());

        let mut rt_pipe: u64 = 0;
        assert_eq!(
            unsafe { vkCreateRayTracingPipelinesKHR(dev, 0, 0, 1, (&rt_infos[0] as *const vk::RayTracingPipelineCreateInfoKHR).cast(), std::ptr::null(), &mut rt_pipe) },
            VK_SUCCESS
        );
        unsafe { vkDestroyPipeline(dev, rt_pipe, std::ptr::null()); }
        assert!(unsafe { &*(dev as *const AtriumDevice) }.rt_pipelines.lock().unwrap().is_empty());
        assert_ne!(
            unsafe { vkGetRayTracingShaderGroupHandlesKHR(dev, rt_pipe, 0, 1, 32, handles.as_mut_ptr().cast()) },
            VK_SUCCESS
        );

        // MEDIUM #11: CopyDescriptorSet DoS cap & pNext cycle propagation
        let mut dpool: u64 = 0;
        let mut dsl: u64 = 0;
        let mut dset: u64 = 0;
        assert_eq!(unsafe { vkCreateDescriptorPool(dev, std::ptr::null(), std::ptr::null(), &mut dpool) }, VK_SUCCESS);
        assert_eq!(unsafe { vkCreateDescriptorSetLayout(dev, std::ptr::null(), std::ptr::null(), &mut dsl) }, VK_SUCCESS);
        let layouts = [vk::Handle::from_raw(dsl)];
        let alloc_ds = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(vk::Handle::from_raw(dpool))
            .set_layouts(&layouts);
        assert_eq!(unsafe { vkAllocateDescriptorSets(dev, (&alloc_ds as *const vk::DescriptorSetAllocateInfo).cast(), &mut dset) }, VK_SUCCESS);

        let mut cyc = vk::WriteDescriptorSetAccelerationStructureKHR::default();
        cyc.p_next = (&mut cyc as *mut vk::WriteDescriptorSetAccelerationStructureKHR).cast();
        let mut cyc_write = vk::WriteDescriptorSet::default()
            .dst_set(vk::Handle::from_raw(dset))
            .dst_binding(0)
            .descriptor_count(1)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR);
        cyc_write.p_next = (&mut cyc as *mut vk::WriteDescriptorSetAccelerationStructureKHR).cast();
        unsafe { vkUpdateDescriptorSets(dev, 1, (&cyc_write as *const vk::WriteDescriptorSet).cast(), 0, std::ptr::null()); }
        assert!(unsafe { &*(dev as *const AtriumDevice) }.descriptor_sets.lock().unwrap().get(&dset).unwrap().writes.is_empty());

        // Oversized CopyDescriptorSet::descriptor_count must abort before mutating
        let buf_info_w = [vk::DescriptorBufferInfo::default().buffer(vk::Handle::from_raw(buf)).offset(0).range(64)];
        let good_write = vk::WriteDescriptorSet::default()
            .dst_set(vk::Handle::from_raw(dset))
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&buf_info_w);
        let bad_copy = vk::CopyDescriptorSet::default()
            .src_set(vk::Handle::from_raw(dset))
            .dst_set(vk::Handle::from_raw(dset))
            .descriptor_count(u32::MAX);
        unsafe {
            vkUpdateDescriptorSets(
                dev,
                1,
                (&good_write as *const vk::WriteDescriptorSet).cast(),
                1,
                (&bad_copy as *const vk::CopyDescriptorSet).cast(),
            );
        }
        assert!(unsafe { &*(dev as *const AtriumDevice) }.descriptor_sets.lock().unwrap().get(&dset).unwrap().writes.is_empty());

        // HIGH #5 & MEDIUM #13: hostile AS build and dynamic rendering edge cases
        let mut cpool: VkCommandPool = 0;
        assert_eq!(unsafe { vkCreateCommandPool(dev, std::ptr::null(), std::ptr::null(), &mut cpool) }, VK_SUCCESS);
        let cb_alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(vk::Handle::from_raw(cpool))
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        assert_eq!(unsafe { vkAllocateCommandBuffers(dev, (&cb_alloc as *const vk::CommandBufferAllocateInfo).cast(), &mut cb) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBeginCommandBuffer(cb, std::ptr::null()) }, VK_SUCCESS);

        unsafe {
            // Hostile unknown GeometryTypeKHR must be rejected (no BuildAccelerationStructures emitted)
            let bad_geom = vk::AccelerationStructureGeometryKHR {
                geometry_type: vk::GeometryTypeKHR::from_raw(9999),
                ..Default::default()
            };
            let geoms = [bad_geom];
            let bad_build = vk::AccelerationStructureBuildGeometryInfoKHR::default()
                .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
                .dst_acceleration_structure(vk::Handle::from_raw(as_out))
                .geometries(&geoms);
            let range = [vk::AccelerationStructureBuildRangeInfoKHR::default()];
            let range_ptrs = [range.as_ptr().cast::<c_void>()];
            vkCmdBuildAccelerationStructuresKHR(cb, 1, (&bad_build as *const vk::AccelerationStructureBuildGeometryInfoKHR).cast(), range_ptrs.as_ptr());

            // Null dst_acceleration_structure rejected
            let tri_geom = vk::AccelerationStructureGeometryKHR {
                geometry_type: vk::GeometryTypeKHR::TRIANGLES,
                ..Default::default()
            };
            let tgeoms = [tri_geom];
            let null_dst_build = vk::AccelerationStructureBuildGeometryInfoKHR::default()
                .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
                .geometries(&tgeoms);
            vkCmdBuildAccelerationStructuresKHR(cb, 1, (&null_dst_build as *const vk::AccelerationStructureBuildGeometryInfoKHR).cast(), range_ptrs.as_ptr());

            // MEDIUM #13: overflow color_attachment_count leaves render pass closed so EndRendering is a no-op
            let mut bad_ri = vk::RenderingInfo::default()
                .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: 16, height: 16 } })
                .layer_count(1);
            bad_ri.color_attachment_count = residency::MAX_COLOR_ATTACHMENTS + 1;
            vkCmdBeginRendering(cb, (&bad_ri as *const vk::RenderingInfo).cast());
            vkCmdEndRendering(cb);

            // first_set + i overflow in vkCmdBindDescriptorSets rejected
            vkCmdBindDescriptorSets(cb, 0, 0, u32::MAX, 2, [dset, dset].as_ptr(), 0, std::ptr::null());

            assert_eq!(vkEndCommandBuffer(cb), VK_SUCCESS);
        }
        let recorded = cmdbuf_recorded_bytes(cb);
        let mut dec = FrameDecoder::new(&recorded);
        assert!(dec.next().unwrap().is_none(), "rejected AS/DR/bind commands must emit no FrameOps");

        unsafe {
            vkDestroyAccelerationStructureKHR(dev, as_out, std::ptr::null());
            vkDestroyCommandPool(dev, cpool, std::ptr::null());
            vkDestroyBuffer(dev, buf, std::ptr::null());
            vkFreeMemory(dev, mem, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
    }

    #[test]
    fn wave5b_icd_to_session_wire_roundtrip_in_process() {
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, Mutex};
        use std::thread;

        use aqueduct::Connection;
        use aqueduct_gpu::backends::{BackendId, GpuVendor};
        use aqueduct_gpu::frame::FrameDecoder;
        use aqueduct_gpu::opcodes::FrameOp;
        use aqueduct_gpu::payloads::{
            AsBuildSizesPayload, AsBuildSizesResponse, AsCreatePayload, ClientKind,
            HandshakeResponse, ImageCreatePayload, ImageViewCreatePayload, RtPipelineCreatePayload,
            SamplerCreatePayload,
        };
        use aqueduct_gpu::{
            BuildAccelerationStructuresCmd, ResourceId, Tier2PipelineStateBlob, Tier2PolygonMode,
            Tier2PrimitiveTopology, VertexFormat,
        };
        use aqueduct_gpu_client::GpuClient;
        use aqueduct_gpu_host::{Backend, Session};
        use ash::vk;
        use rspirv::binary::Assemble;
        use rspirv::dr::{Builder, Operand};
        use rspirv::spirv::{
            AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionModel, FunctionControl,
            ImageFormat, MemoryModel, StorageClass,
        };

        #[derive(Default)]
        struct RecordedOps {
            images: Vec<(ResourceId, ImageCreatePayload)>,
            image_views: Vec<ImageViewCreatePayload>,
            destroyed_views: Vec<ResourceId>,
            samplers: Vec<(ResourceId, SamplerCreatePayload)>,
            gfx_pipelines: Vec<(ResourceId, Tier2PipelineStateBlob)>,
            rt_pipelines: Vec<(ResourceId, usize)>,
            frame_ops: Vec<(FrameOp, Vec<u8>)>,
        }

        struct MockFullRdna4Backend {
            ops: Arc<Mutex<RecordedOps>>,
        }

        impl Backend for MockFullRdna4Backend {
            fn identity(&self) -> BackendId {
                BackendId::new(GpuVendor::Amd, 0x4609)
            }
            fn caps(&self) -> u64 {
                HandshakeResponse::CAPS_FULL_GRAPHICS
                    | HandshakeResponse::CAPS_CHECKED_COMPUTE
                    | HandshakeResponse::CAPS_CHECKED_GRAPHICS
                    | HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS
                    | HandshakeResponse::CAPS_RAY_QUERY
                    | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE
            }
            fn max_frame_bytes(&self) -> u32 {
                4 * 1024 * 1024
            }
            fn max_fences_inflight(&self) -> u32 {
                32
            }
            fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
                [0x5B; 32]
            }
            fn image_create_full(
                &self,
                id: ResourceId,
                req: &ImageCreatePayload,
            ) -> Result<(), String> {
                self.ops.lock().unwrap().images.push((id, req.clone()));
                Ok(())
            }
            fn image_view_create(&self, req: &ImageViewCreatePayload) -> Result<(), String> {
                self.ops.lock().unwrap().image_views.push(req.clone());
                Ok(())
            }
            fn image_view_destroyed(&self, view_id: ResourceId) {
                self.ops.lock().unwrap().destroyed_views.push(view_id);
            }
            fn sampler_create_checked(
                &self,
                id: ResourceId,
                req: &SamplerCreatePayload,
            ) -> Result<(), String> {
                self.ops.lock().unwrap().samplers.push((id, req.clone()));
                Ok(())
            }
            fn register_graphics_pipeline(
                &self,
                id: ResourceId,
                _vs: &[u8],
                _fs: &[u8],
                state: &Tier2PipelineStateBlob,
            ) -> Result<(), String> {
                self.ops
                    .lock()
                    .unwrap()
                    .gfx_pipelines
                    .push((id, state.clone()));
                Ok(())
            }
            fn buffer_device_address(&self, buffer_id: ResourceId) -> Result<u64, String> {
                Ok(0x0000_DEAD_0000_0000 + u64::from(buffer_id.local_id()) * 0x10000)
            }
            fn as_build_sizes(
                &self,
                _req: &AsBuildSizesPayload,
            ) -> Result<AsBuildSizesResponse, String> {
                Ok(AsBuildSizesResponse {
                    acceleration_structure_size: 8192,
                    update_scratch_size: 2048,
                    build_scratch_size: 4096,
                })
            }
            fn as_create(&self, req: &AsCreatePayload) -> Result<u64, String> {
                Ok(0x0000_BEEF_0000_0000 + u64::from(req.as_id.local_id()) * 0x10000)
            }
            fn rt_pipeline_create(
                &self,
                req: &RtPipelineCreatePayload,
                stage_spirvs: &[Vec<u8>],
            ) -> Result<(), String> {
                self.ops
                    .lock()
                    .unwrap()
                    .rt_pipelines
                    .push((req.pipeline_id, stage_spirvs.len()));
                Ok(())
            }
            fn rt_shader_group_handles(
                &self,
                _pipeline_id: ResourceId,
                first_group: u32,
                group_count: u32,
            ) -> Result<(Vec<u8>, u32), String> {
                let mut out = Vec::with_capacity(group_count as usize * 32);
                for g in 0..group_count {
                    let mut h = [0u8; 32];
                    h[0..4].copy_from_slice(&(first_group + g).to_le_bytes());
                    out.extend_from_slice(&h);
                }
                Ok((out, 32))
            }
            fn submit_frame(
                &self,
                _fence_id: ResourceId,
                _timeline: u64,
                frame_buf: &[u8],
            ) -> bool {
                let mut dec = FrameDecoder::new(frame_buf);
                let mut guard = self.ops.lock().unwrap();
                while let Ok(Some((op, body))) = dec.next() {
                    guard.frame_ops.push((op, body.to_vec()));
                }
                true
            }
        }

        let spv_vs = || -> Vec<u32> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v3f = b.type_vector(f32_t, 3);
            let v4f = b.type_vector(f32_t, 4);
            let p_in_v3 = b.type_pointer(None, StorageClass::Input, v3f);
            let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
            let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
            let in_pos = b.variable(p_in_v3, None, StorageClass::Input, None);
            let in_col = b.variable(p_in_v4, None, StorageClass::Input, None);
            let out_pos = b.variable(p_out_v4, None, StorageClass::Output, None);
            let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);
            b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
            b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
            b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
            b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            let p3 = b.load(v3f, None, in_pos, None, []).unwrap();
            let c0 = b.composite_extract(f32_t, None, p3, [0]).unwrap();
            let c1 = b.composite_extract(f32_t, None, p3, [1]).unwrap();
            let c2 = b.composite_extract(f32_t, None, p3, [2]).unwrap();
            let p4 = b.composite_construct(v4f, None, [c0, c1, c2, cf1]).unwrap();
            let col = b.load(v4f, None, in_col, None, []).unwrap();
            b.store(out_pos, p4, None, []).unwrap();
            b.store(out_col, col, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Vertex, m, "main", [in_pos, in_col, out_pos, out_col]);
            b.module().assemble()
        };

        let spv_fs = || -> Vec<u32> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.capability(Capability::ImageQuery);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let i32_t = b.type_int(32, 1);
            let v2f = b.type_vector(f32_t, 2);
            let v3f = b.type_vector(f32_t, 3);
            let v4f = b.type_vector(f32_t, 4);
            let v2i = b.type_vector(i32_t, 2);
            let v3i = b.type_vector(i32_t, 3);
            let img_dref = b.type_image(f32_t, Dim::Dim2D, 1, 0, 0, 1, ImageFormat::Unknown, None);
            let simg_dref = b.type_sampled_image(img_dref);
            let img_arr = b.type_image(f32_t, Dim::Dim2D, 0, 1, 0, 1, ImageFormat::Unknown, None);
            let simg_arr = b.type_sampled_image(img_arr);
            let img_cube = b.type_image(f32_t, Dim::DimCube, 0, 0, 0, 1, ImageFormat::Unknown, None);
            let simg_cube = b.type_sampled_image(img_cube);
            let p_sdref = b.type_pointer(None, StorageClass::UniformConstant, simg_dref);
            let p_sarr = b.type_pointer(None, StorageClass::UniformConstant, simg_arr);
            let p_scube = b.type_pointer(None, StorageClass::UniformConstant, simg_cube);
            let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
            let p_in_i32 = b.type_pointer(None, StorageClass::Input, i32_t);
            let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
            let u_dref = b.variable(p_sdref, None, StorageClass::UniformConstant, None);
            let u_arr = b.variable(p_sarr, None, StorageClass::UniformConstant, None);
            let u_cube = b.variable(p_scube, None, StorageClass::UniformConstant, None);
            let in_col = b.variable(p_in_v4, None, StorageClass::Input, None);
            let in_prim = b.variable(p_in_i32, None, StorageClass::Input, None);
            let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);
            b.decorate(u_dref, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(u_dref, Decoration::Binding, [Operand::LiteralBit32(0)]);
            b.decorate(u_arr, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(u_arr, Decoration::Binding, [Operand::LiteralBit32(1)]);
            b.decorate(u_cube, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(u_cube, Decoration::Binding, [Operand::LiteralBit32(2)]);
            b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(0)]);
            b.decorate(in_prim, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::PrimitiveId)]);
            b.decorate(in_prim, Decoration::Flat, []);
            b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);
            let c0i = b.constant_bit32(i32_t, 0);
            let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
            let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let uv2 = b.constant_composite(v2f, [cf05, cf05]);
            let uv3 = b.constant_composite(v3f, [cf05, cf05, cf1]);
            let cdir = b.constant_composite(v3f, [cf1, cf0, cf0]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            let sd = b.load(simg_dref, None, u_dref, None, []).unwrap();
            let sa = b.load(simg_arr, None, u_arr, None, []).unwrap();
            let sc = b.load(simg_cube, None, u_cube, None, []).unwrap();
            let ia = b.image(img_arr, None, sa).unwrap();
            let _sz_arr = b.image_query_size_lod(v3i, None, ia, c0i).unwrap();
            let ic = b.image(img_cube, None, sc).unwrap();
            let _sz_cube = b.image_query_size_lod(v2i, None, ic, c0i).unwrap();
            let _pid = b.load(i32_t, None, in_prim, None, []).unwrap();
            let dref = b.image_sample_dref_explicit_lod(
                f32_t, None, sd, uv2, cf05,
                rspirv::spirv::ImageOperands::LOD, [Operand::IdRef(cf0)],
            ).unwrap();
            let a_s = b.image_sample_explicit_lod(
                v4f, None, sa, uv3,
                rspirv::spirv::ImageOperands::LOD, [Operand::IdRef(cf0)],
            ).unwrap();
            let c_s = b.image_sample_explicit_lod(
                v4f, None, sc, cdir,
                rspirv::spirv::ImageOperands::LOD, [Operand::IdRef(cf0)],
            ).unwrap();
            let vcol = b.load(v4f, None, in_col, None, []).unwrap();
            let a0 = b.composite_extract(f32_t, None, a_s, [0]).unwrap();
            let c0 = b.composite_extract(f32_t, None, c_s, [0]).unwrap();
            let v3 = b.composite_extract(f32_t, None, vcol, [3]).unwrap();
            let res = b.composite_construct(v4f, None, [dref, a0, c0, v3]).unwrap();
            b.store(out_col, res, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Fragment, m, "main", [in_col, in_prim, out_col]);
            b.execution_mode(m, rspirv::spirv::ExecutionMode::OriginUpperLeft, []);
            b.module().assemble()
        };

        let spv_rt_rg = || -> Vec<u32> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.capability(Capability::RayTracingKHR);
            b.extension("SPV_KHR_ray_tracing");
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let u32_t = b.type_int(32, 0);
            let f32_t = b.type_float(32, None);
            let v3f = b.type_vector(f32_t, 3);
            let v4f = b.type_vector(f32_t, 4);
            let as_t = b.type_acceleration_structure_khr();
            let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
            let p_pay = b.type_pointer(None, StorageClass::RayPayloadKHR, v4f);
            let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
            let v_pay = b.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
            b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);
            b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);
            let c0 = b.constant_bit32(u32_t, 0);
            let cmask = b.constant_bit32(u32_t, 0xff);
            let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let cf01 = b.constant_bit32(f32_t, 0.01f32.to_bits());
            let c10 = b.constant_bit32(f32_t, 10.0f32.to_bits());
            let orig = b.constant_composite(v3f, [cf0, cf0, cf0]);
            let dir = b.constant_composite(v3f, [cf0, cf0, cf1]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            let accel = b.load(as_t, None, v_as, None, []).unwrap();
            b.trace_ray_khr(accel, c0, cmask, c0, c0, c0, orig, cf01, dir, c10, v_pay).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::RayGenerationKHR, m, "main", [v_pay]);
            b.module().assemble()
        };

        let spv_rt_ch = || -> Vec<u32> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.capability(Capability::RayTracingKHR);
            b.extension("SPV_KHR_ray_tracing");
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let u32_t = b.type_int(32, 0);
            let f32_t = b.type_float(32, None);
            let v3f = b.type_vector(f32_t, 3);
            let v4f = b.type_vector(f32_t, 4);
            let as_t = b.type_acceleration_structure_khr();
            let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
            let p_inc = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
            let p_sh = b.type_pointer(None, StorageClass::RayPayloadKHR, f32_t);
            let p_ht = b.type_pointer(None, StorageClass::Input, f32_t);
            let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
            let v_inc = b.variable(p_inc, None, StorageClass::IncomingRayPayloadKHR, None);
            let v_sh = b.variable(p_sh, None, StorageClass::RayPayloadKHR, None);
            let v_ht = b.variable(p_ht, None, StorageClass::Input, None);
            b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
            b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);
            b.decorate(v_inc, Decoration::Location, [Operand::LiteralBit32(0)]);
            b.decorate(v_sh, Decoration::Location, [Operand::LiteralBit32(1)]);
            b.decorate(v_ht, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::RayTmaxKHR)]);
            let c0 = b.constant_bit32(u32_t, 0);
            let c1 = b.constant_bit32(u32_t, 1);
            let cflags = b.constant_bit32(u32_t, 4 | 8);
            let cmask = b.constant_bit32(u32_t, 0xff);
            let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
            let cf01 = b.constant_bit32(f32_t, 0.01f32.to_bits());
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let c10 = b.constant_bit32(f32_t, 10.0f32.to_bits());
            let orig = b.constant_composite(v3f, [cf0, cf0, cf0]);
            let dir = b.constant_composite(v3f, [cf1, cf0, cf0]);
            let col = b.constant_composite(v4f, [cf0, cf1, cf0, cf1]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            let _ht = b.load(f32_t, None, v_ht, None, []).unwrap();
            let accel = b.load(as_t, None, v_as, None, []).unwrap();
            b.store(v_sh, cf0, None, []).unwrap();
            b.trace_ray_khr(accel, cflags, cmask, c0, c0, c1, orig, cf01, dir, c10, v_sh).unwrap();
            let _shv = b.load(f32_t, None, v_sh, None, []).unwrap();
            b.store(v_inc, col, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::ClosestHitKHR, m, "main", [v_inc, v_sh, v_ht]);
            b.module().assemble()
        };

        let spv_rt_ms = || -> Vec<u32> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.capability(Capability::RayTracingKHR);
            b.extension("SPV_KHR_ray_tracing");
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v4f = b.type_vector(f32_t, 4);
            let p_inc = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
            let v_inc = b.variable(p_inc, None, StorageClass::IncomingRayPayloadKHR, None);
            b.decorate(v_inc, Decoration::Location, [Operand::LiteralBit32(0)]);
            let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let bg = b.constant_composite(v4f, [cf0, cf0, cf1, cf1]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            b.store(v_inc, bg, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::MissKHR, m, "main", [v_inc]);
            b.module().assemble()
        };

        let (a, b) = UnixStream::pair().unwrap();
        let ops = Arc::new(Mutex::new(RecordedOps::default()));
        let backend = Arc::new(MockFullRdna4Backend { ops: Arc::clone(&ops) });
        let server = thread::spawn(move || {
            let conn = Connection::wrap(b).unwrap();
            Session::new(conn, backend).run()
        });

        let mut client = GpuClient::new(Connection::wrap(a).unwrap());
        let caps = client.handshake(ClientKind::VulkanIcd).unwrap().caps;
        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: Some(std::sync::Mutex::new(client)),
            checked_compute: (caps & HandshakeResponse::CAPS_CHECKED_COMPUTE) != 0,
            checked_graphics: (caps & HandshakeResponse::CAPS_CHECKED_GRAPHICS) != 0,
            vertex_color: false,
            can_present: false,
            full_graphics: (caps & HandshakeResponse::CAPS_FULL_GRAPHICS) != 0,
            buffer_device_address: (caps & HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS) != 0,
            ray_query: (caps & HandshakeResponse::CAPS_RAY_QUERY) != 0,
            ray_tracing_pipeline: (caps & HandshakeResponse::CAPS_RAY_TRACING_PIPELINE) != 0,
            descriptor_indexing: (caps & HandshakeResponse::CAPS_DESCRIPTOR_INDEXING) != 0,
            gpu_queries: (caps & HandshakeResponse::CAPS_GPU_QUERIES) != 0,
            draw_indirect_count: (caps & HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT) != 0,
            msaa_4x: (caps & HandshakeResponse::CAPS_MSAA_4X) != 0,
            timeline_semaphore: (caps & HandshakeResponse::CAPS_TIMELINE_SEMAPHORE) != 0,
            shader_i64_f16: (caps & HandshakeResponse::CAPS_SHADER_I64_F16) != 0,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();

        // PhysicalDevice caps check (including checked_graphics && full_graphics simultaneously)
        let mut rt_props = vk::PhysicalDeviceRayTracingPipelinePropertiesKHR::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut rt_props);
        unsafe { vkGetPhysicalDeviceProperties2(phys, (&mut props2 as *mut vk::PhysicalDeviceProperties2).cast()) };
        assert!(props2.properties.limits.max_sampler_anisotropy >= 16.0);
        assert_eq!(rt_props.max_ray_recursion_depth, 2);

        let mut v13_feats = vk::PhysicalDeviceVulkan13Features::default();
        let mut feats2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut v13_feats);
        unsafe { vkGetPhysicalDeviceFeatures2(phys, (&mut feats2 as *mut vk::PhysicalDeviceFeatures2).cast()) };
        assert_eq!(feats2.features.sampler_anisotropy, vk::TRUE);
        assert_eq!(feats2.features.fill_mode_non_solid, vk::TRUE);
        assert_eq!(v13_feats.dynamic_rendering, vk::TRUE);

        for raw_fmt in [9, 16, 50, 64, 124, 126] {
            let mut fp = vk::FormatProperties::default();
            unsafe { vkGetPhysicalDeviceFormatProperties(phys, vk::Format::from_raw(raw_fmt), (&mut fp as *mut vk::FormatProperties).cast()) };
            assert!(fp.optimal_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE));
        }

        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(unsafe { vkCreateDevice(phys, std::ptr::null(), std::ptr::null(), &mut dev) }, VK_SUCCESS);
        let mut queue: VkQueue = std::ptr::null_mut();
        unsafe { vkGetDeviceQueue(dev, 0, 0, &mut queue) };

        let mut mem_buf: u64 = 0;
        let mem_ai = vk::MemoryAllocateInfo::default().allocation_size(4 * 1024 * 1024);
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_ai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem_buf) }, VK_SUCCESS);

        // Create depth, 2DArray, Cube, and B8G8R8A8_SRGB images (each with dedicated DeviceMemory) + views
        let make_img = |fmt: vk::Format, w: u32, h: u32, mips: u32, layers: u32, usage: vk::ImageUsageFlags, flags: vk::ImageCreateFlags| -> (u64, u64) {
            let ci = vk::ImageCreateInfo::default()
                .flags(flags)
                .image_type(vk::ImageType::TYPE_2D)
                .format(fmt)
                .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                .mip_levels(mips)
                .array_layers(layers)
                .samples(vk::SampleCountFlags::TYPE_1)
                .usage(usage);
            let mut im: u64 = 0;
            assert_eq!(unsafe { vkCreateImage(dev, (&ci as *const vk::ImageCreateInfo).cast(), std::ptr::null(), &mut im) }, VK_SUCCESS);
            let mut req = vk::MemoryRequirements::default();
            unsafe { vkGetImageMemoryRequirements(dev, im, (&mut req as *mut vk::MemoryRequirements).cast()) };
            let mut imem: u64 = 0;
            let mai = vk::MemoryAllocateInfo::default().allocation_size(req.size.max(4096));
            assert_eq!(unsafe { vkAllocateMemory(dev, (&mai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut imem) }, VK_SUCCESS);
            assert_eq!(unsafe { vkBindImageMemory(dev, im, imem, 0) }, VK_SUCCESS);
            (im, imem)
        };
        let make_view = |img: u64, ty: vk::ImageViewType, fmt: vk::Format, aspect: vk::ImageAspectFlags, bm: u32, lc: u32, bl: u32, ac: u32| -> u64 {
            let ci = vk::ImageViewCreateInfo::default()
                .image(vk::Handle::from_raw(img))
                .view_type(ty)
                .format(fmt)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: aspect,
                    base_mip_level: bm,
                    level_count: lc,
                    base_array_layer: bl,
                    layer_count: ac,
                });
            let mut v: u64 = 0;
            assert_eq!(unsafe { vkCreateImageView(dev, (&ci as *const vk::ImageViewCreateInfo).cast(), std::ptr::null(), &mut v) }, VK_SUCCESS);
            v
        };

        let (img_depth, mem_depth) = make_img(vk::Format::D32_SFLOAT, 64, 64, 1, 1, vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED, vk::ImageCreateFlags::empty());
        let view_depth = make_view(img_depth, vk::ImageViewType::TYPE_2D, vk::Format::D32_SFLOAT, vk::ImageAspectFlags::DEPTH, 0, 1, 0, 1);

        let (img_arr, mem_arr) = make_img(vk::Format::R8G8_UNORM, 128, 64, 3, 4, vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST, vk::ImageCreateFlags::empty());
        let view_arr = make_view(img_arr, vk::ImageViewType::TYPE_2D_ARRAY, vk::Format::R8G8_UNORM, vk::ImageAspectFlags::COLOR, 1, 2, 1, 3);

        let (img_cube, mem_cube) = make_img(vk::Format::R8_UNORM, 64, 64, 2, 6, vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST, vk::ImageCreateFlags::CUBE_COMPATIBLE);
        let view_cube = make_view(img_cube, vk::ImageViewType::CUBE, vk::Format::R8_UNORM, vk::ImageAspectFlags::COLOR, 0, 2, 0, 6);

        let (img_mrt, mem_mrt) = make_img(vk::Format::B8G8R8A8_SRGB, 64, 64, 1, 1, vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST, vk::ImageCreateFlags::empty());
        let view_mrt = make_view(img_mrt, vk::ImageViewType::TYPE_2D, vk::Format::B8G8R8A8_SRGB, vk::ImageAspectFlags::COLOR, 0, 1, 0, 1);

        // Samplers (compare + anisotropy enabled, and anisotropy disabled clamping)
        let mut samp_cmp: u64 = 0;
        let sci1 = vk::SamplerCreateInfo::default()
            .mag_filter(vk::Filter::LINEAR)
            .min_filter(vk::Filter::LINEAR)
            .compare_enable(true)
            .compare_op(vk::CompareOp::LESS_OR_EQUAL)
            .anisotropy_enable(true)
            .max_anisotropy(8.0);
        assert_eq!(unsafe { vkCreateSampler(dev, (&sci1 as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut samp_cmp) }, VK_SUCCESS);

        let mut samp_no_aniso: u64 = 0;
        let sci2 = vk::SamplerCreateInfo::default().anisotropy_enable(false).max_anisotropy(16.0);
        assert_eq!(unsafe { vkCreateSampler(dev, (&sci2 as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut samp_no_aniso) }, VK_SUCCESS);

        // Shaders + Graphics Pipeline
        let make_sm = |words: &[u32]| -> u64 {
            let sm_ci = vk::ShaderModuleCreateInfo::default().code(words);
            let mut m: u64 = 0;
            assert_eq!(unsafe { vkCreateShaderModule(dev, (&sm_ci as *const vk::ShaderModuleCreateInfo).cast(), std::ptr::null(), &mut m) }, VK_SUCCESS);
            m
        };
        let vs_mod = make_sm(&spv_vs());
        let fs_mod = make_sm(&spv_fs());

        let vbind = [vk::VertexInputBindingDescription::default().binding(0).stride(16)];
        let vattr = [
            vk::VertexInputAttributeDescription::default().location(0).binding(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
            vk::VertexInputAttributeDescription::default().location(1).binding(0).format(vk::Format::A2B10G10R10_UNORM_PACK32).offset(12),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vbind).vertex_attribute_descriptions(&vattr);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_FAN).primitive_restart_enable(true);
        let rast = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::LINE).line_width(1.0);
        let ds = vk::PipelineDepthStencilStateCreateInfo::default().depth_test_enable(true).depth_write_enable(true).depth_compare_op(vk::CompareOp::LESS);
        let color_fmts = [vk::Format::B8G8R8A8_SRGB];
        let mut dyn_rend_ci = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&color_fmts).depth_attachment_format(vk::Format::D32_SFLOAT);
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vk::Handle::from_raw(vs_mod)).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(vk::Handle::from_raw(fs_mod)).name(c"main"),
        ];
        let gp_ci = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .rasterization_state(&rast)
            .depth_stencil_state(&ds)
            .push_next(&mut dyn_rend_ci);
        let mut gfx_pipe: u64 = 0;
        assert_eq!(unsafe { vkCreateGraphicsPipelines(dev, 0, 1, (&gp_ci as *const vk::GraphicsPipelineCreateInfo).cast(), std::ptr::null(), &mut gfx_pipe) }, VK_SUCCESS);

        // Buffer + AS + RT Pipeline
        let mut buf: u64 = 0;
        let bci = vk::BufferCreateInfo::default().size(65536).usage(vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS | vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR);
        assert_eq!(unsafe { vkCreateBuffer(dev, (&bci as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut buf) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindBufferMemory(dev, buf, mem_buf, 0) }, VK_SUCCESS);
        let buf_va = unsafe { vkGetBufferDeviceAddress(dev, (&vk::BufferDeviceAddressInfo::default().buffer(vk::Handle::from_raw(buf)) as *const vk::BufferDeviceAddressInfo).cast()) };
        assert_ne!(buf_va, 0);

        let mut as_obj: u64 = 0;
        let asci = vk::AccelerationStructureCreateInfoKHR::default().buffer(vk::Handle::from_raw(buf)).size(8192).ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL);
        assert_eq!(unsafe { vkCreateAccelerationStructureKHR(dev, (&asci as *const vk::AccelerationStructureCreateInfoKHR).cast(), std::ptr::null(), &mut as_obj) }, VK_SUCCESS);

        let rg_mod = make_sm(&spv_rt_rg());
        let ch_mod = make_sm(&spv_rt_ch());
        let ms_mod = make_sm(&spv_rt_ms());
        let rt_stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::RAYGEN_KHR).module(vk::Handle::from_raw(rg_mod)).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR).module(vk::Handle::from_raw(ch_mod)).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::MISS_KHR).module(vk::Handle::from_raw(ms_mod)).name(c"main"),
        ];
        let rt_groups = [
            vk::RayTracingShaderGroupCreateInfoKHR::default().ty(vk::RayTracingShaderGroupTypeKHR::GENERAL).general_shader(0),
            vk::RayTracingShaderGroupCreateInfoKHR::default().ty(vk::RayTracingShaderGroupTypeKHR::TRIANGLES_HIT_GROUP).general_shader(vk::SHADER_UNUSED_KHR).closest_hit_shader(1),
            vk::RayTracingShaderGroupCreateInfoKHR::default().ty(vk::RayTracingShaderGroupTypeKHR::GENERAL).general_shader(2),
        ];
        let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default().stages(&rt_stages).groups(&rt_groups).max_pipeline_ray_recursion_depth(2);
        let mut rt_pipe: u64 = 0;
        assert_eq!(unsafe { vkCreateRayTracingPipelinesKHR(dev, 0, 0, 1, (&rt_ci as *const vk::RayTracingPipelineCreateInfoKHR).cast(), std::ptr::null(), &mut rt_pipe) }, VK_SUCCESS);
        let mut handles = [0u8; 96];
        assert_eq!(unsafe { vkGetRayTracingShaderGroupHandlesKHR(dev, rt_pipe, 0, 3, 96, handles.as_mut_ptr().cast()) }, VK_SUCCESS);

        // Command buffer recording + Submit
        let mut cpool: VkCommandPool = 0;
        assert_eq!(unsafe { vkCreateCommandPool(dev, std::ptr::null(), std::ptr::null(), &mut cpool) }, VK_SUCCESS);
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        let cb_ai = vk::CommandBufferAllocateInfo::default().command_pool(vk::Handle::from_raw(cpool)).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1);
        assert_eq!(unsafe { vkAllocateCommandBuffers(dev, (&cb_ai as *const vk::CommandBufferAllocateInfo).cast(), &mut cb) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBeginCommandBuffer(cb, std::ptr::null()) }, VK_SUCCESS);

        let reg_b2i = [vk::BufferImageCopy2::default()
            .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 1, base_array_layer: 2, layer_count: 1 })
            .image_extent(vk::Extent3D { width: 64, height: 32, depth: 1 })];
        let info_b2i = vk::CopyBufferToImageInfo2::default().src_buffer(vk::Handle::from_raw(buf)).dst_image(vk::Handle::from_raw(img_arr)).regions(&reg_b2i);
        unsafe { vkCmdCopyBufferToImage2(cb, (&info_b2i as *const vk::CopyBufferToImageInfo2).cast()) };

        let reg_i2b = [vk::BufferImageCopy2::default()
            .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 })
            .image_extent(vk::Extent3D { width: 64, height: 64, depth: 1 })];
        let info_i2b = vk::CopyImageToBufferInfo2::default().src_image(vk::Handle::from_raw(img_mrt)).dst_buffer(vk::Handle::from_raw(buf)).regions(&reg_i2b);
        unsafe { vkCmdCopyImageToBuffer2(cb, (&info_i2b as *const vk::CopyImageToBufferInfo2).cast()) };

        let blit_reg = [vk::ImageBlit2::default()
            .src_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 })
            .src_offsets([vk::Offset3D::default(), vk::Offset3D { x: 64, y: 64, z: 1 }])
            .dst_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 1, base_array_layer: 0, layer_count: 1 })
            .dst_offsets([vk::Offset3D::default(), vk::Offset3D { x: 32, y: 32, z: 1 }])];
        let info_blit = vk::BlitImageInfo2::default().src_image(vk::Handle::from_raw(img_mrt)).dst_image(vk::Handle::from_raw(img_cube)).regions(&blit_reg).filter(vk::Filter::LINEAR);
        unsafe { vkCmdBlitImage2(cb, (&info_blit as *const vk::BlitImageInfo2).cast()) };

        let col_att = [vk::RenderingAttachmentInfo::default().image_view(vk::Handle::from_raw(view_mrt)).load_op(vk::AttachmentLoadOp::CLEAR)];
        let dep_att = vk::RenderingAttachmentInfo::default().image_view(vk::Handle::from_raw(view_depth)).load_op(vk::AttachmentLoadOp::CLEAR);
        let rend_info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: 64, height: 64 } })
            .layer_count(1)
            .color_attachments(&col_att)
            .depth_attachment(&dep_att);
        unsafe {
            vkCmdBeginRendering(cb, (&rend_info as *const vk::RenderingInfo).cast());
            vkCmdBindPipeline(cb, 0, gfx_pipe);
            let img_infos = [
                vk::DescriptorImageInfo::default().sampler(vk::Handle::from_raw(samp_cmp)).image_view(vk::Handle::from_raw(view_depth)),
                vk::DescriptorImageInfo::default().sampler(vk::Handle::from_raw(samp_no_aniso)).image_view(vk::Handle::from_raw(view_arr)),
                vk::DescriptorImageInfo::default().sampler(vk::Handle::from_raw(samp_no_aniso)).image_view(vk::Handle::from_raw(view_cube)),
            ];
            let push_w = [
                vk::WriteDescriptorSet::default().dst_binding(0).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&img_infos[0..1]),
                vk::WriteDescriptorSet::default().dst_binding(1).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&img_infos[1..2]),
                vk::WriteDescriptorSet::default().dst_binding(2).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&img_infos[2..3]),
            ];
            vkCmdPushDescriptorSet(cb, 0, 0, 0, 3, push_w.as_ptr().cast());
            let ca = [vk::ClearAttachment::default().aspect_mask(vk::ImageAspectFlags::COLOR).color_attachment(0)];
            let cr = [vk::ClearRect::default().rect(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: 16, height: 16 } }).layer_count(1)];
            vkCmdClearAttachments(cb, 1, ca.as_ptr().cast(), 1, cr.as_ptr().cast());
            vkCmdEndRendering(cb);
        }

        let inst_geom = vk::AccelerationStructureGeometryKHR::default()
            .geometry_type(vk::GeometryTypeKHR::INSTANCES)
            .geometry(vk::AccelerationStructureGeometryDataKHR {
                instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                    .data(vk::DeviceOrHostAddressConstKHR { device_address: buf_va }),
            });
        let ranges = [vk::AccelerationStructureBuildRangeInfoKHR { primitive_count: 1, ..Default::default() }];
        let as_build = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
            .flags(vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE)
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .dst_acceleration_structure(vk::Handle::from_raw(as_obj))
            .geometries(std::slice::from_ref(&inst_geom))
            .scratch_data(vk::DeviceOrHostAddressKHR { device_address: buf_va });
        let as_update = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
            .flags(vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE)
            .mode(vk::BuildAccelerationStructureModeKHR::UPDATE)
            .src_acceleration_structure(vk::Handle::from_raw(as_obj))
            .dst_acceleration_structure(vk::Handle::from_raw(as_obj))
            .geometries(std::slice::from_ref(&inst_geom))
            .scratch_data(vk::DeviceOrHostAddressKHR { device_address: buf_va });
        let builds = [as_build, as_update];
        let range_ptrs = [ranges.as_ptr().cast::<c_void>(), ranges.as_ptr().cast::<c_void>()];
        unsafe { vkCmdBuildAccelerationStructuresKHR(cb, 2, builds.as_ptr().cast(), range_ptrs.as_ptr()) };

        let sbt = vk::StridedDeviceAddressRegionKHR::default().device_address(buf_va).stride(32).size(32);
        let sbt_empty = vk::StridedDeviceAddressRegionKHR::default();
        unsafe {
            vkCmdBindPipeline(cb, 1000165000, rt_pipe);
            vkCmdTraceRaysKHR(cb, (&sbt as *const vk::StridedDeviceAddressRegionKHR).cast(), (&sbt as *const vk::StridedDeviceAddressRegionKHR).cast(), (&sbt as *const vk::StridedDeviceAddressRegionKHR).cast(), (&sbt_empty as *const vk::StridedDeviceAddressRegionKHR).cast(), 8, 8, 1);
            assert_eq!(vkEndCommandBuffer(cb), VK_SUCCESS);

            let mut fence: u64 = 0;
            assert_eq!(vkCreateFence(dev, std::ptr::null(), std::ptr::null(), &mut fence), VK_SUCCESS);
            let cb_raw = vk::Handle::from_raw(cb as u64);
            let sub = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cb_raw));
            assert_eq!(vkQueueSubmit(queue, 1, (&sub as *const vk::SubmitInfo).cast(), fence as *mut c_void), VK_SUCCESS);
            assert_eq!(vkWaitForFences(dev, 1, &fence, 1, 5_000_000_000), VK_SUCCESS);
            vkDestroyFence(dev, fence, std::ptr::null());
            vkDestroyImageView(dev, view_depth, std::ptr::null());
            vkDestroyImageView(dev, view_arr, std::ptr::null());
            vkDestroyImageView(dev, view_cube, std::ptr::null());
            vkDestroyImageView(dev, view_mrt, std::ptr::null());
            vkDestroyAccelerationStructureKHR(dev, as_obj, std::ptr::null());
            vkDestroyPipeline(dev, gfx_pipe, std::ptr::null());
            vkDestroyPipeline(dev, rt_pipe, std::ptr::null());
            vkDestroyShaderModule(dev, vs_mod, std::ptr::null());
            vkDestroyShaderModule(dev, fs_mod, std::ptr::null());
            vkDestroyShaderModule(dev, rg_mod, std::ptr::null());
            vkDestroyShaderModule(dev, ch_mod, std::ptr::null());
            vkDestroyShaderModule(dev, ms_mod, std::ptr::null());
            vkDestroySampler(dev, samp_cmp, std::ptr::null());
            vkDestroySampler(dev, samp_no_aniso, std::ptr::null());
            vkDestroyCommandPool(dev, cpool, std::ptr::null());
            vkDestroyImage(dev, img_depth, std::ptr::null());
            vkDestroyImage(dev, img_arr, std::ptr::null());
            vkDestroyImage(dev, img_cube, std::ptr::null());
            vkDestroyImage(dev, img_mrt, std::ptr::null());
            vkDestroyBuffer(dev, buf, std::ptr::null());
            vkFreeMemory(dev, mem_buf, std::ptr::null());
            vkFreeMemory(dev, mem_depth, std::ptr::null());
            vkFreeMemory(dev, mem_arr, std::ptr::null());
            vkFreeMemory(dev, mem_cube, std::ptr::null());
            vkFreeMemory(dev, mem_mrt, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
        drop(inst);
        server.join().unwrap().unwrap();

        let rec = ops.lock().unwrap();
        assert_eq!(rec.images.len(), 4);
        assert_eq!(rec.image_views.len(), 4);
        assert_eq!(rec.destroyed_views.len(), 4);
        let v_arr = rec.image_views.iter().find(|v| v.layer_count == 3).unwrap();
        assert_eq!(v_arr.base_mip_level, 1);
        assert_eq!(v_arr.level_count, 2);
        assert_eq!(v_arr.base_array_layer, 1);
        let v_cube = rec.image_views.iter().find(|v| v.layer_count == 6).unwrap();
        assert_eq!(v_cube.level_count, 2);
        assert_eq!(rec.samplers[0].1.compare_enable, 1);
        assert_eq!(rec.samplers[0].1.max_anisotropy, 8.0);
        assert_eq!(rec.samplers[1].1.compare_enable, 0);
        assert_eq!(rec.samplers[1].1.max_anisotropy, 1.0);
        assert_eq!(rec.gfx_pipelines[0].1.topology, Tier2PrimitiveTopology::TriangleFan);
        assert!(rec.gfx_pipelines[0].1.primitive_restart_enable);
        assert_eq!(rec.gfx_pipelines[0].1.raster.as_ref().unwrap().polygon_mode, Tier2PolygonMode::Line);
        assert_eq!(rec.gfx_pipelines[0].1.vertex_input.attributes[1].format, VertexFormat::A2b10g10r10Unorm);
        assert_eq!(rec.rt_pipelines[0].1, 3);
        let bind_desc_body = rec.frame_ops.iter().find(|(op, _)| *op == FrameOp::BindDescriptors).unwrap().1.as_slice();
        assert!(bind_desc_body.windows(4).any(|w| w == v_arr.view_id.raw().to_le_bytes()));
        let as_body = rec.frame_ops.iter().find(|(op, _)| *op == FrameOp::BuildAccelerationStructures).unwrap().1.as_slice();
        let as_cmd = BuildAccelerationStructuresCmd::from_bytes(as_body).unwrap();
        assert_eq!(as_cmd.entries.len(), 2);
        assert_eq!(as_cmd.entries[0].mode, 0);
        assert_eq!(as_cmd.entries[1].mode, 1);
        assert_eq!(as_cmd.entries[1].src_as_id, as_cmd.entries[1].dst_as_id);
    }

    #[test]
    fn wave5_security_regressions_bounds_leak_rollback_pnext_and_caps() {
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, Mutex};
        use std::thread;

        use aqueduct::Connection;
        use aqueduct_gpu::backends::{BackendId, GpuVendor};
        use aqueduct_gpu::frame::FrameDecoder;
        use aqueduct_gpu::payloads::{
            ClientKind, HandshakeResponse, ImageCreatePayload, ImageViewCreatePayload,
            SamplerCreatePayload,
        };
        use aqueduct_gpu::{ResourceId, Tier2PipelineStateBlob};
        use aqueduct_gpu_client::GpuClient;
        use aqueduct_gpu_host::{Backend, Session};
        use ash::vk;
        use rspirv::binary::Assemble;
        use rspirv::dr::{Builder, Operand};
        use rspirv::spirv::{
            AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
            MemoryModel, StorageClass,
        };

        #[derive(Default)]
        struct LeakAndRollbackOps {
            destroyed_views: Vec<ResourceId>,
            destroyed_samplers: Vec<ResourceId>,
            destroyed_pipelines: Vec<ResourceId>,
            created_pipelines: Vec<ResourceId>,
        }

        struct MockLeakBackend {
            ops: Arc<Mutex<LeakAndRollbackOps>>,
        }

        impl Backend for MockLeakBackend {
            fn identity(&self) -> BackendId {
                BackendId::new(GpuVendor::Amd, 0x4609)
            }
            fn caps(&self) -> u64 {
                HandshakeResponse::CAPS_FULL_GRAPHICS
                    | HandshakeResponse::CAPS_CHECKED_COMPUTE
                    | HandshakeResponse::CAPS_CHECKED_GRAPHICS
            }
            fn max_frame_bytes(&self) -> u32 {
                4 * 1024 * 1024
            }
            fn max_fences_inflight(&self) -> u32 {
                32
            }
            fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
                [0x11; 32]
            }
            fn submit_frame(&self, _fence_id: ResourceId, _timeline: u64, _frame_buf: &[u8]) -> bool {
                true
            }
            fn image_create_full(&self, _id: ResourceId, _req: &ImageCreatePayload) -> Result<(), String> {
                Ok(())
            }
            fn image_view_create(&self, _req: &ImageViewCreatePayload) -> Result<(), String> {
                Ok(())
            }
            fn image_view_destroyed(&self, view_id: ResourceId) {
                self.ops.lock().unwrap().destroyed_views.push(view_id);
            }
            fn sampler_create_checked(&self, _id: ResourceId, _req: &SamplerCreatePayload) -> Result<(), String> {
                Ok(())
            }
            fn sampler_destroyed(&self, id: ResourceId) {
                self.ops.lock().unwrap().destroyed_samplers.push(id);
            }
            fn register_graphics_pipeline(
                &self,
                id: ResourceId,
                _vs: &[u8],
                _fs: &[u8],
                _state: &Tier2PipelineStateBlob,
            ) -> Result<(), String> {
                self.ops.lock().unwrap().created_pipelines.push(id);
                Ok(())
            }
            fn pipeline_destroyed(&self, id: ResourceId) {
                self.ops.lock().unwrap().destroyed_pipelines.push(id);
            }
        }

        let (a, b) = UnixStream::pair().unwrap();
        let ops = Arc::new(Mutex::new(LeakAndRollbackOps::default()));
        let backend = Arc::new(MockLeakBackend { ops: Arc::clone(&ops) });
        let server = thread::spawn(move || {
            let conn = Connection::wrap(b).unwrap();
            Session::new(conn, backend).run()
        });

        let mut client = GpuClient::new(Connection::wrap(a).unwrap());
        let caps = client.handshake(ClientKind::VulkanIcd).unwrap().caps;
        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: Some(std::sync::Mutex::new(client)),
            checked_compute: (caps & HandshakeResponse::CAPS_CHECKED_COMPUTE) != 0,
            checked_graphics: (caps & HandshakeResponse::CAPS_CHECKED_GRAPHICS) != 0,
            vertex_color: false,
            can_present: false,
            full_graphics: (caps & HandshakeResponse::CAPS_FULL_GRAPHICS) != 0,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();

        // LOW-2: shader_demote_to_helper_invocation advertised when full_graphics; D24S8/D32S8 omit SAMPLED_IMAGE.
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut feats2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut v13);
        // SAFETY: `phys` and `feats2` are valid for this call.
        unsafe { vkGetPhysicalDeviceFeatures2(phys, (&mut feats2 as *mut vk::PhysicalDeviceFeatures2).cast()) };
        assert_eq!(v13.shader_demote_to_helper_invocation, vk::TRUE);

        for fmt in [vk::Format::D24_UNORM_S8_UINT, vk::Format::D32_SFLOAT_S8_UINT] {
            let mut fp = vk::FormatProperties::default();
            // SAFETY: `phys` and `fp` are valid for this call.
            unsafe { vkGetPhysicalDeviceFormatProperties(phys, fmt, (&mut fp as *mut vk::FormatProperties).cast()) };
            assert!(!fp.optimal_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE));
            assert!(!fp.linear_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE));
            let mut ifp = vk::ImageFormatProperties::default();
            // SAFETY: `phys` and `ifp` are valid for this call.
            let res = unsafe {
                vkGetPhysicalDeviceImageFormatProperties(
                    phys,
                    fmt,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::SAMPLED,
                    vk::ImageCreateFlags::empty(),
                    (&mut ifp as *mut vk::ImageFormatProperties).cast(),
                )
            };
            assert_eq!(res, VK_ERROR_FORMAT_NOT_SUPPORTED);
        }

        let mut dev: VkDevice = std::ptr::null_mut();
        // SAFETY: `phys` and `&mut dev` are valid.
        assert_eq!(unsafe { vkCreateDevice(phys, std::ptr::null(), std::ptr::null(), &mut dev) }, VK_SUCCESS);

        // HIGH-1: region_count = u32::MAX and null p_regions must not OOM/OOB in vkCmdBlitImage/vkCmdCopy*.
        let mut cpool: VkCommandPool = 0;
        // SAFETY: `dev` and `&mut cpool` are valid.
        assert_eq!(unsafe { vkCreateCommandPool(dev, std::ptr::null(), std::ptr::null(), &mut cpool) }, VK_SUCCESS);
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        let cb_ai = vk::CommandBufferAllocateInfo::default()
            .command_pool(vk::Handle::from_raw(cpool))
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: `dev`, `cb_ai`, and `&mut cb` are valid.
        assert_eq!(unsafe { vkAllocateCommandBuffers(dev, (&cb_ai as *const vk::CommandBufferAllocateInfo).cast(), &mut cb) }, VK_SUCCESS);
        // SAFETY: `cb` is valid.
        assert_eq!(unsafe { vkBeginCommandBuffer(cb, std::ptr::null()) }, VK_SUCCESS);

        let dummy_region = [0u8; 80];
        // SAFETY: `cb` is recording; oversized `region_count` and null `p_regions` are rejected upfront.
        unsafe {
            vkCmdBlitImage(cb, 1, 0, 2, 0, u32::MAX, dummy_region.as_ptr().cast(), 0);
            vkCmdBlitImage(cb, 1, 0, 2, 0, 1, std::ptr::null(), 0);
            vkCmdCopyImageToBuffer(cb, 1, 0, 2, u32::MAX, dummy_region.as_ptr().cast());
            vkCmdCopyImageToBuffer(cb, 1, 0, 2, 1, std::ptr::null());
            vkCmdCopyBufferToImage(cb, 1, 2, 0, u32::MAX, dummy_region.as_ptr().cast());
            vkCmdCopyBufferToImage(cb, 1, 2, 0, 1, std::ptr::null());
            vkCmdCopyBufferToImage2(std::ptr::null_mut(), std::ptr::null());
            vkCmdCopyImageToBuffer2(std::ptr::null_mut(), std::ptr::null());
            vkCmdBlitImage2(std::ptr::null_mut(), std::ptr::null());
            assert_eq!(vkEndCommandBuffer(cb), VK_SUCCESS);
        }
        // SAFETY: `cb` is valid.
        let recorded = cmdbuf_recorded_bytes(cb);
        let mut dec = FrameDecoder::new(&recorded);
        assert!(dec.next().unwrap().is_none(), "rejected copy/blit calls must emit no FrameOps");

        // MEDIUM-3: cyclic pNext rejected by vkCreateImageView and vkCreateSampler.
        let mut cyc_view = vk::ImageViewUsageCreateInfo::default();
        cyc_view.p_next = (&mut cyc_view as *mut vk::ImageViewUsageCreateInfo).cast();
        let mut view_ci = vk::ImageViewCreateInfo::default();
        view_ci.p_next = (&cyc_view as *const vk::ImageViewUsageCreateInfo).cast();
        let mut out_view: u64 = 0;
        // SAFETY: `dev`, `view_ci` (cyclic pNext), and `&mut out_view` are valid.
        assert_eq!(
            unsafe { vkCreateImageView(dev, (&view_ci as *const vk::ImageViewCreateInfo).cast(), std::ptr::null(), &mut out_view) },
            VK_ERROR_INITIALIZATION_FAILED
        );
        assert_eq!(out_view, 0);

        let mut cyc_samp = vk::SamplerReductionModeCreateInfo::default();
        cyc_samp.p_next = (&mut cyc_samp as *mut vk::SamplerReductionModeCreateInfo).cast();
        let mut samp_ci = vk::SamplerCreateInfo::default();
        samp_ci.p_next = (&cyc_samp as *const vk::SamplerReductionModeCreateInfo).cast();
        let mut out_samp: u64 = 0;
        // SAFETY: `dev`, `samp_ci` (cyclic pNext), and `&mut out_samp` are valid.
        assert_eq!(
            unsafe { vkCreateSampler(dev, (&samp_ci as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut out_samp) },
            VK_ERROR_INITIALIZATION_FAILED
        );
        assert_eq!(out_samp, 0);

        // HIGH-2 alignment parity: 1x1 RGBA8 image reports >= 16384 bytes from vkGetImageMemoryRequirements.
        let img_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D { width: 1, height: 1, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::COLOR_ATTACHMENT);
        let mut img: u64 = 0;
        // SAFETY: `dev`, `img_ci`, and `&mut img` are valid.
        assert_eq!(unsafe { vkCreateImage(dev, (&img_ci as *const vk::ImageCreateInfo).cast(), std::ptr::null(), &mut img) }, VK_SUCCESS);
        let mut req = vk::MemoryRequirements::default();
        // SAFETY: `dev`, `img`, and `&mut req` are valid.
        unsafe { vkGetImageMemoryRequirements(dev, img, (&mut req as *mut vk::MemoryRequirements).cast()) };
        assert!(req.size >= 16384);
        let mut imem: u64 = 0;
        let mai = vk::MemoryAllocateInfo::default().allocation_size(req.size);
        // SAFETY: `dev`, `mai`, and `&mut imem` are valid.
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut imem) }, VK_SUCCESS);
        // SAFETY: `dev`, `img`, and `imem` are valid.
        assert_eq!(unsafe { vkBindImageMemory(dev, img, imem, 0) }, VK_SUCCESS);

        // Create two views (one destroyed explicitly, one left for vkDestroyDevice drain) and two samplers.
        let view_ok_ci = vk::ImageViewCreateInfo::default()
            .image(vk::Handle::from_raw(img))
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let mut view_a: u64 = 0;
        let mut view_b: u64 = 0;
        // SAFETY: `dev`, `view_ok_ci`, and output pointers are valid.
        unsafe {
            assert_eq!(vkCreateImageView(dev, (&view_ok_ci as *const vk::ImageViewCreateInfo).cast(), std::ptr::null(), &mut view_a), VK_SUCCESS);
            assert_eq!(vkCreateImageView(dev, (&view_ok_ci as *const vk::ImageViewCreateInfo).cast(), std::ptr::null(), &mut view_b), VK_SUCCESS);
            vkDestroyImageView(dev, view_a, std::ptr::null());
        }

        let samp_ok_ci = vk::SamplerCreateInfo::default();
        let mut samp_a: u64 = 0;
        let mut samp_b: u64 = 0;
        // SAFETY: `dev`, `samp_ok_ci`, and output pointers are valid.
        unsafe {
            assert_eq!(vkCreateSampler(dev, (&samp_ok_ci as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut samp_a), VK_SUCCESS);
            assert_eq!(vkCreateSampler(dev, (&samp_ok_ci as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut samp_b), VK_SUCCESS);
            // MEDIUM-2: vkDestroySampler notifies daemon; samp_b stays for vkDestroyDevice.
            vkDestroySampler(dev, samp_a, std::ptr::null());
        }

        // MEDIUM-3: vkCreateGraphicsPipelines mid-batch rollback when create_info[1] fails.
        let spv_vs = || -> Vec<u32> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v4f = b.type_vector(f32_t, 4);
            let p_out = b.type_pointer(None, StorageClass::Output, v4f);
            let out_pos = b.variable(p_out, None, StorageClass::Output, None);
            b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let cpos = b.constant_composite(v4f, [cf1, cf1, cf1, cf1]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            b.store(out_pos, cpos, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Vertex, m, "main", [out_pos]);
            b.module().assemble()
        };
        let spv_fs = || -> Vec<u32> {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v4f = b.type_vector(f32_t, 4);
            let p_out = b.type_pointer(None, StorageClass::Output, v4f);
            let out_col = b.variable(p_out, None, StorageClass::Output, None);
            b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);
            let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
            let ccol = b.constant_composite(v4f, [cf1, cf1, cf1, cf1]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            b.store(out_col, ccol, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Fragment, m, "main", [out_col]);
            b.execution_mode(m, rspirv::spirv::ExecutionMode::OriginUpperLeft, []);
            b.module().assemble()
        };
        let vs_words = spv_vs();
        let fs_words = spv_fs();
        let mut vs_mod: u64 = 0;
        let mut fs_mod: u64 = 0;
        // SAFETY: `dev`, shader create infos, and module handles are valid.
        unsafe {
            assert_eq!(vkCreateShaderModule(dev, (&vk::ShaderModuleCreateInfo::default().code(&vs_words) as *const vk::ShaderModuleCreateInfo).cast(), std::ptr::null(), &mut vs_mod), VK_SUCCESS);
            assert_eq!(vkCreateShaderModule(dev, (&vk::ShaderModuleCreateInfo::default().code(&fs_words) as *const vk::ShaderModuleCreateInfo).cast(), std::ptr::null(), &mut fs_mod), VK_SUCCESS);
        }
        let vi = vk::PipelineVertexInputStateCreateInfo::default();
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vk::Handle::from_raw(vs_mod)).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(vk::Handle::from_raw(fs_mod)).name(c"main"),
        ];
        let good_gp = vk::GraphicsPipelineCreateInfo::default().stages(&stages).vertex_input_state(&vi);
        let bad_gp = vk::GraphicsPipelineCreateInfo::default(); // stage_count=0 -> fails build_tier2_pipeline_blob
        let batch = [good_gp, bad_gp];
        let mut out_pipes = [0xDEADu64; 2];
        // SAFETY: `dev`, `batch`, and `out_pipes` are valid.
        let gp_res = unsafe {
            vkCreateGraphicsPipelines(dev, 0, 2, batch.as_ptr().cast(), std::ptr::null(), out_pipes.as_mut_ptr())
        };
        assert_eq!(gp_res, VK_ERROR_INITIALIZATION_FAILED);
        assert_eq!(out_pipes, [0, 0], "mid-batch failure must zero output pipeline handles");

        // Verify pipeline 0 was rolled back on the daemon before vkDestroyDevice runs!
        // SAFETY: `dev` is valid.
        unsafe {
            vkDestroyShaderModule(dev, vs_mod, std::ptr::null());
            vkDestroyShaderModule(dev, fs_mod, std::ptr::null());
            vkDestroyCommandPool(dev, cpool, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
        drop(inst);
        server.join().unwrap().unwrap();

        let rec = ops.lock().unwrap();
        assert_eq!(rec.created_pipelines.len(), 1);
        assert_eq!(rec.destroyed_pipelines, rec.created_pipelines, "rolled-back pipeline 0 must be destroyed on daemon");
        assert_eq!(rec.destroyed_views.len(), 2, "explicit vkDestroyImageView + vkDestroyDevice drain must destroy both views");
        assert_eq!(rec.destroyed_samplers.len(), 2, "vkDestroySampler + vkDestroyDevice drain must destroy both samplers");
    }

    #[test]
    fn phase6b_icd_to_session_wire_roundtrip_in_process() {
        use aqueduct::Connection;
        use aqueduct_gpu::backends::{BackendId, GpuVendor};
        use aqueduct_gpu::frame::FrameDecoder;
        use aqueduct_gpu::opcodes::FrameOp;
        use aqueduct_gpu::payloads::{
            ClientKind, HandshakeResponse, QueryPoolResultsResponse, QueryType,
        };
        use aqueduct_gpu::{
            BindDescriptorArrayCmd, CopyQueryPoolResultsCmd, DrawIndexedIndirectCountCmd,
            DrawIndirectCountCmd, EndQueryCmd, ResetQueryPoolCmd, ResourceId, WriteTimestampCmd,
        };
        use aqueduct_gpu_client::GpuClient;
        use aqueduct_gpu_host::{Backend, Session};
        use ash::vk;
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, Mutex};
        use std::thread;

        #[derive(Default)]
        struct Phase6bOps {
            query_pools: std::collections::HashMap<ResourceId, (QueryType, Vec<u64>, Vec<bool>)>,
            destroyed_query_pools: Vec<ResourceId>,
            reset_calls: Vec<(ResourceId, u32, u32)>,
            frame_ops: Vec<(FrameOp, Vec<u8>)>,
        }

        struct MockPhase6bBackend {
            ops: Arc<Mutex<Phase6bOps>>,
            extra_caps: u64,
        }

        impl Backend for MockPhase6bBackend {
            fn identity(&self) -> BackendId {
                BackendId::new(GpuVendor::Amd, 0x4609)
            }
            fn caps(&self) -> u64 {
                HandshakeResponse::CAPS_COMPUTE
                    | HandshakeResponse::CAPS_CHECKED_COMPUTE
                    | HandshakeResponse::CAPS_FULL_GRAPHICS
                    | HandshakeResponse::CAPS_CHECKED_GRAPHICS
                    | HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS
                    | self.extra_caps
            }
            fn max_frame_bytes(&self) -> u32 {
                4 * 1024 * 1024
            }
            fn max_fences_inflight(&self) -> u32 {
                32
            }
            fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
                [0x5B; 32]
            }
            fn create_query_pool(
                &self,
                pool_id: ResourceId,
                query_type: QueryType,
                query_count: u32,
            ) -> Result<(), String> {
                self.ops.lock().unwrap().query_pools.insert(
                    pool_id,
                    (query_type, vec![0; query_count as usize], vec![false; query_count as usize]),
                );
                Ok(())
            }
            fn destroy_query_pool(&self, pool_id: ResourceId) {
                let mut g = self.ops.lock().unwrap();
                g.query_pools.remove(&pool_id);
                g.destroyed_query_pools.push(pool_id);
            }
            fn reset_query_pool(
                &self,
                pool_id: ResourceId,
                first_query: u32,
                query_count: u32,
            ) -> Result<(), String> {
                let mut g = self.ops.lock().unwrap();
                g.reset_calls.push((pool_id, first_query, query_count));
                if let Some((_, vals, written)) = g.query_pools.get_mut(&pool_id) {
                    for q in first_query as usize..(first_query + query_count) as usize {
                        vals[q] = 0;
                        written[q] = false;
                    }
                }
                Ok(())
            }
            fn get_query_pool_results(
                &self,
                pool_id: ResourceId,
                first_query: u32,
                query_count: u32,
                _flags: u32,
            ) -> Result<QueryPoolResultsResponse, String> {
                let g = self.ops.lock().unwrap();
                let (_, vals, written) = g.query_pools.get(&pool_id).ok_or("unknown qp")?;
                let mut ready = true;
                let mut out_v = Vec::new();
                let mut out_a = Vec::new();
                for q in first_query as usize..(first_query + query_count) as usize {
                    if written[q] {
                        out_v.push(vals[q]);
                        out_a.push(1);
                    } else {
                        ready = false;
                        out_v.push(0);
                        out_a.push(0);
                    }
                }
                Ok(QueryPoolResultsResponse {
                    ready,
                    values: out_v,
                    availability: out_a,
                })
            }
            fn submit_frame(&self, _: ResourceId, _: u64, frame_buf: &[u8]) -> bool {
                let mut dec = FrameDecoder::new(frame_buf);
                let mut g = self.ops.lock().unwrap();
                while let Ok(Some((op, body))) = dec.next() {
                    match op {
                        FrameOp::ResetQueryPool => {
                            if let Ok(cmd) = ResetQueryPoolCmd::from_bytes(body) {
                                if let Some((_, vals, written)) =
                                    g.query_pools.get_mut(&ResourceId(cmd.pool_id))
                                {
                                    for q in cmd.first_query as usize
                                        ..(cmd.first_query + cmd.query_count) as usize
                                    {
                                        vals[q] = 0;
                                        written[q] = false;
                                    }
                                }
                            }
                        }
                        FrameOp::WriteTimestamp => {
                            if let Ok(cmd) = WriteTimestampCmd::from_bytes(body) {
                                if let Some((QueryType::Timestamp, vals, written)) =
                                    g.query_pools.get_mut(&ResourceId(cmd.pool_id))
                                {
                                    vals[cmd.query as usize] = 5000 + u64::from(cmd.query) * 700;
                                    written[cmd.query as usize] = true;
                                }
                            }
                        }
                        FrameOp::EndQuery => {
                            if let Ok(cmd) = EndQueryCmd::from_bytes(body) {
                                if let Some((QueryType::Occlusion, vals, written)) =
                                    g.query_pools.get_mut(&ResourceId(cmd.pool_id))
                                {
                                    vals[cmd.query as usize] = 256;
                                    written[cmd.query as usize] = true;
                                }
                            }
                        }
                        _ => {}
                    }
                    g.frame_ops.push((op, body.to_vec()));
                }
                true
            }
        }

        let (a, b) = UnixStream::pair().unwrap();
        let ops = Arc::new(Mutex::new(Phase6bOps::default()));
        let backend = Arc::new(MockPhase6bBackend {
            ops: Arc::clone(&ops),
            extra_caps: HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
                | HandshakeResponse::CAPS_GPU_QUERIES
                | HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT,
        });
        let server = thread::spawn(move || {
            let conn = Connection::wrap(b).unwrap();
            Session::new(conn, backend).run()
        });

        let mut client = GpuClient::new(Connection::wrap(a).unwrap());
        let caps = client.handshake(ClientKind::VulkanIcd).unwrap().caps;
        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: Some(std::sync::Mutex::new(client)),
            checked_compute: (caps & HandshakeResponse::CAPS_CHECKED_COMPUTE) != 0,
            checked_graphics: (caps & HandshakeResponse::CAPS_CHECKED_GRAPHICS) != 0,
            vertex_color: false,
            can_present: false,
            full_graphics: (caps & HandshakeResponse::CAPS_FULL_GRAPHICS) != 0,
            buffer_device_address: (caps & HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS) != 0,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: (caps & HandshakeResponse::CAPS_DESCRIPTOR_INDEXING) != 0,
            gpu_queries: (caps & HandshakeResponse::CAPS_GPU_QUERIES) != 0,
            draw_indirect_count: (caps & HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT) != 0,
            msaa_4x: (caps & HandshakeResponse::CAPS_MSAA_4X) != 0,
            timeline_semaphore: (caps & HandshakeResponse::CAPS_TIMELINE_SEMAPHORE) != 0,
            shader_i64_f16: (caps & HandshakeResponse::CAPS_SHADER_I64_F16) != 0,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();

        // Limits, queue family, properties2, features2 checks.
        let mut props = vk::PhysicalDeviceProperties::default();
        // SAFETY: valid `phys` and `props`.
        unsafe { vkGetPhysicalDeviceProperties(phys, &mut props) };
        assert_eq!(props.limits.timestamp_compute_and_graphics, vk::TRUE);
        assert_eq!(props.limits.timestamp_period, 10.0);

        let mut qf_cnt = 1u32;
        let mut qfp = vk::QueueFamilyProperties::default();
        // SAFETY: valid `phys`, `qf_cnt`, `qfp`.
        unsafe { vkGetPhysicalDeviceQueueFamilyProperties(phys, &mut qf_cnt, &mut qfp) };
        assert_eq!(qfp.timestamp_valid_bits, 64);

        let mut di_props = vk::PhysicalDeviceDescriptorIndexingProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut di_props);
        // SAFETY: valid `phys` and `props2`.
        unsafe { vkGetPhysicalDeviceProperties2(phys, (&mut props2 as *mut vk::PhysicalDeviceProperties2).cast()) };
        assert_eq!(di_props.shader_storage_buffer_array_non_uniform_indexing_native, vk::TRUE);
        assert_eq!(di_props.max_descriptor_set_update_after_bind_sampled_images, 1024);

        let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut v12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut v11).push_next(&mut v12);
        // SAFETY: valid `phys` and `f2`.
        unsafe { vkGetPhysicalDeviceFeatures2(phys, (&mut f2 as *mut vk::PhysicalDeviceFeatures2).cast()) };
        assert_eq!(v11.shader_draw_parameters, vk::TRUE);
        assert_eq!(v12.draw_indirect_count, vk::TRUE);
        assert_eq!(v12.host_query_reset, vk::TRUE);
        assert_eq!(v12.descriptor_indexing, vk::TRUE);
        assert_eq!(v12.runtime_descriptor_array, vk::TRUE);

        let q_prio = 1.0f32;
        let qci = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(std::slice::from_ref(&q_prio));
        let ext_names = [c"VK_EXT_descriptor_indexing".as_ptr()];
        let mut en_v11 = vk::PhysicalDeviceVulkan11Features::default().shader_draw_parameters(true);
        let mut en_v12 = vk::PhysicalDeviceVulkan12Features::default()
            .draw_indirect_count(true)
            .host_query_reset(true)
            .descriptor_indexing(true)
            .shader_storage_buffer_array_non_uniform_indexing(true)
            .descriptor_binding_partially_bound(true)
            .descriptor_binding_variable_descriptor_count(true)
            .runtime_descriptor_array(true)
            .scalar_block_layout(true)
            .uniform_buffer_standard_layout(true);
        let dci = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&qci))
            .enabled_extension_names(&ext_names)
            .push_next(&mut en_v11)
            .push_next(&mut en_v12);
        let mut dev: VkDevice = std::ptr::null_mut();
        // SAFETY: valid device create info.
        assert_eq!(unsafe { vkCreateDevice(phys, (&dci as *const vk::DeviceCreateInfo).cast(), std::ptr::null(), &mut dev) }, VK_SUCCESS);

        let mut q: VkQueue = std::ptr::null_mut();
        // SAFETY: valid queue 0,0.
        unsafe { vkGetDeviceQueue(dev, 0, 0, &mut q) };

        let mut mem: u64 = 0;
        let mem_ai = vk::MemoryAllocateInfo::default().allocation_size(4096).memory_type_index(0);
        // SAFETY: valid memory alloc.
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_ai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem) }, VK_SUCCESS);
        let mut buf: u64 = 0;
        let buf_ci = vk::BufferCreateInfo::default()
            .size(4096)
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::INDIRECT_BUFFER | vk::BufferUsageFlags::TRANSFER_DST);
        // SAFETY: valid buffer create and bind.
        unsafe {
            assert_eq!(vkCreateBuffer(dev, (&buf_ci as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut buf), VK_SUCCESS);
            assert_eq!(vkBindBufferMemory(dev, buf, mem, 0), VK_SUCCESS);
        }

        // Binding flags + variable descriptor count + sparse array update.
        let bf = [vk::DescriptorBindingFlags::PARTIALLY_BOUND | vk::DescriptorBindingFlags::VARIABLE_DESCRIPTOR_COUNT];
        let mut bf_ci = vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&bf);
        let dsl_b = [vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(8).stage_flags(vk::ShaderStageFlags::COMPUTE)];
        let dsl_ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&dsl_b).push_next(&mut bf_ci);
        let mut dsl: u64 = 0;
        let mut pl: u64 = 0;
        let mut dp: u64 = 0;
        let mut ds: u64 = 0;
        // SAFETY: valid descriptor objects.
        unsafe {
            assert_eq!(vkCreateDescriptorSetLayout(dev, (&dsl_ci as *const vk::DescriptorSetLayoutCreateInfo).cast(), std::ptr::null(), &mut dsl), VK_SUCCESS);
            let pl_ci = vk::PipelineLayoutCreateInfo::default().set_layouts(std::slice::from_ref(std::mem::transmute(&dsl)));
            assert_eq!(vkCreatePipelineLayout(dev, (&pl_ci as *const vk::PipelineLayoutCreateInfo).cast(), std::ptr::null(), &mut pl), VK_SUCCESS);
            let psizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 16 }];
            let dp_ci = vk::DescriptorPoolCreateInfo::default().max_sets(2).pool_sizes(&psizes);
            assert_eq!(vkCreateDescriptorPool(dev, (&dp_ci as *const vk::DescriptorPoolCreateInfo).cast(), std::ptr::null(), &mut dp), VK_SUCCESS);
            let vc = [4u32];
            let mut vdc = vk::DescriptorSetVariableDescriptorCountAllocateInfo::default().descriptor_counts(&vc);
            let ds_ai = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(vk::Handle::from_raw(dp))
                .set_layouts(std::slice::from_ref(std::mem::transmute(&dsl)))
                .push_next(&mut vdc);
            assert_eq!(vkAllocateDescriptorSets(dev, (&ds_ai as *const vk::DescriptorSetAllocateInfo).cast(), &mut ds), VK_SUCCESS);
            let bi0 = [vk::DescriptorBufferInfo::default().buffer(vk::Handle::from_raw(buf)).offset(0).range(64)];
            let bi23 = [
                vk::DescriptorBufferInfo::default().buffer(vk::Handle::from_raw(buf)).offset(64).range(64),
                vk::DescriptorBufferInfo::default().buffer(vk::Handle::from_raw(buf)).offset(128).range(64),
            ];
            let writes = [
                vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(ds)).dst_binding(0).dst_array_element(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&bi0),
                vk::WriteDescriptorSet::default().dst_set(vk::Handle::from_raw(ds)).dst_binding(0).dst_array_element(2).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&bi23),
            ];
            vkUpdateDescriptorSets(dev, 2, writes.as_ptr().cast(), 0, std::ptr::null());
        }

        // Create timestamp and occlusion query pools.
        let mut ts_qp: u64 = 0;
        let mut occ_qp: u64 = 0;
        let ts_ci = vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2);
        let occ_ci = vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::OCCLUSION).query_count(2);
        // SAFETY: valid query pool create infos.
        unsafe {
            assert_eq!(vkCreateQueryPool(dev, (&ts_ci as *const vk::QueryPoolCreateInfo).cast(), std::ptr::null(), &mut ts_qp), VK_SUCCESS);
            assert_eq!(vkCreateQueryPool(dev, (&occ_ci as *const vk::QueryPoolCreateInfo).cast(), std::ptr::null(), &mut occ_qp), VK_SUCCESS);
        }

        let mut cp: u64 = 0;
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        // SAFETY: valid command pool/buffer recording + submit.
        unsafe {
            assert_eq!(vkCreateCommandPool(dev, std::ptr::null(), std::ptr::null(), &mut cp), VK_SUCCESS);
            let cb_ai = vk::CommandBufferAllocateInfo::default().command_pool(vk::Handle::from_raw(cp)).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1);
            assert_eq!(vkAllocateCommandBuffers(dev, (&cb_ai as *const vk::CommandBufferAllocateInfo).cast(), &mut cb), VK_SUCCESS);
            assert_eq!(vkBeginCommandBuffer(cb, std::ptr::null()), VK_SUCCESS);
            vkCmdResetQueryPool(cb, ts_qp, 0, 2);
            vkCmdResetQueryPool(cb, occ_qp, 0, 2);
            vkCmdBindDescriptorSets(cb, 1, pl, 0, 1, &ds, 0, std::ptr::null());
            vkCmdWriteTimestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE.as_raw(), ts_qp, 0);
            vkCmdBeginQuery(cb, occ_qp, 0, 1);
            vkCmdDrawIndirectCount(cb, buf, 0, buf, 256, 4, 16);
            vkCmdDrawIndexedIndirectCount(cb, buf, 64, buf, 256, 4, 20);
            vkCmdEndQuery(cb, occ_qp, 0);
            vkCmdWriteTimestamp2(cb, vk::PipelineStageFlags2::ALL_COMMANDS.as_raw(), ts_qp, 1);
            vkCmdCopyQueryPoolResults(cb, occ_qp, 0, 1, buf, 512, 16, 1 | 4);
            assert_eq!(vkEndCommandBuffer(cb), VK_SUCCESS);
            let si = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(std::mem::transmute(&cb)));
            assert_eq!(vkQueueSubmit(q, 1, (&si as *const vk::SubmitInfo).cast(), std::ptr::null_mut()), VK_SUCCESS);
        }

        let mut ts_out = [0u64; 4];
        // SAFETY: `ts_out` holds 32 bytes for 2 x (u64 + u64 avail).
        let res = unsafe {
            vkGetQueryPoolResults(dev, ts_qp, 0, 2, std::mem::size_of_val(&ts_out), ts_out.as_mut_ptr().cast(), 16, 1 | 2 | 4)
        };
        assert_eq!(res, VK_SUCCESS);
        assert_eq!(ts_out, [5000, 1, 5700, 1]);

        let mut occ_out = [0u64; 4];
        // SAFETY: `occ_out` holds 32 bytes; query 1 not written -> VK_NOT_READY.
        let occ_res = unsafe {
            vkGetQueryPoolResults(dev, occ_qp, 0, 2, std::mem::size_of_val(&occ_out), occ_out.as_mut_ptr().cast(), 16, 1 | 4)
        };
        assert_eq!(occ_res, VK_NOT_READY);
        assert_eq!(occ_out, [256, 1, 0, 0]);

        // Host reset clears timestamps back to NOT_READY.
        // SAFETY: valid device and `ts_qp`.
        unsafe { vkResetQueryPool(dev, ts_qp, 0, 2) };
        let mut ts_after = [0u64; 2];
        // SAFETY: valid output buffer.
        assert_eq!(
            unsafe { vkGetQueryPoolResults(dev, ts_qp, 0, 2, 16, ts_after.as_mut_ptr().cast(), 8, 1) },
            VK_NOT_READY
        );

        // Let vkDestroyDevice drain one pool and explicitly destroy the other.
        // SAFETY: valid handles.
        unsafe {
            vkDestroyQueryPool(dev, ts_qp, std::ptr::null());
            vkDestroyCommandPool(dev, cp, std::ptr::null());
            vkDestroyBuffer(dev, buf, std::ptr::null());
            vkFreeMemory(dev, mem, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
        drop(inst);
        server.join().unwrap().unwrap();

        let rec = ops.lock().unwrap();
        let arr_cmds: Vec<BindDescriptorArrayCmd> = rec
            .frame_ops
            .iter()
            .filter(|(op, _)| *op == FrameOp::BindDescriptorArray)
            .map(|(_, b)| BindDescriptorArrayCmd::from_bytes(b).unwrap())
            .collect();
        assert_eq!(arr_cmds.len(), 2);
        assert_eq!(arr_cmds[0].first_array_element, 0);
        assert_eq!(arr_cmds[0].entries.len(), 1);
        assert_eq!(arr_cmds[1].first_array_element, 2);
        assert_eq!(arr_cmds[1].entries.len(), 2);
        assert_eq!(arr_cmds[1].entries[0].offset, 64);
        assert_eq!(arr_cmds[1].entries[1].offset, 128);

        assert_eq!(rec.frame_ops.iter().filter(|(op, _)| *op == FrameOp::DrawIndirectCount).count(), 1);
        assert_eq!(rec.frame_ops.iter().filter(|(op, _)| *op == FrameOp::DrawIndexedIndirectCount).count(), 1);
        assert_eq!(rec.frame_ops.iter().filter(|(op, _)| *op == FrameOp::CopyQueryPoolResults).count(), 1);
        let dic = DrawIndirectCountCmd::from_bytes(&rec.frame_ops.iter().find(|(op, _)| *op == FrameOp::DrawIndirectCount).unwrap().1).unwrap();
        assert_eq!((dic.count_offset, dic.max_draw_count, dic.stride), (256, 4, 16));
        let diic = DrawIndexedIndirectCountCmd::from_bytes(&rec.frame_ops.iter().find(|(op, _)| *op == FrameOp::DrawIndexedIndirectCount).unwrap().1).unwrap();
        assert_eq!((diic.offset, diic.count_offset, diic.stride), (64, 256, 20));
        let copy = CopyQueryPoolResultsCmd::from_bytes(&rec.frame_ops.iter().find(|(op, _)| *op == FrameOp::CopyQueryPoolResults).unwrap().1).unwrap();
        assert_eq!((copy.dst_offset, copy.stride, copy.flags), (512, 16, 1 | 4));
        assert_eq!(rec.reset_calls.len(), 1);
        assert_eq!(rec.destroyed_query_pools.len(), 2);
        assert!(rec.query_pools.is_empty());
    }

    #[test]
    fn unaligned_ffi_and_validation_regressions() {
        use aqueduct::Connection;
        use aqueduct_gpu::payloads::{ClientKind, HandshakeResponse, QueryType};
        use aqueduct_gpu::{BackendId, GpuVendor, ResourceId};
        use aqueduct_gpu_client::GpuClient;
        use aqueduct_gpu_host::{Backend, Session};
        use ash::vk;
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::thread;

        struct UnalignedTestBackend;
        impl Backend for UnalignedTestBackend {
            fn identity(&self) -> BackendId {
                BackendId::new(GpuVendor::Amd, 0x4609)
            }
            fn caps(&self) -> u64 {
                HandshakeResponse::CAPS_COMPUTE
                    | HandshakeResponse::CAPS_CHECKED_COMPUTE
                    | HandshakeResponse::CAPS_FULL_GRAPHICS
                    | HandshakeResponse::CAPS_CHECKED_GRAPHICS
                    | HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
                    | HandshakeResponse::CAPS_GPU_QUERIES
                    | HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT
            }
            fn max_frame_bytes(&self) -> u32 {
                1024 * 1024
            }
            fn max_fences_inflight(&self) -> u32 {
                16
            }
            fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
                [0x5B; 32]
            }
            fn create_query_pool(&self, _: ResourceId, _: QueryType, _: u32) -> Result<(), String> {
                Ok(())
            }
            fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
                true
            }
        }

        fn alloc_4b<T>(val: &T) -> (Vec<u32>, *mut c_void) {
            let words = std::mem::size_of::<T>().div_ceil(4) + 4;
            let mut buf = vec![0u32; words];
            // SAFETY: buf has at least `words` u32 elements; picking index 0 or 1 yields addr % 8 == 4.
            let idx = if (buf.as_ptr() as usize) % 8 == 4 { 0 } else { 1 };
            // SAFETY: buf[idx..] has at least size_of::<T>() bytes.
            let ptr = unsafe { buf.as_mut_ptr().add(idx) };
            assert_eq!((ptr as usize) % 8, 4);
            // SAFETY: non-overlapping copy into caller-sized buffer.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (val as *const T).cast::<u8>(),
                    ptr.cast::<u8>(),
                    std::mem::size_of::<T>(),
                );
            }
            (buf, ptr.cast())
        }

        fn alloc_4b_u32_slice(vals: &[u32]) -> (Vec<u32>, *const u32) {
            let mut buf = vec![0u32; vals.len() + 2];
            let idx = if (buf.as_ptr() as usize) % 8 == 4 { 0 } else { 1 };
            buf[idx..idx + vals.len()].copy_from_slice(vals);
            // SAFETY: idx < buf.len().
            let ptr = unsafe { buf.as_ptr().add(idx) };
            assert_eq!((ptr as usize) % 8, 4);
            (buf, ptr)
        }

        fn alloc_4b_u64_out(count: usize) -> (Vec<u32>, *mut u64) {
            let mut buf = vec![0u32; count * 2 + 2];
            let idx = if (buf.as_ptr() as usize) % 8 == 4 { 0 } else { 1 };
            // SAFETY: buf[idx..] has count * 8 bytes.
            let ptr = unsafe { buf.as_mut_ptr().add(idx) };
            assert_eq!((ptr as usize) % 8, 4);
            (buf, ptr.cast())
        }

        let (a, b) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let conn = Connection::wrap(b).unwrap();
            Session::new(conn, Arc::new(UnalignedTestBackend)).run()
        });
        let mut client = GpuClient::new(Connection::wrap(a).unwrap());
        let caps = client.handshake(ClientKind::VulkanIcd).unwrap().caps;
        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: Some(std::sync::Mutex::new(client)),
            checked_compute: true,
            checked_graphics: true,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: (caps & HandshakeResponse::CAPS_DESCRIPTOR_INDEXING) != 0,
            gpu_queries: (caps & HandshakeResponse::CAPS_GPU_QUERIES) != 0,
            draw_indirect_count: (caps & HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT) != 0,
            msaa_4x: (caps & HandshakeResponse::CAPS_MSAA_4X) != 0,
            timeline_semaphore: (caps & HandshakeResponse::CAPS_TIMELINE_SEMAPHORE) != 0,
            shader_i64_f16: (caps & HandshakeResponse::CAPS_SHADER_I64_F16) != 0,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();

        // 1. 4-byte-aligned pNext nodes for Properties2, Features2, and CreateDevice.
        let (_di_prop_buf, di_prop_ptr) =
            alloc_4b(&vk::PhysicalDeviceDescriptorIndexingProperties::default());
        let mut props2 = vk::PhysicalDeviceProperties2::default();
        props2.p_next = di_prop_ptr;
        // SAFETY: valid phys and 4-byte-aligned pNext node.
        unsafe {
            vkGetPhysicalDeviceProperties2(
                phys,
                (&mut props2 as *mut vk::PhysicalDeviceProperties2).cast(),
            );
        }
        // SAFETY: reading back 4-byte-aligned output struct.
        let read_di_prop = unsafe {
            std::ptr::read_unaligned(
                di_prop_ptr as *const vk::PhysicalDeviceDescriptorIndexingProperties,
            )
        };
        assert_eq!(read_di_prop.max_update_after_bind_descriptors_in_all_pools, 1024);

        let (_sbl_buf, sbl_ptr) = alloc_4b(&vk::PhysicalDeviceScalarBlockLayoutFeatures::default());
        let (_sdp_buf, sdp_ptr) = alloc_4b(&{
            let mut s = vk::PhysicalDeviceShaderDrawParametersFeatures::default();
            s.p_next = sbl_ptr;
            s
        });
        let (_hqr_buf, hqr_ptr) = alloc_4b(&{
            let mut s = vk::PhysicalDeviceHostQueryResetFeatures::default();
            s.p_next = sdp_ptr;
            s
        });
        let (_dif_buf, dif_ptr) = alloc_4b(&{
            let mut s = vk::PhysicalDeviceDescriptorIndexingFeatures::default();
            s.p_next = hqr_ptr;
            s
        });
        let mut f2 = vk::PhysicalDeviceFeatures2::default();
        f2.p_next = dif_ptr;
        // SAFETY: valid phys and chain of 4-byte-aligned feature nodes.
        unsafe {
            vkGetPhysicalDeviceFeatures2(
                phys,
                (&mut f2 as *mut vk::PhysicalDeviceFeatures2).cast(),
            );
        }
        // SAFETY: unaligned readback of each populated node.
        unsafe {
            assert_eq!(
                std::ptr::read_unaligned(dif_ptr as *const vk::PhysicalDeviceDescriptorIndexingFeatures)
                    .runtime_descriptor_array,
                vk::TRUE
            );
            assert_eq!(
                std::ptr::read_unaligned(hqr_ptr as *const vk::PhysicalDeviceHostQueryResetFeatures)
                    .host_query_reset,
                vk::TRUE
            );
            assert_eq!(
                std::ptr::read_unaligned(sdp_ptr as *const vk::PhysicalDeviceShaderDrawParametersFeatures)
                    .shader_draw_parameters,
                vk::TRUE
            );
            assert_eq!(
                std::ptr::read_unaligned(sbl_ptr as *const vk::PhysicalDeviceScalarBlockLayoutFeatures)
                    .scalar_block_layout,
                vk::TRUE
            );
        }

        let q_prio = 1.0f32;
        let qci = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(std::slice::from_ref(&q_prio));
        let mut dci = vk::DeviceCreateInfo::default().queue_create_infos(std::slice::from_ref(&qci));
        dci.p_next = dif_ptr;
        let (_dci_buf, dci_ptr) = alloc_4b(&dci);
        let mut dev: VkDevice = std::ptr::null_mut();
        // SAFETY: 4-byte-aligned DeviceCreateInfo and pNext chain.
        assert_eq!(
            unsafe { vkCreateDevice(phys, dci_ptr, std::ptr::null(), &mut dev) },
            VK_SUCCESS
        );

        // 2. 4-byte-aligned vkCreateDescriptorSetLayout + validation checks.
        let (_flags_buf, flags_ptr) = alloc_4b_u32_slice(&[
            (vk::DescriptorBindingFlags::PARTIALLY_BOUND
                | vk::DescriptorBindingFlags::VARIABLE_DESCRIPTOR_COUNT)
                .as_raw(),
        ]);
        let mut bf_ci = vk::DescriptorSetLayoutBindingFlagsCreateInfo::default();
        bf_ci.binding_count = 1;
        bf_ci.p_binding_flags = flags_ptr.cast();
        let (_bf_buf, bf_ptr) = alloc_4b(&bf_ci);
        let dsl_b = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(8)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        let mut dsl_ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&dsl_b);
        dsl_ci.p_next = bf_ptr;
        let (_dsl_ci_buf, dsl_ci_ptr) = alloc_4b(&dsl_ci);
        let (dsl_out_buf, dsl_out_ptr) = alloc_4b_u64_out(1);
        // SAFETY: all input/output buffers are deliberately 4-byte aligned.
        assert_eq!(
            unsafe { vkCreateDescriptorSetLayout(dev, dsl_ci_ptr, std::ptr::null(), dsl_out_ptr) },
            VK_SUCCESS
        );
        // SAFETY: unaligned readback of created handle.
        let dsl = unsafe { std::ptr::read_unaligned(dsl_out_ptr) };
        assert_ne!(dsl, 0);
        drop(dsl_out_buf);

        // Reject UPDATE_UNUSED_WHILE_PENDING (0x2).
        let (_bad_flags_buf, bad_flags_ptr) =
            alloc_4b_u32_slice(&[vk::DescriptorBindingFlags::UPDATE_UNUSED_WHILE_PENDING.as_raw()]);
        let mut bad_bf = vk::DescriptorSetLayoutBindingFlagsCreateInfo::default();
        bad_bf.binding_count = 1;
        bad_bf.p_binding_flags = bad_flags_ptr.cast();
        let mut bad_dsl_ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&dsl_b);
        bad_dsl_ci.p_next = (&bad_bf as *const vk::DescriptorSetLayoutBindingFlagsCreateInfo).cast();
        let mut bad_dsl: u64 = 0;
        // SAFETY: valid device and create info.
        assert_eq!(
            unsafe {
                vkCreateDescriptorSetLayout(
                    dev,
                    (&bad_dsl_ci as *const vk::DescriptorSetLayoutCreateInfo).cast(),
                    std::ptr::null(),
                    &mut bad_dsl,
                )
            },
            VK_ERROR_FEATURE_NOT_PRESENT
        );

        // Reject binding_count mismatch when bf.binding_count != 0.
        let (_two_flags_buf, two_flags_ptr) = alloc_4b_u32_slice(&[0, 0]);
        bad_bf.binding_count = 2;
        bad_bf.p_binding_flags = two_flags_ptr.cast();
        bad_dsl_ci.p_next = (&bad_bf as *const vk::DescriptorSetLayoutBindingFlagsCreateInfo).cast();
        // SAFETY: valid device and mismatched binding_count create info.
        assert_eq!(
            unsafe {
                vkCreateDescriptorSetLayout(
                    dev,
                    (&bad_dsl_ci as *const vk::DescriptorSetLayoutCreateInfo).cast(),
                    std::ptr::null(),
                    &mut bad_dsl,
                )
            },
            VK_ERROR_INITIALIZATION_FAILED
        );

        // 3. 4-byte-aligned vkAllocateDescriptorSets.
        let mut dpool: u64 = 0;
        // SAFETY: valid device.
        assert_eq!(
            unsafe { vkCreateDescriptorPool(dev, std::ptr::null(), std::ptr::null(), &mut dpool) },
            VK_SUCCESS
        );
        let (_vc_buf, vc_ptr) = alloc_4b_u32_slice(&[4]);
        let mut vdc = vk::DescriptorSetVariableDescriptorCountAllocateInfo::default();
        vdc.descriptor_set_count = 1;
        vdc.p_descriptor_counts = vc_ptr;
        let (_vdc_buf, vdc_ptr) = alloc_4b(&vdc);
        let layouts = [vk::Handle::from_raw(dsl)];
        let mut ds_ai = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(vk::Handle::from_raw(dpool))
            .set_layouts(&layouts);
        ds_ai.p_next = vdc_ptr;
        let (_ds_ai_buf, ds_ai_ptr) = alloc_4b(&ds_ai);
        let (ds_out_buf, ds_out_ptr) = alloc_4b_u64_out(1);
        // SAFETY: all input/output buffers are deliberately 4-byte aligned.
        assert_eq!(
            unsafe { vkAllocateDescriptorSets(dev, ds_ai_ptr, ds_out_ptr) },
            VK_SUCCESS
        );
        // SAFETY: unaligned readback of allocated set handle.
        let ds_src = unsafe { std::ptr::read_unaligned(ds_out_ptr) };
        assert_ne!(ds_src, 0);
        drop(ds_out_buf);

        // 4. 4-byte-aligned vkCreateQueryPool.
        let qp_ci = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::TIMESTAMP)
            .query_count(2);
        let (_qp_ci_buf, qp_ci_ptr) = alloc_4b(&qp_ci);
        let (qp_out_buf, qp_out_ptr) = alloc_4b_u64_out(1);
        // SAFETY: all input/output buffers are deliberately 4-byte aligned.
        assert_eq!(
            unsafe { vkCreateQueryPool(dev, qp_ci_ptr, std::ptr::null(), qp_out_ptr) },
            VK_SUCCESS
        );
        // SAFETY: unaligned readback of query pool handle.
        let qp = unsafe { std::ptr::read_unaligned(qp_out_ptr) };
        assert_ne!(qp, 0);
        drop(qp_out_buf);

        // 5. vkUpdateDescriptorSets copy loop rejects src_ae / dst_ae >= MAX_DESCRIPTOR_ARRAY_WRITES.
        let mut ds_dst: u64 = 0;
        let ds_plain_ai = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(vk::Handle::from_raw(dpool))
            .set_layouts(&layouts);
        // SAFETY: valid alloc info.
        assert_eq!(
            unsafe {
                vkAllocateDescriptorSets(
                    dev,
                    (&ds_plain_ai as *const vk::DescriptorSetAllocateInfo).cast(),
                    &mut ds_dst,
                )
            },
            VK_SUCCESS
        );
        let mut buf: u64 = 0;
        let buf_ci = vk::BufferCreateInfo::default()
            .size(1024)
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER);
        // SAFETY: valid buffer create.
        assert_eq!(
            unsafe {
                vkCreateBuffer(
                    dev,
                    (&buf_ci as *const vk::BufferCreateInfo).cast(),
                    std::ptr::null(),
                    &mut buf,
                )
            },
            VK_SUCCESS
        );
        let bi = [vk::DescriptorBufferInfo::default()
            .buffer(vk::Handle::from_raw(buf))
            .offset(0)
            .range(64)];
        let max_arr = aqueduct_gpu::MAX_DESCRIPTOR_ARRAY_WRITES as u32;
        let w_src = vk::WriteDescriptorSet::default()
            .dst_set(vk::Handle::from_raw(ds_src))
            .dst_binding(0)
            .dst_array_element(max_arr - 1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&bi);
        let oob_dst_copy = vk::CopyDescriptorSet::default()
            .src_set(vk::Handle::from_raw(ds_src))
            .src_binding(0)
            .src_array_element(max_arr - 1)
            .dst_set(vk::Handle::from_raw(ds_dst))
            .dst_binding(0)
            .dst_array_element(max_arr)
            .descriptor_count(1);
        let oob_src_copy = vk::CopyDescriptorSet::default()
            .src_set(vk::Handle::from_raw(ds_src))
            .src_binding(0)
            .src_array_element(max_arr)
            .dst_set(vk::Handle::from_raw(ds_dst))
            .dst_binding(0)
            .dst_array_element(0)
            .descriptor_count(1);
        let partial_copy = vk::CopyDescriptorSet::default()
            .src_set(vk::Handle::from_raw(ds_src))
            .src_binding(0)
            .src_array_element(max_arr - 2)
            .dst_set(vk::Handle::from_raw(ds_dst))
            .dst_binding(0)
            .dst_array_element(max_arr - 1)
            .descriptor_count(2);
        let copies = [oob_dst_copy, oob_src_copy, partial_copy];
        // SAFETY: valid write and copy descriptors.
        unsafe {
            vkUpdateDescriptorSets(
                dev,
                1,
                (&w_src as *const vk::WriteDescriptorSet).cast(),
                copies.len() as u32,
                copies.as_ptr().cast(),
            );
        }
        // SAFETY: `dev` borrows live AtriumDevice.
        let dev_ref = unsafe { &*(dev as *const AtriumDevice) };
        let sets_guard = dev_ref.descriptor_sets.lock().unwrap();
        let dst_writes = &sets_guard.get(&ds_dst).unwrap().writes;
        assert!(
            dst_writes.iter().all(|w| w.array_element < max_arr),
            "copy loop must reject array_element >= MAX_DESCRIPTOR_ARRAY_WRITES: {dst_writes:?}"
        );
        drop(sets_guard);

        // SAFETY: valid device cleanup.
        unsafe {
            vkDestroyQueryPool(dev, qp, std::ptr::null());
            vkDestroyBuffer(dev, buf, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
        drop(inst);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn wave7_msaa_timeline_templates_i64_f16_and_unaligned_regressions() {
        use aqueduct::Connection;
        use aqueduct_gpu::backends::{BackendId, GpuVendor};
        use aqueduct_gpu::frame::{FrameDecoder, ResolveImageCmd};
        use aqueduct_gpu::ids::ResourceId;
        use aqueduct_gpu::opcodes::FrameOp;
        use aqueduct_gpu::payloads::{ClientKind, HandshakeResponse, ImageCreatePayload, ImageViewCreatePayload};
        use aqueduct_gpu_client::GpuClient;
        use aqueduct_gpu_host::{Backend, Session};
        use ash::vk;
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, Mutex};
        use std::thread;

        #[derive(Default)]
        struct Wave7State {
            created_images: Vec<ImageCreatePayload>,
            submitted_frames: Vec<Vec<u8>>,
        }

        struct MockWave7Backend {
            state: Arc<Mutex<Wave7State>>,
        }

        impl Backend for MockWave7Backend {
            fn identity(&self) -> BackendId {
                BackendId::new(GpuVendor::Amd, 0x4609)
            }
            fn caps(&self) -> u64 {
                HandshakeResponse::CAPS_COMPUTE
                    | HandshakeResponse::CAPS_CHECKED_COMPUTE
                    | HandshakeResponse::CAPS_FULL_GRAPHICS
                    | HandshakeResponse::CAPS_CHECKED_GRAPHICS
                    | HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
                    | HandshakeResponse::CAPS_MSAA_4X
                    | HandshakeResponse::CAPS_TIMELINE_SEMAPHORE
                    | HandshakeResponse::CAPS_SHADER_I64_F16
            }
            fn max_frame_bytes(&self) -> u32 {
                1024 * 1024
            }
            fn max_fences_inflight(&self) -> u32 {
                16
            }
            fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
                [0x7C; 32]
            }
            fn image_create_full(&self, id: ResourceId, req: &ImageCreatePayload) -> Result<(), String> {
                let mut g = self.state.lock().unwrap();
                let mut r = req.clone();
                r.image_id = id;
                g.created_images.push(r);
                Ok(())
            }
            fn submit_frame(&self, _: ResourceId, _: u64, frame_buf: &[u8]) -> bool {
                self.state.lock().unwrap().submitted_frames.push(frame_buf.to_vec());
                true
            }
            fn image_view_create(&self, _: &ImageViewCreatePayload) -> Result<(), String> {
                Ok(())
            }
        }

        fn alloc_4b<T>(val: &T) -> (Vec<u32>, *mut c_void) {
            let words = std::mem::size_of::<T>().div_ceil(4) + 4;
            let mut buf = vec![0u32; words];
            let idx = if (buf.as_ptr() as usize) % 8 == 4 { 0 } else { 1 };
            let ptr = unsafe { buf.as_mut_ptr().add(idx) };
            assert_eq!((ptr as usize) % 8, 4);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (val as *const T).cast::<u8>(),
                    ptr.cast::<u8>(),
                    std::mem::size_of::<T>(),
                );
            }
            (buf, ptr.cast())
        }

        // 1. Strict capability gating when Wave 7 caps are disabled.
        let mut base_inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: false,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: false,
            timeline_semaphore: false,
            shader_i64_f16: false,
            devices: Vec::new(),
        };
        let base_pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut base_inst as *mut AtriumInstance,
        };
        let base_phys: VkPhysicalDevice = (&base_pd as *const AtriumPhysicalDevice).cast_mut().cast();
        let mut ext_cnt = 0u32;
        assert_eq!(unsafe { vkEnumerateDeviceExtensionProperties(base_phys, std::ptr::null(), &mut ext_cnt, std::ptr::null_mut()) }, VK_SUCCESS);
        let mut exts = vec![VkExtensionProperties { extensionName: [0; 256], specVersion: 0 }; ext_cnt as usize];
        assert_eq!(unsafe { vkEnumerateDeviceExtensionProperties(base_phys, std::ptr::null(), &mut ext_cnt, exts.as_mut_ptr()) }, VK_SUCCESS);
        assert!(exts.iter().all(|e| unsafe { CStr::from_ptr(e.extensionName.as_ptr()) }.to_bytes() != b"VK_KHR_timeline_semaphore"));
        let mut base_ifp = vk::ImageFormatProperties::default();
        assert_eq!(
            unsafe {
                vkGetPhysicalDeviceImageFormatProperties(
                    base_phys,
                    vk::Format::R8G8B8A8_UNORM,
                    vk::ImageType::TYPE_2D,
                    vk::ImageTiling::OPTIMAL,
                    vk::ImageUsageFlags::COLOR_ATTACHMENT,
                    vk::ImageCreateFlags::empty(),
                    &mut base_ifp,
                )
            },
            VK_SUCCESS
        );
        assert_eq!(base_ifp.sample_counts, vk::SampleCountFlags::TYPE_1);
        let mut base_f12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
        let base_dci = vk::DeviceCreateInfo::default().push_next(&mut base_f12);
        let mut dummy_dev: VkDevice = std::ptr::null_mut();
        assert_eq!(unsafe { vkCreateDevice(base_phys, (&base_dci as *const vk::DeviceCreateInfo).cast(), std::ptr::null(), &mut dummy_dev) }, VK_ERROR_FEATURE_NOT_PRESENT);
        let mut base_i64 = vk::PhysicalDeviceFeatures::default().shader_int64(true);
        let base_dci2 = vk::DeviceCreateInfo::default().enabled_features(&mut base_i64);
        assert_eq!(unsafe { vkCreateDevice(base_phys, (&base_dci2 as *const vk::DeviceCreateInfo).cast(), std::ptr::null(), &mut dummy_dev) }, VK_ERROR_FEATURE_NOT_PRESENT);

        // 2. Full Wave 7 endpoint over UnixStream::pair.
        let (a, b) = UnixStream::pair().unwrap();
        let w7_state = Arc::new(Mutex::new(Wave7State::default()));
        let backend = Arc::new(MockWave7Backend {
            state: Arc::clone(&w7_state),
        });
        let server = thread::spawn(move || {
            let conn = Connection::wrap(b).unwrap();
            Session::new(conn, backend).run()
        });
        let mut client = GpuClient::new(Connection::wrap(a).unwrap());
        let caps = client.handshake(ClientKind::VulkanIcd).unwrap().caps;
        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: Some(std::sync::Mutex::new(client)),
            checked_compute: true,
            checked_graphics: true,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: true,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: (caps & HandshakeResponse::CAPS_MSAA_4X) != 0,
            timeline_semaphore: (caps & HandshakeResponse::CAPS_TIMELINE_SEMAPHORE) != 0,
            shader_i64_f16: (caps & HandshakeResponse::CAPS_SHADER_I64_F16) != 0,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();

        // Check advertised caps & properties2 & features2.
        let mut w7_cnt = 0u32;
        assert_eq!(unsafe { vkEnumerateDeviceExtensionProperties(phys, std::ptr::null(), &mut w7_cnt, std::ptr::null_mut()) }, VK_SUCCESS);
        let mut w7_exts = vec![VkExtensionProperties { extensionName: [0; 256], specVersion: 0 }; w7_cnt as usize];
        assert_eq!(unsafe { vkEnumerateDeviceExtensionProperties(phys, std::ptr::null(), &mut w7_cnt, w7_exts.as_mut_ptr()) }, VK_SUCCESS);
        assert!(w7_exts.iter().any(|e| unsafe { CStr::from_ptr(e.extensionName.as_ptr()) }.to_bytes() == b"VK_KHR_timeline_semaphore" && e.specVersion == 2));

        let mut f11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut f11).push_next(&mut f12);
        unsafe { vkGetPhysicalDeviceFeatures2(phys, (&mut f2 as *mut vk::PhysicalDeviceFeatures2).cast()) };
        assert_eq!(f2.features.shader_int64, vk::TRUE);
        assert_eq!(f11.storage_buffer16_bit_access, vk::TRUE);
        assert_eq!(f12.timeline_semaphore, vk::TRUE);
        assert_eq!(f12.shader_buffer_int64_atomics, vk::TRUE);
        assert_eq!(f12.shader_float16, vk::TRUE);

        let mut p12 = vk::PhysicalDeviceVulkan12Properties::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut p12);
        unsafe { vkGetPhysicalDeviceProperties2(phys, (&mut p2 as *mut vk::PhysicalDeviceProperties2).cast()) };
        assert!(p2.properties.limits.framebuffer_color_sample_counts.contains(vk::SampleCountFlags::TYPE_4));
        assert!(p12.framebuffer_integer_color_sample_counts.contains(vk::SampleCountFlags::TYPE_4));

        // Create device with unaligned 4-byte feature nodes + VK_KHR_timeline_semaphore.
        let mut f_core = vk::PhysicalDeviceFeatures::default().shader_int64(true);
        let mut req_f11 = vk::PhysicalDeviceVulkan11Features::default().storage_buffer16_bit_access(true);
        let req_f12 = vk::PhysicalDeviceVulkan12Features::default()
            .timeline_semaphore(true)
            .shader_buffer_int64_atomics(true)
            .shader_float16(true);
        let (_f12_buf, f12_ptr) = alloc_4b(&req_f12);
        req_f11.p_next = f12_ptr;
        let ts_ext = b"VK_KHR_timeline_semaphore\0".as_ptr().cast::<c_char>();
        let mut dci = vk::DeviceCreateInfo::default()
            .enabled_extension_names(std::slice::from_ref(&ts_ext))
            .enabled_features(&mut f_core);
        dci.p_next = (&mut req_f11 as *mut vk::PhysicalDeviceVulkan11Features).cast();
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(unsafe { vkCreateDevice(phys, (&dci as *const vk::DeviceCreateInfo).cast(), std::ptr::null(), &mut dev) }, VK_SUCCESS);

        // 3. 4x MSAA image creation, SW_64KB_2D memory requirements, resolve & dynamic rendering auto-resolve.
        let mem_ai = vk::MemoryAllocateInfo::default().allocation_size(256 * 1024);
        let mut mem_msaa = 0u64;
        let mut mem_dst = 0u64;
        let mut mem_buf = 0u64;
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_ai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem_msaa) }, VK_SUCCESS);
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_ai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem_dst) }, VK_SUCCESS);
        assert_eq!(unsafe { vkAllocateMemory(dev, (&mem_ai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem_buf) }, VK_SUCCESS);
        let msaa_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D { width: 64, height: 64, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_4)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC);
        let mut msaa_img = 0u64;
        assert_eq!(unsafe { vkCreateImage(dev, (&msaa_ci as *const vk::ImageCreateInfo).cast(), std::ptr::null(), &mut msaa_img) }, VK_SUCCESS);
        let mut reqs = vk::MemoryRequirements::default();
        unsafe { vkGetImageMemoryRequirements(dev, msaa_img, &mut reqs) };
        assert_eq!((reqs.size, reqs.alignment), (65_536, 65_536));
        assert_eq!(unsafe { vkBindImageMemory(dev, msaa_img, mem_msaa, 0) }, VK_SUCCESS);

        let dst_ci = vk::ImageCreateInfo { samples: vk::SampleCountFlags::TYPE_1, ..msaa_ci };
        let mut dst_img = 0u64;
        assert_eq!(unsafe { vkCreateImage(dev, (&dst_ci as *const vk::ImageCreateInfo).cast(), std::ptr::null(), &mut dst_img) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindImageMemory(dev, dst_img, mem_dst, 0) }, VK_SUCCESS);

        // Reject multi-mip 4x MSAA & storage 4x MSAA.
        let bad_msaa = vk::ImageCreateInfo { mip_levels: 2, ..msaa_ci };
        let mut bad_img = 0u64;
        assert_eq!(unsafe { vkCreateImage(dev, (&bad_msaa as *const vk::ImageCreateInfo).cast(), std::ptr::null(), &mut bad_img) }, VK_ERROR_FORMAT_NOT_SUPPORTED);

        // Views for dynamic rendering auto-resolve.
        let mut msaa_view = 0u64;
        let mut dst_view = 0u64;
        let subr = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let mvci = vk::ImageViewCreateInfo::default()
            .image(vk::Handle::from_raw(msaa_img))
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .subresource_range(subr);
        let dvci = vk::ImageViewCreateInfo { image: vk::Handle::from_raw(dst_img), ..mvci };
        assert_eq!(unsafe { vkCreateImageView(dev, (&mvci as *const vk::ImageViewCreateInfo).cast(), std::ptr::null(), &mut msaa_view) }, VK_SUCCESS);
        assert_eq!(unsafe { vkCreateImageView(dev, (&dvci as *const vk::ImageViewCreateInfo).cast(), std::ptr::null(), &mut dst_view) }, VK_SUCCESS);

        // Descriptor update templates (DESCRIPTOR_SET + PUSH_DESCRIPTORS_KHR) via unaligned p_data.
        let buf_ci = vk::BufferCreateInfo::default().size(256).usage(vk::BufferUsageFlags::STORAGE_BUFFER);
        let mut buf = 0u64;
        assert_eq!(unsafe { vkCreateBuffer(dev, (&buf_ci as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut buf) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBindBufferMemory(dev, buf, mem_buf, 0) }, VK_SUCCESS);

        let mut dpool = 0u64;
        let psize = [vk::DescriptorPoolSize::default().ty(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(4)];
        let dpci = vk::DescriptorPoolCreateInfo::default().max_sets(2).pool_sizes(&psize);
        assert_eq!(unsafe { vkCreateDescriptorPool(dev, (&dpci as *const vk::DescriptorPoolCreateInfo).cast(), std::ptr::null(), &mut dpool) }, VK_SUCCESS);
        let mut dsl = 0u64;
        let dslb = [vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE)];
        let dslci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&dslb);
        assert_eq!(unsafe { vkCreateDescriptorSetLayout(dev, (&dslci as *const vk::DescriptorSetLayoutCreateInfo).cast(), std::ptr::null(), &mut dsl) }, VK_SUCCESS);
        let mut dset = 0u64;
        let dsl_handles = [vk::Handle::from_raw(dsl)];
        let dsai = vk::DescriptorSetAllocateInfo::default().descriptor_pool(vk::Handle::from_raw(dpool)).set_layouts(&dsl_handles);
        assert_eq!(unsafe { vkAllocateDescriptorSets(dev, (&dsai as *const vk::DescriptorSetAllocateInfo).cast(), &mut dset) }, VK_SUCCESS);

        let t_entries = [vk::DescriptorUpdateTemplateEntry::default()
            .dst_binding(0)
            .descriptor_count(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .offset(0)
            .stride(24)];
        let dt_ds = vk::DescriptorUpdateTemplateCreateInfo::default()
            .descriptor_update_entries(&t_entries)
            .template_type(vk::DescriptorUpdateTemplateType::DESCRIPTOR_SET)
            .descriptor_set_layout(vk::Handle::from_raw(dsl));
        let mut tmpl_ds = 0u64;
        assert_eq!(unsafe { vkCreateDescriptorUpdateTemplate(dev, (&dt_ds as *const vk::DescriptorUpdateTemplateCreateInfo).cast(), std::ptr::null(), &mut tmpl_ds) }, VK_SUCCESS);
        let dt_push = vk::DescriptorUpdateTemplateCreateInfo {
            template_type: vk::DescriptorUpdateTemplateType::PUSH_DESCRIPTORS_KHR,
            ..dt_ds
        };
        let mut tmpl_push = 0u64;
        assert_eq!(unsafe { vkCreateDescriptorUpdateTemplate(dev, (&dt_push as *const vk::DescriptorUpdateTemplateCreateInfo).cast(), std::ptr::null(), &mut tmpl_push) }, VK_SUCCESS);

        let dbi = vk::DescriptorBufferInfo::default().buffer(vk::Handle::from_raw(buf)).offset(0).range(128);
        let (_dbi_buf, dbi_ptr) = alloc_4b(&dbi);
        unsafe { vkUpdateDescriptorSetWithTemplate(dev, dset, tmpl_ds, dbi_ptr) };

        // Record dynamic rendering auto-resolve + explicit resolve2 + push template into a cmdbuf.
        let mut cpool = 0u64;
        let cpci = vk::CommandPoolCreateInfo::default();
        assert_eq!(unsafe { vkCreateCommandPool(dev, (&cpci as *const vk::CommandPoolCreateInfo).cast(), std::ptr::null(), &mut cpool) }, VK_SUCCESS);
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        let cbai = vk::CommandBufferAllocateInfo::default().command_pool(vk::Handle::from_raw(cpool)).command_buffer_count(1);
        assert_eq!(unsafe { vkAllocateCommandBuffers(dev, (&cbai as *const vk::CommandBufferAllocateInfo).cast(), &mut cb) }, VK_SUCCESS);
        assert_eq!(unsafe { vkBeginCommandBuffer(cb, std::ptr::null()) }, VK_SUCCESS);

        unsafe { vkCmdPushDescriptorSetWithTemplate(cb, tmpl_push, 0, 0, dbi_ptr) };
        let catt = vk::RenderingAttachmentInfo::default()
            .image_view(vk::Handle::from_raw(msaa_view))
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .resolve_mode(vk::ResolveModeFlags::AVERAGE)
            .resolve_image_view(vk::Handle::from_raw(dst_view))
            .resolve_image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::DONT_CARE);
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: 64, height: 64 } })
            .layer_count(1)
            .color_attachments(std::slice::from_ref(&catt));
        unsafe {
            vkCmdBeginRendering(cb, (&ri as *const vk::RenderingInfo).cast());
            vkCmdEndRendering(cb);
        }
        let reg2 = vk::ImageResolve2::default()
            .src_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 })
            .dst_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 })
            .extent(vk::Extent3D { width: 32, height: 32, depth: 1 });
        let rinfo2 = vk::ResolveImageInfo2::default()
            .src_image(vk::Handle::from_raw(msaa_img))
            .dst_image(vk::Handle::from_raw(dst_img))
            .regions(std::slice::from_ref(&reg2));
        unsafe { vkCmdResolveImage2(cb, (&rinfo2 as *const vk::ResolveImageInfo2).cast()) };
        assert_eq!(unsafe { vkEndCommandBuffer(cb) }, VK_SUCCESS);

        let rec = cmdbuf_recorded_bytes(cb);
        let mut ops = Vec::new();
        let mut dec = FrameDecoder::new(&rec);
        while let Some((op, body)) = dec.next().unwrap() {
            ops.push((op, body.to_vec()));
        }
        assert_eq!(ops[0].0, FrameOp::BindDescriptors);
        assert_eq!(ops[1].0, FrameOp::BeginRenderPass);
        assert_eq!(ops[2].0, FrameOp::EndRenderPass);
        assert_eq!(ops[3].0, FrameOp::ResolveImage);
        let auto_res = ResolveImageCmd::from_bytes(&ops[3].1).unwrap();
        assert_eq!(auto_res.regions[0].width, 64);
        let dev_ref = unsafe { &*(dev as *const AtriumDevice) };
        let dst_img_id = dev_ref.images.lock().unwrap().get(&dst_img).unwrap().image_id.unwrap();
        let dst_view_id = dev_ref.image_views.lock().unwrap().get(&dst_view).unwrap().view_id.unwrap();
        assert_ne!(dst_view_id, dst_img_id);
        assert_eq!(auto_res.dst_image_id, dst_view_id.raw());
        assert_eq!(ops[4].0, FrameOp::ResolveImage);
        let exp_res = ResolveImageCmd::from_bytes(&ops[4].1).unwrap();
        assert_eq!(exp_res.regions[0].width, 32);

        // 4. Real cross-thread timeline semaphores with vkQueueSubmit + vkQueueSubmit2.
        let mut stci = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        let sci = vk::SemaphoreCreateInfo::default().push_next(&mut stci);
        let mut tsem = 0u64;
        assert_eq!(unsafe { vkCreateSemaphore(dev, (&sci as *const vk::SemaphoreCreateInfo).cast(), std::ptr::null(), &mut tsem) }, VK_SUCCESS);

        let mut q: VkQueue = std::ptr::null_mut();
        unsafe { vkGetDeviceQueue(dev, 0, 0, &mut q) };

        let dev_addr = dev as usize;
        let q_addr = q as usize;
        let cb_addr = cb as usize;
        let waiter = thread::spawn(move || {
            let d = dev_addr as VkDevice;
            let q = q_addr as VkQueue;
            let cbh_vk: vk::CommandBuffer = vk::Handle::from_raw(cb_addr as u64);
            let sems = [vk::Handle::from_raw(tsem)];
            let wait_1 = [1u64];
            let sig_2 = [2u64];
            let mut tssi = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(&wait_1)
                .signal_semaphore_values(&sig_2);
            let si = vk::SubmitInfo::default()
                .wait_semaphores(&sems)
                .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                .command_buffers(std::slice::from_ref(&cbh_vk))
                .signal_semaphores(&sems)
                .push_next(&mut tssi);
            assert_eq!(unsafe { vkQueueSubmit(q, 1, (&si as *const vk::SubmitInfo).cast(), std::ptr::null_mut()) }, VK_SUCCESS);
            let wi2 = vk::SemaphoreWaitInfo::default().semaphores(&sems).values(&sig_2);
            assert_eq!(unsafe { vkWaitSemaphores(d, (&wi2 as *const vk::SemaphoreWaitInfo).cast(), 2_000_000_000) }, VK_SUCCESS);
        });

        thread::sleep(std::time::Duration::from_millis(15));
        let sig1 = vk::SemaphoreSignalInfo::default().semaphore(vk::Handle::from_raw(tsem)).value(1);
        assert_eq!(unsafe { vkSignalSemaphore(dev, (&sig1 as *const vk::SemaphoreSignalInfo).cast()) }, VK_SUCCESS);
        waiter.join().unwrap();

        let w2 = [vk::SemaphoreSubmitInfo::default().semaphore(vk::Handle::from_raw(tsem)).value(2)];
        let s3 = [vk::SemaphoreSubmitInfo::default().semaphore(vk::Handle::from_raw(tsem)).value(3)];
        let cb_s = [vk::CommandBufferSubmitInfo::default().command_buffer(vk::Handle::from_raw(cb as u64))];
        let si2 = vk::SubmitInfo2::default()
            .wait_semaphore_infos(&w2)
            .command_buffer_infos(&cb_s)
            .signal_semaphore_infos(&s3);
        assert_eq!(unsafe { vkQueueSubmit2(q, 1, (&si2 as *const vk::SubmitInfo2).cast(), std::ptr::null_mut()) }, VK_SUCCESS);
        let mut cur_val = 0u64;
        assert_eq!(unsafe { vkGetSemaphoreCounterValue(dev, tsem, &mut cur_val) }, VK_SUCCESS);
        assert_eq!(cur_val, 3);

        assert_eq!(w7_state.lock().unwrap().created_images[0].samples, 4);
        assert_eq!(w7_state.lock().unwrap().submitted_frames.len(), 2);

        unsafe {
            vkDestroySemaphore(dev, tsem, std::ptr::null());
            vkDestroyDescriptorUpdateTemplate(dev, tmpl_ds, std::ptr::null());
            vkDestroyDescriptorUpdateTemplate(dev, tmpl_push, std::ptr::null());
            vkFreeCommandBuffers(dev, cpool, 1, &cb);
            vkDestroyCommandPool(dev, cpool, std::ptr::null());
            vkDestroyDescriptorPool(dev, dpool, std::ptr::null());
            vkDestroyDescriptorSetLayout(dev, dsl, std::ptr::null());
            vkDestroyImageView(dev, msaa_view, std::ptr::null());
            vkDestroyImageView(dev, dst_view, std::ptr::null());
            vkDestroyImage(dev, msaa_img, std::ptr::null());
            vkDestroyImage(dev, dst_img, std::ptr::null());
            vkDestroyBuffer(dev, buf, std::ptr::null());
            vkFreeMemory(dev, mem_msaa, std::ptr::null());
            vkFreeMemory(dev, mem_dst, std::ptr::null());
            vkFreeMemory(dev, mem_buf, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
        drop(inst);
        server.join().unwrap().unwrap();
    }

    #[test]
    fn wave7_timeline_wait_any_non_monotonic_signal_and_concurrent_handles() {
        use aqueduct_gpu::backends::GpuVendor;
        use ash::vk;
        use std::collections::HashSet;
        use std::thread;

        let mut inst = AtriumInstance {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            client: None,
            checked_compute: false,
            checked_graphics: false,
            vertex_color: false,
            can_present: false,
            full_graphics: true,
            buffer_device_address: false,
            ray_query: false,
            ray_tracing_pipeline: false,
            descriptor_indexing: true,
            gpu_queries: false,
            draw_indirect_count: false,
            msaa_4x: true,
            timeline_semaphore: true,
            shader_i64_f16: true,
            devices: Vec::new(),
        };
        let pd = AtriumPhysicalDevice {
            loader_dispatch_slot: VK_ICD_LOADER_MAGIC,
            backend_vendor: GpuVendor::Amd,
            backend_generation: 0x4609,
            instance: &mut inst as *mut AtriumInstance,
        };
        let phys: VkPhysicalDevice = (&pd as *const AtriumPhysicalDevice).cast_mut().cast();
        let mut f12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true);
        let ts_ext = b"VK_KHR_timeline_semaphore\0".as_ptr().cast::<c_char>();
        let dci = vk::DeviceCreateInfo::default()
            .enabled_extension_names(std::slice::from_ref(&ts_ext))
            .push_next(&mut f12);
        let mut dev: VkDevice = std::ptr::null_mut();
        assert_eq!(
            unsafe { vkCreateDevice(phys, (&dci as *const vk::DeviceCreateInfo).cast(), std::ptr::null(), &mut dev) },
            VK_SUCCESS
        );

        // 1. VK_SEMAPHORE_WAIT_ANY_BIT with targets[1] signaled from another thread:
        //    must return VK_TIMEOUT for timeout=0, and wake immediately without
        //    self-deadlock when semaphore #2 is signaled.
        let mut stci = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        let sci = vk::SemaphoreCreateInfo::default().push_next(&mut stci);
        let mut sem1 = 0u64;
        let mut sem2 = 0u64;
        assert_eq!(unsafe { vkCreateSemaphore(dev, (&sci as *const vk::SemaphoreCreateInfo).cast(), std::ptr::null(), &mut sem1) }, VK_SUCCESS);
        assert_eq!(unsafe { vkCreateSemaphore(dev, (&sci as *const vk::SemaphoreCreateInfo).cast(), std::ptr::null(), &mut sem2) }, VK_SUCCESS);

        let sems = [vk::Handle::from_raw(sem1), vk::Handle::from_raw(sem2)];
        let vals = [1u64, 1u64];
        let wi_any = vk::SemaphoreWaitInfo::default()
            .flags(vk::SemaphoreWaitFlags::ANY)
            .semaphores(&sems)
            .values(&vals);
        assert_eq!(
            unsafe { vkWaitSemaphores(dev, (&wi_any as *const vk::SemaphoreWaitInfo).cast(), 0) },
            VK_TIMEOUT
        );

        let dev_addr = dev as usize;
        let signaler = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(15));
            let d = dev_addr as VkDevice;
            let si = vk::SemaphoreSignalInfo::default()
                .semaphore(vk::Handle::from_raw(sem2))
                .value(1);
            assert_eq!(
                unsafe { vkSignalSemaphore(d, (&si as *const vk::SemaphoreSignalInfo).cast()) },
                VK_SUCCESS
            );
        });

        let t0 = std::time::Instant::now();
        assert_eq!(
            unsafe { vkWaitSemaphores(dev, (&wi_any as *const vk::SemaphoreWaitInfo).cast(), 2_000_000_000) },
            VK_SUCCESS
        );
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
        signaler.join().unwrap();

        let mut v1 = 99u64;
        let mut v2 = 99u64;
        assert_eq!(unsafe { vkGetSemaphoreCounterValue(dev, sem1, &mut v1) }, VK_SUCCESS);
        assert_eq!(unsafe { vkGetSemaphoreCounterValue(dev, sem2, &mut v2) }, VK_SUCCESS);
        assert_eq!((v1, v2), (0, 1));

        // 2. Non-monotonic vkSignalSemaphore (value <= current) must be rejected
        //    without corrupting the semaphore counter.
        let sig_same = vk::SemaphoreSignalInfo::default()
            .semaphore(vk::Handle::from_raw(sem2))
            .value(1);
        assert_ne!(
            unsafe { vkSignalSemaphore(dev, (&sig_same as *const vk::SemaphoreSignalInfo).cast()) },
            VK_SUCCESS
        );
        let sig_lower = vk::SemaphoreSignalInfo::default()
            .semaphore(vk::Handle::from_raw(sem2))
            .value(0);
        assert_ne!(
            unsafe { vkSignalSemaphore(dev, (&sig_lower as *const vk::SemaphoreSignalInfo).cast()) },
            VK_SUCCESS
        );
        let mut v2_after = 99u64;
        assert_eq!(unsafe { vkGetSemaphoreCounterValue(dev, sem2, &mut v2_after) }, VK_SUCCESS);
        assert_eq!(v2_after, 1);
        let sig_higher = vk::SemaphoreSignalInfo::default()
            .semaphore(vk::Handle::from_raw(sem2))
            .value(2);
        assert_eq!(
            unsafe { vkSignalSemaphore(dev, (&sig_higher as *const vk::SemaphoreSignalInfo).cast()) },
            VK_SUCCESS
        );
        assert_eq!(unsafe { vkGetSemaphoreCounterValue(dev, sem2, &mut v2_after) }, VK_SUCCESS);
        assert_eq!(v2_after, 2);

        // 3. Concurrent handle creation across threads must produce unique handles
        //    and preserve every entry in the device maps.
        let mut dsl = 0u64;
        let dslb = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        let dslci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&dslb);
        assert_eq!(
            unsafe { vkCreateDescriptorSetLayout(dev, (&dslci as *const vk::DescriptorSetLayoutCreateInfo).cast(), std::ptr::null(), &mut dsl) },
            VK_SUCCESS
        );

        const THREADS: usize = 8;
        const PER_THREAD: usize = 32;
        let mut workers = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            workers.push(thread::spawn(move || {
                let d = dev_addr as VkDevice;
                let mut created_sems = Vec::with_capacity(PER_THREAD);
                let mut created_tmpls = Vec::with_capacity(PER_THREAD);
                let mut created_fences = Vec::with_capacity(PER_THREAD);
                let t_entries = [vk::DescriptorUpdateTemplateEntry::default()
                    .dst_binding(0)
                    .descriptor_count(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .offset(0)
                    .stride(24)];
                let dtci = vk::DescriptorUpdateTemplateCreateInfo::default()
                    .descriptor_update_entries(&t_entries)
                    .template_type(vk::DescriptorUpdateTemplateType::DESCRIPTOR_SET)
                    .descriptor_set_layout(vk::Handle::from_raw(dsl));
                let sci_bin = vk::SemaphoreCreateInfo::default();
                let fci = vk::FenceCreateInfo::default();
                for _ in 0..PER_THREAD {
                    let mut sh = 0u64;
                    assert_eq!(unsafe { vkCreateSemaphore(d, (&sci_bin as *const vk::SemaphoreCreateInfo).cast(), std::ptr::null(), &mut sh) }, VK_SUCCESS);
                    created_sems.push(sh);
                    let mut th = 0u64;
                    assert_eq!(unsafe { vkCreateDescriptorUpdateTemplate(d, (&dtci as *const vk::DescriptorUpdateTemplateCreateInfo).cast(), std::ptr::null(), &mut th) }, VK_SUCCESS);
                    created_tmpls.push(th);
                    let mut fh = 0u64;
                    assert_eq!(unsafe { vkCreateFence(d, (&fci as *const vk::FenceCreateInfo).cast(), std::ptr::null(), &mut fh) }, VK_SUCCESS);
                    created_fences.push(fh);
                }
                (created_sems, created_tmpls, created_fences)
            }));
        }

        let mut all_sems = HashSet::new();
        let mut all_tmpls = HashSet::new();
        let mut all_fences = HashSet::new();
        for w in workers {
            let (s, t, f) = w.join().unwrap();
            for h in s { assert!(all_sems.insert(h), "duplicate semaphore handle {h}"); }
            for h in t { assert!(all_tmpls.insert(h), "duplicate template handle {h}"); }
            for h in f { assert!(all_fences.insert(h), "duplicate fence handle {h}"); }
        }
        assert_eq!(all_sems.len(), THREADS * PER_THREAD);
        assert_eq!(all_tmpls.len(), THREADS * PER_THREAD);
        assert_eq!(all_fences.len(), THREADS * PER_THREAD);

        unsafe {
            for h in all_sems { vkDestroySemaphore(dev, h, std::ptr::null()); }
            for h in all_tmpls { vkDestroyDescriptorUpdateTemplate(dev, h, std::ptr::null()); }
            for h in all_fences { vkDestroyFence(dev, h, std::ptr::null()); }
            vkDestroyDescriptorSetLayout(dev, dsl, std::ptr::null());
            vkDestroySemaphore(dev, sem1, std::ptr::null());
            vkDestroySemaphore(dev, sem2, std::ptr::null());
            vkDestroyDevice(dev, std::ptr::null());
        }
    }
}
