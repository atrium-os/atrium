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
use kpi::vec::Vec;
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
    /// `ATRIUM_GPU_BO_EXPORTABLE`, fixed at allocation.
    exportable: bool,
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
    /// What a copy request may name: the bound ranges, and those pending copies use.
    /// Lock order: a queue's state, then this; a BO's bindings, then this.
    ranges: SxLock<Ranges>,
    /// On the minting client's account, if any; queues made on this VM charge it too.
    charge: Charge,
    /// Who holds the shader cores while this VM's queues live (rdna2_fe_q_new), as a
    /// kind and an id that are compared together: a minted client's jail and person
    /// (OWNER_MINTED, the jail's 32 bits above the uid's), else the jail and real uid
    /// of the process that made the VM (OWNER_NODE: it opened the client node, which
    /// only root on the host and the services devfs shows it to can, or was passed
    /// such an fd; a system tool or service, not an app).
    pub owner: (u32, u64),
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

/// A VM's bound ranges (va, bytes, GPU-writable), and the ranges its pending copies
/// read or write (lo, hi, the queue, the submission), so that a copy names only
/// bound memory and a client cannot unbind what a copy still uses: an unbound
/// range's accesses would go to the hubs' fault-default page, which is shared.
struct Ranges {
    binds: Vec<(u64, u64, bool)>,
    copying: Vec<(u64, u64, usize, u32)>,
}

/// Room for `n` more entries, or ENOMEM.
fn grow<T>(v: &mut Vec<T>, n: usize) -> Result<()> {
    if v.capacity() - v.len() < n {
        v.try_reserve(n.max(v.len()).max(8), M_WAITOK)?;
    }
    Ok(())
}

fn swap_remove<T>(v: &mut Vec<T>, i: usize) {
    let last = v.len() - 1;
    v.swap(i, last);
    let _ = v.pop();
}

impl Vm {
    fn range_add(&self, va: u64, size: u64, writable: bool) -> Result<()> {
        let mut r = sx_xlock(&self.ranges);
        grow(&mut r.binds, 1)?;
        if r.binds.push((va, size, writable)).is_some() {
            return Err(ENOMEM);
        }
        Ok(())
    }

    /// Take the binding at `va` out of the copy-checked set. A client's own unbind
    /// (`client`) is refused with EBUSY while a pending copy uses [va, va + size);
    /// teardown is never refused. Ok(true): a pending copy uses it (stop the VM's copy
    /// queues before its PTEs go).
    fn range_remove(&self, va: u64, size: u64, client: bool) -> Result<bool> {
        let mut r = sx_xlock(&self.ranges);
        let end = va.saturating_add(size);
        let busy = r.copying.iter().any(|&(lo, hi, _, _)| lo < end && va < hi);
        if busy && client {
            return Err(EBUSY);
        }
        if let Some(i) = r.binds.iter().position(|&(v, _, _)| v == va) {
            swap_remove(&mut r.binds, i);
        }
        Ok(busy)
    }

    /// A copy submission's requests: each source wholly inside one binding and each
    /// destination wholly inside one writable binding, or EINVAL. Then `submit` runs
    /// under the same lock, and on success (its sequence number) the ranges are held
    /// for queue `qid` until `copy_release`.
    pub fn copy_claim(
        &self,
        ops: &[sys::atrium_gpu_copy_op],
        qid: usize,
        submit: impl FnOnce() -> Result<u32>,
    ) -> Result<u32> {
        let mut r = sx_xlock(&self.ranges);
        // SAFETY: plain read of the device's inject knobs.
        let unchecked = unsafe { sys::rdna2_fe_copy_unchecked(self.dev.raw()) };
        let within = |r: &Ranges, va: u64, size: u64, w: bool| {
            unchecked ||
            va.checked_add(size).is_some_and(|end| {
                r.binds.iter().any(|&(b, n, bw)| (bw || !w) && b <= va && end <= b.saturating_add(n))
            })
        };
        for o in ops {
            if !within(&r, o.dst_va, o.size, true) {
                return Err(EINVAL);
            }
            if o.op == sys::ATRIUM_GPU_COPY_OP_COPY as u32 && !within(&r, o.src_va, o.size, false) {
                return Err(EINVAL);
            }
        }
        // Room for every range first: once submitted, each must be recorded, or a
        // racing unbind would not see it.
        grow(&mut r.copying, 2 * ops.len())?;
        let seq = submit()?;
        for o in ops {
            let mut held = r.copying.push((o.dst_va, o.dst_va.saturating_add(o.size), qid, seq)).is_none();
            if o.op == sys::ATRIUM_GPU_COPY_OP_COPY as u32 {
                held &= r.copying.push((o.src_va, o.src_va.saturating_add(o.size), qid, seq)).is_none();
            }
            debug_assert!(held, "reserved above");
        }
        Ok(seq)
    }

