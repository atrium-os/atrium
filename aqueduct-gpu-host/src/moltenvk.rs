//! Tier-3 MoltenVK backend — host-side Vulkan via MoltenVK on macOS.
//!
//! Architecture per `docs/spec/aqueduct-gpu.md` §6.5: tier-3 is the
//! hardware-accelerated path. On macOS-HVF dev hosts it's MoltenVK
//! sitting on top of Metal. On real FreeBSD hardware (D5+) the same
//! aqueduct-gpu wire reaches an in-kernel atrium-gpu driver — this
//! file is the **dev/CI on macOS** half of that story.
//!
//! ## Phase 1.3b scope (this file)
//!
//! - **Construction**: load the Vulkan loader via [`ash::Entry`],
//!   create a `VkInstance`, pick a physical device (preferring an
//!   Apple integrated/discrete GPU when MoltenVK is in use), create
//!   a `VkDevice` with one graphics + transfer queue.
//! - **Identity/caps reporting**: handshake reports
//!   [`GpuVendor::Apple`] (when MoltenVK is the implementation;
//!   actual vendor for non-Apple Vulkan loaders) and `CAPS_COMPUTE
//!   | CAPS_COMPOSITION | CAPS_SHARE_SURFACE | CAPS_SPIRV_UPLOAD`.
//! - **submit_frame**: protocol-correct stub — signals fences
//!   immediately like [`StubBackend`](crate::StubBackend) does. Real
//!   `VkCommandBuffer` recording lands in a follow-on commit.
//!
//! ## What this file deliberately does NOT do yet
//!
//! - Recording draws into a real `VkCommandBuffer`
//! - SPIR-V → `MTLLibrary` compile (via SPIRV-Cross or direct)
//! - Frame command stream → vkCmd* translation
//! - Surface creation / WSI (this is a HEADLESS host — pixels flow
//!   back via OP_GPU_SHARE_SURFACE, not vkSwapchain)
//!
//! Each of these is its own commit in the 1.3b rollout.
//!
//! ## Fail-soft construction
//!
//! [`MoltenVkBackend::new`] returns `Err` if Vulkan isn't installed
//! on the host (no MoltenVK, no Vulkan loader). The daemon falls
//! back to [`SoftwareBackend`](crate::SoftwareBackend) in that case;
//! no other host code knows or cares which tier is active.

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use ash::{vk, Entry};
use ash::khr;

use aqueduct_gpu::backends::{BackendId, GpuVendor};
use aqueduct_gpu::ids::ResourceId;
use aqueduct_gpu::frame::FrameDecoder;
use aqueduct_gpu::opcodes::FrameOp;

use crate::backend::Backend;

/// A guest colour image, materialised lazily as a real `VkImage` the
/// first time a frame references it (so `image_created` — which arrives
/// before `set_image_format` — doesn't have to guess the format).
struct MvkImage {
    width:  u32,
    height: u32,
    format: vk::Format,
    image:  Option<vk::Image>,
    memory: Option<vk::DeviceMemory>,
}

/// A guest buffer, backed by a host-visible + coherent `VkBuffer` so
/// readback (`buffer_read_bytes`) sees device writes without an
/// explicit invalidate.
struct MvkBuffer {
    size:   u64,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
    /// A per-frame buffer's second side (`buffer_ring`): the CPU writes one
    /// side while the frame in flight reads the other, so a write never
    /// waits for the GPU. `side` is the side the next frame binds and the
    /// CPU writes now (0 = the primary, 1 = the alt); `dirty` after a flip
    /// until that side has been brought up to date from the other.
    ring: Option<RingSide>,
}

struct RingSide { buffer: vk::Buffer, memory: vk::DeviceMemory, mapped: *mut u8, side: u8, dirty: bool,
                  /// The device writes this buffer (statistics the CPU reads back): no host-side sync between the sides.
                  device_written: bool }

impl MvkBuffer {
    /// The VkBuffer a frame recorded now binds, and the CPU writes.
    fn bound(&self) -> vk::Buffer { match &self.ring { Some(r) if r.side == 1 => r.buffer, _ => self.buffer } }
    fn write_ptr(&self) -> *mut u8 { match &self.ring { Some(r) if r.side == 1 => r.mapped, _ => self.mapped } }
    fn other_ptr(&self) -> *mut u8 { match &self.ring { Some(r) if r.side == 1 => self.mapped, Some(r) => r.mapped, None => self.mapped } }
    /// After a flip: the write side takes the other side's content (the last
    /// complete state) before any new write lands on it.
    fn sync_ring(&mut self) {
        let size = usize::try_from(self.size).unwrap_or(usize::MAX);
        let (src, dst) = (self.other_ptr(), self.write_ptr());
        if let Some(r) = self.ring.as_mut() {
            if r.dirty && !r.device_written && !src.is_null() && !dst.is_null() && size <= isize::MAX as usize {
                // SAFETY: `src` and `dst` are distinct `vkMapMemory` regions of at least `size` bytes
                // for the primary and alt sides of this ring buffer, and `size <= isize::MAX`.
                unsafe { std::ptr::copy_nonoverlapping(src, dst, size); }
            }
            r.dirty = false;
        }
    }
}

/// Validate that `[offset, offset + len)` fits within `buf_size` and `isize::MAX` without wrapping.
fn checked_buffer_range(offset: u64, len: u64, buf_size: u64) -> Result<usize, String> {
    let end = offset.checked_add(len).ok_or_else(|| "offset+size overflow".to_string())?;
    if end > buf_size {
        return Err(format!("range end {end} exceeds buffer size {buf_size}"));
    }
    if end > isize::MAX as u64 {
        return Err(format!("range end {end} exceeds isize::MAX"));
    }
    Ok(offset as usize)
}

static SETTLE_FULL_NS: AtomicU64 = AtomicU64::new(0);
static SETTLE_FULL_N: AtomicU64 = AtomicU64::new(0);
static SETTLE_RING_NS: AtomicU64 = AtomicU64::new(0);

/// A per-slot staging buffer for `buffer_write_staged` (host-visible, mapped).
#[derive(Clone, Copy)]
struct Staging { buffer: vk::Buffer, memory: vk::DeviceMemory, mapped: *mut u8, cap: u64 }
// SAFETY: the mapped pointer is used only under the backend's locks, for the backend's lifetime.
unsafe impl Send for Staging {}
// SAFETY: Staging is only accessed while holding `self.staging` / `self.submit_lock`.
unsafe impl Sync for Staging {}

/// A GPU object a frame in flight may still use: destroyed when the newest
/// frame submitted at the time of the request has completed.
enum Grave { Accel(vk::AccelerationStructureKHR), Buffers(Vec<(vk::Buffer, vk::DeviceMemory)>), Image(vk::Image, vk::DeviceMemory) }

// SAFETY: the raw `mapped` pointer is only dereferenced under the
// backend's `submit_lock`/map lifetime; the VkBuffer + memory are owned
// for the backend's lifetime. The Backend trait requires Send+Sync.
unsafe impl Send for MvkBuffer {}
// SAFETY: MvkBuffer is stored inside `Mutex<HashMap<_, MvkBuffer>>` and only accessed under lock.
unsafe impl Sync for MvkBuffer {}

/// A built scene acceleration structure: one BLAS (a baked prefab mesh) +
/// a TLAS instancing it. The shader binds `tlas` as a
/// VK_DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR descriptor and ray-queries
/// it. `owned` holds every backing buffer (vertices, BLAS/TLAS storage,
/// instances, scratch) so they live as long as the structure is bound.
struct MvkAccel {
    tlas:  vk::AccelerationStructureKHR,
    /// The BLASes this TLAS instances (kept alive with the TLAS).
    #[allow(dead_code)] blases: Vec<vk::AccelerationStructureKHR>,
    /// Their device addresses (the TLAS instance references), so the TLAS
    /// alone can be rebuilt over a new instance set (`rebuild_scene_tlas`).
    blas_addrs: Vec<u64>,
    /// Buffers/memory backing the BLASes (live for the scene's lifetime).
    #[allow(dead_code)] owned: Vec<(vk::Buffer, vk::DeviceMemory)>,
    /// In-flight BLAS builds (`add_scene_blases_async`). Drained by
    /// `poll_scene_blases`, which also frees the build inputs.
    pending: Vec<PendingBuild>,
    /// Refit this scene's TLAS at the start of the next frame's command
    /// buffer (`refit_scene_tlas_inline`).
    inline_refit: bool,
    /// A full build (not a refit) of this scene's TLAS inside the next frame's
    /// command buffer: for an instance array whose COUNT changed since the last
    /// build (a refit over a different count is invalid).
    inline_build: bool,
    /// TLASes a refit or swap replaced and their buffers, each with the
    /// sequence number of the newest frame that may read it; back as spares
    /// when that frame completes. Kept HERE so the change-log compaction
    /// counts their sync positions (a set it cannot see had the log trimmed
    /// under it and, back as the spare, missed patches — stale LODs).
    tlas_retired: Vec<(u64, vk::AccelerationStructureKHR, TlasBufs)>,
    /// BLAS indices released by `free_scene_blas`, reused by the next
    /// single-BLAS `add_scene_blases_async_from` (so a streamed scene's
    /// index range — and the caller's per-BLAS tables — stay bounded).
    free_slots: Vec<u32>,
    /// Buffers backing the current TLAS (instances, storage, scratch).
    tlas_owned: Option<TlasBufs>,
    /// The previous TLAS's buffers, kept for the next rebuild (a rebuild
    /// that fits reuses them instead of three allocations + a map).
    /// Buffer sets no frame uses, for the next build (at most two kept).
    tlas_spares: Vec<TlasBufs>,
    /// An async TLAS rebuild in flight (`rebuild_scene_tlas_async`); swapped
    /// in by `poll_scene_tlas`.
    tlas_pending: Option<PendingTlas>,
    /// The scene's instance array (64 B Vulkan instance records, one per
    /// slot): the source of truth every TLAS build reads. Patched per slot
    /// by `update_scene_instance`; a build copies only the slots changed
    /// since its buffer set was last synced.
    inst_shadow: Vec<u8>,
    /// Slots changed since the oldest live buffer set was synced.
    inst_log: Vec<u32>,
    /// Bumped by `set_scene_instances` (a buffer set with another
    /// generation re-copies the whole array).
    inst_gen: u64,
}

/// The three buffers of one TLAS build: the mapped instance array, the
/// structure's storage and the build scratch, each with its capacity so a
/// later build can reuse the set.
struct TlasBufs {
    inst: vk::Buffer, inst_mem: vk::DeviceMemory, inst_map: *mut u8, inst_cap: u64,
    store: vk::Buffer, store_mem: vk::DeviceMemory, store_cap: u64,
    scratch: vk::Buffer, scratch_mem: vk::DeviceMemory, scratch_cap: u64,
    /// Instance-array generation this set's `inst` mirrors (0 = never).
    gen: u64,
    /// Position in `inst_log` up to which `inst` has been patched.
    synced: usize,
}
// SAFETY: `inst_map` is a host-visible `vkMapMemory` pointer owned by `TlasBufs` and
// only accessed while holding `accels` / `submit_lock`.
unsafe impl Send for TlasBufs {}
impl TlasBufs {
    fn fits(&self, inst: u64, store: u64, scratch: u64) -> bool {
        inst <= self.inst_cap && store <= self.store_cap && scratch <= self.scratch_cap
    }
    fn pairs(&self) -> [(vk::Buffer, vk::DeviceMemory); 3] {
        [(self.inst, self.inst_mem), (self.store, self.store_mem), (self.scratch, self.scratch_mem)]
    }
}

/// A TLAS being built while frames trace the current one.
struct PendingTlas {
    fence: vk::Fence,
    cb: vk::CommandBuffer,
    tlas: vk::AccelerationStructureKHR,
    owned: TlasBufs,
    size: u64,
    instances: u32,
}

/// One in-flight batch of BLAS builds: its fence + command buffer, the
/// index range it produces, and the buffers only the build reads
/// (vertex input, scratch), freed once the fence signals.
struct PendingBuild {
    fence: vk::Fence,
    cb: vk::CommandBuffer,
    first: u32,
    #[allow(dead_code)] count: u32,
    transient: Vec<(vk::Buffer, vk::DeviceMemory)>,
}

/// Frames in flight when AQUEDUCT_FRAMES_IN_FLIGHT is unset (`set_frames_in_flight`).
static FRAMES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(2);

/// The instance mask written FORCE_NO_OPAQUE (`set_nonopaque_instance_mask`).
static NONOPAQUE_MASK: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// MoltenVK's `vkSetWorkgroupSizeMVK` (its own export).
type SetWorkgroupSizeMvk = extern "C" fn(vk::ShaderModule, u32, u32, u32);

/// A symbol of the libMoltenVK image this process has loaded (the Vulkan
/// loader opens the ICD privately, so it is not in the global namespace):
/// the image found by name among the loaded ones, reopened NOLOAD.
#[cfg(not(target_os = "macos"))]
fn moltenvk_symbol(_name: &std::ffi::CStr) -> Option<*mut std::ffi::c_void> {
    None // MoltenVK exists only on macOS.
}

#[cfg(target_os = "macos")]
fn moltenvk_symbol(name: &std::ffi::CStr) -> Option<*mut std::ffi::c_void> {
    extern "C" {
        fn _dyld_image_count() -> u32;
        fn _dyld_get_image_name(i: u32) -> *const std::ffi::c_char;
        fn dlopen(p: *const std::ffi::c_char, m: i32) -> *mut std::ffi::c_void;
        fn dlsym(h: *mut std::ffi::c_void, s: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    }
    const RTLD_LAZY: i32 = 1;
    const RTLD_NOLOAD: i32 = 0x10;
    // SAFETY: dyld image count/name queries loaded Mach-O paths owned by dyld; `dlopen` with
    // `RTLD_NOLOAD` returns a handle to the already-loaded MoltenVK image and `dlsym`
    // looks up `name` (valid NUL-terminated CStr) within it.
    unsafe {
        for i in 0.._dyld_image_count() {
            let n = _dyld_get_image_name(i);
            if n.is_null() { continue; }
            if std::ffi::CStr::from_ptr(n).to_bytes().ends_with(b"libMoltenVK.dylib") {
                let h = dlopen(n, RTLD_LAZY | RTLD_NOLOAD);
                if h.is_null() { return None; }
                let f = dlsym(h, name.as_ptr());
                return (!f.is_null()).then_some(f);
            }
        }
    }
    None
}

/// Kernel capture for the native-Metal replay (orbis docs/METAL-BACKEND.md),
/// diagnostic only: AQUEDUCT_CAPTURE=<dir>,<pipeline id>,<frame seq>. Every
/// BLAS built is appended to <dir>/blas.bin, keyed by its device address
/// (the TLAS instance records' reference); at that frame's dispatch of that
/// pipeline the push constants, the bound buffers before and after the
/// dispatch (GPU copies; buffers over 512 MB, read-only inputs, from their
/// mapping), and each bound TLAS's instance records go beside it, listed in
/// manifest.txt.
struct KernelCapture { dir: std::path::PathBuf, pipeline: u32, frame: u64, geo: Mutex<CaptureGeo> }
struct CaptureGeo { file: Option<std::io::BufWriter<std::fs::File>>, off: u64, by_addr: HashMap<u64, (u64, u64)> }
static KCAP: std::sync::OnceLock<Option<KernelCapture>> = std::sync::OnceLock::new();
fn kernel_capture() -> Option<&'static KernelCapture> {
    KCAP.get_or_init(|| {
        let spec = std::env::var("AQUEDUCT_CAPTURE").ok()?;
        let mut it = spec.split(',');
        let dir = std::path::PathBuf::from(it.next()?);
        let p = it.next()?.trim();
        let pipeline = match p.strip_prefix("0x") { Some(h) => u32::from_str_radix(h, 16).ok()?, None => p.parse().ok()? };
        let frame = it.next()?.trim().parse().ok()?;
        if let Err(e) = std::fs::create_dir_all(&dir) { eprintln!("aqueduct: kernel capture: {}: {e}", dir.display()); return None; }
        eprintln!("aqueduct: kernel capture armed: pipeline {pipeline:#x} at frame {frame} -> {}", dir.display());
        Some(KernelCapture { dir, pipeline, frame, geo: Mutex::new(CaptureGeo { file: None, off: 0, by_addr: HashMap::new() }) })
    }).as_ref()
}
impl KernelCapture {
    fn add_blas(&self, addr: u64, v: &[f32]) {
        use std::io::Write;
        let mut g = self.geo.lock().unwrap();
        if g.file.is_none() {
            match std::fs::File::create(self.dir.join("blas.bin")) {
                Ok(f) => g.file = Some(std::io::BufWriter::with_capacity(1 << 24, f)),
                Err(e) => { eprintln!("aqueduct: kernel capture: blas.bin: {e}"); return; }
            }
        }
        // SAFETY: `v` is a valid `&[f32]`, so `v.as_ptr() as *const u8` is valid for `v.len() * 4` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) };
        let off = g.off;
        if let Some(f) = g.file.as_mut() { if let Err(e) = f.write_all(bytes) { eprintln!("aqueduct: kernel capture: blas.bin: {e}"); return; } }
        g.off += bytes.len() as u64;
        g.by_addr.insert(addr, (off, v.len() as u64));
    }
}
/// One captured dispatch, written out after its frame completes.
struct CapRec {
    pipeline: u32, frame: u64, push: Vec<u8>, groups: [u32; 3],
    /// (binding, size, pre copy, post copy, or the guest mapping for a large input)
    bufs: Vec<(u32, u64, *mut u8, *mut u8, *mut u8)>,
    /// (binding, instance records, note)
    tlas: Vec<(u32, Vec<u8>, String)>,
    temps: Vec<(vk::Buffer, vk::DeviceMemory)>,
}

/// Native kernels (`set_native_kernels`, before `new`).
static NATIVE_KERNELS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// An MSL compute kernel for MoltenVK's direct-MSL path
/// ([`MoltenVkBackend::create_compute_pipeline_msl`]): entry `main0`, the
/// push constants at `[[buffer(0)]]` and binding b at `[[buffer(b + 1)]]`
/// (MoltenVK's discrete binding for aqueduct's layouts), `threads` the
/// threadgroup size (its [numthreads]).
#[derive(Clone, Copy, Debug)]
pub struct MslKernel<'a> {
    /// The kernel: MSL source, or a library compiled from it (`metallib`,
    /// with the caller's compile options — e.g. fast maths for one kernel).
    pub code: MslCode<'a>,
    /// The threadgroup size (x, y, z).
    pub threads: [u32; 3],
}

/// [`MslKernel`] code: source (MoltenVK compiles it at pipeline creation with
/// its own options) or a compiled Metal library.
#[derive(Clone, Copy, Debug)]
pub enum MslCode<'a> {
    /// MSL source text.
    Source(&'a str),
    /// A `.metallib` (xcrun metal + metallib).
    Library(&'a [u8]),
}

/// One TLAS instance for [`MoltenVkBackend::build_scene_tlas`]: which BLAS
/// it instances, its 24-bit custom index (readable in the kernel as the
/// ray query's committed instance ID — e.g. an attribute-table base), and a
/// row-major 3×4 object-to-world transform.
#[derive(Clone, Copy, Debug)]
pub struct SceneInstance {
    /// Index into the `blases` slice passed to `build_scene_tlas`.
    pub blas: u32,
    /// 24-bit instance custom index (`RayQuery::CommittedInstanceID()` in
    /// the kernel) in the low 24 bits; the high 8 bits are the instance
    /// mask a ray's cull mask is ANDed with (0 = 0xFF, visible to every ray).
    pub custom_index: u32,
    /// Row-major 3×4 object-to-world transform.
    pub transform: [f32; 12],
}
// SAFETY: `MvkAccel` owns Vulkan AS handles and mapped `TlasBufs` pointers accessed
// exclusively under `self.accels` mutex and retired only after frame completion.
unsafe impl Send for MvkAccel {}
// SAFETY: see `Send` impl above; all access to `MvkAccel` is synchronized by `self.accels`.
unsafe impl Sync for MvkAccel {}

/// A guest graphics pipeline. The VS+FS SPIR-V is stashed at create
/// time, but the real `VkPipeline` is materialised **lazily** on first
/// draw — the colour-attachment format (needed for the pipeline's
/// render pass, and for Vulkan render-pass compatibility with the
/// per-frame render pass) isn't known until `BeginRenderPass` picks a
/// target. `materialized` caches it for the format last drawn with.
struct MvkPipeline {
    vs_spirv:     Vec<u8>,
    fs_spirv:     Vec<u8>,
    materialized: Option<MvkPipelineVk>,
}

/// A compute pipeline: realised eagerly at create time (no
/// render-pass/format dependency, unlike graphics pipelines).
struct MvkComputePipeline {
    pipeline:    vk::Pipeline,
    layout:      vk::PipelineLayout,
    dset_layout: vk::DescriptorSetLayout,
    module:      vk::ShaderModule,
    push_size:   u32,
    /// Storage-buffer bindings in the dset layout. Descriptor
    /// writes clip to this: in-stream bindings PERSIST across
    /// dispatches by design, so a stale binding 7 from an
    /// 8-binding pass must not be written into a 4-binding
    /// pipeline's set (invalid update -> poisoned descriptors).
    ssbo_count:  u32,
    /// Binding indices whose descriptor type is
    /// VK_DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR (the rest are storage
    /// buffers). Written from the accel map, not the buffer map, at dispatch.
    as_bindings: Vec<u32>,
}

/// The realised Vulkan objects for an `MvkPipeline` at a specific
/// colour format.
struct MvkPipelineVk {
    format:      vk::Format,
    pipeline:    vk::Pipeline,
    layout:      vk::PipelineLayout,
    render_pass: vk::RenderPass,
    vs:          vk::ShaderModule,
    fs:          vk::ShaderModule,
}

/// The GPU sync point handed to the host-split callback (`set_host_split`):
/// the host's own command stream (Metal, through VK_EXT_metal_objects) must
/// wait until `event` reaches `wait` before its first read and set it to
/// `signal` after its last write; the frame's next Vulkan work waits for
/// `signal`. `event` is an `id<MTLSharedEvent>` (0: no sync available — the
/// two streams are then unordered; logged).
///
/// Without it, MoltenVK's command buffers and the host's on the same Metal
/// queue overlapped (MoltenVK's resources are untracked): the MetalFX output
/// was read before it was written and every frame showed the previous one,
/// and the interpolator read the display image before it was written — its
/// in-between frame went half a frame BACK (measured 2026-10-02, a 3 m/s
/// strafe: +16 px against native, generated +8 px the wrong way).
#[derive(Clone, Copy, Debug, Default)]
pub struct HostSync {
    /// `id<MTLSharedEvent>` as an integer (0: no sync).
    pub event: u64,
    /// Wait for this value before the first read.
    pub wait: u64,
    /// Set this value after the last write.
    pub signal: u64,
}

/// Tier-3 Vulkan backend. Wraps a loaded `VkInstance` + `VkDevice`.
///
/// One instance per host endpoint; `submit_frame` is internally
/// serialised by tiny-skia in the SW path and by a shared graphics
/// queue here. Multiple guest connections share the same VkDevice;
/// per-session isolation is the [session
/// layer](crate::session)'s job.
///
/// **Owned resources** (drop order matters):
///   1. `device`  — must be destroyed before instance
///   2. `instance`
///   3. `entry`   — last (owns the dlopen handle on the loader)
pub struct MoltenVkBackend {
    /// Submission counter for telemetry.
    submissions: AtomicU64,

    /// Selected physical device. Cached so handshake can synthesise
    /// a stable [`BackendId`] without re-querying.
    physical: vk::PhysicalDevice,
    /// Vendor reported by the physical device (Apple under MoltenVK,
    /// AMD/Intel/NVIDIA on Linux dev hosts).
    vendor: GpuVendor,
    /// Driver / device generation. We pack the major-API number.
    generation: u16,

    /// Logical device.
    device: ash::Device,
    /// One graphics+transfer queue (`VK_QUEUE_GRAPHICS_BIT |
    /// VK_QUEUE_TRANSFER_BIT`). Held for later `vkQueueSubmit` calls.
    _queue: vk::Queue,
    /// The present thread's queue: the frame family's second queue, or the
    /// frame queue itself when the family has only one.
    present_queue: vk::Queue,
    /// Frame interpolation's pacer and, for the standard one, the
    /// VK_KHR_present_wait loader (VK_KHR_present_id enabled with it).
    pacer: PacerKind,
    present_wait: Option<khr::present_wait::Device>,
    _queue_family: u32,
    /// vkExportMetalObjectsEXT (VK_EXT_metal_objects), when the device has
    /// it: the Metal objects behind the device, the frame queue and a
    /// buffer's memory, for Metal-side passes (MetalFX) on the same queue.
    export_metal: Option<vk::PFN_vkExportMetalObjectsEXT>,
    /// The FrameOp::HostSplit callback (`set_host_split`).
    host_split: Mutex<Option<Box<dyn Fn(u32, HostSync) -> bool + Send + Sync>>>,
    /// The host splits' timeline semaphore and its MTLSharedEvent (HostSync),
    /// and the last value handed out.
    split_sync: Option<(vk::Semaphore, u64)>,
    split_val: AtomicU64,
    /// VK_GOOGLE_display_timing, when the device has it: every present is
    /// tagged with its frame's sequence number and its actual on-screen time
    /// read back (`present_timings`) — the latency probe.
    disp_timing: Option<ash::google::display_timing::Device>,
    /// The present timings read back so far, not yet taken by
    /// `present_timings` (the backend reads the extension's history once per
    /// frame: it paces the generated frames by it, and the read consumes it).
    timings: Mutex<std::collections::VecDeque<(u32, u64)>>,

    /// VkInstance. Stays alive until `Drop`.
    instance: ash::Instance,
    /// The Vulkan loader. Stays alive until `Drop`. Box keeps it
    /// pointer-stable for ash's internal references.
    _entry: Box<Entry>,

    /// Command pool (transient, resettable) for per-submit command
    /// buffers. Guarded by `submit_lock`.
    cmd_pool: vk::CommandPool,
    /// Queue + pool for acceleration-structure builds: a SECOND queue
    /// family when the device offers one (MoltenVK exposes several, each
    /// its own Metal command queue), so builds overlap frames on the GPU
    /// instead of sitting in front of the next frame on the one queue. The
    /// host orders everything through fences (a build's outputs are used
    /// only after its fence was observed), so no cross-queue semaphores.
    /// Same as the main queue/pool when there is no second family or
    /// AQUEDUCT_GPU_SINGLE_QUEUE is set.
    build_queue: vk::Queue,
    build_pool: vk::CommandPool,
    /// Physical-device memory properties, cached for memory-type
    /// selection.
    mem_props: vk::PhysicalDeviceMemoryProperties,
    /// Guest image id → materialised `VkImage`.
    images: Mutex<HashMap<u32, MvkImage>>,
    /// Guest buffer id → host-visible `VkBuffer`.
    buffers: Mutex<HashMap<u32, MvkBuffer>>,
    /// Guest pipeline id → materialised graphics pipeline.
    pipelines: Mutex<HashMap<u32, MvkPipeline>>,
    /// Guest pipeline id → compute pipeline (the engine-bundle
    /// path: SPIR-V compute kernels dispatched via FrameOp::Dispatch).
    compute_pipelines: Mutex<HashMap<u32, MvkComputePipeline>>,
    /// Storage-buffer bindings staged for the next Dispatch
    /// (binding → guest buffer id), like Tier-2's
    /// `bind_compute_storage_buffer`. Drained per dispatch.
    compute_binds: Mutex<HashMap<u32, u32>>,
    /// Descriptor pool for per-dispatch sets; reset at the top of
    /// every `record_and_submit`.
    desc_pool: std::sync::Mutex<[(vk::DescriptorPool, u32); 2]>,
    /// Serialises command-buffer record + submit (one graphics queue).
    submit_lock: Mutex<()>,
    /// Frames submitted so far (the sequence number of the next is +1).
    frame_seq: AtomicU64,
    /// Objects deferred while no frame was pending at the moment of the next submit.
    graveyard: Mutex<Vec<Grave>>,
    /// Writes queued for the next frame's command buffer (`buffer_write_staged`):
    /// copied from a per-slot staging buffer at the start of the frame, in
    /// queue order — no wait for the frame in flight, no race with it.
    staged: Mutex<Vec<(u32, u64, Vec<u8>)>>,
    staging: Mutex<[Option<Staging>; 2]>,

    /// 2-slot TIMESTAMP query pool for measured GPU exec time (null if the
    /// device/queue doesn't support timestamps). Reused per submit —
    /// `submit_lock` serialises access. The measured-truth half of the
    /// device-model calibration (D-M6): real silicon time to ground the
    /// analytic roofline against.
    query_pool: vk::QueryPool,
    /// Nanoseconds per timestamp tick (`VkPhysicalDeviceLimits::
    /// timestampPeriod`).
    timestamp_period_ns: f32,
    /// Last measured GPU exec time, nanoseconds (0 until first timed frame).
    last_gpu_ns: AtomicU64,
    /// The in-frame TLAS refits' GPU time in the last timed frame (top stamp to the stamp after them), ns.
    last_refit_ns: AtomicU64,
    /// Per-dispatch GPU time of the last timed frame, ns, in dispatch order
    /// (a timestamp after every compute dispatch, up to `DISPATCH_STAMPS`).
    last_dispatch_ns: Mutex<Vec<u64>>,
    /// Cumulative measured GPU exec time across all timed frames, ns.
    total_gpu_ns: AtomicU64,
    /// Whether VK_KHR_acceleration_structure + VK_KHR_ray_query were enabled at
    /// device creation (HW ray-tracing for the instanced-mesh path available).
    ray_query: bool,
    /// Native kernels are on (`set_native_kernels`, MoltenVK, discrete
    /// binding): MoltenVK's workgroup-size setter for MSL modules.
    native_wg: Option<SetWorkgroupSizeMvk>,
    /// A 64-byte buffer copied within after each timed dispatch when native
    /// kernels are on (`record`): it ends MoltenVK's compute encoder, where
    /// its deferred timestamps land (lazily created).
    timing_break: Mutex<Option<(vk::Buffer, vk::DeviceMemory)>>,
    /// VK_KHR_acceleration_structure device function loader (BLAS/TLAS build +
    /// device-address queries). `Some` iff `ray_query`.
    as_device: Option<khr::acceleration_structure::Device>,
    /// VK_EXT_external_memory_host loader (`Some` when the device offers
    /// it): page-aligned host memory bound as a buffer WITHOUT a copy —
    /// MoltenVK wraps it with `newBufferWithBytesNoCopy`, which on unified
    /// memory means the GPU reads the caller's own pages.
    host_import: Option<ash::ext::external_memory_host::Device>,
    /// `minImportedHostPointerAlignment` (the host page size; 0 = no import).
    host_page: u64,
    /// Built scene acceleration structures, keyed by ResourceId. A dispatch
    /// binding that resolves here is written as an AS descriptor, not a buffer.
    accels: Mutex<HashMap<u32, MvkAccel>>,
    /// Per-binding acceleration-structure stash for the next Dispatch (mirror
    /// of `compute_binds` for the AS descriptor type).
    compute_accel_binds: Mutex<HashMap<u32, u32>>,
    /// Set once a submission timed out: the queue may be wedged, so the
    /// owner should stop using this backend (and must not wait on it —
    /// `Drop` skips device_wait_idle when set).
    stalled: std::sync::atomic::AtomicBool,
    /// Window presentation (`attach_metal_layer`): the surface/swapchain
    /// loaders (`Some` when the instance and device offer them) and the
    /// attached swapchain.
    surface_i: Option<khr::surface::Instance>,
    metal_i: Option<ash::ext::metal_surface::Instance>,
    swap_d: Option<khr::swapchain::Device>,
    swap: std::sync::Arc<Mutex<Option<Swap>>>,
    /// Serialises the vkQueue* calls on the frame queue between the render
    /// thread and the present thread (a VkQueue is externally synchronised).
    /// Lock order: submit_lock → swap → qlock; never take `swap` under it.
    qlock: std::sync::Arc<Mutex<()>>,
    /// Frame interpolation's present thread and its staging slots.
    fgp: Mutex<FgPresent>,
    /// The submitted frames not yet waited for (`set_async_frames(true)`),
    /// oldest first — at most two in flight: the next record waits for the
    /// frame two back (whose slot it reuses), a write to a ring buffer for
    /// the same, a write to any other buffer and every read for all of them.
    pending: Mutex<std::collections::VecDeque<Pending>>,
    async_frames: std::sync::atomic::AtomicBool,
}

/// An attached CAMetalLayer swapchain; the frame's output buffer is copied
/// to `stage` (RGBA8) and blitted to the acquired image (BGRA8: the blit
/// swizzles and scales) at the end of the frame's command buffer.
struct Swap {
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    /// Acquire semaphores (a ring) and one render-done semaphore per image.
    acquire: Vec<vk::Semaphore>,
    done: Vec<vk::Semaphore>,
    ring: usize,
    stage: Option<(vk::Image, vk::DeviceMemory, u32, u32)>,
    /// The buffer presented at the end of the next frame: (buffer id, w, h),
    /// tightly packed RGBA8 rows.
    src: Option<(u32, u32, u32)>,
    /// A generated frame shown before the real one (frame interpolation,
    /// `set_present_pre`): its buffer id (same size and layout as `src`) and
    /// the base frame period (ns) the two are paced by.
    pre: Option<(u32, u64)>,
    mode: vk::PresentModeKHR,
    stale: bool,
}

// ─── Frame interpolation: the present thread ─────────────────────────────
//
// With a generated frame before each real one, a frame needs two drawables
// and a CAMetalLayer has at most three. Acquiring both on the render thread
// waited until the previous real frame was on screen (it is held half a
// period after its generated one), and with one frame in flight the next
// frame waited for that: the display chain set the rate — 17 real fps
// against 29 (2026-10-02). Instead the frame's tail copies the two images
// into a staging slot and hands them over; this thread acquires, blits and
// presents with the pacing, and the render loop never waits for a drawable.
// Mailbox: the thread takes the newest job; older ones are only waited on
// (their ready semaphores) and dropped, so latency cannot build up.

/// Staging slots (each one generated + one real image).
const FG_SLOTS: usize = 3;

/// How frame interpolation's two images per frame are paced: the generated
/// frame half a period after the previous real one, its real frame half a
/// period after it. AQUEDUCT_PACER=host|none chooses; the default is
/// `HostTimed` where the driver has VK_KHR_present_id + VK_KHR_present_wait,
/// else `None` (logged).
#[derive(Clone, Copy, PartialEq, Debug)]
enum PacerKind {
    /// Standard Vulkan: the present thread TIMES ITS PRESENT CALLS — the
    /// generated image as soon as it is blitted, the real one half a period
    /// after the frame's hand-off, either at least a quarter period after the
    /// previous call (the display latency is about constant, so the images
    /// reach the screen the same distance apart). VK_KHR_present_wait is
    /// back-pressure only (the present three back must be on screen).
    /// Waiting for each image to show and then sleeping half a period put the
    /// whole present-to-screen latency into every step (78 ms a pair against a
    /// 38 ms frame, 2026-10-02). It replaced the MoltenVK fork's present
    /// patches (bits 63/62 of desiredPresentTime), which measured worse:
    /// 96.7 ms against 80, uneven intervals.
    HostTimed,
    /// Both images presented as soon as they are ready: the generated one
    /// may never be seen (measured 6–8 µs on screen, 2026-10-02).
    None,
}

/// AQUEDUCT_PRESENT_PROF=1: where the present thread's time goes (ns summed
/// over 120 jobs: wait for a job, acquire ×2, submit, present ×2, blit
/// fence) and the render thread's waits for the queue lock.
static FG_PROF: Mutex<([u64; 10], u32)> = Mutex::new(([0; 10], 0));
static QLOCK_WAIT_NS: AtomicU64 = AtomicU64::new(0);
/// The render thread's wait for a parked pair after its frame completed
/// (fg_direct): the cost of pacing the render loop to the display chain.
static FG_DIRECT_WAIT_NS: AtomicU64 = AtomicU64::new(0);
fn fg_prof_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("AQUEDUCT_PRESENT_PROF").is_some())
}

struct FgJob {
    slot: usize,
    gen: vk::Image,
    real: vk::Image,
    w: u32,
    h: u32,
    seq: u64,
    /// Half the host's period hint (ns): the pacing duration until the
    /// thread has measured the hand-off period itself.
    half_ns: u64,
    /// When the frame was known complete and handed over (host ns): the
    /// interval between hand-offs is the render period the pair is paced by —
    /// the render loop never waits for the display, so pacing cannot feed
    /// back into it.
    t_ready: u64,
    /// The two drawables (generated, real) the frame's own command buffer
    /// already blitted into — taken from the thread's parked ones; the thread
    /// only times their presents. None: the staged path (the thread blits).
    direct: Option<[(vk::SwapchainKHR, u32); 2]>,
    /// Signalled when the direct blit is done (null: staged).
    blit_fence: vk::Fence,
}

#[derive(Default)]
struct FgQueue {
    jobs: std::collections::VecDeque<FgJob>,
    /// The thread holds a job (acquiring, blitting, presenting, or waiting
    /// for its blit to finish).
    busy: bool,
    quit: bool,
    /// The thread gave up (a blit that never finished): the frame tail falls
    /// back to presenting on the render thread.
    dead: bool,
    used: [bool; FG_SLOTS],
    /// The render period, smoothed over EVERY hand-off (render thread): the
    /// thread sees only the jobs it takes, and measuring between those (2–3
    /// frames apart once the mailbox drops some) inflated the period and
    /// slowed the pacing into more drops (2026-10-02).
    last_ready: u64,
    period_ns: u64,
    /// Drawables the thread acquired ahead (fence waited, CAMetalDrawable
    /// fetched) for the next frame's tail to blit into in its own command
    /// buffer. Blits on the thread's queue waited behind the next frame's
    /// render (34–36 ms a pair, 2026-10-02); in the frame they cost nothing.
    parked: Vec<(vk::SwapchainKHR, u32)>,
    /// Drawables acquired and not yet presented (parked, taken by a frame, or
    /// held by the thread). One is always on screen, so at most two can be:
    /// acquiring a third blocked in nextDrawable until its 1 s timeout while
    /// the pair that would free one waited behind it (2026-10-02).
    outstanding: u32,
    /// On quit, present the parked drawables (frame generation turned off:
    /// the inline path needs them back; a core swapchain cannot release an
    /// acquired image unpresented). Otherwise they go with the swapchain.
    present_parked: bool,
}

struct FgShared {
    q: Mutex<FgQueue>,
    cv: std::sync::Condvar,
}

struct FgSlot {
    gen: (vk::Image, vk::DeviceMemory),
    real: (vk::Image, vk::DeviceMemory),
    /// The between-frames blit into parked drawables (`fg_direct`): its
    /// command buffer (frame pool, render thread only) and fence.
    cb: vk::CommandBuffer,
    fence: vk::Fence,
}

#[derive(Default)]
struct FgPresent {
    shared: Option<std::sync::Arc<FgShared>>,
    thread: Option<std::thread::JoinHandle<()>>,
    slots: Vec<FgSlot>,
    w: u32,
    h: u32,
}

