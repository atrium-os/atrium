//! Canonical Atrium GPU ABI **v2** binding — ioctl group `'A'` (GPU) + `'D'`
//! (display), per `docs/spec/gpu-abi-reconciliation.md`.
//!
//! This is the surface every backend converges to (the from-scratch
//! `atrium-gpu-amd` driver — run against the gpusim functional model — today;
//! virtio and Carillon later). It supersedes the older handle-based `'G'`
//! binding in `lib.rs`. The model here is:
//!
//!   * Every kernel object is an fd: the device (`/dev/atrium-gpu0`), each VM
//!     ([`Vm`]), buffer object ([`Bo`]) and timeline syncobj ([`Syncobj`]).
//!   * **Bind apart from create**: [`Vm::alloc`] allocates a BO then binds it
//!     into the VM's GPU-VA space; submissions reference the bound VA.
//!   * **Opaque PM4-ring submit**: the caller lays a command ring into a BO and
//!     submits it on an engine; the ring bytes are vendor-opaque.
//!   * **Timeline syncobjs are themselves kqueue-able**: the fd is
//!     `EVFILT_READ`-able once the counter reaches the registered threshold —
//!     no separate eventfd (a v2 amendment from the working implementation).
//!   * **Display is decoupled** (`/dev/atrium-display0`, display ABI v2): a
//!     scanout buffer crosses GPU→display as its BO fd in a [`Display::commit`],
//!     with optional in/out fences. Userspace never sees a VRAM address.
//!
//! All ioctls are issued on the device fd; `vm`/`bo`/`syncobj` fds travel as
//! integers inside the request structs (and own their lifetime via the fd).

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI32, Ordering};

use libc::{c_int, c_void, ioctl};

// ---------------------------------------------------------------------------
// ioctl encoding (FreeBSD <sys/ioccom.h>)
// ---------------------------------------------------------------------------

const IOC_VOID: u64 = 0x2000_0000;
const IOC_OUT: u64 = 0x4000_0000;
const IOC_IN: u64 = 0x8000_0000;
const IOC_INOUT: u64 = IOC_OUT | IOC_IN;

const fn ioc(dir: u64, group: u8, num: u64, size: usize) -> u64 {
    dir | (((size as u64) & 0x1fff) << 16) | ((group as u64) << 8) | num
}
const fn iow(group: u8, num: u64, size: usize) -> u64 { ioc(IOC_IN, group, num, size) }
const fn ior(group: u8, num: u64, size: usize) -> u64 { ioc(IOC_OUT, group, num, size) }
const fn iowr(group: u8, num: u64, size: usize) -> u64 { ioc(IOC_INOUT, group, num, size) }
/* _IO: void — must carry IOC_VOID like the kernel's _IO(), else the encoded
 * command never matches the handler (ENOTTY). */
const fn io(group: u8, num: u64) -> u64 { IOC_VOID | ((group as u64) << 8) | num }

const G: u8 = b'A'; // GPU ioctl group
const D: u8 = b'D'; // display ioctl group

// ---------------------------------------------------------------------------
// request structs (mirror atrium-gpu-amd/atrium_gpu_amd_abi.h + atrium_display_abi.h)
// ---------------------------------------------------------------------------

/// BO placement: device VRAM (else System/GTT).
pub const BO_VRAM: u32 = 0x1;
/// Request CPU mmap access (required on VRAM BOs to mmap through BAR0).
pub const BO_CPU_ACCESS: u32 = 0x2;
/// GFX12 inline DCC compressed VRAM BO (requires `BO_VRAM`, incompatible with `BO_CPU_ACCESS`).
pub const BO_DCC: u32 = 0x4;
pub const ENGINE_GFX: u32 = 0;
pub const ENGINE_COMPUTE: u32 = 1;

pub const CLIENT_ALLOW_USER_QUEUES: u32 = 0x1;
pub const CLIENT_ALLOW_PERF: u32 = 0x2;
/// `client_open_owned`'s `owner_uid` is set (atrium_gpu_amd_abi.h).
pub const CLIENT_OWNER_UID: u32 = 0x4;
/// Compositor-only CRITICAL priority capability (kernel enforces `compositor_lease`).
pub const CLIENT_COMPOSITOR: u32 = 0x8;
/// CAP_FEATURES_V1 bits a broker checks before minting for apps.
pub const FEAT_RESET_CHARGED: u32 = 1 << 5;
pub const FEAT_ACCOUNT_PER_JAIL: u32 = 1 << 6;
/// GPU caches carry no data between clients or from the CPU (rdna2 only so far).
pub const FEAT_CACHE_ISOLATED: u32 = 1 << 7;

pub const BOQ_SEALED: u32 = 0x1;
pub const BOQ_LOST: u32 = 0x2;
pub const BOQ_SCANOUT: u32 = 0x4;
pub const BOQ_CPU_ACCESS: u32 = 0x8;
pub const BOQ_IMPORTED: u32 = 0x10;

pub const QFAM_USER_MODE: u32 = 0x1;
pub const QFAM_TIMESTAMPS: u32 = 0x2;
pub const QFAM_PREEMPT_MID: u32 = 0x4;

// PM4 type-3 header + the one opcode the offset-model scanout path needs:
// IT_DMA_DATA (CP DMA copy, memory<->memory) to blit a System staging BO into
// the VRAM scanout BO (VRAM is GPU-only; only VRAM is scannable).
const IT_DMA_DATA: u32 = 0x50;
// RELEASE_MEM end-of-pipe with an interrupt: the kernel signals a submit's
// syncobj from that interrupt, so a ring that should signal must end with one.
const IT_RELEASE_MEM: u32 = 0x49;
fn pm4_type3(opcode: u32, body_dwords: u32) -> u32 {
    (3 << 30) | (((body_dwords - 1) & 0x3fff) << 16) | (opcode << 8)
}

#[repr(C)]
#[derive(Default)]
struct BoAlloc { size: u64, bo_fd: u32, flags: u32 }
#[repr(C)]
#[derive(Default)]
struct BoXfer { offset: u64, len: u64, user_ptr: u64, bo_fd: u32, pad: u32 }
#[repr(C)]
#[derive(Default)]
struct VmCreate { out_fd: u32, pad: u32 }
#[repr(C)]
#[derive(Default)]
struct VmBind { va: u64, vm_fd: u32, bo_fd: u32 }
#[repr(C)]
#[derive(Default)]
struct VmBind2 { va: u64, vm_fd: u32, bo_fd: u32, flags: u32, pad: u32 }
/// `VM_BIND2` flag: map without GPU write access (canonical v3 spelling + live alias).
pub const BIND_READ_ONLY: u32 = 0x1;
pub const BIND_READONLY: u32 = BIND_READ_ONLY;
/// `VM_BIND2` flag (ABI 2.3, GPU W^X §5.4): executable PTEs; only with
/// [`BIND_READ_ONLY`].
pub const BIND_EXEC: u32 = 0x4;

/// Mandatory per-GPU isolation floor (`ATRIUM_GPU_CAP_SECURITY_FLOOR`, cap_id = 19).
pub const SEC_VM_ISOLATION: u64 = 1 << 0;
pub const SEC_GPU_WX: u64 = 1 << 1;
pub const SEC_PRIVREG_FILTER: u64 = 1 << 2;
pub const SEC_ACCOUNT_PER_JAIL: u64 = 1 << 3;
pub const SEC_RESET_CHARGED: u64 = 1 << 4;
pub const SEC_CACHE_ISOLATED: u64 = 1 << 5;
pub const SEC_LEFTOVER_CLEAN: u64 = 1 << 6;
pub const SEC_DUMMY_PAGE_FAULT: u64 = 1 << 7;
pub const SEC_BROKER_LEASE: u64 = 1 << 8;
pub const SEC_FLOOR_REQUIRED: u64 = SEC_VM_ISOLATION
    | SEC_GPU_WX
    | SEC_PRIVREG_FILTER
    | SEC_ACCOUNT_PER_JAIL
    | SEC_RESET_CHARGED
    | SEC_CACHE_ISOLATED
    | SEC_LEFTOVER_CLEAN
    | SEC_DUMMY_PAGE_FAULT
    | SEC_BROKER_LEASE;

/// ABI v3 bind/submit/telemetry/compute capability flags.
pub const BIND_FEAT_EXEC: u64 = 0x4;
pub const BIND_FEAT_UNBIND: u64 = 0x8;
pub const BIND_FEAT_DCC: u64 = 0x10;
pub const BIND_FEAT_BO_SEAL: u64 = 0x20;
pub const BIND_FEAT_EXPORT_MAP: u64 = 0x40;

pub const SUBMIT_FEAT_USER_QUEUE: u64 = 0x1;
pub const SUBMIT_FEAT_GPU_WAIT: u64 = 0x2;
pub const SUBMIT_FEAT_LONG_RUNNING: u64 = 0x4;
pub const SUBMIT_FEAT_TIMELINE_ERROR: u64 = 0x8;

pub const TELEM_FEAT_SMU_THERMAL: u64 = 0x1;
pub const TELEM_FEAT_SMU_CLOCKS: u64 = 0x2;
pub const TELEM_FEAT_SMU_POWER: u64 = 0x4;
pub const TELEM_FEAT_GPU_BUSY: u64 = 0x8;

pub const COMPUTE_FP16: u64 = 1 << 0;
pub const COMPUTE_BF16: u64 = 1 << 1;
pub const COMPUTE_FP8: u64 = 1 << 2;
pub const COMPUTE_FP64: u64 = 1 << 3;
pub const COMPUTE_WMMA: u64 = 1 << 4;
pub const COMPUTE_RT_BVH8: u64 = 1 << 5;
pub const COMPUTE_WAVE32: u64 = 1 << 6;
pub const COMPUTE_WAVE64: u64 = 1 << 7;
pub const COMPUTE_SUBGROUP: u64 = 1 << 8;

pub const PREEMPT_NONE: u32 = 0;
pub const PREEMPT_DRAW: u32 = 1;
pub const PREEMPT_WAVE: u32 = 2;
pub const PREEMPT_INSTRUCTION: u32 = 3;

pub const THERMAL_NOMINAL: u32 = 0;
pub const THERMAL_WARM: u32 = 1;
pub const THERMAL_THROTTLING: u32 = 2;
pub const THERMAL_CRITICAL: u32 = 3;

pub const THROTTLE_THERMAL: u32 = 0x1;
pub const THROTTLE_POWER: u32 = 0x2;
pub const THROTTLE_CURRENT: u32 = 0x4;
pub const THROTTLE_OTHER: u32 = 0x8;

