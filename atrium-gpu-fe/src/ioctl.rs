// Unified fail-closed ioctl dispatcher (`GpuFrontEnd<B>`) for control_fd,
// minted client device_fd, and object handles (vm, bo, queue, syncobj, share, map).
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §§2.2–2.3, 4.1–4.7, 7.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::abi::{
    check_struct_size, AtriumGpuBoAlloc, AtriumGpuBoExportMap, AtriumGpuBoExportShare,
    AtriumGpuBoImportShare, AtriumGpuBoMmapInfo, AtriumGpuBoQuery, AtriumGpuBoSeal,
    AtriumGpuBoXfer, AtriumGpuCapsQueryV3, AtriumGpuClientOpen, AtriumGpuClockCalibrate,
    AtriumGpuCopyOp, AtriumGpuEnumUsage, AtriumGpuQueryUsage, AtriumGpuQueueCreate,
    AtriumGpuQueueMap2, AtriumGpuQueueQueryFault, AtriumGpuQueueReset, AtriumGpuQueueSubmit,
    AtriumGpuRespLease, AtriumGpuSchedJail, AtriumGpuSetQuota, AtriumGpuTelemetryV3,
    AtriumGpuUsageEntry, AtriumGpuVcnSubmit, AtriumGpuVmBind2, AtriumGpuVmUnbind,
    AtriumGpuVramEvictJail, Errno, ATRIUM_GPU_BIND_FEAT_DCC, ATRIUM_GPU_BIND_FEAT_EXPORT_MAP,
    ATRIUM_GPU_BO_CPU_ACCESS, ATRIUM_GPU_BO_DCC, ATRIUM_GPU_BO_EXPORTABLE, ATRIUM_GPU_BO_SCANOUT,
    ATRIUM_GPU_BO_VALID_MASK, ATRIUM_GPU_BO_VRAM, ATRIUM_GPU_CAPS_MAX_BYTES,
    ATRIUM_GPU_CLIENT_ALLOW_PERF, ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES, ATRIUM_GPU_CLIENT_COMPOSITOR,
    ATRIUM_GPU_CLIENT_OWNER_UID, ATRIUM_GPU_CLIENT_VALID_MASK, ATRIUM_GPU_ENUM_USAGE_MAX,
    ATRIUM_GPU_PRIORITY_NORMAL, ATRIUM_GPU_SUBMIT_MAX_DEPS,
};
use super::account::{Account, AccountTable, ResourceKind};
use super::backend::{BoFlags, CallerCred, DeviceDesc, GpuHwBackend, HeapKind, VmObjHandle};
use super::bo::{Bo, BoMapHandle, SealBegin};
use super::caps::encode_caps_tlv;
use super::lease::{LeaseTable, SCHED_JAIL_DEFAULT_WEIGHT};
use super::queue::Queue;
use super::sync::FeSx;
use super::syncobj::Syncobj;
use super::telemetry::TelemetryCache;
use super::vm::Vm;

/// Minted client device descriptor opened via `CLIENT_OPEN` ('A', 65).
#[derive(Debug, Clone)]
pub struct ClientHandle {
    pub account: Arc<Account>,
    pub allow_user_queues: bool,
    pub allow_perf: bool,
    pub is_compositor: bool,
}

/// Read-only shareable handle minted by `BO_EXPORT_SHARE` ('A', 76).
pub struct ShareHandle<B: GpuHwBackend> {
    pub device_id: u64,
    pub bo: Arc<Bo<B>>,
}

/// Result of `BO_EXPORT_MAP` ('A', 96): holds both hardware vm_object handle and
/// RAII `BoMapHandle` (which keeps `active_map_fds > 0` until closed).
pub struct ExportedMap<B: GpuHwBackend> {
    pub vm_obj: VmObjHandle,
    pub handle: BoMapHandle<B>,
}

/// Top-level shared GPU kernel front-end instantiated once per GPU device.
pub struct GpuFrontEnd<B: GpuHwBackend> {
    device_id: u64,
    hw: B,
    desc: DeviceDesc,
    next_id: AtomicU64,
    lost_generation: AtomicU64,
    accounts: AccountTable,
    leases: LeaseTable,
    telemetry: TelemetryCache,
    vms: FeSx<BTreeMap<u64, Arc<Vm<B>>>>,
    queues: FeSx<BTreeMap<u64, Arc<Queue<B>>>>,
    bos: FeSx<BTreeMap<u64, Arc<Bo<B>>>>,
}

impl<B: GpuHwBackend> GpuFrontEnd<B> {
    pub fn new(device_id: u64, hw: B) -> Self {
        let desc = hw.describe();
        Self {
            device_id,
            hw,
            desc,
            next_id: AtomicU64::new(1),
            lost_generation: AtomicU64::new(0),
            accounts: AccountTable::new(),
            leases: LeaseTable::new(),
            telemetry: TelemetryCache::new(),
            vms: FeSx::new(BTreeMap::new()),
            queues: FeSx::new(BTreeMap::new()),
            bos: FeSx::new(BTreeMap::new()),
        }
    }