struct FgCtx {
    dev: ash::Device,
    /// vkExportMetalObjectsEXT: asking for an acquired image's MTLTexture
    /// makes MoltenVK fetch its CAMetalDrawable now (see the thread).
    export_metal: Option<vk::PFN_vkExportMetalObjectsEXT>,
    sd: khr::swapchain::Device,
    queue: vk::Queue,
    qfam: u32,
    /// The frame queue's lock: taken for presents (they and the render
    /// thread's timing reads use the swapchain).
    qlock: std::sync::Arc<Mutex<()>>,
    /// The lock for this thread's submits: the frame queue's own when it
    /// shares that queue, else one of its own.
    slock: std::sync::Arc<Mutex<()>>,
    swap: std::sync::Arc<Mutex<Option<Swap>>>,
    sh: std::sync::Arc<FgShared>,
    timing: bool,
    log: bool,
    pacer: PacerKind,
    present_wait: Option<khr::present_wait::Device>,
}

// The profiler laps (`lap!`) reset their clock after the last lap too.
#[allow(unused_assignments)]
fn fg_present_thread(c: FgCtx) {
    let ql = || c.qlock.lock().unwrap_or_else(|e| e.into_inner());
    let sl = || c.slock.lock().unwrap_or_else(|e| e.into_inner());
    let dev = &c.dev;
    // Per image of the pair (staged path): a command buffer and a fence; one
    // acquire fence.
    // SAFETY: `c.dev` and `c.qfam` are valid for the lifetime of the present thread.
    let setup = unsafe {
        dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(c.qfam)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .and_then(|pool| {
                let cbs = dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(2))?;
                let f0 = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
                let f1 = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
                let acq_fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
                Ok((pool, [cbs[0], cbs[1]], [f0, f1], acq_fence))
            })
    };
    let (pool, cbs, fences, acq_fence) = match setup {
        Ok(v) => v,
        Err(e) => {
            log::error!("MoltenVk present thread: setup {e:?}");
            let mut q = c.sh.q.lock().unwrap();
            q.dead = true; q.jobs.clear(); q.used = [false; FG_SLOTS];
            c.sh.cv.notify_all();
            return;
        }
    };
    let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
    let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let barrier = |img, from, to, sa, da| vk::ImageMemoryBarrier::default().image(img).subresource_range(range)
        .old_layout(from).new_layout(to).src_access_mask(sa).dst_access_mask(da)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
    // The swapchain's handles: not recreated or destroyed while this thread
    // runs (recreate and detach stop it first).
    let handles = || {
        let g = c.swap.lock().unwrap();
        g.as_ref().and_then(|sw| (!sw.stale && sw.swapchain != vk::SwapchainKHR::null()).then(|| (sw.swapchain, sw.images.clone(), sw.done.clone(), sw.extent)))
    };
    // One drawable: acquired with a FENCE, waited here, unlocked (MoltenVK's
    // submit blocks the calling thread until an acquire semaphore signals),
    // and its CAMetalDrawable fetched now (MoltenVK takes it lazily, at the
    // first use of the texture — inside a submit; 8–12 ms a frame).
    let acquire_one = |sc: vk::SwapchainKHR, images: &[vk::Image]| -> Option<u32> {
        let t0 = MoltenVkBackend::host_time_ns();
        // SAFETY: `sc` and `acq_fence` are valid live Vulkan handles; `acq_fence` is unsignalled.
        let idx = match unsafe { c.sd.acquire_next_image(sc, 1_000_000_000, vk::Semaphore::null(), acq_fence) } {
            Ok((i, _)) => i,
            Err(e) => { log::warn!("MoltenVk present thread: acquire {e:?}"); return None; }
        };
        // SAFETY: `acq_fence` is valid and owned by this thread.
        let w = unsafe { dev.wait_for_fences(&[acq_fence], true, 1_000_000_000) };
        // SAFETY: `acq_fence` is no longer in flight after wait_for_fences.
        unsafe { let _ = dev.reset_fences(&[acq_fence]); }
        if let Err(e) = w { log::warn!("MoltenVk present thread: acquire fence {e:?}"); return None; }
        let Some(&img) = images.get(idx as usize) else {
            log::warn!("MoltenVk present thread: acquired index {idx} out of bounds ({})", images.len());
            return None;
        };
        if let Some(f) = c.export_metal {
            let mut ti = vk::ExportMetalTextureInfoEXT::default().image(img).plane(vk::ImageAspectFlags::PLANE_0);
            let mut info = vk::ExportMetalObjectsInfoEXT::default().push_next(&mut ti);
            let t1 = MoltenVkBackend::host_time_ns();
            // SAFETY: `f` is `vkExportMetalObjectsEXT` queried for `dev`, and `info` points to stack `ti`.
            unsafe { f(dev.handle(), &mut info) };
            if c.log { eprintln!("acquire-one idx {idx} acquire+fence {:.1} ms drawable {:.1} ms", (t1 - t0) as f64 * 1e-6, (MoltenVkBackend::host_time_ns() - t1) as f64 * 1e-6); }
        }
        Some(idx)
    };
    let mark_stale = || { if let Some(sw) = c.swap.lock().unwrap().as_mut() { sw.stale = true; } };
    // A precise wait: the OS sleep overshoots by milliseconds (macOS
    // coalesces timers — two half-period sleeps took 47–50 ms against a 40 ms
    // frame, 2026-10-02), so sleep to 1.5 ms short and yield the rest.
    let sleep_until = |t: u64| loop {
        let now = MoltenVkBackend::host_time_ns();
        if now >= t { break; }
        let left = t - now;
        if left > 2_000_000 { std::thread::sleep(std::time::Duration::from_nanos(left - 1_500_000)); } else { std::thread::yield_now(); }
    };
    // Pacer state: present ids (strictly increasing per swapchain), the last
    // present call, recent (swapchain, id) for the back-pressure.
    let mut next_id: u64 = 1;
    let mut last_call: Option<u64> = None;
    let mut ids: std::collections::VecDeque<(vk::SwapchainKHR, u64)> = std::collections::VecDeque::new();
    let mut tw = std::time::Instant::now();
    loop {
        // Keep two drawables parked for the next frame's tail.
        loop {
            {
                let q = c.sh.q.lock().unwrap();
                if q.quit || !q.jobs.is_empty() || q.parked.len() >= 2 || q.outstanding >= 2 { break; }
            }
            let Some((sc, images, _, _)) = handles() else { break };
            match acquire_one(sc, &images) {
                Some(idx) => { let mut q = c.sh.q.lock().unwrap(); q.parked.push((sc, idx)); q.outstanding += 1; c.sh.cv.notify_all(); }
                None => { mark_stale(); break; }
            }
        }
        let mut pr = [0u64; 10];
        let job = {
            let mut q = c.sh.q.lock().unwrap();
            while q.jobs.is_empty() && !q.quit && (q.parked.len() >= 2 || q.outstanding >= 2 || handles().is_none()) { q = c.sh.cv.wait_timeout(q, std::time::Duration::from_millis(200)).unwrap().0; }
            if q.jobs.is_empty() && !q.quit { continue; }   // top up again
            let Some(job) = q.jobs.pop_front() else { break };
            q.busy = true;
            job
        };
        pr[0] = tw.elapsed().as_nanos() as u64;
        pr[9] = job.direct.is_some() as u64;
        let half = job.half_ns;
        let period_ns = 2 * half;
        let mut t = std::time::Instant::now();
        macro_rules! lap { ($k:expr) => {{ pr[$k] += t.elapsed().as_nanos() as u64; t = std::time::Instant::now(); }}; }
        let mut stale = false;
        let mut submitted = [false; 2];
        let mut gen_call: Option<u64> = None;
        if let Some((sc, images, done, ext)) = handles() {
            for (k, (src, gen)) in [(job.gen, true), (job.real, false)].into_iter().enumerate() {
                // The drawable: the one the frame already blitted into (direct),
                // else a parked one or a new one, blitted here (staged).
                let (idx, waits): (u32, Vec<vk::Semaphore>) = if let Some(d) = job.direct.filter(|d| d[k].0 == sc) {
                    if gen {
                        t = std::time::Instant::now();
                        // SAFETY: `job.blit_fence` is a valid fence submitted with the direct blit.
                        let r = unsafe { dev.wait_for_fences(&[job.blit_fence], true, 1_000_000_000) };
                        if r.is_err() { log::warn!("MoltenVk present thread: direct blit fence {r:?}"); }
                        lap!(6);
                    }
                    (d[k].1, vec![])
                } else {
                    t = std::time::Instant::now();
                    let parked = { let mut q = c.sh.q.lock().unwrap(); q.parked.iter().position(|p| p.0 == sc).map(|i| q.parked.remove(i).1) };
                    let fresh = if parked.is_none() { acquire_one(sc, &images) } else { None };
                    if fresh.is_some() { c.sh.q.lock().unwrap().outstanding += 1; }
                    let Some(idx) = parked.or(fresh) else { stale = true; break };
                    lap!(if gen { 1 } else { 2 });
                    let (Some(&target), Some(&done_sem)) = (images.get(idx as usize), done.get(idx as usize)) else {
                        stale = true;
                        break;
                    };
                    let cb = cbs[k];
                    // SAFETY: `cb`, `src`, `target`, `done_sem`, and `fences[k]` are valid Vulkan handles;
                    // `sl()` serializes `queue_submit` on `c.queue`.
                    unsafe {
                        let _ = dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty());
                        let _ = dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT));
                        let mb = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ);
                        dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[mb], &[],
                            &[barrier(target, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE)]);
                        let (ew, eh) = (ext.width as i32, ext.height as i32);
                        let blit = vk::ImageBlit::default().src_subresource(layers).dst_subresource(layers)
                            .src_offsets([vk::Offset3D::default(), vk::Offset3D { x: job.w as i32, y: job.h as i32, z: 1 }])
                            .dst_offsets([vk::Offset3D::default(), vk::Offset3D { x: ew, y: eh, z: 1 }]);
                        let filter = if job.w as i32 == ew && job.h as i32 == eh { vk::Filter::NEAREST } else { vk::Filter::LINEAR };
                        dev.cmd_blit_image(cb, src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, target, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], filter);
                        dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[],
                            &[barrier(target, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty())]);
                        let _ = dev.end_command_buffer(cb);
                        let one = [cb];
                        let sig = [done_sem];
                        let si = vk::SubmitInfo::default().command_buffers(&one).signal_semaphores(&sig);
                        let sub = { let _g = sl(); dev.queue_submit(c.queue, &[si], fences[k]) };
                        lap!(3);
                        if let Err(e) = sub { log::error!("MoltenVk present thread: submit {e:?}"); stale = true; break; }
                        submitted[k] = true;
                        // Not waited: on this queue the blit runs behind the next
                        // frame's long dispatches (34–36 ms a pair); waiting made
                        // one missed frame miss the next ones too. The staged
                        // path is the fallback; the direct path is the norm.
                    }
                    (idx, vec![done_sem])
                };
                let id = if gen { job.seq as u32 | 0x8000_0000 } else { job.seq as u32 & 0x7fff_ffff };
                let kid = next_id; next_id += 1;
                if c.pacer == PacerKind::HostTimed {
                    // Back-pressure: the present three back is on screen.
                    // (Two back waited on every image: MoltenVK reports a
                    // present ~12 ms after its on-screen time, 2026-10-02.)
                    if ids.len() >= 3 && ids[ids.len() - 3].0 == sc {
                        if let Some(pw) = c.present_wait.as_ref() {
                            // SAFETY: `sc` is a live swapchain and `ids[ids.len() - 3].1` is a valid present id.
                            let r = unsafe { pw.wait_for_present(sc, ids[ids.len() - 3].1, 100_000_000) };
                            if r.is_err() && c.log { eprintln!("present-wait {:?}", r); }
                        }
                    }
                    lap!(8);
                    // The generated frame as soon as it is ready; its real
                    // frame half a period after the generated one's present
                    // call (and after the hand-off + half). Not spaced from the
                    // previous call: overheads accumulated, the cycle outgrew
                    // the frame and the mailbox dropped frames (2026-10-02).
                    // Either at least a quarter period after the previous call,
                    // so bunched frames do not land on one refresh.
                    let floor = last_call.map_or(0, |lc| lc + half / 2);
                    let target = if gen { floor } else { floor.max(gen_call.unwrap_or(job.t_ready) + half) };
                    sleep_until(target);
                    lap!(7);
                }
                last_call = Some(MoltenVkBackend::host_time_ns());
                if gen { gen_call = last_call; }
                ids.push_back((sc, kid));
                while ids.len() > 4 { ids.pop_front(); }
                if c.log { eprintln!("present-call {id:#x} at {}", MoltenVkBackend::host_time_ns()); }
                let (scs, idxs) = ([sc], [idx]);
                // VK_GOOGLE_display_timing tags the present for the latency
                // probe only (no desired time).
                let times = [vk::PresentTimeGOOGLE::default().present_id(id).desired_present_time(0)];
                let mut pt = vk::PresentTimesInfoGOOGLE::default().times(&times);
                let kids = [kid];
                let mut pid = vk::PresentIdKHR::default().present_ids(&kids);
                let mut pi = vk::PresentInfoKHR::default().wait_semaphores(&waits).swapchains(&scs).image_indices(&idxs);
                if c.timing { pi = pi.push_next(&mut pt); }
                if c.present_wait.is_some() { pi = pi.push_next(&mut pid); }
                // SAFETY: `ql()` serializes queue access on `c.queue` and `pi` borrows live stack slices.
                let r = { let _g = ql(); unsafe { c.sd.queue_present(c.queue, &pi) } };
                { let mut q = c.sh.q.lock().unwrap(); q.outstanding = q.outstanding.saturating_sub(1); }
                lap!(if gen { 4 } else { 5 });
                match r {
                    Ok(false) => {}
                    Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => { stale = true; break; }
                    Err(e) => log::warn!("MoltenVk present thread: present {e:?}"),
                }
            }
        }
        if stale { mark_stale(); }
        // The slot is free once the blits have read it (direct: the frame's
        // fence already said so).
        t = std::time::Instant::now();
        let waitf: Vec<vk::Fence> = (0..2).filter(|&k| submitted[k]).map(|k| fences[k]).collect();
        // SAFETY: `waitf` contains only valid fences created by `dev`.
        let r = if waitf.is_empty() { Ok(()) } else { unsafe { dev.wait_for_fences(&waitf, true, MoltenVkBackend::wait_timeout_ns(5_000)) } };
        lap!(6);
        if fg_prof_on() {
            let mut a = FG_PROF.lock().unwrap();
            for k in 0..10 { a.0[k] += pr[k]; }
            a.1 += 1;
            if a.1 == 120 {
                let m = |k: usize| a.0[k] as f64 / 120.0 * 1e-6;
                eprintln!("present-prof: wait job {:.1} | acquire gen {:.1} real {:.1} | submits {:.2} | pacing: back-pressure {:.1} timer {:.1} | present gen {:.2} real {:.2} | blit fences {:.1} ms | period {:.1} ms | direct {}/120 | render waits for drawables {:.2} ms/frame | render-thread queue-lock waits {:.2} ms/frame",
                    m(0), m(1), m(2), m(3), m(8), m(7), m(4), m(5), m(6), period_ns as f64 * 1e-6, a.0[9], FG_DIRECT_WAIT_NS.swap(0, Ordering::Relaxed) as f64 / 120.0 * 1e-6, QLOCK_WAIT_NS.swap(0, Ordering::Relaxed) as f64 / 120.0 * 1e-6);
                *a = ([0; 10], 0);
            }
        }
        tw = std::time::Instant::now();
        let mut q = c.sh.q.lock().unwrap();
        if r.is_err() {
            log::error!("MoltenVk present thread: blit fence {r:?} — stopping; frames present on the render thread");
            q.dead = true; q.busy = false; q.jobs.clear();
            c.sh.cv.notify_all();
            return;   // the pool, buffers and fences are leaked with the stuck submission
        }
        // SAFETY: `waitf` fences have all signalled above.
        if !waitf.is_empty() { unsafe { let _ = dev.reset_fences(&waitf); } }
        q.used[job.slot] = false;
        q.busy = false;
        c.sh.cv.notify_all();
    }
    // Quit. Frame generation off: hand the parked drawables back by presenting
    // them (a core swapchain cannot release an acquired image unpresented); a
    // recreate or detach drops them with the swapchain instead.
    let (parked, present) = { let mut q = c.sh.q.lock().unwrap(); (std::mem::take(&mut q.parked), q.present_parked) };
    if present && !parked.is_empty() {
        if let Some((sc, images, _, _)) = handles() {
            let cb = cbs[0];
            let mine: Vec<u32> = parked.iter().filter(|p| p.0 == sc && (p.1 as usize) < images.len()).map(|p| p.1).collect();
            // SAFETY: `cb`, `fences[0]`, `sc`, and `images` are valid; `sl()` / `ql()` serialize queue ops.
            unsafe {
                let _ = dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty());
                let _ = dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT));
                let bs: Vec<vk::ImageMemoryBarrier> = mine.iter().map(|&i| barrier(images[i as usize], vk::ImageLayout::UNDEFINED, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::empty(), vk::AccessFlags::empty())).collect();
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[], &bs);
                let _ = dev.end_command_buffer(cb);
                let one = [cb];
                let ok = { let _g = sl(); dev.queue_submit(c.queue, &[vk::SubmitInfo::default().command_buffers(&one)], fences[0]) }.is_ok()
                    && dev.wait_for_fences(&[fences[0]], true, 1_000_000_000).is_ok();
                if ok {
                    for i in mine {
                        let (scs, idxs) = ([sc], [i]);
                        let pi = vk::PresentInfoKHR::default().swapchains(&scs).image_indices(&idxs);
                        let _ = { let _g = ql(); c.sd.queue_present(c.queue, &pi) };
                    }
                }
            }
        }
    }
    // SAFETY: all queued work finished or was detached; `fences`, `acq_fence`, `cbs`, and `pool` are owned here.
    unsafe {
        for f in fences { dev.destroy_fence(f, None); }
        dev.destroy_fence(acq_fence, None);
        dev.free_command_buffers(pool, &cbs);
        dev.destroy_command_pool(pool, None);
    }
}

/// A submitted, not-yet-completed frame.
struct Pending {
    /// Frame interpolation: the staged images, handed to the present thread
    /// once this frame's fence has signalled (`finish`).
    fg: Option<FgJob>,
    fence: vk::Fence,
    cb: vk::CommandBuffer,
    /// The command buffers before a HostSplit, submitted earlier in the frame.
    split_cbs: Vec<vk::CommandBuffer>,
    /// Which of the two per-frame slots (descriptor pool, query range) this frame uses, and its sequence number.
    slot: usize,
    seq: u64,
    /// Objects to destroy once this frame has completed (`defer`).
    graveyard: Vec<Grave>,
    trash: Vec<(vk::RenderPass, vk::Framebuffer, vk::ImageView)>,
    timing: bool,
    n_stamped: u32,
}

/// Construction errors for [`MoltenVkBackend::new`]. Each variant
/// indicates the host environment can't support the tier-3 path;
/// the caller should fall back to tier-1 SW.
#[derive(Debug)]
pub enum MoltenVkError {
    /// Couldn't load the Vulkan loader (MoltenVK / libvulkan
    /// not installed).
    LoaderUnavailable(ash::LoadingError),
    /// Vulkan call returned an error code.
    Vulkan(vk::Result),
    /// No physical device was acceptable (no graphics queue family,
    /// etc.). Diagnostic message included.
    NoSuitableDevice(String),
    /// Internal text-conversion error during instance creation.
    BadCString,
}

impl std::fmt::Display for MoltenVkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MoltenVkError::LoaderUnavailable(e) =>
                write!(f, "Vulkan loader unavailable (install MoltenVK / Vulkan SDK): {e}"),
            MoltenVkError::Vulkan(e) => write!(f, "Vulkan call failed: {e:?}"),
            MoltenVkError::NoSuitableDevice(s) =>
                write!(f, "no suitable Vulkan device: {s}"),
            MoltenVkError::BadCString =>
                write!(f, "internal: failed to build CString for Vulkan init"),
        }
    }
}
impl std::error::Error for MoltenVkError {}

impl From<vk::Result> for MoltenVkError {
    fn from(e: vk::Result) -> Self { MoltenVkError::Vulkan(e) }
}

/// A sampled RGBA8 texture to bind for [`MoltenVkBackend::draw_and_copy_full`]
/// (combined image sampler at set 0, binding 0). Row-major texels, clamped.
#[derive(Debug, Clone, Copy)]
pub struct TexBind<'a> {
    /// RGBA8 texel bytes, row-major (`len >= width*height*4`).
    pub data: &'a [u8],
    /// Width in texels.
    pub width: u32,
    /// Height in texels.
    pub height: u32,
    /// Linear (bilinear) filtering when true, else nearest.
    pub linear: bool,
}

impl MoltenVkBackend {
    /// Construct a fresh tier-3 backend. Loads Vulkan, creates an
    /// instance, picks a graphics-capable physical device, creates a
    /// logical device with one graphics+transfer queue.
    ///
    /// Returns `Err(LoaderUnavailable)` if no Vulkan loader can be
    /// dlopened. Callers should treat this as "fall back to tier-1
    /// SW", not as a hard failure.
    pub fn new() -> Result<Self, MoltenVkError> {
        // ── Load Vulkan loader ────────────────────────────────────
        // SAFETY: ash's Entry::load is unsafe because the loader is
        // dynamically resolved. We trust the system Vulkan ICD.
        // dlopen's default search misses Homebrew on Apple Silicon
        // (/opt/homebrew/lib isn't in the fallback path), so try the
        // standard load first and the brew loader explicitly second.
        let entry = unsafe { Entry::load() }.or_else(|first_err| {
            const BREW: &str = "/opt/homebrew/lib/libvulkan.dylib";
            if std::path::Path::new(BREW).exists() {
                // SAFETY: `BREW` exists on disk and is the trusted Homebrew Vulkan loader path.
                unsafe { Entry::load_from(BREW) }.map_err(|_| first_err)
            } else {
                Err(first_err)
            }
        }).map_err(MoltenVkError::LoaderUnavailable)?;
        let entry = Box::new(entry);

        // ── Create instance ───────────────────────────────────────
        let app_name = CString::new("aqueduct-gpu-host")
            .map_err(|_| MoltenVkError::BadCString)?;
        let engine_name = CString::new("aqueduct-gpu")
            .map_err(|_| MoltenVkError::BadCString)?;

        let app_info = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .application_version(0)
            .engine_name(&engine_name)
            .engine_version(0)
            .api_version(vk::API_VERSION_1_2);

        // MoltenVK requires the portability-enumeration extension &
        // flag to be advertised. On non-Apple hosts this is harmless.
        let portability_ext_name = khr::portability_enumeration::NAME;
        let mut extension_ptrs = vec![portability_ext_name.as_ptr()];
        // Window presentation (VK_KHR_surface + VK_EXT_metal_surface) when the
        // loader offers it: harmless for headless users, and lets a viewer
        // attach a CAMetalLayer swapchain instead of reading every frame back.
        // SAFETY: `entry` holds a loaded Vulkan loader for querying instance extensions.
        let inst_exts = unsafe { entry.enumerate_instance_extension_properties(None) }.unwrap_or_default();
        let has_inst = |want: &std::ffi::CStr| inst_exts.iter().any(|e| e.extension_name_as_c_str().map(|n| n == want).unwrap_or(false));
        let present_ok = has_inst(khr::surface::NAME) && has_inst(ash::ext::metal_surface::NAME);
        if present_ok {
            extension_ptrs.push(khr::surface::NAME.as_ptr());
            extension_ptrs.push(ash::ext::metal_surface::NAME.as_ptr());
        }

        // Native kernels (set_native_kernels): MoltenVK's discrete binding
        // (no Metal argument buffers), so an MSL kernel's [[buffer(n)]] slots
        // are fixed — push constants at 0, binding b at b + 1 for aqueduct's
        // layouts (set 0 of bindings 0..n-1, one push range). Requested per
        // instance through VK_EXT_layer_settings, MoltenVK's configuration
        // extension; other drivers never see it. Measured on the M4 Max: no
        // slower than argument buffers (orbis docs/METAL-BACKEND.md).
        let want_native = NATIVE_KERNELS.load(Ordering::Relaxed);
        let ls_ok = want_native && has_inst(ash::ext::layer_settings::NAME);
        if want_native && !ls_ok {
            eprintln!("aqueduct: native kernels requested, but the instance has no VK_EXT_layer_settings: SPIR-V kernels only");
        }
        if ls_ok { extension_ptrs.push(ash::ext::layer_settings::NAME.as_ptr()); }
        let no_argbuf = 0u32.to_le_bytes();
        let mut ls_setting = [vk::LayerSettingEXT::default()
            .layer_name(c"MoltenVK")
            .setting_name(c"MVK_CONFIG_USE_METAL_ARGUMENT_BUFFERS")
            .ty(vk::LayerSettingTypeEXT::UINT32)
            .values(&no_argbuf)];
        ls_setting[0].value_count = 1;   // `values` counts bytes
        let mut ls_info = vk::LayerSettingsCreateInfoEXT::default().settings(&ls_setting);

        let mut create_flags = vk::InstanceCreateFlags::empty();
        // The constant only exists when the portability extension is
        // present; ash exposes it unconditionally so we set it.
        create_flags |= vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR;

        let mut create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .flags(create_flags)
            .enabled_extension_names(&extension_ptrs);
        if ls_ok { create_info = create_info.push_next(&mut ls_info); }

        // SAFETY: structs are all stack-built with correct lifetimes.
        let instance = unsafe { entry.create_instance(&create_info, None)? };

        // ── Pick a physical device ────────────────────────────────
        // SAFETY: `instance` was just created cleanly above.
        let physicals = unsafe { instance.enumerate_physical_devices()? };
        if physicals.is_empty() {
            // SAFETY: no devices or child handles exist; `instance` is owned locally.
            unsafe { instance.destroy_instance(None) };
            return Err(MoltenVkError::NoSuitableDevice(
                "enumerate_physical_devices returned 0".into(),
            ));
        }

        let mut chosen: Option<(vk::PhysicalDevice, u32, GpuVendor, u16)> = None;
        for pd in physicals {
            // SAFETY: `pd` is an enumerated physical device of `instance`.
            let props = unsafe { instance.get_physical_device_properties(pd) };
            let vendor = vendor_from_pci_id(props.vendor_id);

            // SAFETY: `pd` is an enumerated physical device of `instance`.
            let q_families = unsafe {
                instance.get_physical_device_queue_family_properties(pd)
            };
            for (i, fam) in q_families.iter().enumerate() {
                if fam.queue_flags.contains(
                    vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER,
                ) {
                    // major version of the device's reported API.
                    let generation = vk::api_version_major(props.api_version) as u16;
                    chosen = Some((pd, i as u32, vendor, generation));
                    break;
                }
            }
            if chosen.is_some() { break; }
        }

        let (physical, queue_family, vendor, generation): (vk::PhysicalDevice, u32, GpuVendor, u16) = chosen
            .ok_or_else(|| {
                // SAFETY: `instance` has no logical device yet and is owned locally.
                unsafe { instance.destroy_instance(None) };
                MoltenVkError::NoSuitableDevice(
                    "no graphics+transfer queue family on any device".into(),
                )
            })?;

        // Native kernels need MoltenVK itself (the driver, not just the
        // setting) and its vkSetWorkgroupSizeMVK: an MSL module carries no
        // workgroup size. The function is MoltenVK's own export, not a Vulkan
        // entry point, so it is looked up in the loaded libMoltenVK image.
        let set_wg = if ls_ok {
            let mut drv = vk::PhysicalDeviceDriverProperties::default();
            let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drv);
            // SAFETY: `physical` is valid on `instance` and `p2` chains stack `drv`.
            unsafe { instance.get_physical_device_properties2(physical, &mut p2) };
            if drv.driver_id != vk::DriverId::MOLTENVK {
                eprintln!("aqueduct: native kernels: the driver is not MoltenVK ({:?}): SPIR-V kernels only", drv.driver_id);
                None
            } else {
                let f = moltenvk_symbol(c"vkSetWorkgroupSizeMVK");
                if f.is_none() { eprintln!("aqueduct: native kernels: vkSetWorkgroupSizeMVK not found in the loaded MoltenVK: SPIR-V kernels only"); }
                // SAFETY: `vkSetWorkgroupSizeMVK` in libMoltenVK has signature `SetWorkgroupSizeMvk`.
                f.map(|p| unsafe { std::mem::transmute::<*mut std::ffi::c_void, SetWorkgroupSizeMvk>(p) })
            }
        } else { None };

        // ── Create logical device ─────────────────────────────────
        let priorities = [1.0_f32];
        // A second queue in the frame's family, when it has one: frame
        // interpolation's present thread blits on it (its own MTLCommandQueue),
        // so the blits do not wait behind the next frame's render work.
        // SAFETY: `physical` is a valid physical device of `instance`.
        let fam_count = unsafe { instance.get_physical_device_queue_family_properties(physical) }
            .get(queue_family as usize).map_or(1, |f| f.queue_count);
        let main_priorities = [1.0_f32, 1.0_f32];
        let q_create = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(if fam_count >= 2 { &main_priorities[..] } else { &priorities[..] });
        let mut q_creates = vec![q_create];
        // A second family with compute for acceleration-structure builds.
        let build_family: Option<u32> = if std::env::var_os("AQUEDUCT_GPU_SINGLE_QUEUE").is_some() { None } else {
            // SAFETY: `physical` is a valid physical device of `instance`.
            unsafe { instance.get_physical_device_queue_family_properties(physical) }
                .iter().enumerate()
                .find(|(i, f)| *i as u32 != queue_family && f.queue_count > 0 && f.queue_flags.contains(vk::QueueFlags::COMPUTE))
                .map(|(i, _)| i as u32)
        };
        if let Some(bf) = build_family {
            q_creates.push(vk::DeviceQueueCreateInfo::default()
                .queue_family_index(bf)
                .queue_priorities(&priorities));
        }

        // MoltenVK requires VK_KHR_portability_subset on the device
        // (when present in the physical-device extensions). Querying
        // for it up front would be the production path; for the
        // skeleton we just attempt with no extensions and let the
        // VK_ERROR_EXTENSION_NOT_PRESENT bubble up if the host needs
        // it. The portability-subset device extension is documented
        // in the spec as "MUST be enabled if reported."
        let portability_subset = khr::portability_subset::NAME;
        let mut device_exts = match
            host_supports_portability_subset(&instance, physical)
        {
            true  => vec![portability_subset.as_ptr()],
            false => vec![],
        };

