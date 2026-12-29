// Exact `#[repr(C)]` Rust mirror of `include/atrium/gpu_abi_v3.h`.
//
// Invariants:
//   - Every struct size is compile-checked against `include/atrium/gpu_abi_v3.h`.
//   - Zero implicit padding in any ABI v3 struct.
//   - Zero `crate::` paths (for FreeBSD `kmod.rust.mk` `#[path]` compatibility).

use core::mem::size_of;

/// FreeBSD-compatible errno values returned by the shared front-end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Errno {
    Eperm = 1,
    Enoent = 2,
    Eio = 5,
    Enxio = 6,
    Ebadf = 9,
    Eagain = 11,
    Enomem = 12,
    Eacces = 13,
    Efault = 14,
    Ebusy = 16,
    Exdev = 18,
    Einval = 22,
    Emfile = 24,
    Enospc = 28,
    Eopnotsupp = 45,
    Etimedout = 60,
    Edquot = 69,
    Enotrecoverable = 95,
}

impl Errno {
    pub const fn as_raw(self) -> i32 {
        self as i32
    }
}

pub const ATRIUM_GPU_ABI_MAJOR: u32 = 3;
pub const ATRIUM_GPU_ABI_MINOR: u32 = 0;

// --------------------------------------------------------------------------
// Engines & queue families
// --------------------------------------------------------------------------
pub const ATRIUM_GPU_ENGINE_GFX: u32 = 0;
pub const ATRIUM_GPU_ENGINE_COMPUTE: u32 = 1;
pub const ATRIUM_GPU_ENGINE_COPY: u32 = 3;
pub const ATRIUM_GPU_ENGINE_VIDEO_DEC: u32 = 4;
pub const ATRIUM_GPU_ENGINE_VIDEO_ENC: u32 = 5;

pub const ATRIUM_GPU_QUEUE_FAMILY_COMPUTE: u32 = 0;
pub const ATRIUM_GPU_QUEUE_FAMILY_GFX: u32 = 1;
pub const ATRIUM_GPU_QUEUE_FAMILY_COPY: u32 = 2;
pub const ATRIUM_GPU_QUEUE_FAMILY_VIDEO_DEC: u32 = 3;
pub const ATRIUM_GPU_QUEUE_FAMILY_VIDEO_ENC: u32 = 4;

// --------------------------------------------------------------------------
// Syncobj / queue fault error codes
// --------------------------------------------------------------------------
pub const ATRIUM_GPU_ERR_NONE: u32 = 0;
pub const ATRIUM_GPU_ERR_FAULT: u32 = 1;
pub const ATRIUM_GPU_ERR_HANG: u32 = 2;
pub const ATRIUM_GPU_ERR_RESET: u32 = 3;
pub const ATRIUM_GPU_ERR_DEVICE_GONE: u32 = 4;
pub const ATRIUM_GPU_ERR_CANCELLED: u32 = 5;
pub const ATRIUM_GPU_ERR_DEPENDENCY: u32 = 6;

pub const ATRIUM_GPU_NOTE_ERROR: u32 = 0x0000_0001;

