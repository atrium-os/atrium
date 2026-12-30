// Buffer Object (`Bo`) lifecycle, 3-state `BO_SEAL` state machine,
// `BO_EXPORT_SHARE`, `BO_EXPORT_MAP`, `BO_QUERY`, and lock-free `BO_XFER`.
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §§2.3, 4.3 (Q3).
// Lock hierarchy:
//   bo.seal_sx (level 3, sleepable) -> vm.bind_sx (level 4) -> bo.state_mtx (level 5, leaf).
// Zero heap allocations occur while holding `bo.state_mtx`.

use alloc::sync::Arc;
use alloc::vec::Vec;

use super::abi::{
    AtriumGpuBoQuery, Errno, ATRIUM_GPU_BOQ_CPU_ACCESS, ATRIUM_GPU_BOQ_IMPORTED,
    ATRIUM_GPU_BOQ_LOST, ATRIUM_GPU_BOQ_SCANOUT, ATRIUM_GPU_BOQ_SEALED, ATRIUM_GPU_HEAP_DEVICE,
    ATRIUM_GPU_HEAP_SYSTEM,
};
use super::account::{Account, Charge};
use super::backend::{BoFlags, GpuHwBackend, HeapKind};
use super::sync::{FeMtx, FeSx};

/// 3-state `BO_SEAL` machine preventing concurrent-mutation TOCTOU races and
/// FreeBSD `WITNESS` sleep-under-`mtx` violations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealState {
    Mutable,
    Sealing,
    Sealed,
}

/// Outcome of step 1 (`seal_begin`) of the 3-state `BO_SEAL` protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealBegin {
    AlreadySealed,
    EnteredSealing,
}

/// Fixed-size leaf state guarded by non-sleepable `state_mtx` (zero heap allocation).
#[derive(Debug)]
struct BoState {
    seal_state: SealState,
    lost: bool,
    active_map_fds: u32,
    active_writes: u32,
    scanout_pins: u32,
}

/// Shared backing state referenced by both the owning `Bo` and every imported
/// handle created via `BO_IMPORT_SHARE` so `sealed`, `lost`, and `scanout_pins`
/// remain live and consistent across all handles.
struct BoShared {
    /// Level 3 sleepable lock serializing `BO_SEAL` PTE revocation AND `VM_BIND`/`VM_UNBIND`
    /// mutations to `bound_vm_ids` (eliminating `BO_SEAL` vs. `VM_BIND` TOCTOU races).
    seal_sx: FeSx<Vec<u64>>,
    /// Level 5 non-sleepable leaf mutex for `SealState`, `lost`, `active_map_fds`, `active_writes`.
    state_mtx: FeMtx<BoState>,
}

/// Shared kernel Buffer Object.
pub struct Bo<B: GpuHwBackend> {
    id: u64,
    device_id: u64,
    size: u64,
    heap: HeapKind,
    flags: BoFlags,
    imported: bool,
    owner: Arc<Account>,
    _charge: Charge,
    hw: B::HwBo,
    shared: Arc<BoShared>,
}

impl<B: GpuHwBackend> Bo<B> {
    fn is_reclaimable_vram(&self) -> bool {
        !self.imported && self.heap == HeapKind::Device && !self.flags.scanout
    }

