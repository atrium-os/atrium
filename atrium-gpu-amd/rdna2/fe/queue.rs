/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fe/queue.rs — queue fds on the RDNA2 node: each a kernel compute queue of
 * its own on MEC1 (rdna2_hq.c), made with QUEUE_CREATE on a VM fd. Work is
 * QUEUE_SUBMIT: one IB at a VA of the queue's VM, run under its VMID, then
 * a fence; its out-syncobjs are signalled when the fence lands.
 *
 * Completion: the EOP interrupt (or the 100 ms tick, rdna2_fe.c) queues the
 * service task, which retires every queue's landed fences in order. The
 * same pass loses a queue whose VM faulted while it had work (the IH names
 * the VMID) or whose oldest work has run longer than HANG_MS: the queue is
 * reset alone (rdna2_hq_reset), its outstanding work fails with EIO and it
 * refuses more; other queues run on. Closing a queue stops it; work that
 * had not landed by then is cancelled (ECANCELED).
 *
 * Each pending entry holds file references on its syncobjs, so a syncobj
 * closed by its user lives until it is signalled or failed. Lock order:
 * the device's queue list, then a queue's state, then its VM's (vm.rs).
 */

use super::syncobj::SyncObj;
use super::vm::Vm;
use super::{Dev, ObjCount, check, sys};
use core::ffi::{c_int, c_void};
use core::mem::size_of;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use kpi::bindings::{self, file, thread, u_long, ucred};
use kpi::boxed::Box;
use kpi::file::{self as kfile, FileRef};
use kpi::kobj::AsCType;
use kpi::prelude::*;
use kpi::sync::sx::{SxLock, sx_init, sx_xlock};
use kpi::usercopy::{IoctlData, UserSlice};
use kpi::ErrCode;

/// Work outstanding per queue (each is 12 ring dwords; the ring holds 1024).
const MAX_PENDING: usize = 32;
/// Out-syncobjs per submission, and in-dependencies.
const MAX_DEPS: usize = 16;
/// The INDIRECT_BUFFER size field is 20 bits.
const IB_MAX_DW: u64 = (1 << 20) - 1;
/// A queue whose oldest work has not landed after this long is lost.
pub const HANG_MS: i64 = 4000;

struct Pending {
    seq: u32,
    n: usize,
    outs: [Option<FileRef<SyncObj>>; MAX_DEPS],
    vals: [u64; MAX_DEPS],
}

impl Pending {
    fn finish(&mut self, error: c_int) {
        for i in 0..self.n {
            if let Some(so) = self.outs[i].take() {
                if error == 0 { so.signal(self.vals[i]) } else { so.fail(error) }
            }
        }
        self.n = 0;
    }
}

struct QState {
    hw: NonNull<c_void>,
    ring: [Option<Pending>; MAX_PENDING],
    head: usize,
    len: usize,
    /// Ticks when the current oldest entry became the oldest.
    head_since: c_int,
    /// Lost to a fault or hang: refuses new work with EIO.
    lost: bool,
    seqno: u64,
}

pub struct Queue {
    dev: Dev,
    vm: FileRef<Vm>,
    state: SxLock<QState>,
    _count: ObjCount,
}

// SAFETY: the C queue and everything mutable are behind `state`.
unsafe impl Send for Queue {}
unsafe impl Sync for Queue {}

kpi::file_ops!(Queue, |ops| {
    ops.fo_ioctl = Some(queue_ioctl);
});

fn ticks() -> c_int {
    // SAFETY: reads the kernel's tick counter.
    unsafe { sys::rdna2_fe_ticks() }
}

fn hang_ticks() -> c_int {
    // SAFETY: reads hz.
    let hz = unsafe { sys::rdna2_fe_hz() } as i64;
    (HANG_MS * hz / 1000).max(1) as c_int
}

impl QState {
    /// Finish the oldest entry with `error` (0: signalled).
    fn pop(&mut self, vm: &Vm, error: c_int) {
        if let Some(mut p) = self.ring[self.head].take() {
            p.finish(error);
            vm.busy.fetch_sub(1, Ordering::AcqRel);
        }
        self.head = (self.head + 1) % MAX_PENDING;
        self.len -= 1;
        self.head_since = ticks();
    }

    fn head_seq(&self) -> Option<u32> {
        if self.len == 0 { None } else { self.ring[self.head].as_ref().map(|p| p.seq) }
    }

    /// Retire every landed fence, oldest first.
    fn retire(&mut self, vm: &Vm) {
        while let Some(seq) = self.head_seq() {
            // SAFETY: our live queue.
            if !unsafe { sys::rdna2_fe_q_done(self.hw.as_ptr(), seq) } {
                break;
            }
            self.pop(vm, 0);
        }
    }

