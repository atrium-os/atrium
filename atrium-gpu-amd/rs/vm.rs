/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * vm.rs — per-process GPU address spaces (ABI-v2 §5.2) as fd objects. Was the
 * front-end half of vm.c.
 *
 * The hardware address space (VMID, page tables, the per-context PT base) is
 * the backend's: `struct atrium_amd_vm`, set up and torn down through the
 * backend vtable (vm.c for amd). It is this object's first field, so the
 * backend's pointer and ours are the same address.
 *
 * What the front-end adds is the VM's GPU-VA window as a vmem arena, so a freed
 * BO's range is reused (a bump pointer ran a long-lived client out of VA), and
 * the lifetime: every BO bound here holds a file reference on the VM, so the
 * VM is torn down only after the last of them is gone.
 */

use crate::backend::Dev;
use crate::quota::AccountKey;
use crate::sys;
use core::ffi::c_int;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, Ordering};
use kpi::bindings;
use kpi::boxed::Box;
use kpi::file as kfile;
use kpi::prelude::*;
use kpi::vmem::{Fit, VmemArena};

/// Required GPU-VA alignment for GFX12 DCC surfaces (256 KiB).
pub const DCC_VA_ALIGN: u64 = 256 * 1024;
const DCC_ARENA_BYTES: u64 = 16u64 << 30;
const DCC_SPLIT_MIN_BYTES: u64 = 32u64 << 30;

#[repr(C)]
pub struct Vm {
    /// The backend's part. Must stay the first field (C casts between the two).
    hw: sys::atrium_amd_vm,
    /// The GPU-VA window, next-fit so a just-freed range is handed out last.
    pub arena: VmemArena,
    /// Top-window 256 KiB-aligned GPU-VA arena reserved for `BO_DCC` mappings.
    dcc_arena: Option<VmemArena>,
    dcc_base: u64,
    dcc_size: u64,
    /// Quota owner and user-mode queue capability minted onto this VM.
    pub account: AccountKey,
    pub minted: bool,
    pub allow_user_queues: bool,
    /// True iff minted with ATRIUM_GPU_CLIENT_COMPOSITOR after compositor_lease verification.
    pub is_compositor: bool,
    /// Per-VM scheduler weight (1..=10000; default 100), applied to queues on creation/SET_WEIGHT.
    pub sched_weight: AtomicU32,
    /// vm_setup succeeded, so drop must run vm_teardown.
    live: bool,
}

// SAFETY: the backend serialises its own hardware state (sc->lock); the arenas have their own locks.
unsafe impl Send for Vm {}
unsafe impl Sync for Vm {}

kpi::file_ops!(Vm, |ops| {
    // QUEUE_CREATE (uqueue.rs): a queue is made on the VM it runs in.
    ops.fo_ioctl = Some(crate::uqueue::vm_ioctl);
});

impl Vm {
    pub fn as_c(&self) -> *mut sys::atrium_amd_vm {
        core::ptr::from_ref(&self.hw).cast_mut()
    }

    pub fn dev(&self) -> Dev {
        // SAFETY: set at creation from a live device, which outlives its VMs.
        unsafe { Dev::from_raw(self.hw.sc) }
    }

    /// Reserve a GPU-VA range of `span` bytes, aligned to `DCC_VA_ALIGN` when `dcc` is set.
    pub fn alloc_va(&self, span: u64, dcc: bool) -> Result<u64> {
        if dcc {
            let arena = self.dcc_arena.as_ref().ok_or(ENOSPC)?;
            arena.alloc(span, Fit::Next).map_err(|_| ENOSPC)
        } else {
            self.arena.alloc(span, Fit::Next).map_err(|_| ENOSPC)
        }
    }

    /// Reserve a fixed `[va, va + span)` GPU-VA range, enforcing alignment and arena bounds.
    pub fn alloc_va_at(&self, va: u64, span: u64, dcc: bool) -> Result<()> {
        let align = if dcc { DCC_VA_ALIGN } else { bindings::PAGE_SIZE as u64 };
        let end = va.checked_add(span).ok_or(EINVAL)?;
        if va & (align - 1) != 0 {
            return Err(EINVAL);
        }
        if let Some(ref dcc_arena) = self.dcc_arena {
            let dcc_end = self.dcc_base + self.dcc_size;
            if va >= self.dcc_base && end <= dcc_end {
                return dcc_arena.alloc_at(va, span);
            }
            if end > self.dcc_base && va < dcc_end {
                return Err(EINVAL);
            }
        }
        self.arena.alloc_at(va, span)
    }