    pub fn new(
        id: u64,
        device_id: u64,
        size: u64,
        heap: HeapKind,
        flags: BoFlags,
        imported: bool,
        charge: Charge,
        hw: B::HwBo,
    ) -> Arc<Self> {
        let owner = Arc::clone(charge.account());
        if !imported && heap == HeapKind::Device && !flags.scanout {
            owner.adjust_reclaimable_bytes(true, size);
        }
        Arc::new(Self {
            id,
            device_id,
            size,
            heap,
            flags,
            imported,
            owner,
            _charge: charge,
            hw,
            shared: Arc::new(BoShared {
                seal_sx: FeSx::new(Vec::new()),
                state_mtx: FeMtx::new(BoState {
                    seal_state: SealState::Mutable,
                    lost: false,
                    active_map_fds: 0,
                    active_writes: 0,
                    scanout_pins: 0,
                }),
            }),
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn device_id(&self) -> u64 {
        self.device_id
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn heap(&self) -> HeapKind {
        self.heap
    }

    pub fn flags(&self) -> BoFlags {
        self.flags
    }

    pub fn is_imported(&self) -> bool {
        self.imported
    }

    pub fn owner(&self) -> &Arc<Account> {
        &self.owner
    }

    pub fn hw(&self) -> &B::HwBo {
        &self.hw
    }

    pub fn seal_state(&self) -> SealState {
        self.shared.state_mtx.lock().seal_state
    }

    pub fn is_sealed(&self) -> bool {
        self.shared.state_mtx.lock().seal_state == SealState::Sealed
    }

    pub fn is_lost(&self) -> bool {
        self.shared.state_mtx.lock().lost
    }

    pub fn mark_lost(&self) {
        self.shared.state_mtx.lock().lost = true;
    }

    pub fn active_map_fds(&self) -> u32 {
        self.shared.state_mtx.lock().active_map_fds
    }

    pub fn scanout_pins(&self) -> u32 {
        self.shared.state_mtx.lock().scanout_pins
    }

    /// Run `f` while holding `bo.seal_sx.write()` (level 3, ranked above `vm.bind_sx`),
    /// giving exclusive access to `bound_vm_ids` and preventing concurrent `BO_SEAL`
    /// races with `VM_BIND`/`VM_UNBIND`.
    pub fn with_seal_sx_write<R, F>(&self, f: F) -> R
    where
        F: FnOnce(&mut Vec<u64>) -> R,
    {
        let mut bound_vm_ids = self.shared.seal_sx.write();
        f(&mut bound_vm_ids)
    }

    /// Check whether a GPU or CPU write target is permitted (`!imported && Mutable`).
    /// Returns `EBUSY` while `Sealing` and `EACCES` when `Sealed` or `imported`.
    pub fn check_writable(&self) -> Result<(), Errno> {
        if self.imported {
            return Err(Errno::Eacces);
        }
        let s = self.shared.state_mtx.lock();
        match s.seal_state {
            SealState::Mutable => Ok(()),
            SealState::Sealing => Err(Errno::Ebusy),
            SealState::Sealed => Err(Errno::Eacces),
        }
    }

    /// Enter a lock-free `BO_WRITE` critical section (tracks `active_writes` so
    /// `BO_SEAL` cannot race past an in-flight `bo_xfer`).
    pub fn begin_write(self: &Arc<Self>) -> Result<BoWriteGuard<B>, Errno> {
        if self.imported {
            return Err(Errno::Eacces);
        }
        let mut s = self.shared.state_mtx.lock();
        match s.seal_state {
            SealState::Mutable => {
                s.active_writes = s.active_writes.checked_add(1).ok_or(Errno::Ebusy)?;
                Ok(BoWriteGuard {
                    bo: Arc::clone(self),
                })
            }
            SealState::Sealing => Err(Errno::Ebusy),
            SealState::Sealed => Err(Errno::Eacces),
        }
    }

    /// Acquire a direct-CPU-map handle (`BO_EXPORT_MAP`, 'A', 96).
    /// Refused with `EPERM` if not `BO_EXPORTABLE` or `imported`; refused with
    /// `EBUSY`/`EACCES` if `Sealing`/`Sealed` (Q3).
    pub fn begin_export_map(self: &Arc<Self>) -> Result<BoMapHandle<B>, Errno> {
        if !self.flags.exportable || self.imported {
            return Err(Errno::Eperm);
        }
        let mut s = self.shared.state_mtx.lock();
        match s.seal_state {
            SealState::Mutable => {
                s.active_map_fds = s.active_map_fds.checked_add(1).ok_or(Errno::Emfile)?;
                Ok(BoMapHandle {
                    bo: Arc::clone(self),
                })
            }
            SealState::Sealing => Err(Errno::Ebusy),
            SealState::Sealed => Err(Errno::Eacces),
        }
    }

    /// Pin this BO for display scanout (refcounted against the BO and account).
    pub fn pin_scanout(self: &Arc<Self>) -> Result<BoScanoutGuard<B>, Errno> {
        let mut s = self.shared.state_mtx.lock();
        let next = s.scanout_pins.checked_add(1).ok_or(Errno::Ebusy)?;
        if s.scanout_pins == 0 {
            self.owner.adjust_pinned_bytes(true, self.size);
            if self.is_reclaimable_vram() {
                self.owner.adjust_reclaimable_bytes(false, self.size);
            }
        }
        s.scanout_pins = next;
        Ok(BoScanoutGuard {
            bo: Arc::clone(self),
        })
    }

    /// Step 1 of 3-state `BO_SEAL` (under `bo.state_mtx`, non-sleepable):
    ///   - `imported` -> `EPERM`
    ///   - `Sealed` -> `Ok(AlreadySealed)` (idempotent)
    ///   - `Sealing` | `active_map_fds > 0` | `active_writes > 0` -> `EBUSY`
    ///   - `Mutable` -> transitions to `Sealing` and drops `bo.state_mtx`.
    pub fn seal_begin(&self) -> Result<SealBegin, Errno> {
        if self.imported {
            return Err(Errno::Eperm);
        }
        let mut s = self.shared.state_mtx.lock();
        match s.seal_state {
            SealState::Sealed => Ok(SealBegin::AlreadySealed),
            SealState::Sealing => Err(Errno::Ebusy),
            SealState::Mutable => {
                if s.active_map_fds > 0 || s.active_writes > 0 {
                    return Err(Errno::Ebusy);
                }
                s.seal_state = SealState::Sealing;
                Ok(SealBegin::EnteredSealing)
            }
        }
    }

    /// Abort a `Sealing` transition back to `Mutable` (e.g., if `wait_syncobj` or
    /// hardware write revocation failed).
    pub fn seal_abort(&self) {
        let mut s = self.shared.state_mtx.lock();
        if s.seal_state == SealState::Sealing {
            s.seal_state = SealState::Mutable;
        }
    }

    /// Acquire the sleepable `bo.seal_sx` (level 3), pass the live `bound_vm_ids`
    /// slice to `revoke_fn` for write revocation and GPU PTE downgrade, then commit
    /// `Sealing -> Sealed` under `bo.state_mtx` if `revoke_fn` succeeds.
    pub fn seal_revoke_and_commit<F>(&self, revoke_fn: F) -> Result<(), Errno>
    where
        F: FnOnce(&[u64]) -> Result<(), Errno>,
    {
        let bound_vm_ids = self.shared.seal_sx.write();
        match revoke_fn(&bound_vm_ids) {
            Ok(()) => {
                let mut s = self.shared.state_mtx.lock();
                if s.seal_state == SealState::Sealing {
                    s.seal_state = SealState::Sealed;
                }
                Ok(())
            }
            Err(e) => {
                self.seal_abort();
                Err(e)
            }
        }
    }

    /// Build `BO_QUERY` ('A', 72) output.
    pub fn query(&self) -> AtriumGpuBoQuery {
        let s = self.shared.state_mtx.lock();
        let mut out_flags = 0u32;
        if s.seal_state == SealState::Sealed {
            out_flags |= ATRIUM_GPU_BOQ_SEALED;
        }
        if s.lost {
            out_flags |= ATRIUM_GPU_BOQ_LOST;
        }
        if self.flags.scanout {
            out_flags |= ATRIUM_GPU_BOQ_SCANOUT;
        }
        if self.flags.cpu_access {
            out_flags |= ATRIUM_GPU_BOQ_CPU_ACCESS;
        }
        if self.imported {
            out_flags |= ATRIUM_GPU_BOQ_IMPORTED;
        }
        AtriumGpuBoQuery {
            struct_size: core::mem::size_of::<AtriumGpuBoQuery>() as u32,
            _reserved: 0,
            out_size: self.size,
            out_heap_index: match self.heap {
                HeapKind::Device => ATRIUM_GPU_HEAP_DEVICE,
                HeapKind::System => ATRIUM_GPU_HEAP_SYSTEM,
            },
            out_flags,
        }
    }

    /// Create an imported read-only handle sharing the live underlying `BoShared`
    /// state so subsequent `BO_SEAL` and GPU-reset `BOQ_LOST` transitions are
    /// immediately visible to every importer.
    pub fn clone_as_imported(&self, new_id: u64, charge: Charge) -> Arc<Self> {
        let owner = Arc::clone(charge.account());
        Arc::new(Self {
            id: new_id,
            device_id: self.device_id,
            size: self.size,
            heap: self.heap,
            flags: BoFlags {
                vram: self.flags.vram,
                cpu_access: false,
                dcc: self.flags.dcc,
                exportable: false,
                scanout: self.flags.scanout,
            },
            imported: true,
            owner,
            _charge: charge,
            hw: self.hw.clone(),
            shared: Arc::clone(&self.shared),
        })
    }
}

impl<B: GpuHwBackend> Drop for Bo<B> {
    fn drop(&mut self) {
        if self.is_reclaimable_vram() {
            self.owner.adjust_reclaimable_bytes(false, self.size);
        }
    }
}

/// RAII guard for an in-flight `BO_WRITE`.
pub struct BoWriteGuard<B: GpuHwBackend> {
    bo: Arc<Bo<B>>,
}

impl<B: GpuHwBackend> Drop for BoWriteGuard<B> {
    fn drop(&mut self) {
        let mut s = self.bo.shared.state_mtx.lock();
        s.active_writes = s.active_writes.saturating_sub(1);
    }
}

/// RAII guard for an open `BO_EXPORT_MAP` `map_fd` (blocks `BO_SEAL` until closed).
pub struct BoMapHandle<B: GpuHwBackend> {
    bo: Arc<Bo<B>>,
}

impl<B: GpuHwBackend> BoMapHandle<B> {
    pub fn bo(&self) -> &Arc<Bo<B>> {
        &self.bo
    }
}

impl<B: GpuHwBackend> Drop for BoMapHandle<B> {
    fn drop(&mut self) {
        let mut s = self.bo.shared.state_mtx.lock();
        s.active_map_fds = s.active_map_fds.saturating_sub(1);
    }
}

/// RAII guard for a Display 3.2 scanout pin.
pub struct BoScanoutGuard<B: GpuHwBackend> {
    bo: Arc<Bo<B>>,
}

impl<B: GpuHwBackend> Drop for BoScanoutGuard<B> {
    fn drop(&mut self) {
        let mut s = self.bo.shared.state_mtx.lock();
        s.scanout_pins = s.scanout_pins.saturating_sub(1);
        if s.scanout_pins == 0 {
            self.bo.owner.adjust_pinned_bytes(false, self.bo.size);
            if self.bo.is_reclaimable_vram() {
                self.bo.owner.adjust_reclaimable_bytes(true, self.bo.size);
            }
        }
    }
}