    pub fn device_id(&self) -> u64 {
        self.device_id
    }

    pub fn hw(&self) -> &B {
        &self.hw
    }

    pub fn desc(&self) -> &DeviceDesc {
        &self.desc
    }

    pub fn lost_generation(&self) -> u64 {
        self.lost_generation.load(Ordering::Acquire)
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    // ----------------------------------------------------------------------
    // Discovery & telemetry (control_fd and device_fd)
    // ----------------------------------------------------------------------

    /// `QUERY_CAPS` ('A', 15) and `QUERY_CAPS_V3` ('A', 100): returns the encoded
    /// 8-byte-aligned TLV bytes (caller copies out lock-free).
    pub fn query_caps_v3(&self, req: &mut AtriumGpuCapsQueryV3) -> Result<Vec<u8>, Errno> {
        check_struct_size::<AtriumGpuCapsQueryV3>(req.struct_size)?;
        if req.flags != 0 {
            return Err(Errno::Einval);
        }
        if req.out_caps_size > ATRIUM_GPU_CAPS_MAX_BYTES as u64 {
            return Err(Errno::Einval);
        }
        let bytes = encode_caps_tlv(&self.desc, self.lost_generation())?;
        let needed = bytes.len() as u64;
        let cap = req.out_caps_size;
        req.out_caps_size = needed;
        if cap == 0 || cap < needed {
            // Standard size-probe convention: report needed size, return empty copy payload.
            return Ok(Vec::new());
        }
        Ok(bytes)
    }

    /// Raw TLV stream helper for legacy `'A', 15` (`QUERY_CAPS`).
    pub fn query_caps_legacy(&self, cap: u64) -> Result<(u64, Vec<u8>), Errno> {
        if cap > ATRIUM_GPU_CAPS_MAX_BYTES as u64 {
            return Err(Errno::Einval);
        }
        let bytes = encode_caps_tlv(&self.desc, self.lost_generation())?;
        let needed = bytes.len() as u64;
        if cap < needed {
            Ok((needed, Vec::new()))
        } else {
            Ok((needed, bytes))
        }
    }

    /// `QUERY_TELEMETRY` ('A', 88) on `control_fd` (broker-leased) or `device_fd`.
    pub fn query_telemetry(
        &self,
        req: &mut AtriumGpuTelemetryV3,
        cred: &CallerCred,
        client: Option<&ClientHandle>,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuTelemetryV3>(req.struct_size)?;
        if req.flags != 0 {
            return Err(Errno::Einval);
        }
        let (privileged, jail_id, jail_busy) = match client {
            None => {
                // Control node path requires active broker lease.
                self.hw.check_broker_lease(cred)?;
                (true, 0, 0)
            }
            Some(c) => (c.allow_perf, c.account.jail_id(), c.account.busy_ns()),
        };
        let device_busy = if privileged {
            self.accounts.total_device_busy_ns()
        } else {
            0
        };
        *req = self
            .telemetry
            .query(&self.hw, privileged, jail_id, jail_busy, device_busy)?;
        Ok(())
    }

    /// `CLOCK_CALIBRATE` ('A', 89).
    pub fn clock_calibrate(&self, req: &mut AtriumGpuClockCalibrate) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuClockCalibrate>(req.struct_size)?;
        if req.flags != 0 {
            return Err(Errno::Einval);
        }
        *req = TelemetryCache::calibrate_clock(&self.hw)?;
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Control-node ioctls ('A', 65..67, 94, 97..99) — fail-closed broker_lease
    // ----------------------------------------------------------------------

    /// `CLIENT_OPEN` ('A', 65) on `control_fd`: mint a client handle bound to `jail_id`.
    pub fn ctl_client_open(
        &self,
        cred: &CallerCred,
        req: &AtriumGpuClientOpen,
    ) -> Result<ClientHandle, Errno> {
        self.hw.check_broker_lease(cred)?;
        check_struct_size::<AtriumGpuClientOpen>(req.struct_size)?;
        if (req.flags & !ATRIUM_GPU_CLIENT_VALID_MASK) != 0 {
            return Err(Errno::Einval);
        }
        if req.jail_id < 0 {
            return Err(Errno::Einval);
        }
        let is_compositor = (req.flags & ATRIUM_GPU_CLIENT_COMPOSITOR) != 0;
        let owner_uid = if (req.flags & ATRIUM_GPU_CLIENT_OWNER_UID) != 0 {
            req.owner_uid
        } else {
            cred.uid
        };
        if is_compositor {
            self.hw.verify_compositor_jail(req.jail_id, owner_uid)?;
        }
        let account = self.accounts.get_or_create(
            req.jail_id,
            owner_uid,
            is_compositor,
            req.sched_weight,
            req.quota,
        );
        Ok(ClientHandle {
            account,
            allow_user_queues: (req.flags & ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES) != 0,
            allow_perf: (req.flags & ATRIUM_GPU_CLIENT_ALLOW_PERF) != 0,
            is_compositor,
        })
    }

    /// `SET_QUOTA` ('A', 66) on `control_fd`.
    pub fn ctl_set_quota(
        &self,
        cred: &CallerCred,
        req: &AtriumGpuSetQuota,
    ) -> Result<(), Errno> {
        self.hw.check_broker_lease(cred)?;
        check_struct_size::<AtriumGpuSetQuota>(req.struct_size)?;
        if req.jail_id < 0 {
            return Err(Errno::Einval);
        }
        self.accounts.set_quota(req.jail_id, req.quota)
    }

    /// `QUERY_USAGE` ('A', 67) on `control_fd` (any jail) or `device_fd` (own jail only).
    pub fn query_usage(
        &self,
        cred: &CallerCred,
        client: Option<&ClientHandle>,
        req: &mut AtriumGpuQueryUsage,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuQueryUsage>(req.struct_size)?;
        let acc = match client {
            None => {
                self.hw.check_broker_lease(cred)?;
                self.accounts.get(req.jail_id).ok_or(Errno::Enoent)?
            }
            Some(c) => {
                if req.jail_id != 0 && req.jail_id != c.account.jail_id() {
                    return Err(Errno::Eperm);
                }
                Arc::clone(&c.account)
            }
        };
        let (used, limit) = acc.query_usage();
        req.out_used = used;
        req.out_limit = limit;
        Ok(())
    }

    /// Allocate a unique non-zero owner ID for an opened `control_fd` so closing
    /// that descriptor via [`Self::on_control_close`] reverts all leases it installed.
    pub fn open_control(&self) -> u64 {
        self.alloc_id()
    }

    /// Revert every `SCHED_JAIL` and `RESP_LEASE` override installed by `owner_id`
    /// when its `control_fd` closes.
    pub fn on_control_close(&self, owner_id: u64) {
        let res = self.leases.revert_for_owner(owner_id);
        for jid in res.reverted_jails {
            let _ = self
                .hw
                .apply_jail_sched(jid, ATRIUM_GPU_PRIORITY_NORMAL, SCHED_JAIL_DEFAULT_WEIGHT, false);
        }
        if res.resp_reverted {
            let _ = self.hw.set_resp_lease(false);
        }
    }

    /// `SCHED_JAIL` ('A', 97) on `control_fd`. Refuses targeting a compositor jail (`EPERM`)
    /// checked against the kernel compositor lease even before `frescod` mints a client,
    /// refuses `jail_id <= 0` (`EINVAL`), caps slots at 128 (`ENOSPC`), and records `owner_id`.
    pub fn ctl_sched_jail(
        &self,
        cred: &CallerCred,
        owner_id: u64,
        req: &AtriumGpuSchedJail,
    ) -> Result<(), Errno> {
        self.hw.check_broker_lease(cred)?;
        check_struct_size::<AtriumGpuSchedJail>(req.struct_size)?;
        if req.jail_id <= 0 {
            return Err(Errno::Einval);
        }
        if self.hw.is_compositor_jail(req.jail_id)
            || self.accounts.get(req.jail_id).is_some_and(|a| a.is_compositor())
        {
            return Err(Errno::Eperm);
        }
        let now_ns = self.hw.monotonic_ns();
        let (jid, prio, weight, suspend_occluded, expired) =
            self.leases.apply_sched_jail(req, owner_id, now_ns)?;
        for exp_jid in expired {
            let _ = self.hw.apply_jail_sched(
                exp_jid,
                ATRIUM_GPU_PRIORITY_NORMAL,
                SCHED_JAIL_DEFAULT_WEIGHT,
                false,
            );
        }
        self.hw
            .apply_jail_sched(jid, prio, weight, suspend_occluded)?;
        self.hw.arm_watchdog();
        Ok(())
    }

    /// `RESP_LEASE` ('A', 94) on `control_fd` (requires compositor_lease or broker_lease).
    pub fn ctl_resp_lease(
        &self,
        cred: &CallerCred,
        owner_id: u64,
        req: &AtriumGpuRespLease,
    ) -> Result<(), Errno> {
        // Fail closed: require either active compositor_lease or broker_lease.
        if self.hw.check_compositor_lease(cred).is_err() {
            self.hw.check_broker_lease(cred)?;
        }
        check_struct_size::<AtriumGpuRespLease>(req.struct_size)?;
        let now_ns = self.hw.monotonic_ns();
        let active = self.leases.apply_resp_lease(req, owner_id, now_ns)?;
        self.hw.set_resp_lease(active)?;
        if active {
            self.hw.arm_watchdog();
        }
        Ok(())
    }

    /// `ENUM_USAGE` ('A', 98) on `control_fd`. Returns lock-free snapshot vector.
    pub fn ctl_enum_usage(
        &self,
        cred: &CallerCred,
        req: &mut AtriumGpuEnumUsage,
    ) -> Result<Vec<AtriumGpuUsageEntry>, Errno> {
        self.hw.check_broker_lease(cred)?;
        check_struct_size::<AtriumGpuEnumUsage>(req.struct_size)?;
        if req.flags != 0 || req.capacity as usize > ATRIUM_GPU_ENUM_USAGE_MAX {
            return Err(Errno::Einval);
        }
        let entries = self.accounts.snapshot_usage(req.capacity as usize)?;
        req.out_count = entries.len() as u32;
        Ok(entries)
    }

    /// `VRAM_EVICT_JAIL` ('A', 99) on `control_fd`.
    /// Never evicts compositor VRAM, actively scanout-pinned BOs, or `max_priority >= CRITICAL`.
    pub fn ctl_vram_evict_jail(
        &self,
        cred: &CallerCred,
        req: &mut AtriumGpuVramEvictJail,
    ) -> Result<(), Errno> {
        self.hw.check_broker_lease(cred)?;
        check_struct_size::<AtriumGpuVramEvictJail>(req.struct_size)?;
        if req._pad2 != 0
            || req.target_jail < -1
            || req.max_priority >= super::abi::ATRIUM_GPU_PRIORITY_CRITICAL
        {
            return Err(Errno::Einval);
        }
        if req.target_jail >= 0
            && (self.hw.is_compositor_jail(req.target_jail)
                || self
                    .accounts
                    .get(req.target_jail)
                    .is_some_and(|a| a.is_compositor()))
        {
            return Err(Errno::Eperm);
        }
        if !self.desc.has_device_heap() {
            return Err(Errno::Eopnotsupp);
        }
        let now_ns = self.hw.monotonic_ns();
        let candidates: Vec<Arc<Bo<B>>> = {
            let bos = self.bos.read();
            bos.values()
                .filter(|b| {
                    if b.heap() != HeapKind::Device
                        || b.is_imported()
                        || b.flags().scanout
                        || b.scanout_pins() > 0
                        || b.owner().is_compositor()
                        || self.hw.is_compositor_jail(b.owner().jail_id())
                    {
                        return false;
                    }
                    if req.target_jail != -1 && b.owner().jail_id() != req.target_jail {
                        return false;
                    }
                    let eff_prio = self
                        .leases
                        .active_jail_lease(b.owner().jail_id(), now_ns)
                        .map_or(ATRIUM_GPU_PRIORITY_NORMAL, |l| l.priority);
                    eff_prio <= req.max_priority
                })
                .cloned()
                .collect()
        };
        let mut freed = 0u64;
        let mut evicted = 0u32;
        for bo in candidates {
            if req.target_bytes > 0 && freed >= req.target_bytes {
                break;
            }
            if let Ok(bytes) = self.hw.bo_migrate_to_system(bo.hw()) {
                freed = freed.saturating_add(bytes);
                evicted = evicted.saturating_add(1);
            }
        }
        req.out_freed_bytes = freed;
        req.out_evicted_bos = evicted;
        req.out_suspended_queues = 0;
        Ok(())
    }

    /// `GPU_RESET` ('A', 16) on `control_fd`.
    pub fn ctl_gpu_reset(&self, cred: &CallerCred) -> Result<u64, Errno> {
        self.hw.check_broker_lease(cred)?;
        let reset_gen = self.hw.gpu_reset()?;
        self.lost_generation.store(reset_gen, Ordering::Release);
        // Fail all in-flight submissions across queues with ATRIUM_GPU_ERR_RESET
        // without blaming innocent accounts.
        let live_queues: Vec<Arc<Queue<B>>> = self.queues.read().values().cloned().collect();
        for q in live_queues {
            q.on_device_reset();
        }
        // Mark device-local VRAM BOs lost if heap has HEAP_FLAG_LOST_ON_RESET.
        let vram_lost = self.desc.heaps.iter().any(|h| {
            h.kind == super::abi::ATRIUM_GPU_HEAP_DEVICE
                && (h.flags & super::abi::ATRIUM_GPU_HEAP_FLAG_LOST_ON_RESET) != 0
        });
        if vram_lost {
            let bos = self.bos.read();
            for bo in bos.values() {
                if bo.heap() == HeapKind::Device {
                    bo.mark_lost();
                }
            }
        }
        Ok(reset_gen)
    }

    // ----------------------------------------------------------------------
    // Client device_fd & object-fd operations
    // ----------------------------------------------------------------------

    /// `VM_CREATE` ('A', 12).
    pub fn vm_create(&self, client: &ClientHandle) -> Result<Arc<Vm<B>>, Errno> {
        let charge = client.account.try_charge(ResourceKind::Vm)?;
        let hw_vm = self.hw.vm_create(client.account.jail_id())?;
        let id = self.alloc_id();
        let vm = Vm::new(id, self.device_id, self.desc.address_space, charge, hw_vm);
        self.vms.write().insert(id, Arc::clone(&vm));
        Ok(vm)
    }

    /// Release a VM from the device tracking table on close.
    pub fn vm_release(&self, vm_id: u64) {
        self.vms.write().remove(&vm_id);
    }

    /// `BO_ALLOC` ('A', 0).
    pub fn bo_alloc(
        &self,
        client: &ClientHandle,
        req: &AtriumGpuBoAlloc,
    ) -> Result<Arc<Bo<B>>, Errno> {
        if req.size == 0 || (req.flags & !ATRIUM_GPU_BO_VALID_MASK) != 0 {
            return Err(Errno::Einval);
        }
        let vram = (req.flags & ATRIUM_GPU_BO_VRAM) != 0;
        let dcc = (req.flags & ATRIUM_GPU_BO_DCC) != 0;
        if vram && !self.desc.has_device_heap() {
            return Err(Errno::Eopnotsupp);
        }
        if dcc {
            if (self.desc.bind_features & ATRIUM_GPU_BIND_FEAT_DCC) == 0 || !vram {
                return Err(Errno::Eopnotsupp);
            }
            if req.size % (256 * 1024) != 0 {
                return Err(Errno::Einval);
            }
        }

        let heap = if vram {
            HeapKind::Device
        } else {
            HeapKind::System
        };
        let charge_kind = match heap {
            HeapKind::Device => ResourceKind::VramBytes(req.size),
            HeapKind::System => ResourceKind::SystemBytes(req.size),
        };
        let charge = client.account.try_charge(charge_kind)?;

        let flags = BoFlags {
            vram,
            cpu_access: (req.flags & ATRIUM_GPU_BO_CPU_ACCESS) != 0,
            dcc,
            exportable: (req.flags & ATRIUM_GPU_BO_EXPORTABLE) != 0,
            scanout: (req.flags & ATRIUM_GPU_BO_SCANOUT) != 0,
        };
        let hw_bo = self.hw.bo_alloc(req.size, heap, flags)?;
        let id = self.alloc_id();
        let bo = Bo::new(id, self.device_id, req.size, heap, flags, false, charge, hw_bo);
        self.bos.write().insert(id, Arc::clone(&bo));
        Ok(bo)
    }

    /// Release a BO from the device tracking table when all fds/pins drop.
    pub fn bo_release(&self, bo_id: u64) {
        self.bos.write().remove(&bo_id);
    }

    /// `BO_WRITE` ('A', 1) and `BO_READ` ('A', 2) — lock-free usercopy.
    pub fn bo_xfer(&self, bo: &Arc<Bo<B>>, req: &AtriumGpuBoXfer, write: bool) -> Result<(), Errno> {
        if req.pad != 0 || req.len == 0 {
            return Err(Errno::Einval);
        }
        let end = req.offset.checked_add(req.len).ok_or(Errno::Einval)?;
        if end > bo.size() {
            return Err(Errno::Einval);
        }
        if write {
            // Acquire active_writes guard (drops bo.state_mtx before calling hw.bo_xfer).
            let _guard = bo.begin_write()?;
            self.hw.bo_xfer(bo.hw(), req.offset, req.user_ptr, req.len, true)
        } else {
            self.hw.bo_xfer(bo.hw(), req.offset, req.user_ptr, req.len, false)
        }
    }

    /// `BO_MMAP_INFO` ('A', 71).
    pub fn bo_mmap_info(
        &self,
        bo: &Arc<Bo<B>>,
        req: &mut AtriumGpuBoMmapInfo,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuBoMmapInfo>(req.struct_size)?;
        if req._reserved != 0 {
            return Err(Errno::Einval);
        }
        if !bo.flags().cpu_access {
            return Err(Errno::Eacces);
        }
        let info = self.hw.bo_mmap_info(bo.hw())?;
        req.out_offset = info.offset;
        req.out_size = info.size;
        Ok(())
    }

    /// `BO_QUERY` ('A', 72).
    pub fn bo_query(&self, bo: &Arc<Bo<B>>, req: &mut AtriumGpuBoQuery) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuBoQuery>(req.struct_size)?;
        if req._reserved != 0 {
            return Err(Errno::Einval);
        }
        *req = bo.query();
        Ok(())
    }

