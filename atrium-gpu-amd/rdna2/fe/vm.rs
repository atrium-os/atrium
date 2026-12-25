/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fe/vm.rs — GPU address spaces and buffer objects as fds, for the RDNA2
 * node.
 *
 * A VM is one VMID with its own page tables (rdna2_vm.c) and a GPU-VA arena
 * over [RDNA2_FE_VA_BASE, +RDNA2_FE_VA_SIZE). A BO is system pages
 * (rdna2_fe.c), independent of any VM; it is bound into up to MAX_BIND VMs,
 * each binding holding a file reference on its VM.
 *
 * Freeing has to respect the GPU. A BO's pages are an `Arc<Backing>`: when
 * a binding goes (VM_UNBIND, or the BO's last close) its PTEs are cleared
 * and the VM's TLB flushed, so no new access can reach the pages; work
 * submitted earlier may still be using them, so if the VM has any
 * submission not yet retired or failed (`busy`), the VM keeps a clone of
 * the Arc on its deferred list until it has none (the queue service,
 * fe/queue.rs, calls `idle`). A VM outlives its queues and bindings (each
 * holds a reference), so its own drop frees whatever is still deferred,
 * after every queue that could reach it has stopped.
 */

use super::account::{Account, Charge, Cost};
use super::{Dev, ObjCount, check, sys};
use core::ffi::{c_int, c_void};
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};
use kpi::bindings;
use kpi::boxed::Box;
use kpi::file::{self as kfile, FileRef};
use kpi::kobj::AsCType;
use kpi::prelude::*;
use kpi::sync::arc::Arc;
use kpi::sync::sx::{SxLock, sx_init, sx_xlock};
use kpi::usercopy::UserSlice;
use kpi::vmem::{Fit, VmemArena};

const PAGE_SIZE: u64 = bindings::PAGE_SIZE as u64;
const MAX_BIND: usize = 8;

/// Pages a VM holds after their unbind, until it is idle. Dropping the list drops every
/// entry, so the pages are freed. (kpi's LinkedList has no Drop: its entries never were.)
struct Deferred {
    head: Option<Box<DeferredNode>>,
}

struct DeferredNode {
    pages: Arc<Backing>,
    next: Option<Box<DeferredNode>>,
}

impl Deferred {
    const fn new() -> Self {
        Deferred { head: None }
    }

    fn push(&mut self, pages: Arc<Backing>) {
        let next = self.head.take();
        self.head = Some(Box::new(DeferredNode { pages, next }, M_WAITOK));
    }

    fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    /// Drop every entry, one at a time (no recursion however long the list).
    fn clear(&mut self) {
        let mut cur = self.head.take();
        while let Some(mut n) = cur {
            cur = n.next.take();
            drop(n);
        }
    }
}

/// Drop every deferred entry under one GL2 flush for all the pages freed
/// (rdna2_fe_free_batch), not one flush a BO.
fn free_batched(dev: Dev, d: &mut Deferred) {
    // SAFETY: our device; the batch is ended below on this thread.
    let opened = unsafe { sys::rdna2_fe_free_batch(dev.raw(), 1) };
    d.clear();
    // SAFETY: as above; 0 when another thread held the batch (a no-op).
    unsafe { sys::rdna2_fe_free_batch(dev.raw(), if opened != 0 { 0 } else { -1 }) };
}

impl Drop for Deferred {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A BO's pages (rdna2_fe.c's `struct rdna2_fe_bo`).
pub struct Backing {
    hw: NonNull<c_void>,
    npages: usize,
    _charge: Charge,
    _count: ObjCount,
}

// SAFETY: the pages are plain memory; the C object is only freed on drop.
unsafe impl Send for Backing {}
unsafe impl Sync for Backing {}

impl Drop for Backing {
    fn drop(&mut self) {
        // SAFETY: from rdna2_fe_bo_new, freed only here; nothing maps it any more (every
        // binding was taken out, and a VM still busy with it held this Arc).
        unsafe { sys::rdna2_fe_bo_free(self.hw.as_ptr()) };
    }
}

pub struct Vm {
    dev: Dev,
    hw: NonNull<c_void>,
    vmid: u32,
    arena: VmemArena,
    /// Submissions under this VM not yet retired or failed, over all its queues.
    pub busy: AtomicU32,
    /// Pages unbound while `busy`; freed once it is 0.
    deferred: SxLock<Deferred>,
    /// On the minting client's account, if any; queues made on this VM charge it too.
    charge: Charge,
    _count: ObjCount,
}

// SAFETY: the C VM is reached only through rdna2_fe.c, which locks sc->vm_sx; the rest is
// atomic or behind `deferred`'s lock; the arena has its own lock.
unsafe impl Send for Vm {}
unsafe impl Sync for Vm {}