    /// Fail everything outstanding with `error`.
    fn fail_all(&mut self, vm: &Vm, error: c_int) {
        while self.len != 0 {
            self.pop(vm, error);
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let fe = self.dev.fe();
        let mut list = sx_xlock(&fe.queues);
        let me = core::ptr::from_ref(self);
        for slot in list.iter_mut() {
            if slot.is_some_and(|p| core::ptr::eq(p.as_ptr(), me)) {
                *slot = None;
            }
        }
        let mut st = sx_xlock(&self.state);
        // SAFETY: from rdna2_fe_q_new: stopped (drained, or its waves killed), so its fence
        // page no longer moves; what landed is signalled, the rest cancelled; then freed,
        // only here.
        unsafe { sys::rdna2_fe_q_stop(self.dev.raw(), st.hw.as_ptr()) };
        st.retire(&self.vm);
        st.fail_all(&self.vm, bindings::ECANCELED as c_int);
        // SAFETY: stopped above, and nothing else holds it (we are its only owner).
        unsafe { sys::rdna2_fe_q_free(self.dev.raw(), st.hw.as_ptr()) };
        drop(st);
        drop(list);
        self.vm.idle();
    }
}

impl Queue {
    /// The service pass for this queue (see the file comment).
    pub fn service(&self, fault_vmids: u32) {
        let mut st = sx_xlock(&self.state);
        st.retire(&self.vm);
        if st.lost || st.len == 0 {
            drop(st);
            self.vm.idle();
            return;
        }
        let vmid = self.vm.vmid();
        let why = if fault_vmids & (1u32 << (vmid & 31)) != 0 {
            Some("its VM faulted")
        } else if ticks().wrapping_sub(st.head_since) > hang_ticks() {
            Some("its oldest work hung")
        } else {
            None
        };
        if let Some(why) = why {
            // SAFETY: our live queue; the C string is static.
            unsafe { sys::rdna2_fe_q_report(self.dev.raw(), st.hw.as_ptr(), c"before reset".as_ptr()) };
            // SAFETY: our live queue.
            let r = unsafe { sys::rdna2_fe_q_reset(self.dev.raw(), st.hw.as_ptr()) };
            println!(
                "atrium_gpu_amd_rdna2: fe: VMID {} queue lost: {}; {} job(s) failed, queue reset ({})",
                vmid, why, st.len, r
            );
            st.lost = true;
            st.fail_all(&self.vm, bindings::EIO as c_int);
        }
        drop(st);
        self.vm.idle();
    }