    /// `BO_SEAL` ('A', 75) — race-free 3-state `Mutable -> Sealing -> Sealed` protocol (Q3).
    pub fn bo_seal(
        &self,
        bo: &Arc<Bo<B>>,
        req: &AtriumGpuBoSeal,
        wait_syncobj: Option<&Arc<Syncobj>>,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuBoSeal>(req.struct_size)?;
        if req.flags != 0 || req._pad != 0 {
            return Err(Errno::Einval);
        }
        if req.wait_syncobj_fd >= 0 && wait_syncobj.is_none() {
            return Err(Errno::Ebadf);
        }
        if req.wait_syncobj_fd < -1 {
            return Err(Errno::Einval);
        }
        if let Some(so) = wait_syncobj {
            if so.device_id() != self.device_id {
                return Err(Errno::Exdev);
            }
        }

        // Step 1: Mutable -> Sealing under bo.state_mtx (non-sleepable; drops mtx).
        match bo.seal_begin()? {
            SealBegin::AlreadySealed => return Ok(()),
            SealBegin::EnteredSealing => {}
        }

        // Step 2: Wait-before-seal with ZERO locks held.
        if let Some(so) = wait_syncobj {
            if let Err(e) = so.check_wait(req.wait_value) {
                bo.seal_abort();
                return Err(e);
            }
        }

        // Step 3 & 4: Under bo.seal_sx.write() (level 3 -> vm.bind_sx level 4, NO mtx held),
        // snapshot bound_vm_ids atomically so no concurrent VM_BIND can race past BO_SEAL,
        // downgrade all bound VM PTEs to read-only, flush TLBs + GL2, and commit Sealed.
        bo.seal_revoke_and_commit(|vm_ids| {
            let bound_vms: Vec<Arc<Vm<B>>> = {
                let map = self.vms.read();
                vm_ids
                    .iter()
                    .filter_map(|id| map.get(id).cloned())
                    .collect()
            };
            for vm in &bound_vms {
                vm.mark_bo_readonly(bo.id());
            }
            let hw_vm_refs: Vec<&B::HwVm> = bound_vms.iter().map(|v| v.hw()).collect();
            self.hw.bo_seal_revoke_writes(bo.hw(), &hw_vm_refs)
        })
    }