    /// A pending copy reads or writes [lo, hi).
    pub fn copying_overlaps(&self, lo: u64, hi: u64) -> bool {
        sx_xlock(&self.ranges).copying.iter().any(|&(a, b, _, _)| a < hi && lo < b)
    }

    /// `seq` is a pending copy submission of this VM's.
    pub fn copying_has(&self, seq: u32) -> bool {
        sx_xlock(&self.ranges).copying.iter().any(|&(_, _, _, s)| s == seq)
    }

    /// Copy submission `seq` of queue `qid` landed or failed: its ranges are free.
    pub fn copy_release(&self, qid: usize, seq: u32) {
        let mut r = sx_xlock(&self.ranges);
        let mut i = 0;
        while i < r.copying.len() {
            if r.copying[i].2 == qid && r.copying[i].3 == seq {
                swap_remove(&mut r.copying, i);
            } else {
                i += 1;
            }
        }
    }
}

/// Owner kinds (Vm::owner, RDNA2_FE_EXCL_* in rdna2_fe.h).
const OWNER_MINTED: u32 = sys::RDNA2_FE_EXCL_MINTED as u32;
const OWNER_NODE: u32 = sys::RDNA2_FE_EXCL_NODE as u32;

/// VM_CREATE: a new VM fd.
pub fn create_fd(dev: Dev, acct: Option<&Arc<Account>>) -> Result<c_int> {
    let charge = Charge::take(acct, Cost { bytes: 0, queues: 0, vms: 1, objs: 1 })?;
    // The jail's bits go through u32, so a negative tag (a jail-less mint) fills only
    // its own 32 bits; the kind keeps the two sorts of id apart.
    let owner = acct.map_or_else(
        // SAFETY: reads the current thread's credential.
        || (OWNER_NODE, (unsafe { sys::rdna2_fe_cur_jail() } as u32 as u64) << 32 | unsafe { sys::rdna2_fe_cur_ruid() } as u64),
        |a| (OWNER_MINTED, (a.blame as u32 as u64) << 32 | a.uid as u64),
    );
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
            ranges: SxLock::new(Ranges { binds: Vec::new(), copying: Vec::new() }),
            charge,
            owner,
            _count: ObjCount::new(dev, sys::RDNA2_FE_VM as u32),
        },
        M_WAITOK,
    );
    // SAFETY: boxed, never moves again.
    unsafe { sx_init(Pin::new_unchecked(&vm.deferred), c"rdna2vmdf") };
    // SAFETY: as above.
    unsafe { sx_init(Pin::new_unchecked(&vm.ranges), c"rdna2vmrg") };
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
    /// Imported from a share fd: GPU bindings read-only, no BO_WRITE, a
    /// read-only mmap, no export.
    readonly: bool,
    binds: SxLock<[Option<Binding>; MAX_BIND]>,
    /// The jail of the process that made this fd: only a process in it may
    /// mmap the fd, so a passed BO fd can't keep a mapping past that jail.
    jail: i32,
    /// An exportable BO's pages as its map fds see them; emptied when this
    /// fd goes, so a map fd never keeps the pages longer than the BO's owner.
    lease: Option<Arc<MapLease>>,
    /// An import's own object charge on the importer (the pages stay on the
    /// allocator's account); none for the allocating fd, whose pages carry it.
    _charge: Charge,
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
            if bf.readonly {
                a.out_flags |= sys::ATRIUM_GPU_BOQ_IMPORTED as u32;
            }
            0
        }
        sys::RDNA2_RS_IOC_BO_EXPORT_SHARE => {
            // SAFETY: as above.
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_export_share>() };
            if a.struct_size as usize != core::mem::size_of::<sys::atrium_gpu_bo_export_share>()
                || a.flags != 0
                || a._pad != 0
            {
                return EINVAL.as_c_type();
            }
            let charge = match bf.export_charge() {
                Ok(c) => c,
                Err(e) => return e.as_c_type(),
            };
            let share = Box::new(
                ShareFile { dev: bf.dev, pages: bf.pages.clone(), size: bf.size, _charge: charge },
                M_WAITOK,
            );
            match kfile::install(share, bindings::FREAD as c_int) {
                Ok(fd) => {
                    a.out_share_fd = fd;
                    0
                }
                Err(e) => e.as_c_type(),
            }
        }
        sys::RDNA2_RS_IOC_BO_EXPORT_MAP => {
            // SAFETY: as above.
            let a = unsafe { &mut *data.cast::<sys::atrium_gpu_bo_export_map>() };
            if a.struct_size as usize != core::mem::size_of::<sys::atrium_gpu_bo_export_map>()
                || a.flags != 0
                || a._pad != 0
            {
                return EINVAL.as_c_type();
            }
            let charge = match bf.export_charge() {
                Ok(c) => c,
                Err(e) => return e.as_c_type(),
            };
            let Some(lease) = bf.lease.clone() else { return EPERM.as_c_type() };
            let map = Box::new(
                MapFile { lease, jail: bf.pages._charge.account().map(|a| a.blame), _charge: charge },
                M_WAITOK,
            );
            match kfile::install(map, (bindings::FREAD | bindings::FWRITE) as c_int) {
                Ok(fd) => {
                    a.out_map_fd = fd;
                    0
                }
                Err(e) => e.as_c_type(),
            }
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
    // SAFETY: the file is a held BoFile, its f_data the boxed BoFile.
    let bf = unsafe { &*(*fp).f_data.cast::<BoFile>() };
    // SAFETY: plain call on the current thread's credential.
    if unsafe { sys::rdna2_fe_cur_jail() } != bf.jail {
        return EPERM.as_c_type();
    }
    let most = if bf.readonly { PROT_READ } else { PROT_READ | PROT_WRITE };
    // SAFETY: fo_mmap's own arguments, passed on.
    unsafe { mmap_pages(&bf.pages, map, addr, size, prot, cap_maxprot & most, flags, foff, td) }
}

