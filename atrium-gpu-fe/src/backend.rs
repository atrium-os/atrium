// Hardware driver boundary (`GpuHwBackend`) and capability descriptors.
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §2.2.
// All policy, quota, lease, fd-table, and ABI parsing lives in `atrium-gpu-fe`;
// hardware drivers implement this minimal trait.

use alloc::vec::Vec;

use super::abi::{
    AtriumGpuCapAddressSpace, AtriumGpuCapHwCompute, AtriumGpuClockInfo, AtriumGpuCopyOp,
    AtriumGpuHeapInfo, AtriumGpuIsaInfo, AtriumGpuLimits, AtriumGpuPreemptionInfo,
    AtriumGpuQueueFamilyInfo, AtriumGpuVcnCodecInfo, Errno,
};

/// Authenticated kernel caller credentials for lease & owner checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallerCred {
    pub jail_id: i32,
    pub uid: u32,
    pub ruid: u32,
    pub is_root: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapKind {
    Device,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BoFlags {
    pub vram: bool,
    pub cpu_access: bool,
    pub dcc: bool,
    pub exportable: bool,
    pub scanout: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmProt {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
    pub dcc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueSpec {
    pub family_id: u32,
    pub engine: u32,
    pub priority: u32,
    pub user_mode: bool,
    pub long_running: bool,
    pub jail_id: i32,
    pub owner_uid: u32,
    pub sched_weight: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueStopOutcome {
    Stopped,
    ResetNeeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BoMmapInfo {
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmObjHandle(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanoutPin {
    pub phys_addr: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UQueueMapLayout {
    pub ring_offset: u64,
    pub ring_size: u64,
    pub doorbell_offset: u64,
    pub doorbell_size: u64,
    pub wptr_offset: u64,
    pub fence_gpu_va: u64,
}

/// Validated, single-copyin VCN submission passed to `hw.queue_submit_vcn`.
#[derive(Debug, Clone)]
pub struct VcnCheckedCmd<HwBo> {
    pub is_encode: bool,
    pub codec: u32,
    pub profile: u32,
    pub width: u32,
    pub height: u32,
    pub bitstream_bo: HwBo,
    pub bitstream_offset: u32,
    pub bitstream_size: u32,
    pub surface_bo: HwBo,
    pub surface_luma_offset: u32,
    pub surface_chroma_offset: u32,
    pub surface_pitch: u32,
    pub ref_bos: Vec<HwBo>,
    pub params: Vec<u8>,
    pub feedback_bo: Option<HwBo>,
    pub feedback_offset: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HwTelemetry {
    pub sample_ns: u64,
    pub device_busy_ns: u64,
    pub thermal_tier: u32,
    pub throttle_mask: u32,
    pub gfx_mhz: u32,
    pub mem_mhz: u32,
    pub power_mw: u32,
    pub temp_edge_mc: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ClockSample {
    pub gpu_timestamp: u64,
    pub cpu_ns: u64,
    pub max_deviation_ns: u64,
}

/// Static immutable hardware capability descriptor emitted via `QUERY_CAPS` / `QUERY_CAPS_V3`.
#[derive(Debug, Clone)]
pub struct DeviceDesc {
    pub vendor: &'static str,
    pub isa: AtriumGpuIsaInfo,
    pub address_space: AtriumGpuCapAddressSpace,
    pub heaps: Vec<AtriumGpuHeapInfo>,
    pub queue_families: Vec<AtriumGpuQueueFamilyInfo>,
    pub bind_features: u64,
    pub submit_features: u64,
    pub telemetry_features: u64,
    pub limits: AtriumGpuLimits,
    pub clock: AtriumGpuClockInfo,
    pub preemption: Vec<AtriumGpuPreemptionInfo>,
    pub security_floor: u64,
    pub hw_compute: AtriumGpuCapHwCompute,
    pub vcn_codecs: Vec<AtriumGpuVcnCodecInfo>,
    pub features_v1: u32,
    /// Per-queue CWSR save-area VRAM charge for `LONG_RUNNING` compute queues.
    pub cwsr_save_bytes: u64,
}

impl DeviceDesc {
    pub fn has_device_heap(&self) -> bool {
        self.heaps
            .iter()
            .any(|h| h.kind == super::abi::ATRIUM_GPU_HEAP_DEVICE && h.size > 0)
    }

    pub fn queue_family(&self, family_id: u32) -> Option<&AtriumGpuQueueFamilyInfo> {
        self.queue_families.iter().find(|f| f.family_id == family_id)
    }

    pub fn preemption_for(&self, family_id: u32) -> Option<&AtriumGpuPreemptionInfo> {
        self.preemption.iter().find(|p| p.family_id == family_id)
    }

    pub fn find_vcn_codec(&self, codec: u32, is_encode: bool) -> Option<&AtriumGpuVcnCodecInfo> {
        self.vcn_codecs.iter().find(|c| {
            c.codec == codec
                && ((c.flags & super::abi::ATRIUM_GPU_VCN_FLAG_ENCODE) != 0) == is_encode
        })
    }
}

/// Hardware backend contract implemented by each GPU kmod (`Rdna2HwBackend`, `Rdna4HwBackend`,
/// or `MockHwBackend` in host tests).
pub trait GpuHwBackend: Send + Sync + 'static {
    type HwVm: Send + Sync;
    type HwBo: Send + Sync + Clone;
    type HwQueue: Send + Sync;
    type HwUQueue: Send + Sync;

    // ── Required hardware primitives ─────────────────────────────────────────
    fn describe(&self) -> DeviceDesc;

    /// Monotonic kernel clock in nanoseconds (`nanouptime`).
    fn monotonic_ns(&self) -> u64;

    /// Lease authorization hooks (backed by host-only sysctls under `sc->lock`).
    fn check_broker_lease(&self, cred: &CallerCred) -> Result<(), Errno>;
    fn check_compositor_lease(&self, cred: &CallerCred) -> Result<(), Errno>;
    fn verify_compositor_jail(&self, jail_id: i32, owner_uid: u32) -> Result<(), Errno>;
    /// Returns true if `jail_id` matches the kernel's active compositor lease
    /// (even before `frescod` has minted a client via `CLIENT_OPEN`).
    fn is_compositor_jail(&self, jail_id: i32) -> bool;

    /// VM & page-table operations (`fe` validates VA bounds, alignment, and W^X first).
    fn vm_create(&self, account_blame: i32) -> Result<Self::HwVm, Errno>;
    fn vm_map(
        &self,
        vm: &Self::HwVm,
        bo: &Self::HwBo,
        bo_offset: u64,
        va: u64,
        len: u64,
        prot: VmProt,
    ) -> Result<(), Errno>;
    fn vm_unmap(&self, vm: &Self::HwVm, va: u64, len: u64) -> Result<(), Errno>;

    /// Backing storage allocation, lock-free user copy, and `BO_SEAL` write revocation.
    fn bo_alloc(&self, size: u64, heap: HeapKind, flags: BoFlags) -> Result<Self::HwBo, Errno>;
    /// Called by `fe` with ZERO locks held (pinning only `Arc<Bo>`).
    fn bo_xfer(
        &self,
        bo: &Self::HwBo,
        off: u64,
        user_ptr: u64,
        len: u64,
        write: bool,
    ) -> Result<(), Errno>;
    /// Called by `fe` under `bo.seal_sx` (no `mtx` held): revoke CPU pager write mappings,
    /// downgrade GPU PTEs in all `bound_vms` to `!WRITE`, flush TLBs, and GL2 writeback/invalidate.
    fn bo_seal_revoke_writes(
        &self,
        bo: &Self::HwBo,
        bound_vms: &[&Self::HwVm],
    ) -> Result<(), Errno>;

    /// Kernel-mediated queue creation, submission, and teardown.
    fn queue_create(&self, vm: &Self::HwVm, spec: &QueueSpec) -> Result<Self::HwQueue, Errno>;
    fn queue_submit_ib(
        &self,
        q: &Self::HwQueue,
        ib_va: u64,
        ib_bytes: u64,
        seqno: u64,
    ) -> Result<(), Errno>;
    fn queue_stop(&self, q: &Self::HwQueue) -> QueueStopOutcome;

    /// Scheduling, responsiveness lease, device reset, and watchdog arming.
    fn apply_jail_sched(
        &self,
        jail_id: i32,
        prio: u32,
        weight: u32,
        suspend_occluded: bool,
    ) -> Result<(), Errno>;
    fn set_resp_lease(&self, active: bool) -> Result<(), Errno>;
    fn gpu_reset(&self) -> Result<u64, Errno>;
    fn arm_watchdog(&self);

    // ── Optional capability-gated hardware hooks (default EOPNOTSUPP) ────────
    fn bo_mmap_info(&self, _bo: &Self::HwBo) -> Result<BoMmapInfo, Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn bo_export_map_object(&self, _bo: &Self::HwBo) -> Result<VmObjHandle, Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn bo_pin_scanout(&self, _bo: &Self::HwBo) -> Result<ScanoutPin, Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn bo_migrate_to_system(&self, _bo: &Self::HwBo) -> Result<u64, Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn uqueue_create(
        &self,
        _vm: &Self::HwVm,
        _spec: &QueueSpec,
    ) -> Result<Self::HwUQueue, Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn uqueue_map(&self, _uq: &Self::HwUQueue) -> Result<UQueueMapLayout, Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn queue_submit_copy(
        &self,
        _q: &Self::HwQueue,
        _ops: &[AtriumGpuCopyOp],
        _seqno: u64,
    ) -> Result<(), Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn queue_submit_vcn(
        &self,
        _q: &Self::HwQueue,
        _cmd: &VcnCheckedCmd<Self::HwBo>,
        _seqno: u64,
    ) -> Result<(), Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn read_telemetry(&self) -> Result<HwTelemetry, Errno> {
        Err(Errno::Eopnotsupp)
    }
    fn calibrate_clock(&self) -> Result<ClockSample, Errno> {
        Err(Errno::Eopnotsupp)
    }
}