    /// `BO_EXPORT_SHARE` ('A', 76).
    pub fn bo_export_share(
        &self,
        bo: &Arc<Bo<B>>,
        req: &AtriumGpuBoExportShare,
    ) -> Result<ShareHandle<B>, Errno> {
        check_struct_size::<AtriumGpuBoExportShare>(req.struct_size)?;
        if req.flags != 0 || req._pad != 0 {
            return Err(Errno::Einval);
        }
        if !bo.flags().exportable || bo.is_imported() {
            return Err(Errno::Eperm);
        }
        Ok(ShareHandle {
            device_id: self.device_id,
            bo: Arc::clone(bo),
        })
    }

    /// `BO_IMPORT_SHARE` ('A', 77) on `device_fd`.
    pub fn bo_import_share(
        &self,
        client: &ClientHandle,
        req: &AtriumGpuBoImportShare,
        share: &ShareHandle<B>,
    ) -> Result<Arc<Bo<B>>, Errno> {
        check_struct_size::<AtriumGpuBoImportShare>(req.struct_size)?;
        if req.flags != 0 {
            return Err(Errno::Einval);
        }
        if share.device_id != self.device_id {
            return Err(Errno::Exdev);
        }
        let charge_kind = match share.bo.heap() {
            HeapKind::Device => ResourceKind::VramBytes(share.bo.size()),
            HeapKind::System => ResourceKind::SystemBytes(share.bo.size()),
        };
        let charge = client.account.try_charge(charge_kind)?;
        let id = self.alloc_id();
        let imported = share.bo.clone_as_imported(id, charge);
        self.bos.write().insert(id, Arc::clone(&imported));
        Ok(imported)
    }

