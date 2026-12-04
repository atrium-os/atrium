/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * bo.rs — buffer objects as fd objects, and their bindings into VMs. Was the
 * front-end half of bo.c.
 *
 * A BO is independent of any VM (ABI-v2 principle 4): the same object can be
 * bound into up to ATRIUM_AMD_BO_MAX_BIND VMs at once, each at its own GPU-VA
 * (a compositor importing a client's buffer). Each binding holds a file
 * reference on its VM, so every VM a BO is mapped into outlives the BO, or
 * until VM_UNBIND takes the mapping out (`Bo::unbind`).
 *
 * The backing store (bus_dma System pages or VRAM) is the backend's
 * `struct atrium_amd_bo`, this object's first field.
 *
 * Freeing has to respect the GPU (isolation break 2): on the last close the
 * BO's PTEs are cleared in every VM, and if a queue that ran under one of
 * those VMs may still be using the pages, the BO goes to the deferred-free
 * list (queue.c), whose reaper calls the backend's bo_free and then
 * amd_bo_free_struct once the queues have drained. So the BO is not the file's
 * object: the file holds a `BoFile`, whose drop decides between the two.
 */

use crate::backend::Dev;
use crate::defer::{self, BusyAt};
use crate::quota::{AccountKey, Charge};
use crate::syncobj::SyncObj;
use crate::sys;
use crate::vm::Vm;
use core::ffi::{c_int, c_void};
use core::mem::{MaybeUninit, size_of};
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use kpi::bindings::{self, file, thread, u_long, ucred, vm_map_t, vm_offset_t, vm_ooffset_t, vm_prot_t, vm_size_t};
use kpi::boxed::Box;
use kpi::file::{self as kfile, FileRef};
use kpi::kobj::AsCType;
use kpi::prelude::*;
use kpi::sync::mtx::{Mutex, mtx_init, mtx_lock};
use kpi::sync::sx::{SxLock, sx_init, sx_slock, sx_xlock};
use kpi::vmem::Fit;
use kpi::ErrCode;

const MAX_BIND: usize = sys::ATRIUM_AMD_BO_MAX_BIND as usize;
const PAGE_SIZE: u64 = bindings::PAGE_SIZE as u64;

/// One mapping of the BO into a VM: the VM (held), and the range it occupies there.
struct Binding {
    vm: FileRef<Vm>,
    gpu_va: u64,
}

/// The BO's bindings, and what unbinds left behind.
struct Binds {
    slots: [Option<Binding>; MAX_BIND],
    /// Queues that were busy under a VM when the BO was unbound from it and could not be
    /// shown to be done with its pages then. The last close waits for them too, as for a
    /// VM the BO is still bound in.
    stale: Option<BusyAt>,
}

#[repr(C)]
pub struct Bo {
    /// The backend's part. Must stay the first field (C casts between the two).
    pub(crate) hw: sys::atrium_amd_bo,
    /// Active references from `BoFile`, `BoShare`, and live `mmap` VM objects.
    refs: AtomicUsize,
    /// Sealed read-only (`BO_SEAL`).
    sealed: AtomicBool,
    /// Busy GPU queues collected by `BoFile::drop` / `unbind` before refcount drops to 0.
    stale: Mutex<Option<BusyAt>>,
    /// What the BO holds against its allocator's account (quota.rs); `None` until charged.
    charge: Option<Charge>,
}

// SAFETY: backing pages are immutable until refcount hits 0; mutable fields use atomics/mutex.
unsafe impl Send for Bo {}
unsafe impl Sync for Bo {}

impl Bo {
    pub fn as_c(&self) -> *mut sys::atrium_amd_bo {
        core::ptr::from_ref(&self.hw).cast_mut()
    }

    pub fn dev(&self) -> Dev {
        // SAFETY: set at creation from a live device, which outlives its BOs.
        unsafe { Dev::from_raw(self.hw.sc) }
    }

    pub fn size(&self) -> u64 {
        self.hw.size
    }

    /// The bytes the BO spans in a VM or mmap: whole pages.
    pub fn span(&self) -> u64 {
        self.hw.npages as u64 * PAGE_SIZE
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed.load(Ordering::Acquire)
    }

    pub fn inc_ref(&self) {
        let prev = self.refs.fetch_add(1, Ordering::Relaxed);
        debug_assert!(prev > 0);
    }

    fn note_stale(&self, at: BusyAt) {
        if at.mask == 0 && at.uq == 0 {
            return;
        }
        let mut g = mtx_lock(&self.stale);
        *g = Some(match *g {
            Some(old) => old.then(&at),
            None => at,
        });
    }

    unsafe fn dec_ref(raw: *mut Bo) {
        if unsafe { (*raw).refs.fetch_sub(1, Ordering::Release) } == 1 {
            core::sync::atomic::fence(Ordering::Acquire);
            let mut bo = unsafe { Box::<Bo>::from_raw(raw) };
            let dev = bo.dev();
            let at = bo.stale.get_mut().take();
            if let Some(at) = at {
                if at.mask != 0 || at.uq != 0 {
                    defer::defer(dev, bo, at);
                    return;
                }
            }
            free_backing(dev, &mut bo);
        }
    }

    /// The BO's pages as the backend's array (bus addresses, or VRAM offsets).
    fn pages(&self) -> &[bindings::bus_addr_t] {
        // SAFETY: the backend allocated `npages` entries and frees them only in bo_free, which
        // runs after every binding and ref is gone.
        unsafe { core::slice::from_raw_parts(self.hw.pages, self.hw.npages as usize) }
    }

    fn seal(&self) {
        self.sealed.store(true, Ordering::Release);
        self.dev().bo_seal_revoke_writes(self.as_c());
    }
}

/// What a BO fd's file holds (`BO_ALLOC` or `BO_IMPORT_SHARE`). Each `BoFile` tracks its
/// own VM bindings and releases them on close before dropping its ref on `Bo`.
pub struct BoFile {
    bo: NonNull<Bo>,
    binds: SxLock<Binds>,
    imported: bool,
}

// SAFETY: as Bo; binds behind SxLock.
unsafe impl Send for BoFile {}
unsafe impl Sync for BoFile {}

kpi::file_ops!(BoFile, |ops| {
    ops.fo_ioctl = Some(bo_ioctl);
    ops.fo_mmap = Some(bo_mmap);
});

impl core::ops::Deref for BoFile {
    type Target = Bo;
    fn deref(&self) -> &Bo {
        // SAFETY: `self` holds a live refcount on `Bo` until `BoFile::drop`.
        unsafe { self.bo.as_ref() }
    }
}

impl BoFile {
    fn from_bo_ref(bo: NonNull<Bo>, imported: bool) -> Box<BoFile> {
        let f = Box::new(
            BoFile {
                bo,
                binds: SxLock::new(Binds { slots: [const { None }; MAX_BIND], stale: None }),
                imported,
            },
            M_WAITOK,
        );
        // SAFETY: boxed, never moves again.
        unsafe { sx_init(Pin::new_unchecked(&f.binds), c"amdbobind") };
        f
    }

    /// The BO's base GPU-VA in `vm`, if bound via this fd.
    pub fn gpu_va(&self, vm: &Vm) -> Option<u64> {
        let binds = sx_slock(&self.binds);
        binds
            .slots
            .iter()
            .flatten()
            .find(|b| core::ptr::eq(&*b.vm, vm))
            .map(|b| b.gpu_va)
    }

    /// Bind into `vm` at `va` (0: the arena picks one). Takes its own reference on the VM.
    pub fn bind(&self, vm: &FileRef<Vm>, va: u64, flags: u32) -> Result<u64> {
        let ro = sys::ATRIUM_GPU_BIND_READONLY as u32;
        let exec = sys::ATRIUM_GPU_BIND_EXEC as u32;
        if flags & !(ro | exec) != 0 {
            return Err(EINVAL);
        }
        if self.is_sealed() && flags & ro == 0 {
            return Err(EPERM);
        }
        // GPU W^X (ABI 2.3 §5.4): executable only if read-only.
        if flags & exec != 0 && flags & ro == 0 {
            return Err(EINVAL);
        }
        let mut prot: u32 = 0;
        if flags & ro == 0 {
            prot |= sys::AMD_VM_WRITE as u32;
        }
        if flags & exec != 0 {
            prot |= sys::AMD_VM_EXEC as u32;
        }
        let span = self.span();
        let mut binds = sx_xlock(&self.binds);

        // A BO maps at most once per VM on this fd.
        if binds.slots.iter().flatten().any(|b| core::ptr::eq(&*b.vm, &**vm)) {
            return Err(EBUSY);
        }
        let slot = binds.slots.iter().position(Option::is_none).ok_or(ENOSPC)?;

        let addr = if va != 0 {
            if va & (PAGE_SIZE - 1) != 0 || va.checked_add(span).is_none() {
                return Err(EINVAL);
            }
            vm.arena.alloc_at(va, span)?;
            va
        } else {
            vm.arena.alloc(span, Fit::Next).map_err(|_| ENOSPC)?
        };

        let dev = self.dev();
        let vram = self.hw.vram != 0;
        for (i, &page) in self.pages().iter().enumerate() {
            let pva = addr + i as u64 * PAGE_SIZE;
            if let Err(e) = dev.map_page(vm.as_c(), pva, page as u64, vram, prot) {
                for j in 0..i {
                    dev.unmap_page(vm.as_c(), addr + j as u64 * PAGE_SIZE);
                }
                if i > 0 {
                    dev.vm_flush(vm.as_c());
                }
                // SAFETY: [addr, addr + span) was reserved above and unmapped.
                unsafe { vm.arena.free(addr, span) };
                return Err(e);
            }
        }
        dev.vm_flush(vm.as_c());
        binds.slots[slot] = Some(Binding { vm: vm.clone(), gpu_va: addr });
        Ok(addr)
    }

    /// VM_UNBIND: take this fd's mapping out of `vm`, batch-flush TLBs, preempt active queues.
    pub fn unbind(&self, vm: &Vm) -> Result<()> {
        let dev = self.dev();
        let span = self.span();
        let mut binds = sx_xlock(&self.binds);
        let slot = binds
            .slots
            .iter()
            .position(|b| b.as_ref().is_some_and(|b| core::ptr::eq(&*b.vm, vm)))
            .ok_or(ENOENT)?;
        let b = binds.slots[slot].take().ok_or(ENOENT)?;
        for i in 0..self.hw.npages as u64 {
            dev.unmap_page(b.vm.as_c(), b.gpu_va + i * PAGE_SIZE);
        }
        dev.vm_flush(b.vm.as_c());
        // SAFETY: the binding's reserved range, unmapped and flushed above.
        unsafe { b.vm.arena.free(b.gpu_va, span) };
        // SAFETY: the VM is held by the binding until it drops below.
        let vmid = unsafe { (*b.vm.as_c()).vmid };
        let mut at = dev.busy_snapshot(&[vmid]);
        if at.uq != 0 {
            at.uq = dev.uq_preempt(at.uq);
        }
        if at.mask != 0 || at.uq != 0 {
            binds.stale = Some(match binds.stale {
                Some(old) => old.then(&at),
                None => at,
            });
        }
        drop(binds);
        drop(b);
        Ok(())
    }
}

impl Drop for BoFile {
    fn drop(&mut self) {
        let bo = unsafe { self.bo.as_ref() };
        let dev = bo.dev();
        let span = bo.span();
        let npages = bo.hw.npages as u64;
        let mut vmids = [0u16; MAX_BIND];
        let mut n = 0;

        let binds = self.binds.get_mut();
        for b in binds.slots.iter().flatten() {
            for i in 0..npages {
                dev.unmap_page(b.vm.as_c(), b.gpu_va + i * PAGE_SIZE);
            }
            dev.vm_flush(b.vm.as_c());
            // SAFETY: the binding's reserved range, unmapped and flushed above.
            unsafe { b.vm.arena.free(b.gpu_va, span) };
            // SAFETY: the VM is held by the binding.
            vmids[n] = unsafe { (*b.vm.as_c()).vmid };
            n += 1;
        }
        let mut at = dev.busy_snapshot(&vmids[..n]);
        if at.uq != 0 {
            at.uq = dev.uq_preempt(at.uq);
        }
        if let Some(old) = binds.stale.take() {
            at = old.then(&at);
        }
        bo.note_stale(at);
        for b in binds.slots.iter_mut() {
            *b = None;
        }
        // SAFETY: `self.bo` holds one refcount on `Bo`.
        unsafe { Bo::dec_ref(self.bo.as_ptr()) };
    }
}

/// An immutable cross-process share handle (`BO_EXPORT_SHARE` -> `BO_IMPORT_SHARE`).
pub struct BoShare(NonNull<Bo>);

unsafe impl Send for BoShare {}
unsafe impl Sync for BoShare {}

kpi::file_ops!(BoShare);

impl BoShare {
    fn bo(&self) -> &Bo {
        // SAFETY: holds one refcount on `Bo`.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for BoShare {
    fn drop(&mut self) {
        // SAFETY: `self.0` holds one refcount on `Bo`.
        unsafe { Bo::dec_ref(self.0.as_ptr()) };
    }
}

fn errno(r: Result<()>) -> c_int {
    match r {
        Ok(()) => 0,
        Err(e) => e.as_c_type(),
    }
}

unsafe extern "C" fn bo_ioctl(
    fp: *mut file,
    com: u_long,
    data: *mut c_void,
    _cred: *mut ucred,
    _td: *mut thread,
) -> c_int {
    // SAFETY: held BoFile whose f_data is `&BoFile`.
    let bf = unsafe { &*(*fp).f_data.cast::<BoFile>() };
    let bo: &Bo = bf;
    match com {
        sys::ATRIUM_RS_IOC_BO_MMAP_INFO => {
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_mmap_info>() };
            if a.struct_size as usize != size_of::<sys::atrium_gpu_bo_mmap_info>() || a._reserved != 0 {
                return EINVAL.as_c_type();
            }
            if bo.hw.cpu_access == 0 {
                return ENODEV.as_c_type();
            }
            a.out_offset = 0;
            a.out_size = bo.span();
            0
        }
        sys::ATRIUM_RS_IOC_BO_QUERY => {
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_query>() };
            if a.struct_size as usize != size_of::<sys::atrium_gpu_bo_query>() || a._reserved != 0 {
                return EINVAL.as_c_type();
            }
            a.out_size = bo.size();
            a.out_heap_index = if bo.hw.vram != 0 {
                sys::ATRIUM_GPU_HEAP_DEVICE as u32
            } else {
                sys::ATRIUM_GPU_HEAP_SYSTEM as u32
            };
            let mut flags = 0u32;
            if bo.is_sealed() {
                flags |= sys::ATRIUM_GPU_BOQ_SEALED as u32;
            }
            if bo.hw.cpu_access != 0 {
                flags |= sys::ATRIUM_GPU_BOQ_CPU_ACCESS as u32;
            }
            if bf.imported {
                flags |= sys::ATRIUM_GPU_BOQ_IMPORTED as u32;
            }
            a.out_flags = flags;
            0
        }
        sys::ATRIUM_RS_IOC_BO_SEAL => {
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_seal>() };
            errno((|| {
                if a.struct_size as usize != size_of::<sys::atrium_gpu_bo_seal>()
                    || a.flags != 0
                    || a._pad != 0
                {
                    return Err(EINVAL);
                }
                if a.wait_syncobj_fd >= 0 {
                    let so = FileRef::<SyncObj>::get(a.wait_syncobj_fd)?;
                    if so.dev().raw() != bo.dev().raw() {
                        return Err(EXDEV);
                    }
                    let r = so.wait(a.wait_value, 10_000);
                    if r != 0 {
                        return Err(ErrCode::from(r));
                    }
                }
                bo.seal();
                Ok(())
            })())
        }
        sys::ATRIUM_RS_IOC_BO_EXPORT_SHARE => {
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_export_share>() };
            errno((|| {
                if a.struct_size as usize != size_of::<sys::atrium_gpu_bo_export_share>()
                    || a.flags != 0
                    || a._pad != 0
                {
                    return Err(EINVAL);
                }
                bo.inc_ref();
                let share = Box::new(BoShare(bf.bo), M_WAITOK);
                a.out_share_fd = kfile::install(share, bindings::FREAD as c_int)?;
                Ok(())
            })())
        }
        _ => ENOTTY.as_c_type(),
    }
}