// <vm/vm.h>'s VM_PROT_READ and VM_PROT_WRITE (macros bindgen doesn't carry into kpi).
const PROT_READ: bindings::vm_prot_t = 0x01;
const PROT_WRITE: bindings::vm_prot_t = 0x02;

/// Map `pages` for fo_mmap, at most `maxprot` (never exec: rdna2_fe_bo_mmap
/// masks it to read and write). The mapping holds one reference on the
/// pages' owner, so they and their charge last until its last unmap.
///
/// # Safety
/// fo_mmap's arguments, as the kernel passed them.
#[allow(clippy::too_many_arguments)]
unsafe fn mmap_pages(
    pages: &Arc<Backing>,
    map: bindings::vm_map_t,
    addr: *mut bindings::vm_offset_t,
    size: bindings::vm_size_t,
    prot: bindings::vm_prot_t,
    maxprot: bindings::vm_prot_t,
    flags: c_int,
    foff: bindings::vm_ooffset_t,
    td: *mut bindings::thread,
) -> c_int {
    let keep = Arc::into_raw(pages.clone()).cast::<c_void>();
    // SAFETY: `keep` is a reference on the owner, which rdna2_fe_bo_mmap takes over
    // (rdna2_rs_keep_drop gives it back); the C object lives as long as that owner.
    unsafe {
        sys::rdna2_fe_bo_mmap(
            pages.hw.as_ptr(),
            keep,
            map.cast(),
            addr.cast(),
            size as usize,
            prot as c_int,
            maxprot as c_int,
            flags,
            foff as i64,
            td.cast(),
        )
    }
}

/// rdna2_fe.c: a CPU mapping's pager goes (or its mmap failed); drop its
/// reference on the pages' owner.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rdna2_rs_keep_drop(keep: *mut c_void) {
    // SAFETY: `keep` came from Arc::into_raw in mmap_pages, and is dropped once: the
    // field `t` is the first of the repr(C) InnerArc, so its address is the Arc's.
    drop(unsafe { Arc::<Backing>::from_raw(keep.cast()) });
}

/// A share fd (BO_EXPORT_SHARE): BO_IMPORT_SHARE on a device fd, a read-only
/// mmap, fstat. No ioctl of its own.
pub struct ShareFile {
    dev: Dev,
    pages: Arc<Backing>,
    size: u64,
    _charge: Charge,
}

// SAFETY: as BoFile's pages.
unsafe impl Send for ShareFile {}
unsafe impl Sync for ShareFile {}

kpi::file_ops!(ShareFile, |ops| {
    ops.fo_mmap = Some(share_mmap);
});