kpi::file_ops!(Vm, |ops| {
    ops.fo_ioctl = Some(super::queue::vm_ioctl);
});

impl Drop for Vm {
    fn drop(&mut self) {
        // No queue holds us, so none can reach the deferred pages: free them, then the
        // tables and VMID.
        free_batched(self.dev, &mut sx_xlock(&self.deferred));
        // SAFETY: from rdna2_fe_vm_new, freed only here.
        unsafe { sys::rdna2_fe_vm_free(self.dev.raw(), self.hw.as_ptr()) };
    }
}

impl Vm {
    pub fn dev(&self) -> Dev {
        self.dev
    }

    pub fn vmid(&self) -> u32 {
        self.vmid
    }

    /// The account this VM's queues are charged to (None: made through the client node).
    pub fn account(&self) -> Option<&Arc<Account>> {
        self.charge.account()
    }

    /// The C VM, for a copy queue's IB window (rdna2_fe_cq_new).
    pub fn hw(&self) -> *mut c_void {
        self.hw.as_ptr()
    }

    /// No submission under this VM is outstanding any more: free what was deferred.
    pub fn idle(&self) {
        if self.busy.load(Ordering::Acquire) == 0 {
            let mut d = sx_xlock(&self.deferred);
            if !d.is_empty() {
                free_batched(self.dev, &mut d);
            }
        }
    }

    /// Map `pages` at `va` (`prot`: RDNA2_FE_PROT_*), or unmap (`pages` None).
    fn map(&self, va: u64, pages: Option<&Backing>, n: usize, prot: u64) -> Result<()> {
        let bo = pages.map_or(core::ptr::null_mut(), |b| b.hw.as_ptr());
        // SAFETY: our live VM and BO; the C side locks the tables.
        check(unsafe { sys::rdna2_fe_vm_map_bo(self.dev.raw(), self.hw.as_ptr(), va, bo, n, prot) })
    }
}

/// VM_CREATE: a new VM fd.
pub fn create_fd(dev: Dev, acct: Option<&Arc<Account>>) -> Result<c_int> {
    let charge = Charge::take(acct, Cost { bytes: 0, queues: 0, vms: 1, objs: 1 })?;
    let mut err: c_int = 0;
    // SAFETY: plain call; NULL with err set on failure.
    let hw = NonNull::new(unsafe { sys::rdna2_fe_vm_new(dev.raw(), &mut err) })
        .ok_or_else(|| kpi::ErrCode::from(if err != 0 { err } else { bindings::ENOMEM as c_int }))?;
    // SAFETY: a live VM from rdna2_fe_vm_new.
    let vmid = unsafe { sys::rdna2_fe_vm_vmid(hw.as_ptr()) };
    let arena = match VmemArena::new(c"rdna2va", sys::RDNA2_FE_VA_BASE as u64, sys::RDNA2_FE_VA_SIZE as u64, PAGE_SIZE) {
        Ok(a) => a,
        Err(e) => {
            // SAFETY: not handed out yet.
            unsafe { sys::rdna2_fe_vm_free(dev.raw(), hw.as_ptr()) };
            return Err(e);
        }
    };
    let vm = Box::new(
        Vm {
            dev,
            hw,
            vmid,
            arena,
            busy: AtomicU32::new(0),
            deferred: SxLock::new(Deferred::new()),
            charge,
            _count: ObjCount::new(dev, sys::RDNA2_FE_VM as u32),
        },
        M_WAITOK,
    );
    // SAFETY: boxed, never moves again.
    unsafe { sx_init(Pin::new_unchecked(&vm.deferred), c"rdna2vmdf") };
    kfile::install(vm, (bindings::FREAD | bindings::FWRITE) as c_int)
}

struct Binding {
    vm: FileRef<Vm>,
    va: u64,
}

pub struct BoFile {
    dev: Dev,
    pages: Arc<Backing>,
    size: u64,
    binds: SxLock<[Option<Binding>; MAX_BIND]>,
}

// SAFETY: the bindings are behind their lock; the pages are shared plain memory.
unsafe impl Send for BoFile {}
unsafe impl Sync for BoFile {}

kpi::file_ops!(BoFile, |ops| {
    ops.fo_ioctl = Some(bo_ioctl);
    ops.fo_mmap = Some(bo_mmap);
});