        // Hardware ray-query (VK_KHR_acceleration_structure + VK_KHR_ray_query)
        // for the instanced-mesh path. Detect support via the FEATURE query, not
        // device-extension enumeration: the Vulkan loader omits AS/ray_query from
        // enumeration for the MoltenVK portability driver (a cosmetic loader
        // filter — see external/MoltenVK/MoltenVK/ray_query_test/README.md §5),
        // yet rayQuery is reported correctly through GetPhysicalDeviceFeatures2 and
        // the extensions are accepted at device creation. So we ask the feature
        // chain and, when present, request the extensions unconditionally.
        let mut as_query = vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default();
        let mut rq_query = vk::PhysicalDeviceRayQueryFeaturesKHR::default();
        let mut tl_query = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
        let mut pid_query = vk::PhysicalDevicePresentIdFeaturesKHR::default();
        let mut pw_query = vk::PhysicalDevicePresentWaitFeaturesKHR::default();
        let mut feat_query = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut as_query)
            .push_next(&mut rq_query)
            .push_next(&mut pid_query)
            .push_next(&mut pw_query)
            .push_next(&mut tl_query);
        // SAFETY: `physical` is valid on `instance`; `feat_query` chains live stack structs.
        unsafe { instance.get_physical_device_features2(physical, &mut feat_query) };
        let (pid_feature, pw_feature) = (pid_query.present_id == vk::TRUE, pw_query.present_wait == vk::TRUE);
        let timeline_ok = tl_query.timeline_semaphore == vk::TRUE;
        let ray_query = as_query.acceleration_structure == vk::TRUE
            && rq_query.ray_query == vk::TRUE;

        if ray_query {
            device_exts.push(khr::acceleration_structure::NAME.as_ptr());
            device_exts.push(khr::ray_query::NAME.as_ptr());
            device_exts.push(khr::deferred_host_operations::NAME.as_ptr());
        }
        // VK_EXT_external_memory_host (enumerated normally — only the AS /
        // ray-query pair is hidden by the loader): lets a BLAS build read
        // page-aligned host memory in place instead of a copied upload.
        let swapchain_ok = present_ok && device_ext_present(&instance, physical, khr::swapchain::NAME);
        if swapchain_ok {
            device_exts.push(khr::swapchain::NAME.as_ptr());
        }
        // VK_EXT_metal_objects: the Metal objects behind Vulkan ones
        // (`metal_device_queue`, `metal_buffer`).
        let disp_timing_ok = device_ext_present(&instance, physical, ash::google::display_timing::NAME);
        if disp_timing_ok {
            device_exts.push(ash::google::display_timing::NAME.as_ptr());
        }
        // VK_KHR_present_id + VK_KHR_present_wait: frame interpolation's
        // standard pacer (PacerKind::HostTimed).
        let present_wait_ok = swapchain_ok && pid_feature && pw_feature
            && device_ext_present(&instance, physical, khr::present_id::NAME)
            && device_ext_present(&instance, physical, khr::present_wait::NAME);
        if present_wait_ok {
            device_exts.push(khr::present_id::NAME.as_ptr());
            device_exts.push(khr::present_wait::NAME.as_ptr());
        }
        let metal_objects_ok = device_ext_present(&instance, physical, vk::EXT_METAL_OBJECTS_NAME);
        if metal_objects_ok {
            device_exts.push(vk::EXT_METAL_OBJECTS_NAME.as_ptr());
        }
        let host_import_ok = device_ext_present(&instance, physical, ash::ext::external_memory_host::NAME);
        if host_import_ok {
            device_exts.push(ash::ext::external_memory_host::NAME.as_ptr());
        }

        // Feature chain enabled at device creation. AS requires bufferDeviceAddress
        // + descriptorIndexing (core 1.2). Kept alive until create_device returns.
        let mut v12 = vk::PhysicalDeviceVulkan12Features::default()
            .buffer_device_address(ray_query)
            .descriptor_indexing(ray_query)
            .timeline_semaphore(timeline_ok);
        let mut as_feat = vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default()
            .acceleration_structure(ray_query);
        let mut rq_feat = vk::PhysicalDeviceRayQueryFeaturesKHR::default()
            .ray_query(ray_query);

        let mut device_create = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_creates)
            .enabled_extension_names(&device_exts);
        device_create = device_create.push_next(&mut v12);
        if ray_query {
            device_create = device_create
                .push_next(&mut as_feat)
                .push_next(&mut rq_feat);
        }
        let mut pid_feat = vk::PhysicalDevicePresentIdFeaturesKHR::default().present_id(true);
        let mut pw_feat = vk::PhysicalDevicePresentWaitFeaturesKHR::default().present_wait(true);
        if present_wait_ok {
            device_create = device_create.push_next(&mut pid_feat).push_next(&mut pw_feat);
        }

        // SAFETY: `device_create` borrows live stack slices/structs for the call.
        let device = unsafe { instance.create_device(physical, &device_create, None) };
        let device = match device {
            Ok(d) => d,
            Err(e) => {
                // SAFETY: `device` creation failed; `instance` is owned locally.
                unsafe { instance.destroy_instance(None) };
                return Err(MoltenVkError::Vulkan(e));
            }
        };
        // SAFETY: `queue_family` was verified to exist on `physical`.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        // SAFETY: when `fam_count >= 2`, queue index 1 in `queue_family` was requested in `q_create`.
        let present_queue = if fam_count >= 2 { unsafe { device.get_device_queue(queue_family, 1) } } else { queue };
        let present_wait = present_wait_ok.then(|| khr::present_wait::Device::new(&instance, &device));
        let pacer = match std::env::var("AQUEDUCT_PACER").ok().as_deref() {
            Some("none") => PacerKind::None,
            Some("host") | None if present_wait.is_some() => PacerKind::HostTimed,
            Some(other) => { log::warn!("AQUEDUCT_PACER={other}: not available here — no pacing"); PacerKind::None }
            None => PacerKind::None,
        };
        let export_metal: Option<vk::PFN_vkExportMetalObjectsEXT> = if metal_objects_ok {
            // SAFETY: `device` is a valid device on `instance` and name is a static CStr.
            unsafe { instance.get_device_proc_addr(device.handle(), c"vkExportMetalObjectsEXT".as_ptr()) }
                // SAFETY: `vkExportMetalObjectsEXT` matches `vk::PFN_vkExportMetalObjectsEXT`.
                .map(|f| unsafe { std::mem::transmute::<_, vk::PFN_vkExportMetalObjectsEXT>(f) })
        } else { None };
        // SAFETY: when `build_family` is `Some(bf)`, queue index 0 of `bf` was requested in `q_creates`.
        let build_queue = build_family.map_or(queue, |bf| unsafe { device.get_device_queue(bf, 0) });
        // The host splits' sync (HostSync): a timeline semaphore exported as
        // an MTLSharedEvent.
        let split_sync: Option<(vk::Semaphore, u64)> = match (export_metal, timeline_ok) {
            // SAFETY: `f` is `vkExportMetalObjectsEXT`, `device` is valid, and `tci`/`eci`/`ev`/`info` live on stack.
            (Some(f), true) => unsafe {
                let mut tci = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE).initial_value(0);
                let mut eci = vk::ExportMetalObjectCreateInfoEXT::default().export_object_type(vk::ExportMetalObjectTypeFlagsEXT::METAL_SHARED_EVENT);
                match device.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut tci).push_next(&mut eci), None) {
                    Ok(sem) => {
                        let mut ev = vk::ExportMetalSharedEventInfoEXT::default().semaphore(sem);
                        let mut info = vk::ExportMetalObjectsInfoEXT::default().push_next(&mut ev);
                        f(device.handle(), &mut info);
                        if ev.mtl_shared_event.is_null() { device.destroy_semaphore(sem, None); None } else { Some((sem, ev.mtl_shared_event as u64)) }
                    }
                    Err(_) => None,
                }
            },
            _ => None,
        };
        let disp_timing = if disp_timing_ok { Some(ash::google::display_timing::Device::new(&instance, &device)) } else { None };

        // Command pool for per-submit command buffers (transient +
        // individually resettable).
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(queue_family)
            .flags(vk::CommandPoolCreateFlags::TRANSIENT
                | vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: `device` and `queue_family` are valid.
        let cmd_pool = match unsafe { device.create_command_pool(&pool_info, None) } {
            Ok(p) => p,
            Err(e) => {
                // SAFETY: `split_sync` semaphore (if any), `device`, and `instance` are owned locally.
                unsafe {
                    if let Some((sem, _)) = split_sync { device.destroy_semaphore(sem, None); }
                    device.destroy_device(None);
                    instance.destroy_instance(None);
                }
                return Err(MoltenVkError::Vulkan(e));
            }
        };
        // Command pools are per queue family: the build queue needs its own.
        let build_pool = match build_family {
            None => cmd_pool,
            Some(bf) => {
                let bpi = vk::CommandPoolCreateInfo::default()
                    .queue_family_index(bf)
                    .flags(vk::CommandPoolCreateFlags::TRANSIENT | vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
                // SAFETY: `device` and `bf` are valid.
                match unsafe { device.create_command_pool(&bpi, None) } {
                    Ok(p) => {
                        log::info!("acceleration-structure builds on queue family {bf} (main {queue_family})");
                        if std::env::var_os("AQUEDUCT_GPU_LOG").is_some() {
                            eprintln!("aqueduct-gpu-host: acceleration-structure builds on queue family {bf} (main {queue_family})");
                        }
                        p
                    }
                    Err(e) => {
                        // SAFETY: clean up locally-owned Vulkan objects on init failure.
                        unsafe {
                            if let Some((sem, _)) = split_sync { device.destroy_semaphore(sem, None); }
                            device.destroy_command_pool(cmd_pool, None);
                            device.destroy_device(None);
                            instance.destroy_instance(None);
                        }
                        return Err(MoltenVkError::Vulkan(e));
                    }
                }
            }
        };

        // SAFETY: `physical` is valid on `instance`.
        let mem_props = unsafe {
            instance.get_physical_device_memory_properties(physical)
        };

        // Measured-GPU-time support (D-M6): the device must report a
        // non-zero timestampPeriod and the chosen queue family must have
        // timestampValidBits > 0. MoltenVK on Apple Silicon satisfies both.
        // SAFETY: `physical` is valid on `instance`.
        let props = unsafe { instance.get_physical_device_properties(physical) };
        let timestamp_period_ns = props.limits.timestamp_period;
        // SAFETY: `physical` is valid on `instance`.
        let qf_props =
            unsafe { instance.get_physical_device_queue_family_properties(physical) };
        let valid_bits = qf_props.get(queue_family as usize)
            .map(|q| q.timestamp_valid_bits).unwrap_or(0);
        let timestamps_ok = timestamp_period_ns > 0.0 && valid_bits > 0;
        let query_pool = if timestamps_ok {
            let qpi = vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP).query_count(2 * (3 + DISPATCH_STAMPS));   // one range per frame slot: top, bottom, after the TLAS refits, per dispatch
            // SAFETY: `device` is valid and `qpi` describes a timestamp pool.
            unsafe { device.create_query_pool(&qpi, None) }
                .unwrap_or(vk::QueryPool::null())
        } else {
            vk::QueryPool::null()
        };
        if query_pool == vk::QueryPool::null() {
            // log::* is swallowed without a logger (the frescod gotcha) — use
            // eprintln so the reason is visible to benches/diagnostics.
            eprintln!("MoltenVk: GPU timestamps unavailable (timestamp_period_ns={timestamp_period_ns}, \
                       queue_family={queue_family} timestamp_valid_bits={valid_bits}); measured exec time disabled");
        }

        // Descriptor pool for per-dispatch sets (compute path).
        // Reset wholesale at each record_and_submit.
        let pool_sizes = [vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(256)];
        let dp_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(64)
            .pool_sizes(&pool_sizes);
        let desc_pool = std::sync::Mutex::new([
            // SAFETY: `device` is valid and `dp_info` borrows live `pool_sizes`.
            (unsafe { device.create_descriptor_pool(&dp_info, None) }.unwrap_or(vk::DescriptorPool::null()), 64),
            // SAFETY: `device` is valid and `dp_info` borrows live `pool_sizes`.
            (unsafe { device.create_descriptor_pool(&dp_info, None) }.unwrap_or(vk::DescriptorPool::null()), 64),
        ]);

        // VK_KHR_acceleration_structure device functions (build/query). Only
        // meaningful when ray-query was enabled above.
        let as_device = if ray_query {
            Some(khr::acceleration_structure::Device::new(&instance, &device))
        } else {
            None
        };
        let (host_import, host_page) = if host_import_ok {
            let mut hp = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
            let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut hp);
            // SAFETY: `physical` is valid on `instance` and `p2` chains stack `hp`.
            unsafe { instance.get_physical_device_properties2(physical, &mut p2) };
            (Some(ash::ext::external_memory_host::Device::new(&instance, &device)),
             hp.min_imported_host_pointer_alignment.max(4096))
        } else {
            (None, 0)
        };

        let (surface_i, metal_i, swap_d) = if swapchain_ok {
            (Some(khr::surface::Instance::new(&entry, &instance)),
             Some(ash::ext::metal_surface::Instance::new(&entry, &instance)),
             Some(khr::swapchain::Device::new(&instance, &device)))
        } else { (None, None, None) };

        Ok(Self {
            surface_i,
            metal_i,
            swap_d,
            swap: std::sync::Arc::new(Mutex::new(None)),
            qlock: std::sync::Arc::new(Mutex::new(())),
            fgp: Mutex::new(FgPresent::default()),
            pending: Mutex::new(std::collections::VecDeque::new()),
            frame_seq: AtomicU64::new(0),
            graveyard: Mutex::new(Vec::new()),
            staged: Mutex::new(Vec::new()),
            staging: Mutex::new([None, None]),
            async_frames: std::sync::atomic::AtomicBool::new(false),
            submissions: AtomicU64::new(0),
            physical,
            vendor,
            generation,
            device,
            _queue: queue,
            present_queue,
            pacer,
            present_wait,
            export_metal,
            host_split: Mutex::new(None),
            split_sync,
            split_val: AtomicU64::new(0),
            disp_timing,
            timings: Mutex::new(std::collections::VecDeque::new()),
            _queue_family: queue_family,
            instance,
            _entry: entry,
            cmd_pool,
            build_queue,
            build_pool,
            mem_props,
            images: Mutex::new(HashMap::new()),
            buffers: Mutex::new(HashMap::new()),
            pipelines: Mutex::new(HashMap::new()),
            compute_pipelines: Mutex::new(HashMap::new()),
            compute_binds: Mutex::new(HashMap::new()),
            desc_pool,
            submit_lock: Mutex::new(()),
            query_pool,
            timestamp_period_ns,
            last_gpu_ns: AtomicU64::new(0),
            last_refit_ns: AtomicU64::new(0),
            last_dispatch_ns: Mutex::new(Vec::new()),
            total_gpu_ns: AtomicU64::new(0),
            ray_query,
            native_wg: set_wg,
            timing_break: Mutex::new(None),
            as_device,
            host_import,
            host_page,
            accels: Mutex::new(HashMap::new()),
            compute_accel_binds: Mutex::new(HashMap::new()),
            stalled: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// True once any submission has timed out (queue possibly wedged).
    pub fn is_stalled(&self) -> bool { self.stalled.load(Ordering::Relaxed) }

    /// Whether HW ray-query (VK_KHR_acceleration_structure + VK_KHR_ray_query)
    /// is available on this device. The instanced-mesh path checks this and
    /// falls back (no objects) when false — e.g. against a stock MoltenVK that
    /// lacks the acceleration-structure port.
    pub fn has_ray_query(&self) -> bool { self.ray_query }

    /// Pick a memory type index satisfying `want` (and, when `exclude` is set,
    /// lacking those flags — used to force device-local *private* AS storage).
    fn find_mem_type(&self, type_bits: u32, want: vk::MemoryPropertyFlags,
                     exclude: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.mem_props.memory_type_count).find(|&i| {
            let f = self.mem_props.memory_types[i as usize].property_flags;
            (type_bits & (1 << i)) != 0 && f.contains(want) && !f.intersects(exclude)
        })
    }

    /// Create a device-address-enabled buffer + memory. `host_visible` ⇒
    /// mappable/coherent (geometry, instances, scratch); otherwise device-local
    /// PRIVATE (acceleration-structure storage must be Private on Metal).
    /// Returns (buffer, memory, mapped-ptr-or-null).
    unsafe fn make_as_buffer(&self, size: u64, usage: vk::BufferUsageFlags,
                             host_visible: bool)
        -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8), String>
    {
        let dev = &self.device;
        let bci = vk::BufferCreateInfo::default()
            .size(size.max(4))
            .usage(usage | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buf = dev.create_buffer(&bci, None)
            .map_err(|e| format!("AS buffer create: {e:?}"))?;
        let req = dev.get_buffer_memory_requirements(buf);
        let mt = if host_visible {
            self.find_mem_type(req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                vk::MemoryPropertyFlags::empty())
        } else {
            self.find_mem_type(req.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
                vk::MemoryPropertyFlags::HOST_VISIBLE)
        }.ok_or_else(|| "AS buffer: no suitable memory type".to_string())?;
        let mut flags = vk::MemoryAllocateFlagsInfo::default()
            .flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
        let ai = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(mt)
            .push_next(&mut flags);
        let mem = dev.allocate_memory(&ai, None)
            .map_err(|e| format!("AS memory alloc: {e:?}"))?;
        dev.bind_buffer_memory(buf, mem, 0)
            .map_err(|e| format!("AS bind: {e:?}"))?;
        let mapped = if host_visible {
            dev.map_memory(mem, 0, req.size, vk::MemoryMapFlags::empty())
                .map_err(|e| format!("AS map: {e:?}"))? as *mut u8
        } else {
            std::ptr::null_mut()
        };
        Ok((buf, mem, mapped))
    }

    unsafe fn free_buffers(&self, bufs: Vec<(vk::Buffer, vk::DeviceMemory)>) {
        for (b, m) in bufs {
            self.device.destroy_buffer(b, None);
            self.device.free_memory(m, None);
        }
    }

    /// Whether a block at `ptr` can be bound in place: the extension is
    /// present and the pointer is page-aligned. The import covers whole
    /// pages, so the block's last page must be mapped to its end (true of
    /// any page-aligned mmap / posix_memalign allocation of ≥ `len`).
    pub fn can_import_host(&self, ptr: *const u8, len: u64) -> bool {
        self.host_import.is_some() && self.host_page > 0
            && (ptr as u64) % self.host_page == 0 && len > 0
    }

    /// Bind a page-aligned host block as a device-address buffer WITHOUT
    /// copying (VK_EXT_external_memory_host; MoltenVK →
    /// `newBufferWithBytesNoCopy`). The import is `len` rounded up to whole
    /// pages. The caller's memory must stay mapped and unchanged until every
    /// GPU use of the buffer has completed; `free_memory` releases only the
    /// Vulkan side.
    unsafe fn make_imported_buffer(&self, ptr: *const u8, len: u64, usage: vk::BufferUsageFlags)
        -> Result<(vk::Buffer, vk::DeviceMemory), String>
    {
        let emh = self.host_import.as_ref().ok_or_else(|| "host import unsupported".to_string())?;
        if !self.can_import_host(ptr, len) {
            return Err(format!("host import: {ptr:?} is not page-aligned ({} B pages)", self.host_page));
        }
        let len = len
            .checked_next_multiple_of(self.host_page)
            .ok_or_else(|| "host import length overflow".to_string())?;
        let dev = &self.device;
        let ht = vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;
        let mut props = vk::MemoryHostPointerPropertiesEXT::default();
        (emh.fp().get_memory_host_pointer_properties_ext)(dev.handle(), ht, ptr as *const _, &mut props)
            .result().map_err(|e| format!("host pointer properties: {e:?}"))?;
        let mut ext = vk::ExternalMemoryBufferCreateInfo::default().handle_types(ht);
        let bci = vk::BufferCreateInfo::default()
            .size(len)
            .usage(usage | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut ext);
        let buf = dev.create_buffer(&bci, None).map_err(|e| format!("imported buffer create: {e:?}"))?;
        let req = dev.get_buffer_memory_requirements(buf);
        if req.size > len {
            dev.destroy_buffer(buf, None);
            return Err(format!("imported buffer needs {} B, host block is {len}", req.size));
        }
        let mt = self.find_mem_type(req.memory_type_bits & props.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            vk::MemoryPropertyFlags::empty())
            .ok_or_else(|| "imported buffer: no host-visible memory type".to_string())?;
        let mut flags = vk::MemoryAllocateFlagsInfo::default().flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
        let mut imp = vk::ImportMemoryHostPointerInfoEXT::default().handle_type(ht).host_pointer(ptr as *mut _);
        let ai = vk::MemoryAllocateInfo::default()
            .allocation_size(len)
            .memory_type_index(mt)
            .push_next(&mut flags)
            .push_next(&mut imp);
        let mem = match dev.allocate_memory(&ai, None) {
            Ok(m) => m,
            Err(e) => { dev.destroy_buffer(buf, None); return Err(format!("host memory import: {e:?}")); }
        };
        if let Err(e) = dev.bind_buffer_memory(buf, mem, 0) {
            dev.destroy_buffer(buf, None); dev.free_memory(mem, None);
            return Err(format!("imported buffer bind: {e:?}"));
        }
        Ok((buf, mem))
    }

    unsafe fn buffer_address(&self, buf: vk::Buffer) -> u64 {
        self.device.get_buffer_device_address(
            &vk::BufferDeviceAddressInfo::default().buffer(buf))
    }

    /// Run a one-time command buffer to completion on the build queue.
    unsafe fn one_time_submit<F: FnOnce(vk::CommandBuffer)>(&self, rec: F)
        -> Result<(), String>
    {
        let dev = &self.device;
        let cb = dev.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(self.build_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1))
            .map_err(|e| format!("AS cmd alloc: {e:?}"))?[0];
        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))
            .map_err(|e| format!("AS cmd begin: {e:?}"))?;
        rec(cb);
        dev.end_command_buffer(cb).map_err(|e| format!("AS cmd end: {e:?}"))?;
        let cbs = [cb];
        let si = vk::SubmitInfo::default().command_buffers(&cbs);
        let _guard = self.submit_lock.lock().unwrap();
        // Bounded wait: a fence with a timeout, never queue_wait_idle. A GPU
        // stall (an enqueued-but-never-committed Metal command buffer wedges
        // the whole queue with no watchdog and no error) must surface as an
        // error the caller can act on, not an infinite block on the main
        // thread. AQUEDUCT_GPU_WAIT_MS overrides the default 30 s.
        let fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)
            .map_err(|e| format!("AS fence: {e:?}"))?;
        { let _q = self.ql(); dev.queue_submit(self.build_queue, &[si], fence) }
            .map_err(|e| format!("AS submit: {e:?}"))?;
        let res = dev.wait_for_fences(&[fence], true, Self::wait_timeout_ns(30_000));
        match res {
            Ok(()) => {}
            Err(vk::Result::TIMEOUT) => {
                // Still in flight (or wedged): neither the fence nor the
                // command buffer may be freed under it — leak both.
                self.stalled.store(true, Ordering::Relaxed);
                return Err(format!(
                    "GPU stall: acceleration-structure build did not complete within {} ms \
                     (queue wedged or GPU contended); the backend must be replaced",
                    Self::wait_timeout_ns(30_000) / 1_000_000));
            }
            Err(e) => return Err(format!("AS wait: {e:?}")),
        }
        dev.destroy_fence(fence, None);
        dev.free_command_buffers(self.build_pool, &cbs);
        Ok(())
    }

    /// Record + submit one command buffer and return its fence WITHOUT
    /// waiting (streaming builds that run while frames render). The caller
    /// polls the fence and then frees both via `finish_submit`.
    unsafe fn submit_no_wait<F: FnOnce(vk::CommandBuffer)>(&self, rec: F)
        -> Result<(vk::Fence, vk::CommandBuffer), String>
    {
        let dev = &self.device;
        let cb = dev.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(self.build_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1))
            .map_err(|e| format!("AS cmd alloc: {e:?}"))?[0];
        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))
            .map_err(|e| format!("AS cmd begin: {e:?}"))?;
        rec(cb);
        dev.end_command_buffer(cb).map_err(|e| format!("AS cmd end: {e:?}"))?;
        let cbs = [cb];
        let si = vk::SubmitInfo::default().command_buffers(&cbs);
        let _guard = self.submit_lock.lock().unwrap();
        let fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)
            .map_err(|e| format!("AS fence: {e:?}"))?;
        { let _q = self.ql(); dev.queue_submit(self.build_queue, &[si], fence) }
            .map_err(|e| format!("AS submit: {e:?}"))?;
        Ok((fence, cb))
    }

    /// Wait budget for GPU work (ns): `AQUEDUCT_GPU_WAIT_MS` or `default_ms`.
    fn wait_timeout_ns(default_ms: u64) -> u64 {
        std::env::var("AQUEDUCT_GPU_WAIT_MS").ok().and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(default_ms) * 1_000_000
    }

    /// Build a scene acceleration structure: one BLAS from a triangle-list
    /// prefab (`vertices` = flat xyz, 3 verts per triangle, non-indexed) and a
    /// TLAS instancing it once per entry in `instances` (each a row-major 3×4
    /// transform). Stored under `tlas_id`; bind it to a dispatch with
    /// [`bind_compute_accel`]. Mirrors the verified ray_query_test/host.c flow.
    pub fn build_prefab_tlas(&self, tlas_id: ResourceId, vertices: &[f32],
                             instances: &[[f32; 12]]) -> Result<(), String> {
        // Single prefab: every instance shares one attribute table, so the
        // custom index (attribute base) is 0 for all of them.
        let scene: Vec<SceneInstance> = instances.iter()
            .map(|m| SceneInstance { blas: 0, custom_index: 0, transform: *m })
            .collect();
        self.build_scene_tlas(tlas_id, &[vertices], &scene)
    }

    /// Build a scene acceleration structure: one BLAS per entry of `blases`
    /// (each a flat xyz triangle list, 3 verts/tri, non-indexed; built
    /// PREFER_FAST_TRACE — static geometry, traversal-bound) and a TLAS over
    /// `instances`, each referencing a BLAS by index and carrying a 24-bit
    /// custom index the kernel reads back as the committed instance ID.
    /// Stored under `tlas_id`; bind with [`bind_compute_accel`].
    ///
    /// Through the khr-ray-query MoltenVK fork an AS "device address" is a
    /// base constant + the AS's slot in the device's list, and the TLAS
    /// build resolves instances by that slot; BLASes created once and never
    /// freed (this API) map exactly. (Freeing an AS leaves a hole the list
    /// skips — a fork follow-up before any AS-churning use.)
    pub fn build_scene_tlas(&self, tlas_id: ResourceId, blases: &[&[f32]],
                            instances: &[SceneInstance]) -> Result<(), String> {
        self.build_scene_tlas_from(tlas_id, blases, instances, false)
    }

    /// `build_scene_tlas` with the vertex upload policy explicit. With
    /// `import_host` every page-aligned slice (`can_import_host`; its last
    /// page mapped to the end) is bound in place — no copy, the GPU reads
    /// the caller's pages through unified memory — and only has to outlive
    /// this call (the builds are waited on). Other slices are copied.
    pub fn build_scene_tlas_from(&self, tlas_id: ResourceId, blases: &[&[f32]],
                                 instances: &[SceneInstance], import_host: bool) -> Result<(), String> {
        let asd = self.as_device.as_ref()
            .ok_or_else(|| "ray-query not available on this device".to_string())?;
        if blases.is_empty() {
            return Err("build_scene_tlas: need at least one BLAS".into());
        }
        for (i, v) in blases.iter().enumerate() {
            if v.len() % 9 != 0 || v.is_empty() {
                return Err(format!("BLAS {i}: vertices must be a non-empty multiple of 9 floats (3 verts/tri)"));
            }
        }
        for (i, inst) in instances.iter().enumerate() {
            if inst.blas as usize >= blases.len() {
                return Err(format!("instance {i} references BLAS {} of {}", inst.blas, blases.len()));
            }
        }
        let owned: Vec<(vk::Buffer, vk::DeviceMemory)> = Vec::new();

        // Scratch alignment from the AS properties.
        let mut as_props = vk::PhysicalDeviceAccelerationStructurePropertiesKHR::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut as_props);
        // SAFETY: `self.physical` is valid on `self.instance` and `p2` chains stack `as_props`.
        unsafe { self.instance.get_physical_device_properties2(self.physical, &mut p2) };
        let scratch_align =
            as_props.min_acceleration_structure_scratch_offset_alignment.max(256) as u64;

        let mut owned_all = owned;
        let mut transient = Vec::new();
        let mut blas_handles: Vec<vk::AccelerationStructureKHR> = Vec::with_capacity(blases.len());
        let mut blas_addrs: Vec<u64> = Vec::with_capacity(blases.len());
        // SAFETY: `asd` is valid for `self.device`, `blases` are validated non-empty triangles,
        // and `transient` is freed immediately after `build_blases` completes.
        let stats = unsafe { self.build_blases(asd, blases, scratch_align, &mut owned_all, &mut transient, &mut blas_handles, &mut blas_addrs, None, import_host)? };
        // Synchronous builds: the inputs are done with once build_blases returns.
        // SAFETY: synchronous `build_blases` waited for all builds before returning.
        unsafe { self.free_buffers(transient) };
        let accel = MvkAccel { tlas: vk::AccelerationStructureKHR::null(), blases: blas_handles, blas_addrs, owned: owned_all, tlas_owned: None, tlas_spares: Vec::new(), pending: Vec::new(), inline_refit: false, inline_build: false, tlas_retired: Vec::new(), free_slots: Vec::new(), tlas_pending: None, inst_shadow: Vec::new(), inst_log: Vec::new(), inst_gen: 0 };
        self.accels.lock().unwrap().insert(tlas_id.raw(), accel);
        eprintln!("build_scene_tlas: {stats}");
        self.rebuild_scene_tlas(tlas_id, instances)
    }

    /// Rebuild ONLY the top-level structure of scene `tlas_id` over a new
    /// instance set (the BLASes stay): distance-LOD re-instancing as the
    /// camera moves. The previous TLAS and its buffers are destroyed first —
    /// frames are synchronous (the previous frame's fence was waited on), so
    /// nothing in flight references it. Through the MoltenVK fork the freed
    /// TLAS slot is reused by the new one (free-list), so BLAS slot indices
    /// stay valid.
    /// Build BLASes for `blases` (batched submits), appending handles,
    /// addresses and owned buffers. Returns a stats line.
    /// `owned` receives the BLAS storage (lives with the scene); `transient`
    /// receives the build-only buffers (vertex input, scratch), which the
    /// caller frees once the builds have completed. With `import_host` a
    /// page-aligned vertex slice is bound in place (no copy); anything else
    /// is copied into a fresh host-visible buffer.
    unsafe fn build_blases(&self, asd: &ash::khr::acceleration_structure::Device, blases: &[&[f32]], scratch_align: u64,
                           owned: &mut Vec<(vk::Buffer, vk::DeviceMemory)>,
                           transient: &mut Vec<(vk::Buffer, vk::DeviceMemory)>,
                           blas_handles: &mut Vec<vk::AccelerationStructureKHR>, blas_addrs: &mut Vec<u64>,
                           fences: Option<&mut Vec<(vk::Fence, vk::CommandBuffer)>>,
                           import_host: bool) -> Result<String, String> {
        let mut fences = fences;
        let mut imported = 0usize;
        let align_up = |a: u64, al: u64| (a + al - 1) & !(al - 1);
        let mut blas_bytes_total = 0u64;
        let mut vbytes_total = 0u64;
        let mut tri_total = 0u64;
        // Builds are recorded in BATCHES of one command buffer + one fence
        // wait each: a per-BLAS submit costs ~6 ms of round trip, which at
        // a thousand BLASes (per-cell building LOD) was 8 s of startup.
        // The geometry structs the build infos point into live in `geos`
        // (pre-sized: no reallocation moves them under the pointers).
        const BATCH: usize = 32;
        let mut geos: Vec<[vk::AccelerationStructureGeometryKHR<'_>; 1]> = Vec::with_capacity(blases.len());
        let mut pending: Vec<(vk::AccelerationStructureBuildGeometryInfoKHR<'_>, vk::AccelerationStructureBuildRangeInfoKHR)> = Vec::with_capacity(BATCH);
        for vertices in blases {
            let tri_count = (vertices.len() / 9) as u32;
            let vert_count = (vertices.len() / 3) as u32;
            let vbytes = (vertices.len() * 4) as u64;
            vbytes_total += vbytes;
            tri_total += tri_count as u64;
            let vusage = vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR;
            let vptr = vertices.as_ptr() as *const u8;
            let vbuf = if import_host && self.can_import_host(vptr, vbytes) {
                let (vbuf, vmem) = self.make_imported_buffer(vptr, vbytes, vusage)?;
                transient.push((vbuf, vmem));
                imported += 1;
                vbuf
            } else {
                let (vbuf, vmem, vmap) = self.make_as_buffer(vbytes, vusage, true)?;
                transient.push((vbuf, vmem));
                std::ptr::copy_nonoverlapping(vptr, vmap, vbytes as usize);
                vbuf
            };
            let vaddr = self.buffer_address(vbuf);

            let tri = vk::AccelerationStructureGeometryTrianglesDataKHR::default()
                .vertex_format(vk::Format::R32G32B32_SFLOAT)
                .vertex_data(vk::DeviceOrHostAddressConstKHR { device_address: vaddr })
                .vertex_stride(12)
                .max_vertex(vert_count - 1)
                .index_type(vk::IndexType::NONE_KHR);
            let bgeo = vk::AccelerationStructureGeometryKHR::default()
                .geometry_type(vk::GeometryTypeKHR::TRIANGLES)
                .flags(vk::GeometryFlagsKHR::OPAQUE)
                .geometry(vk::AccelerationStructureGeometryDataKHR { triangles: tri });
            geos.push([bgeo]);
            // Detached reference into the pre-sized Vec (its storage never
            // moves) so later pushes don't conflict with the borrow the
            // build info holds.
            let bgeos: &[vk::AccelerationStructureGeometryKHR<'_>; 1] = &*geos.as_ptr().add(geos.len() - 1);
            let mut bbi = vk::AccelerationStructureBuildGeometryInfoKHR::default()
                .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
                .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
                .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
                .geometries(bgeos);
            let mut bsz = vk::AccelerationStructureBuildSizesInfoKHR::default();
            asd.get_acceleration_structure_build_sizes(
                vk::AccelerationStructureBuildTypeKHR::DEVICE, &bbi, &[tri_count], &mut bsz);
            blas_bytes_total += bsz.acceleration_structure_size;

            let (blas_buf, blas_mem, _) = self.make_as_buffer(bsz.acceleration_structure_size,
                vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR, false)?;
            owned.push((blas_buf, blas_mem));
            let (bscratch, bscratch_mem, _) = self.make_as_buffer(
                bsz.build_scratch_size + scratch_align,
                vk::BufferUsageFlags::STORAGE_BUFFER, true)?;
            transient.push((bscratch, bscratch_mem));
            let blas = asd.create_acceleration_structure(
                &vk::AccelerationStructureCreateInfoKHR::default()
                    .buffer(blas_buf).size(bsz.acceleration_structure_size)
                    .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL), None)
                .map_err(|e| format!("create BLAS: {e:?}"))?;
            bbi = bbi.dst_acceleration_structure(blas)
                .scratch_data(vk::DeviceOrHostAddressKHR {
                    device_address: align_up(self.buffer_address(bscratch), scratch_align),
                });
            let brange = vk::AccelerationStructureBuildRangeInfoKHR::default()
                .primitive_count(tri_count);
            pending.push((bbi, brange));
            if pending.len() >= BATCH {
                let rec = |cb: vk::CommandBuffer| {
                    for (b, r) in &pending {
                        asd.cmd_build_acceleration_structures(cb, &[*b], &[&[*r]]);
                    }
                };
                match fences.as_deref_mut() {
                    Some(f) => f.push(self.submit_no_wait(rec)?),
                    None => self.one_time_submit(rec)?,
                }
                pending.clear();
            }
            blas_handles.push(blas);
            blas_addrs.push(asd.get_acceleration_structure_device_address(
                &vk::AccelerationStructureDeviceAddressInfoKHR::default()
                    .acceleration_structure(blas)));
            if let Some(c) = kernel_capture() { c.add_blas(*blas_addrs.last().unwrap(), vertices); }
        }
        if !pending.is_empty() {
            let rec = |cb: vk::CommandBuffer| {
                for (b, r) in &pending {
                    asd.cmd_build_acceleration_structures(cb, &[*b], &[&[*r]]);
                }
            };
            match fences.as_deref_mut() {
                Some(f) => f.push(self.submit_no_wait(rec)?),
                None => self.one_time_submit(rec)?,
            }
            pending.clear();
        }
        drop(geos);
        Ok(format!("{} BLAS ({} tris), {:.1} MB verts ({imported} bound in place) (BLAS {:.2} MB)", blases.len(), tri_total, vbytes_total as f64 / 1e6, blas_bytes_total as f64 / 1e6))
    }

    /// Append BLASes to an existing scene (streaming / lazy detail): builds
    /// them and returns the index of the first new BLAS. The TLAS is not
    /// rebuilt here — call `rebuild_scene_tlas` with instances that reference
    /// the new indices.
    pub fn add_scene_blases(&self, tlas_id: ResourceId, blases: &[&[f32]]) -> Result<u32, String> {
        let asd = self.as_device.as_ref()
            .ok_or_else(|| "ray-query not available on this device".to_string())?;
        for (i, v) in blases.iter().enumerate() {
            if v.len() % 9 != 0 || v.is_empty() {
                return Err(format!("add_scene_blases: BLAS {i} vertex data is not whole triangles"));
            }
        }
        let mut as_props = vk::PhysicalDeviceAccelerationStructurePropertiesKHR::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut as_props);
        // SAFETY: `self.physical` is valid on `self.instance` and `p2` chains stack `as_props`.
        unsafe { self.instance.get_physical_device_properties2(self.physical, &mut p2) };
        let scratch_align = as_props.min_acceleration_structure_scratch_offset_alignment.max(256) as u64;
        let mut accels = self.accels.lock().unwrap();
        let acc = accels.get_mut(&tlas_id.raw()).ok_or_else(|| "add_scene_blases: unknown scene".to_string())?;
        let first = acc.blases.len() as u32;
        let (mut owned, mut handles, mut addrs) = (std::mem::take(&mut acc.owned), std::mem::take(&mut acc.blases), std::mem::take(&mut acc.blas_addrs));
        let mut transient = Vec::new();
        // SAFETY: `asd` is valid for `self.device` and `transient` is freed after synchronous completion.
        let res = unsafe { self.build_blases(asd, blases, scratch_align, &mut owned, &mut transient, &mut handles, &mut addrs, None, false) };
        // SAFETY: synchronous `build_blases` waited for all builds before returning.
        unsafe { self.free_buffers(transient) };
        acc.owned = owned; acc.blases = handles; acc.blas_addrs = addrs;
        res.map(|_| first)
    }

    /// Like `add_scene_blases` but returns as soon as the builds are
    /// submitted: the GPU builds them while frames render. The new indices
    /// must not be instanced until `poll_scene_blases` reports them done.
    pub fn add_scene_blases_async(&self, tlas_id: ResourceId, blases: &[&[f32]]) -> Result<u32, String> {
        self.add_scene_blases_async_from(tlas_id, blases, false)
    }

    /// `add_scene_blases_async` with the upload policy explicit. With
    /// `import_host`, a page-aligned slice (last page mapped to its end) is
    /// bound in place and MUST stay valid and unchanged until
    /// `poll_scene_blases` has reported this call's first index done (the
    /// GPU reads it meanwhile).
    pub fn add_scene_blases_async_from(&self, tlas_id: ResourceId, blases: &[&[f32]], import_host: bool) -> Result<u32, String> {
        let asd = self.as_device.as_ref()
            .ok_or_else(|| "ray-query not available on this device".to_string())?;
        for (i, v) in blases.iter().enumerate() {
            if v.len() % 9 != 0 || v.is_empty() {
                return Err(format!("add_scene_blases_async: BLAS {i} vertex data is not whole triangles"));
            }
        }
        let mut as_props = vk::PhysicalDeviceAccelerationStructurePropertiesKHR::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut as_props);
        // SAFETY: `self.physical` is valid on `self.instance` and `p2` chains stack `as_props`.
        unsafe { self.instance.get_physical_device_properties2(self.physical, &mut p2) };
        let scratch_align = as_props.min_acceleration_structure_scratch_offset_alignment.max(256) as u64;
        let mut accels = self.accels.lock().unwrap();
        let acc = accels.get_mut(&tlas_id.raw()).ok_or_else(|| "add_scene_blases_async: unknown scene".to_string())?;
        let first = acc.blases.len() as u32;
        let (mut owned, mut handles, mut addrs) = (std::mem::take(&mut acc.owned), std::mem::take(&mut acc.blases), std::mem::take(&mut acc.blas_addrs));
        let mut fences = Vec::new();
        let mut transient = Vec::new();
        // SAFETY: `asd` is valid; `transient` buffers are attached to the final `PendingBuild` fence
        // (or freed immediately below if no batch was submitted).
        let res = unsafe { self.build_blases(asd, blases, scratch_align, &mut owned, &mut transient, &mut handles, &mut addrs, Some(&mut fences), import_host) };
        // One BLAS into a freed slot: build_blases appended it; move it down.
        let mut first = first;
        if res.is_ok() && blases.len() == 1 && handles.len() == first as usize + 1 {
            if let Some(slot) = acc.free_slots.pop() {
                let s = slot as usize;
                handles.swap_remove(s); addrs.swap_remove(s); owned.swap_remove(s);
                first = slot;
            }
        }
        acc.owned = owned; acc.blases = handles; acc.blas_addrs = addrs;
        // The inputs go with the LAST batch: one queue, in-order fences, so
        // when it signals every earlier batch of this call is done too.
        let n = fences.len();
        for (i, (f, cb)) in fences.into_iter().enumerate() {
            let t = if i + 1 == n { std::mem::take(&mut transient) } else { Vec::new() };
            acc.pending.push(PendingBuild { fence: f, cb, first, count: blases.len() as u32, transient: t });
        }
        // SAFETY: `fences` was empty (no GPU work submitted), so `transient` is unreferenced.
        if !transient.is_empty() { unsafe { self.free_buffers(transient) }; }
        res.map(|_| first)
    }

    /// Destroy BLAS `idx` of scene `tlas_id` and free its storage; the index
    /// is reused by a later single-BLAS `add_scene_blases_async_from`. The
    /// caller guarantees nothing references it any more: no instance of the
    /// live TLAS (nor of one being built), no view, and no frame in flight
    /// (views copy BLAS addresses when built — a view rebuilt later must not
    /// name a freed index). Its build must have completed.
    pub fn free_scene_blas(&self, tlas_id: ResourceId, idx: u32) -> Result<(), String> {
        let asd = self.as_device.as_ref().ok_or_else(|| "ray-query not available on this device".to_string())?;
        let mut accels = self.accels.lock().unwrap();
        let acc = accels.get_mut(&tlas_id.raw()).ok_or_else(|| "free_scene_blas: unknown scene".to_string())?;
        let i = idx as usize;
        if i >= acc.blases.len() || acc.blases[i] == vk::AccelerationStructureKHR::null() {
            return Err(format!("free_scene_blas: BLAS {idx} is not live"));
        }
        if acc.pending.iter().any(|p| idx >= p.first && idx < p.first + p.count) {
            return Err(format!("free_scene_blas: BLAS {idx} is still building"));
        }
        // A frame in flight may still trace it: destroyed when that frame completes.
        let _ = asd;
        self.defer(Grave::Accel(acc.blases[i]));
        self.defer(Grave::Buffers(vec![acc.owned[i]]));
        acc.blases[i] = vk::AccelerationStructureKHR::null();
        acc.blas_addrs[i] = 0;
        acc.owned[i] = (vk::Buffer::null(), vk::DeviceMemory::null());
        acc.free_slots.push(idx);
        Ok(())
    }

    /// Poll in-flight async BLAS builds; returns the first index of every
    /// batch that has completed (its BLASes may now be instanced).
    pub fn poll_scene_blases(&self, tlas_id: ResourceId) -> Result<Vec<u32>, String> {
        let mut accels = self.accels.lock().unwrap();
        let acc = accels.get_mut(&tlas_id.raw()).ok_or_else(|| "poll_scene_blases: unknown scene".to_string())?;
        let dev = &self.device;
        let mut done = Vec::new();
        let mut keep = Vec::with_capacity(acc.pending.len());
        for pb in acc.pending.drain(..) {
            // SAFETY: `pb.fence` is a live fence owned by `PendingBuild`.
            let signalled = unsafe { dev.get_fence_status(pb.fence) }.map_err(|e| format!("fence status: {e:?}"))?;
            if signalled {
                // SAFETY: `pb.fence` signalled, so `pb.cb` and `pb.transient` are no longer in flight.
                unsafe {
                    dev.destroy_fence(pb.fence, None);
                    dev.free_command_buffers(self.build_pool, &[pb.cb]);
                    self.free_buffers(pb.transient);
                }
                done.push(pb.first);
            } else {
                keep.push(pb);
            }
        }
        acc.pending = keep;
        Ok(done)
    }

    /// A second TLAS ("view") over the SAME BLASes as scene `scene`, with
    /// its own instance list — e.g. every object at its coarsest level for
    /// secondary rays. The view owns no BLAS (the scene keeps them; scenes
    /// are never freed) and is built synchronously here; rebuild it later
    /// with the `rebuild_scene_tlas*` calls under `view`.
    pub fn add_scene_view(&self, scene: ResourceId, view: ResourceId, instances: &[SceneInstance]) -> Result<(), String> {
        let blas_addrs = {
            let accels = self.accels.lock().unwrap();
            accels.get(&scene.raw()).ok_or_else(|| format!("scene {scene} not built"))?.blas_addrs.clone()
        };
        let accel = MvkAccel { tlas: vk::AccelerationStructureKHR::null(), blases: Vec::new(), blas_addrs, owned: Vec::new(),
                               tlas_owned: None, tlas_spares: Vec::new(), pending: Vec::new(), inline_refit: false, inline_build: false, tlas_retired: Vec::new(), free_slots: Vec::new(), tlas_pending: None,
                               inst_shadow: Vec::new(), inst_log: Vec::new(), inst_gen: 0 };
        self.accels.lock().unwrap().insert(view.raw(), accel);
        self.rebuild_scene_tlas(view, instances)
    }

    /// Rebuild the scene TLAS over the stored BLASes for a new instance
    /// list (the BLASes persist; only the TLAS and its instance buffer are
    /// replaced) and WAIT for it. Used at startup; frames use
    /// `rebuild_scene_tlas_async` + `poll_scene_tlas`.
    pub fn rebuild_scene_tlas(&self, tlas_id: ResourceId, instances: &[SceneInstance]) -> Result<(), String> {
        self.set_scene_instances(tlas_id, instances)?;
        self.rebuild_scene_tlas_slots(tlas_id)
    }

    /// Replace the scene's whole instance array (slot i = `instances[i]`).
    /// Nothing is built: follow with `rebuild_scene_tlas_slots[_async]`.
    pub fn set_scene_instances(&self, tlas_id: ResourceId, instances: &[SceneInstance]) -> Result<(), String> {
        let mut accels = self.accels.lock().unwrap();
        let a = accels.get_mut(&tlas_id.raw()).ok_or_else(|| format!("scene {tlas_id} not built"))?;
        Self::check_instances(a, instances)?;
        a.inst_shadow.clear();
        a.inst_shadow.resize(instances.len() * 64, 0);
        for (i, inst) in instances.iter().enumerate() {
            Self::encode_instance(&mut a.inst_shadow[i * 64..i * 64 + 64], inst, &a.blas_addrs);
        }
        a.inst_log.clear();
        a.inst_gen += 1;
        Ok(())
    }

    /// Patch one slot of the scene's instance array (LOD switch, streamed
    /// cell): only this slot is re-copied at the next build. Nothing is
    /// built until `rebuild_scene_tlas_slots[_async]`.
    pub fn update_scene_instance(&self, tlas_id: ResourceId, slot: u32, inst: &SceneInstance) -> Result<(), String> {
        let mut accels = self.accels.lock().unwrap();
        let a = accels.get_mut(&tlas_id.raw()).ok_or_else(|| format!("scene {tlas_id} not built"))?;
        Self::check_instances(a, std::slice::from_ref(inst))?;
        let n = a.inst_shadow.len() / 64;
        if slot as usize >= n {
            return Err(format!("update_scene_instance: slot {slot} of {n}"));
        }
        let o = slot as usize * 64;
        Self::encode_instance(&mut a.inst_shadow[o..o + 64], inst, &a.blas_addrs);
        a.inst_log.push(slot);
        Ok(())
    }

    /// Number of instance slots in the scene's array.
    pub fn scene_instance_count(&self, tlas_id: ResourceId) -> usize {
        self.accels.lock().unwrap().get(&tlas_id.raw()).map_or(0, |a| a.inst_shadow.len() / 64)
    }

    /// Instances whose mask equals `m` are written FORCE_NO_OPAQUE: a ray
    /// query without forced flags then commits every other instance's
    /// (opaque) triangles in hardware and returns only these as candidates —
    /// one traversal for solid geometry and alpha-tested cards together.
    /// 0 (the default) flags none. Set before the TLASes are built.
    pub fn set_nonopaque_instance_mask(m: u8) { NONOPAQUE_MASK.store(m, std::sync::atomic::Ordering::Relaxed); }

    /// One Vulkan instance record (VkAccelerationStructureInstanceKHR).
    fn encode_instance(dst: &mut [u8], inst: &SceneInstance, blas_addrs: &[u64]) {
        // transform: 12 f32 row-major 3x4
        for (k, v) in inst.transform.iter().enumerate() { dst[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes()); }
        // instanceCustomIndex(24) | mask(8): the caller's high byte, 0 = 0xFF,
        // 0xFF = mask 0 — an instance no ray ever hits (a hidden object kept
        // in place: its tiny box stays spatially coherent with the live ones,
        // where a box parked far away degraded the BVH for every ray).
        let mask = match inst.custom_index >> 24 { 0 => 0xFF, 0xFF => 0, m => m };
        dst[48..52].copy_from_slice(&((inst.custom_index & 0xFFFFFF) | (mask << 24)).to_le_bytes());
        // sbtOffset(24)=0 | flags(8): FORCE_NO_OPAQUE (0x08) for the
        // non-opaque mask (set_nonopaque_instance_mask), else 0.
        let no = NONOPAQUE_MASK.load(std::sync::atomic::Ordering::Relaxed) as u32;
        let flags: u32 = if no != 0 && mask == no { 0x08 } else { 0 };
        dst[52..56].copy_from_slice(&(flags << 24).to_le_bytes());
        // accelerationStructureReference = the instanced BLAS
        dst[56..64].copy_from_slice(&blas_addrs[inst.blas as usize].to_le_bytes());
    }

    /// Drop the head of the change log every live buffer set has applied.
    fn compact_inst_log(a: &mut MvkAccel) {
        let mut sets: Vec<&mut TlasBufs> = Vec::new();
        if let Some(b) = a.tlas_owned.as_mut() { sets.push(b); }
        for b in a.tlas_spares.iter_mut() { sets.push(b); }
        if let Some(p) = a.tlas_pending.as_mut() { sets.push(&mut p.owned); }
        for (_, _, b) in a.tlas_retired.iter_mut() { sets.push(b); }
        let gen = a.inst_gen;
        let min = sets.iter().filter(|b| b.gen == gen).map(|b| b.synced).min().unwrap_or(a.inst_log.len());
        let min = min.min(a.inst_log.len());
        if min == 0 { return; }
        a.inst_log.drain(..min);
        for b in sets { if b.gen == gen { b.synced -= min; } }
    }

    /// Rebuild the scene TLAS over the instance array as it stands
    /// (`set_scene_instances` / `update_scene_instance`) and WAIT for it.
    pub fn rebuild_scene_tlas_slots(&self, tlas_id: ResourceId) -> Result<(), String> {
        let asd = self.as_device.as_ref()
            .ok_or_else(|| "ray-query not available on this device".to_string())?;
        let (old_tlas, old_owned) = {
            let mut accels = self.accels.lock().unwrap();
            let a = accels.get_mut(&tlas_id.raw()).ok_or_else(|| format!("scene {tlas_id} not built"))?;
            if let Some(p) = a.tlas_pending.take() {
                // An async rebuild is in flight: let it finish, then discard it.
                // SAFETY: `p.fence` belongs to `p.cb` / `p.tlas` / `p.owned`; wait completes before teardown.
                unsafe {
                    let _ = self.device.wait_for_fences(&[p.fence], true, Self::wait_timeout_ns(30_000));
                    self.device.destroy_fence(p.fence, None);
                    self.device.free_command_buffers(self.build_pool, &[p.cb]);
                    asd.destroy_acceleration_structure(p.tlas, None);
                    self.free_buffers(p.owned.pairs().to_vec());
                }
            }
            let old = std::mem::replace(&mut a.tlas, vk::AccelerationStructureKHR::null());
            (old, a.tlas_owned.take())
        };
        // SAFETY: `old_tlas` is no longer referenced by any in-flight frame; `accels` lock guards `a`.
        unsafe {
            // Frames are synchronous (the previous frame's fence was waited
            // on), so nothing in flight references the old TLAS. Its
            // buffers become the spare set for this build.
            if old_tlas != vk::AccelerationStructureKHR::null() {
                asd.destroy_acceleration_structure(old_tlas, None);
            }
            // The lock is held through the (waited) submit: nothing else
            // touches the scene meanwhile, and the instance array is not
            // cloned.
            let mut accels = self.accels.lock().unwrap();
            let a = accels.get_mut(&tlas_id.raw()).unwrap();
            if let Some(o) = old_owned { self.retire_bufs(a, vk::AccelerationStructureKHR::null(), o); }
            let spare = a.tlas_spares.pop();
            let (tlas, owned, fence_cb, size) = self.submit_tlas_build(asd, &a.inst_shadow, a.inst_gen, &a.inst_log, spare, true, None, None)?;
            debug_assert!(fence_cb.is_none());
            a.tlas = tlas;
            a.tlas_owned = Some(owned);
            Self::compact_inst_log(a);
            log::debug!("rebuild_scene_tlas: {} instances, TLAS {:.2} MB", a.inst_shadow.len() / 64, size as f64 / 1e6);
        }
        Ok(())
    }

    /// Submit a TLAS rebuild WITHOUT waiting: the new TLAS is built while
    /// frames keep tracing the current one, and `poll_scene_tlas` swaps it
    /// in once the fence signals. Returns `Ok(false)` (nothing submitted)
    /// while a previous async rebuild is still in flight — the caller keeps
    /// its instance list dirty and retries after a poll.
    pub fn rebuild_scene_tlas_async(&self, tlas_id: ResourceId, instances: &[SceneInstance]) -> Result<bool, String> {
        if self.accels.lock().unwrap().get(&tlas_id.raw()).map_or(false, |a| a.tlas_pending.is_some()) {
            return Ok(false);
        }
        self.set_scene_instances(tlas_id, instances)?;
        self.rebuild_scene_tlas_slots_async(tlas_id)
    }

    /// `rebuild_scene_tlas_slots` without waiting (see
    /// `rebuild_scene_tlas_async` for the protocol): the build reads the
    /// instance array as patched so far; later patches go to the next
    /// build.
    pub fn rebuild_scene_tlas_slots_async(&self, tlas_id: ResourceId) -> Result<bool, String> {
        self.tlas_slots_async(tlas_id, false)
    }

    /// `rebuild_scene_tlas_slots_async` as a REFIT of the current TLAS: the
    /// patched instances re-read into the old hierarchy, bounds recomputed —
    /// several times cheaper than a build. Right when instances keep their
    /// places (LOD swaps: the bounds barely move); the caller rebuilds now
    /// and then so the hierarchy never drifts far. Same protocol and swap as
    /// the rebuild (the result goes to the spare buffers).
    pub fn refit_scene_tlas_slots_async(&self, tlas_id: ResourceId) -> Result<bool, String> {
        self.tlas_slots_async(tlas_id, true)
    }

    /// Refit scene `tlas_id`'s TLAS INSIDE the next frame's command buffer,
    /// before its dispatches (which then bind the new TLAS): the refit's GPU
    /// time lands in that one frame instead of competing from the build
    /// queue with whichever frames it overlaps (+8 ms on a frame for a
    /// ~3.4 ms refit). False while an async build is in flight (retry).
    pub fn refit_scene_tlas_inline(&self, tlas_id: ResourceId) -> Result<bool, String> {
        let mut accels = self.accels.lock().unwrap();
        let a = accels.get_mut(&tlas_id.raw()).ok_or_else(|| format!("scene {tlas_id} not built"))?;
        if a.tlas_pending.is_some() || a.tlas == vk::AccelerationStructureKHR::null() { return Ok(false); }
        a.inline_refit = true;
        Ok(true)
    }

    /// Build scene `tlas_id`'s TLAS INSIDE the next frame's command buffer
    /// over the current instance array, whatever its count (the per-frame
    /// path for a scene whose instance count changes: the movers' TLAS
    /// holds exactly the live cars). Same swap and retire as the inline refit.
    pub fn rebuild_scene_tlas_inline(&self, tlas_id: ResourceId) -> Result<bool, String> {
        let mut accels = self.accels.lock().unwrap();
        let a = accels.get_mut(&tlas_id.raw()).ok_or_else(|| format!("scene {tlas_id} not built"))?;
        if a.tlas_pending.is_some() { return Ok(false); }
        a.inline_build = true;
        Ok(true)
    }

    fn tlas_slots_async(&self, tlas_id: ResourceId, refit: bool) -> Result<bool, String> {
        let asd = self.as_device.as_ref()
            .ok_or_else(|| "ray-query not available on this device".to_string())?;
        let mut accels = self.accels.lock().unwrap();
        let a = accels.get_mut(&tlas_id.raw()).ok_or_else(|| format!("scene {tlas_id} not built"))?;
        if a.tlas_pending.is_some() { return Ok(false); }
        if a.inst_shadow.is_empty() { return Err("rebuild_scene_tlas_slots_async: no instances set".into()); }
        let src = if refit && a.tlas != vk::AccelerationStructureKHR::null() { Some(a.tlas) } else { None };
        let spare = a.tlas_spares.pop();
        // SAFETY: `asd` is valid for `self.device`, `a.inst_shadow` is 64-byte-aligned instance records,
        // and the returned fence/cb/tlas/buffers are stored in `a.tlas_pending`.
        let (tlas, owned, fence_cb, size) = unsafe { self.submit_tlas_build(asd, &a.inst_shadow, a.inst_gen, &a.inst_log, spare, false, src, None)? };
        let (fence, cb) = fence_cb.expect("async build returns its fence");
        a.tlas_pending = Some(PendingTlas { fence, cb, tlas, owned, size, instances: (a.inst_shadow.len() / 64) as u32 });
        Self::compact_inst_log(a);
        Ok(true)
    }

    /// Poll the in-flight async TLAS rebuild of scene `tlas_id`: when its
    /// fence has signalled, the new TLAS replaces the current one (which is
    /// destroyed — frames are synchronous, nothing references it) and
    /// `Ok(true)` is returned. `Ok(false)` = nothing swapped (none in
    /// flight, or still building).
    pub fn poll_scene_tlas(&self, tlas_id: ResourceId) -> Result<bool, String> {
        let _asd = self.as_device.as_ref()
            .ok_or_else(|| "ray-query not available on this device".to_string())?;
        let mut accels = self.accels.lock().unwrap();
        let a = accels.get_mut(&tlas_id.raw()).ok_or_else(|| format!("scene {tlas_id} not built"))?;
        let Some(p) = a.tlas_pending.as_ref() else { return Ok(false) };
        // SAFETY: `p.fence` is a live fence owned by `a.tlas_pending`.
        let signalled = unsafe { self.device.get_fence_status(p.fence) }.map_err(|e| format!("TLAS fence status: {e:?}"))?;
        if !signalled { return Ok(false); }
        let p = a.tlas_pending.take().unwrap();
        let old = std::mem::replace(&mut a.tlas, p.tlas);
        let old_owned = std::mem::replace(&mut a.tlas_owned, Some(p.owned));
        // SAFETY: `p.fence` signalled above, so `p.fence` and `p.cb` are idle.
        unsafe {
            self.device.destroy_fence(p.fence, None);
            self.device.free_command_buffers(self.build_pool, &[p.cb]);
        }
        // The old TLAS may still be read by a frame in flight: it retires with it.
        match old_owned { Some(o) => self.retire_bufs(a, old, o), None => if old != vk::AccelerationStructureKHR::null() { self.defer(Grave::Accel(old)); } }
        Self::compact_inst_log(a);
        log::debug!("poll_scene_tlas: swapped in {} instances, TLAS {:.2} MB", p.instances, p.size as f64 / 1e6);
        Ok(true)
    }

    fn check_instances(a: &MvkAccel, instances: &[SceneInstance]) -> Result<(), String> {
        for inst in instances {
            if inst.blas as usize >= a.blas_addrs.len() {
                return Err(format!("instance references BLAS {} of {}", inst.blas, a.blas_addrs.len()));
            }
        }
        Ok(())
    }

    /// Encode + submit one TLAS build over `instances` (BLAS references
    /// resolved through `blas_addrs`). `spare` = a retired buffer set to
    /// reuse when it fits (else it is freed and a new set allocated).
    /// `wait` = block on the fence (nothing returned to free); otherwise
    /// the fence + command buffer come back for the caller to poll.
    /// Returns the new TLAS, the buffer set backing it and its storage size.
    unsafe fn submit_tlas_build(&self, asd: &ash::khr::acceleration_structure::Device,
                                shadow: &[u8], gen: u64, log: &[u32], spare: Option<TlasBufs>, wait: bool,
                                refit_src: Option<vk::AccelerationStructureKHR>, into: Option<vk::CommandBuffer>)
        -> Result<(vk::AccelerationStructureKHR, TlasBufs, Option<(vk::Fence, vk::CommandBuffer)>, u64), String>
    {
        let mut as_props = vk::PhysicalDeviceAccelerationStructurePropertiesKHR::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut as_props);
        self.instance.get_physical_device_properties2(self.physical, &mut p2);
        let scratch_align =
            as_props.min_acceleration_structure_scratch_offset_alignment.max(256) as u64;
        let align_up = |a: u64, al: u64| (a + al - 1) & !(al - 1);
        let inst_count = (shadow.len() / 64) as u32;
        let inst_bytes = (shadow.len() as u64).max(64);

        // ---- sizes (the instance address only affects the build, not the
        // sizes, so query with a null address first) ----
        // PREFER_FAST_BUILD for the TLAS (not FAST_TRACE). Two distinct hang
        // causes were found and separated: (1) the deterministic ~32k-65k band
        // hang was a buffer-overflow BUG (UserID instance-descriptor stride,
        // fixed in MoltenVK MVKCmdAccelerationStructure) — flag-independent;
        // (2) an INTERMITTENT hang at extreme counts (1M ~1/3) is the FAST_TRACE
        // optimization itself — its heavier SAH build (~50 ms vs ~30 ms at 1M)
        // stays marginal against the GPU watchdog. FAST_BUILD is reliable across
        // 33k..1M (5/5 at 1M) and, since instance traversal is already near-free,
        // costs nothing at render time. So FAST_BUILD is the default.
        let geo_with = |addr: u64| vk::AccelerationStructureGeometryKHR::default()
            .geometry_type(vk::GeometryTypeKHR::INSTANCES)
            .flags(vk::GeometryFlagsKHR::OPAQUE)
            .geometry(vk::AccelerationStructureGeometryDataKHR {
                instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                    .data(vk::DeviceOrHostAddressConstKHR { device_address: addr }),
            });
        // ALLOW_UPDATE: every TLAS can be the source of a refit (a camera
        // move changes which BLAS instances point at, never their number;
        // a refit re-reads them and recomputes bounds in one pass — the full
        // build of ~860 k instances stole ~10 ms from a frame every rebuild).
        // AQUEDUCT_TLAS_FAST_TRACE=1: the SAH build for the A/B of traversal cost on
        // a dense scene (2026-09-30: with ~1 M tree, grass and building instances
        // the kernel's rays paid ~3 ms a frame that the instance-level BVH could hide).
        static FAST_TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let fast_trace = *FAST_TRACE.get_or_init(|| std::env::var("AQUEDUCT_TLAS_FAST_TRACE").map_or(false, |v| v == "1"));
        let flags = (if fast_trace { vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE } else { vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_BUILD }) | vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE;
        let tgeos0 = [geo_with(0)];
        let tbi0 = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
            .flags(flags)
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .geometries(&tgeos0);
        let mut tsz = vk::AccelerationStructureBuildSizesInfoKHR::default();
        asd.get_acceleration_structure_build_sizes(
            vk::AccelerationStructureBuildTypeKHR::DEVICE, &tbi0, &[inst_count], &mut tsz);
        let store_bytes = tsz.acceleration_structure_size;
        let scratch_bytes = tsz.build_scratch_size.max(tsz.update_scratch_size) + scratch_align;

        // ---- buffers: the spare set when it fits, else a fresh one ----
        let bufs = match spare {
            Some(sp) if sp.fits(inst_bytes, store_bytes, scratch_bytes) => sp,
            other => {
                if let Some(sp) = other { self.free_buffers(sp.pairs().to_vec()); }
                let (inst, inst_mem, inst_map) = self.make_as_buffer(inst_bytes,
                    vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR, true)?;
                let (store, store_mem, _) = self.make_as_buffer(store_bytes,
                    vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR, false)?;
                let (scratch, scratch_mem, _) = self.make_as_buffer(scratch_bytes,
                    vk::BufferUsageFlags::STORAGE_BUFFER, true)?;
                TlasBufs { inst, inst_mem, inst_map, inst_cap: inst_bytes,
                           store, store_mem, store_cap: store_bytes,
                           scratch, scratch_mem, scratch_cap: scratch_bytes, gen: 0, synced: 0 }
            }
        };
        let mut bufs = bufs;

        // ---- instance array: bring this set's mapped copy up to date ----
        // (host-coherent: visible to the build on submit). Another
        // generation or a fresh set = the whole array; otherwise only the
        // slots logged since this set was last synced.
        if bufs.inst_map.is_null() {
            return Err("TLAS instance buffer is not mapped".into());
        }
        if bufs.gen != gen {
            std::ptr::copy_nonoverlapping(shadow.as_ptr(), bufs.inst_map, shadow.len());
        } else {
            for &slot in &log[bufs.synced.min(log.len())..] {
                let o = (slot as usize).saturating_mul(64);
                if o + 64 <= shadow.len() {
                    std::ptr::copy_nonoverlapping(shadow.as_ptr().add(o), bufs.inst_map.add(o), 64);
                }
            }
        }
        bufs.gen = gen;
        bufs.synced = log.len();
        let iaddr = self.buffer_address(bufs.inst);

        // ---- TLAS + build ----
        let tlas = asd.create_acceleration_structure(
            &vk::AccelerationStructureCreateInfoKHR::default()
                .buffer(bufs.store).size(store_bytes)
                .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL), None)
            .map_err(|e| format!("create TLAS: {e:?}"))?;
        let tgeos = [geo_with(iaddr)];
        let mode = if refit_src.is_some() { vk::BuildAccelerationStructureModeKHR::UPDATE } else { vk::BuildAccelerationStructureModeKHR::BUILD };
        let tbi = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
            .flags(flags)
            .mode(mode)
            .src_acceleration_structure(refit_src.unwrap_or(vk::AccelerationStructureKHR::null()))
            .geometries(&tgeos)
            .dst_acceleration_structure(tlas)
            .scratch_data(vk::DeviceOrHostAddressKHR {
                device_address: align_up(self.buffer_address(bufs.scratch), scratch_align),
            });
        let trange = vk::AccelerationStructureBuildRangeInfoKHR::default()
            .primitive_count(inst_count);
        let rec = |cb: vk::CommandBuffer| {
            asd.cmd_build_acceleration_structures(cb, &[tbi], &[&[trange]]);
        };
        let fence_cb = if let Some(cb) = into { rec(cb); None } else if wait { self.one_time_submit(rec)?; None } else { Some(self.submit_no_wait(rec)?) };
        Ok((tlas, bufs, fence_cb, store_bytes))
    }

    /// Stage an acceleration-structure binding for the next `Dispatch`.
    pub fn bind_compute_accel(&self, binding: u32, accel_id: ResourceId) {
        self.compute_accel_binds.lock().unwrap().insert(binding, accel_id.raw());
    }

    /// Create a compute pipeline from SPIR-V (the engine-bundle
    /// path). Descriptor interface: `ssbo_count` storage buffers at
    /// set 0, bindings 0..N; `push_size` bytes of push constants.
    /// Eager (no format dependency, unlike graphics pipelines).
    pub fn create_compute_pipeline(
        &self,
        pipeline_id: ResourceId,
        cs_spirv: &[u8],
        ssbo_count: u32,
        push_size: u32,
    ) -> Result<(), String> {
        self.create_compute_pipeline_rt(pipeline_id, cs_spirv, ssbo_count, push_size, &[])
    }

    /// Like [`create_compute_pipeline`] but `as_bindings` lists the binding
    /// indices (within `0..ssbo_count`) that are acceleration structures
    /// (VK_DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR) for an inline-ray_query
    /// kernel; the rest stay storage buffers.
    pub fn create_compute_pipeline_rt(
        &self,
        pipeline_id: ResourceId,
        cs_spirv: &[u8],
        ssbo_count: u32,
        push_size: u32,
        as_bindings: &[u32],
    ) -> Result<(), String> {
        self.create_compute_pipeline_msl(pipeline_id, cs_spirv, None, ssbo_count, push_size, as_bindings)
    }

    /// Writes a captured dispatch (`AQUEDUCT_CAPTURE`) after its frame completed.
    fn write_capture(c: &KernelCapture, rec: &CapRec) {
        use std::io::Write;
        let w = |name: &str, bytes: &[u8]| if let Err(e) = std::fs::write(c.dir.join(name), bytes) { eprintln!("aqueduct: kernel capture: {name}: {e}"); };
        let mut man = format!("# aqueduct kernel capture (orbis docs/METAL-BACKEND.md)\npipeline {:#x}\nframe {}\ngroups {} {} {}\npush push.bin {}\n",
            rec.pipeline, rec.frame, rec.groups[0], rec.groups[1], rec.groups[2], rec.push.len());
        w("push.bin", &rec.push);
        for &(binding, size, pre, post, guest) in &rec.bufs {
            let sl = |p: *mut u8| -> &[u8] {
                if p.is_null() || size == 0 || size > isize::MAX as u64 {
                    &[]
                } else {
                    // SAFETY: `p` is a mapped capture/guest buffer of `size` bytes after `queue_wait_idle`.
                    unsafe { std::slice::from_raw_parts(p as *const u8, size as usize) }
                }
            };
            if !guest.is_null() {
                w(&format!("buf{binding}_in.bin"), sl(guest));
                man += &format!("buffer {binding} {size} buf{binding}_in.bin -\n");
            } else {
                w(&format!("buf{binding}_in.bin"), sl(pre));
                w(&format!("buf{binding}_out.bin"), sl(post));
                man += &format!("buffer {binding} {size} buf{binding}_in.bin buf{binding}_out.bin\n");
            }
        }
        for (binding, inst, note) in &rec.tlas {
            w(&format!("tlas{binding}.bin"), inst);
            man += &format!("tlas {binding} {} tlas{binding}.bin # {note}\n", inst.len() / 64);
        }
        let mut g = c.geo.lock().unwrap();
        if let Some(f) = g.file.as_mut() { let _ = f.flush(); }
        let mut idx = Vec::with_capacity(g.by_addr.len() * 24);
        for (addr, (off, n)) in &g.by_addr { for v in [*addr, *off, *n] { idx.extend_from_slice(&v.to_le_bytes()); } }
        w("blas_index.bin", &idx);
        man += &format!("blas blas.bin blas_index.bin {} # (address, byte offset, f32 count) per BLAS; non-indexed xyz triangles, opaque geometry\n", g.by_addr.len());
        man += "instances 64-byte VkAccelerationStructureInstanceKHR: row-major 3x4, customIndex|mask<<24, sbt|flags<<24 (0x8 = force non-opaque), BLAS address\n";
        man += "slots push constants [[buffer(0)]], binding b [[buffer(b+1)]] (msl.py)\n";
        w("manifest.txt", man.as_bytes());
        let _ = std::io::stderr().flush();
        eprintln!("aqueduct: kernel capture written: {} ({} buffers, {} TLAS, {} BLAS)", c.dir.display(), rec.bufs.len(), rec.tlas.len(), g.by_addr.len());
    }

    /// The 64-byte buffer of the per-dispatch encoder break (native kernels
    /// only; created on first use).
    fn timing_break_buffer(&self) -> Option<vk::Buffer> {
        self.native_wg?;
        let mut g = self.timing_break.lock().ok()?;
        if g.is_none() {
            // SAFETY: `self.device` is live and `64` bytes fits any host-visible/private alignment.
            match unsafe { self.make_as_buffer(64, vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST, false) } {
                Ok((b, m, _)) => *g = Some((b, m)),
                Err(e) => { eprintln!("aqueduct: timing break buffer: {e}"); return None; }
            }
        }
        g.map(|(b, _)| b)
    }

    /// Native kernels: on before [`new`](Self::new), compute pipelines given
    /// an [`MslKernel`] use it on MoltenVK (its direct-MSL path) instead of
    /// translating their SPIR-V; any other driver, or MoltenVK without the
    /// layer-settings extension, takes the SPIR-V (printed once at start).
    /// Turns MoltenVK's argument buffers off for the instance.
    pub fn set_native_kernels(on: bool) { NATIVE_KERNELS.store(on, Ordering::Relaxed); }

    /// True when MSL kernels are in use (native kernels on, on MoltenVK).
    pub fn native_kernels(&self) -> bool { self.native_wg.is_some() }

    /// Like [`create_compute_pipeline_rt`](Self::create_compute_pipeline_rt),
    /// with the kernel's MSL for MoltenVK when native kernels are on (the
    /// SPIR-V is used otherwise and must be the same kernel).
    pub fn create_compute_pipeline_msl(
        &self,
        pipeline_id: ResourceId,
        cs_spirv: &[u8],
        msl_kernel: Option<MslKernel>,
        ssbo_count: u32,
        push_size: u32,
        as_bindings: &[u32],
    ) -> Result<(), String> {
        if cs_spirv.len() % 4 != 0 {
            return Err("SPIR-V length not word-aligned".into());
        }
        let words: Vec<u32> = cs_spirv.chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let dev = &self.device;
        // The MSL, when native kernels are on: the caller's, or for A/Bs
        // AQUEDUCT_MSL_OVERRIDE=<a.spv>=<b.metal>[;…] (a pipeline whose SPIR-V
        // equals a.spv gets b.metal; threadgroup size AQUEDUCT_MSL_TG, default
        // 8,8,1). MoltenVK's direct-MSL path: the magic word 0x19960412, then
        // the source, NUL-terminated.
        let override_src: Option<(Vec<u8>, [u32; 3])> = std::env::var("AQUEDUCT_MSL_OVERRIDE").ok().and_then(|spec| {
            spec.split(';').find_map(|pair| {
                let (spv, metal) = pair.split_once('=')?;
                (std::fs::read(spv).ok()? == cs_spirv).then(|| std::fs::read(metal).ok()).flatten()
            })
        }).map(|src| {
            let tg: Vec<u32> = std::env::var("AQUEDUCT_MSL_TG").ok().map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect()).filter(|v: &Vec<u32>| v.len() == 3).unwrap_or(vec![8, 8, 1]);
            (src, [tg[0], tg[1], tg[2]])
        });
        if override_src.is_some() && self.native_wg.is_none() {
            return Err("AQUEDUCT_MSL_OVERRIDE needs native kernels (MoltenVkBackend::set_native_kernels before new; MoltenVK with VK_EXT_layer_settings)".into());
        }
        // (bytes, is source, threads); MoltenVK's magic words: 0x19960412
        // source (NUL-terminated), 0x19981215 a compiled library.
        let native: Option<(&[u8], bool, [u32; 3])> = match (&override_src, msl_kernel) {
            (Some((src, tg)), _) => Some((src.as_slice(), true, *tg)),
            (None, Some(k)) if self.native_wg.is_some() => Some(match k.code {
                MslCode::Source(t) => (t.as_bytes(), true, k.threads),
                MslCode::Library(b) => (b, false, k.threads),
            }),
            _ => None,
        };
        let msl: Option<Vec<u32>> = native.map(|(code, is_src, _)| {
            let magic: u32 = if is_src { 0x1996_0412 } else { 0x1998_1215 };
            let mut bytes = magic.to_le_bytes().to_vec();
            bytes.extend_from_slice(code);
            if is_src { bytes.push(0); }
            while bytes.len() % 4 != 0 { bytes.push(0); }
            bytes.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
        });
        if override_src.is_some() {
            eprintln!("aqueduct: MSL override for a {}-byte SPIR-V module", cs_spirv.len());
        }
        let words = msl.as_ref().unwrap_or(&words);
        // SAFETY: `self.device` is live and `words` is a 32-bit-aligned SPIR-V/MSL payload;
        // all Vulkan handles created here are stored in `self.compute_pipelines`.
        unsafe {
            let module = dev.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(words), None)
                .map_err(|e| format!("shader module: {e:?}"))?;
            if let (Some((_, _, tg)), Some(set)) = (native, self.native_wg) {
                set(module, tg[0], tg[1], tg[2]);
            }
            let bindings: Vec<vk::DescriptorSetLayoutBinding> =
                (0..ssbo_count).map(|b| {
                    let ty = if as_bindings.contains(&b) {
                        vk::DescriptorType::ACCELERATION_STRUCTURE_KHR
                    } else {
                        vk::DescriptorType::STORAGE_BUFFER
                    };
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(b)
                        .descriptor_type(ty)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::COMPUTE)
                }).collect();
            let dset_layout = dev.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default()
                    .bindings(&bindings), None)
                .map_err(|e| format!("dset layout: {e:?}"))?;
            let pc_ranges = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .offset(0)
                .size(push_size.max(4))];
            let set_layouts = [dset_layout];
            let mut li = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&set_layouts);
            if push_size > 0 {
                li = li.push_constant_ranges(&pc_ranges);
            }
            let layout = dev.create_pipeline_layout(&li, None)
                .map_err(|e| format!("pipeline layout: {e:?}"))?;
            // slangc names the SPIR-V entry "main" regardless of
            // the source function name (the -entry flag selects
            // WHICH function, not its exported name).
            // (A direct-MSL module is looked up by exactly this name, and `main`
            // is not a legal Metal kernel name: the override's kernel is `main0`.)
            let entry = if msl.is_some() { c"main0" } else { std::ffi::CStr::from_bytes_with_nul(b"main\0").unwrap() };
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(entry);
            let ci = vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(layout);
            let pipeline = dev.create_compute_pipelines(
                    vk::PipelineCache::null(), &[ci], None)
                .map_err(|(_, e)| format!("compute pipeline: {e:?}"))?[0];
            self.compute_pipelines.lock().unwrap().insert(
                pipeline_id.raw(),
                MvkComputePipeline {
                    pipeline, layout, dset_layout, module, push_size,
                    ssbo_count,
                    as_bindings: as_bindings.to_vec(),
                });
        }
        Ok(())
    }

    /// Stage a storage-buffer binding for the next `Dispatch`
    /// (mirror of Tier-2's `bind_compute_storage_image` shape).
    pub fn bind_compute_buffer(&self, binding: u32, buffer_id: ResourceId) {
        self.compute_binds.lock().unwrap()
            .insert(binding, buffer_id.raw());
    }

    /// Write bytes into a (host-visible, coherent) guest buffer.
    pub fn buffer_write(&self, buffer_id: ResourceId, offset: u64, data: &[u8])
        -> Result<(), String>
    {
        // A ring buffer's write side is read only by the frame two back:
        // wait for that one; any other buffer may be read by the frame in
        // flight: wait for all.
        let ring = self.buffers.lock().unwrap().get(&buffer_id.raw()).map_or(false, |b| b.ring.is_some());
        // AQUEDUCT_FRAME_PROF: which non-ring buffers are written while a frame is in flight (each such write is a full wait).
        if !ring && std::env::var_os("AQUEDUCT_FRAME_PROF").is_some() && !self.pending.lock().unwrap().is_empty() {
            static SEEN: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());
            let mut seen = SEEN.lock().unwrap();
            match seen.iter_mut().find(|e| e.0 == buffer_id.raw()) { Some(e) => e.1 += 1, None => seen.push((buffer_id.raw(), 1)) }
            let total: u32 = seen.iter().map(|e| e.1).sum();
            if total % 240 == 0 { eprintln!("full-wait writes: {:?}", seen.iter().map(|e| format!("{:#x}×{}", e.0, e.1)).collect::<Vec<_>>()); }
        }
        self.settle(if ring { 1 } else { 0 }).map_err(|e| format!("frame wait: {e:?}"))?;
        let mut buffers = self.buffers.lock().unwrap();
        let b = buffers.get_mut(&buffer_id.raw())
            .ok_or_else(|| format!("buffer {buffer_id} not registered"))?;
        let off = checked_buffer_range(offset, data.len() as u64, b.size)?;
        b.sync_ring();
        let dst = b.write_ptr();
        if dst.is_null() {
            return Err("buffer memory not mapped".to_string());
        }
        // SAFETY: `checked_buffer_range` verified `offset + data.len() <= b.size <= isize::MAX`,
        // `dst` is host-visible mapped memory for `b.size` bytes, and `settle` waited for any in-flight GPU read.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(), dst.add(off), data.len());
        }
        Ok(())
    }

    /// Last measured GPU exec time in seconds (0.0 if timestamps are
    /// unsupported or no frame has been timed yet). The measured-truth
    /// input for calibrating the device cost model against real silicon.
    pub fn measured_gpu_time_s(&self) -> f64 {
        self.last_gpu_ns.load(Ordering::Relaxed) as f64 * 1e-9
    }

    /// The in-frame TLAS refits' GPU time of the last timed frame, seconds.
    pub fn measured_refit_time_s(&self) -> f64 { self.last_refit_ns.load(Ordering::Relaxed) as f64 * 1e-9 }

    /// Per-dispatch GPU time of the last timed frame, seconds, in dispatch
    /// order (empty without timestamps). Dispatch k's span runs from the
    /// previous stamp (frame top for k = 0) to the stamp after it, so the
    /// values sum to the frame's exec time up to the last stamped dispatch.
    pub fn measured_dispatch_times_s(&self) -> Vec<f64> {
        self.last_dispatch_ns.lock().unwrap().iter().map(|&ns| ns as f64 * 1e-9).collect()
    }

    /// The frames' actual on-screen times since the last call
    /// (VK_GOOGLE_display_timing; MoltenVK's MTLDrawable.presentedTime):
    /// (present id = the frame's sequence number, ns on the host clock of
    /// `host_time_ns`). Empty without the extension or a swapchain.
    /// Generated frames (`set_present_pre`) carry the frame's id with the
    /// high bit set.
    pub fn present_timings(&self) -> Vec<(u32, u64)> {
        self.poll_timings();
        self.timings.lock().unwrap().drain(..).collect()
    }

    /// Read the extension's history into `timings` (kept to 256).
    fn poll_timings(&self) {
        let Some(dt) = self.disp_timing.as_ref() else { return };
        let mut g = self.swap.lock().unwrap();
        let Some(sw) = g.as_mut() else { return };
        if sw.swapchain == vk::SwapchainKHR::null() { return; }
        // SAFETY: `ql()` serializes queue access; `dt` and `sw.swapchain` are live.
        let Ok(v) = ({ let _q = self.ql(); unsafe { dt.get_past_presentation_timing(sw.swapchain) } }) else { return };
        let mut t = self.timings.lock().unwrap();
        // AQUEDUCT_PRESENT_LOG=1: every entry the extension returns, shown or
        // not (actual 0 = the drawable was dropped), on the host clock.
        if std::env::var_os("AQUEDUCT_PRESENT_LOG").is_some() {
            for p in &v {
                eprintln!("present-shown {:#x} actual {} desired {:#x} earliest {} margin {}", p.present_id, p.actual_present_time, p.desired_present_time, p.earliest_present_time, p.present_margin);
            }
        }
        for p in v.iter().filter(|p| p.actual_present_time > 0) {
            t.push_back((p.present_id, p.actual_present_time));
        }
        while t.len() > 256 { t.pop_front(); }
    }

    /// Frame interpolation's present: before each frame's own image, present
    /// `buffer` (the generated in-between frame, laid out as the present
    /// source), the two paced half of `period_ns` apart. None: one image a frame.
    pub fn set_present_pre(&self, buffer_id: Option<ResourceId>, period_ns: u64) {
        if let Some(sw) = self.swap.lock().unwrap().as_mut() {
            sw.pre = buffer_id.map(|b| (b.raw(), period_ns));
        }
    }

    /// The display's refresh period (ns), when known.
    pub fn refresh_ns(&self) -> Option<u64> {
        let dt = self.disp_timing.as_ref()?;
        let sc = match self.swap.lock().unwrap().as_ref() { Some(s) if s.swapchain != vk::SwapchainKHR::null() => s.swapchain, _ => return None };
        // SAFETY: `dt` is valid for `self.device` and `sc` is a live swapchain.
        unsafe { dt.get_refresh_cycle_duration(sc) }.ok().map(|r| r.refresh_duration)
    }

    /// The sequence number of the frame last submitted (its present id).
    pub fn frame_seq_last(&self) -> u64 { self.frame_seq.load(Ordering::Relaxed) }

    /// Now on the host clock the present times use (mach_absolute_time in
    /// ns — CACurrentMediaTime's, MTLDrawable.presentedTime's).
    #[cfg(target_os = "macos")]
    pub fn host_time_ns() -> u64 {
        extern "C" { fn mach_absolute_time() -> u64; fn mach_timebase_info(info: *mut [u32; 2]) -> i32; }
        static TB: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
        // SAFETY: `mach_timebase_info` writes two `u32`s to stack `i`; `mach_absolute_time` has no preconditions.
        let (n, d) = *TB.get_or_init(|| { let mut i = [0u32; 2]; unsafe { mach_timebase_info(&mut i) }; (i[0].max(1), i[1].max(1)) });
        // SAFETY: `mach_absolute_time` is a pure macOS clock query with no preconditions.
        (unsafe { mach_absolute_time() } as u128 * n as u128 / d as u128) as u64
    }

    /// Now on the host's monotonic clock (non-macOS hosts, where
    /// Vulkan present timing is also CLOCK_MONOTONIC-based).
    #[cfg(not(target_os = "macos"))]
    pub fn host_time_ns() -> u64 {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `ts` is a stack-allocated `libc::timespec`.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }

    /// The `id<MTLDevice>` and the frame queue's `id<MTLCommandQueue>`
    /// (VK_EXT_metal_objects), unretained: valid while the backend lives.
    /// A Metal command buffer committed on that queue after a frame's
    /// submission runs after it (one queue, commit order).
    pub fn metal_device_queue(&self) -> Option<(*mut std::ffi::c_void, *mut std::ffi::c_void)> {
        let f = self.export_metal?;
        let mut q = vk::ExportMetalCommandQueueInfoEXT::default().queue(self._queue);
        let mut d = vk::ExportMetalDeviceInfoEXT::default();
        let mut info = vk::ExportMetalObjectsInfoEXT::default().push_next(&mut d).push_next(&mut q);
        // SAFETY: `f` is `vkExportMetalObjectsEXT`, `self.device` and `self._queue` are live, and `info` chains stack structs.
        unsafe { f(self.device.handle(), &mut info) };
        (!d.mtl_device.is_null() && !q.mtl_command_queue.is_null()).then(|| (d.mtl_device as *mut _, q.mtl_command_queue as *mut _))
    }

    /// Frames in flight: 2 overlaps CPU and GPU (throughput), 1 waits for the
    /// previous frame first (a base frame less input-to-photon latency).
    /// AQUEDUCT_FRAMES_IN_FLIGHT overrides.
    pub fn set_frames_in_flight(&self, n: usize) { FRAMES_IN_FLIGHT.store(n.clamp(1, 2), Ordering::Relaxed); }

    /// The FrameOp::HostSplit callback: at the op the frame's commands so far
    /// are submitted (committed on the queue — MoltenVK submits
    /// synchronously), then `f(id)` runs on the submitting thread — work it
    /// commits on the frame queue (`metal_device_queue`) runs after them and
    /// before the rest of the frame. It must not call back into the backend.
    /// The callback returns whether its work signals the HostSync (false:
    /// nothing encoded — the backend signals instead, so the frame never
    /// waits on it).
    pub fn set_host_split(&self, f: Option<Box<dyn Fn(u32, HostSync) -> bool + Send + Sync>>) { *self.host_split.lock().unwrap() = f; }

    /// The `id<MTLBuffer>` behind a buffer's memory (its primary side),
    /// unretained: valid while the buffer lives.
    pub fn metal_buffer(&self, buffer_id: ResourceId) -> Option<*mut std::ffi::c_void> {
        let f = self.export_metal?;
        let mem = self.buffers.lock().unwrap().get(&buffer_id.raw())?.memory;
        let mut b = vk::ExportMetalBufferInfoEXT::default().memory(mem);
        let mut info = vk::ExportMetalObjectsInfoEXT::default().push_next(&mut b);
        // SAFETY: `f` is `vkExportMetalObjectsEXT`, `self.device` and `mem` are live, and `info` chains stack `b`.
        unsafe { f(self.device.handle(), &mut info) };
        (!b.mtl_buffer.is_null()).then(|| b.mtl_buffer as *mut _)
    }

    /// Cumulative measured GPU exec time across all timed frames, seconds.
    pub fn total_gpu_time_s(&self) -> f64 {
        self.total_gpu_ns.load(Ordering::Relaxed) as f64 * 1e-9
    }

    /// Find a memory type index satisfying `type_bits` (the
    /// `memoryTypeBits` from a resource's memory requirements) with all
    /// of `flags` set. Returns `None` if no type matches.
    fn mem_type(&self, type_bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.mem_props.memory_type_count).find(|&i| {
            let supported = type_bits & (1 << i) != 0;
            let has_flags = self.mem_props.memory_types[i as usize]
                .property_flags.contains(flags);
            supported && has_flags
        })
    }

    /// Map a guest `TextureFormat`-as-`VkFormat`-numeric (the value the
    /// daemon passes to `set_image_format`) to an `ash` format. Falls
    /// back to RGBA8_UNORM for the clear+readback slice.
    fn vk_format(numeric: u32) -> vk::Format {
        match numeric {
            37 => vk::Format::R8G8B8A8_UNORM,
            43 => vk::Format::R8G8B8A8_SRGB,
            44 => vk::Format::B8G8R8A8_UNORM,
            50 => vk::Format::B8G8R8A8_SRGB,
            _  => vk::Format::R8G8B8A8_UNORM,
        }
    }

    /// Lazily materialise an image's `VkImage` + backing memory, in
    /// `COLOR_ATTACHMENT | TRANSFER_SRC | TRANSFER_DST` usage. Returns
    /// the `VkImage`, or `None` if allocation failed. Caller holds the
    /// `images` lock.
    fn ensure_image(&self, img: &mut MvkImage) -> Option<vk::Image> {
        if let Some(h) = img.image { return Some(h); }
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(img.format)
            .extent(vk::Extent3D { width: img.width, height: img.height, depth: 1 })
            .mip_levels(1).array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: `self.device` is live and `info` describes a 2D color image.
        let image = unsafe { self.device.create_image(&info, None) }.ok()?;
        // SAFETY: `image` was just created on `self.device`.
        let req = unsafe { self.device.get_image_memory_requirements(image) };
        let mt = self.mem_type(req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size).memory_type_index(mt);
        // SAFETY: `self.device` is live and `mt` is a valid memory type for `image`.
        let memory = unsafe { self.device.allocate_memory(&alloc, None) }.ok()?;
        // SAFETY: `image` and `memory` were created above with matching size/type.
        if unsafe { self.device.bind_image_memory(image, memory, 0) }.is_err() {
            // SAFETY: clean up locally-created `memory` and `image` on bind failure.
            unsafe { self.device.free_memory(memory, None);
                     self.device.destroy_image(image, None); }
            return None;
        }
        img.image = Some(image);
        img.memory = Some(memory);
        Some(image)
    }

    /// How many frames have been submitted to this backend. Diagnostic.
    pub fn submission_count(&self) -> u64 {
        self.submissions.load(Ordering::Relaxed)
    }

    /// Returns the Vulkan device properties (vendor name, device name,
    /// driver version). Diagnostic / smoke-test helper.
    pub fn device_summary(&self) -> String {
        // SAFETY: `self.physical` is a live physical device on `self.instance`.
        let props = unsafe { self.instance.get_physical_device_properties(self.physical) };
        let name: String = props.device_name_as_c_str()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "<unparseable>".into());
        format!(
            "vendor={:?} api={}.{}.{} device={}",
            self.vendor,
            vk::api_version_major(props.api_version),
            vk::api_version_minor(props.api_version),
            vk::api_version_patch(props.api_version),
            name,
        )
    }
}