unsafe extern "C" fn bo_mmap(
    fp: *mut file,
    map: vm_map_t,
    addr: *mut vm_offset_t,
    size: vm_size_t,
    prot: vm_prot_t,
    cap_maxprot: vm_prot_t,
    flags: c_int,
    foff: vm_ooffset_t,
    td: *mut thread,
) -> c_int {
    let bf = unsafe { &*(*fp).f_data.cast::<BoFile>() };
    unsafe { bf.dev().bo_mmap(bf.as_c(), map, addr, size, prot, cap_maxprot, flags, foff, td) }
}

/// BO_IMPORT_SHARE on `device_fd`: materialize a new `bo_fd` for the shared BO.
pub fn import_share_fd(dev: Dev, share_fd: c_int) -> Result<c_int> {
    let share = FileRef::<BoShare>::get(share_fd)?;
    if share.bo().dev().raw() != dev.raw() {
        return Err(EXDEV);
    }
    share.bo().inc_ref();
    let f = BoFile::from_bo_ref(share.0, true);
    kfile::install(f, (bindings::FREAD | bindings::FWRITE) as c_int)
}

/// Free a BO's backing store (bo_count--) and give its charge back. Only once no queue can
/// still reach it: at the last close, or from the deferred-free reaper.
pub(crate) fn free_backing(dev: Dev, bo: &mut Bo) {
    dev.bo_free(&mut bo.hw);
    if let Some(c) = bo.charge.take() {
        dev.state().quotas.uncharge(c);
    }
}