/// The BO fd's own ioctls: where to mmap it, and what it is.
unsafe extern "C" fn bo_ioctl(
    fp: *mut bindings::file,
    com: bindings::u_long,
    data: *mut c_void,
    _cred: *mut bindings::ucred,
    _td: *mut bindings::thread,
) -> c_int {
    // SAFETY: the file is a held BoFile, its f_data the boxed BoFile.
    let bf = unsafe { &*(*fp).f_data.cast::<BoFile>() };
    match com {
        sys::RDNA2_RS_IOC_BO_MMAP_INFO => {
            // SAFETY: the ioctl layer copied in a buffer of this command's size.
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_mmap_info>() };
            if a.struct_size as usize != core::mem::size_of::<sys::atrium_gpu_bo_mmap_info>() || a._reserved != 0 {
                return EINVAL.as_c_type();
            }
            a.out_offset = 0;
            a.out_size = bf.size;
            0
        }
        sys::RDNA2_RS_IOC_BO_QUERY => {
            // SAFETY: as above.
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_query>() };
            if a.struct_size as usize != core::mem::size_of::<sys::atrium_gpu_bo_query>() || a._reserved != 0 {
                return EINVAL.as_c_type();
            }
            a.out_size = bf.size;
            a.out_heap_index = sys::ATRIUM_GPU_HEAP_SYSTEM as u32;
            a.out_flags = sys::ATRIUM_GPU_BOQ_CPU_ACCESS as u32;
            0
        }
        _ => ENOTTY.as_c_type(),
    }
}

/// mmap of a BO fd: its system pages, shared (rdna2_fe_bo_mmap checks the range).
unsafe extern "C" fn bo_mmap(
    fp: *mut bindings::file,
    map: bindings::vm_map_t,
    addr: *mut bindings::vm_offset_t,
    size: bindings::vm_size_t,
    prot: bindings::vm_prot_t,
    cap_maxprot: bindings::vm_prot_t,
    flags: c_int,
    foff: bindings::vm_ooffset_t,
    td: *mut bindings::thread,
) -> c_int {
    // SAFETY: the file is a held BoFile; the C object lives while it does, and the
    // pager object it makes takes its own reference on the pages.
    unsafe {
        let bf = &*(*fp).f_data.cast::<BoFile>();
        sys::rdna2_fe_bo_mmap(
            bf.pages.hw.as_ptr(),
            map.cast(),
            addr.cast(),
            size as usize,
            prot as c_int,
            cap_maxprot as c_int,
            flags,
            foff as i64,
            td.cast(),
        )
    }
}

impl Drop for BoFile {
    fn drop(&mut self) {
        let mut b = sx_xlock(&self.binds);
        for slot in b.iter_mut() {
            if let Some(bind) = slot.take() {
                self.take_out(bind);
            }
        }
    }
}

impl BoFile {
    pub fn dev(&self) -> Dev {
        self.dev
    }

    fn npages(&self) -> usize {
        self.pages.npages
    }

    /// Unmap one binding; hand the pages to the VM if it may still be using them.
    fn take_out(&self, bind: Binding) {
        let n = self.npages();
        if let Err(e) = bind.vm.map(bind.va, None, n, 0) {
            // The PTEs are cleared whatever the flush said; keep the pages until the VM goes.
            println!("atrium_gpu_amd_rdna2: fe: unbind flush failed ({:?}); pages kept", e);
            sx_xlock(&bind.vm.deferred).push(self.pages.clone());
        } else if bind.vm.busy.load(Ordering::Acquire) != 0 {
            sx_xlock(&bind.vm.deferred).push(self.pages.clone());
            // It may have gone idle meanwhile, with nobody left to look.
            bind.vm.idle();
        }
        // SAFETY: exactly the range bind() took for this binding.
        unsafe { bind.vm.arena.free(bind.va, self.size) };
    }

    /// VM_BIND2: map the whole BO into `vm` at `va` (0: the arena picks).
    pub fn bind(&self, vm: FileRef<Vm>, va: u64, flags: u32) -> Result<u64> {
        const READONLY: u32 = sys::ATRIUM_GPU_BIND_READONLY as u32;
        const EXEC: u32 = sys::ATRIUM_GPU_BIND_EXEC as u32;
        const KNOWN: u32 = READONLY | EXEC;
        if flags & !KNOWN != 0 {
            return Err(EINVAL);
        }
        // W^X: executable only together with read-only.
        if flags & EXEC != 0 && flags & READONLY == 0 {
            return Err(EINVAL);
        }
        if vm.dev().raw() != self.dev.raw() {
            return Err(EXDEV);
        }
        let mut prot = sys::RDNA2_FE_PROT_R as u64;
        if flags & READONLY == 0 {
            prot |= sys::RDNA2_FE_PROT_W as u64;
        }
        if flags & EXEC != 0 {
            prot |= sys::RDNA2_FE_PROT_X as u64;
        }
        let mut b = sx_xlock(&self.binds);
        if b.iter().flatten().any(|x| core::ptr::eq(x.vm.as_ptr(), vm.as_ptr())) {
            return Err(EEXIST);
        }
        let slot = b.iter().position(|x| x.is_none()).ok_or(ENOSPC)?;
        let va = if va == 0 {
            vm.arena.alloc(self.size, Fit::First)?
        } else {
            if va % PAGE_SIZE != 0 {
                return Err(EINVAL);
            }
            vm.arena.alloc_at(va, self.size).map_err(|_| EINVAL)?;
            va
        };
        if let Err(e) = vm.map(va, Some(&self.pages), self.npages(), prot) {
            // SAFETY: the range just taken.
            unsafe { vm.arena.free(va, self.size) };
            return Err(e);
        }
        b[slot] = Some(Binding { vm, va });
        Ok(va)
    }

