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
use crate::quota::{AccountKey, Charge, Quotas};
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
use kpi::ErrCode;

const MAX_BIND: usize = sys::ATRIUM_AMD_BO_MAX_BIND as usize;
const EVICT_MAX_BIND: usize = MAX_BIND * 4;
const PAGE_SIZE: u64 = bindings::PAGE_SIZE as u64;

struct EvictBind {
    vm: FileRef<Vm>,
    gpu_va: u64,
    prot: u32,
}

pub(crate) struct EvictBinds {
    entries: [Option<EvictBind>; EVICT_MAX_BIND],
    overflow: bool,
}

struct VramNode {
    id: u64,
    bo: NonNull<Bo>,
    next: Option<Box<VramNode>>,
}

struct VramList {
    next_id: u64,
    head: Option<Box<VramNode>>,
}

/// Live VRAM-resident BOs registered on `DevState` for Gap 5 proactive eviction.
pub struct VramBos(SxLock<VramList>);

// SAFETY: pointers are only dereferenced while protected by `VramBos` lock or after
// `try_inc_ref` succeeds while `Bo::dec_ref` unregisters under this lock before freeing.
unsafe impl Send for VramBos {}
unsafe impl Sync for VramBos {}

impl VramBos {
    pub fn new() -> Self {
        Self(SxLock::new(VramList { next_id: 1, head: None }))
    }

    /// # Safety
    /// `self` does not move again.
    pub unsafe fn init(&self) {
        unsafe { sx_init(Pin::new_unchecked(&self.0), c"amdvrambos") };
    }

    pub fn register(&self, bo: NonNull<Bo>) {
        let mut node = Box::new(VramNode { id: 0, bo, next: None }, M_WAITOK);
        let mut list = sx_xlock(&self.0);
        node.id = list.next_id;
        list.next_id = list.next_id.saturating_add(1);
        node.next = list.head.take();
        list.head = Some(node);
    }

    pub fn unregister(&self, target: NonNull<Bo>) {
        let mut list = sx_xlock(&self.0);
        let mut keep: Option<Box<VramNode>> = None;
        let mut cur = list.head.take();
        while let Some(mut n) = cur {
            cur = n.next.take();
            if n.bo != target {
                n.next = keep.take();
                keep = Some(n);
            }
        }
        // Reverse `keep` back onto `list.head`? Wait: `unregister` reverses list order!
        // Preserving descending `id` order keeps `snapshot_next` cursor traversal exact.
        let mut ordered: Option<Box<VramNode>> = None;
        while let Some(mut n) = keep {
            keep = n.next.take();
            n.next = ordered.take();
            ordered = Some(n);
        }
        list.head = ordered;
    }

    fn snapshot_next(&self, cursor: &mut u64) -> ([Option<BoRef>; 64], usize) {
        let mut out: [Option<BoRef>; 64] = [const { None }; 64];
        let mut count = 0usize;
        let bound = *cursor;
        if bound == 0 {
            return (out, 0);
        }
        let list = sx_xlock(&self.0);
        let mut cur = list.head.as_deref();
        let mut last_id = 0u64;
        while let Some(n) = cur {
            if n.id >= bound {
                cur = n.next.as_deref();
                continue;
            }
            if count >= out.len() {
                break;
            }
            last_id = n.id;
            // SAFETY: node is removed in `Bo::dec_ref` under this lock before freeing `Bo`.
            let bo_ref = unsafe { n.bo.as_ref() };
            if bo_ref.try_inc_ref() {
                out[count] = Some(BoRef(n.bo));
                count += 1;
            }
            cur = n.next.as_deref();
        }
        *cursor = if cur.is_some() { last_id } else { 0 };
        (out, count)
    }
}

struct BoRef(NonNull<Bo>);