/// Timestamp slots after every compute dispatch of a frame (per-pass GPU time).
const DISPATCH_STAMPS: u32 = 64;

// ─── Window presentation (CAMetalLayer swapchain) ─────────────────────────
impl MoltenVkBackend {
    /// Whether a swapchain can be attached (surface + swapchain extensions).
    pub fn can_present(&self) -> bool { self.swap_d.is_some() }

    /// Attach a CAMetalLayer (`layer`: a `CAMetalLayer *`) as the present
    /// target, `w × h` pixels. The frame's output buffer is shown with
    /// `set_present_source`; no CPU readback is involved.
    /// `AQUEDUCT_PRESENT=immediate` asks for an uncapped present mode.
    pub fn attach_metal_layer(&self, layer: *const std::ffi::c_void, w: u32, h: u32) -> Result<(), String> {
        let metal = self.metal_i.as_ref().ok_or("no VK_EXT_metal_surface")?;
        self.wait_pending().map_err(|e| format!("{e:?}"))?;
        self.detach_present();
        let info = vk::MetalSurfaceCreateInfoEXT::default().layer(layer as *const vk::CAMetalLayer);
        // SAFETY: `metal` is valid for `self.instance` and `layer` is a caller-supplied CAMetalLayer*.
        let surface = unsafe { metal.create_metal_surface(&info, None) }.map_err(|e| format!("metal surface: {e:?}"))?;
        let si = self.surface_i.as_ref().unwrap();
        // SAFETY: `self.physical` and `surface` are live handles on `self.instance`.
        let ok = unsafe { si.get_physical_device_surface_support(self.physical, self._queue_family, surface) }.unwrap_or(false);
        // SAFETY: `surface` is unsupported and owned locally; destroy before returning error.
        if !ok { unsafe { si.destroy_surface(surface, None) }; return Err("queue family cannot present to the surface".into()); }
        // SAFETY: `self.physical` and `surface` are live handles on `self.instance`.
        let modes = unsafe { si.get_physical_device_surface_present_modes(self.physical, surface) }.unwrap_or_default();
        let want_immediate = std::env::var("AQUEDUCT_PRESENT").map(|v| v == "immediate").unwrap_or(false);
        let mode = if want_immediate && modes.contains(&vk::PresentModeKHR::IMMEDIATE) { vk::PresentModeKHR::IMMEDIATE } else { vk::PresentModeKHR::FIFO };
        *self.swap.lock().unwrap() = Some(Swap {
            surface, swapchain: vk::SwapchainKHR::null(), images: Vec::new(), extent: vk::Extent2D { width: w, height: h },
            acquire: Vec::new(), done: Vec::new(), ring: 0, stage: None, src: None, pre: None, mode, stale: true,
        });
        self.recreate_swapchain(w, h)
    }