    /// VM_UNBIND: take the BO out of `vm`.
    pub fn unbind(&self, vm: &FileRef<Vm>) -> Result<()> {
        let mut b = sx_xlock(&self.binds);
        let slot = b
            .iter_mut()
            .find(|x| x.as_ref().is_some_and(|x| core::ptr::eq(x.vm.as_ptr(), vm.as_ptr())))
            .ok_or(ENOENT)?;
        let bind = slot.take().ok_or(ENOENT)?;
        drop(b);
        self.take_out(bind);
        Ok(())
    }

    /// BO_WRITE / BO_READ: copy between user memory and the pages.
    pub fn xfer(&self, offset: u64, user: u64, len: u64, write: bool) -> Result<()> {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        let mut off = offset;
        let mut uaddr = user;
        while off < end {
            let page = (off / PAGE_SIZE) as usize;
            let in_page = off % PAGE_SIZE;
            let n = (PAGE_SIZE - in_page).min(end - off);
            // SAFETY: page < npages (off < size = npages * PAGE_SIZE).
            let kva = unsafe { sys::rdna2_fe_bo_kva(self.pages.hw.as_ptr(), page) }.cast::<u8>();
            if kva.is_null() {
                return Err(EIO);
            }
            let u = UserSlice::new(uaddr, n as usize);
            // SAFETY: [kva + in_page, + n) lies within one page of the BO (n <= PAGE_SIZE -
            // in_page), which lives while we hold `self`.
            unsafe {
                let k = kva.add(in_page as usize);
                if write { u.copy_in_raw(k)? } else { u.copy_out_raw(k)? }
            }
            off += n;
            uaddr = uaddr.checked_add(n).ok_or(EFAULT)?;
        }
        Ok(())
    }
}

/// BO_ALLOC: system pages, always CPU-mappable (the iGPU's carve-out is the
/// kernel's). On this APU device memory is system memory, so `BO_VRAM` and
/// `BO_CPU_ACCESS` are accepted and give the same pages; `BO_DCC` is not.
pub fn bo_create_fd(dev: Dev, acct: Option<&Arc<Account>>, size: u64, flags: u32) -> Result<c_int> {
    const OK: u32 = (sys::ATRIUM_GPU_BO_VRAM | sys::ATRIUM_GPU_BO_CPU_ACCESS) as u32;
    if flags & !OK != 0 {
        return Err(EINVAL);
    }
    let max = sys::RDNA2_FE_BO_MAX_PAGES as u64 * PAGE_SIZE;
    if size == 0 || size > max {
        return Err(EINVAL);
    }
    let npages = size.div_ceil(PAGE_SIZE) as usize;
    // Charged before the pages are wired; the pages carry the charge, so it
    // lasts as long as any VM still holds them.
    let charge = Charge::take(acct, Cost { bytes: npages as u64 * PAGE_SIZE, queues: 0, vms: 0, objs: 1 })?;
    // SAFETY: plain call; NULL on failure.
    let hw = NonNull::new(unsafe { sys::rdna2_fe_bo_new(dev.raw(), npages) }).ok_or(ENOMEM)?;
    let pages = Arc::new(Backing { hw, npages, _charge: charge, _count: ObjCount::new(dev, sys::RDNA2_FE_BO as u32) }, M_WAITOK);
    let bo = Box::new(
        BoFile {
            dev,
            pages,
            size: npages as u64 * PAGE_SIZE,
            binds: SxLock::new([const { None }; MAX_BIND]),
        },
        M_WAITOK,
    );
    // SAFETY: boxed, never moves again.
    unsafe { sx_init(Pin::new_unchecked(&bo.binds), c"rdna2bo") };
    kfile::install(bo, (bindings::FREAD | bindings::FWRITE) as c_int)
}