/// BO_ALLOC: a BO of `size` bytes with placement `flags`, as an fd.
pub fn create_fd(dev: Dev, size: u64, flags: u32) -> Result<c_int> {
    create_fd_with_account(dev, AccountKey::Uid(dev.cur_ruid()), size, flags)
}

pub fn create_fd_with_account(dev: Dev, account: AccountKey, size: u64, flags: u32) -> Result<c_int> {
    let mut hw: sys::atrium_amd_bo = unsafe { MaybeUninit::zeroed().assume_init() };
    hw.sc = dev.raw();
    if size == 0 || size > sys::ATRIUM_AMD_BO_MAX_PAGES as u64 * PAGE_SIZE {
        return Err(EINVAL);
    }
    let vram = flags & sys::ATRIUM_GPU_BO_VRAM as u32 != 0;
    let bytes = (size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    if vram && dev.caps().vram_bytes == 0 {
        return Err(EOPNOTSUPP);
    }
    let charge = dev.state().quotas.charge_for(dev, account, vram, bytes)?;
    let mut bo: Box<Bo> = Box::new(
        Bo {
            hw,
            refs: AtomicUsize::new(1),
            sealed: AtomicBool::new(false),
            stale: Mutex::new(None),
            charge: None,
        },
        M_WAITOK,
    );
    unsafe { mtx_init(Pin::new_unchecked(&bo.stale), c"amdbostale", None, None) };
    if let Err(e) = dev.bo_alloc(&mut bo.hw, size, flags) {
        dev.state().quotas.uncharge(charge);
        return Err(e);
    }
    bo.charge = Some(charge);
    let raw = unsafe { NonNull::new_unchecked(Box::into_raw(bo)) };
    let f = BoFile::from_bo_ref(raw, false);
    kfile::install(f, (bindings::FREAD | bindings::FWRITE) as c_int)
}

/// Exported to C `amd_bo_pg_ctor`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_bo_ref(bo: *mut c_void) {
    let bo = unsafe { &*bo.cast::<Bo>() };
    bo.inc_ref();
}

/// Exported to C `amd_bo_pg_dtor`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_bo_unref(bo: *mut c_void) {
    unsafe { Bo::dec_ref(bo.cast::<Bo>()) };
}

// --- exports for C ---

/// For the display module (through the vtable): resolve a BO fd. The caller fdrop()s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_bo_fget(
    _td: *mut thread,
    fd: c_int,
    out_fp: *mut *mut file,
    out_bo: *mut *mut sys::atrium_amd_bo,
) -> c_int {
    match FileRef::<BoFile>::get(fd) {
        Ok(r) => {
            unsafe {
                *out_bo = r.as_c();
                *out_fp = r.into_raw();
            }
            0
        }
        Err(e) => e.as_c_type(),
    }
}