    /// The buffer shown at the end of the next frame (tightly packed RGBA8,
    /// `w × h`), or None to present nothing.
    pub fn set_present_source(&self, buffer_id: Option<ResourceId>, w: u32, h: u32) {
        if let Some(sw) = self.swap.lock().unwrap().as_mut() {
            sw.src = buffer_id.map(|b| (b.raw(), w, h));
        }
    }

    /// Debug: `AQUEDUCT_PRESENT_DUMP=<file.ppm>` — read the image just
    /// presented back from the swapchain (BGRA) and write it as a PPM: the
    /// check that the window shows what the frame buffer holds (swizzle,
    /// orientation, scale). Synchronous; call between frames.
    pub fn dump_presented(&self, path: &str) -> Result<(), String> {
        self.fg_drain();
        self.wait_pending().map_err(|e| format!("{e:?}"))?;
        // SAFETY: `ql()` serializes queue access while draining `self._queue`.
        unsafe { let _q = self.ql(); let _ = self.device.queue_wait_idle(self._queue); }
        let g = self.swap.lock().unwrap();
        let sw = g.as_ref().ok_or("no swapchain")?;
        // Every swapchain image (the last presented one among them), as
        // <path>.<k>.ppm.
        let (w, h) = (sw.extent.width, sw.extent.height);
        let dev = &self.device;
        for (k, &img) in sw.images.iter().enumerate() {
            // SAFETY: queue is idle; `img` is a live swapchain image and temporary buffer/cb
            // are freed after `queue_wait_idle`.
            unsafe {
                let size = (w as u64) * (h as u64) * 4;
                let bi = vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::TRANSFER_DST);
                let buf = dev.create_buffer(&bi, None).map_err(|e| format!("{e:?}"))?;
                let req = dev.get_buffer_memory_requirements(buf);
                let ti = self.find_mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT, vk::MemoryPropertyFlags::empty()).ok_or("no host mem")?;
                let mem = dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ti), None).map_err(|e| format!("{e:?}"))?;
                dev.bind_buffer_memory(buf, mem, 0).map_err(|e| format!("{e:?}"))?;
                let cb = dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.cmd_pool).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1)).map_err(|e| format!("{e:?}"))?[0];
                dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(|e| format!("{e:?}"))?;
                let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
                let b = |from, to| vk::ImageMemoryBarrier::default().image(img).subresource_range(range).old_layout(from).new_layout(to)
                    .src_access_mask(vk::AccessFlags::MEMORY_READ).dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[b(vk::ImageLayout::PRESENT_SRC_KHR, vk::ImageLayout::TRANSFER_SRC_OPTIMAL)]);
                let copy = vk::BufferImageCopy::default().buffer_row_length(w).buffer_image_height(h)
                    .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                    .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
                dev.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf, &[copy]);
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[], &[b(vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR)]);
                dev.end_command_buffer(cb).map_err(|e| format!("{e:?}"))?;
                let cbs = [cb];
                { let _q = self.ql(); dev.queue_submit(self._queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null()) }.map_err(|e| format!("{e:?}"))?;
                { let _q = self.ql(); let _ = dev.queue_wait_idle(self._queue); }
                let ptr = dev.map_memory(mem, 0, size, vk::MemoryMapFlags::empty()).map_err(|e| format!("{e:?}"))? as *const u8;
                let px = std::slice::from_raw_parts(ptr, size as usize);
                let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
                for p in px.chunks_exact(4) { ppm.extend_from_slice(&[p[2], p[1], p[0]]); } // BGRA → RGB
                let _ = std::fs::write(format!("{path}.{k}.ppm"), &ppm);
                dev.unmap_memory(mem);
                dev.free_command_buffers(self.cmd_pool, &cbs);
                dev.destroy_buffer(buf, None);
                dev.free_memory(mem, None);
            }
        }
        Ok(())
    }

    /// Recreate the swapchain for a new window size (also after OUT_OF_DATE).
    pub fn recreate_swapchain(&self, w: u32, h: u32) -> Result<(), String> {
        let (si, sd) = (self.surface_i.as_ref().ok_or("no surface ext")?, self.swap_d.as_ref().ok_or("no swapchain ext")?);
        // A resize to the extent the swapchain already has (macOS sends one
        // or two right after the window appears) is a no-op: rebuilding
        // waited for the in-flight frame — the first one, slow while the GPU
        // warms up — and stalled the viewer ~0.25 s at startup.
        {
            let g = self.swap.lock().unwrap();
            if let Some(sw) = g.as_ref() {
                if sw.swapchain != vk::SwapchainKHR::null() && !sw.stale {
                    // SAFETY: `self.physical` and `sw.surface` are live handles.
                    let caps = unsafe { si.get_physical_device_surface_capabilities(self.physical, sw.surface) }.map_err(|e| format!("{e:?}"))?;
                    let want = if caps.current_extent.width != u32::MAX { caps.current_extent } else { vk::Extent2D { width: w.max(1), height: h.max(1) } };
                    if want == sw.extent { return Ok(()); }
                }
            }
        }
        // The present thread holds acquired drawables of this swapchain: stop
        // it (they go with the old swapchain); it restarts on the next frame.
        self.fg_stop(false);
        self.wait_pending().map_err(|e| format!("{e:?}"))?;
        // SAFETY: `ql()` serializes queue access while waiting for `self._queue` idle.
        unsafe { let _q = self.ql(); let _ = self.device.queue_wait_idle(self._queue); }
        let mut g = self.swap.lock().unwrap();
        let sw = g.as_mut().ok_or("no surface attached")?;
        // SAFETY: `self.physical` and `sw.surface` are live handles.
        let caps = unsafe { si.get_physical_device_surface_capabilities(self.physical, sw.surface) }.map_err(|e| format!("{e:?}"))?;
        // SAFETY: `self.physical` and `sw.surface` are live handles.
        let fmts = unsafe { si.get_physical_device_surface_formats(self.physical, sw.surface) }.map_err(|e| format!("{e:?}"))?;
        // UNORM, not SRGB: the frame is already sRGB-encoded by the tonemap.
        let fmt = fmts.iter().find(|f| f.format == vk::Format::B8G8R8A8_UNORM).or(fmts.first()).copied().ok_or("no surface format")?;
        let extent = if caps.current_extent.width != u32::MAX { caps.current_extent } else { vk::Extent2D { width: w.max(1), height: h.max(1) } };
        let n = (caps.min_image_count + 1).min(if caps.max_image_count > 0 { caps.max_image_count } else { u32::MAX });
        let old = sw.swapchain;
        let ci = vk::SwapchainCreateInfoKHR::default()
            .surface(sw.surface).min_image_count(n).image_format(fmt.format).image_color_space(fmt.color_space)
            .image_extent(extent).image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE).pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE).present_mode(sw.mode).clipped(true).old_swapchain(old);
        // SAFETY: `sd` and `sw.surface` are live; `old` (if non-null) is retired into `ci`.
        let sc = unsafe { sd.create_swapchain(&ci, None) }.map_err(|e| format!("swapchain: {e:?}"))?;
        // SAFETY: present thread stopped and queue is idle, so `old` and old semaphores are unused.
        unsafe {
            if old != vk::SwapchainKHR::null() { sd.destroy_swapchain(old, None); }
            for s in sw.acquire.drain(..).chain(sw.done.drain(..)) { self.device.destroy_semaphore(s, None); }
        }
        sw.swapchain = sc;
        // SAFETY: `sc` is the newly created swapchain on `sd`.
        sw.images = unsafe { sd.get_swapchain_images(sc) }.map_err(|e| format!("{e:?}"))?;
        sw.extent = extent;
        // SAFETY: `self.device` is live; create binary acquire semaphores for the swapchain.
        for _ in 0..2 * sw.images.len() + 2 { sw.acquire.push(unsafe { self.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }.map_err(|e| format!("{e:?}"))?); }
        // SAFETY: `self.device` is live; create binary render-done semaphores per swapchain image.
        for _ in 0..sw.images.len() { sw.done.push(unsafe { self.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }.map_err(|e| format!("{e:?}"))?); }
        sw.stale = false;
        log::info!("MoltenVk present: swapchain {}×{} {:?} ×{} {:?}", extent.width, extent.height, fmt.format, sw.images.len(), sw.mode);
        Ok(())
    }

    fn detach_present(&self) {
        self.fg_stop(false);
        let mut g = self.swap.lock().unwrap();
        if let Some(sw) = g.take() {
            // SAFETY: present thread stopped above and `queue_wait_idle` drains GPU work before
            // destroying swapchain, stage image, semaphores, and surface.
            unsafe {
                { let _q = self.ql(); let _ = self.device.queue_wait_idle(self._queue); }
                if let Some((img, mem, _, _)) = sw.stage { self.device.destroy_image(img, None); self.device.free_memory(mem, None); }
                for s in sw.acquire.iter().chain(sw.done.iter()) { self.device.destroy_semaphore(*s, None); }
                if let Some(sd) = self.swap_d.as_ref() { if sw.swapchain != vk::SwapchainKHR::null() { sd.destroy_swapchain(sw.swapchain, None); } }
                if let Some(si) = self.surface_i.as_ref() { si.destroy_surface(sw.surface, None); }
            }
        }
    }

    /// The frame queue's lock (see `qlock`).
    fn ql(&self) -> std::sync::MutexGuard<'_, ()> {
        if !fg_prof_on() { return self.qlock.lock().unwrap_or_else(|e| e.into_inner()); }
        let t = std::time::Instant::now();
        let g = self.qlock.lock().unwrap_or_else(|e| e.into_inner());
        QLOCK_WAIT_NS.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        g
    }

    /// Wait (bounded) until the present thread holds no job and none is queued.
    fn fg_drain(&self) {
        let Some(sh) = self.fgp.lock().unwrap().shared.clone() else { return };
        let t0 = std::time::Instant::now();
        let mut q = sh.q.lock().unwrap();
        while (!q.jobs.is_empty() || q.busy) && !q.dead {
            let left = std::time::Duration::from_millis(5_000).saturating_sub(t0.elapsed());
            if left.is_zero() { log::warn!("MoltenVk present thread: drain timed out ({} queued, busy {})", q.jobs.len(), q.busy); break; }
            q = sh.cv.wait_timeout(q, left).unwrap().0;
        }
    }

    /// Stop and join the present thread (it finishes what it holds first) and
    /// free the staging slots.
    fn fg_stop(&self, present_parked: bool) {
        let (sh, th) = { let mut f = self.fgp.lock().unwrap(); (f.shared.take(), f.thread.take()) };
        if let Some(sh) = sh.as_ref() { let mut q = sh.q.lock().unwrap(); q.quit = true; q.present_parked = present_parked; sh.cv.notify_all(); }
        if let Some(t) = th { let _ = t.join(); }
        self.fg_free_slots();
    }

    fn fg_free_slots(&self) {
        let mut f = self.fgp.lock().unwrap();
        // SAFETY: `fg_drain` / `fg_stop` completed above, so slot images, fences, and command buffers are idle.
        unsafe {
            for s in f.slots.drain(..) {
                for (img, mem) in [s.gen, s.real] { self.device.destroy_image(img, None); self.device.free_memory(mem, None); }
            self.device.destroy_fence(s.fence, None);
            self.device.free_command_buffers(self.cmd_pool, &[s.cb]);
            }
        }
        f.w = 0; f.h = 0;
    }

    fn fg_image(&self, w: u32, h: u32) -> Option<(vk::Image, vk::DeviceMemory)> {
        let dev = &self.device;
        // SAFETY: `self.device` is live and `ii` describes a 2D RGBA8 staging image.
        unsafe {
            let ii = vk::ImageCreateInfo::default().image_type(vk::ImageType::TYPE_2D).format(vk::Format::R8G8B8A8_UNORM)
                .extent(vk::Extent3D { width: w, height: h, depth: 1 }).mip_levels(1).array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1).tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            let img = dev.create_image(&ii, None).ok()?;
            let req = dev.get_image_memory_requirements(img);
            let ti = self.find_mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty())?;
            let mem = dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ti), None).ok()?;
            dev.bind_image_memory(img, mem, 0).ok()?;
            Some((img, mem))
        }
    }

    /// Frame interpolation's frame tail: copy the generated and the real
    /// image into a free staging slot (recorded into `cb`), for the present
    /// thread. None: present on the render thread instead (no generated
    /// frame, AQUEDUCT_PRESENT_THREAD=0, or the thread is gone).
    fn fg_record_staged(&self, cb: vk::CommandBuffer, buffers: &HashMap<u32, MvkBuffer>) -> Option<FgJob> {
        if std::env::var("AQUEDUCT_PRESENT_THREAD").map_or(false, |v| v == "0") { return None; }
        let (src, w, h, pid, period) = {
            let g = self.swap.lock().unwrap();
            let sw = g.as_ref()?;
            if sw.stale || sw.swapchain == vk::SwapchainKHR::null() { return None; }
            let (src, w, h) = sw.src?;
            let (pid, period) = sw.pre?;
            (src, w, h, pid, period)
        };
        let real_buf = buffers.get(&src)?.buffer;
        let gen_buf = buffers.get(&pid)?.buffer;
        let resize = { let f = self.fgp.lock().unwrap(); f.slots.is_empty() || f.w != w || f.h != h };
        if resize {
            self.fg_drain();
            self.fg_free_slots();
            let mut slots = Vec::new();
            for _ in 0..FG_SLOTS {
                // SAFETY: `self.cmd_pool` is valid under `submit_lock` and freed in `fg_free_slots`.
                let cb = unsafe { self.device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1)) }.ok()?[0];
                // SAFETY: `self.device` is valid and `fence` is destroyed in `fg_free_slots`.
                let fence = unsafe { self.device.create_fence(&vk::FenceCreateInfo::default(), None) }.ok()?;
                slots.push(FgSlot { gen: self.fg_image(w, h)?, real: self.fg_image(w, h)?, cb, fence });
            }
            let mut f = self.fgp.lock().unwrap();
            f.slots = slots; f.w = w; f.h = h;
        }
        // The thread, started on first use.
        let sh = {
            let mut f = self.fgp.lock().unwrap();
            if f.shared.is_none() {
                let sh = std::sync::Arc::new(FgShared { q: Mutex::new(FgQueue::default()), cv: std::sync::Condvar::new() });
                let ctx = FgCtx {
                    dev: self.device.clone(), export_metal: self.export_metal, sd: self.swap_d.clone()?, queue: self.present_queue, qfam: self._queue_family,
                    qlock: self.qlock.clone(),
                    slock: if self.present_queue == self._queue { self.qlock.clone() } else { std::sync::Arc::new(Mutex::new(())) },
                    swap: self.swap.clone(), sh: sh.clone(),
                    timing: self.disp_timing.is_some(), log: std::env::var_os("AQUEDUCT_PRESENT_LOG").is_some(),
                    pacer: self.pacer, present_wait: self.present_wait.clone(),
                };
                match self.pacer {
                    PacerKind::None => log::warn!("MoltenVk present thread: NO PACING — the driver has no VK_KHR_present_id + VK_KHR_present_wait (or AQUEDUCT_PACER=none); generated frames may never be seen"),
                    k => log::info!("MoltenVk present thread: pacer {k:?}"),
                }
                match std::thread::Builder::new().name("aqueduct-present".into()).spawn(move || fg_present_thread(ctx)) {
                    Ok(t) => { f.thread = Some(t); f.shared = Some(sh); log::info!("MoltenVk present thread: started"); }
                    Err(e) => { log::error!("MoltenVk present thread: spawn {e}"); return None; }
                }
            }
            f.shared.clone()?
        };
        // A free slot (bounded wait: the thread frees one per blit).
        let k = {
            let t0 = std::time::Instant::now();
            let mut q = sh.q.lock().unwrap();
            loop {
                if q.dead { return None; }
                if let Some(k) = (0..FG_SLOTS).find(|&k| !q.used[k]) { q.used[k] = true; break k; }
                let left = std::time::Duration::from_millis(2_000).saturating_sub(t0.elapsed());
                if left.is_zero() { log::warn!("MoltenVk present thread: no free slot in 2 s"); return None; }
                q = sh.cv.wait_timeout(q, left).unwrap().0;
            }
        };
        let (gen_img, real_img) = { let f = self.fgp.lock().unwrap(); (f.slots[k].gen.0, f.slots[k].real.0) };
        let dev = &self.device;
        let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
        let barrier = |img, from, to, sa, da| vk::ImageMemoryBarrier::default().image(img).subresource_range(range)
            .old_layout(from).new_layout(to).src_access_mask(sa).dst_access_mask(da)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
        for (buf, img) in [(gen_buf, gen_img), (real_buf, real_img)] {
            // SAFETY: `cb` is recording, and `buf` / `img` are live handles for this frame.
            unsafe {
                let bb = vk::BufferMemoryBarrier::default().buffer(buf).offset(0).size(vk::WHOLE_SIZE)
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[bb],
                    &[barrier(img, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE)]);
                let copy = vk::BufferImageCopy::default().buffer_offset(0).buffer_row_length(w).buffer_image_height(h)
                    .image_subresource(layers).image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
                dev.cmd_copy_buffer_to_image(cb, buf, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[copy]);
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[],
                    &[barrier(img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ)]);
            }
        }
        Some(FgJob { slot: k, gen: gen_img, real: real_img, w, h, seq: 0, half_ns: period.clamp(8_000_000, 200_000_000) / 2, t_ready: 0, direct: None, blit_fence: vk::Fence::null() })
    }

    /// Frame interpolation, between frames: with the frame's fence not yet
    /// waited, take two parked drawables (waiting while the GPU still works
    /// on the frame) and submit, on the frame queue, the blit of the staged
    /// images into them — it runs as the frame ends, before the next frame's
    /// work. Recorded in the frame's own tail the drawables were not free yet
    /// (4 needed, a CAMetalLayer has 3); blitted on the present thread's queue
    /// they waited behind the next frame's long dispatches (34–36 ms a pair,
    /// 2026-10-02). No parked pair in time: the job stays staged.
    fn fg_direct(&self, j: &mut FgJob, frame_fence: vk::Fence) {
        let Some(sh) = self.fgp.lock().unwrap().shared.clone() else { return };
        let Some((sc, images, ext)) = ({ let g = self.swap.lock().unwrap(); g.as_ref().and_then(|sw| (!sw.stale).then(|| (sw.swapchain, sw.images.clone(), sw.extent))) }) else { return };
        let dev = &self.device;
        // Wait for a parked pair while the frame is on the GPU (free time) and,
        // once it is done, up to half a period + 10 ms more: the pair's second
        // drawable frees when the previous real frame is ON SCREEN (half a
        // period after the previous hand-off plus the present-to-screen time:
        // ~20 ms windowed, ~8 fullscreen). Waiting here, before the next frame
        // is submitted, keeps the blit between the frames and paces the render
        // loop to the display chain, like vsync back-pressure. Falling back to
        // staged at once let the staged job take the drawables as they freed,
        // so the next frame missed too and the direct path never recovered
        // (0/120, fullscreen, 2026-10-02). Staged stays as the safety net.
        let mut done_at: Option<std::time::Instant> = None;
        let pair = {
            let t0 = std::time::Instant::now();
            let mut q = sh.q.lock().unwrap();
            loop {
                q.parked.retain(|p| p.0 == sc);
                if q.parked.len() >= 2 { let a = q.parked.remove(0); let b = q.parked.remove(0); sh.cv.notify_all(); break Some((a, b)); }
                if q.dead || q.quit { break None; }
                // SAFETY: `frame_fence` is a live fence for the currently-pending frame.
                let frame_done = unsafe { dev.get_fence_status(frame_fence) }.unwrap_or(true);
                if frame_done && done_at.is_none() { done_at = Some(std::time::Instant::now()); }
                // The grace runs from the frame's completion; the frame itself
                // gets a generous bound (a frame never takes 500 ms here).
                let grace = std::time::Duration::from_millis((j.half_ns / 1_000_000 + 10).min(60));
                let out = done_at.map_or(t0.elapsed() >= std::time::Duration::from_millis(500), |d| d.elapsed() >= grace);
                if out {
                    if fg_prof_on() { eprintln!("fg-direct miss: parked {} outstanding {} busy {} jobs {} after {:.1} ms (frame done {frame_done})", q.parked.len(), q.outstanding, q.busy, q.jobs.len(), t0.elapsed().as_secs_f64() * 1e3); }
                    break None;
                }
                q = sh.cv.wait_timeout(q, std::time::Duration::from_millis(1)).unwrap().0;
            }
        };
        if let Some(d) = done_at { FG_DIRECT_WAIT_NS.fetch_add(d.elapsed().as_nanos() as u64, Ordering::Relaxed); }
        let Some((g0, r0)) = pair else { return };
        if (g0.1 as usize) >= images.len() || (r0.1 as usize) >= images.len() {
            let mut q = sh.q.lock().unwrap();
            q.parked.insert(0, r0);
            q.parked.insert(0, g0);
            return;
        }
        let (cb, fence) = { let f = self.fgp.lock().unwrap(); (f.slots[j.slot].cb, f.slots[j.slot].fence) };
        let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
        let barrier = |img, from, to, sa, da| vk::ImageMemoryBarrier::default().image(img).subresource_range(range)
            .old_layout(from).new_layout(to).src_access_mask(sa).dst_access_mask(da)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
        // SAFETY: `cb` and `fence` belong to `slots[j.slot]` (owned exclusively until handed off),
        // `g0.1`/`r0.1` were bounds-checked against `images`, and `ql()` serializes `queue_submit`.
        let ok = unsafe {
            let _ = dev.reset_fences(&[fence]);
            let _ = dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty());
            let _ = dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT));
            let mb = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ);
            let to_dst: Vec<vk::ImageMemoryBarrier> = [g0.1, r0.1].iter().map(|&i| barrier(images[i as usize], vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE)).collect();
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[mb], &[], &to_dst);
            let (ew, eh) = (ext.width as i32, ext.height as i32);
            let filter = if j.w as i32 == ew && j.h as i32 == eh { vk::Filter::NEAREST } else { vk::Filter::LINEAR };
            for (src, idx) in [(j.gen, g0.1), (j.real, r0.1)] {
                let blit = vk::ImageBlit::default().src_subresource(layers).dst_subresource(layers)
                    .src_offsets([vk::Offset3D::default(), vk::Offset3D { x: j.w as i32, y: j.h as i32, z: 1 }])
                    .dst_offsets([vk::Offset3D::default(), vk::Offset3D { x: ew, y: eh, z: 1 }]);
                dev.cmd_blit_image(cb, src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, images[idx as usize], vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], filter);
            }
            let to_present: Vec<vk::ImageMemoryBarrier> = [g0.1, r0.1].iter().map(|&i| barrier(images[i as usize], vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty())).collect();
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[], &to_present);
            let _ = dev.end_command_buffer(cb);
            let one = [cb];
            let _q = self.ql();
            dev.queue_submit(self._queue, &[vk::SubmitInfo::default().command_buffers(&one)], fence).is_ok()
        };
        if ok {
            j.direct = Some([g0, r0]);
            j.blit_fence = fence;
        } else {
            // Not submitted: the drawables go back to the parked list.
            let mut q = sh.q.lock().unwrap();
            q.parked.insert(0, r0); q.parked.insert(0, g0);
        }
    }

    /// Record the present copy at the end of a frame: the source buffer →
    /// the RGBA8 stage image → blit (swizzle, scale) into the acquired
    /// swapchain image, left in PRESENT_SRC. Returns (image index, swapchain,
    /// acquire semaphore, render-done semaphore) for the submit and present.
    /// The frame's presents, in order: (image index, swapchain, acquire
    /// semaphore, render-done semaphore, generated) — the generated frame
    /// first when `set_present_pre` is on, then the frame's own.
    fn record_present(&self, cb: vk::CommandBuffer, buffers: &HashMap<u32, MvkBuffer>)
        -> Option<Vec<(u32, vk::SwapchainKHR, vk::Semaphore, vk::Semaphore, bool)>>
    {
        let sd = self.swap_d.as_ref()?;
        let mut g = self.swap.lock().unwrap();
        let sw = g.as_mut()?;
        let (src, w, h) = sw.src?;
        if sw.stale || sw.swapchain == vk::SwapchainKHR::null() { return None; }
        let buf = buffers.get(&src)?.buffer;
        let dev = &self.device;
        // The stage image, (re)made at the source size.
        if sw.stage.map_or(true, |s| s.2 != w || s.3 != h) {
            // SAFETY: `self.device` is live and previous stage image (if any) is replaced after `settle(1)` / swap wait.
            unsafe {
                if let Some((img, mem, _, _)) = sw.stage.take() { dev.destroy_image(img, None); dev.free_memory(mem, None); }
                let ii = vk::ImageCreateInfo::default().image_type(vk::ImageType::TYPE_2D).format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: w, height: h, depth: 1 }).mip_levels(1).array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1).tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
                    .initial_layout(vk::ImageLayout::UNDEFINED);
                let img = dev.create_image(&ii, None).ok()?;
                let req = dev.get_image_memory_requirements(img);
                let ti = self.find_mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty())?;
                let mem = dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ti), None).ok()?;
                dev.bind_image_memory(img, mem, 0).ok()?;
                sw.stage = Some((img, mem, w, h));
            }
        }
        let stage = sw.stage.unwrap().0;
        let mut srcs: Vec<(vk::Buffer, bool)> = Vec::new();
        if let Some((pid, _)) = sw.pre { if let Some(b) = buffers.get(&pid) { srcs.push((b.buffer, true)); } }
        srcs.push((buf, false));
        let mut out = Vec::new();
        for (buf, gen) in srcs {
        let acq = sw.acquire[sw.ring % sw.acquire.len()];
        // SAFETY: `sw.swapchain` and `acq` are valid Vulkan handles.
        let idx = match unsafe { sd.acquire_next_image(sw.swapchain, 1_000_000_000, acq, vk::Fence::null()) } {
            Ok((i, _)) => i,
            Err(e) => { sw.stale = true; log::warn!("MoltenVk present: acquire {e:?}"); return if out.is_empty() { None } else { Some(out) }; }
        };
        sw.ring += 1;
        let (Some(&target), Some(&done_sem)) = (sw.images.get(idx as usize), sw.done.get(idx as usize)) else {
            sw.stale = true;
            return if out.is_empty() { None } else { Some(out) };
        };
        let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
        let barrier = |img, from, to, sa, da| vk::ImageMemoryBarrier::default().image(img).subresource_range(range)
            .old_layout(from).new_layout(to).src_access_mask(sa).dst_access_mask(da)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
        // SAFETY: `cb` is recording, `buf`/`stage`/`target` are valid live resources, and `idx` is bounds-checked.
        unsafe {
            let bb = vk::BufferMemoryBarrier::default().buffer(buf).offset(0).size(vk::WHOLE_SIZE)
                .src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[bb],
                &[barrier(stage, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE),
                  barrier(target, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE)]);
            let copy = vk::BufferImageCopy::default().buffer_offset(0).buffer_row_length(w).buffer_image_height(h)
                .image_subresource(layers).image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
            dev.cmd_copy_buffer_to_image(cb, buf, stage, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[copy]);
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[],
                &[barrier(stage, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ)]);
            let (ew, eh) = (sw.extent.width as i32, sw.extent.height as i32);
            let blit = vk::ImageBlit::default().src_subresource(layers).dst_subresource(layers)
                .src_offsets([vk::Offset3D::default(), vk::Offset3D { x: w as i32, y: h as i32, z: 1 }])
                .dst_offsets([vk::Offset3D::default(), vk::Offset3D { x: ew, y: eh, z: 1 }]);
            let filter = if w as i32 == ew && h as i32 == eh { vk::Filter::NEAREST } else { vk::Filter::LINEAR };
            dev.cmd_blit_image(cb, stage, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, target, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], filter);
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[],
                &[barrier(target, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty())]);
        }
        out.push((idx, sw.swapchain, acq, done_sem, gen));
        }
        Some(out)
    }
}