pub const VCN_CODEC_H264: u32 = 1;
pub const VCN_CODEC_HEVC: u32 = 2;
pub const VCN_CODEC_VP9: u32 = 3;
pub const VCN_CODEC_AV1: u32 = 4;
pub const VCN_FLAG_10BIT: u32 = 0x1;
pub const VCN_FLAG_ENCODE: u32 = 0x2;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockInfo {
    pub timestamp_hz: u64,
    pub timestamp_valid_bits: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreemptionInfo {
    pub family_id: u32,
    pub granularity: u32,
    pub worst_case_ns: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwComputeCaps {
    pub feature_flags: u64,
    pub cu_count: u32,
    pub lds_bytes_per_cu: u32,
    pub max_workgroup_size: u32,
    pub max_vgprs_per_thread: u32,
    pub preferred_wave_size: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct VcnCodecInfo {
    pub codec: u32,
    pub flags: u32,
    pub max_width: u32,
    pub max_height: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct CapsQueryV3 {
    struct_size: u32,
    flags: u32,
    out_caps_ptr: u64,
    out_caps_size: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TelemetryV3 {
    pub struct_size: u32,
    pub flags: u32,
    pub out_sample_ns: u64,
    pub out_busy_ns: u64,
    pub out_thermal_tier: u32,
    pub out_throttle_mask: u32,
    pub out_gfx_mhz: u32,
    pub out_mem_mhz: u32,
    pub out_power_mw: u32,
    pub out_temp_edge_mc: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockCalibrate {
    pub struct_size: u32,
    pub flags: u32,
    pub out_gpu_timestamp: u64,
    pub out_cpu_ns: u64,
    pub out_max_deviation_ns: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct VcnEncFeedback {
    pub status: u32,
    pub encoded_bytes: u32,
    pub reserved: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct VcnSubmit {
    pub struct_size: u32,
    pub flags: u32,
    pub codec: u32,
    pub profile: u32,
    pub width: u32,
    pub height: u32,
    pub bitstream_bo_fd: i32,
    pub bitstream_offset: u32,
    pub bitstream_size: u32,
    pub surface_bo_fd: i32,
    pub surface_luma_offset: u32,
    pub surface_chroma_offset: u32,
    pub surface_pitch: u32,
    pub ref_count: u32,
    pub ref_bo_fds_ptr: u64,
    pub params_ptr: u64,
    pub params_size: u32,
    pub feedback_bo_fd: i32,
    pub feedback_offset: u32,
    pub in_fence_fd: i32,
    pub out_fence_fd: i32,
    pub _pad: u32,
    pub in_fence_value: u64,
    pub out_fence_value: u64,
    pub out_seqno: u64,
}

// Display ABI 3.2 ('D', 73..74) structs & constants (include/atrium/display_abi_v3.h)
pub const DISPLAY_FORMAT_RGBA16F: u32 = 2;
pub const DISPLAY_FORMAT_NV12: u32 = 3;
pub const DISPLAY_FORMAT_P010: u32 = 4;

pub const DISPLAY_MODIFIER_AMD_GFX10_64K_R_X: u64 = 1;
pub const DISPLAY_MODIFIER_AMD_GFX12_64K_R_X: u64 = 2;
pub const DISPLAY_MODIFIER_AMD_GFX12_DCC: u64 = 3;

pub const FAULT_BAD_MODIFIER: u32 = 12;
pub const FAULT_BAD_PLANE: u32 = 13;
pub const FAULT_BAD_CROP: u32 = 14;
pub const FAULT_UNSEALED_SHARE: u32 = 15;

pub const DISPLAY_PLANE_PRIMARY: u32 = 0;
pub const DISPLAY_PLANE_OVERLAY: u32 = 1;
pub const DISPLAY_PLANE_CURSOR: u32 = 2;

pub const DISPLAY_PLANE_DISABLE: u32 = 0x1;
pub const DISPLAY_PLANE_SHARE_FD: u32 = 0x2;
pub const DISPLAY_PLANE_PREMULTIPLIED: u32 = 0x4;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayPlaneInfo {
    pub plane_id: u32,
    pub output: u32,
    pub kind: u32,
    pub format_mask: u32,
    pub modifier_mask: u64,
    pub max_width: u32,
    pub max_height: u32,
    pub flags: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayPlanes {
    pub struct_size: u32,
    pub flags: u32,
    pub output: u32,
    pub capacity: u32,
    pub out_count: u32,
    pub _pad: u32,
    pub out_planes_ptr: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayPlaneCommit {
    pub plane_id: u32,
    pub flags: u32,
    pub format: u32,
    pub color_space: u32,
    pub fd: i32,
    pub pitch: u32,
    pub chroma_pitch: u32,
    pub alpha_u16: u32,
    pub luma_offset: u64,
    pub chroma_offset: u64,
    pub modifier: u64,
    pub src_x_fp16: u32,
    pub src_y_fp16: u32,
    pub src_w_fp16: u32,
    pub src_h_fp16: u32,
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_w: u32,
    pub dst_h: u32,
    pub in_fence_fd: i32,
    pub _pad: u32,
    pub in_fence_value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayCommitPlanes {
    pub struct_size: u32,
    pub flags: u32,
    pub output: u32,
    pub plane_count: u32,
    pub planes_ptr: u64,
    pub out_fence_fd: i32,
    pub out_failed_plane: u32,
    pub out_fence_value: u64,
    pub out_fault: u32,
    pub _pad: u32,
}

/// `VM_UNBIND` ('A',28, driver ABI rev 5): take a BO's mapping out of one VM.
#[repr(C)]
#[derive(Default)]
struct VmUnbind { vm_fd: u32, bo_fd: u32, flags: u32, pad: u32 }
/// `QUEUE_CREATE` (on a VM fd) and `QUEUE_SUBMIT` (on a queue fd): GPU ABI
/// v2 §5.5/§5.9. The old ring `SUBMIT` ('A',4) is gone.
#[repr(C)]
#[derive(Default)]
struct QueueCreate { struct_size: u32, family_id: u32, priority: u32, flags: u32, out_queue_fd: i32, pad: u32 }
#[repr(C)]
#[derive(Default)]
struct SyncobjPoint { syncobj_fd: i32, pad: u32, value: u64 }
#[repr(C)]
#[derive(Default)]
struct QueueSubmit {
    struct_size: u32,
    flags: u32,
    blob_va: u64,
    blob_size: u64,
    in_dep_ptr: u64,
    in_dep_count: u32,
    deadline_ns: u32,
    out_dep_ptr: u64,
    out_dep_count: u32,
    pad2: u32,
    out_seqno: u64,
}
const QUEUE_FAMILY_COMPUTE: u32 = 0;
/// gpusim only: silicon has no gfx queue, so gfx work runs on compute there.
const QUEUE_FAMILY_GFX: u32 = 1;

/// Four-tier GPU queue priority classes (`atrium_gpu_amd_abi.h` / `game-mode.md` §6.1).
pub const PRIORITY_LOW: u32 = 0;
pub const PRIORITY_NORMAL: u32 = 1;
pub const PRIORITY_HIGH: u32 = 2;
pub const PRIORITY_CRITICAL: u32 = 3;
pub const PRIORITY_LEVELS: u32 = 4;

/// `QUEUE_CREATE` flags.
pub const QUEUE_FLAG_USER_MODE: u32 = 0x1;
pub const QUEUE_FLAG_EXPLICIT_PRIO: u32 = 0x2;
pub const QUEUE_FLAG_LONG_RUNNING: u32 = 0x4;

/// `SCHED_V2` ops (`ATRIUM_GPU_SCHED_*`, `'A'`, 91).
pub const SCHED_SET_WEIGHT: u32 = 1;
pub const SCHED_SET_PRIORITY: u32 = 2;
pub const SCHED_DEADLINE_WINDOW: u32 = 3;
pub const SCHED_WATCHDOG: u32 = 4;
pub const SCHED_RESET_BUDGET: u32 = 5;

/// `RESP_LEASE` bounds (`ATRIUM_GPU_RESP_LEASE_*`, `'A'`, 94).
pub const RESP_LEASE_MIN_MS: u32 = 5_000;
pub const RESP_LEASE_MAX_MS: u32 = 10_000;
pub const RESP_LEASE_RELEASE: u32 = 0x1;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct SchedCtl {
    struct_size: u32,
    op: u32,
    target_fd: i32,
    pad: u32,
    value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct RespLease {
    struct_size: u32,
    flags: u32,
    ttl_ms: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct VramEvict {
    struct_size: u32,
    max_priority: u32,
    target_bytes: u64,
    out_freed_bytes: u64,
    out_evicted_bos: u32,
    out_suspended_queues: u32,
}

/// Result of a proactive `ATRIUM_GPU_IOC_VRAM_EVICT` / `VRAM_EVICT_JAIL` request (Gap 5).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VramEvictStats {
    pub freed_bytes: u64,
    pub evicted_bos: u32,
    pub suspended_queues: u32,
}

/// `SCHED_JAIL` flags (`ATRIUM_GPU_SCHED_JAIL_*`, `'A'`, 97).
pub const SCHED_JAIL_RELEASE: u32 = 0x1;
pub const SCHED_JAIL_SUSPEND_OCCLUDED: u32 = 0x2;
/// Maximum entries returned by `ATRIUM_GPU_IOC_ENUM_USAGE` (`'A'`, 98).
pub const ENUM_USAGE_MAX: usize = 256;

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct SchedJail {
    struct_size: u32,
    flags: u32,
    jail_id: i32,
    priority: u32,
    weight: u32,
    ttl_ms: u32,
}

/// Per-jail GPU accounting and reset-ban record returned by `GpuCtl::enum_usage` (`'A'`, 98).
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageEntry {
    pub jail_id: i32,
    pub owner_uid: u32,
    pub vram_bytes: u64,
    pub system_bytes: u64,
    pub pinned_bytes: u64,
    pub reclaimable_bytes: u64,
    pub active_queues: u32,
    pub _pad: u32,
    pub ban_until_monotonic_ns: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct EnumUsage {
    struct_size: u32,
    flags: u32,
    entries_ptr: u64,
    capacity: u32,
    out_count: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct VramEvictJail {
    struct_size: u32,
    max_priority: u32,
    target_bytes: u64,
    out_freed_bytes: u64,
    out_evicted_bos: u32,
    out_suspended_queues: u32,
    target_jail: i32,
    pad2: u32,
}

const _: () = assert!(std::mem::size_of::<SchedJail>() == 24);
const _: () = assert!(std::mem::size_of::<UsageEntry>() == 56);
const _: () = assert!(std::mem::size_of::<EnumUsage>() == 24);
const _: () = assert!(std::mem::size_of::<VramEvict>() == 32);
const _: () = assert!(std::mem::size_of::<VramEvictJail>() == 40);
#[repr(C)]
#[derive(Default)]
struct SyncobjCreate { out_fd: u32, pad: u32 }
#[repr(C)]
#[derive(Default)]
struct Irqs { count: u64, msix_enabled: u32, pad: u32 }
#[repr(C)]
#[derive(Default)]
struct Sched {
    op: u32, arg: u32, ops: u32, bytes: u32, level: u32,
    energy_uj: u32, runs: u32, busy_us: u32, count: u32, deadline_ns: u32,
}
#[repr(C)]
#[derive(Default)]
struct SyncobjOp { value: u64, syncobj_fd: u32, pad: u32 }
#[repr(C)]
#[derive(Default)]
struct SyncobjWait { value: u64, syncobj_fd: u32, timeout_ms: u32 }
#[repr(C)]
#[derive(Default)]
struct CapsQuery { caps_ptr: u64, caps_size: u64 }

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QueueFamilyInfo {
    pub family_id: u32,
    pub engine: u32,
    pub flags: u32,
    pub priority_levels: u32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    pub vram_bytes: u64,
    pub system_bytes: u64,
    pub va_bytes: u64,
    pub max_vms: u32,
    pub max_queues: u32,
    pub max_syncobjs: u32,
    pub max_inflight: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ClientOpen {
    struct_size: u32,
    flags: u32,
    jail_id: i32,
    sched_weight: u32,
    quota: Quota,
    out_device_fd: i32,
    owner_uid: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SetQuota {
    struct_size: u32,
    jail_id: i32,
    quota: Quota,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct QueryUsage {
    struct_size: u32,
    jail_id: i32,
    out_used: Quota,
    out_limit: Quota,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct BoMmapInfo {
    struct_size: u32,
    reserved: u32,
    out_offset: u64,
    out_size: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct BoQuery {
    struct_size: u32,
    reserved: u32,
    out_size: u64,
    out_heap_index: u32,
    out_flags: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoInfo {
    pub size: u64,
    pub heap_index: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct BoSeal {
    struct_size: u32,
    flags: u32,
    wait_syncobj_fd: i32,
    pad: u32,
    wait_value: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct BoExportShare {
    struct_size: u32,
    flags: u32,
    out_share_fd: i32,
    pad: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct BoImportShare {
    struct_size: u32,
    flags: u32,
    share_fd: i32,
    out_bo_fd: i32,
}

const _: () = assert!(std::mem::size_of::<QueueFamilyInfo>() == 16);
const _: () = assert!(std::mem::size_of::<Quota>() == 40);
const _: () = assert!(std::mem::size_of::<ClientOpen>() == 64);
const _: () = assert!(std::mem::size_of::<SetQuota>() == 48);
const _: () = assert!(std::mem::size_of::<QueryUsage>() == 88);
const _: () = assert!(std::mem::size_of::<BoMmapInfo>() == 24);
const _: () = assert!(std::mem::size_of::<BoQuery>() == 24);
const _: () = assert!(std::mem::size_of::<BoSeal>() == 24);
const _: () = assert!(std::mem::size_of::<BoExportShare>() == 16);
const _: () = assert!(std::mem::size_of::<BoImportShare>() == 16);

// display
#[repr(C)]
struct DConnector {
    connected: u32,
    connector_type: u32,
    usbc_lanes: u32,
    edid_len: u32,
    edid: [u8; 128],
}
impl Default for DConnector {
    fn default() -> Self {
        // SAFETY: zeroing a `repr(C)` struct of integer/byte POD fields is well-defined.
        unsafe { std::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Mode { pub width: u32, pub height: u32, pub refresh_mhz: u32, pad: u32 }
#[repr(C)]
struct DModes { count: u32, pad: u32, modes: [Mode; 8] }
impl Default for DModes {
    fn default() -> Self {
        // SAFETY: zeroing a `repr(C)` struct of integer/POD `Mode` fields is well-defined.
        unsafe { std::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Default)]
struct DStatus { vblank_count: u64, dropped_flips: u32, tear_line: u32 }

// display ABI v2 (include/atrium/display_abi_v2.h)
#[repr(C)]
#[derive(Default)]
struct DCommit {
    struct_size: u32,
    flags: u32,
    mode_index: u32,
    format: u32,
    bo_fd: i32,
    pitch: u32,
    bo_offset: u64,
    modifier: u64,
    in_fence_fd: i32,
    out_fence_fd: i32,
    in_fence_value: u64,
    out_fence_value: u64,
    out_fault: u32,
    mode_generation: u32,
}
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeV2 {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub pixel_clock_khz: u32,
    pub flags: u32,
    pad: u32,
}
#[repr(C)]
struct DConnectorV2 {
    struct_size: u32,
    out_flags: u32,
    out_connector_type: u32,
    out_generation: u32,
    out_edid_len: u32,
    out_mode_count: u32,
    out_current_mode: u32,
    out_vrr_min_hz: u16,
    out_vrr_max_hz: u16,
    out_edid: [u8; 512],
    out_modes: [ModeV2; 16],
}
#[repr(C)]
struct DConfig { connector_type: u32, plug_mode: u32 }

// display ABI 3.0: several outputs
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DOutputInfo {
    identity: u64,
    flags: u32,
    connector_type: u32,
    generation: u32,
    width: u32,
    height: u32,
    refresh_mhz: u32,
    pixel_clock_khz: u32,
    sync_group: u32,
}
#[repr(C)]
#[derive(Default)]
struct DOutputs {
    struct_size: u32,
    out_count: u32,
    out_topology_generation: u32,
    out_bandwidth_khz: u32,
    out_bandwidth_used_khz: u32,
    _pad: u32,
    out: [DOutputInfo; 8],
}
#[repr(C)]
struct DConnectorAt { struct_size: u32, output: u32, out_identity: u64, conn: DConnectorV2 }
#[repr(C)]
#[derive(Default)]
struct DStatusAt { struct_size: u32, output: u32, status: DStatusV2 }
#[repr(C)]
#[derive(Default)]
struct DOutputCommit { output: u32, _pad: u32, c: DCommit }
#[repr(C)]
#[derive(Default)]
struct DSyncGroup {
    struct_size: u32,
    flags: u32,
    group: u32,
    members: u32,
    flip_lock: u32,
    out_failed: u32,
    out_reason: u32,
    _pad: u32,
}
#[repr(C)]
#[derive(Default)]
struct DCommitMulti {
    struct_size: u32,
    flags: u32,
    count: u32,
    out_failed: u32,
    out_reason: u32,
    _pad: u32,
    commits: u64,
}
#[repr(C)]
#[derive(Default)]
struct DStatusV2 {
    struct_size: u32,
    out_flags: u32,
    out_vblank_count: u64,
    out_flips_done: u64,
    out_dropped_flips: u32,
    out_tear_line: u32,
    out_refresh_mhz: u32,
    out_last_fault: u32,
}

/// Commit flags (`ATRIUM_DISPLAY_COMMIT_*`).
pub const COMMIT_MODESET: u32 = 0x1;
pub const COMMIT_ASYNC: u32 = 0x2;
pub const COMMIT_TEST_ONLY: u32 = 0x4;
/// (2.2) With MODESET: variable refresh across the monitor's range.
pub const COMMIT_VRR: u32 = 0x8;
/// CONNECTOR flags (`ATRIUM_DISPLAY_CONNECTOR_*`).
pub const CONNECTOR_CONNECTED: u32 = 0x1;
pub const CONNECTOR_VRR: u32 = 0x2;
pub const CONNECTOR_VRR_ACTIVE: u32 = 0x4;
/// `ATRIUM_DISPLAY_FORMAT_XRGB8888`: B,G,R,X in memory.
pub const FORMAT_XRGB8888: u32 = 0;
/// (2.3) `ATRIUM_DISPLAY_FORMAT_XRGB2101010`: LE words, B 9:0, G 19:10, R 29:20.
pub const FORMAT_XRGB2101010: u32 = 1;
/// (2.3) CONNECTOR: the monitor declares HDR / an HDR EOTF is signalled.
pub const CONNECTOR_HDR: u32 = 0x8;
pub const CONNECTOR_HDR_ACTIVE: u32 = 0x10;
/// (2.3) HDR EOTFs (`ATRIUM_DISPLAY_EOTF_*`) and colorimetries.
pub const EOTF_SDR: u32 = 0;
pub const EOTF_TRAD_HDR: u32 = 1;
pub const EOTF_PQ: u32 = 2;
pub const EOTF_HLG: u32 = 3;
pub const COLORIMETRY_DEFAULT: u32 = 0;
pub const COLORIMETRY_BT2020: u32 = 1;
const HDR_SET: u32 = 0x1;

#[repr(C)]
#[derive(Default)]
struct DHdr {
    struct_size: u32,
    flags: u32,
    eotf: u32,
    colorimetry: u32,
    primaries_x: [u16; 3],
    primaries_y: [u16; 3],
    white_x: u16,
    white_y: u16,
    max_mastering_nits: u16,
    min_mastering: u16,
    max_cll: u16,
    max_fall: u16,
    out_eotfs: u32,
    out_colorimetry: u32,
    out_max_nits: u32,
    out_max_fall_nits: u32,
    out_min_nits_x10000: u32,
    output: u32,
}

/// What the stream is signalled with (display ABI 2.3 HDR): EOTF,
/// colorimetry and CTA-861.3 static metadata type 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hdr {
    pub eotf: u32,
    pub colorimetry: u32,
    /// R, G, B chromaticity, units of 0.00002.
    pub primaries_x: [u16; 3],
    pub primaries_y: [u16; 3],
    pub white_x: u16,
    pub white_y: u16,
    pub max_mastering_nits: u16,
    /// Units of 0.0001 cd/m².
    pub min_mastering: u16,
    pub max_cll: u16,
    pub max_fall: u16,
}

impl Hdr {
    /// HDR10: PQ in BT.2020 with a D65 white point, mastered on a display of
    /// `max_mastering_nits` (0.005 cd/m² black), content light as given.
    pub fn hdr10(max_mastering_nits: u16, max_cll: u16, max_fall: u16) -> Self {
        Hdr {
            eotf: EOTF_PQ,
            colorimetry: COLORIMETRY_BT2020,
            primaries_x: [35400, 8500, 6550],
            primaries_y: [14600, 39850, 2300],
            white_x: 15635,
            white_y: 16450,
            max_mastering_nits,
            min_mastering: 50,
            max_cll,
            max_fall,
        }
    }
}

/// The monitor's HDR side, from its EDID.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HdrCaps {
    /// Bit n = EOTF n offered (SDR always).
    pub eotfs: u32,
    /// Bit n = colorimetry n offered (default always).
    pub colorimetry: u32,
    pub max_nits: u32,
    pub max_fall_nits: u32,
    pub min_nits_x10000: u32,
}
/// Display referee faults (`ATRIUM_DISPLAY_FAULT_*`).
pub const FAULT_NO_MODE: u32 = 1;
pub const FAULT_NOT_RESIDENT: u32 = 3;
pub const FAULT_TOO_SMALL: u32 = 4;
pub const FAULT_BAD_PITCH: u32 = 6;
/// STATUS flags.
pub const STATUS_COMMIT_PENDING: u32 = 0x1;
pub const STATUS_MODE_SET: u32 = 0x2;
/// A device reset may have wiped the screen; cleared when a commit made after
/// it reaches the screen (GPU ABI v2.1 §10.3).
pub const STATUS_CONTENT_LOST: u32 = 0x4;
/// kqueue fflags on the display fd: reset-only registration / reset seen.
pub const NOTE_RESET: u32 = 0x1;
/// (2.1) A monitor was plugged, unplugged or swapped.
pub const NOTE_HOTPLUG: u32 = 0x2;
/// (2.1) The monitor doesn't offer the programmed timing.
pub const FAULT_MODE_UNSUPPORTED: u32 = 8;
/// `ModeV2::flags`: the monitor's preferred mode.
pub const MODE_PREFERRED: u32 = 0x1;
/// Interim CONFIG test knob: the simulated monitors (`plug`), and unplug.
pub const PLUG_VGA: u32 = 0;
pub const PLUG_1080P: u32 = 1;
pub const PLUG_4K: u32 = 2;
pub const PLUG_DESKTOP: u32 = 3;
pub const UNPLUG: u32 = 0xffff_ffff;
/// (3.0) gpusim monitors for the other outputs: an office monitor (1440p60,
/// SDR, product 2) and a twin of the desktop monitor (another serial).
pub const PLUG_OFFICE: u32 = 4;
pub const PLUG_DESKTOP_TWIN: u32 = 5;
/// A desktop monitor of another model: as [`PLUG_DESKTOP`], but its variable
/// refresh runs 60-120 Hz.
pub const PLUG_DESKTOP_VRR60: u32 = 6;
/// (3.0) COMMIT_MULTI: turn an output off.
pub const COMMIT_OFF: u32 = 0x10;
/// (3.0) OUTPUTS flag: the output scans out a mode.
pub const OUTPUT_LIT: u32 = 0x100;
/// (3.0) Faults: the lit outputs would need more pixel rate than the engine
/// has; no such output (or named twice).
pub const FAULT_BANDWIDTH: u32 = 9;
pub const FAULT_NO_OUTPUT: u32 = 10;
/// (3.1) A sync group's outputs don't all run one timing and VRR floor.
pub const FAULT_SYNC_MISMATCH: u32 = 11;
/// (3.1) [`OutputInfo::flags`]: its timing drives its sync group.
pub const OUTPUT_SYNC_MASTER: u32 = 0x200;
/// (3.1) [`OutputInfo::flags`]: its flips land with its group's.
pub const OUTPUT_FLIP_LOCKED: u32 = 0x400;
/// (3.1) Sync groups are numbered 1..=SYNC_GROUPS.
pub const SYNC_GROUPS: u32 = 4;
/// (3.0) kqueue fflags: count output `n`'s vblanks.
pub const fn note_output(n: u32) -> u32 { 0x100 << n }
/// Interim connector type code for HDMI 2.1 (the power-on cable).
pub const CONN_HDMI21: u32 = 2;

fn open_rdwr(path: &str) -> io::Result<RawFd> {
    let c = CString::new(path).unwrap();
    // SAFETY: `c` is a valid NUL-terminated path string.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDWR) };
    if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(fd) }
}

unsafe fn call<T>(fd: RawFd, req: u64, arg: &mut T) -> io::Result<()> {
    if ioctl(fd, req as _, arg as *mut T as *mut c_void) != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Gpu — /dev/atrium-gpu0
// ---------------------------------------------------------------------------

pub struct Gpu { fd: RawFd }

/// Decoded device capabilities (the subset the TLV currently carries).
#[derive(Debug, Default, Clone)]
pub struct Caps {
    pub abi_major: u32,
    pub abi_minor: u32,
    pub vendor: String,
    pub features: u32,
    /// Per-VM GPU virtual-address window (CAP_ADDRESS_SPACE): bind VAs live in
    /// `va_base .. va_base+va_size`, `va_align`-aligned. Size allocations to this
    /// rather than discovering the limit via ENOSPC.
    pub va_base: u64,
    pub va_size: u64,
    pub va_align: u64,
    /// Device-local VRAM heap size in bytes (CAP_HEAPS, the DEVICE heap).
    pub vram_bytes: u64,
    /// CAP_BIND_FEATURES (`BIND_FEAT_*`).
    pub bind_features: u64,
    /// CAP_ISA: the instruction set family (`ISA_*`), the architecture's own
    /// revision number (0x1201 for gfx1201) and its name. Pick compilers
    /// and packet builders by this, not by the vendor string. 0 = the
    /// driver does not report one (before ABI rev 4).
    pub isa_family: u32,
    pub isa_revision: u32,
    pub isa_name: String,
    pub queue_families: Vec<QueueFamilyInfo>,
    /// ABI v3 `CAP_SUBMIT_FEATURES` (`SUBMIT_FEAT_*`).
    pub submit_features: u64,
    /// ABI v3 `CAP_TELEMETRY` (`TELEM_FEAT_*`).
    pub telemetry_features: u64,
    /// ABI v3 `CAP_LOST_GENERATION`.
    pub lost_generation: u64,
    /// ABI v3 `CAP_CLOCK` constant-rate always-on GPU refclk descriptor.
    pub clock_info: Option<ClockInfo>,
    /// ABI v3 `CAP_PREEMPTION` per-family preemption capabilities.
    pub preemption: Vec<PreemptionInfo>,
    /// ABI v3 `CAP_SECURITY_FLOOR` (`SEC_*`, `None` on pre-v3 drivers).
    pub security_floor: Option<u64>,
    /// ABI v3 `CAP_HW_COMPUTE` native compute/AI capabilities.
    pub hw_compute: Option<HwComputeCaps>,
    /// ABI v3 `CAP_VCN_CODECS` hardware video codecs.
    pub vcn_codecs: Vec<VcnCodecInfo>,
}

/// CAP_ISA families.
pub const ISA_AMD_RDNA4: u32 = 1;
pub const ISA_AMD_RDNA3: u32 = 2;
pub const ISA_INTEL_XE2: u32 = 3;
/// gfx1036 (the Ryzen 7000/9000 iGPU), revision 0x1036.
pub const ISA_AMD_RDNA2: u32 = 4;
/// CAP_BIND_FEATURES: read-only binds (`Vm::alloc_readonly`).
pub const BIND_FEAT_READ_ONLY: u64 = 0x2;

impl Gpu {
    pub fn open() -> io::Result<Self> {
        Ok(Self { fd: open_rdwr("/dev/atrium-gpu0")? })
    }

    pub fn from_owned_fd(fd: OwnedFd) -> Self {
        Self { fd: fd.into_raw_fd() }
    }

    pub fn into_owned_fd(self) -> OwnedFd {
        let fd = self.fd;
        std::mem::forget(self);
        // SAFETY: `self.fd` was owned by `Gpu`, and `mem::forget` suppresses `Drop`.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// Whether the device is the gpusim model, whose PM4 differs from the
    /// silicon's in one place we use: its RELEASE_MEM takes 6 body dwords,
    /// GFX12's takes 7 (the last INT_CTXID). A short packet on silicon wedges
    /// the CP with rptr 0 (R9700 runs 2026-11-13 and fc-b1e2ef3).
    pub fn is_gpusim(&self) -> bool {
        self.caps().is_ok_and(|c| c.vendor.contains("gpusim"))
    }

    /// What the driver reports of itself (`QUERY_CAPS` `'A', 15`, decoding both v2 & v3 TLVs).
    pub fn caps(&self) -> io::Result<Caps> {
        query_caps(self.fd)
    }

    /// Query capabilities via ABI v3 `'A', 100` (`QUERY_CAPS_V3`), falling back to `'A', 15`
    /// on pre-v3 kernels (`ENOTTY`).
    pub fn caps_v3(&self) -> io::Result<Caps> {
        query_caps_v3(self.fd)
    }

    /// Query GPU telemetry (`'A', 88`). Standard app fds receive >= 1 s quantized coarse tier
    /// and own-jail busy_ns with clocks/power/temperature zeroed.
    pub fn query_telemetry(&self) -> io::Result<TelemetryV3> {
        ioctl_query_telemetry(self.fd)
    }

    /// Read a synchronized `(gpu_timestamp, cpu_ns, max_deviation_ns)` bracket (`'A', 89`).
    pub fn clock_calibrate(&self) -> io::Result<ClockCalibrate> {
        ioctl_clock_calibrate(self.fd)
    }

    /// Create a per-process address space (VMID + page tables).
    pub fn create_vm(&self) -> io::Result<Vm<'_>> {
        let mut v = VmCreate::default();
        // SAFETY: `self.fd` is an open GPU fd and `v` matches `VmCreate`.
        unsafe { call(self.fd, iowr(G, 12, std::mem::size_of::<VmCreate>()), &mut v)? };
        Ok(Vm {
            gpu: self,
            fd: v.out_fd as RawFd,
            queues: std::array::from_fn(|_| AtomicI32::new(-1)),
        })
    }

    /// Create a timeline syncobj (its fd is kqueue-able, see [`Syncobj`]).
    pub fn create_syncobj(&self) -> io::Result<Syncobj<'_>> {
        let mut c = SyncobjCreate::default();
        // SAFETY: `self.fd` is an open GPU fd and `c` matches `SyncobjCreate`.
        unsafe { call(self.fd, iowr(G, 8, std::mem::size_of::<SyncobjCreate>()), &mut c)? };
        Ok(Syncobj { gpu: self, fd: c.out_fd as RawFd })
    }

    /// Total interrupts the device's IH ISR has serviced (GET_IRQS). The ISR
    /// bumps this on every interrupt, so with no submits in flight it rises only
    /// on vblank IRQs — the observable that the DCN-like vblank interrupt fires.
    pub fn irq_count(&self) -> io::Result<u64> {
        let mut q = Irqs::default();
        // SAFETY: `self.fd` is an open GPU fd and `q` matches `Irqs`.
        unsafe { call(self.fd, ior(G, 6, std::mem::size_of::<Irqs>()), &mut q)? };
        Ok(q.count)
    }

    pub fn query_usage(&self) -> io::Result<(Quota, Quota)> {
        let mut q = QueryUsage {
            struct_size: std::mem::size_of::<QueryUsage>() as u32,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open GPU fd and `q` matches `QueryUsage`.
        unsafe { call(self.fd, iowr(G, 67, std::mem::size_of::<QueryUsage>()), &mut q)? };
        Ok((q.out_used, q.out_limit))
    }

    pub fn import_share(&self, share_fd: RawFd) -> io::Result<OwnedFd> {
        let mut im = BoImportShare {
            struct_size: std::mem::size_of::<BoImportShare>() as u32,
            flags: 0,
            share_fd,
            out_bo_fd: -1,
        };
        // SAFETY: `self.fd` is an open GPU fd and `im` matches `BoImportShare`.
        unsafe { call(self.fd, iowr(G, 77, std::mem::size_of::<BoImportShare>()), &mut im)? };
        if im.out_bo_fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // SAFETY: kernel installed a fresh fd owned by caller.
        Ok(unsafe { OwnedFd::from_raw_fd(im.out_bo_fd) })
    }
}

impl AsRawFd for Gpu { fn as_raw_fd(&self) -> RawFd { self.fd } }
impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned by `Gpu` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}

// ---------------------------------------------------------------------------
// GpuCtl — /dev/atrium-gpu0ctl: device-wide control (reset, firmware scheduler,
// power gating). Root-only and never in a jail; the client node refuses these
// ioctls with EPERM (GPU isolation, review 2026-11-03 §A2.4).
// ---------------------------------------------------------------------------

fn read_u32_le(slice: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = slice.get(off..off.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u64_le(slice: &[u8], off: usize) -> Option<u64> {
    let bytes: [u8; 8] = slice.get(off..off.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

/// Decode a `QUERY_CAPS` / `QUERY_CAPS_V3` TLV stream safely without panicking
/// on truncated or hostile buffers. Automatically handles both 4-byte-padded
/// v2 records and 8-byte-padded ABI v3 records.
pub fn parse_caps_tlv(buf: &[u8]) -> Caps {
    let mut caps = Caps::default();
    let mut i = 0usize;
    while i + 8 <= buf.len() {
        let Some(cap_id) = read_u32_le(buf, i) else { break };
        let Some(cap_size_u32) = read_u32_le(buf, i + 4) else { break };
        let cap_size = cap_size_u32 as usize;
        let payload_start = i + 8;
        let payload_end = payload_start.saturating_add(cap_size).min(buf.len());
        let data = &buf[payload_start..payload_end];
        match cap_id {
            1 if data.len() >= 8 => {
                if let (Some(maj), Some(min)) = (read_u32_le(data, 0), read_u32_le(data, 4)) {
                    caps.abi_major = maj;
                    caps.abi_minor = min;
                }
            }
            2 => {
                let n = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                caps.vendor = String::from_utf8_lossy(&data[..n]).into_owned();
            }
            0x100 if data.len() >= 4 => {
                if let Some(f) = read_u32_le(data, 0) {
                    caps.features = f;
                }
            }
            5 if data.len() >= 24 => {
                if let (Some(b), Some(s), Some(a)) = (
                    read_u64_le(data, 0),
                    read_u64_le(data, 8),
                    read_u64_le(data, 16),
                ) {
                    caps.va_base = b;
                    caps.va_size = s;
                    caps.va_align = a;
                }
            }
            3 => {
                for h in data.chunks_exact(16) {
                    if let (Some(kind), Some(size)) = (read_u32_le(h, 0), read_u64_le(h, 8)) {
                        if kind == 0 {
                            caps.vram_bytes = size;
                        }
                    }
                }
            }
            4 => {
                for f in data.chunks_exact(16) {
                    if let (Some(fid), Some(eng), Some(fl), Some(pl)) = (
                        read_u32_le(f, 0),
                        read_u32_le(f, 4),
                        read_u32_le(f, 8),
                        read_u32_le(f, 12),
                    ) {
                        caps.queue_families.push(QueueFamilyInfo {
                            family_id: fid,
                            engine: eng,
                            flags: fl,
                            priority_levels: pl,
                        });
                    }
                }
            }
            9 if data.len() >= 8 => {
                if let Some(v) = read_u64_le(data, 0) {
                    caps.bind_features = v;
                }
            }
            10 if data.len() >= 8 => {
                if let Some(v) = read_u64_le(data, 0) {
                    caps.submit_features = v;
                }
            }
            12 if data.len() >= 8 => {
                if let Some(v) = read_u64_le(data, 0) {
                    caps.telemetry_features = v;
                }
            }
            13 if data.len() >= 8 => {
                if let Some(v) = read_u64_le(data, 0) {
                    caps.lost_generation = v;
                }
            }
            15 if data.len() >= 16 => {
                if let (Some(hz), Some(bits)) = (read_u64_le(data, 0), read_u32_le(data, 8)) {
                    caps.clock_info = Some(ClockInfo {
                        timestamp_hz: hz,
                        timestamp_valid_bits: bits,
                        _pad: 0,
                    });
                }
            }
            16 => {
                for p in data.chunks_exact(16) {
                    if let (Some(fid), Some(gran), Some(wc)) =
                        (read_u32_le(p, 0), read_u32_le(p, 4), read_u64_le(p, 8))
                    {
                        caps.preemption.push(PreemptionInfo {
                            family_id: fid,
                            granularity: gran,
                            worst_case_ns: wc,
                        });
                    }
                }
            }
            18 if data.len() >= 32 => {
                if let (Some(fam), Some(rev)) = (read_u32_le(data, 0), read_u32_le(data, 4)) {
                    caps.isa_family = fam;
                    caps.isa_revision = rev;
                    let name = &data[8..32];
                    let n = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                    caps.isa_name = String::from_utf8_lossy(&name[..n]).into_owned();
                }
            }
            19 if data.len() >= 8 => {
                caps.security_floor = read_u64_le(data, 0);
            }
            20 if data.len() >= 32 => {
                if let (
                    Some(flags),
                    Some(cu),
                    Some(lds),
                    Some(wg),
                    Some(vgpr),
                    Some(wave),
                ) = (
                    read_u64_le(data, 0),
                    read_u32_le(data, 8),
                    read_u32_le(data, 12),
                    read_u32_le(data, 16),
                    read_u32_le(data, 20),
                    read_u32_le(data, 24),
                ) {
                    caps.hw_compute = Some(HwComputeCaps {
                        feature_flags: flags,
                        cu_count: cu,
                        lds_bytes_per_cu: lds,
                        max_workgroup_size: wg,
                        max_vgprs_per_thread: vgpr,
                        preferred_wave_size: wave,
                        _pad: 0,
                    });
                }
            }
            21 => {
                for c in data.chunks_exact(16) {
                    if let (Some(codec), Some(flags), Some(mw), Some(mh)) = (
                        read_u32_le(c, 0),
                        read_u32_le(c, 4),
                        read_u32_le(c, 8),
                        read_u32_le(c, 12),
                    ) {
                        caps.vcn_codecs.push(VcnCodecInfo {
                            codec,
                            flags,
                            max_width: mw,
                            max_height: mh,
                        });
                    }
                }
            }
            _ => {}
        }
        let align = if caps.abi_major >= 3 { 8usize } else { 4usize };
        let Some(padded) = cap_size.checked_add(align - 1).map(|v| v & !(align - 1)) else {
            break;
        };
        let Some(next) = payload_start.checked_add(padded) else { break };
        if next <= i {
            break;
        }
        i = next;
    }
    caps
}

const CAPS_MAX_BYTES: usize = 64 * 1024;

/// Walk the QUERY_CAPS TLV of an open client or control descriptor.
fn query_caps(fd: RawFd) -> io::Result<Caps> {
    let mut buf = vec![0u8; 4096];
    let mut q = CapsQuery { caps_ptr: buf.as_mut_ptr() as u64, caps_size: buf.len() as u64 };
    // SAFETY: `fd` is an open GPU fd, `q` matches `CapsQuery`, and `buf` stays alive for the ioctl.
    unsafe { call(fd, iowr(G, 15, std::mem::size_of::<CapsQuery>()), &mut q)? };
    let needed = (q.caps_size as usize).min(CAPS_MAX_BYTES);
    if needed > buf.len() {
        buf.resize(needed, 0);
        q.caps_ptr = buf.as_mut_ptr() as u64;
        q.caps_size = buf.len() as u64;
        // SAFETY: `buf` is resized to `needed` bytes and stays alive for the retry ioctl.
        unsafe { call(fd, iowr(G, 15, std::mem::size_of::<CapsQuery>()), &mut q)? };
    }
    let used = (q.caps_size as usize).min(buf.len());
    buf.truncate(used);
    Ok(parse_caps_tlv(&buf))
}

fn query_caps_v3(fd: RawFd) -> io::Result<Caps> {
    let mut buf = vec![0u8; 4096];
    let mut q = CapsQueryV3 {
        struct_size: std::mem::size_of::<CapsQueryV3>() as u32,
        flags: 0,
        out_caps_ptr: buf.as_mut_ptr() as u64,
        out_caps_size: buf.len() as u64,
    };
    // SAFETY: `fd` is an open GPU fd, `q` matches `CapsQueryV3`, and `buf` stays alive for the ioctl.
    match unsafe { call(fd, iowr(G, 100, std::mem::size_of::<CapsQueryV3>()), &mut q) } {
        Ok(()) => {
            let needed = (q.out_caps_size as usize).min(CAPS_MAX_BYTES);
            if needed > buf.len() {
                buf.resize(needed, 0);
                q.out_caps_ptr = buf.as_mut_ptr() as u64;
                q.out_caps_size = buf.len() as u64;
                // SAFETY: `buf` is resized to `needed` bytes and stays alive for the retry ioctl.
                unsafe { call(fd, iowr(G, 100, std::mem::size_of::<CapsQueryV3>()), &mut q)? };
            }
            let used = (q.out_caps_size as usize).min(buf.len());
            buf.truncate(used);
            Ok(parse_caps_tlv(&buf))
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOTTY) => query_caps(fd),
        Err(e) => Err(e),
    }
}

fn ioctl_query_telemetry(fd: RawFd) -> io::Result<TelemetryV3> {
    let mut t = TelemetryV3 {
        struct_size: std::mem::size_of::<TelemetryV3>() as u32,
        ..Default::default()
    };
    // SAFETY: `fd` is an open GPU fd and `t` matches `struct atrium_gpu_telemetry_v3`.
    unsafe { call(fd, iowr(G, 88, std::mem::size_of::<TelemetryV3>()), &mut t)? };
    Ok(t)
}

fn ioctl_clock_calibrate(fd: RawFd) -> io::Result<ClockCalibrate> {
    let mut c = ClockCalibrate {
        struct_size: std::mem::size_of::<ClockCalibrate>() as u32,
        ..Default::default()
    };
    // SAFETY: `fd` is an open GPU fd and `c` matches `struct atrium_gpu_clock_calibrate`.
    unsafe { call(fd, iowr(G, 89, std::mem::size_of::<ClockCalibrate>()), &mut c)? };
    Ok(c)
}

/// Submit a typed kernel-validated VCN decode/encode command (`'A', 101`) on a VCN `queue_fd`.
pub fn vcn_submit(queue_fd: RawFd, req: &mut VcnSubmit) -> io::Result<u64> {
    req.struct_size = std::mem::size_of::<VcnSubmit>() as u32;
    // SAFETY: `queue_fd` is a VCN queue fd and `req` matches `struct atrium_gpu_vcn_submit`.
    unsafe { call(queue_fd, iowr(G, 101, std::mem::size_of::<VcnSubmit>()), req)? };
    Ok(req.out_seqno)
}

pub struct GpuCtl { fd: RawFd }

impl GpuCtl {
    pub fn open() -> io::Result<Self> {
        Self::open_path("/dev/atrium-gpu0ctl")
    }

    pub fn open_path(path: &str) -> io::Result<Self> {
        Ok(Self { fd: open_rdwr(path)? })
    }

    /// What the driver reports of itself, asked on the control node, so
    /// that nothing has to be minted to learn it. A driver whose control
    /// node does not answer returns the error.
    pub fn caps(&self) -> io::Result<Caps> {
        query_caps(self.fd)
    }

    /// Query capabilities via ABI v3 `'A', 100` with automatic fallback to `'A', 15`.
    pub fn caps_v3(&self) -> io::Result<Caps> {
        query_caps_v3(self.fd)
    }

    /// Query broker-privileged SMU telemetry (`'A', 88`, cached >= 100 ms in kernel).
    pub fn query_telemetry(&self) -> io::Result<TelemetryV3> {
        ioctl_query_telemetry(self.fd)
    }

    /// Read a synchronized GPU/CPU clock calibration bracket (`'A', 89`).
    pub fn clock_calibrate(&self) -> io::Result<ClockCalibrate> {
        ioctl_clock_calibrate(self.fd)
    }

    // --- firmware scheduler (regSCHED via the 'A' SCHED ioctl) ---

    fn sched(&self, mut s: Sched) -> io::Result<Sched> {
        // SAFETY: `self.fd` is an open control fd and `s` matches `Sched`.
        unsafe { call(self.fd, iowr(G, 25, std::mem::size_of::<Sched>()), &mut s)? };
        Ok(s)
    }
    /// Register a queue with a weight + per-round kernel; returns the queue count.
    pub fn sched_add_queue(&self, weight: u32, ops: u32, bytes: u32, level: u32) -> io::Result<u32> {
        Ok(self.sched(Sched { op: 0, arg: weight, ops, bytes, level, ..Default::default() })?.count)
    }
    /// Run `rounds` scheduling rounds (deadline-aware iff a window is set).
    pub fn sched_run(&self, rounds: u32) -> io::Result<()> {
        self.sched(Sched { op: 1, arg: rounds, ..Default::default() }).map(|_| ())
    }
    /// Query queue `q`: (runs, engine-time µs, energy µJ).
    pub fn sched_query(&self, q: u32) -> io::Result<(u32, u32, u32)> {
        let r = self.sched(Sched { op: 2, arg: q, ..Default::default() })?;
        Ok((r.runs, r.busy_us, r.energy_uj))
    }
    /// Set the deadline window (ns); 0 = deadline-blind (fair).
    pub fn sched_set_window(&self, window_ns: u32) -> io::Result<()> {
        self.sched(Sched { op: 3, arg: window_ns, ..Default::default() }).map(|_| ())
    }
    /// Stamp queue `q` with a deadline `deadline_ns` from now (0 = clear) — the
    /// frame-pacing path (a compositor's target vblank).
    pub fn sched_set_deadline(&self, q: u32, deadline_ns: u32) -> io::Result<()> {
        self.sched(Sched { op: 4, arg: q, deadline_ns, ..Default::default() }).map(|_| ())
    }

    /// Mint a jailed / unprivileged GPU device handle (`CLIENT_OPEN`).
    pub fn client_open(
        &self,
        jail_id: i32,
        flags: u32,
        sched_weight: u32,
        quota: Quota,
    ) -> io::Result<Gpu> {
        self.client_open_owned(jail_id, None, flags, sched_weight, quota)
    }

    /// `client_open` naming the person whose app it serves: a driver with
    /// `FEAT_RESET_CHARGED` charges a reset the client causes to that uid too.
    pub fn client_open_owned(
        &self,
        jail_id: i32,
        owner_uid: Option<u32>,
        flags: u32,
        sched_weight: u32,
        quota: Quota,
    ) -> io::Result<Gpu> {
        let mut co = ClientOpen {
            struct_size: std::mem::size_of::<ClientOpen>() as u32,
            flags: flags | if owner_uid.is_some() { CLIENT_OWNER_UID } else { 0 },
            jail_id,
            sched_weight,
            quota,
            out_device_fd: -1,
            owner_uid: owner_uid.unwrap_or(0),
        };
        // SAFETY: `self.fd` is an open control fd and `co` matches `ClientOpen`.
        unsafe { call(self.fd, iowr(G, 65, std::mem::size_of::<ClientOpen>()), &mut co)? };
        if co.out_device_fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // SAFETY: freshly minted device fd owned by caller.
        Ok(Gpu::from_owned_fd(unsafe { OwnedFd::from_raw_fd(co.out_device_fd) }))
    }

    /// Configure quotas for `jail_id` (`SET_QUOTA`).
    pub fn set_quota(&self, jail_id: i32, quota: Quota) -> io::Result<()> {
        let mut sq = SetQuota {
            struct_size: std::mem::size_of::<SetQuota>() as u32,
            jail_id,
            quota,
        };
        // SAFETY: `self.fd` is an open control fd and `sq` matches `SetQuota`.
        unsafe { call(self.fd, iow(G, 66, std::mem::size_of::<SetQuota>()), &mut sq) }
    }

    /// Query resource usage and effective quota limits for `jail_id` (`QUERY_USAGE`).
    pub fn query_usage(&self, jail_id: i32) -> io::Result<(Quota, Quota)> {
        let mut q = QueryUsage {
            struct_size: std::mem::size_of::<QueryUsage>() as u32,
            jail_id,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open control fd and `q` matches `QueryUsage`.
        unsafe { call(self.fd, iowr(G, 67, std::mem::size_of::<QueryUsage>()), &mut q)? };
        Ok((q.out_used, q.out_limit))
    }

    pub fn set_weight(&self, target_fd: RawFd, weight: u32) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_SET_WEIGHT, target_fd, weight as u64)
    }

    pub fn set_priority(&self, queue_fd: RawFd, priority: u32) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_SET_PRIORITY, queue_fd, priority as u64)
    }

    pub fn set_deadline_window(&self, window_ns: u64) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_DEADLINE_WINDOW, -1, window_ns)
    }

    pub fn set_watchdog(&self, queue_fd: RawFd, timeout_ns: u64) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_WATCHDOG, queue_fd, timeout_ns)
    }

    pub fn set_reset_budget(&self, count: u32, window_s: u32) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_RESET_BUDGET, -1, ((count as u64) << 32) | (window_s as u64))
    }

    pub fn acquire_resp_lease(&self, ttl_ms: u32) -> io::Result<()> {
        ioctl_resp_lease(self.fd, 0, ttl_ms)
    }

    pub fn release_resp_lease(&self) -> io::Result<()> {
        ioctl_resp_lease(self.fd, RESP_LEASE_RELEASE, 0)
    }

    pub fn vram_evict(&self, max_priority: u32, target_bytes: u64) -> io::Result<VramEvictStats> {
        ioctl_vram_evict(self.fd, max_priority, target_bytes)
    }

    /// Apply or renew a cdevpriv-scoped scheduling override for `jail_id` (`'A'`, 97).
    pub fn sched_jail(
        &self,
        jail_id: i32,
        priority: u32,
        weight: u32,
        ttl_ms: u32,
        suspend_occluded: bool,
    ) -> io::Result<()> {
        let mut req = SchedJail {
            struct_size: std::mem::size_of::<SchedJail>() as u32,
            flags: if suspend_occluded { SCHED_JAIL_SUSPEND_OCCLUDED } else { 0 },
            jail_id,
            priority,
            weight,
            ttl_ms,
        };
        // SAFETY: `self.fd` is an open control fd and `req` matches `struct atrium_gpu_sched_jail`.
        unsafe { call(self.fd, iow(G, 97, std::mem::size_of::<SchedJail>()), &mut req) }
    }

    /// Release a previously applied `SCHED_JAIL` override for `jail_id` (`'A'`, 97).
    pub fn release_sched_jail(&self, jail_id: i32) -> io::Result<()> {
        let mut req = SchedJail {
            struct_size: std::mem::size_of::<SchedJail>() as u32,
            flags: SCHED_JAIL_RELEASE,
            jail_id,
            priority: 0,
            weight: 0,
            ttl_ms: 0,
        };
        // SAFETY: `self.fd` is an open control fd and `req` matches `struct atrium_gpu_sched_jail`.
        unsafe { call(self.fd, iow(G, 97, std::mem::size_of::<SchedJail>()), &mut req) }
    }

    /// Enumerate live per-jail GPU usage and active reset-ban timestamps (`'A'`, 98).
    pub fn enum_usage(&self) -> io::Result<Vec<UsageEntry>> {
        let mut buf = vec![UsageEntry::default(); ENUM_USAGE_MAX];
        let mut req = EnumUsage {
            struct_size: std::mem::size_of::<EnumUsage>() as u32,
            flags: 0,
            entries_ptr: buf.as_mut_ptr() as u64,
            capacity: buf.len() as u32,
            out_count: 0,
        };
        // SAFETY: `self.fd` is an open control fd and `buf` holds `capacity` `UsageEntry` slots.
        unsafe { call(self.fd, iowr(G, 98, std::mem::size_of::<EnumUsage>()), &mut req)? };
        let count = (req.out_count as usize).min(buf.len());
        buf.truncate(count);
        Ok(buf)
    }

    /// Evict VRAM BOs for a specific `target_jail` (`-1` = all eligible, `'A'`, 99).
    pub fn vram_evict_jail(
        &self,
        max_priority: u32,
        target_bytes: u64,
        target_jail: i32,
    ) -> io::Result<VramEvictStats> {
        let mut req = VramEvictJail {
            struct_size: std::mem::size_of::<VramEvictJail>() as u32,
            max_priority,
            target_bytes,
            out_freed_bytes: 0,
            out_evicted_bos: 0,
            out_suspended_queues: 0,
            target_jail,
            pad2: 0,
        };
        // SAFETY: `self.fd` is an open control fd and `req` matches `struct atrium_gpu_vram_evict_jail`.
        unsafe { call(self.fd, iowr(G, 99, std::mem::size_of::<VramEvictJail>()), &mut req)? };
        Ok(VramEvictStats {
            freed_bytes: req.out_freed_bytes,
            evicted_bos: req.out_evicted_bos,
            suspended_queues: req.out_suspended_queues,
        })
    }
}

impl AsRawFd for GpuCtl { fn as_raw_fd(&self) -> RawFd { self.fd } }
impl Drop for GpuCtl {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned by `GpuCtl` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}

// ---------------------------------------------------------------------------
// GpuSched — /dev/atrium-gpu0sched: scoped compositor/Game-Mode scheduler &
// responsiveness lease control node (atrium_display=23).
// ---------------------------------------------------------------------------

pub struct GpuSched {
    fd: RawFd,
}

impl GpuSched {
    pub fn open() -> io::Result<Self> {
        let c = CString::new("/dev/atrium-gpu0sched").unwrap();
        // SAFETY: valid NUL-terminated path, O_CLOEXEC prevents leaking scoped sched fd across execve.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self { fd })
        }
    }

    pub fn set_weight(&self, target_fd: RawFd, weight: u32) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_SET_WEIGHT, target_fd, weight as u64)
    }

    pub fn set_priority(&self, queue_fd: RawFd, priority: u32) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_SET_PRIORITY, queue_fd, priority as u64)
    }

    pub fn set_deadline_window(&self, window_ns: u64) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_DEADLINE_WINDOW, -1, window_ns)
    }

    pub fn set_watchdog(&self, queue_fd: RawFd, timeout_ns: u64) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_WATCHDOG, queue_fd, timeout_ns)
    }

    pub fn set_reset_budget(&self, count: u32, window_s: u32) -> io::Result<()> {
        ioctl_sched_ctl(self.fd, SCHED_RESET_BUDGET, -1, ((count as u64) << 32) | (window_s as u64))
    }

    /// Acquire or renew a `cdevpriv`-scoped responsiveness lease (`5000..=10000 ms`).
    pub fn acquire_resp_lease(&self, ttl_ms: u32) -> io::Result<()> {
        ioctl_resp_lease(self.fd, 0, ttl_ms)
    }

    /// Explicitly release the responsiveness lease (also released automatically on drop/close).
    pub fn release_resp_lease(&self) -> io::Result<()> {
        ioctl_resp_lease(self.fd, RESP_LEASE_RELEASE, 0)
    }

    /// Proactively suspend `<= max_priority` queues and migrate non-pinned VRAM BOs to GTT.
    pub fn vram_evict(&self, max_priority: u32, target_bytes: u64) -> io::Result<VramEvictStats> {
        ioctl_vram_evict(self.fd, max_priority, target_bytes)
    }
}

impl AsRawFd for GpuSched {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl Drop for GpuSched {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned by `GpuSched` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}

fn ioctl_sched_ctl(fd: RawFd, op: u32, target_fd: RawFd, value: u64) -> io::Result<()> {
    let mut s = SchedCtl {
        struct_size: std::mem::size_of::<SchedCtl>() as u32,
        op,
        target_fd,
        pad: 0,
        value,
    };
    // SAFETY: `fd` is an open GPU control/sched fd and `s` matches `SchedCtl`.
    unsafe { call(fd, iow(G, 91, std::mem::size_of::<SchedCtl>()), &mut s) }
}

fn ioctl_resp_lease(fd: RawFd, flags: u32, ttl_ms: u32) -> io::Result<()> {
    if flags == 0 && !(RESP_LEASE_MIN_MS..=RESP_LEASE_MAX_MS).contains(&ttl_ms) {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    if flags == RESP_LEASE_RELEASE && ttl_ms != 0 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut l = RespLease {
        struct_size: std::mem::size_of::<RespLease>() as u32,
        flags,
        ttl_ms,
        pad: 0,
    };
    // SAFETY: `fd` is an open GPU control/sched fd and `l` matches `RespLease`.
    unsafe { call(fd, iow(G, 94, std::mem::size_of::<RespLease>()), &mut l) }
}

fn ioctl_vram_evict(fd: RawFd, max_priority: u32, target_bytes: u64) -> io::Result<VramEvictStats> {
    let mut ev = VramEvict {
        struct_size: std::mem::size_of::<VramEvict>() as u32,
        max_priority,
        target_bytes,
        ..Default::default()
    };
    // SAFETY: `fd` is an open GPU control/sched fd and `ev` matches `VramEvict`.
    unsafe { call(fd, iowr(G, 95, std::mem::size_of::<VramEvict>()), &mut ev)? };
    Ok(VramEvictStats {
        freed_bytes: ev.out_freed_bytes,
        evicted_bos: ev.out_evicted_bos,
        suspended_queues: ev.out_suspended_queues,
    })
}

// ---------------------------------------------------------------------------
// Vm — a per-process GPU address space
// ---------------------------------------------------------------------------

/// A VM and, made on first use, one queue fd per engine (`queues[engine]`;
/// -1 until then). Queues are closed before the VM.
pub struct Vm<'a> {
    gpu: &'a Gpu,
    fd: RawFd,
    queues: [AtomicI32; 3],
}

impl AsRawFd for Vm<'_> {
    fn as_raw_fd(&self) -> RawFd { self.fd }
}

impl<'a> Vm<'a> {
    /// The device this address space belongs to.
    pub fn gpu(&self) -> &'a Gpu { self.gpu }

    /// Allocate a BO and bind it into this VM at an auto-assigned GPU-VA.
    /// Allocate a BO mapped read-only for the GPU in this VM (`VM_BIND2`,
    /// `BIND_READONLY`): a GPU store to it is a VM fault. The CPU still fills
    /// it through [`Bo::write`]. For an app's code and constants (F6).
    pub fn alloc_readonly(&self, size: u64, flags: u32) -> io::Result<Bo<'a>> {
        let mut a = BoAlloc { size, flags, ..Default::default() };
        // SAFETY: `self.gpu.fd` is an open GPU fd and `a` matches `BoAlloc`.
        unsafe { call(self.gpu.fd, iowr(G, 0, std::mem::size_of::<BoAlloc>()), &mut a)? };
        let mut b = VmBind2 { vm_fd: self.fd as u32, bo_fd: a.bo_fd, flags: BIND_READONLY, ..Default::default() };
        // SAFETY: `self.gpu.fd`, `self.fd`, and `a.bo_fd` are open fds and `b` matches `VmBind2`.
        if let Err(e) = unsafe { call(self.gpu.fd, iowr(G, 27, std::mem::size_of::<VmBind2>()), &mut b) } {
            // SAFETY: `a.bo_fd` was returned by `BoAlloc` above and is not yet owned by a `Bo`.
            unsafe { libc::close(a.bo_fd as RawFd) };
            return Err(e);
        }
        Ok(Bo { gpu: self.gpu, fd: a.bo_fd as RawFd, gpu_va: b.va, size, unbind_vm: None })
    }

    /// Allocate a BO the GPU may execute from in this VM and never write
    /// (`BIND_READONLY | BIND_EXEC`, GPU W^X): shader code and IBs. The CPU
    /// fills it through [`Bo::write`]. A driver without `BIND_FEAT_EXEC`
    /// (EINVAL) gets a plain read-only bind, which it executes from anyway.
    pub fn alloc_exec(&self, size: u64, flags: u32) -> io::Result<Bo<'a>> {
        let mut a = BoAlloc { size, flags, ..Default::default() };
        // SAFETY: `self.gpu.fd` is an open GPU fd and `a` matches `BoAlloc`.
        unsafe { call(self.gpu.fd, iowr(G, 0, std::mem::size_of::<BoAlloc>()), &mut a)? };
        let mut va = 0;
        let mut last = None;
        for f in [BIND_READONLY | BIND_EXEC, BIND_READONLY] {
            let mut b = VmBind2 { vm_fd: self.fd as u32, bo_fd: a.bo_fd, flags: f, ..Default::default() };
            // SAFETY: `self.gpu.fd`, `self.fd`, and `a.bo_fd` are open fds and `b` matches `VmBind2`.
            match unsafe { call(self.gpu.fd, iowr(G, 27, std::mem::size_of::<VmBind2>()), &mut b) } {
                Ok(_) => {
                    va = b.va;
                    last = None;
                    break;
                }
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) && f & BIND_EXEC != 0 => last = Some(e),
                Err(e) => {
                    last = Some(e);
                    break;
                }
            }
        }
        if let Some(e) = last {
            // SAFETY: `a.bo_fd` was returned by `BoAlloc` above and is not yet owned by a `Bo`.
            unsafe { libc::close(a.bo_fd as RawFd) };
            return Err(e);
        }
        Ok(Bo { gpu: self.gpu, fd: a.bo_fd as RawFd, gpu_va: va, size, unbind_vm: None })
    }

    /// Map `bo`, which another VM of the same device allocated, into this
    /// one as well: read-only to the GPU here if `readonly` (VM_BIND2,
    /// ABI rev 3). The returned [`Bo`] holds its own fd (a dup), so either
    /// handle may be dropped first; the pages live until both are gone and
    /// no queue can still touch them.
    pub fn share(&self, bo: &Bo<'_>, readonly: bool) -> io::Result<Bo<'a>> {
        let fd = duplicate(bo.fd)?;
        let unbind_vm = duplicate(self.fd)?;
        let flags = if readonly { BIND_READONLY } else { 0 };
        let mut b = VmBind2 { vm_fd: self.fd as u32, bo_fd: fd.as_raw_fd() as u32, flags, ..Default::default() };
        // SAFETY: both descriptors stay live through the ioctl, which fills b.va.
        unsafe { call(self.gpu.fd, iowr(G, 27, std::mem::size_of::<VmBind2>()), &mut b)? };
        Ok(Bo { gpu: self.gpu, fd: fd.into_raw_fd(), gpu_va: b.va, size: bo.size, unbind_vm: Some(unbind_vm) })
    }

    pub fn alloc(&self, size: u64, flags: u32) -> io::Result<Bo<'a>> {
        let mut a = BoAlloc { size, flags, ..Default::default() };
        // SAFETY: `self.gpu.fd` is an open GPU fd and `a` matches `BoAlloc`.
        unsafe { call(self.gpu.fd, iowr(G, 0, std::mem::size_of::<BoAlloc>()), &mut a)? };
        let mut b = VmBind { va: 0, vm_fd: self.fd as u32, bo_fd: a.bo_fd };
        // SAFETY: `self.gpu.fd`, `self.fd`, and `a.bo_fd` are open fds and `b` matches `VmBind`.
        if let Err(e) = unsafe { call(self.gpu.fd, iowr(G, 13, std::mem::size_of::<VmBind>()), &mut b) } {
            // SAFETY: `a.bo_fd` was returned by `BoAlloc` above and is not yet owned by a `Bo`.
            unsafe { libc::close(a.bo_fd as RawFd) };
            return Err(e);
        }
        Ok(Bo { gpu: self.gpu, fd: a.bo_fd as RawFd, gpu_va: b.va, size, unbind_vm: None })
    }

    /// Bind a BO obtained from elsewhere — a `bo_fd` passed in via SCM_RIGHTS
    /// (BOs are `DFLAG_PASSABLE`) or `dup`'d locally — into this VM, sharing the
    /// same underlying memory. This is the cross-address-space sharing path
    /// (e.g. a compositor importing a client's buffer): the BO is independent of
    /// any VM (ABI-v2), so the same object maps into many VMs at independent
    /// GPU-VAs. On success the returned BO owns `bo_fd`. On error the caller keeps it.
    pub fn import(&self, bo_fd: RawFd, size: u64) -> io::Result<Bo<'a>> {
        self.import_with_flags(bo_fd, size, 0)
    }

    pub fn import_with_flags(&self, bo_fd: RawFd, size: u64, bind_flags: u32) -> io::Result<Bo<'a>> {
        let unbind_vm = duplicate(self.fd)?;
        let mut b = VmBind2 { vm_fd: self.fd as u32, bo_fd: bo_fd as u32, flags: bind_flags, ..Default::default() };
        // SAFETY: the ioctl validates bo_fd and writes the address into b.va.
        unsafe { call(self.gpu.fd, iowr(G, 27, std::mem::size_of::<VmBind2>()), &mut b)? };
        Ok(Bo { gpu: self.gpu, fd: bo_fd, gpu_va: b.va, size, unbind_vm: Some(unbind_vm) })
    }

    pub fn alloc_with_bind(
        &self,
        va: u64,
        size: u64,
        alloc_flags: u32,
        bind_flags: u32,
    ) -> io::Result<Bo<'a>> {
        let mut a = BoAlloc { size, flags: alloc_flags, ..Default::default() };
        // SAFETY: `self.gpu.fd` is an open GPU fd and `a` matches `BoAlloc`.
        unsafe { call(self.gpu.fd, iowr(G, 0, std::mem::size_of::<BoAlloc>()), &mut a)? };
        let mut b = VmBind2 {
            va,
            vm_fd: self.fd as u32,
            bo_fd: a.bo_fd,
            flags: bind_flags,
            pad: 0,
        };
        // SAFETY: `self.gpu.fd`, `self.fd`, and `a.bo_fd` are open fds and `b` matches `VmBind2`.
        if let Err(e) = unsafe { call(self.gpu.fd, iowr(G, 27, std::mem::size_of::<VmBind2>()), &mut b) } {
            // SAFETY: `a.bo_fd` was returned by `BoAlloc` above and is not yet owned by a `Bo`.
            unsafe { libc::close(a.bo_fd as RawFd) };
            return Err(e);
        }
        Ok(Bo { gpu: self.gpu, fd: a.bo_fd as RawFd, gpu_va: b.va, size, unbind_vm: None })
    }

    /// This VM's queue fd for `engine`, made on first use. On silicon (no
    /// gfx queue family) gfx work goes to a compute queue of its own.
    fn queue(&self, engine: u32, require_graphics: bool) -> io::Result<RawFd> {
        if engine != ENGINE_COMPUTE && engine != ENGINE_GFX {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // A strict graphics queue must never reuse a fallback compute queue.
        let slot = self
            .queues
            .get(if require_graphics { 2 } else { engine as usize })
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let q = slot.load(Ordering::Acquire);
        if q >= 0 {
            return Ok(q);
        }
        let family = if engine == ENGINE_GFX { QUEUE_FAMILY_GFX } else { QUEUE_FAMILY_COMPUTE };
        let mut c = QueueCreate { struct_size: std::mem::size_of::<QueueCreate>() as u32, family_id: family, ..Default::default() };
        let create = iowr(G, 79, std::mem::size_of::<QueueCreate>());
        // SAFETY: the ioctl initializes the queue in this VM and returns its fd.
        if let Err(e) = unsafe { call(self.fd, create, &mut c) } {
            if require_graphics || family != QUEUE_FAMILY_GFX || e.raw_os_error() != Some(libc::EINVAL) {
                return Err(e);
            }
            c = QueueCreate { struct_size: std::mem::size_of::<QueueCreate>() as u32, family_id: QUEUE_FAMILY_COMPUTE, ..Default::default() };
            // SAFETY: `self.fd` is an open VM fd and `c` matches `QueueCreate`.
            unsafe { call(self.fd, create, &mut c)? };
        }
        match slot.compare_exchange(-1, c.out_queue_fd, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Ok(c.out_queue_fd),
            Err(other) => {
                // SAFETY: `c.out_queue_fd` was just created and lost the race to populate `slot`.
                unsafe { libc::close(c.out_queue_fd) };
                Ok(other)
            }
        }
    }

    /// Return the cached queue fd for `engine` (creating it on first use).
    pub fn queue_fd(&self, engine: u32, require_graphics: bool) -> io::Result<RawFd> {
        self.queue(engine, require_graphics)
    }

    /// Create an explicit queue fd with caller-specified `priority` and `flags`.
    pub fn create_queue_fd(&self, engine: u32, priority: u32, flags: u32) -> io::Result<OwnedFd> {
        if engine != ENGINE_COMPUTE && engine != ENGINE_GFX {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let family = if engine == ENGINE_GFX { QUEUE_FAMILY_GFX } else { QUEUE_FAMILY_COMPUTE };
        let mut c = QueueCreate {
            struct_size: std::mem::size_of::<QueueCreate>() as u32,
            family_id: family,
            priority,
            flags,
            out_queue_fd: -1,
            pad: 0,
        };
        // SAFETY: `self.fd` is an open VM fd and `c` matches `QueueCreate`.
        unsafe { call(self.fd, iowr(G, 79, std::mem::size_of::<QueueCreate>()), &mut c)? };
        if c.out_queue_fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // SAFETY: freshly created queue fd owned by caller.
        Ok(unsafe { OwnedFd::from_raw_fd(c.out_queue_fd) })
    }

    /// Submit a PM4 ring (already laid into `ring`) on an engine, optionally
    /// signalling `signal` (a syncobj + value) on completion. The ring runs
    /// as a blob on this VM's queue fd for `engine`: on gpusim the submit
    /// returns once the work is queued on the engine (as the old SUBMIT
    /// did); on silicon it returns at once, so wait on `signal`.
    pub fn submit(
        &self,
        ring: &Bo<'_>,
        n_dwords: u32,
        engine: u32,
        signal: Option<(&Syncobj<'_>, u64)>,
    ) -> io::Result<()> {
        self.submit_deadline(ring, n_dwords, engine, signal, 0)
    }

    /// Submit, stamping this submit's queue with a frame `deadline_ns` (ns; 0 =
    /// none). The firmware scheduler drains queues earliest-deadline-first, so a
    /// compositor's frame beats a background hog under contention (frame-pacing).
    pub fn submit_deadline(
        &self,
        ring: &Bo<'_>,
        n_dwords: u32,
        engine: u32,
        signal: Option<(&Syncobj<'_>, u64)>,
        deadline_ns: u32,
    ) -> io::Result<()> {
        let q = self.queue(engine, false)?;
        self.submit_on(q, ring, n_dwords, signal, deadline_ns)
    }

    /// Submit only on a real graphics-family queue. A device without that
    /// family returns the driver error before the IB is submitted.
    pub fn submit_graphics(
        &self,
        ring: &Bo<'_>,
        n_dwords: u32,
        signal: (&Syncobj<'_>, u64),
    ) -> io::Result<()> {
        let q = self.queue(ENGINE_GFX, true)?;
        self.submit_on(q, ring, n_dwords, Some(signal), 0)
    }

    /// Submit on an explicit queue fd created via [`Vm::create_queue_fd`].
    pub fn submit_on_fd(
        &self,
        queue_fd: RawFd,
        ring: &Bo<'_>,
        n_dwords: u32,
        signal: Option<(&Syncobj<'_>, u64)>,
        deadline_ns: u32,
    ) -> io::Result<()> {
        self.submit_on(queue_fd, ring, n_dwords, signal, deadline_ns)
    }

    fn submit_on(
        &self,
        q: RawFd,
        ring: &Bo<'_>,
        n_dwords: u32,
        signal: Option<(&Syncobj<'_>, u64)>,
        deadline_ns: u32,
    ) -> io::Result<()> {
        let pt = signal.map(|(s, v)| SyncobjPoint { syncobj_fd: s.fd, pad: 0, value: v });
        let mut s = QueueSubmit {
            struct_size: std::mem::size_of::<QueueSubmit>() as u32,
            blob_va: ring.gpu_va,
            blob_size: n_dwords as u64 * 4,
            deadline_ns,
            out_dep_ptr: pt.as_ref().map_or(0, |p| p as *const SyncobjPoint as u64),
            out_dep_count: pt.is_some() as u32,
            ..Default::default()
        };
        // SAFETY: `q` is an open queue fd and `pt` (if `Some`) stays alive on the stack for the ioctl.
        unsafe { call(q, iowr(G, 83, std::mem::size_of::<QueueSubmit>()), &mut s) }
    }

    pub fn submit_multi(
        &self,
        ring: &Bo<'_>,
        n_dwords: u32,
        engine: u32,
        require_graphics: bool,
        in_deps: &[(&Syncobj<'_>, u64)],
        out_deps: &[(&Syncobj<'_>, u64)],
        deadline_ns: u32,
    ) -> io::Result<u64> {
        let q = self.queue(engine, require_graphics)?;
        let ins: Vec<SyncobjPoint> = in_deps
            .iter()
            .map(|(s, v)| SyncobjPoint { syncobj_fd: s.fd, pad: 0, value: *v })
            .collect();
        let outs: Vec<SyncobjPoint> = out_deps
            .iter()
            .map(|(s, v)| SyncobjPoint { syncobj_fd: s.fd, pad: 0, value: *v })
            .collect();
        let mut s = QueueSubmit {
            struct_size: std::mem::size_of::<QueueSubmit>() as u32,
            blob_va: ring.gpu_va,
            blob_size: n_dwords as u64 * 4,
            in_dep_ptr: if ins.is_empty() { 0 } else { ins.as_ptr() as u64 },
            in_dep_count: ins.len() as u32,
            deadline_ns,
            out_dep_ptr: if outs.is_empty() { 0 } else { outs.as_ptr() as u64 },
            out_dep_count: outs.len() as u32,
            ..Default::default()
        };
        // SAFETY: `q` is an open queue fd and `ins`/`outs` stay alive for the duration of the ioctl.
        unsafe { call(q, iowr(G, 83, std::mem::size_of::<QueueSubmit>()), &mut s)? };
        Ok(s.out_seqno)
    }
}

fn duplicate(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: fcntl validates fd and returns a fresh descriptor on success.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: copy is a newly allocated descriptor with no other owner.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

impl Drop for Vm<'_> {
    fn drop(&mut self) {
        for q in &self.queues {
            let fd = q.load(Ordering::Acquire);
            if fd >= 0 {
                // SAFETY: `fd` is owned by this `Vm` queue cache and closed once on drop.
                unsafe { libc::close(fd) };
            }
        }
        // SAFETY: `self.fd` is owned by `Vm` and closed once after its queue fds.
        unsafe { libc::close(self.fd) };
    }
}

// ---------------------------------------------------------------------------
// Bo — a buffer object (fd-as-handle)
// ---------------------------------------------------------------------------

pub struct Bo<'a> {
    gpu: &'a Gpu,
    fd: RawFd,
    gpu_va: u64,
    size: u64,
    /// For a BO mapped into another VM ([`Vm::share`], [`Vm::import`]): a dup of that VM's
    /// fd, to `VM_UNBIND` the mapping on drop. Otherwise the binding would hold the VM
    /// until every fd of the BO is gone, which may be later than compositor release.
    unbind_vm: Option<OwnedFd>,
}

impl<'a> Bo<'a> {
    pub fn gpu_va(&self) -> u64 { self.gpu_va }
    pub fn size(&self) -> u64 { self.size }

    /// The BO's fd — pass it via SCM_RIGHTS (or `dup`) to share this buffer with
    /// another VM/process, which binds it with [`Vm::import`]. Borrowed: this Bo
    /// keeps ownership.
    pub fn as_raw_fd(&self) -> RawFd { self.fd }

    /// Copy `data` into the BO at `offset` (System BOs; VRAM BOs are GPU-only).
    pub fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut x = BoXfer {
            offset,
            len: data.len() as u64,
            user_ptr: data.as_ptr() as u64,
            bo_fd: self.fd as u32,
            pad: 0,
        };
        // SAFETY: `self.gpu.fd` and `self.fd` are open fds and `data` stays alive for the ioctl read.
        unsafe { call(self.gpu.fd, iow(G, 1, std::mem::size_of::<BoXfer>()), &mut x) }
    }

    /// Copy `out.len()` bytes from the BO at `offset` into `out`.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let mut x = BoXfer {
            offset,
            len: out.len() as u64,
            user_ptr: out.as_mut_ptr() as u64,
            bo_fd: self.fd as u32,
            pad: 0,
        };
        // SAFETY: `self.gpu.fd` and `self.fd` are open fds and `out` is writable for `out.len()` bytes during the ioctl.
        unsafe { call(self.gpu.fd, iow(G, 2, std::mem::size_of::<BoXfer>()), &mut x) }
    }

    pub fn mmap_info(&self) -> io::Result<(u64, u64)> {
        let mut mi = BoMmapInfo {
            struct_size: std::mem::size_of::<BoMmapInfo>() as u32,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open BO fd and `mi` matches `BoMmapInfo`.
        unsafe { call(self.fd, iowr(G, 71, std::mem::size_of::<BoMmapInfo>()), &mut mi)? };
        Ok((mi.out_offset, mi.out_size))
    }

    pub fn query(&self) -> io::Result<BoInfo> {
        let mut bq = BoQuery {
            struct_size: std::mem::size_of::<BoQuery>() as u32,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open BO fd and `bq` matches `BoQuery`.
        unsafe { call(self.fd, iowr(G, 72, std::mem::size_of::<BoQuery>()), &mut bq)? };
        Ok(BoInfo {
            size: bq.out_size,
            heap_index: bq.out_heap_index,
            flags: bq.out_flags,
        })
    }

    pub fn seal(&self, wait: Option<(&Syncobj<'_>, u64)>) -> io::Result<()> {
        let mut bs = BoSeal {
            struct_size: std::mem::size_of::<BoSeal>() as u32,
            flags: 0,
            wait_syncobj_fd: wait.map_or(-1, |(s, _)| s.fd),
            pad: 0,
            wait_value: wait.map_or(0, |(_, v)| v),
        };
        // SAFETY: `self.fd` is an open BO fd and `bs` matches `BoSeal`.
        unsafe { call(self.fd, iow(G, 75, std::mem::size_of::<BoSeal>()), &mut bs) }
    }

    pub fn export_share(&self) -> io::Result<OwnedFd> {
        let mut ex = BoExportShare {
            struct_size: std::mem::size_of::<BoExportShare>() as u32,
            flags: 0,
            out_share_fd: -1,
            pad: 0,
        };
        // SAFETY: `self.fd` is an open BO fd and `ex` matches `BoExportShare`.
        unsafe { call(self.fd, iowr(G, 76, std::mem::size_of::<BoExportShare>()), &mut ex)? };
        if ex.out_share_fd < 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        // SAFETY: kernel installed a fresh share fd owned by caller.
        Ok(unsafe { OwnedFd::from_raw_fd(ex.out_share_fd) })
    }

    /// A map fd of this BO (`BO_EXPORT_MAP`, BOs allocated with
    /// [`BO_EXPORTABLE`] only): it mmaps read and write (never exec), refuses
    /// every ioctl, and its mappings keep the pages until their last unmap.
    pub fn export_map(&self) -> io::Result<std::os::fd::OwnedFd> {
        let mut a = ExportMap { struct_size: std::mem::size_of::<ExportMap>() as u32, ..Default::default() };
        // SAFETY: `self.fd` is this BO's open fd and `a` matches the kernel's
        // `struct atrium_gpu_bo_export_map`.
        unsafe { call(self.fd, iowr(G, 96, std::mem::size_of::<ExportMap>()), &mut a)? };
        // SAFETY: on success the kernel installed a fresh fd that we now own.
        Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(a.out_map_fd) })
    }

    /// Map this BO into CPU address space (System BOs, or `BO_VRAM | BO_CPU_ACCESS`).
    /// The returned `MappedBo` outlives `Bo` cleanly (kernel refcounts the backing).
    pub fn mmap(&self, writable: bool) -> io::Result<MappedBo> {
        let (off, len) = self.mmap_info()?;
        let prot = if writable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ
        };
        // SAFETY: valid file descriptor, length > 0, page-aligned offset from BO_MMAP_INFO.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len as usize,
                prot,
                libc::MAP_SHARED,
                self.fd,
                off as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(MappedBo {
            ptr: ptr as *mut u8,
            len: len as usize,
            logical_len: self.size as usize,
        })
    }
}

/// `BoAlloc` flag: the BO may be exported (a share fd or a map fd). Fixed at
/// allocation; memory an executor trusts is never allocated with it.
pub const BO_EXPORTABLE: u32 = 0x8;

/// RAII CPU mapping of a [`Bo`].
pub struct MappedBo {
    ptr: *mut u8,
    len: usize,
    logical_len: usize,
}

// SAFETY: `MappedBo` uniquely owns its `mmap` range until `Drop`; shared `&[u8]`/`&mut [u8]` follow Rust aliasing rules.
unsafe impl Send for MappedBo {}
// SAFETY: `MappedBo` exposes only `&[u8]` on `&self` and `&mut [u8]` on `&mut self`.
unsafe impl Sync for MappedBo {}

impl MappedBo {
    pub fn as_ptr(&self) -> *const u8 { self.ptr }
    pub fn as_mut_ptr(&mut self) -> *mut u8 { self.ptr }
    pub fn len(&self) -> usize { self.logical_len }
    pub fn mapped_len(&self) -> usize { self.len }
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: valid shared mmap of `len >= logical_len` bytes until Drop unmaps it.
        unsafe { std::slice::from_raw_parts(self.ptr, self.logical_len) }
    }
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: valid writable shared mmap until Drop unmaps it.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.logical_len) }
    }
    /// Copies `dst.len()` bytes from `offset` into `dst`, or returns false
    /// when that runs past the mapping. No reference into the mapping is
    /// made, so this holds when another process may write the same pages.
    pub fn copy_out(&self, offset: usize, dst: &mut [u8]) -> bool {
        let Some(end) = offset.checked_add(dst.len()) else { return false };
        if end > self.logical_len {
            return false;
        }
        // SAFETY: `offset..end` lies within the mapping, live until Drop;
        // `dst` is a private buffer, so the ranges cannot overlap.
        unsafe { std::ptr::copy_nonoverlapping(self.ptr.add(offset), dst.as_mut_ptr(), dst.len()) };
        true
    }
}

impl Drop for MappedBo {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came from a successful `mmap`.
        unsafe { libc::munmap(self.ptr as *mut c_void, self.len) };
    }
}

impl Drop for Bo<'_> {
    fn drop(&mut self) {
        if let Some(vm) = &self.unbind_vm {
            // Best effort: an older driver (ENOTTY) keeps the mapping until the BO goes.
            let mut u = VmUnbind { vm_fd: vm.as_raw_fd() as u32, bo_fd: self.fd as u32, ..Default::default() };
            // SAFETY: the BO and its retained VM descriptor are live until drop completes.
            let _ = unsafe { call(self.gpu.fd, iow(G, 28, std::mem::size_of::<VmUnbind>()), &mut u) };
        }
        // SAFETY: `self.fd` is owned by `Bo` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}

// ---------------------------------------------------------------------------
// Scanout — the offset-model "CPU pixels -> onscreen" surface
// ---------------------------------------------------------------------------

/// A set of presentable framebuffers for the display.
///
/// CPU-rendered pixels can't be written into a scannable VRAM BO directly
/// (VRAM is GPU-only), so a `Scanout` owns a System **staging** BO
/// (CPU-writable via `BO_WRITE`), one or more VRAM **scanout** BOs (the only
/// kind the display can scan) and a small **ring** BO. [`Scanout::upload`]
/// copies pixels into staging, then a CP `DMA_DATA` blit moves them into one of
/// the VRAM buffers. The display is then given that buffer's BO
/// ([`Scanout::buffer`]) in a [`Display::commit`].
///
/// With two or more buffers, render into one that is not on screen: the
/// display scans one out while the next frame is copied into another.
pub struct Scanout<'a> {
    vm: &'a Vm<'a>,
    staging: Bo<'a>,
    buffers: Vec<Bo<'a>>,
    ring: Bo<'a>,
    /// The ring's end-of-pipe fence: its own BO, so the ring can be bound
    /// read-only and executable (GPU W^X) and the fence never executable.
    fence: Bo<'a>,
    size: u64,
    /// The device's RELEASE_MEM form ([`Gpu::is_gpusim`]).
    gpusim: bool,
}

impl<'a> Scanout<'a> {
    /// One VRAM buffer of `size` bytes.
    pub fn new(vm: &'a Vm<'a>, size: u64) -> io::Result<Self> {
        Self::with_buffers(vm, size, 1)
    }

    /// `n` VRAM buffers of `size` bytes each, sharing one staging BO.
    pub fn with_buffers(vm: &'a Vm<'a>, size: u64, n: usize) -> io::Result<Self> {
        let staging = vm.alloc(size, 0)?; // System: CPU-writable
        let mut buffers = Vec::with_capacity(n);
        for _ in 0..n.max(1) {
            buffers.push(vm.alloc(size, BO_VRAM)?); // VRAM: scannable
        }
        let ring = vm.alloc_exec(4096, 0)?;
        let fence = vm.alloc(4096, 0)?;
        let gpusim = vm.gpu().is_gpusim();
        Ok(Self { vm, staging, buffers, ring, fence, size, gpusim })
    }

    /// Buffer `i`, to name in a [`Display::commit`].
    pub fn buffer(&self, i: usize) -> &Bo<'a> { &self.buffers[i] }
    pub fn len(&self) -> usize { self.buffers.len() }
    pub fn is_empty(&self) -> bool { self.buffers.is_empty() }
    pub fn size(&self) -> u64 { self.size }

    /// Upload CPU `pixels` (a full frame) into buffer 0.
    pub fn update(&self, pixels: &[u8]) -> io::Result<()> {
        self.upload(0, pixels, 0, None)
    }

    /// Upload CPU `pixels` into buffer `i` with a CP DMA copy, stamped with a
    /// frame `deadline_ns` (0 = none) so the firmware scheduler serves it ahead
    /// of background GPU work. With `signal`, that syncobj reaches the value
    /// when the copy is done: pass it as the commit's in-fence.
    pub fn upload(
        &self,
        i: usize,
        pixels: &[u8],
        deadline_ns: u32,
        signal: Option<(&Syncobj<'_>, u64)>,
    ) -> io::Result<()> {
        self.upload_range(i, pixels, 0..pixels.len(), deadline_ns, signal)
    }

    /// Like [`Scanout::upload`], but only bytes `range` of `pixels` (the
    /// whole frame) go up, to the same offsets in buffer `i`; the rest of
    /// it keeps what it holds.
    pub fn upload_range(
        &self,
        i: usize,
        pixels: &[u8],
        range: std::ops::Range<usize>,
        deadline_ns: u32,
        signal: Option<(&Syncobj<'_>, u64)>,
    ) -> io::Result<()> {
        if range.start >= range.end || range.end > pixels.len() || range.end as u64 > self.size {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "upload range outside the frame"));
        }
        let off = range.start as u64;
        let pixels = &pixels[range];
        self.staging.write(off, pixels)?;
        let src = self.staging.gpu_va() + off;
        let dst = self.buffers[i].gpu_va() + off;
        let fence = self.fence.gpu_va();
        let mut words: Vec<u32> = vec![
            pm4_type3(IT_DMA_DATA, 6),
            0,
            (src & 0xffff_ffff) as u32,
            (src >> 32) as u32,
            (dst & 0xffff_ffff) as u32,
            (dst >> 32) as u32,
            pixels.len() as u32,
        ];
        if self.gpusim {
            words.extend([
                pm4_type3(IT_RELEASE_MEM, 6),
                5 << 8,                 // EOP event
                (2 << 29) | (2 << 24),  // 64-bit data, interrupt after write
                (fence & 0xffff_ffff) as u32,
                (fence >> 32) as u32,
                0x0000_0001,
                0,
            ]);
        } else {
            // GFX12: 7 body dwords, and a real end-of-pipe event
            // (CACHE_FLUSH_AND_INV_TS_EVENT, EVENT_INDEX 5, GL2 written back,
            // as Linux's gfx_v12_0_ring_emit_fence): event type 0 never
            // retires on silicon (R9700 run fc-cb77db65). No interrupt: the
            // kernel ends every submit with its own RELEASE_MEM, which
            // signals `signal`.
            words.extend([
                pm4_type3(IT_RELEASE_MEM, 7),
                1 << 22 | 1 << 21 | 3 << 25 | 5 << 8 | 0x14,
                2 << 29,                // 64-bit data, no interrupt
                (fence & 0xffff_ffff) as u32,
                (fence >> 32) as u32,
                0x0000_0001,
                0,
                0,                      // INT_CTXID
            ]);
        }
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for &w in &words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        self.ring.write(0, &bytes)?;
        self.vm.submit_deadline(&self.ring, words.len() as u32, ENGINE_GFX, signal, deadline_ns)
    }

    /// Like [`Scanout::update`], with a frame deadline.
    pub fn update_deadline(&self, pixels: &[u8], deadline_ns: u32) -> io::Result<()> {
        self.upload(0, pixels, deadline_ns, None)
    }
}

// ---------------------------------------------------------------------------
// Syncobj — a timeline (its fd is kqueue-able)
// ---------------------------------------------------------------------------

pub struct Syncobj<'a> { gpu: &'a Gpu, fd: RawFd }

impl<'a> Syncobj<'a> {
    pub fn signal(&self, value: u64) -> io::Result<()> {
        let mut o = SyncobjOp { value, syncobj_fd: self.fd as u32, pad: 0 };
        // SAFETY: `self.gpu.fd` and `self.fd` are open fds and `o` matches `SyncobjOp`.
        unsafe { call(self.gpu.fd, iow(G, 9, std::mem::size_of::<SyncobjOp>()), &mut o) }
    }
    pub fn query(&self) -> io::Result<u64> {
        let mut o = SyncobjOp { value: 0, syncobj_fd: self.fd as u32, pad: 0 };
        // SAFETY: `self.gpu.fd` and `self.fd` are open fds and `o` matches `SyncobjOp`.
        unsafe { call(self.gpu.fd, iowr(G, 10, std::mem::size_of::<SyncobjOp>()), &mut o)? };
        Ok(o.value)
    }
    pub fn wait(&self, value: u64, timeout_ms: u32) -> io::Result<()> {
        let mut w = SyncobjWait { value, syncobj_fd: self.fd as u32, timeout_ms };
        // SAFETY: `self.gpu.fd` and `self.fd` are open fds and `w` matches `SyncobjWait`.
        unsafe { call(self.gpu.fd, iow(G, 11, std::mem::size_of::<SyncobjWait>()), &mut w) }
    }
}

/// The syncobj fd is `EVFILT_READ`-able — register it on a kqueue with the wait
/// threshold in the kevent `data` field; it fires when the counter reaches it.
impl AsRawFd for Syncobj<'_> { fn as_raw_fd(&self) -> RawFd { self.fd } }
impl Drop for Syncobj<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned by `Syncobj` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}

// ---------------------------------------------------------------------------
// Display — /dev/atrium-display0 (decoupled, dma-buf-style scanout)
// ---------------------------------------------------------------------------

pub struct Display {
    fd: RawFd,
    /// Pixel format of the buffers committed (`FORMAT_*`), see [`Display::set_format`].
    format: std::cell::Cell<u32>,
}

/// [`Display::status_v2`] result.
#[derive(Debug, Clone, Copy)]
pub struct StatusV2 {
    pub flags: u32,
    pub vblank_count: u64,
    pub flips_done: u64,
    pub dropped_flips: u32,
    pub tear_line: u32,
    pub refresh_mhz: u32,
    pub last_fault: u32,
}

/// [`Display::connector_v2`] result (display ABI 2.1 CONNECTOR).
#[derive(Debug, Clone)]
pub struct ConnectorV2 {
    pub connected: bool,
    pub connector_type: u32,
    /// Hotplug generation; pass it to [`Display::modeset_at`].
    pub generation: u32,
    pub edid: Vec<u8>,
    pub modes: Vec<ModeV2>,
    /// Index in `modes` of the lit mode, if any.
    pub current: Option<usize>,
    /// The variable refresh range `(min_hz, max_hz)`, if the monitor has one.
    pub vrr: Option<(u32, u32)>,
    /// The lit mode runs with variable refresh.
    pub vrr_active: bool,
    /// (2.3) The monitor declares HDR; an HDR EOTF is being signalled.
    pub hdr: bool,
    pub hdr_active: bool,
}

/// (3.0) One output in [`Display::outputs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputInfo {
    /// The monitor's identity (0 = none): the same monitor reads the same on
    /// any output and any boot.
    pub identity: u64,
    /// `CONNECTOR_*` | [`OUTPUT_LIT`].
    pub flags: u32,
    pub connector_type: u32,
    pub generation: u32,
    /// The lit mode (0 when off) and its pixel clock.
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub pixel_clock_khz: u32,
    /// (3.1) Its [`Display::commit_sync_group`] group, 0 = none.
    pub sync_group: u32,
}

impl OutputInfo {
    pub fn connected(&self) -> bool { self.flags & CONNECTOR_CONNECTED != 0 }
    pub fn lit(&self) -> bool { self.flags & OUTPUT_LIT != 0 }
}

/// (3.0) [`Display::outputs`]: every output, one snapshot.
#[derive(Debug, Clone)]
pub struct Outputs {
    pub topology_generation: u32,
    pub bandwidth_khz: u32,
    pub bandwidth_used_khz: u32,
    pub out: Vec<OutputInfo>,
}

/// (3.0) One output's part of [`Display::commit_multi`].
pub struct OutputCommit<'b, 'a> {
    pub output: u32,
    /// [`COMMIT_MODESET`] (with [`COMMIT_VRR`]), [`COMMIT_OFF`], or 0 /
    /// [`COMMIT_ASYNC`] for a flip.
    pub flags: u32,
    pub mode_index: u32,
    pub generation: u32,
    pub bo: Option<&'b Bo<'a>>,
    pub pitch: u32,
    pub format: u32,
    pub in_fence: Option<(&'b Syncobj<'a>, u64)>,
    pub out_fence: Option<(&'b Syncobj<'a>, u64)>,
}

impl<'b, 'a> OutputCommit<'b, 'a> {
    /// Light `output` at its connector's `modes[mode_index]` with `bo` up.
    pub fn modeset(output: u32, bo: &'b Bo<'a>, mode_index: u32, generation: u32) -> Self {
        OutputCommit {
            output,
            flags: COMMIT_MODESET,
            mode_index,
            generation,
            bo: Some(bo),
            pitch: 0,
            format: FORMAT_XRGB8888,
            in_fence: None,
            out_fence: None,
        }
    }
    /// Turn `output` off.
    pub fn off(output: u32) -> Self {
        OutputCommit { flags: COMMIT_OFF, bo: None, ..Self::flip(output, None, true) }
    }
    /// Flip `output` to `bo` (vsync or at once).
    pub fn flip(output: u32, bo: Option<&'b Bo<'a>>, vsync: bool) -> Self {
        OutputCommit {
            output,
            flags: if vsync { 0 } else { COMMIT_ASYNC },
            mode_index: 0,
            generation: 0,
            bo,
            pitch: 0,
            format: FORMAT_XRGB8888,
            in_fence: None,
            out_fence: None,
        }
    }
}

/// (3.0) What [`Display::commit_multi`] made of a commit: the first output
/// (index into the slice) that could not take its part, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiResult {
    pub failed: Option<usize>,
    pub reason: u32,
}

#[derive(Debug, Clone)]
pub struct Connector {
    pub connected: bool,
    pub connector_type: u32,
    pub usbc_lanes: u32,
    pub edid: Vec<u8>,
}

impl Display {
    pub fn open() -> io::Result<Self> {
        Ok(Self { fd: open_rdwr("/dev/atrium-display0")?, format: std::cell::Cell::new(FORMAT_XRGB8888) })
    }

    pub fn connector(&self) -> io::Result<Connector> {
        let mut c = DConnector::default();
        // SAFETY: `self.fd` is an open display fd and `c` matches `DConnector`.
        unsafe { call(self.fd, ior(D, 1, std::mem::size_of::<DConnector>()), &mut c)? };
        Ok(Connector {
            connected: c.connected != 0,
            connector_type: c.connector_type,
            usbc_lanes: c.usbc_lanes,
            edid: c.edid[..(c.edid_len as usize).min(128)].to_vec(),
        })
    }

    pub fn modes(&self) -> io::Result<Vec<Mode>> {
        let mut m = DModes::default();
        // SAFETY: `self.fd` is an open display fd and `m` matches `DModes`.
        unsafe { call(self.fd, ior(D, 2, std::mem::size_of::<DModes>()), &mut m)? };
        Ok(m.modes[..(m.count as usize).min(8)].to_vec())
    }

    /// The monitor, its raw EDID and every mode it offers (display ABI 2.1).
    pub fn connector_v2(&self) -> io::Result<ConnectorV2> {
        // SAFETY: zeroing `DConnectorV2` (`repr(C)` POD fields) is well-defined.
        let mut c: DConnectorV2 = unsafe { std::mem::zeroed() };
        c.struct_size = std::mem::size_of::<DConnectorV2>() as u32;
        // SAFETY: `self.fd` is an open display fd and `c` matches `DConnectorV2`.
        unsafe { call(self.fd, iowr(D, 66, std::mem::size_of::<DConnectorV2>()), &mut c)? };
        Ok(Self::conn_v2(&c))
    }

    /// (3.0) [`Self::connector_v2`] for any output, with the monitor's identity.
    pub fn connector_at(&self, output: u32) -> io::Result<(ConnectorV2, u64)> {
        // SAFETY: zeroing `DConnectorAt` (`repr(C)` POD fields) is well-defined.
        let mut c: DConnectorAt = unsafe { std::mem::zeroed() };
        c.struct_size = std::mem::size_of::<DConnectorAt>() as u32;
        c.output = output;
        c.conn.struct_size = std::mem::size_of::<DConnectorV2>() as u32;
        // SAFETY: `self.fd` is an open display fd and `c` matches `DConnectorAt`.
        unsafe { call(self.fd, iowr(D, 69, std::mem::size_of::<DConnectorAt>()), &mut c)? };
        Ok((Self::conn_v2(&c.conn), c.out_identity))
    }

    /// (3.0) Every output at a glance.
    pub fn outputs(&self) -> io::Result<Outputs> {
        let mut v = DOutputs { struct_size: std::mem::size_of::<DOutputs>() as u32, ..Default::default() };
        // SAFETY: `self.fd` is an open display fd and `v` matches `DOutputs`.
        unsafe { call(self.fd, iowr(D, 68, std::mem::size_of::<DOutputs>()), &mut v)? };
        let n = (v.out_count as usize).min(8);
        Ok(Outputs {
            topology_generation: v.out_topology_generation,
            bandwidth_khz: v.out_bandwidth_khz,
            bandwidth_used_khz: v.out_bandwidth_used_khz,
            out: v.out[..n]
                .iter()
                .map(|o| OutputInfo {
                    identity: o.identity,
                    flags: o.flags,
                    connector_type: o.connector_type,
                    generation: o.generation,
                    width: o.width,
                    height: o.height,
                    refresh_mhz: o.refresh_mhz,
                    pixel_clock_khz: o.pixel_clock_khz,
                    sync_group: o.sync_group,
                })
                .collect(),
        })
    }

    /// (3.0) Change several outputs in one commit: atomic for mode sets and
    /// turn-offs, per output for flips. `test` checks without applying.
    pub fn commit_multi(&self, parts: &[OutputCommit<'_, '_>], test: bool) -> io::Result<MultiResult> {
        let mut oc: Vec<DOutputCommit> = parts
            .iter()
            .map(|p| {
                let (in_fd, in_v) = p.in_fence.map_or((-1, 0), |(s, v)| (s.fd, v));
                let (out_fd, out_v) = p.out_fence.map_or((-1, 0), |(s, v)| (s.fd, v));
                DOutputCommit {
                    output: p.output,
                    _pad: 0,
                    c: DCommit {
                        struct_size: std::mem::size_of::<DCommit>() as u32,
                        flags: p.flags,
                        mode_index: p.mode_index,
                        format: p.format,
                        bo_fd: p.bo.map_or(-1, |b| b.fd),
                        pitch: p.pitch,
                        in_fence_fd: in_fd,
                        out_fence_fd: out_fd,
                        in_fence_value: in_v,
                        out_fence_value: out_v,
                        mode_generation: p.generation,
                        ..Default::default()
                    },
                }
            })
            .collect();
        let mut m = DCommitMulti {
            struct_size: std::mem::size_of::<DCommitMulti>() as u32,
            flags: if test { COMMIT_TEST_ONLY } else { 0 },
            count: oc.len() as u32,
            commits: oc.as_mut_ptr() as u64,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open display fd, `m` matches `DCommitMulti`, and `oc` stays alive for the ioctl.
        unsafe { call(self.fd, iowr(D, 71, std::mem::size_of::<DCommitMulti>()), &mut m)? };
        Ok(MultiResult {
            failed: (m.out_failed != u32::MAX).then_some(m.out_failed as usize),
            reason: m.out_reason,
        })
    }

    /// (3.1) Lock outputs together for a span (fresco-span.md §5): the
    /// `members` (bit n = output n) of sync group `group` (1..=4) share
    /// one vblank clock, and the `flip_lock` ones flip together (a flip
    /// commit naming one must name all). Sets the group's whole
    /// membership; `members` 0 dissolves it. A refusal (an output dark,
    /// or at another timing) comes back as `failed` = the output.
    pub fn commit_sync_group(&self, group: u32, members: u32, flip_lock: u32) -> io::Result<MultiResult> {
        let mut g = DSyncGroup {
            struct_size: std::mem::size_of::<DSyncGroup>() as u32,
            group,
            members,
            flip_lock,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open display fd and `g` matches `DSyncGroup`.
        unsafe { call(self.fd, iowr(D, 72, std::mem::size_of::<DSyncGroup>()), &mut g)? };
        Ok(MultiResult {
            failed: (g.out_failed != u32::MAX).then_some(g.out_failed as usize),
            reason: g.out_reason,
        })
    }

    /// (3.0) [`Self::status_v2`] for any output.
    pub fn status_at(&self, output: u32) -> io::Result<StatusV2> {
        let mut st = DStatusAt { struct_size: std::mem::size_of::<DStatusAt>() as u32, output, ..Default::default() };
        st.status.struct_size = std::mem::size_of::<DStatusV2>() as u32;
        // SAFETY: `self.fd` is an open display fd and `st` matches `DStatusAt`.
        unsafe { call(self.fd, iowr(D, 70, std::mem::size_of::<DStatusAt>()), &mut st)? };
        let s = &st.status;
        Ok(StatusV2 {
            flags: s.out_flags,
            vblank_count: s.out_vblank_count,
            flips_done: s.out_flips_done,
            dropped_flips: s.out_dropped_flips,
            tear_line: s.out_tear_line,
            refresh_mhz: s.out_refresh_mhz,
            last_fault: s.out_last_fault,
        })
    }

    fn conn_v2(c: &DConnectorV2) -> ConnectorV2 {
        let n = (c.out_mode_count as usize).min(16);
        ConnectorV2 {
            connected: c.out_flags & 1 != 0,
            connector_type: c.out_connector_type,
            generation: c.out_generation,
            edid: c.out_edid[..(c.out_edid_len as usize).min(512)].to_vec(),
            modes: c.out_modes[..n].to_vec(),
            current: (c.out_current_mode as usize).lt(&n).then_some(c.out_current_mode as usize),
            vrr: (c.out_flags & CONNECTOR_VRR != 0)
                .then_some((u32::from(c.out_vrr_min_hz), u32::from(c.out_vrr_max_hz))),
            vrr_active: c.out_flags & CONNECTOR_VRR_ACTIVE != 0,
            hdr: c.out_flags & CONNECTOR_HDR != 0,
            hdr_active: c.out_flags & CONNECTOR_HDR_ACTIVE != 0,
        }
    }

    /// The pixel format of the buffers this display commits from now on
    /// (`FORMAT_XRGB8888` until set).
    pub fn set_format(&self, format: u32) { self.format.set(format); }

    fn hdr_call(&self, d: &mut DHdr) -> io::Result<HdrCaps> {
        d.struct_size = std::mem::size_of::<DHdr>() as u32;
        // SAFETY: `self.fd` is an open display fd and `d` matches `DHdr`.
        unsafe { call(self.fd, iowr(D, 67, std::mem::size_of::<DHdr>()), d)? };
        Ok(HdrCaps {
            eotfs: d.out_eotfs,
            colorimetry: d.out_colorimetry,
            max_nits: d.out_max_nits,
            max_fall_nits: d.out_max_fall_nits,
            min_nits_x10000: d.out_min_nits_x10000,
        })
    }

    /// (2.3) What is signalled now, and what the monitor offers.
    pub fn hdr(&self) -> io::Result<(Hdr, HdrCaps)> {
        self.hdr_at(0)
    }

    /// (3.0) [`Self::hdr`] for any output.
    pub fn hdr_at(&self, output: u32) -> io::Result<(Hdr, HdrCaps)> {
        let mut d = DHdr { output, ..Default::default() };
        let caps = self.hdr_call(&mut d)?;
        Ok((
            Hdr {
                eotf: d.eotf,
                colorimetry: d.colorimetry,
                primaries_x: d.primaries_x,
                primaries_y: d.primaries_y,
                white_x: d.white_x,
                white_y: d.white_y,
                max_mastering_nits: d.max_mastering_nits,
                min_mastering: d.min_mastering,
                max_cll: d.max_cll,
                max_fall: d.max_fall,
            },
            caps,
        ))
    }

    /// (2.3) Signal `h` from the next commit on (`EINVAL` if the monitor
    /// doesn't offer its EOTF or colorimetry). [`Hdr::default`] is SDR.
    pub fn set_hdr(&self, h: &Hdr) -> io::Result<HdrCaps> {
        self.set_hdr_at(0, h)
    }

    /// (3.0) [`Self::set_hdr`] for any output.
    pub fn set_hdr_at(&self, output: u32, h: &Hdr) -> io::Result<HdrCaps> {
        let mut d = DHdr {
            output,
            flags: HDR_SET,
            eotf: h.eotf,
            colorimetry: h.colorimetry,
            primaries_x: h.primaries_x,
            primaries_y: h.primaries_y,
            white_x: h.white_x,
            white_y: h.white_y,
            max_mastering_nits: h.max_mastering_nits,
            min_mastering: h.min_mastering,
            max_cll: h.max_cll,
            max_fall: h.max_fall,
            ..Default::default()
        };
        self.hdr_call(&mut d)
    }

    /// Test knob (interim CONFIG): re-plug the simulated monitor (`PLUG_*`)
    /// on a connector type, or unplug it ([`UNPLUG`]).
    pub fn sim_plug(&self, connector_type: u32, plug: u32) -> io::Result<()> {
        let mut c = DConfig { connector_type, plug_mode: plug };
        // SAFETY: `self.fd` is an open display fd and `c` matches `DConfig`.
        unsafe { call(self.fd, iow(D, 6, std::mem::size_of::<DConfig>()), &mut c) }
    }

    /// MODESET at `connector_v2().modes[index]`, checked against the hotplug
    /// `generation` it was read from (`ESTALE` if the monitor changed since;
    /// 0 skips the check). `pitch` 0 = packed.
    pub fn modeset_at(&self, bo: &Bo<'_>, index: u32, generation: u32, pitch: u32) -> io::Result<u32> {
        self.modeset_fenced(bo, index, generation, pitch, None, None)
    }

    /// [`Self::modeset_at`] with fences: the in-fence must already be
    /// signalled (`EAGAIN` otherwise); the out-fence fires with the mode lit.
    pub fn modeset_fenced(
        &self,
        bo: &Bo<'_>,
        index: u32,
        generation: u32,
        pitch: u32,
        in_fence: Option<(&Syncobj<'_>, u64)>,
        out_fence: Option<(&Syncobj<'_>, u64)>,
    ) -> io::Result<u32> {
        self.modeset_vrr(bo, index, generation, pitch, false, in_fence, out_fence)
    }

    /// [`Self::modeset_fenced`], with variable refresh on (`vrr`) or off
    /// (display ABI 2.2; `EINVAL` if the monitor has no VRR range or the
    /// mode's refresh is outside it).
    #[allow(clippy::too_many_arguments)]
    pub fn modeset_vrr(
        &self,
        bo: &Bo<'_>,
        index: u32,
        generation: u32,
        pitch: u32,
        vrr: bool,
        in_fence: Option<(&Syncobj<'_>, u64)>,
        out_fence: Option<(&Syncobj<'_>, u64)>,
    ) -> io::Result<u32> {
        let (in_fd, in_v) = in_fence.map_or((-1, 0), |(s, v)| (s.fd, v));
        let (out_fd, out_v) = out_fence.map_or((-1, 0), |(s, v)| (s.fd, v));
        let mut c = DCommit {
            struct_size: std::mem::size_of::<DCommit>() as u32,
            flags: COMMIT_MODESET | if vrr { COMMIT_VRR } else { 0 },
            mode_index: index,
            format: self.format.get(),
            bo_fd: bo.fd,
            pitch,
            in_fence_fd: in_fd,
            out_fence_fd: out_fd,
            in_fence_value: in_v,
            out_fence_value: out_v,
            mode_generation: generation,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open display fd and `c` matches `DCommit`.
        unsafe { call(self.fd, iowr(D, 64, std::mem::size_of::<DCommit>()), &mut c) }?;
        Ok(c.out_fault)
    }

    /// Put `bo` on the primary plane (display ABI v2 `COMMIT`).
    ///
    /// `flags` is a mix of [`COMMIT_MODESET`], [`COMMIT_ASYNC`] and
    /// [`COMMIT_TEST_ONLY`]; `pitch` 0 means packed. The flip waits for
    /// `in_fence` and signals `out_fence` once `bo` is on screen (which is
    /// when the previous buffer is free again). Returns the referee fault
    /// (0 = ok); an outstanding commit gives `EBUSY`.
    pub fn commit(
        &self,
        bo: &Bo<'_>,
        flags: u32,
        pitch: u32,
        in_fence: Option<(&Syncobj<'_>, u64)>,
        out_fence: Option<(&Syncobj<'_>, u64)>,
    ) -> io::Result<u32> {
        let (in_fd, in_v) = in_fence.map_or((-1, 0), |(s, v)| (s.fd, v));
        let (out_fd, out_v) = out_fence.map_or((-1, 0), |(s, v)| (s.fd, v));
        let mut c = DCommit {
            struct_size: std::mem::size_of::<DCommit>() as u32,
            flags,
            format: self.format.get(),
            bo_fd: bo.fd,
            pitch,
            in_fence_fd: in_fd,
            out_fence_fd: out_fd,
            in_fence_value: in_v,
            out_fence_value: out_v,
            ..Default::default()
        };
        // A referee fault comes back as success with out_fault set.
        // SAFETY: `self.fd` is an open display fd and `c` matches `DCommit`.
        unsafe { call(self.fd, iowr(D, 64, std::mem::size_of::<DCommit>()), &mut c) }?;
        Ok(c.out_fault)
    }

    /// Light the CRTC with `bo` on screen from the first frame.
    pub fn modeset(&self, bo: &Bo<'_>) -> io::Result<u32> {
        self.commit(bo, COMMIT_MODESET, 0, None, None)
    }

    /// Flip to `bo` (vsync = latch at the next vblank, else at once).
    pub fn flip(&self, bo: &Bo<'_>, vsync: bool) -> io::Result<u32> {
        self.commit(bo, if vsync { 0 } else { COMMIT_ASYNC }, 0, None, None)
    }

    /// Wait until no commit is outstanding (the last one reached the screen),
    /// polling STATUS. For tests and simple tools; a compositor waits on the
    /// commit's out-fence instead.
    pub fn wait_idle(&self, timeout_ms: u64) -> io::Result<()> {
        let t0 = std::time::Instant::now();
        loop {
            if self.status_v2()?.flags & STATUS_COMMIT_PENDING == 0 {
                return Ok(());
            }
            if t0.elapsed().as_millis() as u64 > timeout_ms {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "display commit still pending"));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Display ABI v2 status.
    pub fn status_v2(&self) -> io::Result<StatusV2> {
        let mut st = DStatusV2 {
            struct_size: std::mem::size_of::<DStatusV2>() as u32,
            ..Default::default()
        };
        // SAFETY: `self.fd` is an open display fd and `st` matches `DStatusV2`.
        unsafe { call(self.fd, iowr(D, 65, std::mem::size_of::<DStatusV2>()), &mut st)? };
        Ok(StatusV2 {
            flags: st.out_flags,
            vblank_count: st.out_vblank_count,
            flips_done: st.out_flips_done,
            dropped_flips: st.out_dropped_flips,
            tear_line: st.out_tear_line,
            refresh_mhz: st.out_refresh_mhz,
            last_fault: st.out_last_fault,
        })
    }

    /// (vblank_count, dropped_flips, tear_line).
    pub fn status(&self) -> io::Result<(u64, u32, u32)> {
        let mut st = DStatus::default();
        // SAFETY: `self.fd` is an open display fd and `st` matches `DStatus`.
        unsafe { call(self.fd, ior(D, 5, std::mem::size_of::<DStatus>()), &mut st)? };
        Ok((st.vblank_count, st.dropped_flips, st.tear_line))
    }
}

impl AsRawFd for Display { fn as_raw_fd(&self) -> RawFd { self.fd } }

/// A kqueue that wakes only on device resets of a [`Display`] (registered with
/// `NOTE_RESET`, so vblanks never wake it). Borrows the display's fd: keep the
/// `Display` open for as long as this is used.
pub struct ResetWatch { kq: RawFd }

/// What [`EventWatch::wait`] saw since the last wait. `data` is the
/// generation of the last event (the reset generation or the connector
/// generation); read CONNECTOR / STATUS for both when both are set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayEvents {
    pub reset: bool,
    pub hotplug: bool,
    pub data: u64,
}

/// A kqueue that wakes on display events (`NOTE_RESET` and/or
/// `NOTE_HOTPLUG`), never on vblanks. Borrows the display's fd.
pub struct EventWatch { kq: RawFd, notes: u32 }

#[cfg(target_os = "freebsd")]
impl EventWatch {
    pub fn new(dpy: &Display, notes: u32) -> io::Result<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid before filling fields.
        let mut chg: libc::kevent = unsafe { std::mem::zeroed() };
        chg.ident = dpy.fd as libc::uintptr_t;
        chg.filter = libc::EVFILT_READ;
        chg.flags = libc::EV_ADD | libc::EV_CLEAR;
        chg.fflags = notes;
        // SAFETY: `kq` is open, `chg` is valid for 1 change entry, and no event list is passed.
        if unsafe { libc::kevent(kq, &chg, 1, std::ptr::null_mut(), 0, std::ptr::null()) } != 0 {
            let e = io::Error::last_os_error();
            // SAFETY: `kq` was opened above and is not stored on error.
            unsafe { libc::close(kq) };
            return Err(e);
        }
        Ok(Self { kq, notes })
    }

    /// Block until the next event (or `timeout`, then `None`).
    pub fn wait(&self, timeout: Option<std::time::Duration>) -> io::Result<Option<DisplayEvents>> {
        let ts = timeout.map(|t| libc::timespec {
            tv_sec: t.as_secs() as libc::time_t,
            tv_nsec: t.subsec_nanos() as libc::c_long,
        });
        let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid before kernel output.
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: `self.kq` is open, `&mut ev` holds 1 output slot, and `tsp` is null or valid `timespec`.
            let r = unsafe { libc::kevent(self.kq, std::ptr::null(), 0, &mut ev, 1, tsp) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted { continue; }
                return Err(e);
            }
            if r == 0 { return Ok(None); }
            let f = ev.fflags & self.notes;
            if f != 0 {
                return Ok(Some(DisplayEvents {
                    reset: f & NOTE_RESET != 0,
                    hotplug: f & NOTE_HOTPLUG != 0,
                    data: ev.data as u64,
                }));
            }
        }
    }
}

impl Drop for EventWatch {
    fn drop(&mut self) {
        // SAFETY: `self.kq` is owned by `EventWatch` and closed once on drop.
        unsafe { libc::close(self.kq) };
    }
}

/// (3.0) A kqueue counting the vblanks of the outputs in `outputs` (a mask
/// of [`note_output`] bits). Borrows the display's fd.
pub struct VblankWatch { kq: RawFd }

#[cfg(target_os = "freebsd")]
impl VblankWatch {
    pub fn new(dpy: &Display, outputs: u32) -> io::Result<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid before filling fields.
        let mut chg: libc::kevent = unsafe { std::mem::zeroed() };
        chg.ident = dpy.fd as libc::uintptr_t;
        chg.filter = libc::EVFILT_READ;
        chg.flags = libc::EV_ADD | libc::EV_CLEAR;
        chg.fflags = outputs;
        // SAFETY: `kq` is open, `chg` is valid for 1 change entry, and no event list is passed.
        if unsafe { libc::kevent(kq, &chg, 1, std::ptr::null_mut(), 0, std::ptr::null()) } != 0 {
            let e = io::Error::last_os_error();
            // SAFETY: `kq` was opened above and is not stored on error.
            unsafe { libc::close(kq) };
            return Err(e);
        }
        Ok(Self { kq })
    }

    /// Block until a vblank (or `timeout`, then `None`): the vblanks since the
    /// last wait, and the [`note_output`] bits of the outputs they came from.
    pub fn wait(&self, timeout: Option<std::time::Duration>) -> io::Result<Option<(u64, u32)>> {
        let ts = timeout.map(|t| libc::timespec {
            tv_sec: t.as_secs() as libc::time_t,
            tv_nsec: t.subsec_nanos() as libc::c_long,
        });
        let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid before kernel output.
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: `self.kq` is open, `&mut ev` holds 1 output slot, and `tsp` is null or valid `timespec`.
            let r = unsafe { libc::kevent(self.kq, std::ptr::null(), 0, &mut ev, 1, tsp) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted { continue; }
                return Err(e);
            }
            if r == 0 { return Ok(None); }
            return Ok(Some((ev.data as u64, ev.fflags)));
        }
    }
}

impl Drop for VblankWatch {
    fn drop(&mut self) {
        // SAFETY: `self.kq` is owned by `VblankWatch` and closed once on drop.
        unsafe { libc::close(self.kq) };
    }
}

#[cfg(target_os = "freebsd")]
impl ResetWatch {
    pub fn new(dpy: &Display) -> io::Result<Self> {
        // SAFETY: `kqueue()` takes no arguments and returns a new fd or -1.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid before filling fields.
        let mut chg: libc::kevent = unsafe { std::mem::zeroed() };
        chg.ident = dpy.fd as libc::uintptr_t;
        chg.filter = libc::EVFILT_READ;
        chg.flags = libc::EV_ADD | libc::EV_CLEAR;
        chg.fflags = NOTE_RESET;
        // SAFETY: `kq` is open, `chg` is valid for 1 change entry, and no event list is passed.
        if unsafe { libc::kevent(kq, &chg, 1, std::ptr::null_mut(), 0, std::ptr::null()) } != 0 {
            let e = io::Error::last_os_error();
            // SAFETY: `kq` was opened above and is not stored on error.
            unsafe { libc::close(kq) };
            return Err(e);
        }
        Ok(Self { kq })
    }

    /// Block until the next device reset (or `timeout`, if given); returns the
    /// device's reset generation, or None on timeout.
    pub fn wait(&self, timeout: Option<std::time::Duration>) -> io::Result<Option<u64>> {
        let ts = timeout.map(|t| libc::timespec {
            tv_sec: t.as_secs() as libc::time_t,
            tv_nsec: t.subsec_nanos() as libc::c_long,
        });
        let tsp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
        // SAFETY: `libc::kevent` is a plain C struct; zero-initialization is valid before kernel output.
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: `self.kq` is open, `&mut ev` holds 1 output slot, and `tsp` is null or valid `timespec`.
            let r = unsafe { libc::kevent(self.kq, std::ptr::null(), 0, &mut ev, 1, tsp) };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted { continue; }
                return Err(e);
            }
            if r == 0 { return Ok(None); }
            if ev.fflags & NOTE_RESET != 0 { return Ok(Some(ev.data as u64)); }
        }
    }
}

impl Drop for ResetWatch {
    fn drop(&mut self) {
        // SAFETY: `self.kq` is owned by `ResetWatch` and closed once on drop.
        unsafe { libc::close(self.kq) };
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is owned by `Display` and closed once on drop.
        unsafe { libc::close(self.fd) };
    }
}

/// GPU reset (`_IO('A',16)`) — exposed for harness/recovery paths.
pub fn gpu_reset(ctl: &GpuCtl) -> io::Result<()> {
    // SAFETY: `ctl.fd` is an open control fd and `_IO('A', 16)` takes no pointer argument.
    let r = unsafe { ioctl(ctl.fd, io(G, 16) as _, 0 as c_int) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// `struct atrium_gpu_bo_export_map` (`BO_EXPORT_MAP`).
#[repr(C)]
#[derive(Default)]
struct ExportMap {
    struct_size: u32,
    flags: u32,
    out_map_fd: i32,
    _pad: u32,
}

/// Every ioctl a client makes on its device descriptor: what Capsicum
/// leaves on it. With [`CLIENT_OBJECT_IOCTLS`], and without the two of
/// [`CLIENT_IOCTLS_NOT_FILTERED_IN`], it is the `gpu-client` system call
/// class in etc/jaild.policy.toml (a test holds them together).
pub const CLIENT_DEVICE_IOCTLS: [u64; 18] = [
    iowr(G, 0, std::mem::size_of::<BoAlloc>()),
    iow(G, 1, std::mem::size_of::<BoXfer>()),
    iow(G, 2, std::mem::size_of::<BoXfer>()),
    ior(G, 6, std::mem::size_of::<Irqs>()),
    iowr(G, 8, std::mem::size_of::<SyncobjCreate>()),
    iow(G, 9, std::mem::size_of::<SyncobjOp>()),
    iowr(G, 10, std::mem::size_of::<SyncobjOp>()),
    iow(G, 11, std::mem::size_of::<SyncobjWait>()),
    iowr(G, 12, std::mem::size_of::<VmCreate>()),
    iowr(G, 13, std::mem::size_of::<VmBind>()),
    iowr(G, 15, std::mem::size_of::<CapsQuery>()),
    iowr(G, 27, std::mem::size_of::<VmBind2>()),
    iow(G, 28, std::mem::size_of::<VmUnbind>()),
    iowr(G, 67, std::mem::size_of::<QueryUsage>()),
    iowr(G, 77, std::mem::size_of::<BoImportShare>()),
    iowr(G, 88, std::mem::size_of::<TelemetryV3>()),
    iowr(G, 89, std::mem::size_of::<ClockCalibrate>()),
    iowr(G, 100, std::mem::size_of::<CapsQueryV3>()),
];

/// Client ioctls the `gpu-client` class leaves out: interrupt counts
/// (diagnostic) and the usage query, which a jailed executor never makes.
pub const CLIENT_IOCTLS_NOT_FILTERED_IN: [u64; 2] = [
    ior(G, 6, std::mem::size_of::<Irqs>()),
    iowr(G, 67, std::mem::size_of::<QueryUsage>()),
];

/// The ioctls a client makes on what the device gives it: a buffer's
/// mapping, facts, seal, share and map fd; a queue in its VM; work on that
/// queue.
pub const CLIENT_OBJECT_IOCTLS: [u64; 7] = [
    iowr(G, 71, std::mem::size_of::<BoMmapInfo>()),
    iowr(G, 72, std::mem::size_of::<BoQuery>()),
    iow(G, 75, std::mem::size_of::<BoSeal>()),
    iowr(G, 76, std::mem::size_of::<BoExportShare>()),
    iowr(G, 79, std::mem::size_of::<QueueCreate>()),
    iowr(G, 83, std::mem::size_of::<QueueSubmit>()),
    iowr(G, 96, std::mem::size_of::<ExportMap>()),
];

/// Restrict `device_fd` to client ABI ioctls and enter FreeBSD Capsicum capability mode.
#[cfg(target_os = "freebsd")]
pub fn enter_capsicum(device_fd: RawFd) -> io::Result<()> {
    unsafe extern "C" {
        fn cap_ioctls_limit(
            fd: c_int,
            cmds: *const libc::c_ulong,
            ncmds: libc::size_t,
        ) -> c_int;
        fn cap_enter() -> c_int;
    }
    let allowed = CLIENT_DEVICE_IOCTLS.map(|c| c as libc::c_ulong);
    // SAFETY: `allowed` is a valid C array of `allowed.len()` ioctl commands.
    if unsafe { cap_ioctls_limit(device_fd, allowed.as_ptr(), allowed.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: enters capability mode for the current process irreversibly.
    if unsafe { cap_enter() } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `gpu-client` class lists the client's ioctls and no other.
    #[test]
    fn the_gpu_device_class_is_the_client_ioctls() {
        let policy = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../etc/jaild.policy.toml")).unwrap();
        let class = policy.split("[sysfil.profiles.gpu-client]").nth(1).expect("the class is in the policy");
        let list = class.split("ioctls = [").nth(1).and_then(|l| l.split("\n]").next()).expect("its ioctls");
        // Entries only: a comment may hold any character but ends its line.
        let mut listed: Vec<u64> = list.lines()
            .map(|l| l.split('#').next().unwrap_or(""))
            .filter_map(|l| l.trim().strip_prefix("\"0x"))
            .map(|l| u64::from_str_radix(l.split('"').next().unwrap(), 16).unwrap())
            .collect();
        let mut made: Vec<u64> = CLIENT_DEVICE_IOCTLS.iter().chain(&CLIENT_OBJECT_IOCTLS).copied()
            .filter(|c| !CLIENT_IOCTLS_NOT_FILTERED_IN.contains(c)).collect();
        listed.sort_unstable();
        made.sort_unstable();
        assert_eq!(listed, made, "{:x?}", made);
    }

    #[test]
    fn abi_v23_sizes_and_ioctls() {
        assert_eq!(std::mem::size_of::<QueueFamilyInfo>(), 16);
        assert_eq!(std::mem::size_of::<Quota>(), 40);
        assert_eq!(std::mem::size_of::<ClientOpen>(), 64);
        assert_eq!(std::mem::size_of::<SetQuota>(), 48);
        assert_eq!(std::mem::size_of::<QueryUsage>(), 88);
        assert_eq!(std::mem::size_of::<BoMmapInfo>(), 24);
        assert_eq!(std::mem::size_of::<BoQuery>(), 24);
        assert_eq!(std::mem::size_of::<BoSeal>(), 24);
        assert_eq!(std::mem::size_of::<BoExportShare>(), 16);
        assert_eq!(std::mem::size_of::<BoImportShare>(), 16);
        assert_eq!(iowr(G, 65, 64) & 0xff, 65);
        assert_eq!(iow(G, 66, 48) & 0xff, 66);
        assert_eq!(iowr(G, 67, 88) & 0xff, 67);
        assert_eq!(iowr(G, 71, 24) & 0xff, 71);
        assert_eq!(iowr(G, 72, 24) & 0xff, 72);
        assert_eq!(iow(G, 75, 24) & 0xff, 75);
        assert_eq!(iowr(G, 76, 16) & 0xff, 76);
        assert_eq!(iowr(G, 77, 16) & 0xff, 77);
    }

    #[test]
    fn game_mode_phase3_abi_and_lease_bounds() {
        assert_eq!(std::mem::size_of::<SchedCtl>(), 24);
        assert_eq!(std::mem::size_of::<RespLease>(), 16);
        assert_eq!(std::mem::size_of::<VramEvict>(), 32);
        assert_eq!(iow(G, 91, 24) & 0xff, 91);
        assert_eq!(iow(G, 94, 16) & 0xff, 94);
        assert_eq!(iowr(G, 95, 32) & 0xff, 95);
        assert_eq!((PRIORITY_LOW, PRIORITY_NORMAL, PRIORITY_HIGH, PRIORITY_CRITICAL), (0, 1, 2, 3));
        assert_eq!(PRIORITY_LEVELS, 4);

        // Client-side bounds validation on responsiveness leases without opening a device.
        let low = ioctl_resp_lease(-1, 0, 1000).unwrap_err();
        assert_eq!(low.raw_os_error(), Some(libc::EINVAL));
        let high = ioctl_resp_lease(-1, 0, 15_000).unwrap_err();
        assert_eq!(high.raw_os_error(), Some(libc::EINVAL));
        let bad_rel = ioctl_resp_lease(-1, RESP_LEASE_RELEASE, 5_000).unwrap_err();
        assert_eq!(bad_rel.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(SCHED_RESET_BUDGET, 5);
    }

    #[test]
    fn abi_v3_and_display_32_sizes_and_tlv_parse() {
        assert_eq!(std::mem::size_of::<CapsQueryV3>(), 24);
        assert_eq!(std::mem::size_of::<ClockInfo>(), 16);
        assert_eq!(std::mem::size_of::<PreemptionInfo>(), 16);
        assert_eq!(std::mem::size_of::<HwComputeCaps>(), 32);
        assert_eq!(std::mem::size_of::<VcnCodecInfo>(), 16);
        assert_eq!(std::mem::size_of::<TelemetryV3>(), 48);
        assert_eq!(std::mem::size_of::<ClockCalibrate>(), 32);
        assert_eq!(std::mem::size_of::<VcnEncFeedback>(), 16);
        assert_eq!(std::mem::size_of::<VcnSubmit>(), 120);
        assert_eq!(std::mem::size_of::<DisplayPlaneInfo>(), 40);
        assert_eq!(std::mem::size_of::<DisplayPlanes>(), 32);
        assert_eq!(std::mem::size_of::<DisplayPlaneCommit>(), 104);
        assert_eq!(std::mem::size_of::<DisplayCommitPlanes>(), 48);

        assert_eq!(iowr(G, 88, 48) & 0xff, 88);
        assert_eq!(iowr(G, 89, 32) & 0xff, 89);
        assert_eq!(iowr(G, 100, 24) & 0xff, 100);
        assert_eq!(iowr(G, 101, 120) & 0xff, 101);
        assert_eq!(iowr(D, 73, 32) & 0xff, 73);
        assert_eq!(iowr(D, 74, 48) & 0xff, 74);

        // Construct an 8-byte-aligned ABI v3 TLV stream and verify parse_caps_tlv().
        let mut buf = Vec::new();
        let push = |buf: &mut Vec<u8>, id: u32, payload: &[u8]| {
            buf.extend_from_slice(&id.to_le_bytes());
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(payload);
            let pad = ((payload.len() + 7) & !7) - payload.len();
            buf.resize(buf.len() + pad, 0);
        };
        let mut ver = [0u8; 8];
        ver[0..4].copy_from_slice(&3u32.to_le_bytes());
        ver[4..8].copy_from_slice(&0u32.to_le_bytes());
        push(&mut buf, 1, &ver);
        push(&mut buf, 2, b"AMD\0");
        let mut clk = [0u8; 16];
        clk[0..8].copy_from_slice(&100_000_000u64.to_le_bytes());
        clk[8..12].copy_from_slice(&64u32.to_le_bytes());
        push(&mut buf, 15, &clk);
        push(&mut buf, 19, &SEC_FLOOR_REQUIRED.to_le_bytes());
        let mut hwc = [0u8; 32];
        hwc[0..8].copy_from_slice(&(COMPUTE_FP16 | COMPUTE_WMMA).to_le_bytes());
        hwc[8..12].copy_from_slice(&64u32.to_le_bytes());
        hwc[24..28].copy_from_slice(&32u32.to_le_bytes());
        push(&mut buf, 20, &hwc);
        let mut codec = [0u8; 16];
        codec[0..4].copy_from_slice(&VCN_CODEC_AV1.to_le_bytes());
        codec[4..8].copy_from_slice(&(VCN_FLAG_10BIT | VCN_FLAG_ENCODE).to_le_bytes());
        codec[8..12].copy_from_slice(&8192u32.to_le_bytes());
        codec[12..16].copy_from_slice(&4320u32.to_le_bytes());
        push(&mut buf, 21, &codec);

        let caps = parse_caps_tlv(&buf);
        assert_eq!((caps.abi_major, caps.abi_minor), (3, 0));
        assert_eq!(caps.vendor, "AMD");
        assert_eq!(caps.security_floor, Some(SEC_FLOOR_REQUIRED));
        assert_eq!(caps.clock_info.unwrap().timestamp_hz, 100_000_000);
        assert_eq!(caps.hw_compute.unwrap().cu_count, 64);
        assert_eq!(caps.hw_compute.unwrap().preferred_wave_size, 32);
        assert_eq!(caps.vcn_codecs.len(), 1);
        assert_eq!(caps.vcn_codecs[0].codec, VCN_CODEC_AV1);

        // Truncated hostile TLV buffer must never panic.
        let truncated = parse_caps_tlv(&buf[..19]);
        assert_eq!(truncated.abi_major, 3);
    }
}