unsafe extern "C" fn share_mmap(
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
    // SAFETY: the file is a held ShareFile, its f_data the boxed ShareFile.
    let sf = unsafe { &*(*fp).f_data.cast::<ShareFile>() };
    // SAFETY: fo_mmap's own arguments, passed on.
    unsafe { mmap_pages(&sf.pages, map, addr, size, prot, cap_maxprot & PROT_READ, flags, foff, td) }
}

/// An exportable BO's pages while its allocating fd is open.
pub struct MapLease {
    pages: SxLock<Option<Arc<Backing>>>,
}

// SAFETY: the pages are behind their lock and are shared plain memory.
unsafe impl Send for MapLease {}
unsafe impl Sync for MapLease {}

/// A map fd (BO_EXPORT_MAP), for the owner's CPU mapping: mmap read and
/// write, fstat. No ioctl, no export, no GPU binding.
///
/// It keeps no pages of its own: once the BO's fd is closed it maps nothing
/// (ENXIO), so a map fd passed elsewhere can't hold memory past the owner.
/// Only a process in the jail the BO is accounted to may map it (`jail`, the
/// account's blame: a jail id, or a negative tag for a jail-less mint, which
/// only a process outside every jail may map); a mapping ends with its
/// process, which ends before its jail.
pub struct MapFile {
    lease: Arc<MapLease>,
    jail: Option<i32>,
    _charge: Charge,
}

// SAFETY: as BoFile's pages.
unsafe impl Send for MapFile {}
unsafe impl Sync for MapFile {}

kpi::file_ops!(MapFile, |ops| {
    ops.fo_mmap = Some(map_mmap);
});

unsafe extern "C" fn map_mmap(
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
    // SAFETY: the file is a held MapFile, its f_data the boxed MapFile.
    let mf = unsafe { &*(*fp).f_data.cast::<MapFile>() };
    if let Some(blame) = mf.jail {
        // SAFETY: plain call on the current thread's credential.
        let here = unsafe { sys::rdna2_fe_cur_jail() };
        if here != blame.max(0) {
            return EPERM.as_c_type();
        }
    }
    // A clone, so no lock is held in the VM code below.
    let Some(pages) = sx_xlock(&mf.lease.pages).clone() else { return ENXIO.as_c_type() };
    // SAFETY: fo_mmap's own arguments, passed on.
    unsafe { mmap_pages(&pages, map, addr, size, prot, cap_maxprot & (PROT_READ | PROT_WRITE), flags, foff, td) }
}

/// BO_IMPORT_SHARE: a read-only BO fd for a share fd's pages, charged one
/// object on the importer (the pages stay on the allocator's account).
pub fn import_share_fd(dev: Dev, acct: Option<&Arc<Account>>, share_fd: c_int) -> Result<c_int> {
    let share = FileRef::<ShareFile>::get(share_fd)?;
    if share.dev.raw() != dev.raw() {
        return Err(EXDEV);
    }
    let charge = Charge::take(acct, Cost::obj())?;
    let bo = Box::new(
        BoFile {
            dev,
            pages: share.pages.clone(),
            size: share.size,
            readonly: true,
            binds: SxLock::new([const { None }; MAX_BIND]),
            // SAFETY: plain call on the current thread's credential.
            jail: unsafe { sys::rdna2_fe_cur_jail() },
            lease: None,
            _charge: charge,
        },
        M_WAITOK,
    );
    // SAFETY: boxed, never moves again.
    unsafe { sx_init(Pin::new_unchecked(&bo.binds), c"rdna2bo") };
    kfile::install(bo, bindings::FREAD as c_int)
}

impl Drop for BoFile {
    fn drop(&mut self) {
        if let Some(l) = &self.lease {
            // Dropped after the unlock: a last reference may wait on the GPU.
            let pages = sx_xlock(&l.pages).take();
            drop(pages);
        }
        // Taken out under the lock, unmapped after it: take_out may wait for copies,
        // and nobody binding or unbinding this BO meanwhile should wait with it.
        let mut out: [Option<(Binding, bool)>; MAX_BIND] = [const { None }; MAX_BIND];
        {
            let mut b = sx_xlock(&self.binds);
            for (slot, o) in b.iter_mut().zip(out.iter_mut()) {
                if let Some(bind) = slot.take() {
                    // Teardown: never refused.
                    let copying = bind.vm.range_remove(bind.va, self.size, false).unwrap_or(true);
                    *o = Some((bind, copying));
                }
            }
        }
        for (bind, copying) in out.into_iter().flatten() {
            self.take_out(bind, copying);
        }
    }
}