    /// `BO_EXPORT_MAP` ('A', 96) on `bo_fd` (refused while `Sealing` or `Sealed`).
    pub fn bo_export_map(
        &self,
        bo: &Arc<Bo<B>>,
        req: &AtriumGpuBoExportMap,
    ) -> Result<ExportedMap<B>, Errno> {
        check_struct_size::<AtriumGpuBoExportMap>(req.struct_size)?;
        if req.flags != 0 || req._pad != 0 {
            return Err(Errno::Einval);
        }
        if (self.desc.bind_features & ATRIUM_GPU_BIND_FEAT_EXPORT_MAP) == 0 {
            return Err(Errno::Eopnotsupp);
        }
        let handle = bo.begin_export_map()?;
        let vm_obj = self.hw.bo_export_map_object(bo.hw())?;
        Ok(ExportedMap { vm_obj, handle })
    }

    /// `VM_BIND2` ('A', 27) — W^X and `BO_SEAL` enforced.
    pub fn vm_bind2(
        &self,
        vm: &Arc<Vm<B>>,
        bo: &Arc<Bo<B>>,
        req: &mut AtriumGpuVmBind2,
    ) -> Result<(), Errno> {
        if req.pad != 0 {
            return Err(Errno::Einval);
        }
        let va = vm.bind(&self.hw, bo, req.va, req.flags)?;
        req.va = va;
        Ok(())
    }