impl Drop for BoRef {
    fn drop(&mut self) {
        // SAFETY: `BoRef` owns one incremented ref on `Bo`.
        unsafe { Bo::dec_ref(self.0.as_ptr()) };
    }
}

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
    /// Active CPU mmap pager references (blocks Gap 5 VRAM->GTT eviction).
    mmap_refs: AtomicUsize,
    /// Active VM bindings mirrored for Gap 5 VRAM->GTT PTE migration.
    pub(crate) evict_binds: SxLock<EvictBinds>,
    /// What the BO holds against its allocator's account (quota.rs); `None` until charged.
    charge: Mutex<Option<Charge>>,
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

    pub fn try_inc_ref(&self) -> bool {
        self.refs
            .fetch_update(Ordering::Acquire, Ordering::Relaxed, |cur| {
                if cur > 0 { Some(cur + 1) } else { None }
            })
            .is_ok()
    }

    fn record_evict_bind(eb: &mut EvictBinds, vm: FileRef<Vm>, gpu_va: u64, prot: u32) {
        if let Some(slot) = eb.entries.iter_mut().find(|e| e.is_none()) {
            *slot = Some(EvictBind { vm, gpu_va, prot });
        } else {
            eb.overflow = true;
        }
    }

    fn remove_evict_bind(&self, vm: &Vm, gpu_va: u64) {
        let mut eb = sx_xlock(&self.evict_binds);
        for slot in eb.entries.iter_mut() {
            if slot
                .as_ref()
                .is_some_and(|e| core::ptr::eq(&*e.vm, vm) && e.gpu_va == gpu_va)
            {
                *slot = None;
                break;
            }
        }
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
            let dev = unsafe { (*raw).dev() };
            let ptr = unsafe { NonNull::new_unchecked(raw) };
            dev.state().vram_bos.unregister(ptr);
            let mut bo = unsafe { Box::<Bo>::from_raw(raw) };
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
        if self.hw.dcc != 0 {
            if flags & exec != 0 {
                return Err(EINVAL);
            }
            prot |= sys::AMD_VM_DCC as u32;
        }
        let span = self.span();
        let mut binds = sx_xlock(&self.binds);

        // A BO maps at most once per VM on this fd.
        if binds.slots.iter().flatten().any(|b| core::ptr::eq(&*b.vm, &**vm)) {
            return Err(EBUSY);
        }
        let slot = binds.slots.iter().position(Option::is_none).ok_or(ENOSPC)?;

        let addr = if va != 0 {
            vm.alloc_va_at(va, span, self.hw.dcc != 0)?;
            va
        } else {
            vm.alloc_va(span, self.hw.dcc != 0)?
        };

        let mut eb = sx_xlock(&self.evict_binds);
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
                drop(eb);
                // SAFETY: [addr, addr + span) was reserved above and unmapped.
                unsafe { vm.free_va(addr, span) };
                return Err(e);
            }
        }
        dev.vm_flush(vm.as_c());
        binds.slots[slot] = Some(Binding { vm: vm.clone(), gpu_va: addr });
        Bo::record_evict_bind(&mut eb, vm.clone(), addr, prot);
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
        unsafe { b.vm.free_va(b.gpu_va, span) };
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
        self.remove_evict_bind(&b.vm, b.gpu_va);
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
            unsafe { b.vm.free_va(b.gpu_va, span) };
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
            if let Some(binding) = b.take() {
                bo.remove_evict_bind(&binding.vm, binding.gpu_va);
            }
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
    let _eb = sx_xlock(&bf.evict_binds);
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
    if let Some(c) = bo.charge.get_mut().take() {
        dev.state().quotas.uncharge(c);
    }
}

struct EvictGuard(Dev);

impl EvictGuard {
    fn enter(dev: Dev) -> Self {
        dev.uq_evict_begin();
        Self(dev)
    }
}

impl Drop for EvictGuard {
    fn drop(&mut self) {
        self.0.uq_evict_end();
    }
}

/// Gap 5 proactive VRAM eviction: hold `evict_sx` against concurrent queue
/// create/reconfigure, `MES SUSPEND` occluded queues with priority `<= max_priority`,
/// and migrate their non-pinned, non-CPU-mmap'd VRAM BOs to System/GTT with
/// atomic prepare/commit/rollback so `map_page` errors never leave stale VRAM freed.
pub fn evict_low_vram(
    dev: Dev,
    max_priority: u32,
    target_bytes: u64,
) -> Result<(u64, u32, u32)> {
    evict_low_vram_for_jail(dev, max_priority, target_bytes, -1)
}