    /// Return a previously reserved `[va, va + span)` range to the owning GPU-VA arena.
    ///
    /// # Safety
    /// The range must be currently unmapped and FLUSHed in hardware before freeing.
    pub unsafe fn free_va(&self, va: u64, span: u64) {
        if self.dcc_arena.is_some()
            && va >= self.dcc_base
            && va.saturating_add(span) <= self.dcc_base + self.dcc_size
        {
            if let Some(ref dcc_arena) = self.dcc_arena {
                // SAFETY: caller guarantees `[va, va + span)` is unmapped and TLB-flushed.
                unsafe { dcc_arena.free(va, span) };
            }
        } else {
            // SAFETY: caller guarantees `[va, va + span)` is unmapped and TLB-flushed.
            unsafe { self.arena.free(va, span) };
        }
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        if self.live {
            // Stops every queue still programmed under the VMID, then frees the page tables
            // and the VMID (vm.c). Every BO bound here is gone: each held a VM reference.
            let dev = self.dev();
            dev.vm_teardown(&mut self.hw);
        }
        // The arenas drop after this, empty.
    }
}

/// The GPU-VA window every VM gets: [BO_VA_BASE, BO_VA_BASE + VM_MAX_BO pages).
const VA_BASE: u64 = sys::ATRIUM_AMD_BO_VA_BASE as u64;
const VA_SIZE: u64 = sys::ATRIUM_AMD_VM_MAX_BO as u64 * bindings::PAGE_SIZE as u64;

/// VM_CREATE: stand up a hardware address space and return it as an fd.
pub fn create_fd(dev: Dev) -> Result<c_int> {
    create_fd_with_profile(dev, AccountKey::Uid(dev.cur_ruid()), false, false, false, 100)
}

pub fn create_fd_with_profile(
    dev: Dev,
    account: AccountKey,
    minted: bool,
    allow_user_queues: bool,
    is_compositor: bool,
    sched_weight: u32,
) -> Result<c_int> {
    let weight = if sched_weight == 0 { 100 } else { sched_weight.min(10_000) };
    let caps = dev.caps();
    let va_base = if caps.va_size != 0 { caps.va_base } else { VA_BASE };
    let va_size = if caps.va_size != 0 { caps.va_size } else { VA_SIZE };
    let (main_size, dcc_arena, dcc_base, dcc_size) =
        if va_size >= DCC_SPLIT_MIN_BYTES && (va_base & (DCC_VA_ALIGN - 1)) == 0 {
            let main_sz = va_size - DCC_ARENA_BYTES;
            let dcc_b = va_base + main_sz;
            let dcc_a = VmemArena::new(
                c"atrium_amd_dcc_va",
                dcc_b,
                DCC_ARENA_BYTES,
                DCC_VA_ALIGN,
            )?;
            (main_sz, Some(dcc_a), dcc_b, DCC_ARENA_BYTES)
        } else {
            (va_size, None, 0, 0)
        };
    let arena = VmemArena::new(c"atrium_amd_va", va_base, main_size, bindings::PAGE_SIZE as u64)?;
    // SAFETY: the backend struct is plain pointers, integers and DMA-page records, for
    // which all-zero is the state vm_setup expects (the C front-end used M_ZERO).
    let mut hw: sys::atrium_amd_vm = unsafe { MaybeUninit::zeroed().assume_init() };
    hw.sc = dev.raw();
    hw.jail_id = match account {
        AccountKey::Jail(j) => j,
        AccountKey::Uid(_) => 0,
    };
    let mut vm: Box<Vm> = Box::new(
        Vm {
            hw,
            arena,
            dcc_arena,
            dcc_base,
            dcc_size,
            account,
            minted,
            allow_user_queues,
            is_compositor,
            sched_weight: AtomicU32::new(weight),
            live: false,
        },
        M_WAITOK,
    );
    // Self-cleaning on failure (vm.c), so a failed setup leaves nothing to tear down.
    dev.vm_setup(&mut vm.hw)?;
    vm.live = true;
    kfile::install(vm, (bindings::FREAD | bindings::FWRITE) as c_int)
}