impl Drop for MoltenVkBackend {
    fn drop(&mut self) {
        // A wedged queue never goes idle: skip the wait (and the resource
        // teardown that needs it) and let the process reclaim on exit.
        if self.stalled.load(Ordering::Relaxed) {
            log::warn!("MoltenVk drop: backend stalled — skipping device_wait_idle and teardown");
            return;
        }
        let _ = self.wait_pending();
        self.detach_present();
        // SAFETY: all pending frames and present threads have been drained/stopped;
        // destroy child resources before the device, and the device before the instance.
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Some((sem, _)) = self.split_sync { self.device.destroy_semaphore(sem, None); }
            for (_, cp) in self.compute_pipelines.lock().unwrap().drain() {
                self.device.destroy_pipeline(cp.pipeline, None);
                self.device.destroy_pipeline_layout(cp.layout, None);
                self.device.destroy_descriptor_set_layout(cp.dset_layout, None);
                self.device.destroy_shader_module(cp.module, None);
            }
            for (pool, _) in self.desc_pool.lock().unwrap().iter() {
                if *pool != vk::DescriptorPool::null() {
                    self.device.destroy_descriptor_pool(*pool, None);
                }
            }
            for (_, img) in self.images.lock().unwrap().drain() {
                if let Some(h) = img.image { self.device.destroy_image(h, None); }
                if let Some(m) = img.memory { self.device.free_memory(m, None); }
            }
            for s in self.staging.lock().unwrap().iter_mut() { if let Some(sg) = s.take() { self.device.unmap_memory(sg.memory); self.device.destroy_buffer(sg.buffer, None); self.device.free_memory(sg.memory, None); } }
            for (_, b) in self.buffers.lock().unwrap().drain() {
                if let Some(r) = b.ring { self.device.unmap_memory(r.memory); self.device.destroy_buffer(r.buffer, None); self.device.free_memory(r.memory, None); }
                self.device.unmap_memory(b.memory);
                self.device.destroy_buffer(b.buffer, None);
                self.device.free_memory(b.memory, None);
            }
            for (_, p) in self.pipelines.lock().unwrap().drain() {
                if let Some(vk) = p.materialized { self.destroy_pipeline_vk(vk); }
            }
            if self.query_pool != vk::QueryPool::null() {
                self.device.destroy_query_pool(self.query_pool, None);
            }
            if self.build_pool != self.cmd_pool { self.device.destroy_command_pool(self.build_pool, None); }
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

impl Backend for MoltenVkBackend {
    fn identity(&self) -> BackendId {
        BackendId::new(self.vendor, self.generation)
    }

    fn caps(&self) -> u64 {
        use aqueduct_gpu::payloads::HandshakeResponse as H;
        // Tier-3 advertises the full grown-up surface: compute,
        // composition, SPIR-V upload (cold path), share-surface.
        // Bundle load lands when the bundle materialisation pipeline
        // ships (Phase 2.x).
        H::CAPS_COMPUTE
            | H::CAPS_COMPOSITION
            | H::CAPS_SHARE_SURFACE
            | H::CAPS_SPIRV_UPLOAD
    }

    fn max_frame_bytes(&self) -> u32 {
        // GPU paths can chew much larger frames than tier-1. Cap at
        // 16 MiB — Vulkan's typical maxPushConstantsSize and
        // maxCommandBuffer constraints aren't hit until well past
        // this.
        16 * (1 << 20)
    }

    fn max_fences_inflight(&self) -> u32 {
        128
    }

    fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
        // Real impl: vkAllocateMemory of a host-visible region, return
        // a token the guest kmod imports. Stub here so handshake-level
        // wiring works.
        let n = self.submissions.fetch_add(0, Ordering::Relaxed);
        let mut tok = [0u8; 32];
        tok[..8].copy_from_slice(&n.to_le_bytes());
        tok[31] = 0xCE; // tier-3 sentinel
        tok
    }

    fn image_created(&self, image_id: ResourceId, width: u32, height: u32) {
        self.images.lock().unwrap().insert(image_id.raw(), MvkImage {
            width, height,
            format: vk::Format::R8G8B8A8_UNORM, // until set_image_format
            image: None, memory: None,
        });
    }

    fn set_image_format(&self, image_id: ResourceId, vk_format: u32) {
        if let Some(img) = self.images.lock().unwrap().get_mut(&image_id.raw()) {
            // Safe to change while the VkImage hasn't been materialised
            // yet (the common order: image_created → set_image_format →
            // first submit). If already created, leave it — re-creation
            // mid-life isn't needed for the clear+readback slice.
            if img.image.is_none() {
                img.format = Self::vk_format(vk_format);
            }
        }
    }

    fn image_destroyed(&self, image_id: ResourceId) {
        if let Some(img) = self.images.lock().unwrap().remove(&image_id.raw()) {
            if let (Some(h), Some(m)) = (img.image, img.memory) { self.defer(Grave::Image(h, m)); }
        }
    }

    fn buffer_created(&self, buffer_id: ResourceId, size: u64) {
        let size = size.max(1);
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST
                | vk::BufferUsageFlags::TRANSFER_SRC
                | vk::BufferUsageFlags::STORAGE_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `self.device` is live and `info` specifies a valid buffer size/usage.
        let buffer = match unsafe { self.device.create_buffer(&info, None) } {
            Ok(b) => b,
            Err(e) => { log::warn!("MoltenVk buffer_created: create {e:?}"); return; }
        };
        // SAFETY: `buffer` was just created on `self.device`.
        let req = unsafe { self.device.get_buffer_memory_requirements(buffer) };
        let Some(mt) = self.mem_type(req.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
        else {
            log::warn!("MoltenVk buffer_created: no host-visible memory type");
            // SAFETY: `buffer` has no bound memory and is owned locally.
            unsafe { self.device.destroy_buffer(buffer, None); }
            return;
        };
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size).memory_type_index(mt);
        // SAFETY: `mt` is a valid host-visible coherent memory type for `buffer`.
        let memory = match unsafe { self.device.allocate_memory(&alloc, None) } {
            Ok(m) => m,
            Err(e) => {
                log::warn!("MoltenVk buffer_created: alloc {e:?}");
                // SAFETY: `buffer` has no bound memory and is owned locally.
                unsafe { self.device.destroy_buffer(buffer, None); }
                return;
            }
        };
        // SAFETY: `buffer` and `memory` match in requirements and size.
        unsafe { let _ = self.device.bind_buffer_memory(buffer, memory, 0); }
        // SAFETY: `memory` is host-visible and spans `req.size` bytes.
        let mapped = unsafe {
            self.device.map_memory(memory, 0, req.size, vk::MemoryMapFlags::empty())
        }.map(|p| p as *mut u8).unwrap_or(std::ptr::null_mut());
        self.buffers.lock().unwrap().insert(buffer_id.raw(), MvkBuffer {
            size, buffer, memory, mapped, ring: None,
        });
    }

    fn buffer_destroyed(&self, buffer_id: ResourceId) {
        if let Some(b) = self.buffers.lock().unwrap().remove(&buffer_id.raw()) {
            // A frame in flight may still read it: freed when it completes.
            let mut v = vec![(b.buffer, b.memory)];
            // SAFETY: `b.memory` is mapped for the lifetime of `MvkBuffer` and unmapped once before deferring free.
            if !b.mapped.is_null() { unsafe { self.device.unmap_memory(b.memory); } }
            if let Some(r) = b.ring {
                // SAFETY: `r.memory` is mapped for the lifetime of `RingSide` and unmapped once before deferring free.
                if !r.mapped.is_null() { unsafe { self.device.unmap_memory(r.memory); } }
                v.push((r.buffer, r.memory));
            }
            self.defer(Grave::Buffers(v));
        }
    }

    fn buffer_read_bytes(&self, buffer_id: ResourceId, offset: u64, size: u64)
        -> Result<Vec<u8>, String>
    {
        // The frame writing it may still be in flight (async frames).
        self.wait_pending().map_err(|e| format!("frame wait: {e:?}"))?;
        let buffers = self.buffers.lock().unwrap();
        let b = buffers.get(&buffer_id.raw())
            .ok_or_else(|| format!("buffer {buffer_id} not registered"))?;
        let off = checked_buffer_range(offset, size, b.size)?;
        if b.mapped.is_null() {
            return Err("buffer memory not mapped".to_string());
        }
        // HOST_COHERENT: device writes are visible post-fence without
        // an explicit invalidate.
        let mut out = vec![0u8; size as usize];
        // SAFETY: `wait_pending` finished GPU writes; `checked_buffer_range` verified
        // `offset + size <= b.size <= isize::MAX` and `b.mapped` is valid for `b.size` bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                b.mapped.add(off), out.as_mut_ptr(), size as usize);
        }
        Ok(out)
    }

    /// Tier-3 pipeline-create hook: stash the VS+FS SPIR-V (the real
    /// VkPipeline is built lazily at first draw — see
    /// `create_graphics_pipeline`).
    fn pipeline_created(&self, pipeline_id: ResourceId,
                        vs_spirv: &[u8], fs_spirv: &[u8]) {
        self.create_graphics_pipeline(pipeline_id, vs_spirv, fs_spirv);
    }

    /// Replay the frame's op stream as real Vulkan commands on Metal:
    /// render-pass clear + draws (`vkCmdDraw` via registered pipelines)
    /// + image→buffer readback.
    fn submit_frame(
        &self,
        _fence_id: ResourceId,
        _timeline: u64,
        frame_buf: &[u8],
    ) -> bool {
        self.submissions.fetch_add(1, Ordering::Relaxed);
        let _guard = self.submit_lock.lock().unwrap();
        match self.record_and_submit(frame_buf) {
            Ok(()) => true,
            // A stall is the one failure the caller must see: the frame never
            // completed and the backend should be replaced.
            Err(vk::Result::TIMEOUT) => false,
            Err(e) => { log::warn!("MoltenVk submit_frame: {e:?}"); true }
        }
    }

    fn measured_gpu_time_s(&self) -> Option<f64> {
        match self.last_gpu_ns.load(Ordering::Relaxed) {
            0 => None,
            ns => Some(ns as f64 * 1e-9),
        }
    }
}