pub fn evict_low_vram_for_jail(
    dev: Dev,
    max_priority: u32,
    target_bytes: u64,
    target_jail: i32,
) -> Result<(u64, u32, u32)> {
    let _evict_guard = EvictGuard::enter(dev);
    let suspended = dev.uq_suspend_low_jail(max_priority, target_jail)?;
    let mut freed_bytes = 0u64;
    let mut evicted_bos = 0u32;
    let mut cursor = u64::MAX;

    loop {
        if (target_bytes != 0 && freed_bytes >= target_bytes) || cursor == 0 {
            break;
        }
        let (refs, count) = dev.state().vram_bos.snapshot_next(&mut cursor);
        if count == 0 {
            break;
        }
        for r in refs[..count].iter().flatten() {
            if target_bytes != 0 && freed_bytes >= target_bytes {
                break;
            }
            // SAFETY: `BoRef` guarantees `refs > 0`.
            let bo = unsafe { r.0.as_ref() };
            let eb = sx_xlock(&bo.evict_binds);
            if bo.hw.vram == 0
                || bo.hw.pinned != 0
                || bo.hw.dcc != 0
                || bo.mmap_refs.load(Ordering::Acquire) != 0
                || eb.overflow
            {
                continue;
            }
            let account = {
                let g = mtx_lock(&bo.charge);
                g.as_ref().map(Quotas::charge_key)
            };
            let Some(acct) = account else {
                continue;
            };
            if target_jail >= 0 && acct != AccountKey::Jail(target_jail) {
                continue;
            }
            let mut eligible = true;
            for entry in eb.entries.iter().flatten() {
                // SAFETY: `entry.vm` holds a live reference on `Vm`.
                let vmid = unsafe { (*entry.vm.as_c()).vmid };
                if !dev.uq_vm_eligible_evict(vmid, max_priority) {
                    eligible = false;
                    break;
                }
            }
            if !eligible {
                continue;
            }
            let span = bo.span();
            let Ok(sys_charge) = dev.state().quotas.charge_for(dev, acct, false, span) else {
                continue;
            };
            let Ok(mut mig) = dev.bo_migrate_prepare(bo.as_c()) else {
                dev.state().quotas.uncharge(sys_charge);
                continue;
            };
            // SAFETY: `bo_migrate_prepare` populated `mig.pages` with `mig.npages` bus addrs.
            let mig_pages = unsafe { core::slice::from_raw_parts(mig.pages, mig.npages as usize) };
            let old_pages = bo.pages();
            for (ei, entry) in eb.entries.iter().flatten().enumerate() {
                for (pi, &page) in mig_pages.iter().enumerate() {
                    let pva = entry.gpu_va + pi as u64 * PAGE_SIZE;
                    if let Err(err) = dev.map_page(entry.vm.as_c(), pva, page as u64, false, entry.prot) {
                        for (ri, r_entry) in eb.entries.iter().flatten().enumerate() {
                            if ri > ei {
                                break;
                            }
                            let limit = if ri == ei { pi } else { old_pages.len() };
                            for rpi in 0..limit {
                                let rpva = r_entry.gpu_va + rpi as u64 * PAGE_SIZE;
                                let _ = dev.map_page(
                                    r_entry.vm.as_c(),
                                    rpva,
                                    old_pages[rpi] as u64,
                                    true,
                                    r_entry.prot,
                                );
                            }
                            dev.vm_flush(r_entry.vm.as_c());
                        }
                        dev.bo_migrate_abort(&mut mig);
                        dev.state().quotas.uncharge(sys_charge);
                        return Err(err);
                    }
                }
                dev.vm_flush(entry.vm.as_c());
            }
            let old_vram_off = dev.bo_migrate_commit(bo.as_c(), &mut mig);
            dev.vram_free(old_vram_off, span);
            let old_charge = {
                let mut g = mtx_lock(&bo.charge);
                g.replace(sys_charge)
            };
            if let Some(old) = old_charge {
                dev.state().quotas.uncharge(old);
            }
            freed_bytes += span;
            evicted_bos += 1;
        }
    }
    Ok((freed_bytes, evicted_bos, suspended))
}

/// BO_ALLOC: a BO of `size` bytes with placement `flags`, as an fd.
pub fn create_fd(dev: Dev, size: u64, flags: u32) -> Result<c_int> {
    create_fd_with_account(dev, AccountKey::Uid(dev.cur_ruid()), size, flags)
}