    /// `VM_UNBIND` ('A', 28).
    pub fn vm_unbind(
        &self,
        vm: &Arc<Vm<B>>,
        bo: &Arc<Bo<B>>,
        req: &AtriumGpuVmUnbind,
    ) -> Result<(), Errno> {
        if req.flags != 0 || req.pad != 0 {
            return Err(Errno::Einval);
        }
        vm.unbind(&self.hw, bo)
    }

    /// `SYNCOBJ_CREATE` ('A', 8).
    pub fn syncobj_create(&self, client: &ClientHandle) -> Result<Arc<Syncobj>, Errno> {
        let charge = client.account.try_charge(ResourceKind::Syncobj)?;
        let id = self.alloc_id();
        Ok(Syncobj::new(id, self.device_id, charge))
    }

    /// `QUEUE_CREATE` ('A', 79) on `vm_fd`.
    pub fn queue_create(
        &self,
        cred: &CallerCred,
        client: &ClientHandle,
        vm: &Arc<Vm<B>>,
        req: &AtriumGpuQueueCreate,
    ) -> Result<Arc<Queue<B>>, Errno> {
        check_struct_size::<AtriumGpuQueueCreate>(req.struct_size)?;
        if req._pad != 0 {
            return Err(Errno::Einval);
        }
        let id = self.alloc_id();
        let q = Queue::create(
            id,
            self.device_id,
            &self.hw,
            &self.desc,
            cred,
            client.allow_user_queues,
            Arc::clone(vm),
            req.family_id,
            req.priority,
            req.flags,
        )?;
        self.queues.write().insert(id, Arc::clone(&q));
        Ok(q)
    }

