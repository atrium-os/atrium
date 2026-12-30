// Per-VM GPU virtual address allocator and W^X-enforcing binding table.
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §§2.3, 3.1 (SEC_GPU_WX), 4.3.
// Lock level: `vm.bind_sx` (level 4, strictly inside `bo.seal_sx`, outside `bo.state_mtx`).

use alloc::collections::BTreeMap;
use alloc::sync::Arc;

use super::abi::{
    AtriumGpuCapAddressSpace, Errno, ATRIUM_GPU_BIND_EXEC, ATRIUM_GPU_BIND_READ_ONLY,
    ATRIUM_GPU_BIND_VALID_MASK,
};
use super::account::{Account, Charge, ResourceKind};
use super::backend::{GpuHwBackend, VmProt};
use super::bo::{Bo, SealState};
use super::sync::FeSx;

pub struct VmBinding<B: GpuHwBackend> {
    pub va: u64,
    pub len: u64,
    pub bo: Arc<Bo<B>>,
    pub prot: VmProt,
    _va_charge: Charge,
}

struct VmInner<B: GpuHwBackend> {
    next_va: u64,
    /// Map keyed by `bo.id()` for O(log N) lookup and `VM_UNBIND(vm_fd, bo_fd)`.
    by_bo: BTreeMap<u64, VmBinding<B>>,
}

/// Per-client isolated GPU virtual address space.
pub struct Vm<B: GpuHwBackend> {
    id: u64,
    device_id: u64,
    addr_space: AtriumGpuCapAddressSpace,
    account: Arc<Account>,
    _vm_charge: Charge,
    hw: B::HwVm,
    /// Level 4 sleepable lock (`bo.seal_sx -> vm.bind_sx -> bo.state_mtx`).
    bind_sx: FeSx<VmInner<B>>,
}