pub fn create_fd_with_account(dev: Dev, account: AccountKey, size: u64, flags: u32) -> Result<c_int> {
    const DCC_ALIGN: u64 = 256 * 1024;
    let mut hw: sys::atrium_amd_bo = unsafe { MaybeUninit::zeroed().assume_init() };
    hw.sc = dev.raw();
    let max_bytes = sys::ATRIUM_AMD_BO_MAX_PAGES as u64 * PAGE_SIZE;
    if size == 0 || size > max_bytes {
        return Err(EINVAL);
    }
    let allowed_flags = (sys::ATRIUM_GPU_BO_VRAM
        | sys::ATRIUM_GPU_BO_CPU_ACCESS
        | sys::ATRIUM_GPU_BO_DCC) as u32;
    if flags & !allowed_flags != 0 {
        return Err(EINVAL);
    }
    let vram = flags & sys::ATRIUM_GPU_BO_VRAM as u32 != 0;
    let cpu_access = flags & sys::ATRIUM_GPU_BO_CPU_ACCESS as u32 != 0;
    let dcc = flags & sys::ATRIUM_GPU_BO_DCC as u32 != 0;
    if dcc {
        if !vram || cpu_access {
            return Err(EINVAL);
        }
        // SAFETY: `dev.raw()` is a live attached softc.
        if unsafe { sys::amd_rs_is_si(dev.raw()) } == 0 {
            return Err(EOPNOTSUPP);
        }
    }
    let bytes = if dcc {
        size.checked_next_multiple_of(DCC_ALIGN)
            .filter(|&b| b <= max_bytes)
            .ok_or(EINVAL)?
    } else {
        (size + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
    };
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
            mmap_refs: AtomicUsize::new(0),
            evict_binds: SxLock::new(EvictBinds {
                entries: [const { None }; EVICT_MAX_BIND],
                overflow: false,
            }),
            charge: Mutex::new(None),
        },
        M_WAITOK,
    );
    unsafe {
        mtx_init(Pin::new_unchecked(&bo.stale), c"amdbostale", None, None);
        mtx_init(Pin::new_unchecked(&bo.charge), c"amdbochg", None, None);
        sx_init(Pin::new_unchecked(&bo.evict_binds), c"amdboevict");
    }
    if let Err(e) = dev.bo_alloc(&mut bo.hw, size, flags) {
        dev.state().quotas.uncharge(charge);
        return Err(e);
    }
    *bo.charge.get_mut() = Some(charge);
    let raw = unsafe { NonNull::new_unchecked(Box::into_raw(bo)) };
    if vram {
        dev.state().vram_bos.register(raw);
    }
    let f = BoFile::from_bo_ref(raw, false);
    kfile::install(f, (bindings::FREAD | bindings::FWRITE) as c_int)
}

/// Exported to C `amd_bo_pg_ctor`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_bo_ref(bo: *mut c_void) {
    let bo = unsafe { &*bo.cast::<Bo>() };
    bo.mmap_refs.fetch_add(1, Ordering::Relaxed);
    bo.inc_ref();
}

/// Exported to C `amd_bo_pg_dtor`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_bo_unref(bo: *mut c_void) {
    let b = unsafe { &*bo.cast::<Bo>() };
    b.mmap_refs.fetch_sub(1, Ordering::Release);
    unsafe { Bo::dec_ref(bo.cast::<Bo>()) };
}

/// Exported to C `amd_export_scanout`: serialize against Gap 5 eviction and pin VRAM BO.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_bo_export_scanout(
    bo: *mut c_void,
    vram_offset: *mut u64,
    size: *mut u64,
) -> c_int {
    let b = unsafe { &*bo.cast::<Bo>() };
    let _eb = sx_xlock(&b.evict_binds);
    if b.hw.vram == 0 || b.hw.npages <= 0 || b.hw.pages.is_null() {
        return bindings::EINVAL;
    }
    // SAFETY: `evict_binds` exclusive lock serializes `hw.pinned` and `hw.vram`/`hw.pages` reads.
    unsafe {
        core::ptr::addr_of_mut!((*b.as_c()).pinned).write(1);
        *vram_offset = *b.hw.pages as u64;
        *size = b.hw.size;
    }
    0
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