    pub fn queue_release(&self, queue_id: u64) {
        self.queues.write().remove(&queue_id);
    }

    /// `QUEUE_MAP2` ('A', 82) on user-mode `queue_fd`.
    pub fn queue_map2(
        &self,
        q: &Arc<Queue<B>>,
        req: &mut AtriumGpuQueueMap2,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuQueueMap2>(req.struct_size)?;
        if req._reserved != 0 {
            return Err(Errno::Einval);
        }
        let layout = q.map_user_queue(&self.hw)?;
        req.out_ring_offset = layout.ring_offset;
        req.out_ring_size = layout.ring_size;
        req.out_doorbell_offset = layout.doorbell_offset;
        req.out_doorbell_size = layout.doorbell_size;
        req.out_wptr_offset = layout.wptr_offset;
        req.out_fence_gpu_va = layout.fence_gpu_va;
        Ok(())
    }

    /// `QUEUE_SUBMIT` ('A', 83) for IB queues (GFX / COMPUTE).
    pub fn queue_submit_ib(
        &self,
        cred: &CallerCred,
        q: &Arc<Queue<B>>,
        req: &mut AtriumGpuQueueSubmit,
        in_deps: &[(Arc<Syncobj>, u64)],
        out_deps: Vec<(Arc<Syncobj>, u64)>,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuQueueSubmit>(req.struct_size)?;
        if req.flags != 0 || req._pad2 != 0 {
            return Err(Errno::Einval);
        }
        if req.in_dep_count as usize > ATRIUM_GPU_SUBMIT_MAX_DEPS
            || req.out_dep_count as usize > ATRIUM_GPU_SUBMIT_MAX_DEPS
            || in_deps.len() != req.in_dep_count as usize
            || out_deps.len() != req.out_dep_count as usize
        {
            return Err(Errno::Einval);
        }
        let now_ns = self.hw.monotonic_ns();
        let occluded = self
            .leases
            .is_jail_occluded_suspended(q.account().jail_id(), now_ns);
        let seqno = q.submit_ib(
            &self.hw,
            &self.desc,
            cred,
            req.blob_va,
            req.blob_size,
            in_deps,
            out_deps,
            now_ns,
            occluded,
        )?;
        self.leases.note_activity(now_ns);
        req.out_seqno = seqno;
        Ok(())
    }