    /// QUEUE_SUBMIT.
    fn submit(&self, a: &mut sys::atrium_gpu_queue_submit) -> Result<()> {
        if a.struct_size as usize != size_of::<sys::atrium_gpu_queue_submit>() || a.flags != 0 || a._pad2 != 0 {
            return Err(EINVAL);
        }
        if a.in_dep_count as usize > MAX_DEPS || a.out_dep_count as usize > MAX_DEPS {
            return Err(EINVAL);
        }
        if a.blob_size == 0 || a.blob_size % 4 != 0 || a.blob_size / 4 > IB_MAX_DW || a.blob_va & 3 != 0 {
            return Err(EINVAL);
        }
        let pt_size = size_of::<sys::atrium_gpu_syncobj_point>();
        // In-dependencies: wait here (the queue has no wait packet on another's timeline).
        for i in 0..a.in_dep_count as usize {
            let addr = a.in_dep_ptr.checked_add((i * pt_size) as u64).ok_or(EINVAL)?;
            let pt: sys::atrium_gpu_syncobj_point = UserSlice::new(addr, pt_size).read_obj()?;
            if pt._pad != 0 {
                return Err(EINVAL);
            }
            let so = FileRef::<SyncObj>::get(pt.syncobj_fd)?;
            if so.dev().raw() != self.dev.raw() {
                return Err(EXDEV);
            }
            let r = so.wait(pt.value, 10_000);
            if r != 0 {
                return Err(ErrCode::from(r));
            }
        }
        let mut p = Pending { seq: 0, n: 0, outs: [const { None }; MAX_DEPS], vals: [0; MAX_DEPS] };
        for i in 0..a.out_dep_count as usize {
            let addr = a.out_dep_ptr.checked_add((i * pt_size) as u64).ok_or(EINVAL)?;
            let pt: sys::atrium_gpu_syncobj_point = UserSlice::new(addr, pt_size).read_obj()?;
            if pt._pad != 0 {
                return Err(EINVAL);
            }
            let so = FileRef::<SyncObj>::get(pt.syncobj_fd)?;
            if so.dev().raw() != self.dev.raw() {
                return Err(EXDEV);
            }
            p.outs[i] = Some(so);
            p.vals[i] = pt.value;
            p.n = i + 1;
        }
        let mut st = sx_xlock(&self.state);
        if st.lost {
            return Err(EIO);
        }
        st.retire(&self.vm);
        if st.len == MAX_PENDING {
            return Err(EAGAIN);
        }
        let mut seq: u32 = 0;
        // SAFETY: our live queue; the IB runs under our VM's VMID.
        check(unsafe {
            sys::rdna2_fe_q_submit(
                self.dev.raw(),
                st.hw.as_ptr(),
                a.blob_va,
                (a.blob_size / 4) as u32,
                self.vm.vmid(),
                &mut seq,
            )
        })
        .map_err(|e| if e == ENOSPC { EAGAIN } else { e })?;
        p.seq = seq;
        if st.len == 0 {
            st.head_since = ticks();
        }
        let tail = (st.head + st.len) % MAX_PENDING;
        st.ring[tail] = Some(p);
        st.len += 1;
        self.vm.busy.fetch_add(1, Ordering::AcqRel);
        st.seqno += 1;
        a.out_seqno = st.seqno;
        Ok(())
    }
}

/// QUEUE_CREATE on a VM fd.
fn create(vm_fp: *mut file, a: &mut sys::atrium_gpu_queue_create) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_queue_create>() || a._pad != 0 {
        return Err(EINVAL);
    }
    if a.family_id != sys::ATRIUM_GPU_QUEUE_FAMILY_COMPUTE as u32 || a.priority != 0 {
        return Err(EINVAL);
    }
    if a.flags & sys::ATRIUM_GPU_QUEUE_FLAG_USER_MODE as u32 != 0 {
        return Err(EOPNOTSUPP); // no MES: kernel-mode queues only
    }
    if a.flags != 0 {
        return Err(EINVAL);
    }
    // SAFETY: the kernel holds the VM file for the call.
    let vm = unsafe { FileRef::<Vm>::from_file(vm_fp) }?;
    let dev = vm.dev();
    let mut err: c_int = 0;
    // SAFETY: plain call; NULL with err set on failure.
    let hw = NonNull::new(unsafe { sys::rdna2_fe_q_new(dev.raw(), &mut err) })
        .ok_or_else(|| ErrCode::from(if err != 0 { err } else { bindings::ENOMEM as c_int }))?;
    let q = Box::new(
        Queue {
            dev,
            vm,
            state: SxLock::new(QState {
                hw,
                ring: [const { None }; MAX_PENDING],
                head: 0,
                len: 0,
                head_since: 0,
                lost: false,
                seqno: 0,
            }),
            _count: ObjCount::new(dev, sys::RDNA2_FE_QUEUE as u32),
        },
        M_WAITOK,
    );
    // SAFETY: boxed, never moves again.
    unsafe { sx_init(Pin::new_unchecked(&q.state), c"rdna2q") };
    {
        let fe = dev.fe();
        let mut list = sx_xlock(&fe.queues);
        let slot = list.iter().position(|x| x.is_none()).ok_or(EBUSY)?; // q dropped: freed
        list[slot] = NonNull::new(core::ptr::from_ref(&*q).cast_mut());
    }
    // From here the file owns the queue; its drop unregisters it.
    a.out_queue_fd = kfile::install(q, (bindings::FREAD | bindings::FWRITE) as c_int)?;
    Ok(())
}

fn errno(r: Result<()>) -> c_int {
    match r {
        Ok(()) => 0,
        Err(e) => e.as_c_type(),
    }
}

/// `fo_ioctl` of a VM fd: QUEUE_CREATE.
///
/// # Safety
///
/// Called by the kernel only, with a held VM file and the argument copied in.
pub(crate) unsafe extern "C" fn vm_ioctl(
    fp: *mut file,
    com: u_long,
    data: *mut c_void,
    _cred: *mut ucred,
    _td: *mut thread,
) -> c_int {
    // SAFETY: the kernel's argument buffer for this command.
    let mut d = unsafe { IoctlData::from_raw(com, data.cast()) };
    match com {
        sys::RDNA2_RS_IOC_QUEUE_CREATE => super::ioctl::with_arg(&mut d, |a| errno(create(fp, a))),
        _ => ENOTTY.as_c_type(),
    }
}

/// `fo_ioctl` of a queue fd: QUEUE_SUBMIT.
///
/// # Safety
///
/// Called by the kernel only, with a held queue file and the argument copied in.
unsafe extern "C" fn queue_ioctl(
    fp: *mut file,
    com: u_long,
    data: *mut c_void,
    _cred: *mut ucred,
    _td: *mut thread,
) -> c_int {
    // SAFETY: a held queue file (this table is Queue's only), so f_data is our Queue.
    let q = unsafe { &*(*fp).f_data.cast::<Queue>() };
    // SAFETY: the kernel's argument buffer for this command.
    let mut d = unsafe { IoctlData::from_raw(com, data.cast()) };
    match com {
        sys::RDNA2_RS_IOC_QUEUE_SUBMIT => super::ioctl::with_arg(&mut d, |a| errno(q.submit(a))),
        sys::RDNA2_RS_IOC_QUEUE_MAP2 => EOPNOTSUPP.as_c_type(), // kernel-mode queues only
        _ => ENOTTY.as_c_type(),
    }
}