impl<B: GpuHwBackend> Vm<B> {
    pub fn new(
        id: u64,
        device_id: u64,
        addr_space: AtriumGpuCapAddressSpace,
        vm_charge: Charge,
        hw: B::HwVm,
    ) -> Arc<Self> {
        let account = Arc::clone(vm_charge.account());
        Arc::new(Self {
            id,
            device_id,
            addr_space,
            account,
            _vm_charge: vm_charge,
            hw,
            bind_sx: FeSx::new(VmInner {
                next_va: addr_space.va_base,
                by_bo: BTreeMap::new(),
            }),
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn device_id(&self) -> u64 {
        self.device_id
    }

    pub fn account(&self) -> &Arc<Account> {
        &self.account
    }

    pub fn hw(&self) -> &B::HwVm {
        &self.hw
    }

    /// Bind `bo` into this VM with strict W^X, `BO_SEAL`, and VA-bounds enforcement.
    /// Returns the assigned GPU virtual address.
    pub fn bind(
        &self,
        hw_backend: &B,
        bo: &Arc<Bo<B>>,
        requested_va: u64,
        flags: u32,
    ) -> Result<u64, Errno> {
        if bo.device_id() != self.device_id {
            return Err(Errno::Exdev);
        }
        if (flags & !ATRIUM_GPU_BIND_VALID_MASK) != 0 {
            return Err(Errno::Einval);
        }

        let read_only = (flags & ATRIUM_GPU_BIND_READ_ONLY) != 0;
        let exec = (flags & ATRIUM_GPU_BIND_EXEC) != 0;

        // Mandatory GPU W^X (SEC_GPU_WX): executable mappings MUST be read-only.
        if exec && !read_only {
            return Err(Errno::Einval);
        }

        let len = bo.size();
        if len == 0 {
            return Err(Errno::Einval);
        }

        let align = self.addr_space.va_align.max(4096);
        let aligned_len = align_up(len, align).ok_or(Errno::Einval)?;
        let va_end_limit = self
            .addr_space
            .va_base
            .checked_add(self.addr_space.va_size)
            .ok_or(Errno::Einval)?;

        // Acquire `bo.seal_sx` (level 3) -> `vm.bind_sx` (level 4) -> `bo.state_mtx` (level 5)
        // so `BO_SEAL` cannot race with an RW `VM_BIND` or miss a newly bound VM.
        bo.with_seal_sx_write(|bound_vm_ids| {
            let mut inner = self.bind_sx.write();

            // Check `BO_SEAL` and `imported` write restrictions.
            if !read_only {
                if bo.is_imported() {
                    return Err(Errno::Eacces);
                }
                match bo.seal_state() {
                    SealState::Mutable => {}
                    SealState::Sealing => return Err(Errno::Ebusy),
                    SealState::Sealed => return Err(Errno::Eacces),
                }
            }

            if inner.by_bo.contains_key(&bo.id()) {
                return Err(Errno::Ebusy);
            }

            let va = if requested_va == 0 {
                let candidate = align_up(inner.next_va, align).ok_or(Errno::Enospc)?;
                let end = candidate.checked_add(aligned_len).ok_or(Errno::Enospc)?;
                if end > va_end_limit {
                    return Err(Errno::Enospc);
                }
                // Ensure no overlap with any fixed-VA binding placed ahead of the bump cursor.
                if has_overlap(&inner.by_bo, candidate, aligned_len) {
                    return Err(Errno::Enospc);
                }
                candidate
            } else {
                if requested_va % align != 0 {
                    return Err(Errno::Einval);
                }
                let end = requested_va.checked_add(aligned_len).ok_or(Errno::Einval)?;
                if requested_va < self.addr_space.va_base || end > va_end_limit {
                    return Err(Errno::Einval);
                }
                if has_overlap(&inner.by_bo, requested_va, aligned_len) {
                    return Err(Errno::Ebusy);
                }
                requested_va
            };

            let va_charge = self.account.try_charge(ResourceKind::VaBytes(aligned_len))?;
            let prot = VmProt {
                read: true,
                write: !read_only,
                exec,
                dcc: bo.flags().dcc,
            };

            hw_backend.vm_map(&self.hw, bo.hw(), 0, va, aligned_len, prot)?;

            if requested_va == 0 {
                inner.next_va = va.saturating_add(aligned_len);
            }
            if !bound_vm_ids.contains(&self.id) {
                bound_vm_ids.push(self.id);
            }
            inner.by_bo.insert(
                bo.id(),
                VmBinding {
                    va,
                    len: aligned_len,
                    bo: Arc::clone(bo),
                    prot,
                    _va_charge: va_charge,
                },
            );
            Ok(va)
        })
    }

    /// Unbind `bo` from this VM and refund its VA charge (`bo.seal_sx -> vm.bind_sx`).
    pub fn unbind(&self, hw_backend: &B, bo: &Arc<Bo<B>>) -> Result<(), Errno> {
        bo.with_seal_sx_write(|bound_vm_ids| {
            let mut inner = self.bind_sx.write();
            let binding = inner.by_bo.remove(&bo.id()).ok_or(Errno::Enoent)?;
            let res = hw_backend.vm_unmap(&self.hw, binding.va, binding.len);
            if let Some(pos) = bound_vm_ids.iter().position(|&id| id == self.id) {
                bound_vm_ids.swap_remove(pos);
            }
            res
        })
    }

    /// Called by `BO_SEAL` under `bo.seal_sx` (level 3 -> level 4) to mark any
    /// existing binding of `bo_id` read-only.
    pub fn mark_bo_readonly(&self, bo_id: u64) {
        let mut inner = self.bind_sx.write();
        if let Some(b) = inner.by_bo.get_mut(&bo_id) {
            b.prot.write = false;
        }
    }

    /// Check if `bo_id` is currently bound in this VM.
    pub fn contains_bo(&self, bo_id: u64) -> bool {
        self.bind_sx.read().by_bo.contains_key(&bo_id)
    }

    /// Query the `VmProt` of a bound BO (used by tests and security audits).
    pub fn binding_prot(&self, bo_id: u64) -> Option<VmProt> {
        self.bind_sx.read().by_bo.get(&bo_id).map(|b| b.prot)
    }

    /// Validate that `[va, va + len)` lies within `[va_base, va_base + va_size)`.
    pub fn validate_va_range(&self, va: u64, len: u64) -> Result<(), Errno> {
        if len == 0 {
            return Err(Errno::Einval);
        }
        let end = va.checked_add(len).ok_or(Errno::Einval)?;
        let limit = self
            .addr_space
            .va_base
            .checked_add(self.addr_space.va_size)
            .ok_or(Errno::Einval)?;
        if va < self.addr_space.va_base || end > limit {
            return Err(Errno::Einval);
        }
        Ok(())
    }
}

fn align_up(val: u64, align: u64) -> Option<u64> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    let mask = align - 1;
    val.checked_add(mask).map(|v| v & !mask)
}

fn has_overlap<B: GpuHwBackend>(by_bo: &BTreeMap<u64, VmBinding<B>>, va: u64, len: u64) -> bool {
    let end = match va.checked_add(len) {
        Some(e) => e,
        None => return true,
    };
    for b in by_bo.values() {
        let b_end = b.va.saturating_add(b.len);
        if va < b_end && b.va < end {
            return true;
        }
    }
    false
}