impl MoltenVkBackend {
    /// Record + submit one frame's clear/copy ops. Errors are returned
    /// (logged by the caller); the frame is still "consumed".
    fn record_and_submit(&self, frame_buf: &[u8]) -> Result<(), vk::Result> {
        // Two frames in flight: the frame two back must be complete before
        // this one reuses its slot (descriptor pool, query range) and the
        // ring buffers' side it read; the previous frame keeps running.
        self.settle(1)?;
        let seq = self.frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let slot = (seq % 2) as usize;
        let cap_cfg = kernel_capture().filter(|c| c.frame == seq);
        let mut cap: Option<CapRec> = None;
        let q0 = slot as u32 * (3 + DISPATCH_STAMPS);
        // Ring buffers: the side this frame binds takes the other side's
        // content where no write has done so since the flip.
        for b in self.buffers.lock().unwrap().values_mut() { if b.ring.is_some() { b.sync_ring(); } }
        let t_rec = std::time::Instant::now();
        let dev = &self.device;
        let alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: `self.cmd_pool` is guarded by `self.submit_lock` and freed in `finish`.
        let mut cb = unsafe { dev.allocate_command_buffers(&alloc)? }[0];
        // SAFETY: `cb` is a freshly allocated primary command buffer.
        unsafe {
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
        }
        let mut split_cbs: Vec<vk::CommandBuffer> = Vec::new();
        // The last host split's signal value: the next Vulkan submit of the
        // frame waits for it (HostSync).
        let mut split_wait: Option<u64> = None;

        // Measured GPU exec time (D-M6): reset the pool + stamp the top of
        // the pipe before any work; stamp the bottom just before close.
        let timing = self.query_pool != vk::QueryPool::null();
        let mut n_stamped = 0u32;
        if timing {
            // SAFETY: `self.query_pool` is valid for `[q0, q0 + 3 + DISPATCH_STAMPS)` on this slot.
            unsafe {
                dev.cmd_reset_query_pool(cb, self.query_pool, q0, 3 + DISPATCH_STAMPS);
                dev.cmd_write_timestamp(
                    cb, vk::PipelineStageFlags::TOP_OF_PIPE, self.query_pool, q0);
            }
        }

        // In-frame TLAS refits (refit_scene_tlas_inline): recorded first, the
        // new TLAS swapped in before any dispatch binds it; the old one
        // (the refit's source) retires when this frame completes.
        let mut retire: Vec<u32> = Vec::new();
        if let Some(asd) = self.as_device.as_ref() {
            let mut accels = self.accels.lock().unwrap();
            for (key, a) in accels.iter_mut() {
                if !a.inline_refit && !a.inline_build { continue; }
                let full = a.inline_build;
                a.inline_refit = false; a.inline_build = false;
                if a.tlas_pending.is_some() || a.inst_shadow.is_empty() { continue; }
                let src = a.tlas;
                let spare = a.tlas_spares.pop();
                // A full build ignores the source (its count may differ); the old TLAS still retires with this frame.
                let refit_src = if full || src == vk::AccelerationStructureKHR::null() { None } else { Some(src) };
                // SAFETY: `asd` is valid, `cb` is recording, and old TLAS buffers are retired on `seq`.
                match unsafe { self.submit_tlas_build(asd, &a.inst_shadow, a.inst_gen, &a.inst_log, spare, false, refit_src, Some(cb)) } {
                    Ok((tlas, owned, _, _)) => {
                        let old_owned = std::mem::replace(&mut a.tlas_owned, Some(owned));
                        a.tlas = tlas;
                        // The source is read by THIS frame (and any older one): it retires when this frame completes.
                        if let Some(o) = old_owned { a.tlas_retired.push((seq, src, o)); retire.push(*key); }
                        Self::compact_inst_log(a);
                    }
                    Err(e) => log::warn!("in-frame TLAS refit: {e}"),
                }
            }
            if !retire.is_empty() {
                let barrier = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::ACCELERATION_STRUCTURE_WRITE_KHR)
                    .dst_access_mask(vk::AccessFlags::ACCELERATION_STRUCTURE_READ_KHR | vk::AccessFlags::SHADER_READ);
                // SAFETY: `cb` is recording and `barrier` lives on stack.
                unsafe {
                    dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ACCELERATION_STRUCTURE_BUILD_KHR,
                        vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(), &[barrier], &[], &[]);
                }
            }
        }
        // The in-frame builds and refits in their OWN command buffer, submitted
        // ahead of the frame's dispatches: in one command buffer MoltenVK does
        // not order the acceleration-structure encoder's writes before the
        // compute encoders' ray queries (the barrier above notwithstanding) —
        // the rays read a half-built TLAS. In the Orbis viewer every movers
        // TLAS build (the car count changed: most frames) drew a frame without
        // cars, a TLAS built every frame showed none at all, and a traversal
        // of a half-built hierarchy is a candidate for the GPU hangs
        // (kIOGPUCommandBufferCallbackErrorHang) (2026-10-02). Queue order
        // across command buffers holds. AQUEDUCT_TLAS_SAME_CB=1: the old way.
        if !retire.is_empty() && std::env::var_os("AQUEDUCT_TLAS_SAME_CB").is_none() {
            // SAFETY: `cb` is valid and recording; `ql()` serializes queue submission.
            unsafe {
                dev.end_command_buffer(cb)?;
                let cbs = [cb];
                { let _q = self.ql(); dev.queue_submit(self._queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null()) }?;
            }
            split_cbs.push(cb);
            // SAFETY: `self.cmd_pool` is guarded by `self.submit_lock`.
            cb = unsafe { dev.allocate_command_buffers(&alloc)? }[0];
            // SAFETY: `cb` is a freshly allocated command buffer.
            unsafe { dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?; }
        }
        // The stamp after the refits: their GPU time is their own bucket, not the first dispatch's.
        // SAFETY: `cb` is recording and `q0 + 2` is within this slot's timestamp query range.
        if timing { unsafe { dev.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.query_pool, q0 + 2); } }
        let mut images = self.images.lock().unwrap();
        let buffers = self.buffers.lock().unwrap();
        // Staged writes: through this slot's staging buffer (the frame two back
        // is done with it), copied before any dispatch reads the targets.
        let staged = std::mem::take(&mut *self.staged.lock().unwrap());
        if !staged.is_empty() {
            let total: u64 = staged.iter().map(|w| w.2.len() as u64).sum();
            let mut st = self.staging.lock().unwrap();
            if st[slot].map_or(true, |sg| sg.cap < total) {
                // SAFETY: `settle(1)` finished the frame two back that used this slot's staging buffer.
                if let Some(sg) = st[slot].take() { unsafe { dev.unmap_memory(sg.memory); dev.destroy_buffer(sg.buffer, None); dev.free_memory(sg.memory, None); } }
                let cap = total.max(1 << 20).next_power_of_two();
                let info = vk::BufferCreateInfo::default().size(cap).usage(vk::BufferUsageFlags::TRANSFER_SRC).sharing_mode(vk::SharingMode::EXCLUSIVE);
                // SAFETY: `dev` is live and `info` describes a host-visible staging buffer of size `cap`.
                let buffer = unsafe { dev.create_buffer(&info, None) }?;
                // SAFETY: `buffer` was just created on `dev`.
                let req = unsafe { dev.get_buffer_memory_requirements(buffer) };
                let mt = self.mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT).ok_or(vk::Result::ERROR_OUT_OF_HOST_MEMORY)?;
                // SAFETY: `mt` is a valid host-visible coherent memory type for `buffer`.
                let memory = unsafe { dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None) }?;
                // SAFETY: `buffer` and `memory` match in size and memory type.
                unsafe { dev.bind_buffer_memory(buffer, memory, 0)?; }
                // SAFETY: `memory` is host-visible and spans `req.size` bytes.
                let mapped = unsafe { dev.map_memory(memory, 0, req.size, vk::MemoryMapFlags::empty()) }? as *mut u8;
                st[slot] = Some(Staging { buffer, memory, mapped, cap });
            }
            let Staging { buffer: sbuf, mapped: smap, .. } = st[slot].unwrap();
            let mut at = 0u64;
            for (id, off, data) in &staged {
                let Some(b) = buffers.get(id) else { continue };
                if smap.is_null() { continue; }
                // SAFETY: `smap` spans `cap >= total` bytes, `at + data.len() <= total`, and `cb` is recording.
                unsafe {
                    std::ptr::copy_nonoverlapping(data.as_ptr(), smap.add(at as usize), data.len());
                    dev.cmd_copy_buffer(cb, sbuf, b.buffer, &[vk::BufferCopy { src_offset: at, dst_offset: *off, size: data.len() as u64 }]);
                }
                at += data.len() as u64;
            }
            let barrier = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE);
            // SAFETY: `cb` is recording and `barrier` lives on stack.
            unsafe { dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(), &[barrier], &[], &[]); }
        }
        let mut pipelines = self.pipelines.lock().unwrap();
        let compute_pipelines = self.compute_pipelines.lock().unwrap();
        // Per-dispatch descriptor sets: size the pool to THIS
        // frame's dispatch count (a multi-step compute frame can
        // record thousands of dispatches; the old fixed 64-set
        // pool silently skipped every dispatch past it). The
        // previous submission has completed by the time we are
        // re-entered, so recreating the pool is safe.
        let n_dispatch = {
            let mut dec = FrameDecoder::new(frame_buf);
            let mut n = 0u32;
            while let Ok(Some((op, _))) = dec.next() {
                if matches!(op, FrameOp::Dispatch) {
                    n += 1;
                }
            }
            n.max(64)
        };
        let desc_pool = {
            let mut pools = self.desc_pool.lock().unwrap();
            let pool = &mut pools[slot];
            if n_dispatch > pool.1 && pool.0 != vk::DescriptorPool::null() {
                // SAFETY: `settle(1)` finished the frame two back that used `pool.0`.
                unsafe { dev.destroy_descriptor_pool(pool.0, None) };
                // Storage buffers for every binding; plus acceleration-structure
                // descriptors (one per dispatch is plenty for the mesh path) when
                // the device supports ray-query.
                let mut pool_sizes = vec![vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(n_dispatch.saturating_mul(8))];
                if self.ray_query {
                    pool_sizes.push(vk::DescriptorPoolSize::default()
                        .ty(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
                        .descriptor_count(n_dispatch));
                }
                let dp_info = vk::DescriptorPoolCreateInfo::default()
                    .max_sets(n_dispatch)
                    .pool_sizes(&pool_sizes);
                // SAFETY: `dev` is live and `dp_info` borrows live `pool_sizes`.
                pool.0 = unsafe { dev.create_descriptor_pool(&dp_info, None) }
                    .unwrap_or(vk::DescriptorPool::null());
                pool.1 = n_dispatch;
            }
            if pool.0 != vk::DescriptorPool::null() {
                // SAFETY: `pool.0` is no longer in use after `settle(1)`.
                unsafe {
                    let _ = dev.reset_descriptor_pool(
                        pool.0, vk::DescriptorPoolResetFlags::empty());
                }
            }
            pool.0
        };
        // Compute state for this frame stream.
        let mut cur_compute: Option<u32> = None;
        let mut push_bytes: Vec<u8> = Vec::new();
        // In-stream storage-buffer bindings (FrameOp::BindDescriptors,
        // dtype 7): binding -> buffer id. Persist across dispatches
        // within the frame, Vulkan-style, until rebound. The legacy
        // out-of-band bind_compute_buffer stash is merged in at each
        // Dispatch (it cannot express per-dispatch sets: a HashMap
        // staged before submit collapses multi-pass frames).
        let mut stream_binds: std::collections::BTreeMap<u32, u32> =
            std::collections::BTreeMap::new();
        // Acceleration-structure bindings persist across dispatches in the frame,
        // mirroring stream_binds (the inline-ray_query TLAS for the mesh path).
        let mut stream_accel_binds: std::collections::BTreeMap<u32, u32> =
            std::collections::BTreeMap::new();

        // Open render pass + the transient objects to destroy post-submit.
        struct Active { rp: vk::RenderPass, fb: vk::Framebuffer,
                        view: vk::ImageView, w: u32, h: u32, format: vk::Format }
        let mut active: Option<Active> = None;
        let mut trash: Vec<(vk::RenderPass, vk::Framebuffer, vk::ImageView)> = Vec::new();
        let mut bound_pipeline: Option<u32> = None;
        // Close the open render pass (if any) and queue its objects.
        macro_rules! end_rp { () => {
            if let Some(a) = active.take() {
                // SAFETY: `cb` is recording inside an active render pass opened in `BeginRenderPass`.
                unsafe { dev.cmd_end_render_pass(cb); }
                trash.push((a.rp, a.fb, a.view));
            }
        }}

        let mut dec = FrameDecoder::new(frame_buf);
        while let Ok(Some((op, body))) = dec.next() {
            match op {
                FrameOp::BeginRenderPass => {
                    if body.len() < 8 { continue; }
                    end_rp!();
                    let img_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    let flags = if body.len() >= 12 {
                        u32::from_le_bytes(body[8..12].try_into().unwrap())
                    } else { 0 };
                    const NO_CLEAR: u32 = 0x1;
                    let no_clear = flags & NO_CLEAR != 0;
                    let rgba = [body[4], body[5], body[6], body[7]];
                    let Some(img) = images.get_mut(&img_id) else { continue; };
                    let (w, h, format) = (img.width, img.height, img.format);
                    let Some(handle) = self.ensure_image(img) else { continue; };
                    // SAFETY: `cb` is recording; `handle`, `view`, `rp`, and `fb` are valid and retained in `trash` until fence completion.
                    unsafe {
                        let view = dev.create_image_view(&vk::ImageViewCreateInfo::default()
                            .image(handle).view_type(vk::ImageViewType::TYPE_2D).format(format)
                            .subresource_range(vk::ImageSubresourceRange::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .level_count(1).layer_count(1)), None)?;
                        // loadOp CLEAR (initial UNDEFINED) or LOAD-preserve
                        // (initial TRANSFER_SRC, the prior frame's final).
                        let (load_op, initial) = if no_clear {
                            (vk::AttachmentLoadOp::LOAD, vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        } else {
                            (vk::AttachmentLoadOp::CLEAR, vk::ImageLayout::UNDEFINED)
                        };
                        let attach = [vk::AttachmentDescription::default()
                            .format(format).samples(vk::SampleCountFlags::TYPE_1)
                            .load_op(load_op).store_op(vk::AttachmentStoreOp::STORE)
                            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                            .initial_layout(initial)
                            .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
                        let color_ref = [vk::AttachmentReference::default()
                            .attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
                        let subpass = [vk::SubpassDescription::default()
                            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                            .color_attachments(&color_ref)];
                        let rp = dev.create_render_pass(&vk::RenderPassCreateInfo::default()
                            .attachments(&attach).subpasses(&subpass), None)?;
                        let views = [view];
                        let fb = dev.create_framebuffer(&vk::FramebufferCreateInfo::default()
                            .render_pass(rp).attachments(&views)
                            .width(w).height(h).layers(1), None)?;
                        let clear = [vk::ClearValue { color: vk::ClearColorValue {
                            float32: [rgba[0] as f32 / 255.0, rgba[1] as f32 / 255.0,
                                      rgba[2] as f32 / 255.0, rgba[3] as f32 / 255.0] }}];
                        dev.cmd_begin_render_pass(cb, &vk::RenderPassBeginInfo::default()
                            .render_pass(rp).framebuffer(fb)
                            .render_area(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 },
                                extent: vk::Extent2D { width: w, height: h } })
                            .clear_values(&clear), vk::SubpassContents::INLINE);
                        active = Some(Active { rp, fb, view, w, h, format });
                    }
                }
                FrameOp::BindPipeline => {
                    if body.len() >= 4 {
                        let pid = u32::from_le_bytes(
                            body[0..4].try_into().unwrap());
                        if compute_pipelines.contains_key(&pid) {
                            cur_compute = Some(pid);
                            continue;
                        }
                    }
                    if body.len() < 4 { continue; }
                    let pid = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    bound_pipeline = Some(pid);
                    let Some(a) = active.as_ref() else { continue; };
                    let (aw, ah, afmt) = (a.w, a.h, a.format);
                    let Some(p) = pipelines.get_mut(&pid) else { continue; };
                    // Lazily materialise the VkPipeline for this render
                    // target's format (rebuild if the format changed).
                    let need = p.materialized.as_ref().map(|m| m.format != afmt).unwrap_or(true);
                    if need {
                        if let Some(old) = p.materialized.take() {
                            // SAFETY: `ql()` serializes queue access while draining `dev` before destroying `old`.
                            unsafe { { let _q = self.ql(); let _ = dev.device_wait_idle(); }
                                     self.destroy_pipeline_vk(old); }
                        }
                        match self.materialize_pipeline(&p.vs_spirv, &p.fs_spirv, afmt) {
                            Ok(vk) => p.materialized = Some(vk),
                            Err(e) => { log::warn!("MoltenVk materialize pipeline: {e:?}"); }
                        }
                    }
                    if let Some(m) = p.materialized.as_ref() {
                        // SAFETY: `cb` is recording inside an active render pass and `m.pipeline` is compatible with `afmt`.
                        unsafe {
                            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, m.pipeline);
                            dev.cmd_set_viewport(cb, 0, &[vk::Viewport {
                                x: 0.0, y: 0.0, width: aw as f32, height: ah as f32,
                                min_depth: 0.0, max_depth: 1.0 }]);
                            dev.cmd_set_scissor(cb, 0, &[vk::Rect2D {
                                offset: vk::Offset2D { x: 0, y: 0 },
                                extent: vk::Extent2D { width: aw, height: ah } }]);
                        }
                    }
                }
                FrameOp::Draw => {
                    if body.len() < 16 || active.is_none() { continue; }
                    let bound_ok = bound_pipeline
                        .map(|p| pipelines.contains_key(&p)).unwrap_or(false);
                    if !bound_ok { continue; }
                    let vcount = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    let icount = u32::from_le_bytes(body[4..8].try_into().unwrap()).max(1);
                    let fvert  = u32::from_le_bytes(body[8..12].try_into().unwrap());
                    let finst  = u32::from_le_bytes(body[12..16].try_into().unwrap());
                    // SAFETY: `cb` is recording inside an active render pass with a bound graphics pipeline.
                    unsafe { dev.cmd_draw(cb, vcount, icount, fvert, finst); }
                }
                FrameOp::EndRenderPass => { end_rp!(); }
                FrameOp::PushConstants => {
                    // 4-byte header (stage/offset/reserved) + payload.
                    if body.len() >= 4 {
                        push_bytes.clear();
                        push_bytes.extend_from_slice(&body[4..]);
                    }
                }
                FrameOp::BindDescriptors => {
                    // Storage-buffer descriptor writes carried in
                    // the frame stream (the multi-dispatch path:
                    // each pass binds before its Dispatch). Body:
                    // { set u32, count u32 } + count x 36-byte
                    // writes { binding, dtype, buffer, image,
                    // sampler, offset u64, range u64 }.
                    if body.len() < 8 { continue; }
                    let count = u32::from_le_bytes(
                        body[4..8].try_into().unwrap()) as usize;
                    for w in 0..count {
                        let off = 8 + w * 36;
                        if off + 36 > body.len() { break; }
                        let at = |o: usize| u32::from_le_bytes(
                            body[off + o..off + o + 4].try_into().unwrap());
                        let binding = at(0);
                        let dtype = at(4);
                        let buffer_id = at(8);
                        // 7 = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER.
                        if dtype == 7 && buffer_id != 0 {
                            stream_binds.insert(binding, buffer_id);
                        }
                    }
                }
                FrameOp::Dispatch => {
                    end_rp!();
                    if body.len() < 12 { continue; }
                    let gx = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    let gy = u32::from_le_bytes(body[4..8].try_into().unwrap());
                    let gz = u32::from_le_bytes(body[8..12].try_into().unwrap());
                    let Some(pid) = cur_compute else { continue; };
                    let Some(cp) = compute_pipelines.get(&pid) else { continue; };
                    if desc_pool == vk::DescriptorPool::null() { continue; }
                    // Merge the legacy out-of-band stash, then build
                    // the descriptor set from the stream bindings.
                    {
                        let mut m = self.compute_binds.lock().unwrap();
                        for (b, id) in m.drain() {
                            stream_binds.insert(b, id);
                        }
                    }
                    let binds: Vec<(u32, u32)> = stream_binds
                        .iter()
                        .map(|(b, id)| (*b, *id))
                        .filter(|(b, _)| *b < cp.ssbo_count)
                        .collect();
                    let set_layouts = [cp.dset_layout];
                    // SAFETY: `desc_pool` was sized for `n_dispatch` sets on this slot and `cp.dset_layout` is live.
                    let dset = match unsafe { dev.allocate_descriptor_sets(
                        &vk::DescriptorSetAllocateInfo::default()
                            .descriptor_pool(desc_pool)
                            .set_layouts(&set_layouts)) }
                    {
                        Ok(d) => d[0],
                        Err(e) => {
                            log::warn!("MoltenVk Dispatch: dset alloc {e:?}");
                            continue;
                        }
                    };
                    // Resolve (binding, VkBuffer) pairs first so the
                    // info/write arrays stay aligned even when a
                    // binding references an unknown buffer.
                    let resolved: Vec<(u32, vk::Buffer, u64)> = binds
                        .iter()
                        .filter_map(|(binding, buf_id)| {
                            buffers.get(buf_id).map(|b|
                                (*binding, b.bound(), b.size))
                        })
                        .collect();
                    let infos: Vec<vk::DescriptorBufferInfo> = resolved
                        .iter()
                        .map(|(_, buf, size)|
                            vk::DescriptorBufferInfo::default()
                                .buffer(*buf).offset(0).range(*size))
                        .collect();
                    let writes: Vec<vk::WriteDescriptorSet> = resolved
                        .iter()
                        .zip(infos.iter())
                        .map(|((binding, _, _), info)|
                            vk::WriteDescriptorSet::default()
                                .dst_set(dset)
                                .dst_binding(*binding)
                                .descriptor_type(
                                    vk::DescriptorType::STORAGE_BUFFER)
                                .buffer_info(std::slice::from_ref(info)))
                        .collect();
                    // SAFETY: `writes` borrow live `infos` and target freshly allocated `dset`.
                    unsafe {
                        dev.update_descriptor_sets(&writes, &[]);
                    }
                    // Acceleration-structure descriptors (inline ray_query). The
                    // accel-bind stash is merged + drained like the buffer binds;
                    // each is written with a chained
                    // VkWriteDescriptorSetAccelerationStructureKHR. N is tiny
                    // (one TLAS per kernel), so one update per binding is fine and
                    // sidesteps push_next aliasing across a write batch.
                    {
                        {
                            let mut am = self.compute_accel_binds.lock().unwrap();
                            for (b, id) in am.drain() { stream_accel_binds.insert(b, id); }
                        }
                        let accels = self.accels.lock().unwrap();
                        for (binding, accel_id) in stream_accel_binds.iter() {
                            if *binding >= cp.ssbo_count
                                || !cp.as_bindings.contains(binding) { continue; }
                            if let Some(acc) = accels.get(accel_id) {
                                let as_handles = [acc.tlas];
                                let mut was =
                                    vk::WriteDescriptorSetAccelerationStructureKHR::default()
                                        .acceleration_structures(&as_handles);
                                let mut w = vk::WriteDescriptorSet::default()
                                    .dst_set(dset)
                                    .dst_binding(*binding)
                                    .descriptor_type(
                                        vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
                                    .push_next(&mut was);
                                w.descriptor_count = 1;
                                // SAFETY: `w` chains live stack `was` and targets `dset` with valid `acc.tlas`.
                                unsafe { dev.update_descriptor_sets(&[w], &[]); }
                            }
                        }
                    }
                    // Kernel capture: the inputs as this dispatch sees them.
                    if let Some(c) = cap_cfg.filter(|c| c.pipeline & 0x0FFF_FFFF == pid & 0x0FFF_FFFF && cap.is_none()) {   // the local id (ResourceId's low 28 bits)
                        let mut rec = CapRec { pipeline: pid, frame: seq, push: push_bytes[..push_bytes.len().min(cp.push_size as usize)].to_vec(),
                                               groups: [gx, gy, gz], bufs: Vec::new(), tlas: Vec::new(), temps: Vec::new() };
                        let to_xfer = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ);
                        // SAFETY: `cb` is recording and `to_xfer` lives on stack.
                        unsafe { dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[to_xfer], &[], &[]); }
                        for (binding, buf_id) in &binds {
                            let Some(b) = buffers.get(buf_id) else { continue };
                            if b.size > 512 << 20 { rec.bufs.push((*binding, b.size, std::ptr::null_mut(), std::ptr::null_mut(), b.write_ptr())); continue; }
                            // SAFETY: `self.device` is live; capture temp buffers are freed post-wait in `record_and_submit`.
                            let mk = || unsafe { self.make_as_buffer(b.size, vk::BufferUsageFlags::TRANSFER_DST, true) };
                            match (mk(), mk()) {
                                (Ok((pre, pm, pp)), Ok((post, qm, qp))) => {
                                    // SAFETY: `cb` is recording and `pre` was sized to `b.size`.
                                    unsafe { dev.cmd_copy_buffer(cb, b.bound(), pre, &[vk::BufferCopy { src_offset: 0, dst_offset: 0, size: b.size }]); }
                                    rec.temps.push((pre, pm)); rec.temps.push((post, qm));
                                    rec.bufs.push((*binding, b.size, pp, qp, std::ptr::null_mut()));
                                }
                                _ => eprintln!("aqueduct: kernel capture: no memory for binding {binding} ({} MB)", b.size >> 20),
                            }
                        }
                        let back = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_READ).dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE);
                        // SAFETY: `cb` is recording and `back` lives on stack.
                        unsafe { dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(), &[back], &[], &[]); }
                        let accels = self.accels.lock().unwrap();
                        for (binding, accel_id) in stream_accel_binds.iter() {
                            if !cp.as_bindings.contains(binding) { continue; }
                            if let Some(acc) = accels.get(accel_id) {
                                rec.tlas.push((*binding, acc.inst_shadow.clone(), format!("accel {accel_id:#x} async_pending {} next_inline_build {} next_inline_refit {}",
                                    acc.tlas_pending.is_some(), acc.inline_build, acc.inline_refit)));
                            }
                        }
                        let _ = c;
                        cap = Some(rec);
                    }
                    // SAFETY: `cb` is recording outside any render pass; `cp.pipeline`, `cp.layout`, `dset`,
                    // and optional `self.query_pool` timestamp slot are valid.
                    unsafe {
                        dev.cmd_bind_pipeline(cb,
                            vk::PipelineBindPoint::COMPUTE, cp.pipeline);
                        dev.cmd_bind_descriptor_sets(cb,
                            vk::PipelineBindPoint::COMPUTE, cp.layout,
                            0, &[dset], &[]);
                        if cp.push_size > 0 && !push_bytes.is_empty() {
                            let n = push_bytes.len()
                                .min(cp.push_size as usize);
                            dev.cmd_push_constants(cb, cp.layout,
                                vk::ShaderStageFlags::COMPUTE, 0,
                                &push_bytes[..n]);
                        }
                        dev.cmd_dispatch(cb, gx, gy, gz);
                        // Per-dispatch GPU time: a stamp after each dispatch.
                        if timing && n_stamped < DISPATCH_STAMPS {
                            dev.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                                self.query_pool, q0 + 3 + n_stamped);
                            n_stamped += 1;
                            // Native kernels (discrete binding): MoltenVK keeps
                            // consecutive dispatches in one Metal compute
                            // encoder and lands every deferred timestamp at its
                            // end — the whole frame's compute read as one pass.
                            // An aligned 16-byte copy ends the encoder after each
                            // dispatch: MoltenVK copies aligned buffers with a
                            // blit encoder (a fill runs as a compute kernel in
                            // the same encoder, so it does not).
                            if let Some(tb) = self.timing_break_buffer() {
                                dev.cmd_copy_buffer(cb, tb, tb, &[vk::BufferCopy { src_offset: 0, dst_offset: 32, size: 16 }]);
                            }
                        }
                        // Make the writes visible to any chained compute
                        // dispatch in the same frame (multi-kernel
                        // pipelines: G-buffer pass -> resolve pass).
                        // Host visibility is ONE barrier at the end of the
                        // frame: MoltenVK answers every barrier with a
                        // HOST destination by walking every resource on
                        // the device (MVKDevice::applyMemoryBarrier) — with
                        // thousands of BLAS buffers, ~40 per-dispatch host
                        // barriers were 80 % of vkQueueSubmit (1.6–2.1 ms).
                        let barrier = vk::MemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                            .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE);
                        dev.cmd_pipeline_barrier(cb,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::DependencyFlags::empty(),
                            &[barrier], &[], &[]);
                    }
                    // Kernel capture: this dispatch's outputs.
                    if let Some(rec) = cap.as_ref().filter(|r| r.frame == seq && r.pipeline == pid && !r.temps.is_empty()) {
                        let to_xfer = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ);
                        // SAFETY: `cb` is recording and `to_xfer` lives on stack.
                        unsafe { dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::COMPUTE_SHADER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[to_xfer], &[], &[]); }
                        let mut k = 0;
                        for (binding, buf_id) in &binds {
                            let Some(b) = buffers.get(buf_id) else { continue };
                            if b.size > 512 << 20 { continue; }
                            let _ = binding;
                            if let Some(&(post, _)) = rec.temps.get(2 * k + 1) {
                                // SAFETY: `cb` is recording and `post` was sized to `b.size`.
                                unsafe { dev.cmd_copy_buffer(cb, b.bound(), post, &[vk::BufferCopy { src_offset: 0, dst_offset: 0, size: b.size }]); }
                            }
                            k += 1;
                        }
                        let back = vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_READ).dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE);
                        // SAFETY: `cb` is recording and `back` lives on stack.
                        unsafe { dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(), &[back], &[], &[]); }
                    }
                }
                FrameOp::CopyImgToBuf => {
                    end_rp!(); // image left in TRANSFER_SRC by the render pass
                    if body.len() < 16 + 56 { continue; }
                    let src_id = u32::from_le_bytes(body[0..4].try_into().unwrap());
                    let dst_id = u32::from_le_bytes(body[4..8].try_into().unwrap());
                    let region_count = u32::from_le_bytes(body[12..16].try_into().unwrap());
                    if region_count == 0 { continue; }
                    let Some(img) = images.get_mut(&src_id) else { continue; };
                    let Some(handle) = self.ensure_image(img) else { continue; };
                    let Some(buf) = buffers.get(&dst_id) else { continue; };
                    // Sync barrier: make the copy wait on the render pass's
                    // colour writes (image is already TRANSFER_SRC).
                    self.transition(cb, handle,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
                    let r = &body[16..16 + 56];
                    let buf_offset = u64::from_le_bytes(r[0..8].try_into().unwrap());
                    let row_length = u32::from_le_bytes(r[8..12].try_into().unwrap());
                    let img_h = u32::from_le_bytes(r[12..16].try_into().unwrap());
                    let ox = i32::from_le_bytes(r[32..36].try_into().unwrap());
                    let oy = i32::from_le_bytes(r[36..40].try_into().unwrap());
                    let ew = u32::from_le_bytes(r[44..48].try_into().unwrap());
                    let eh = u32::from_le_bytes(r[48..52].try_into().unwrap());
                    let copy = vk::BufferImageCopy::default()
                        .buffer_offset(buf_offset).buffer_row_length(row_length)
                        .buffer_image_height(img_h)
                        .image_subresource(vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .mip_level(0).base_array_layer(0).layer_count(1))
                        .image_offset(vk::Offset3D { x: ox, y: oy, z: 0 })
                        .image_extent(vk::Extent3D { width: ew, height: eh, depth: 1 });
                    // SAFETY: `cb` is recording outside a render pass and `handle` / `buf.buffer` are valid.
                    unsafe {
                        dev.cmd_copy_image_to_buffer(cb, handle,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf.buffer, &[copy]);
                    }
                }
                FrameOp::HostSplit => {
                    let hs = self.host_split.lock().unwrap();
                    let Some(f) = hs.as_ref() else { continue; };
                    let id = if body.len() >= 4 { u32::from_le_bytes(body[0..4].try_into().unwrap()) } else { 0 };
                    end_rp!();
                    // Submit what is recorded (no fence, no semaphores: the
                    // frame's fence and the present ride on the last part),
                    // run the host's work, continue in a new command buffer.
                    // SAFETY: `cb` is recording and `barrier` lives on stack.
                    unsafe {
                        let barrier = vk::MemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE)
                            .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::HOST_READ);
                        dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS,
                            vk::DependencyFlags::empty(), &[barrier], &[], &[]);
                        dev.end_command_buffer(cb)?;
                    }
                    let cbs = [cb];
                    // The sync point: this part signals v − 1 (and waits for the
                    // previous split's host work), the host's work waits for v − 1
                    // and signals v, the frame's next part waits for v.
                    let sync = match self.split_sync {
                        Some((sem, ev)) => {
                            let v = self.split_val.fetch_add(2, Ordering::Relaxed) + 2;
                            let (ws, wv): (Vec<vk::Semaphore>, Vec<u64>) = split_wait.map_or((vec![], vec![]), |w| (vec![sem], vec![w]));
                            let wst = vec![vk::PipelineStageFlags::ALL_COMMANDS; ws.len()];
                            let (ss, sv) = ([sem], [v - 1]);
                            let mut tsi = vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&wv).signal_semaphore_values(&sv);
                            let si = vk::SubmitInfo::default().command_buffers(&cbs).wait_semaphores(&ws).wait_dst_stage_mask(&wst)
                                .signal_semaphores(&ss).push_next(&mut tsi);
                            // SAFETY: `ql()` serializes queue submission; `si` borrows live stack slices.
                            { let _q = self.ql(); unsafe { dev.queue_submit(self._queue, &[si], vk::Fence::null()) } }?;
                            Some((sem, HostSync { event: ev, wait: v - 1, signal: v }))
                        }
                        None => {
                            static ONCE: std::sync::Once = std::sync::Once::new();
                            ONCE.call_once(|| log::warn!("MoltenVk host split: NO SYNC (no VK_EXT_metal_objects shared event or timeline semaphores) — the host's Metal work and the frame's are unordered"));
                            // SAFETY: `ql()` serializes queue submission; `cbs` holds the closed command buffer.
                            { let _q = self.ql(); unsafe { dev.queue_submit(self._queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null()) } }?;
                            None
                        }
                    };
                    split_cbs.push(cb);
                    let signalled = f(id, sync.map_or(HostSync::default(), |s| s.1));
                    if let Some((sem, hs)) = sync {
                        if !signalled {
                            // Nothing encoded: signal v on the queue after this part.
                            let (ss, sv) = ([sem], [hs.signal]);
                            let mut tsi = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&sv);
                            let si = vk::SubmitInfo::default().signal_semaphores(&ss).push_next(&mut tsi);
                            // SAFETY: `ql()` serializes queue submission; `si` borrows live stack slices.
                            { let _q = self.ql(); unsafe { dev.queue_submit(self._queue, &[si], vk::Fence::null()) } }?;
                        }
                        split_wait = Some(hs.signal);
                    }
                    // SAFETY: `self.cmd_pool` is guarded by `self.submit_lock`.
                    cb = unsafe { dev.allocate_command_buffers(&alloc)? }[0];
                    // SAFETY: `cb` is a freshly allocated command buffer.
                    unsafe {
                        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
                    }
                }
                _ => { /* other ops: not yet modelled on tier-3 */ }
            }
        }
        end_rp!();
        // Window present: the output buffer → the acquired swapchain image.
        let t_pres = std::time::Instant::now();
        if self.swap.lock().unwrap().as_ref().map_or(false, |sw| sw.pre.is_some()) { self.poll_timings(); }
        // With a generated frame: hand both images to the present thread;
        // otherwise (or as its fallback) present on this thread — after the
        // present thread has finished, so the two never interleave.
        let fg_job = self.fg_record_staged(cb, &buffers);
        // Frame generation off with the thread still running (it failed or was
        // switched off): stop it, presenting its parked drawables, before the
        // inline path acquires.
        let present = if fg_job.is_some() { None } else {
            if self.fgp.lock().unwrap().shared.is_some() { self.fg_stop(true); }
            self.record_present(cb, &buffers)
        };
        let ms_present_rec = t_pres.elapsed().as_secs_f64() * 1e3;
        drop(pipelines); drop(buffers); drop(images);

        // Everything the frame wrote, visible to host readback after the
        // fence (HOST_COHERENT memory): one barrier for the whole frame.
        // SAFETY: `cb` is recording and `barrier` lives on stack.
        unsafe {
            let barrier = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(), &[barrier], &[], &[]);
        }
        if timing {
            // SAFETY: `cb` is recording and `q0 + 1` is within this slot's query range.
            unsafe {
                dev.cmd_write_timestamp(
                    cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.query_pool, q0 + 1);
            }
        }
        // SAFETY: `cb` is recording and ready to close.
        unsafe { dev.end_command_buffer(cb)?; }
        let ms_record = t_rec.elapsed().as_secs_f64() * 1e3 - ms_present_rec;
        let t_sub = std::time::Instant::now();
        // SAFETY: `dev` is live; `fence` is freed in `finish`.
        let fence = unsafe { dev.create_fence(&vk::FenceCreateInfo::default(), None)? };
        let cbs = [cb];
        let (wait_s, signal_s): (Vec<vk::Semaphore>, Vec<vk::Semaphore>) = match present.as_ref() {
            Some(v) => (v.iter().map(|p| p.2).collect(), v.iter().map(|p| p.3).collect()),
            None => (vec![], vec![]),
        };

        let mut wait_s = wait_s;
        let mut wait_stage = vec![vk::PipelineStageFlags::TRANSFER; wait_s.len()];
        // The last host split's work before this part (HostSync); binary
        // semaphores' values in the timeline info are ignored.
        let mut wait_vals = vec![0u64; wait_s.len()];
        if let (Some(w), Some((sem, _))) = (split_wait, self.split_sync) {
            wait_s.push(sem); wait_stage.push(vk::PipelineStageFlags::ALL_COMMANDS); wait_vals.push(w);
        }
        let mut tsi = vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&wait_vals);
        let mut submit = vk::SubmitInfo::default().command_buffers(&cbs)
            .wait_semaphores(&wait_s).wait_dst_stage_mask(&wait_stage)
            .signal_semaphores(&signal_s);
        if split_wait.is_some() { submit = submit.push_next(&mut tsi); }
        // SAFETY: `ql()` serializes queue submission; `submit` borrows live stack slices.
        { let _q = self.ql(); unsafe { dev.queue_submit(self._queue, &[submit], fence)?; } }
        if let Some(rec) = cap.take() {
            // SAFETY: `ql()` serializes queue access while waiting for capture copies to complete.
            { let _q = self.ql(); unsafe { dev.queue_wait_idle(self._queue)?; } }
            if let Some(c) = kernel_capture() { Self::write_capture(c, &rec); }
            // SAFETY: `queue_wait_idle` completed above, so capture temp buffers are idle.
            for (b, m) in rec.temps { unsafe { dev.destroy_buffer(b, None); dev.free_memory(m, None); } }
        }
        let ms_submit = t_sub.elapsed().as_secs_f64() * 1e3;

        let t_qp = std::time::Instant::now();
        // Present right away: the present engine waits on the render-done
        // semaphore on the GPU, not the CPU. With a generated frame this is
        // only the fallback when the present thread is off or gone
        // (AQUEDUCT_PRESENT_THREAD=0): both images go out unpaced — the pacer
        // lives in the present thread.
        if let (Some(list), Some(sd)) = (present, self.swap_d.as_ref()) {
            for (idx, sc, _, done, gen) in list {
                let scs = [sc]; let idxs = [idx]; let waits = [done];
                let id = if gen { seq as u32 | 0x8000_0000 } else { seq as u32 & 0x7fff_ffff };
                if std::env::var_os("AQUEDUCT_PRESENT_LOG").is_some() {
                    eprintln!("present-call {id:#x} at {}", Self::host_time_ns());
                }
                let times = [vk::PresentTimeGOOGLE::default().present_id(id).desired_present_time(0)];
                let mut pt = vk::PresentTimesInfoGOOGLE::default().times(&times);
                let mut pi = vk::PresentInfoKHR::default().wait_semaphores(&waits).swapchains(&scs).image_indices(&idxs);
                if self.disp_timing.is_some() { pi = pi.push_next(&mut pt); }
                // SAFETY: `ql()` serializes queue access and `pi` borrows live stack slices.
                let r = { let _q = self.ql(); unsafe { sd.queue_present(self._queue, &pi) } };
                match r {
                    Ok(false) => {}
                    Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                        if let Some(sw) = self.swap.lock().unwrap().as_mut() { sw.stale = true; }
                    }
                    Err(e) => log::warn!("MoltenVk present: {e:?}"),
                }
            }
        }
        let ms_qpresent = t_qp.elapsed().as_secs_f64() * 1e3;
        // AQUEDUCT_FRAME_PROF: record / present record (acquire + blit) /
        // queue submit / queue present, averaged over 120 frames.
        if std::env::var_os("AQUEDUCT_FRAME_PROF").is_some() {
            static ACC: Mutex<([f64; 4], u32)> = Mutex::new(([0.0; 4], 0));
            let mut a = ACC.lock().unwrap();
            for (k, v) in [ms_record, ms_present_rec, ms_submit, ms_qpresent].into_iter().enumerate() { a.0[k] += v; }
            a.1 += 1;
            if a.1 == 120 {
                eprintln!("frame-prof: record {:.2} | present record (acquire+blit) {:.2} | queue submit {:.2} | queue present {:.2} ms | waits per frame: full {:.2} ms ({:.1} calls), ring/record {:.2} ms",
                    a.0[0] / 120.0, a.0[1] / 120.0, a.0[2] / 120.0, a.0[3] / 120.0,
                    SETTLE_FULL_NS.swap(0, Ordering::Relaxed) as f64 * 1e-6 / 120.0, SETTLE_FULL_N.swap(0, Ordering::Relaxed) as f64 / 120.0, SETTLE_RING_NS.swap(0, Ordering::Relaxed) as f64 * 1e-6 / 120.0);
                *a = ([0.0; 4], 0);
            }
        }
        let _ = &retire;
        // Ring buffers flip: the next frame binds and the CPU writes the other side.
        for b in self.buffers.lock().unwrap().values_mut() { if let Some(r) = b.ring.as_mut() { r.side ^= 1; r.dirty = true; } }
        let graveyard = std::mem::take(&mut *self.graveyard.lock().unwrap());
        let fg = fg_job.map(|mut j| { j.seq = seq; j });
        let p = Pending { fg, fence, cb, split_cbs, slot, seq, graveyard, trash, timing, n_stamped };
        if self.async_frames.load(Ordering::Relaxed) {
            self.pending.lock().unwrap().push_back(p);
            return Ok(());
        }
        self.finish(p)
    }

    /// Wait for every frame submitted in async mode (no-op when none), read
    /// their GPU timestamps and free their transient objects.
    pub fn wait_pending(&self) -> Result<(), vk::Result> { self.settle(0) }

    /// Finish the oldest frames in flight until at most `max_in_flight`
    /// remain: 1 before recording the next frame or writing a ring buffer
    /// (the frame two back is done, its slot and its ring side are free),
    /// 0 before a read or a write to a buffer the in-flight frame may use.
    pub fn settle(&self, max_in_flight: usize) -> Result<(), vk::Result> {
        // Frames in flight: 2 (CPU and GPU overlap: throughput) or 1 (the frame
        // after waits for this one: a base frame less latency, measured 85 →
        // 58 ms at 30 fps for 10 % of the rate). AQUEDUCT_FRAMES_IN_FLIGHT
        // wins over set_frames_in_flight.
        static ENV_CAP: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        let cap = ENV_CAP.get_or_init(|| std::env::var("AQUEDUCT_FRAMES_IN_FLIGHT").ok().and_then(|v| v.parse().ok()).map(|v: usize| v.clamp(1, 2)))
            .unwrap_or_else(|| FRAMES_IN_FLIGHT.load(Ordering::Relaxed).clamp(1, 2));
        let max_in_flight = max_in_flight.min(cap - 1);
        let t0 = std::time::Instant::now();
        let r = loop {
            let p = { let mut q = self.pending.lock().unwrap(); if q.len() <= max_in_flight { break Ok(()); } q.pop_front() };
            match p { Some(p) => if let Err(e) = self.finish(p) { break Err(e) }, None => break Ok(()) }
        };
        // AQUEDUCT_FRAME_PROF: the wall time spent waiting here, by kind (full waits are the serial points).
        if std::env::var_os("AQUEDUCT_FRAME_PROF").is_some() {
            let ns = t0.elapsed().as_nanos() as u64;
            if max_in_flight == 0 { SETTLE_FULL_NS.fetch_add(ns, Ordering::Relaxed); SETTLE_FULL_N.fetch_add(1, Ordering::Relaxed); } else { SETTLE_RING_NS.fetch_add(ns, Ordering::Relaxed); }
        }
        r
    }

    /// Destroy `g` once every frame now in flight has completed; at once when none is.
    fn defer(&self, g: Grave) {
        let mut q = self.pending.lock().unwrap();
        match q.back_mut() {
            Some(back) => back.graveyard.push(g),
            // SAFETY: no frame is in flight, so the deferred Vulkan object is unused.
            None => unsafe {
                match g {
                    Grave::Accel(h) => { if let Some(asd) = self.as_device.as_ref() { asd.destroy_acceleration_structure(h, None); } }
                    Grave::Buffers(v) => self.free_buffers(v),
                    Grave::Image(i, m) => { self.device.destroy_image(i, None); self.device.free_memory(m, None); }
                }
            },
        }
    }

    /// A scene's replaced TLAS (`old`, may be null) and its buffers retire
    /// with the newest frame in flight (a frame may still read them); with
    /// none in flight the buffers are spares at once.
    fn retire_bufs(&self, a: &mut MvkAccel, old: vk::AccelerationStructureKHR, bufs: TlasBufs) {
        let newest = self.pending.lock().unwrap().back().map(|p| p.seq);
        match newest {
            Some(seq) => a.tlas_retired.push((seq, old, bufs)),
            None => {
                // SAFETY: no frame is in flight, so `old` and excess spare buffers are unused.
                if old != vk::AccelerationStructureKHR::null() { if let Some(asd) = self.as_device.as_ref() { unsafe { asd.destroy_acceleration_structure(old, None); } } }
                a.tlas_spares.push(bufs);
                // SAFETY: `tlas_spares` buffers are unreferenced by any live TLAS or frame.
                while a.tlas_spares.len() > 2 { let s = a.tlas_spares.remove(0); unsafe { self.free_buffers(s.pairs().to_vec()); } }
            }
        }
    }

    /// Queue a write for the NEXT frame's command buffer: the bytes go to a
    /// staging buffer and a copy is recorded at the frame's start, so the
    /// write neither waits for the frame in flight nor races it — for the
    /// occasional patch of a buffer the device reads or writes (object
    /// tables on a LOD change, the cloud volume). Visible from that frame on.
    pub fn buffer_write_staged(&self, buffer_id: ResourceId, offset: u64, data: &[u8]) -> Result<(), String> {
        let size = self.buffers.lock().unwrap().get(&buffer_id.raw()).map(|b| b.size).ok_or_else(|| format!("buffer {buffer_id} not registered"))?;
        checked_buffer_range(offset, data.len() as u64, size)?;
        if !data.is_empty() { self.staged.lock().unwrap().push((buffer_id.raw(), offset, data.to_vec())); }
        Ok(())
    }

    /// Make `buffer_id` a per-frame ring buffer: a second backing buffer, so
    /// the CPU writes the side the next frame binds while the frame in
    /// flight reads the other, and `buffer_write` never waits for the GPU
    /// (only for the frame two back). For buffers the host rewrites every
    /// frame and the device only reads (params, light tiles, mover state);
    /// a sparse write reaches the other side at the next flip, when the
    /// write side is brought up to date from it first.
    pub fn buffer_ring(&self, buffer_id: ResourceId) -> Result<(), String> { self.buffer_ring_with(buffer_id, false) }

    /// A ring buffer the DEVICE writes each frame (adaptation statistics):
    /// the CPU reads the frame-two-back's side with `buffer_read_ring`
    /// without waiting for the frame in flight; no host-side sync.
    pub fn buffer_ring_device(&self, buffer_id: ResourceId) -> Result<(), String> { self.buffer_ring_with(buffer_id, true) }

    fn buffer_ring_with(&self, buffer_id: ResourceId, device_written: bool) -> Result<(), String> {
        self.settle(0).map_err(|e| format!("frame wait: {e:?}"))?;
        let mut buffers = self.buffers.lock().unwrap();
        let b = buffers.get_mut(&buffer_id.raw()).ok_or_else(|| format!("buffer {buffer_id} not registered"))?;
        if b.ring.is_some() { return Ok(()); }
        let info = vk::BufferCreateInfo::default().size(b.size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::STORAGE_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: `self.device` is live and `info` describes a mirror buffer of `b.size` bytes.
        let buffer = unsafe { self.device.create_buffer(&info, None) }.map_err(|e| format!("ring create: {e:?}"))?;
        // SAFETY: `buffer` was just created on `self.device`.
        let req = unsafe { self.device.get_buffer_memory_requirements(buffer) };
        let mt = self.mem_type(req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT).ok_or("ring: no host-visible memory")?;
        // SAFETY: `mt` is a valid host-visible coherent memory type for `buffer`.
        let memory = unsafe { self.device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None) }.map_err(|e| format!("ring alloc: {e:?}"))?;
        // SAFETY: `buffer` and `memory` match in size and type.
        unsafe { self.device.bind_buffer_memory(buffer, memory, 0).map_err(|e| format!("ring bind: {e:?}"))?; }
        // SAFETY: `memory` is host-visible and spans `req.size` bytes.
        let mapped = unsafe { self.device.map_memory(memory, 0, req.size, vk::MemoryMapFlags::empty()) }.map(|p| p as *mut u8).map_err(|e| format!("ring map: {e:?}"))?;
        // SAFETY: `b.mapped` and `mapped` are distinct allocations of at least `b.size` bytes (`settle(0)` finished GPU work).
        if !b.mapped.is_null() && b.size <= isize::MAX as u64 { unsafe { std::ptr::copy_nonoverlapping(b.mapped, mapped, b.size as usize); } }
        b.ring = Some(RingSide { buffer, memory, mapped, side: 0, dirty: false, device_written });
        Ok(())
    }

    /// Read a ring buffer's side the frame two back wrote (the side the
    /// next frame binds): waits for that frame only, never for the one in flight.
    pub fn buffer_read_ring(&self, buffer_id: ResourceId, offset: u64, size: u64) -> Result<Vec<u8>, String> {
        self.settle(1).map_err(|e| format!("frame wait: {e:?}"))?;
        let buffers = self.buffers.lock().unwrap();
        let b = buffers.get(&buffer_id.raw()).ok_or_else(|| format!("buffer {buffer_id} not registered"))?;
        if b.ring.is_none() { drop(buffers); return self.buffer_read_bytes(buffer_id, offset, size); }
        let off = checked_buffer_range(offset, size, b.size)?;
        let src = b.write_ptr();
        if src.is_null() { return Err("buffer memory not mapped".into()); }
        let mut out = vec![0u8; size as usize];
        // SAFETY: `settle(1)` completed writes to this ring side; `checked_buffer_range` verified bounds.
        unsafe { std::ptr::copy_nonoverlapping(src.add(off), out.as_mut_ptr(), size as usize); }
        Ok(out)
    }

    /// Async frames: `submit_frame` returns once the frame is submitted, and
    /// the next record / buffer read or write (or `wait_pending`) waits for
    /// it — the CPU prepares frame N+1 while the GPU runs frame N.
    pub fn set_async_frames(&self, on: bool) {
        if !on { let _ = self.wait_pending(); }
        self.async_frames.store(on, Ordering::Relaxed);
    }

    fn finish(&self, p: Pending) -> Result<(), vk::Result> {
        let dev = &self.device;
        // Bounded: a frame that does not complete within the wait budget
        // (default 10 s) returns TIMEOUT instead of freezing the caller; the
        // caller treats it as a lost device and recreates the backend. The
        // command buffer and fence are leaked on timeout (still in flight).
        let mut p = p;
        if let Some(j) = p.fg.as_mut() { if self.pacer == PacerKind::HostTimed { self.fg_direct(j, p.fence); } }
        // SAFETY: `p.fence` is a live fence submitted for this frame.
        let res = unsafe { dev.wait_for_fences(&[p.fence], true, Self::wait_timeout_ns(10_000)) };
        if res == Err(vk::Result::TIMEOUT) {
            log::error!("MoltenVk submit_frame: GPU stall — frame did not complete within the wait budget");
            self.stalled.store(true, Ordering::Relaxed);
            if let (Some(j), Some(sh)) = (p.fg.as_ref(), self.fgp.lock().unwrap().shared.clone()) { sh.q.lock().unwrap().used[j.slot] = false; sh.cv.notify_all(); }
            return Err(vk::Result::TIMEOUT);
        }
        // Frame interpolation: the frame is complete, so its staged images are
        // too — hand them to the present thread now. No semaphore links the two
        // threads' submissions: MoltenVK blocks the submitting thread until a
        // binary semaphore it waits on signals (54 ms, with the queue lock held
        // and the render thread queued behind it, 2026-10-02).
        // Mailbox: a job the thread has not taken yet is superseded — its slot
        // is freed now, so the render thread never waits for one.
        if let Some(mut j) = p.fg {
            j.t_ready = Self::host_time_ns();
            if let Some(sh) = self.fgp.lock().unwrap().shared.clone() {
                let mut q = sh.q.lock().unwrap();
                if q.last_ready > 0 && j.t_ready > q.last_ready {
                    let d = (j.t_ready - q.last_ready).clamp(8_000_000, 200_000_000);
                    q.period_ns = if q.period_ns == 0 { d } else { (q.period_ns * 7 + d) / 8 };
                }
                q.last_ready = j.t_ready;
                if q.period_ns > 0 { j.half_ns = q.period_ns / 2; }
                let old: Vec<FgJob> = q.jobs.drain(..).collect();
                for o in &old {
                    q.used[o.slot] = false;
                    if std::env::var_os("AQUEDUCT_PRESENT_LOG").is_some() { eprintln!("present-drop {:#x}", o.seq as u32 & 0x7fff_ffff); }
                }
                q.jobs.push_back(j);
                sh.cv.notify_all();
            }
        }
        // Read the two timestamps back (the fence guarantees completion)
        // and record the modeled-vs-measured ground-truth exec time.
        if p.timing && res.is_ok() {
            let mut ts = vec![0u64; 3 + p.n_stamped as usize];
            // SAFETY: `p.fence` signalled above and `ts` holds `3 + n_stamped` u64 entries matching the slot range.
            let got = unsafe {
                dev.get_query_pool_results(
                    self.query_pool, p.slot as u32 * (3 + DISPATCH_STAMPS), &mut ts, vk::QueryResultFlags::TYPE_64)
            };
            if got.is_ok() {
                let period = self.timestamp_period_ns as f64;
                let delta = ts[1].saturating_sub(ts[0]);
                let ns = (delta as f64 * period) as u64;
                // AQUEDUCT_FRAME_PROF: the GPU's idle gap between this frame's top
                // stamp and the previous frame's bottom stamp (same clock), averaged.
                if std::env::var_os("AQUEDUCT_FRAME_PROF").is_some() {
                    static GAP: Mutex<(u64, f64, f64, u32)> = Mutex::new((0, 0.0, 0.0, 0));   // last bottom, gap sum, span sum, n
                    let mut g = GAP.lock().unwrap();
                    if g.0 != 0 && ts[0] > g.0 { g.1 += (ts[0] - g.0) as f64 * period * 1e-6; g.2 += ns as f64 * 1e-6; g.3 += 1; }
                    g.0 = ts[1];
                    if g.3 == 120 { eprintln!("gpu-gap: idle between frames {:.2} ms, busy per frame {:.2} ms (120 frames)", g.1 / 120.0, g.2 / 120.0); g.1 = 0.0; g.2 = 0.0; g.3 = 0; }
                }
                self.last_gpu_ns.store(ns, Ordering::Relaxed);
                self.total_gpu_ns.fetch_add(ns, Ordering::Relaxed);
                self.last_refit_ns.store((ts[2].saturating_sub(ts[0]) as f64 * period) as u64, Ordering::Relaxed);
                let mut per = Vec::with_capacity(p.n_stamped as usize);
                let mut prev = ts[2];
                for k in 0..p.n_stamped as usize {
                    let t = ts[3 + k];
                    per.push((t.saturating_sub(prev) as f64 * period) as u64);
                    prev = t;
                }
                *self.last_dispatch_ns.lock().unwrap() = per;
            }
        }
        // SAFETY: `p.fence` signalled above, so transient render passes, framebuffers, views, fence, and cbs are idle.
        unsafe {
            for (rp, fb, view) in p.trash {
                dev.destroy_framebuffer(fb, None);
                dev.destroy_render_pass(rp, None);
                dev.destroy_image_view(view, None);
            }
            dev.destroy_fence(p.fence, None);
            dev.free_command_buffers(self.cmd_pool, &[p.cb]);
            if !p.split_cbs.is_empty() { dev.free_command_buffers(self.cmd_pool, &p.split_cbs); }
        }
        // TLASes a refit or swap replaced, retired with this frame or an older
        // one: destroyed now, their buffers the scene's spares (two kept).
        {
            let mut accels = self.accels.lock().unwrap();
            for a in accels.values_mut() {
                if a.tlas_retired.is_empty() { continue; }
                let mut keep = Vec::new();
                for (seq, old, bufs) in a.tlas_retired.drain(..) {
                    if seq > p.seq { keep.push((seq, old, bufs)); continue; }
                    // SAFETY: frame `seq <= p.seq` has completed, so `old` is no longer in flight.
                    if old != vk::AccelerationStructureKHR::null() { if let Some(asd) = self.as_device.as_ref() { unsafe { asd.destroy_acceleration_structure(old, None); } } }
                    a.tlas_spares.push(bufs);
                    // SAFETY: excess spare buffers are not referenced by any live TLAS or pending frame.
                    while a.tlas_spares.len() > 2 { let s = a.tlas_spares.remove(0); unsafe { self.free_buffers(s.pairs().to_vec()); } }
                }
                a.tlas_retired = keep;
                Self::compact_inst_log(a);
            }
        }
        // Objects deferred while this frame (or an older one) was in flight.
        for g in p.graveyard {
            // SAFETY: this frame and all older frames have completed, so `g` is unreferenced.
            unsafe {
                match g {
                    Grave::Accel(h) => { if let Some(asd) = self.as_device.as_ref() { asd.destroy_acceleration_structure(h, None); } }
                    Grave::Buffers(v) => self.free_buffers(v),
                    Grave::Image(i, m) => { dev.destroy_image(i, None); dev.free_memory(m, None); }
                }
            }
        }
        res
    }

    /// Pipeline barrier transitioning `image` between layouts with
    /// conservative all-commands scope (correctness over tightness for
    /// the slice).
    fn transition(&self, cb: vk::CommandBuffer, image: vk::Image,
                  old: vk::ImageLayout, new: vk::ImageLayout) {
        let barrier = vk::ImageMemoryBarrier::default()
            .old_layout(old).new_layout(new)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1).layer_count(1))
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
        // SAFETY: `cb` is recording outside a render pass and `image` is a live `VkImage`.
        unsafe {
            self.device.cmd_pipeline_barrier(cb,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(), &[], &[], &[barrier]);
        }
    }

    /// Tier-3 level-2a bring-up: clear + draw `vertex_count` vertices
    /// (procedural — no vertex buffers; the VS derives positions from
    /// `gl_VertexIndex`) into `image_id` through a **real Vulkan
    /// graphics pipeline** on Metal, then copy the rendered image into
    /// `dst_buffer_id`. Synchronous (one command buffer + fence).
    ///
    /// Proves the full graphics path — SPIR-V shader modules
    /// (MoltenVK compiles SPIR-V→Metal internally), render pass +
    /// framebuffer, pipeline, `vkCmdDraw` — works on this host. The
    /// FrameOp-stream wiring (BindPipeline/Draw + a hardware
    /// pipeline-create hook on the `Backend` trait) is level-2b; the
    /// resource-creation helpers here are its building blocks.
    ///
    /// Transient resources (pipeline / render pass / framebuffer /
    /// shader modules / image view) are created + destroyed per call —
    /// caching is a later optimisation, not needed for bring-up.
    pub fn draw_and_copy(
        &self,
        image_id: ResourceId,
        dst_buffer_id: ResourceId,
        vs_spirv: &[u8],
        fs_spirv: &[u8],
        vertex_count: u32,
        clear_rgba: [u8; 4],
    ) -> Result<(), vk::Result> {
        self.draw_and_copy_pc(image_id, dst_buffer_id, vs_spirv, fs_spirv, vertex_count, clear_rgba, &[])
    }

    /// As [`Self::draw_and_copy`], but binds `push` bytes as push constants
    /// (VERTEX | FRAGMENT, offset 0) — the descriptor-free uniform path.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_and_copy_pc(
        &self,
        image_id: ResourceId,
        dst_buffer_id: ResourceId,
        vs_spirv: &[u8],
        fs_spirv: &[u8],
        vertex_count: u32,
        clear_rgba: [u8; 4],
        push: &[u8],
    ) -> Result<(), vk::Result> {
        self.draw_and_copy_full(image_id, dst_buffer_id, vs_spirv, fs_spirv, vertex_count, clear_rgba, push, None, None, false)
    }

    /// Full draw path: optional push constants + an optional descriptor at
    /// (set 0, binding 0) — a UBO (`ubo`) or a sampled RGBA8 texture (`tex`,
    /// COMBINED_IMAGE_SAMPLER, uploaded via a staging buffer). The descriptor
    /// path is this backend's descriptor support, driven by cross-tier
    /// shaded certification's uniform + texture rungs.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_and_copy_full(
        &self,
        image_id: ResourceId,
        dst_buffer_id: ResourceId,
        vs_spirv: &[u8],
        fs_spirv: &[u8],
        vertex_count: u32,
        clear_rgba: [u8; 4],
        push: &[u8],
        ubo: Option<&[u8]>,
        tex: Option<TexBind>,
        blend_srcover: bool,
    ) -> Result<(), vk::Result> {
        if let Some(t) = tex {
            let need = (t.width as usize)
                .checked_mul(t.height as usize)
                .and_then(|n| n.checked_mul(4));
            if t.width == 0 || t.height == 0 || need.map_or(true, |n| t.data.len() < n) {
                return Err(vk::Result::ERROR_UNKNOWN);
            }
        }
        let _guard = self.submit_lock.lock().unwrap();
        let dev = &self.device;

        // Resolve image (materialise its VkImage) + format/dims.
        let (image, format, width, height) = {
            let mut images = self.images.lock().unwrap();
            let img = images.get_mut(&image_id.raw())
                .ok_or(vk::Result::ERROR_UNKNOWN)?;
            let handle = self.ensure_image(img).ok_or(vk::Result::ERROR_UNKNOWN)?;
            (handle, img.format, img.width, img.height)
        };
        let dst_buffer = {
            let buffers = self.buffers.lock().unwrap();
            buffers.get(&dst_buffer_id.raw()).map(|b| b.buffer)
                .ok_or(vk::Result::ERROR_UNKNOWN)?
        };

        // SAFETY: `submit_lock` serializes pool/queue usage; `image`, `dst_buffer`, and optional `tex`
        // (validated non-empty above) remain live while synchronous submit+wait runs to completion.
        unsafe {
            // ── Image view ────────────────────────────────────────
            let view_info = vk::ImageViewCreateInfo::default()
                .image(image).view_type(vk::ImageViewType::TYPE_2D).format(format)
                .subresource_range(vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1).layer_count(1));
            let view = dev.create_image_view(&view_info, None)?;

            // ── Render pass: clear → store, end in TRANSFER_SRC so the
            //    subsequent copy reads it. ───────────────────────────
            let attach = vk::AttachmentDescription::default()
                .format(format).samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            let color_ref = [vk::AttachmentReference::default()
                .attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
            let subpass = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&color_ref)];
            let attachments = [attach];
            let rp_info = vk::RenderPassCreateInfo::default()
                .attachments(&attachments).subpasses(&subpass);
            let render_pass = dev.create_render_pass(&rp_info, None)?;

            // ── Shader modules ────────────────────────────────────
            let vs_code = spirv_words(vs_spirv);
            let fs_code = spirv_words(fs_spirv);
            let vs = dev.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&vs_code), None)?;
            let fs = dev.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&fs_code), None)?;
            let entry = CString::new("main").unwrap();
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX).module(vs).name(&entry),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(&entry),
            ];

            // ── Fixed-function state ──────────────────────────────
            let vinput = vk::PipelineVertexInputStateCreateInfo::default();
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
                .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let viewports = [vk::Viewport {
                x: 0.0, y: 0.0, width: width as f32, height: height as f32,
                min_depth: 0.0, max_depth: 1.0,
            }];
            let scissors = [vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width, height },
            }];
            let vp = vk::PipelineViewportStateCreateInfo::default()
                .viewports(&viewports).scissors(&scissors);
            let rs = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                .line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default()
                .rasterization_samples(vk::SampleCountFlags::TYPE_1);
            // Blend: when `blend_srcover`, the hardware fixed-function blend
            // unit runs SrcOver with the SAME factors as our Tier-2
            // `apply_blend` (color: SrcAlpha / OneMinusSrcAlpha; alpha:
            // One / OneMinusSrcAlpha; ADD) — so a clear-to-D + draw-S capture
            // reads Metal's exact SrcOver(S, D) for tier-equivalence
            // verification.  Otherwise blend is disabled (shader-output
            // passthrough, the original behaviour).
            let blend_attach = [if blend_srcover {
                vk::PipelineColorBlendAttachmentState::default()
                    .color_write_mask(vk::ColorComponentFlags::RGBA)
                    .blend_enable(true)
                    .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
                    .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                    .color_blend_op(vk::BlendOp::ADD)
                    .src_alpha_blend_factor(vk::BlendFactor::ONE)
                    .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                    .alpha_blend_op(vk::BlendOp::ADD)
            } else {
                vk::PipelineColorBlendAttachmentState::default()
                    .color_write_mask(vk::ColorComponentFlags::RGBA)
                    .blend_enable(false)
            }];
            let cb_state = vk::PipelineColorBlendStateCreateInfo::default()
                .attachments(&blend_attach);
            // Push-constant range (VERTEX|FRAGMENT) when push data is given.
            let pc_ranges = if push.is_empty() {
                Vec::new()
            } else {
                vec![vk::PushConstantRange::default()
                    .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
                    .offset(0)
                    .size(push.len() as u32)]
            };
            // ── Optional UBO at (set 0, binding 0) ────────────────────
            // Create the uniform buffer + descriptor set layout/pool/set up
            // front; bound before the draw, torn down after.
            // Optional single descriptor at (set 0, binding 0): a UBO
            // (UNIFORM_BUFFER) or a sampled texture (COMBINED_IMAGE_SAMPLER).
            let mut ubo_res: Option<(vk::Buffer, vk::DeviceMemory)> = None;
            let mut tex_res: Option<(vk::Image, vk::DeviceMemory, vk::ImageView,
                                     vk::Sampler, vk::Buffer, vk::DeviceMemory, u32, u32)> = None;
            let mut desc_res: Option<(vk::DescriptorSetLayout, vk::DescriptorPool,
                                      vk::DescriptorSet)> = None;
            let mut set_layouts: Vec<vk::DescriptorSetLayout> = Vec::new();
            if let Some(bytes) = ubo {
                let size = bytes.len().max(16) as u64;
                let bi = vk::BufferCreateInfo::default().size(size)
                    .usage(vk::BufferUsageFlags::UNIFORM_BUFFER)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                let ubuf = dev.create_buffer(&bi, None)?;
                let req = dev.get_buffer_memory_requirements(ubuf);
                let mt = self.mem_type(req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
                    .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
                let umem = dev.allocate_memory(&vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size).memory_type_index(mt), None)?;
                dev.bind_buffer_memory(ubuf, umem, 0)?;
                let ptr = dev.map_memory(umem, 0, size, vk::MemoryMapFlags::empty())? as *mut u8;
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                dev.unmap_memory(umem);
                let binding = [vk::DescriptorSetLayoutBinding::default()
                    .binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)];
                let dsl = dev.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)?;
                let pool_size = [vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::UNIFORM_BUFFER).descriptor_count(1)];
                let pool = dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1).pool_sizes(&pool_size), None)?;
                let dsls = [dsl];
                let set = dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool).set_layouts(&dsls))?[0];
                let bufinfo = [vk::DescriptorBufferInfo::default().buffer(ubuf).offset(0).range(size)];
                let write = [vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&bufinfo)];
                dev.update_descriptor_sets(&write, &[]);
                ubo_res = Some((ubuf, umem));
                desc_res = Some((dsl, pool, set));
                set_layouts = vec![dsl];
            } else if let Some(t) = tex {
                // Sampled RGBA8 image (SAMPLED|TRANSFER_DST) + staging buffer.
                let fmt = vk::Format::R8G8B8A8_UNORM;
                let ici = vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(fmt)
                    .extent(vk::Extent3D { width: t.width, height: t.height, depth: 1 })
                    .mip_levels(1).array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                    .initial_layout(vk::ImageLayout::UNDEFINED);
                let timg = dev.create_image(&ici, None)?;
                let ireq = dev.get_image_memory_requirements(timg);
                let imt = self.mem_type(ireq.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                    .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
                let tmem = dev.allocate_memory(&vk::MemoryAllocateInfo::default()
                    .allocation_size(ireq.size).memory_type_index(imt), None)?;
                dev.bind_image_memory(timg, tmem, 0)?;
                // Staging buffer with the texel bytes.
                let sbi = vk::BufferCreateInfo::default().size(t.data.len() as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                let sbuf = dev.create_buffer(&sbi, None)?;
                let sreq = dev.get_buffer_memory_requirements(sbuf);
                let smt = self.mem_type(sreq.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
                    .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
                let smem = dev.allocate_memory(&vk::MemoryAllocateInfo::default()
                    .allocation_size(sreq.size).memory_type_index(smt), None)?;
                dev.bind_buffer_memory(sbuf, smem, 0)?;
                let sptr = dev.map_memory(smem, 0, t.data.len() as u64, vk::MemoryMapFlags::empty())? as *mut u8;
                std::ptr::copy_nonoverlapping(t.data.as_ptr(), sptr, t.data.len());
                dev.unmap_memory(smem);
                let view = dev.create_image_view(&vk::ImageViewCreateInfo::default()
                    .image(timg).view_type(vk::ImageViewType::TYPE_2D).format(fmt)
                    .subresource_range(vk::ImageSubresourceRange::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
                    None)?;
                let filt = if t.linear { vk::Filter::LINEAR } else { vk::Filter::NEAREST };
                let sampler = dev.create_sampler(&vk::SamplerCreateInfo::default()
                    .mag_filter(filt).min_filter(filt)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE), None)?;
                let binding = [vk::DescriptorSetLayoutBinding::default()
                    .binding(0).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT)];
                let dsl = dev.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)?;
                let pool_size = [vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).descriptor_count(1)];
                let pool = dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1).pool_sizes(&pool_size), None)?;
                let dsls = [dsl];
                let set = dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool).set_layouts(&dsls))?[0];
                let iinfo = [vk::DescriptorImageInfo::default()
                    .sampler(sampler).image_view(view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                let write = [vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&iinfo)];
                dev.update_descriptor_sets(&write, &[]);
                tex_res = Some((timg, tmem, view, sampler, sbuf, smem, t.width, t.height));
                desc_res = Some((dsl, pool, set));
                set_layouts = vec![dsl];
            }
            let layout = dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&set_layouts)
                    .push_constant_ranges(&pc_ranges), None)?;

            let pipe_info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vinput)
                .input_assembly_state(&ia)
                .viewport_state(&vp)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .color_blend_state(&cb_state)
                .layout(layout)
                .render_pass(render_pass)
                .subpass(0);
            let pipeline = dev.create_graphics_pipelines(
                vk::PipelineCache::null(), &[pipe_info], None)
                .map_err(|(_, e)| e)?[0];

            // ── Framebuffer ───────────────────────────────────────
            let fb_views = [view];
            let fb_info = vk::FramebufferCreateInfo::default()
                .render_pass(render_pass).attachments(&fb_views)
                .width(width).height(height).layers(1);
            let framebuffer = dev.create_framebuffer(&fb_info, None)?;

            // ── Record: render pass (clear+draw) → copy to buffer ──
            let alloc = vk::CommandBufferAllocateInfo::default()
                .command_pool(self.cmd_pool)
                .level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1);
            let cb = dev.allocate_command_buffers(&alloc)?[0];
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            // Measured GPU render time: stamp the top of the pipe before any
            // work; the bottom is stamped right after the render pass (below),
            // so the span is clear+draw only — not the readback copy.
            let timing = self.query_pool != vk::QueryPool::null();
            if timing {
                dev.cmd_reset_query_pool(cb, self.query_pool, 0, 2);
                dev.cmd_write_timestamp(
                    cb, vk::PipelineStageFlags::TOP_OF_PIPE, self.query_pool, 0);
            }
            // Texture upload: staging → image, UNDEFINED → TRANSFER_DST →
            // SHADER_READ_ONLY, recorded before the render pass.
            if let Some((timg, _, _, _, sbuf, _, tw, th)) = tex_res {
                let sub = vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
                let to_dst = vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(timg).subresource_range(sub)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(),
                    &[], &[], &[to_dst]);
                let region = vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers::default()
                        .aspect_mask(vk::ImageAspectFlags::COLOR).mip_level(0)
                        .base_array_layer(0).layer_count(1))
                    .image_extent(vk::Extent3D { width: tw, height: th, depth: 1 });
                dev.cmd_copy_buffer_to_image(cb, sbuf, timg,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[region]);
                let to_read = vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(timg).subresource_range(sub)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ);
                dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(),
                    &[], &[], &[to_read]);
            }
            let clear = [vk::ClearValue { color: vk::ClearColorValue {
                float32: [clear_rgba[0] as f32 / 255.0, clear_rgba[1] as f32 / 255.0,
                          clear_rgba[2] as f32 / 255.0, clear_rgba[3] as f32 / 255.0],
            }}];
            let rp_begin = vk::RenderPassBeginInfo::default()
                .render_pass(render_pass).framebuffer(framebuffer)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width, height } })
                .clear_values(&clear);
            dev.cmd_begin_render_pass(cb, &rp_begin, vk::SubpassContents::INLINE);
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipeline);
            if let Some((_, _, set)) = desc_res {
                dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS,
                    layout, 0, &[set], &[]);
            }
            if !push.is_empty() {
                dev.cmd_push_constants(cb, layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT, 0, push);
            }
            dev.cmd_draw(cb, vertex_count, 1, 0, 0);
            dev.cmd_end_render_pass(cb);
            if timing {
                dev.cmd_write_timestamp(
                    cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.query_pool, 1);
            }
            // Image is now TRANSFER_SRC_OPTIMAL (render pass finalLayout).
            let copy = vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .mip_level(0).base_array_layer(0).layer_count(1))
                .image_extent(vk::Extent3D { width, height, depth: 1 });
            dev.cmd_copy_image_to_buffer(cb, image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL, dst_buffer, &[copy]);
            dev.end_command_buffer(cb)?;

            // ── Submit + wait ─────────────────────────────────────
            let fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let cbs = [cb];
            let submit = vk::SubmitInfo::default().command_buffers(&cbs);
            let res = { let _q = self.ql(); dev.queue_submit(self._queue, &[submit], fence) }
                .and_then(|_| dev.wait_for_fences(&[fence], true, u64::MAX));

            // Read the render-span timestamps back (the fence guarantees the
            // GPU is done) → measured silicon render time for cost calibration.
            if timing && res.is_ok() {
                let mut ts = [0u64; 2];
                if dev.get_query_pool_results(
                    self.query_pool, 0, &mut ts, vk::QueryResultFlags::TYPE_64).is_ok()
                {
                    let delta = ts[1].saturating_sub(ts[0]);
                    let ns = (delta as f64 * self.timestamp_period_ns as f64) as u64;
                    self.last_gpu_ns.store(ns, Ordering::Relaxed);
                    self.total_gpu_ns.fetch_add(ns, Ordering::Relaxed);
                }
            }

            // ── Teardown (transient) ──────────────────────────────
            dev.destroy_fence(fence, None);
            dev.free_command_buffers(self.cmd_pool, &cbs);
            dev.destroy_framebuffer(framebuffer, None);
            dev.destroy_pipeline(pipeline, None);
            dev.destroy_pipeline_layout(layout, None);
            if let Some((dsl, pool, _)) = desc_res {
                dev.destroy_descriptor_pool(pool, None); // frees the set
                dev.destroy_descriptor_set_layout(dsl, None);
            }
            if let Some((ubuf, umem)) = ubo_res {
                dev.destroy_buffer(ubuf, None);
                dev.free_memory(umem, None);
            }
            if let Some((timg, tmem, view, sampler, sbuf, smem, _, _)) = tex_res {
                dev.destroy_sampler(sampler, None);
                dev.destroy_image_view(view, None);
                dev.destroy_image(timg, None);
                dev.free_memory(tmem, None);
                dev.destroy_buffer(sbuf, None);
                dev.free_memory(smem, None);
            }
            dev.destroy_shader_module(vs, None);
            dev.destroy_shader_module(fs, None);
            dev.destroy_render_pass(render_pass, None);
            dev.destroy_image_view(view, None);
            res
        }
    }

    /// Tier-3 level-2b: register a graphics pipeline from VS+FS SPIR-V,
    /// keyed by `pipeline_id`. The real `VkPipeline` is built lazily on
    /// first draw (the colour format isn't known until then — see
    /// `materialize_pipeline`); here we just stash the bytecode. A
    /// later `FrameOp::BindPipeline` in `submit_frame` binds it.
    pub fn create_graphics_pipeline(
        &self, pipeline_id: ResourceId, vs_spirv: &[u8], fs_spirv: &[u8],
    ) {
        let prior = self.pipelines.lock().unwrap().insert(
            pipeline_id.raw(),
            MvkPipeline {
                vs_spirv: vs_spirv.to_vec(),
                fs_spirv: fs_spirv.to_vec(),
                materialized: None,
            });
        if let Some(p) = prior {
            if let Some(vk) = p.materialized {
                // SAFETY: `ql()` serializes queue access while draining `self.device` before destroying `vk`.
                unsafe { { let _q = self.ql(); let _ = self.device.device_wait_idle(); }
                         self.destroy_pipeline_vk(vk); }
            }
        }
    }

    /// Build the Vulkan objects for a graphics pipeline at `format`.
    /// Dynamic viewport/scissor (target dims set at draw); the render
    /// pass is compatible-by-format with `submit_frame`'s per-frame
    /// render pass (Vulkan compatibility is on formats/samples).
    fn materialize_pipeline(&self, vs_spirv: &[u8], fs_spirv: &[u8],
                            format: vk::Format) -> Result<MvkPipelineVk, vk::Result> {
        let dev = &self.device;
        // SAFETY: `dev` is live; `vs_code`/`fs_code` are 32-bit SPIR-V words and all created handles
        // are returned inside `MvkPipelineVk`.
        unsafe {
            let attach = [vk::AttachmentDescription::default()
                .format(format).samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR).store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
            let color_ref = [vk::AttachmentReference::default()
                .attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
            let subpass = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&color_ref)];
            let render_pass = dev.create_render_pass(&vk::RenderPassCreateInfo::default()
                .attachments(&attach).subpasses(&subpass), None)?;
            let vs_code = spirv_words(vs_spirv);
            let fs_code = spirv_words(fs_spirv);
            let vs = dev.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&vs_code), None)?;
            let fs = dev.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&fs_code), None)?;
            let entry = CString::new("main").unwrap();
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX).module(vs).name(&entry),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(&entry),
            ];
            let vinput = vk::PipelineVertexInputStateCreateInfo::default();
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
                .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vp = vk::PipelineViewportStateCreateInfo::default()
                .viewport_count(1).scissor_count(1);
            let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let dyn_info = vk::PipelineDynamicStateCreateInfo::default()
                .dynamic_states(&dyn_states);
            let rs = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .front_face(vk::FrontFace::COUNTER_CLOCKWISE).line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default()
                .rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let blend_attach = [vk::PipelineColorBlendAttachmentState::default()
                .color_write_mask(vk::ColorComponentFlags::RGBA).blend_enable(false)];
            let cb_state = vk::PipelineColorBlendStateCreateInfo::default()
                .attachments(&blend_attach);
            let layout = dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default(), None)?;
            let pipe_info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages).vertex_input_state(&vinput).input_assembly_state(&ia)
                .viewport_state(&vp).dynamic_state(&dyn_info)
                .rasterization_state(&rs).multisample_state(&ms)
                .color_blend_state(&cb_state)
                .layout(layout).render_pass(render_pass).subpass(0);
            let pipeline = dev.create_graphics_pipelines(
                vk::PipelineCache::null(), &[pipe_info], None).map_err(|(_, e)| e)?[0];
            Ok(MvkPipelineVk { format, pipeline, layout, render_pass, vs, fs })
        }
    }

    /// Destroy a realised pipeline's Vulkan objects.
    unsafe fn destroy_pipeline_vk(&self, p: MvkPipelineVk) {
        self.device.destroy_pipeline(p.pipeline, None);
        self.device.destroy_pipeline_layout(p.layout, None);
        self.device.destroy_render_pass(p.render_pass, None);
        self.device.destroy_shader_module(p.vs, None);
        self.device.destroy_shader_module(p.fs, None);
    }
}