// --------------------------------------------------------------------------
// QUERY_CAPS ('A', 15 compat + 'A', 100 v3) & TLV cap_ids
// --------------------------------------------------------------------------
pub const ATRIUM_GPU_CAPS_MAX_BYTES: usize = 64 * 1024;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuCapsQuery {
    pub caps_ptr: u64,
    pub caps_size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuCapsQueryV3 {
    pub struct_size: u32,
    pub flags: u32,
    pub out_caps_ptr: u64,
    pub out_caps_size: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuCapRecord {
    pub cap_id: u32,
    pub cap_size: u32,
}

pub const ATRIUM_GPU_CAP_ABI_VERSION: u32 = 1;
pub const ATRIUM_GPU_CAP_VENDOR: u32 = 2;
pub const ATRIUM_GPU_CAP_HEAPS: u32 = 3;
pub const ATRIUM_GPU_CAP_QUEUE_FAMILIES: u32 = 4;
pub const ATRIUM_GPU_CAP_ADDRESS_SPACE: u32 = 5;
pub const ATRIUM_GPU_CAP_BIND_FEATURES: u32 = 9;
pub const ATRIUM_GPU_CAP_SUBMIT_FEATURES: u32 = 10;
// cap_id 11 retired (was CAP_VULKAN_EXTENSIONS) — never emitted in v3.
pub const ATRIUM_GPU_CAP_TELEMETRY: u32 = 12;
pub const ATRIUM_GPU_CAP_LOST_GENERATION: u32 = 13;
pub const ATRIUM_GPU_CAP_LIMITS: u32 = 14;
pub const ATRIUM_GPU_CAP_CLOCK: u32 = 15;
pub const ATRIUM_GPU_CAP_PREEMPTION: u32 = 16;
pub const ATRIUM_GPU_CAP_ISA: u32 = 18;
pub const ATRIUM_GPU_CAP_SECURITY_FLOOR: u32 = 19;
pub const ATRIUM_GPU_CAP_HW_COMPUTE: u32 = 20;
pub const ATRIUM_GPU_CAP_VCN_CODECS: u32 = 21;
pub const ATRIUM_GPU_CAP_FEATURES_V1: u32 = 0x100;

pub const ATRIUM_GPU_BIND_FEAT_SPARSE: u64 = 0x1;
pub const ATRIUM_GPU_BIND_FEAT_READ_ONLY: u64 = 0x2;
pub const ATRIUM_GPU_BIND_FEAT_EXEC: u64 = 0x4;
pub const ATRIUM_GPU_BIND_FEAT_UNBIND: u64 = 0x8;
pub const ATRIUM_GPU_BIND_FEAT_DCC: u64 = 0x10;
pub const ATRIUM_GPU_BIND_FEAT_BO_SEAL: u64 = 0x20;
pub const ATRIUM_GPU_BIND_FEAT_EXPORT_MAP: u64 = 0x40;

pub const ATRIUM_GPU_SUBMIT_FEAT_USER_QUEUE: u64 = 0x1;
pub const ATRIUM_GPU_SUBMIT_FEAT_GPU_WAIT: u64 = 0x2;
pub const ATRIUM_GPU_SUBMIT_FEAT_LONG_RUNNING: u64 = 0x4;
pub const ATRIUM_GPU_SUBMIT_FEAT_TIMELINE_ERROR: u64 = 0x8;

pub const ATRIUM_GPU_TELEM_FEAT_SMU_THERMAL: u64 = 0x1;
pub const ATRIUM_GPU_TELEM_FEAT_SMU_CLOCKS: u64 = 0x2;
pub const ATRIUM_GPU_TELEM_FEAT_SMU_POWER: u64 = 0x4;
pub const ATRIUM_GPU_TELEM_FEAT_GPU_BUSY: u64 = 0x8;

pub const ATRIUM_GPU_SEC_VM_ISOLATION: u64 = 1 << 0;
pub const ATRIUM_GPU_SEC_GPU_WX: u64 = 1 << 1;
pub const ATRIUM_GPU_SEC_PRIVREG_FILTER: u64 = 1 << 2;
pub const ATRIUM_GPU_SEC_ACCOUNT_PER_JAIL: u64 = 1 << 3;
pub const ATRIUM_GPU_SEC_RESET_CHARGED: u64 = 1 << 4;
pub const ATRIUM_GPU_SEC_CACHE_ISOLATED: u64 = 1 << 5;
pub const ATRIUM_GPU_SEC_LEFTOVER_CLEAN: u64 = 1 << 6;
pub const ATRIUM_GPU_SEC_DUMMY_PAGE_FAULT: u64 = 1 << 7;
pub const ATRIUM_GPU_SEC_BROKER_LEASE: u64 = 1 << 8;

pub const ATRIUM_GPU_SEC_FLOOR_REQUIRED: u64 = ATRIUM_GPU_SEC_VM_ISOLATION
    | ATRIUM_GPU_SEC_GPU_WX
    | ATRIUM_GPU_SEC_PRIVREG_FILTER
    | ATRIUM_GPU_SEC_ACCOUNT_PER_JAIL
    | ATRIUM_GPU_SEC_RESET_CHARGED
    | ATRIUM_GPU_SEC_CACHE_ISOLATED
    | ATRIUM_GPU_SEC_LEFTOVER_CLEAN
    | ATRIUM_GPU_SEC_DUMMY_PAGE_FAULT
    | ATRIUM_GPU_SEC_BROKER_LEASE;

pub const ATRIUM_GPU_ISA_AMD_RDNA4: u32 = 1;
pub const ATRIUM_GPU_ISA_AMD_RDNA3: u32 = 2;
pub const ATRIUM_GPU_ISA_INTEL_XE2: u32 = 3;
pub const ATRIUM_GPU_ISA_AMD_RDNA2: u32 = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuIsaInfo {
    pub family: u32,
    pub revision: u32,
    pub name: [u8; 24],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuCapAddressSpace {
    pub va_base: u64,
    pub va_size: u64,
    pub va_align: u64,
}

pub const ATRIUM_GPU_HEAP_DEVICE: u32 = 0;
pub const ATRIUM_GPU_HEAP_SYSTEM: u32 = 1;
pub const ATRIUM_GPU_HEAP_FLAG_LOST_ON_RESET: u32 = 0x1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuHeapInfo {
    pub kind: u32,
    pub flags: u32,
    pub size: u64,
}

pub const ATRIUM_GPU_QFAM_USER_MODE: u32 = 0x1;
pub const ATRIUM_GPU_QFAM_TIMESTAMPS: u32 = 0x2;
pub const ATRIUM_GPU_QFAM_PREEMPT_MID: u32 = 0x4;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueueFamilyInfo {
    pub family_id: u32,
    pub engine: u32,
    pub flags: u32,
    pub priority_levels: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuClockInfo {
    pub timestamp_hz: u64,
    pub timestamp_valid_bits: u32,
    pub _pad: u32,
}

pub const ATRIUM_GPU_PREEMPT_NONE: u32 = 0;
pub const ATRIUM_GPU_PREEMPT_DRAW: u32 = 1;
pub const ATRIUM_GPU_PREEMPT_WAVE: u32 = 2;
pub const ATRIUM_GPU_PREEMPT_INSTRUCTION: u32 = 3;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuPreemptionInfo {
    pub family_id: u32,
    pub granularity: u32,
    pub worst_case_ns: u64,
}

pub const ATRIUM_GPU_COMPUTE_FP16: u64 = 1 << 0;
pub const ATRIUM_GPU_COMPUTE_BF16: u64 = 1 << 1;
pub const ATRIUM_GPU_COMPUTE_FP8: u64 = 1 << 2;
pub const ATRIUM_GPU_COMPUTE_FP64: u64 = 1 << 3;
pub const ATRIUM_GPU_COMPUTE_WMMA: u64 = 1 << 4;
pub const ATRIUM_GPU_COMPUTE_RT_BVH8: u64 = 1 << 5;
pub const ATRIUM_GPU_COMPUTE_WAVE32: u64 = 1 << 6;
pub const ATRIUM_GPU_COMPUTE_WAVE64: u64 = 1 << 7;
pub const ATRIUM_GPU_COMPUTE_SUBGROUP: u64 = 1 << 8;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuCapHwCompute {
    pub feature_flags: u64,
    pub cu_count: u32,
    pub lds_bytes_per_cu: u32,
    pub max_workgroup_size: u32,
    pub max_vgprs_per_thread: u32,
    pub preferred_wave_size: u32,
    pub _pad: u32,
}

pub const ATRIUM_GPU_VCN_CODEC_H264: u32 = 1;
pub const ATRIUM_GPU_VCN_CODEC_HEVC: u32 = 2;
pub const ATRIUM_GPU_VCN_CODEC_VP9: u32 = 3;
pub const ATRIUM_GPU_VCN_CODEC_AV1: u32 = 4;

pub const ATRIUM_GPU_VCN_FLAG_10BIT: u32 = 0x1;
pub const ATRIUM_GPU_VCN_FLAG_ENCODE: u32 = 0x2;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVcnCodecInfo {
    pub codec: u32,
    pub flags: u32,
    pub max_width: u32,
    pub max_height: u32,
}

pub const ATRIUM_GPU_FEAT_GRAPHICS: u32 = 1 << 0;
pub const ATRIUM_GPU_FEAT_COMPUTE: u32 = 1 << 1;
pub const ATRIUM_GPU_FEAT_USER_QUEUES: u32 = 1 << 2;
pub const ATRIUM_GPU_FEAT_SYNCOBJ: u32 = 1 << 3;
pub const ATRIUM_GPU_FEAT_VM_BIND: u32 = 1 << 4;
pub const ATRIUM_GPU_FEAT_RESET_CHARGED: u32 = 1 << 5;
pub const ATRIUM_GPU_FEAT_ACCOUNT_PER_JAIL: u32 = 1 << 6;
pub const ATRIUM_GPU_FEAT_CACHE_ISOLATED: u32 = 1 << 7;

// --------------------------------------------------------------------------
// VM, BO, Syncobj, Bind, Queue core structs
// --------------------------------------------------------------------------
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVmCreate {
    pub out_fd: u32,
    pub pad: u32,
}

pub const ATRIUM_GPU_BO_VRAM: u32 = 0x1;
pub const ATRIUM_GPU_BO_CPU_ACCESS: u32 = 0x2;
pub const ATRIUM_GPU_BO_DCC: u32 = 0x4;
pub const ATRIUM_GPU_BO_EXPORTABLE: u32 = 0x8;
pub const ATRIUM_GPU_BO_SCANOUT: u32 = 0x10;
pub const ATRIUM_GPU_BO_VALID_MASK: u32 = ATRIUM_GPU_BO_VRAM
    | ATRIUM_GPU_BO_CPU_ACCESS
    | ATRIUM_GPU_BO_DCC
    | ATRIUM_GPU_BO_EXPORTABLE
    | ATRIUM_GPU_BO_SCANOUT;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoAlloc {
    pub size: u64,
    pub bo_fd: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVmBind {
    pub va: u64,
    pub vm_fd: u32,
    pub bo_fd: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueueMap {
    pub doorbell_mmap_offset: u64,
    pub doorbell_size: u64,
    pub doorbell_word_offset: u32,
    pub vm_fd: u32,
    pub ring_fd: u32,
    pub engine: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoXfer {
    pub offset: u64,
    pub len: u64,
    pub user_ptr: u64,
    pub bo_fd: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuSyncobjCreate {
    pub out_fd: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuSyncobjOp {
    pub value: u64,
    pub syncobj_fd: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuSyncobjWait {
    pub value: u64,
    pub syncobj_fd: u32,
    pub timeout_ms: u32,
}

pub const ATRIUM_GPU_BIND_READ_ONLY: u32 = 0x1;
pub const ATRIUM_GPU_BIND_READONLY: u32 = ATRIUM_GPU_BIND_READ_ONLY;
pub const ATRIUM_GPU_BIND_EXEC: u32 = 0x4;
pub const ATRIUM_GPU_BIND_VALID_MASK: u32 = ATRIUM_GPU_BIND_READ_ONLY | ATRIUM_GPU_BIND_EXEC;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVmBind2 {
    pub va: u64,
    pub vm_fd: u32,
    pub bo_fd: u32,
    pub flags: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVmUnbind {
    pub vm_fd: u32,
    pub bo_fd: u32,
    pub flags: u32,
    pub pad: u32,
}

pub const ATRIUM_GPU_COPY_OP_COPY: u32 = 1;
pub const ATRIUM_GPU_COPY_OP_FILL: u32 = 2;
pub const ATRIUM_GPU_COPY_MAX_OPS: usize = 64;
pub const ATRIUM_GPU_COPY_MAX_BYTES: u64 = 256 << 20;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuCopyOp {
    pub op: u32,
    pub value: u32,
    pub src_va: u64,
    pub dst_va: u64,
    pub size: u64,
}

pub const ATRIUM_GPU_QUEUE_FLAG_USER_MODE: u32 = 0x1;
pub const ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO: u32 = 0x2;
pub const ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING: u32 = 0x4;
pub const ATRIUM_GPU_QUEUE_FLAG_VALID_MASK: u32 = ATRIUM_GPU_QUEUE_FLAG_USER_MODE
    | ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO
    | ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING;

pub const ATRIUM_GPU_MAX_LONG_RUNNING_PER_JAIL: u32 = 2;

pub const ATRIUM_GPU_PRIORITY_LOW: u32 = 0;
pub const ATRIUM_GPU_PRIORITY_NORMAL: u32 = 1;
pub const ATRIUM_GPU_PRIORITY_HIGH: u32 = 2;
pub const ATRIUM_GPU_PRIORITY_CRITICAL: u32 = 3;
pub const ATRIUM_GPU_PRIORITY_LEVELS: u32 = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueueCreate {
    pub struct_size: u32,
    pub family_id: u32,
    pub priority: u32,
    pub flags: u32,
    pub out_queue_fd: i32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueueReset {
    pub struct_size: u32,
    pub flags: u32,
}

pub const ATRIUM_GPU_FAULT_READ: u32 = 0x1;
pub const ATRIUM_GPU_FAULT_WRITE: u32 = 0x2;
pub const ATRIUM_GPU_FAULT_EXEC: u32 = 0x4;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueueQueryFault {
    pub struct_size: u32,
    pub out_error: u32,
    pub out_seqno: u64,
    pub out_fault_va: u64,
    pub out_fault_flags: u32,
    pub out_engine: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueueMap2 {
    pub struct_size: u32,
    pub _reserved: u32,
    pub out_ring_offset: u64,
    pub out_ring_size: u64,
    pub out_doorbell_offset: u64,
    pub out_doorbell_size: u64,
    pub out_wptr_offset: u64,
    pub out_fence_gpu_va: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuSyncobjPoint {
    pub syncobj_fd: i32,
    pub _pad: u32,
    pub value: u64,
}

pub const ATRIUM_GPU_SUBMIT_MAX_DEPS: usize = 16;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueueSubmit {
    pub struct_size: u32,
    pub flags: u32,
    pub blob_va: u64,
    pub blob_size: u64,
    pub in_dep_ptr: u64,
    pub in_dep_count: u32,
    pub deadline_ns: u32,
    pub out_dep_ptr: u64,
    pub out_dep_count: u32,
    pub _pad2: u32,
    pub out_seqno: u64,
}

// --------------------------------------------------------------------------
// Quotas, clients, BO query/mmap/seal/export
// --------------------------------------------------------------------------
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQuota {
    pub vram_bytes: u64,
    pub system_bytes: u64,
    pub va_bytes: u64,
    pub max_vms: u32,
    pub max_queues: u32,
    pub max_syncobjs: u32,
    pub max_inflight: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuLimits {
    pub max_blob: u64,
    pub max_bind_ops: u32,
    pub max_deps: u32,
    pub quota: AtriumGpuQuota,
}

pub const ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES: u32 = 0x1;
pub const ATRIUM_GPU_CLIENT_ALLOW_PERF: u32 = 0x2;
pub const ATRIUM_GPU_CLIENT_OWNER_UID: u32 = 0x4;
pub const ATRIUM_GPU_CLIENT_COMPOSITOR: u32 = 0x8;
pub const ATRIUM_GPU_CLIENT_VALID_MASK: u32 = ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES
    | ATRIUM_GPU_CLIENT_ALLOW_PERF
    | ATRIUM_GPU_CLIENT_OWNER_UID
    | ATRIUM_GPU_CLIENT_COMPOSITOR;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuClientOpen {
    pub struct_size: u32,
    pub flags: u32,
    pub jail_id: i32,
    pub sched_weight: u32,
    pub quota: AtriumGpuQuota,
    pub out_device_fd: i32,
    pub owner_uid: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuSetQuota {
    pub struct_size: u32,
    pub jail_id: i32,
    pub quota: AtriumGpuQuota,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuQueryUsage {
    pub struct_size: u32,
    pub jail_id: i32,
    pub out_used: AtriumGpuQuota,
    pub out_limit: AtriumGpuQuota,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoMmapInfo {
    pub struct_size: u32,
    pub _reserved: u32,
    pub out_offset: u64,
    pub out_size: u64,
}

pub const ATRIUM_GPU_BOQ_SEALED: u32 = 0x1;
pub const ATRIUM_GPU_BOQ_LOST: u32 = 0x2;
pub const ATRIUM_GPU_BOQ_SCANOUT: u32 = 0x4;
pub const ATRIUM_GPU_BOQ_CPU_ACCESS: u32 = 0x8;
pub const ATRIUM_GPU_BOQ_IMPORTED: u32 = 0x10;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoQuery {
    pub struct_size: u32,
    pub _reserved: u32,
    pub out_size: u64,
    pub out_heap_index: u32,
    pub out_flags: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoSeal {
    pub struct_size: u32,
    pub flags: u32,
    pub wait_syncobj_fd: i32,
    pub _pad: u32,
    pub wait_value: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoExportShare {
    pub struct_size: u32,
    pub flags: u32,
    pub out_share_fd: i32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoImportShare {
    pub struct_size: u32,
    pub flags: u32,
    pub share_fd: i32,
    pub out_bo_fd: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuBoExportMap {
    pub struct_size: u32,
    pub flags: u32,
    pub out_map_fd: i32,
    pub _pad: u32,
}

// --------------------------------------------------------------------------
// Telemetry & clock calibration ('A', 88..89)
// --------------------------------------------------------------------------
pub const ATRIUM_GPU_THERMAL_NOMINAL: u32 = 0;
pub const ATRIUM_GPU_THERMAL_WARM: u32 = 1;
pub const ATRIUM_GPU_THERMAL_THROTTLING: u32 = 2;
pub const ATRIUM_GPU_THERMAL_CRITICAL: u32 = 3;

pub const ATRIUM_GPU_THROTTLE_THERMAL: u32 = 0x1;
pub const ATRIUM_GPU_THROTTLE_POWER: u32 = 0x2;
pub const ATRIUM_GPU_THROTTLE_CURRENT: u32 = 0x4;
pub const ATRIUM_GPU_THROTTLE_OTHER: u32 = 0x8;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuTelemetryV3 {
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuClockCalibrate {
    pub struct_size: u32,
    pub flags: u32,
    pub out_gpu_timestamp: u64,
    pub out_cpu_ns: u64,
    pub out_max_deviation_ns: u64,
}

// --------------------------------------------------------------------------
// Control-plane scheduler, responsiveness lease, eviction & usage ('A', 91..99)
// --------------------------------------------------------------------------
pub const ATRIUM_GPU_SCHED_SET_WEIGHT: u32 = 1;
pub const ATRIUM_GPU_SCHED_SET_PRIORITY: u32 = 2;
pub const ATRIUM_GPU_SCHED_DEADLINE_WINDOW: u32 = 3;
pub const ATRIUM_GPU_SCHED_WATCHDOG: u32 = 4;
pub const ATRIUM_GPU_SCHED_RESET_BUDGET: u32 = 5;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuSchedCtl {
    pub struct_size: u32,
    pub op: u32,
    pub target_fd: i32,
    pub _pad: u32,
    pub value: u64,
}

pub const ATRIUM_GPU_RESP_LEASE_MIN_MS: u32 = 5_000;
pub const ATRIUM_GPU_RESP_LEASE_MAX_MS: u32 = 10_000;
pub const ATRIUM_GPU_RESP_LEASE_RELEASE: u32 = 0x1;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuRespLease {
    pub struct_size: u32,
    pub flags: u32,
    pub ttl_ms: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVramEvict {
    pub struct_size: u32,
    pub max_priority: u32,
    pub target_bytes: u64,
    pub out_freed_bytes: u64,
    pub out_evicted_bos: u32,
    pub out_suspended_queues: u32,
}

pub const ATRIUM_GPU_SCHED_JAIL_RELEASE: u32 = 0x1;
pub const ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED: u32 = 0x2;
pub const ATRIUM_GPU_SCHED_JAIL_VALID_MASK: u32 =
    ATRIUM_GPU_SCHED_JAIL_RELEASE | ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuSchedJail {
    pub struct_size: u32,
    pub flags: u32,
    pub jail_id: i32,
    pub priority: u32,
    pub weight: u32,
    pub ttl_ms: u32,
}

pub const ATRIUM_GPU_ENUM_USAGE_MAX: usize = 256;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuUsageEntry {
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuEnumUsage {
    pub struct_size: u32,
    pub flags: u32,
    pub entries_ptr: u64,
    pub capacity: u32,
    pub out_count: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVramEvictJail {
    pub struct_size: u32,
    pub max_priority: u32,
    pub target_bytes: u64,
    pub out_freed_bytes: u64,
    pub out_evicted_bos: u32,
    pub out_suspended_queues: u32,
    pub target_jail: i32,
    pub _pad2: u32,
}

// --------------------------------------------------------------------------
// VCN typed submission ('A', 101)
// --------------------------------------------------------------------------
pub const ATRIUM_GPU_VCN_MAX_REFS: usize = 16;
pub const ATRIUM_GPU_VCN_MAX_PARAMS_BYTES: usize = 16 * 1024;
pub const ATRIUM_GPU_VCN_PITCH_ALIGN: u32 = 256;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVcnEncFeedback {
    pub status: u32,
    pub encoded_bytes: u32,
    pub reserved: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtriumGpuVcnSubmit {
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

/// Validate `struct_size == size_of::<T>()` as a fail-closed entry gate.
#[inline]
pub const fn check_struct_size<T>(provided: u32) -> Result<(), Errno> {
    if provided as usize == size_of::<T>() {
        Ok(())
    } else {
        Err(Errno::Einval)
    }
}

// Compile-time ABI layout parity assertions matching `include/atrium/gpu_abi_v3.h`.
const _: () = {
    assert!(size_of::<AtriumGpuCapsQuery>() == 16);
    assert!(size_of::<AtriumGpuCapsQueryV3>() == 24);
    assert!(size_of::<AtriumGpuCapRecord>() == 8);
    assert!(size_of::<AtriumGpuIsaInfo>() == 32);
    assert!(size_of::<AtriumGpuCapAddressSpace>() == 24);
    assert!(size_of::<AtriumGpuHeapInfo>() == 16);
    assert!(size_of::<AtriumGpuQueueFamilyInfo>() == 16);
    assert!(size_of::<AtriumGpuClockInfo>() == 16);
    assert!(size_of::<AtriumGpuPreemptionInfo>() == 16);
    assert!(size_of::<AtriumGpuCapHwCompute>() == 32);
    assert!(size_of::<AtriumGpuVcnCodecInfo>() == 16);
    assert!(size_of::<AtriumGpuVmCreate>() == 8);
    assert!(size_of::<AtriumGpuBoAlloc>() == 16);
    assert!(size_of::<AtriumGpuVmBind>() == 16);
    assert!(size_of::<AtriumGpuQueueMap>() == 32);
    assert!(size_of::<AtriumGpuBoXfer>() == 32);
    assert!(size_of::<AtriumGpuSyncobjCreate>() == 8);
    assert!(size_of::<AtriumGpuSyncobjOp>() == 16);
    assert!(size_of::<AtriumGpuSyncobjWait>() == 16);
    assert!(size_of::<AtriumGpuVmBind2>() == 24);
    assert!(size_of::<AtriumGpuVmUnbind>() == 16);
    assert!(size_of::<AtriumGpuCopyOp>() == 32);
    assert!(size_of::<AtriumGpuQueueCreate>() == 24);
    assert!(size_of::<AtriumGpuQueueReset>() == 8);
    assert!(size_of::<AtriumGpuQueueQueryFault>() == 32);
    assert!(size_of::<AtriumGpuQueueMap2>() == 56);
    assert!(size_of::<AtriumGpuSyncobjPoint>() == 16);
    assert!(size_of::<AtriumGpuQueueSubmit>() == 64);
    assert!(size_of::<AtriumGpuQuota>() == 40);
    assert!(size_of::<AtriumGpuLimits>() == 56);
    assert!(size_of::<AtriumGpuClientOpen>() == 64);
    assert!(size_of::<AtriumGpuSetQuota>() == 48);
    assert!(size_of::<AtriumGpuQueryUsage>() == 88);
    assert!(size_of::<AtriumGpuBoMmapInfo>() == 24);
    assert!(size_of::<AtriumGpuBoQuery>() == 24);
    assert!(size_of::<AtriumGpuBoSeal>() == 24);
    assert!(size_of::<AtriumGpuBoExportShare>() == 16);
    assert!(size_of::<AtriumGpuBoImportShare>() == 16);
    assert!(size_of::<AtriumGpuBoExportMap>() == 16);
    assert!(size_of::<AtriumGpuTelemetryV3>() == 48);
    assert!(size_of::<AtriumGpuClockCalibrate>() == 32);
    assert!(size_of::<AtriumGpuSchedCtl>() == 24);
    assert!(size_of::<AtriumGpuRespLease>() == 16);
    assert!(size_of::<AtriumGpuVramEvict>() == 32);
    assert!(size_of::<AtriumGpuSchedJail>() == 24);
    assert!(size_of::<AtriumGpuUsageEntry>() == 56);
    assert!(size_of::<AtriumGpuEnumUsage>() == 24);
    assert!(size_of::<AtriumGpuVramEvictJail>() == 40);
    assert!(size_of::<AtriumGpuVcnEncFeedback>() == 16);
    assert!(size_of::<AtriumGpuVcnSubmit>() == 120);
};