impl BoFile {
    pub fn dev(&self) -> Dev {
        self.dev
    }

    /// Whether this fd may export its pages: only an exportable BO's own fd.
    fn export_check(&self) -> Result<()> {
        if self.readonly {
            return Err(EPERM);
        }
        if !self.pages.exportable {
            return Err(EPERM);
        }
        Ok(())
    }

    /// One object on the BO's own account for each share or map fd, so the
    /// fds an exporter makes are bounded by its object quota.
    fn export_charge(&self) -> Result<Charge> {
        self.export_check()?;
        Charge::take(self.pages._charge.account(), Cost::obj())
    }

    fn npages(&self) -> usize {
        self.pages.npages
    }

    /// Unmap one binding; hand the pages to the VM if it may still be using them.
    /// `copying`: a pending copy uses it. Its range is already out of the copy-checked
    /// set, so no new copy can name it; wait (no lock held) for the copies that do to
    /// land, and only if they do not, stop the VM's copy queues (charged only if the
    /// engine was stuck on this VM's own work), all before the PTEs go.
    fn take_out(&self, bind: Binding, copying: bool) {
        if copying {
            let vm = &bind.vm;
            let (lo, hi) = (bind.va, bind.va.saturating_add(self.size));
            use super::queue::{Settled, charge_ring_head, settle, stop_copy_queues};
            let mut how = settle(vm.dev(), || vm.copying_overlaps(lo, hi), |s| vm.copying_has(s));
            if how == Settled::Capped {
                // SAFETY: plain read of the engine's fence.
                let head = unsafe { sys::rdna2_fe_sdma_stuck(vm.dev().raw()) };
                if vm.copying_has(head) {
                    how = Settled::Stuck;
                } else {
                    let _ = charge_ring_head(vm.dev(), head);
                }
            }
            if how != Settled::Landed {
                stop_copy_queues(vm, how == Settled::Stuck);
            }
        }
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
        // An import is read-only on the GPU too: a writable bind is refused,
        // not quietly narrowed.
        if self.readonly && flags & READONLY == 0 {
            return Err(EACCES);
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
        if let Err(e) = vm.range_add(va, self.size, flags & READONLY == 0) {
            let _ = vm.map(va, None, self.npages(), 0);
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
        let va = slot.as_ref().ok_or(ENOENT)?.va;
        // EBUSY while a pending copy uses it: the binding stays.
        let copying = vm.range_remove(va, self.size, true)?;
        let bind = slot.take().ok_or(ENOENT)?;
        drop(b);
        self.take_out(bind, copying);
        Ok(())
    }

    /// BO_WRITE / BO_READ: copy between user memory and the pages.
    pub fn xfer(&self, offset: u64, user: u64, len: u64, write: bool) -> Result<()> {
        if write && self.readonly {
            return Err(EACCES);
        }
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
    const OK: u32 =
        (sys::ATRIUM_GPU_BO_VRAM | sys::ATRIUM_GPU_BO_CPU_ACCESS | sys::ATRIUM_GPU_BO_EXPORTABLE) as u32;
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
    let pages = Arc::new(
        Backing {
            hw,
            npages,
            exportable: flags & sys::ATRIUM_GPU_BO_EXPORTABLE as u32 != 0,
            _charge: charge,
            _count: ObjCount::new(dev, sys::RDNA2_FE_BO as u32),
        },
        M_WAITOK,
    );
    let lease = pages.exportable.then(|| {
        let l = Arc::new(MapLease { pages: SxLock::new(Some(pages.clone())) }, M_WAITOK);
        // SAFETY: the lease lives in its Arc and never moves.
        unsafe { sx_init(Pin::new_unchecked(&l.pages), c"rdna2map") };
        l
    });
    let bo = Box::new(
        BoFile {
            dev,
            pages,
            size: npages as u64 * PAGE_SIZE,
            readonly: false,
            binds: SxLock::new([const { None }; MAX_BIND]),
            // SAFETY: plain call on the current thread's credential.
            jail: unsafe { sys::rdna2_fe_cur_jail() },
            lease,
            _charge: Charge::none(),
        },
        M_WAITOK,
    );
    // SAFETY: boxed, never moves again.
    unsafe { sx_init(Pin::new_unchecked(&bo.binds), c"rdna2bo") };
    kfile::install(bo, (bindings::FREAD | bindings::FWRITE) as c_int)
}