/// Reinterpret SPIR-V bytes as the `u32` words ash's
/// `ShaderModuleCreateInfo::code` wants. SPIR-V is little-endian
/// 32-bit words; a non-multiple-of-4 length is truncated (malformed
/// input).
fn spirv_words(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Best-effort vendor mapping from a PCI vendor-id. MoltenVK reports
/// `0x106B` (Apple) on Apple Silicon; on Intel Macs MoltenVK still
/// reports the underlying GPU vendor.
fn vendor_from_pci_id(pci: u32) -> GpuVendor {
    match pci {
        0x106B => GpuVendor::Apple,
        0x1002 => GpuVendor::Amd,
        0x8086 => GpuVendor::Intel,
        0x10DE => GpuVendor::Nvidia,
        // Unknown vendor: report Software (the safe "no special caps"
        // fallback). The enum has no Other / Unknown variant by design
        // — see aqueduct-gpu::backends::GpuVendor. Future hardware
        // additions should add explicit variants.
        _      => GpuVendor::Software,
    }
}

/// Check whether the device exposes `VK_KHR_portability_subset`.
/// Per Vulkan spec, devices that DO advertise it MUST have it
/// enabled at device creation. MoltenVK does; native Vulkan
/// drivers don't.
fn host_supports_portability_subset(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
) -> bool {
    device_ext_present(instance, physical, khr::portability_subset::NAME)
}

/// Whether the physical device enumerates device extension `want`.
fn device_ext_present(instance: &ash::Instance, physical: vk::PhysicalDevice, want: &std::ffi::CStr) -> bool {
    // SAFETY: `physical` is a valid physical device of `instance`.
    let exts = match unsafe { instance.enumerate_device_extension_properties(physical) } {
        Ok(v)  => v,
        Err(_) => return false,
    };
    exts.iter().any(|p| {
        p.extension_name_as_c_str().map(|s| s == want).unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tier-3 tests are gated on a Vulkan loader being present on
    // the host. Use a helper to skip rather than fail when not
    // installed — that's the production daemon's fallback path too.
    fn try_init() -> Option<MoltenVkBackend> {
        match MoltenVkBackend::new() {
            Ok(b) => Some(b),
            Err(MoltenVkError::LoaderUnavailable(_)) => {
                eprintln!("MoltenVK test skipped: no Vulkan loader on this host");
                None
            }
            Err(e) => panic!("MoltenVkBackend::new unexpected failure: {e}"),
        }
    }

    #[test]
    fn loads_and_reports_identity() {
        let Some(b) = try_init() else { return; };
        let id = b.identity();
        // Vendor must be a non-Unknown value; otherwise something is
        // very wrong with the loader.
        assert_ne!(format!("{:?}", id.vendor), "Unknown");
        eprintln!("MoltenVkBackend: {}", b.device_summary());
    }

    #[test]
    fn submit_frame_signals_immediately() {
        let Some(b) = try_init() else { return; };
        let fid = ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, 0x1);
        assert!(b.submit_frame(fid, 1, &[]));
        assert_eq!(b.submission_count(), 1);
    }

    #[test]
    fn caps_advertise_compute_and_spirv_upload() {
        let Some(b) = try_init() else { return; };
        use aqueduct_gpu::payloads::HandshakeResponse as H;
        let c = b.caps();
        assert!(c & H::CAPS_COMPUTE != 0);
        assert!(c & H::CAPS_SPIRV_UPLOAD != 0);
        assert!(c & H::CAPS_COMPOSITION != 0);
        assert!(c & H::CAPS_SHARE_SURFACE != 0);
    }

    /// Inline ray_query through the FULL aqueduct-gpu-host stack: build a
    /// 1-triangle BLAS + 1-instance TLAS, dispatch a ray_query compute kernel
    /// that binds the TLAS as an acceleration-structure descriptor, read back
    /// the committed hit. This is the Rust mirror of the verified
    /// external/MoltenVK ray_query_test/host.c (which links MoltenVK directly):
    /// here the SAME result (hit=1, t≈1) is produced through MoltenVkBackend —
    /// device RT enablement, build_prefab_tlas, the AS descriptor binding, and
    /// the FrameOp::Dispatch path. Requires the khr-ray-query MoltenVK fork; on
    /// stock MoltenVK has_ray_query() is false and the test skips.
    /// (Run with VK_DRIVER_FILES=<fork ICD> DYLD_LIBRARY_PATH=/opt/homebrew/lib.)
    #[test]
    fn ray_query_hit_through_stack() {
        use aqueduct_gpu::frame::FrameBuilder;
        use aqueduct_gpu::ids::IdNamespace;
        let Some(be) = try_init() else { return; };
        if !be.has_ray_query() {
            eprintln!("ray_query test skipped: device lacks VK_KHR_ray_query \
                       (stock MoltenVK — needs the khr-ray-query fork)");
            return;
        }

        // One triangle in the z=0 plane (matches host.c — the kernel fires a ray
        // straight down the -z axis from z=+1 and expects a hit at t=1).
        let verts: [f32; 9] = [-0.5, -0.5, 0.0,  0.5, -0.5, 0.0,  0.0, 0.5, 0.0];
        // One identity instance (row-major 3x4).
        let identity: [f32; 12] = [1.0, 0.0, 0.0, 0.0,
                                   0.0, 1.0, 0.0, 0.0,
                                   0.0, 0.0, 1.0, 0.0];
        let tlas = ResourceId::new(IdNamespace::IcdRuntime, 0xA0);
        be.build_prefab_tlas(tlas, &verts, &[identity]).expect("build TLAS");

        // Pipeline: binding 0 = TLAS (acceleration structure), binding 1 = result
        // SSBO. The SPIR-V is the same kernel host.c validated.
        const RQ_SPV: &[u8] = include_bytes!("test_ray_query.comp.spv");
        let pipe = ResourceId::new(IdNamespace::IcdRuntime, 0xA1);
        be.create_compute_pipeline_rt(pipe, RQ_SPV, 2, 0, &[0]).expect("rt pipeline");

        let res = ResourceId::new(IdNamespace::IcdRuntime, 0xA2);
        be.buffer_created(res, 16);
        be.buffer_write(res, 0, &[0u8; 16]).expect("zero result");

        let mut fb = FrameBuilder::new(4096);
        fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
        fb.push_bind_storage_buffers(&[(1, res.raw())]).unwrap();
        be.bind_compute_accel(0, tlas);
        fb.push_dispatch(aqueduct_gpu::frame::DispatchCmd {
            group_count_x: 1, group_count_y: 1, group_count_z: 1,
        }).unwrap();
        let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xA3);
        assert!(be.submit_frame(fence, 1, fb.as_bytes()));

        let out = be.buffer_read_bytes(res, 0, 16).expect("readback");
        let hit = u32::from_le_bytes(out[0..4].try_into().unwrap());
        let t = f32::from_le_bytes(out[4..8].try_into().unwrap());
        eprintln!("ray_query through stack: hit={hit} t={t:.4}");
        assert_eq!(hit, 1, "expected committed hit through the aqueduct stack");
        assert!((t - 1.0).abs() < 0.5, "t={t} not ~1.0");
    }

    /// Multi-BLAS scene: two BLASes, two instances. The test kernel fires
    /// one ray from (0,0,-1) along +z (tMax 100). Scene A: BLAS 0 at z=0
    /// (t=1) and BLAS 1 at z=+2 (t=3) → nearest hit t=1. Scene B: the
    /// BLAS-0 instance moved aside (+10 in x) → the ray must reach BLAS 1
    /// through the second instance: t=3.
    #[test]
    fn multi_blas_scene_hits_the_right_instance() {
        use aqueduct_gpu::frame::FrameBuilder;
        use aqueduct_gpu::ids::IdNamespace;
        let Some(be) = try_init() else { return; };
        if !be.has_ray_query() { return; }
        let tri_a: [f32; 9] = [-0.5, -0.5, 0.0,  0.5, -0.5, 0.0,  0.0, 0.5, 0.0];
        let tri_b: [f32; 9] = [-0.5, -0.5, 2.0,  0.5, -0.5, 2.0,  0.0, 0.5, 2.0];
        let ident = |dx: f32| [1.0, 0.0, 0.0, dx,  0.0, 1.0, 0.0, 0.0,  0.0, 0.0, 1.0, 0.0];
        const RQ_SPV: &[u8] = include_bytes!("test_ray_query.comp.spv");
        let pipe = ResourceId::new(IdNamespace::IcdRuntime, 0xB1);
        be.create_compute_pipeline_rt(pipe, RQ_SPV, 2, 0, &[0]).expect("rt pipeline");
        let res = ResourceId::new(IdNamespace::IcdRuntime, 0xB2);
        be.buffer_created(res, 16);
        // Scene A must report instance 0's custom index (7), scene B instance
        // 1's (9): the Vulkan custom index → Metal user instance ID → the
        // kernel's committed instance ID, which Orbis uses as an attribute base.
        for (k, dx_a, want_t, want_custom) in [(0u32, 0.0f32, 1.0f32, 7u32), (1, 10.0, 3.0, 9)] {
            let tlas = ResourceId::new(IdNamespace::IcdRuntime, 0xB8 + k);
            let inst = [
                SceneInstance { blas: 0, custom_index: 7, transform: ident(dx_a) },
                SceneInstance { blas: 1, custom_index: 9, transform: ident(0.0) },
            ];
            be.build_scene_tlas(tlas, &[&tri_a, &tri_b], &inst).expect("build scene");
            be.buffer_write(res, 0, &[0u8; 16]).expect("zero");
            let mut fb = FrameBuilder::new(4096);
            fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
            fb.push_bind_storage_buffers(&[(1, res.raw())]).unwrap();
            be.bind_compute_accel(0, tlas);
            fb.push_dispatch(aqueduct_gpu::frame::DispatchCmd {
                group_count_x: 1, group_count_y: 1, group_count_z: 1 }).unwrap();
            assert!(be.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xB3), 1, fb.as_bytes()));
            let out = be.buffer_read_bytes(res, 0, 16).expect("readback");
            let hit = u32::from_le_bytes(out[0..4].try_into().unwrap());
            let t = f32::from_le_bytes(out[4..8].try_into().unwrap());
            let custom = u32::from_le_bytes(out[12..16].try_into().unwrap());
            eprintln!("multi-BLAS scene {k}: hit={hit} t={t:.3} custom={custom} (want t {want_t}, custom {want_custom})");
            assert_eq!(hit, 1, "scene {k}: expected a hit");
            assert!((t - want_t).abs() < 0.2, "scene {k}: t={t} want {want_t}");
            assert_eq!(custom, want_custom, "scene {k}: committed instance custom index");
        }
    }

    /// A Metal queue wedge, reproduced deliberately: a submission that waits
    /// on a semaphore nobody signals never completes and trips no watchdog
    /// (the shape of the Orbis acceleration-structure hang). The bounded
    /// wait must return TIMEOUT within its budget, the backend must report
    /// itself stalled, and a FRESH backend must keep working while the
    /// wedged one is leaked (never waited on).
    #[test]
    fn wedged_queue_is_bounded_and_recoverable() {
        use aqueduct_gpu::ids::IdNamespace;
        // The wedge is a wait on a binary semaphore nothing will signal,
        // which only MoltenVK accepts and then stalls on. Mesa's drivers
        // block inside vkQueueSubmit until a signal is pending (an untimed
        // syncobj wait), so elsewhere the test would hang, not time out.
        if !cfg!(target_os = "macos") {
            eprintln!("wedged-queue test skipped: it needs MoltenVK's wait-before-signal");
            return;
        }
        let Some(be) = try_init() else { return; };
        std::env::set_var("AQUEDUCT_GPU_WAIT_MS", "300");
        let dev = &be.device;
        // SAFETY: `be.device` and `be.cmd_pool` are live; `sem`, `cb`, and `fence` intentionally remain
        // wedged until `be` is forgotten at the end of this test.
        unsafe {
            let sem = dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).unwrap();
            let cb = dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default()
                .command_pool(be.cmd_pool).level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1)).unwrap()[0];
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).unwrap();
            dev.end_command_buffer(cb).unwrap();
            let fence = dev.create_fence(&vk::FenceCreateInfo::default(), None).unwrap();
            let cbs = [cb];
            let sems = [sem];
            let stages = [vk::PipelineStageFlags::TOP_OF_PIPE];
            let si = vk::SubmitInfo::default()
                .wait_semaphores(&sems).wait_dst_stage_mask(&stages).command_buffers(&cbs);
            dev.queue_submit(be._queue, &[si], fence).unwrap();
            let t0 = std::time::Instant::now();
            let r = dev.wait_for_fences(&[fence], true, MoltenVkBackend::wait_timeout_ns(300));
            assert_eq!(r, Err(vk::Result::TIMEOUT), "a never-signalled wait must time out, not hang");
            assert!(t0.elapsed().as_secs_f64() < 5.0, "timed out late: {:?}", t0.elapsed());
        }
        // Every later submission on the wedged queue also times out — and
        // submit_frame reports it instead of blocking.
        let fence_id = ResourceId::new(IdNamespace::IcdRuntime, 0xC1);
        let t1 = std::time::Instant::now();
        assert!(!be.submit_frame(fence_id, 1, &[]), "submit_frame on a wedged queue must report false");
        assert!(t1.elapsed().as_secs_f64() < 5.0);
        assert!(be.is_stalled());
        // Recovery: a fresh device/queue works while the wedged one is leaked.
        let fresh = MoltenVkBackend::new().expect("fresh backend");
        assert!(fresh.submit_frame(fence_id, 1, &[]), "fresh backend must submit");
        assert!(!fresh.is_stalled());
        std::mem::forget(be);
        std::env::remove_var("AQUEDUCT_GPU_WAIT_MS");
    }

    /// Three BLASes and many instances: the ray (from (0,0,-1) along +z)
    /// must reach the ONE instance of BLAS 2 placed under it (t=1) through
    /// 20 000 decoy instances of BLAS 0 parked far away and one BLAS-1
    /// instance behind it (t=3); then, with BLAS 1 under the ray and BLAS 2
    /// behind, t must be 1 again with custom index 5. Guards the fork's
    /// instance→BLAS slot resolution beyond two BLASes and the
    /// large-instance-count path Orbis's tree inventory uses.
    #[test]
    fn three_blas_many_instances_resolve() {
        use aqueduct_gpu::frame::FrameBuilder;
        use aqueduct_gpu::ids::IdNamespace;
        let Some(be) = try_init() else { return; };
        if !be.has_ray_query() { return; }
        let tri_at = |z: f32| -> [f32; 9] { [-0.5, -0.5, z,  0.5, -0.5, z,  0.0, 0.5, z] };
        let (a, b, c) = (tri_at(0.0), tri_at(0.0), tri_at(0.0));
        let xf = |dx: f32, dz: f32| [1.0, 0.0, 0.0, dx,  0.0, 1.0, 0.0, 0.0,  0.0, 0.0, 1.0, dz];
        const RQ_SPV: &[u8] = include_bytes!("test_ray_query.comp.spv");
        let pipe = ResourceId::new(IdNamespace::IcdRuntime, 0xD1);
        be.create_compute_pipeline_rt(pipe, RQ_SPV, 2, 0, &[0]).expect("rt pipeline");
        let res = ResourceId::new(IdNamespace::IcdRuntime, 0xD2);
        be.buffer_created(res, 16);
        for (k, near_blas, far_blas, want_custom) in [(0u32, 2u32, 1u32, 9u32), (1, 1, 2, 5)] {
            let mut inst: Vec<SceneInstance> = (0..20_000)
                .map(|i| SceneInstance { blas: 0, custom_index: 1, transform: xf(100.0 + i as f32 * 0.01, 0.0) })
                .collect();
            inst.push(SceneInstance { blas: far_blas, custom_index: 7, transform: xf(0.0, 2.0) });
            inst.push(SceneInstance { blas: near_blas, custom_index: want_custom, transform: xf(0.0, 0.0) });
            let tlas = ResourceId::new(IdNamespace::IcdRuntime, 0xD8 + k);
            be.build_scene_tlas(tlas, &[&a, &b, &c], &inst).expect("build scene");
            be.buffer_write(res, 0, &[0u8; 16]).expect("zero");
            let mut fb = FrameBuilder::new(4096);
            fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
            fb.push_bind_storage_buffers(&[(1, res.raw())]).unwrap();
            be.bind_compute_accel(0, tlas);
            fb.push_dispatch(aqueduct_gpu::frame::DispatchCmd { group_count_x: 1, group_count_y: 1, group_count_z: 1 }).unwrap();
            assert!(be.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xD3), 1, fb.as_bytes()));
            let out = be.buffer_read_bytes(res, 0, 16).expect("readback");
            let hit = u32::from_le_bytes(out[0..4].try_into().unwrap());
            let t = f32::from_le_bytes(out[4..8].try_into().unwrap());
            let custom = u32::from_le_bytes(out[12..16].try_into().unwrap());
            eprintln!("3-BLAS scene {k}: hit={hit} t={t:.3} custom={custom} (want t 1, custom {want_custom})");
            assert_eq!(hit, 1, "scene {k}");
            assert!((t - 1.0).abs() < 0.2, "scene {k}: t={t}");
            assert_eq!(custom, want_custom, "scene {k}: wrong instance resolved");
        }
    }

    /// Tier-3 level-1: a render-pass clear + image→buffer readback runs
    /// on real Metal (MoltenVK) and reads back the exact clear colour —
    /// the mirror of tier2's level-1, proving the FrameOp→Vulkan replay
    /// path. (Run with `DYLD_LIBRARY_PATH=/opt/homebrew/lib`.)
    #[test]
    fn clear_and_readback_through_metal() {
        use aqueduct_gpu::frame::FrameBuilder;
        use aqueduct_gpu::ids::IdNamespace;
        let Some(be) = try_init() else { return; };

        const W: u32 = 16;
        const H: u32 = 16;
        let img = ResourceId::new(IdNamespace::IcdRuntime, 0x10);
        let buf = ResourceId::new(IdNamespace::IcdRuntime, 0x20);

        be.image_created(img, W, H);
        be.set_image_format(img, 37); // VK_FORMAT_R8G8B8A8_UNORM
        be.buffer_created(buf, (W * H * 4) as u64);

        let mut fb = FrameBuilder::new(4096);
        // BeginRenderPass: image_id u32 + clear_rgba8 + flags u32.
        let mut brp = Vec::new();
        brp.extend_from_slice(&img.raw().to_le_bytes());
        brp.extend_from_slice(&[40u8, 80, 160, 255]);
        brp.extend_from_slice(&0u32.to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &brp).unwrap();
        // CopyImgToBuf: src u32, dst u32, src_layout u32, region_count u32,
        // then one 56-byte VkBufferImageCopy (extent = full image).
        let mut cib = Vec::new();
        cib.extend_from_slice(&img.raw().to_le_bytes());
        cib.extend_from_slice(&buf.raw().to_le_bytes());
        cib.extend_from_slice(&0u32.to_le_bytes()); // src_layout (ignored)
        cib.extend_from_slice(&1u32.to_le_bytes()); // region_count
        let mut region = vec![0u8; 56];
        region[44..48].copy_from_slice(&W.to_le_bytes()); // extent.width
        region[48..52].copy_from_slice(&H.to_le_bytes()); // extent.height
        region[52..56].copy_from_slice(&1u32.to_le_bytes()); // extent.depth
        cib.extend_from_slice(&region);
        fb.push(FrameOp::CopyImgToBuf, &cib).unwrap();

        let fid = ResourceId::new(IdNamespace::IcdRuntime, 0x99);
        assert!(be.submit_frame(fid, 1, fb.as_bytes()));

        let px = be.buffer_read_bytes(buf, 0, (W * H * 4) as u64)
            .expect("readback");
        let i = ((H as usize / 2) * W as usize + W as usize / 2) * 4;
        assert_eq!(&px[i..i + 4], &[40, 80, 160, 255],
            "clear colour read back through Metal (got {:?})", &px[i..i + 4]);

        // D-M6 measured-truth: the real GPU spent a plausible, non-zero,
        // sub-second slice of time on this frame (timestamps supported on
        // Apple Silicon under MoltenVK). This is the ground truth the
        // analytic cost model calibrates against.
        let t = be.measured_gpu_time_s();
        assert!(t > 0.0 && t < 1.0,
            "measured GPU exec time should be plausible, got {t} s");
        assert!(be.total_gpu_time_s() >= t, "cumulative includes the last frame");
    }

    /// A SPIR-V vertex shader emitting a full-screen triangle from
    /// `gl_VertexIndex` (no vertex buffer). Verts 0/1/2 → NDC
    /// (-1,-1),(3,-1),(-1,3), covering the viewport.
    fn build_fullscreen_tri_vs() -> Vec<u8> {
        use rspirv::binary::Assemble;
        use rspirv::spirv::{
            AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel,
            FunctionControl, MemoryModel, StorageClass,
        };
        use rspirv::dr::Operand;
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 0);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32t = b.type_float(32, None);
        let i32t = b.type_int(32, 1);
        let v4 = b.type_vector(f32t, 4);
        let void_fn = b.type_function(void, vec![]);
        let per_vertex = b.type_struct(vec![v4]);
        b.member_decorate(per_vertex, 0, Decoration::BuiltIn,
            vec![Operand::BuiltIn(BuiltIn::Position)]);
        b.member_decorate(per_vertex, 0, Decoration::Offset,
            vec![Operand::LiteralBit32(0)]);
        b.decorate(per_vertex, Decoration::Block, vec![]);
        let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
        let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
        let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32t);
        let in_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
        b.decorate(in_idx, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::VertexIndex)]);
        let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
        let c0i = b.constant_bit32(i32t, 0);
        let c1i = b.constant_bit32(i32t, 1);
        let c2i = b.constant_bit32(i32t, 2);
        let c2f = b.constant_bit32(f32t, 2.0f32.to_bits());
        let c1f = b.constant_bit32(f32t, 1.0f32.to_bits());
        let c0f = b.constant_bit32(f32t, 0.0f32.to_bits());
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let idx = b.load(i32t, None, in_idx, None, vec![]).unwrap();
        let sh  = b.shift_left_logical(i32t, None, idx, c1i).unwrap();
        let xb  = b.bitwise_and(i32t, None, sh, c2i).unwrap();
        let yb  = b.bitwise_and(i32t, None, idx, c2i).unwrap();
        let xf  = b.convert_s_to_f(f32t, None, xb).unwrap();
        let yf  = b.convert_s_to_f(f32t, None, yb).unwrap();
        let xm  = b.f_mul(f32t, None, xf, c2f).unwrap();
        let x   = b.f_sub(f32t, None, xm, c1f).unwrap();
        let ym  = b.f_mul(f32t, None, yf, c2f).unwrap();
        let y   = b.f_sub(f32t, None, ym, c1f).unwrap();
        let pos = b.composite_construct(v4, None, vec![x, y, c0f, c1f]).unwrap();
        let dst = b.access_chain(ptr_out_v4, None, pv_var, vec![c0i]).unwrap();
        b.store(dst, pos, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_idx, pv_var]);
        let words: Vec<u32> = b.module().assemble();
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// A SPIR-V fragment shader writing a constant colour to Output 0.
    fn build_const_fs(rgba: [f32; 4]) -> Vec<u8> {
        use rspirv::binary::Assemble;
        use rspirv::spirv::{
            AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
            FunctionControl, MemoryModel, StorageClass,
        };
        use rspirv::dr::Operand;
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 0);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32t = b.type_float(32, None);
        let v4 = b.type_vector(f32t, 4);
        let void_fn = b.type_function(void, vec![]);
        let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
        let cs: Vec<_> = rgba.iter().map(|x| b.constant_bit32(f32t, x.to_bits())).collect();
        let color = b.constant_composite(v4, cs);
        let out = b.variable(ptr_out, None, StorageClass::Output, None);
        b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        b.store(out, color, None, vec![]).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, main, "main", vec![out]);
        b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
        let words: Vec<u32> = b.module().assemble();
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// Tier-3 level-2a: a real graphics-pipeline DRAW (VS+FS → triangle)
    /// runs on Metal and the rendered colour reads back — proving the
    /// SPIR-V → pipeline → vkCmdDraw path works on this host.
    #[test]
    fn draw_triangle_through_metal() {
        use aqueduct_gpu::ids::IdNamespace;
        let Some(be) = try_init() else { return; };
        const W: u32 = 16;
        const H: u32 = 16;
        let img = ResourceId::new(IdNamespace::IcdRuntime, 0x30);
        let buf = ResourceId::new(IdNamespace::IcdRuntime, 0x40);
        be.image_created(img, W, H);
        be.set_image_format(img, 37); // RGBA8_UNORM
        be.buffer_created(buf, (W * H * 4) as u64);

        let vs = build_fullscreen_tri_vs();
        let fs = build_const_fs([0.9, 0.2, 0.2, 1.0]); // red-ish
        be.draw_and_copy(img, buf, &vs, &fs, 3, [10, 10, 10, 255])
            .expect("draw_and_copy");

        let px = be.buffer_read_bytes(buf, 0, (W * H * 4) as u64).expect("readback");
        let i = ((H as usize / 2) * W as usize + W as usize / 2) * 4;
        // Centre is covered by the full-screen triangle → the FS colour
        // (~[230,51,51,255]), NOT the dark clear [10,10,10].
        assert!(px[i] > 200 && px[i + 1] < 90 && px[i + 2] < 90 && px[i + 3] == 255,
            "centre should be the drawn triangle colour, got {:?}", &px[i..i + 4]);
    }

    /// Tier-3 level-2b (-i): the FULL FrameOp draw replay through
    /// `submit_frame` — a registered pipeline + a frame of
    /// BeginRenderPass / BindPipeline / Draw / EndRenderPass /
    /// CopyImgToBuf renders the triangle on Metal. This is the interface
    /// the daemon will drive (level-2b-ii wires the session to it).
    #[test]
    fn frameop_draw_replay_through_metal() {
        use aqueduct_gpu::frame::FrameBuilder;
        use aqueduct_gpu::ids::IdNamespace;
        let Some(be) = try_init() else { return; };
        const W: u32 = 16;
        const H: u32 = 16;
        let img  = ResourceId::new(IdNamespace::IcdRuntime, 0x50);
        let buf  = ResourceId::new(IdNamespace::IcdRuntime, 0x60);
        let pipe = ResourceId::new(IdNamespace::IcdRuntime, 0x70);

        be.image_created(img, W, H);
        be.set_image_format(img, 37); // RGBA8_UNORM
        be.buffer_created(buf, (W * H * 4) as u64);
        // Register the pipeline (SPIR-V stashed; the VkPipeline is
        // materialised lazily on first draw at the target's format).
        be.create_graphics_pipeline(pipe, &build_fullscreen_tri_vs(),
            &build_const_fs([0.2, 0.85, 0.3, 1.0])); // green

        let mut fb = FrameBuilder::new(8192);
        let mut brp = Vec::new();
        brp.extend_from_slice(&img.raw().to_le_bytes());
        brp.extend_from_slice(&[10u8, 10, 10, 255]); // dark clear
        brp.extend_from_slice(&0u32.to_le_bytes());   // flags (CLEAR)
        fb.push(FrameOp::BeginRenderPass, &brp).unwrap();
        fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
        let mut draw = Vec::new(); // DrawCmd: vcount, icount, fvert, finst
        draw.extend_from_slice(&3u32.to_le_bytes());
        draw.extend_from_slice(&1u32.to_le_bytes());
        draw.extend_from_slice(&0u32.to_le_bytes());
        draw.extend_from_slice(&0u32.to_le_bytes());
        fb.push(FrameOp::Draw, &draw).unwrap();
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
        let mut cib = Vec::new();
        cib.extend_from_slice(&img.raw().to_le_bytes());
        cib.extend_from_slice(&buf.raw().to_le_bytes());
        cib.extend_from_slice(&0u32.to_le_bytes());
        cib.extend_from_slice(&1u32.to_le_bytes());
        let mut region = vec![0u8; 56];
        region[44..48].copy_from_slice(&W.to_le_bytes());
        region[48..52].copy_from_slice(&H.to_le_bytes());
        region[52..56].copy_from_slice(&1u32.to_le_bytes());
        cib.extend_from_slice(&region);
        fb.push(FrameOp::CopyImgToBuf, &cib).unwrap();

        let fid = ResourceId::new(IdNamespace::IcdRuntime, 0x71);
        assert!(be.submit_frame(fid, 1, fb.as_bytes()));

        let px = be.buffer_read_bytes(buf, 0, (W * H * 4) as u64).expect("readback");
        let i = ((H as usize / 2) * W as usize + W as usize / 2) * 4;
        // Green triangle (~[51,217,77,255]) over the dark clear.
        assert!(px[i] < 90 && px[i + 1] > 180 && px[i + 2] < 110 && px[i + 3] == 255,
            "centre should be the drawn (green) triangle, got {:?}", &px[i..i + 4]);
    }

    #[test]
    fn checked_buffer_range_rejects_overflow_and_oob() {
        assert_eq!(checked_buffer_range(4, 8, 16), Ok(4));
        assert!(checked_buffer_range(u64::MAX - 2, 8, 1024).is_err());
        assert!(checked_buffer_range(12, 8, 16).is_err());
        assert!(checked_buffer_range(0, (isize::MAX as u64) + 1, u64::MAX).is_err());
    }
}