    /// `QUEUE_SUBMIT` ('A', 83) for `COPY` queues with pre-copied `AtriumGpuCopyOp` slice.
    pub fn queue_submit_copy(
        &self,
        q: &Arc<Queue<B>>,
        req: &mut AtriumGpuQueueSubmit,
        ops: &[AtriumGpuCopyOp],
        in_deps: &[(Arc<Syncobj>, u64)],
        out_deps: Vec<(Arc<Syncobj>, u64)>,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuQueueSubmit>(req.struct_size)?;
        if req.flags != 0 || req._pad2 != 0 {
            return Err(Errno::Einval);
        }
        if req.in_dep_count as usize > ATRIUM_GPU_SUBMIT_MAX_DEPS
            || req.out_dep_count as usize > ATRIUM_GPU_SUBMIT_MAX_DEPS
            || in_deps.len() != req.in_dep_count as usize
            || out_deps.len() != req.out_dep_count as usize
        {
            return Err(Errno::Einval);
        }
        let now_ns = self.hw.monotonic_ns();
        let seqno = q.submit_copy(&self.hw, ops, in_deps, out_deps, now_ns)?;
        self.leases.note_activity(now_ns);
        req.out_seqno = seqno;
        Ok(())
    }

    /// `VCN_SUBMIT` ('A', 101) on `VIDEO_DEC` / `VIDEO_ENC` `queue_fd`.
    #[allow(clippy::too_many_arguments)]
    pub fn queue_submit_vcn(
        &self,
        q: &Arc<Queue<B>>,
        req: &mut AtriumGpuVcnSubmit,
        bitstream_bo: &Arc<Bo<B>>,
        surface_bo: &Arc<Bo<B>>,
        ref_bos: &[Arc<Bo<B>>],
        params: Vec<u8>,
        feedback_bo: Option<&Arc<Bo<B>>>,
        in_fence: Option<(Arc<Syncobj>, u64)>,
        out_fence: Option<(Arc<Syncobj>, u64)>,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuVcnSubmit>(req.struct_size)?;
        let now_ns = self.hw.monotonic_ns();
        let seqno = q.submit_vcn(
            &self.hw,
            &self.desc,
            req,
            bitstream_bo,
            surface_bo,
            ref_bos,
            params,
            feedback_bo,
            in_fence,
            out_fence,
            now_ns,
        )?;
        self.leases.note_activity(now_ns);
        req.out_seqno = seqno;
        Ok(())
    }

    /// `QUEUE_RESET` ('A', 80).
    pub fn queue_reset(&self, q: &Arc<Queue<B>>, req: &AtriumGpuQueueReset) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuQueueReset>(req.struct_size)?;
        if req.flags != 0 {
            return Err(Errno::Einval);
        }
        q.reset(&self.hw)
    }

    /// `QUEUE_QUERY_FAULT` ('A', 81).
    pub fn queue_query_fault(
        &self,
        q: &Arc<Queue<B>>,
        req: &mut AtriumGpuQueueQueryFault,
    ) -> Result<(), Errno> {
        check_struct_size::<AtriumGpuQueueQueryFault>(req.struct_size)?;
        *req = q.query_fault();
        Ok(())
    }

    // ----------------------------------------------------------------------
    // Hardware -> Front-end ISR / watchdog upcalls (§2.2)
    // ----------------------------------------------------------------------

    pub fn on_fence_complete(&self, queue_id: u64, seqno: u64) {
        let q = self.queues.read().get(&queue_id).cloned();
        if let Some(q) = q {
            let now_ns = self.hw.monotonic_ns();
            q.on_fence_complete(seqno, now_ns);
        }
    }

    pub fn on_queue_fault(
        &self,
        queue_id: u64,
        seqno: u64,
        err: u32,
        fault_va: u64,
        fault_flags: u32,
    ) -> bool {
        let q = self.queues.read().get(&queue_id).cloned();
        if let Some(q) = q {
            let now_ns = self.hw.monotonic_ns();
            return q.on_queue_fault(seqno, err, fault_va, fault_flags, now_ns);
        }
        false
    }

    /// Watchdog tick upcall: sweeps expired `SCHED_JAIL` and `RESP_LEASE` entries
    /// and pushes reverts to hardware. Returns `true` iff the driver must re-arm
    /// its watchdog timer.
    pub fn on_watchdog_tick(&self) -> bool {
        let now_ns = self.hw.monotonic_ns();
        let sweep = self.leases.sweep_expired(now_ns);
        for jid in sweep.reverted_jails {
            let _ = self.hw.apply_jail_sched(
                jid,
                ATRIUM_GPU_PRIORITY_NORMAL,
                SCHED_JAIL_DEFAULT_WEIGHT,
                false,
            );
        }
        if sweep.resp_reverted {
            let _ = self.hw.set_resp_lease(false);
        }
        sweep.any_active
    }

    pub fn is_jail_occluded_suspended(&self, jail_id: i32) -> bool {
        let now_ns = self.hw.monotonic_ns();
        self.leases.is_jail_occluded_suspended(jail_id, now_ns)
    }

    pub fn is_resp_lease_active(&self) -> bool {
        self.leases.is_resp_active()
    }
}
