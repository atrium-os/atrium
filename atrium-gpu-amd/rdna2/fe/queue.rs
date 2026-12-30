/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fe/queue.rs — queue fds on the RDNA2 node, made with QUEUE_CREATE on a VM
 * fd. A compute queue (or the graphics queue, ME pipe 0 queue 0, which
 * runs IBs and fences the same way) is a kernel compute queue of its own on MEC1
 * (rdna2_hq.c); its QUEUE_SUBMIT is one IB at a VA of the queue's VM, run
 * under its VMID, then a fence. A copy queue (where the device offers one,
 * rdna2_fe_copy_on) shares the kernel's SDMA0 ring; its QUEUE_SUBMIT is a
 * list of copy and fill requests (atrium_gpu_copy_op) that this file checks
 * and rdna2_fe.c turns into SDMA packets, run under the VMID: the client
 * never writes engine commands. Either way the out-syncobjs are signalled
 * when the work lands.
 *
 * Completion: the EOP interrupt (or the 100 ms tick, rdna2_fe.c) queues the
 * service task, which retires every queue's landed fences in order. The
 * same pass loses a queue whose VM faulted while it had work (the IH names
 * the VMID) or whose oldest work has run longer than HANG_MS: the queue is
 * reset alone (rdna2_hq_reset), its outstanding work fails with EIO and it
 * refuses more; other queues run on. A copy queue counts work as landed
 * only once the IH has passed its trap, and is lost if its VMID faulted
 * since it was made (rdna2_fe_vmid_faults), so a copy that faulted fails
 * rather than retiring on its fence. A copy queue that hangs resets the
 * shared engine (rdna2_fe_cq_hang): the hung queue is lost, and every
 * other copy queue's work that had not landed fails with EIO while the
 * queue itself runs on. Closing a queue stops it; work that
 * had not landed by then is cancelled (ECANCELED).
 *
 * Each pending entry holds file references on its syncobjs, so a syncobj
 * closed by its user lives until it is signalled or failed. Lock order:
 * the device's queue list, then a queue's state, then its VM's (vm.rs).
 */

use super::syncobj::SyncObj;
use super::vm::Vm;
use super::account::{Charge, Cost};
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
/// Copy requests per submission, and their bytes in all (atrium_gpu_amd_abi.h).
const COPY_MAX_OPS: usize = sys::ATRIUM_GPU_COPY_MAX_OPS as usize;
const COPY_MAX_BYTES: u64 = 256 << 20;
/// A copy queue's bytes in flight (its pending submissions'): past it, EAGAIN as
/// for a full ring. With RDNA2_FE_CQ slots (16) this bounds what the engine can
/// hold to 16 GiB, under RDNA2_FE_SETTLE_MS (30 s) at anything over 0.6 GB/s, so
/// a settle that reaches its cap finds a client's work stuck, not an innocent
/// one queued behind work that is still running.
const COPY_QUEUE_INFLIGHT: u64 = 1 << 30;
const COPY_OP_SIZE: usize = size_of::<sys::atrium_gpu_copy_op>();
// The kernel IB window keeps a slot per pending submission (rdna2_fe.h).
const _: () = assert!(MAX_PENDING <= sys::RDNA2_FE_CQ_IBS as usize);

struct Pending {
    seq: u32,
    /// A copy submission's bytes (COPY_QUEUE_INFLIGHT).
    bytes: u64,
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
    /// A copy queue (rdna2_fe_cq_*), not a compute queue (rdna2_fe_q_*).
    copy: bool,
    /// A copy queue: its VMID's fault count when it was made.
    faults0: u32,
    ring: [Option<Pending>; MAX_PENDING],
    head: usize,
    len: usize,
    /// Ticks when the current oldest entry became the oldest.
    head_since: c_int,
    /// Lost to a fault or hang: refuses new work with EIO.
    lost: bool,
    seqno: u64,
    /// The pending submissions' bytes (a copy queue's; COPY_QUEUE_INFLIGHT).
    inflight: u64,
}

pub struct Queue {
    dev: Dev,
    /// A copy queue (also in `state`, for its methods); fixed when made.
    copy: bool,
    /// True iff created at PRIORITY_CRITICAL.
    is_critical: bool,
    /// True iff created on a compositor-leased account.
    is_compositor: bool,
    vm: FileRef<Vm>,
    state: SxLock<QState>,
    /// On the VM's account: a minted client holds at most its queue quota.
    _charge: Charge,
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
    /// Has submission `seq` landed: Some(0), or Some(EIO) for work a reset dropped (an
    /// engine reset for copy work, a GPU reset for any) or a wave kill took; None while it
    /// is pending. ECANCELED instead of EIO where the reset was not this queue's account's
    /// doing. Only retire() may call this, oldest first under the queue's state lock:
    /// rdna2_hq_killed drops the marks older than `seq`, so asking about an earlier one after
    /// a later one could read killed work as done.
    fn landed(&self, dev: Dev, seq: u32) -> Option<c_int> {
        // SAFETY: our live queue, of the kind `copy` says.
        let state = unsafe {
            if self.copy {
                sys::rdna2_fe_cq_state(dev.raw(), self.hw.as_ptr(), seq)
            } else {
                sys::rdna2_fe_q_state(dev.raw(), self.hw.as_ptr(), seq)
            }
        };
        match state {
            sys::RDNA2_FE_CQ_DONE => Some(0),
            sys::RDNA2_FE_CQ_SPARED => {
                // Asked once a job (retire pops it), so this counts jobs. The reset said
                // whose they are, one line a queue. A closed queue's ECANCELED is not here.
                // SAFETY: bumps an atomic counter of our live device.
                unsafe { sys::rdna2_fe_spared(dev.raw()) };
                Some(bindings::ECANCELED as c_int)
            }
            sys::RDNA2_FE_CQ_DEAD => {
                // The one EIO no other line names: a reset dropped this work, or a wave
                // kill for another queue of its VM took it.
                println!(
                    "atrium_gpu_amd_rdna2: fe: {} queue: work {:#x} failed EIO: dropped by an engine or GPU reset, or its VM's waves were killed",
                    if self.copy { "copy" } else { "compute" },
                    seq
                );
                Some(bindings::EIO as c_int)
            }
            _ => None,
        }
    }

    /// Lose the queue: reset it (a compute queue; a copy queue's hang has already reset
    /// the engine, rdna2_fe_cq_hang); fail everything outstanding with EIO; refuse more.
    fn lose(&mut self, dev: Dev, vm: &Vm, why: &str) {
        let r = if self.copy {
            0
        } else {
            // SAFETY: our live queue; the C string is static.
            unsafe { sys::rdna2_fe_q_report(dev.raw(), self.hw.as_ptr(), c"before reset".as_ptr()) };
            // SAFETY: our live queue.
            unsafe { sys::rdna2_fe_q_reset(dev.raw(), self.hw.as_ptr()) }
        };
        println!(
            "atrium_gpu_amd_rdna2: fe: VMID {} {} queue lost: {}; {} job(s) failed ({})",
            vm.vmid(),
            if self.copy { "copy" } else { "compute" },
            why,
            self.len,
            r
        );
        self.lost = true;
        self.fail_all(vm, bindings::EIO as c_int);
    }

    /// Finish the oldest entry with `error` (0: signalled).
    fn pop(&mut self, vm: &Vm, error: c_int) {
        if let Some(mut p) = self.ring[self.head].take() {
            if self.copy {
                vm.copy_release(self.hw.as_ptr() as usize, p.seq);
                self.inflight -= p.bytes;
            }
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

    /// Retire every landed fence, oldest first. A copy queue whose VMID faulted is lost
    /// instead: the fault came through the IH before the trap that would retire it.
    fn retire(&mut self, dev: Dev, vm: &Vm) {
        if self.copy && !self.lost && self.len != 0 {
            // SAFETY: plain read of a counter.
            if unsafe { sys::rdna2_fe_vmid_faults(dev.raw(), vm.vmid()) } != self.faults0 {
                self.lose(dev, vm, "its VM faulted");
                return;
            }
        }
        while let Some(seq) = self.head_seq() {
            match self.landed(dev, seq) {
                Some(error) => self.pop(vm, error),
                None => break,
            }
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
        // Out of the list first (no service pass sees it after this), and the list
        // lock is not held across the wait below.
        {
            let mut list = sx_xlock(&fe.queues);
            let me = core::ptr::from_ref(self);
            for slot in list.iter_mut() {
                if slot.is_some_and(|p| core::ptr::eq(p.as_ptr(), me)) {
                    *slot = None;
                }
            }
        }
        let mut st = sx_xlock(&self.state);
        if st.copy {
            // Wait for its outstanding work with no lock held (settle), then stop: charged
            // only if the engine was stuck on this queue's own work.
            let mut seqs = [0u32; MAX_PENDING];
            let n = st.len;
            for (i, s) in seqs.iter_mut().enumerate().take(n) {
                *s = st.ring[(st.head + i) % MAX_PENDING].as_ref().map_or(0, |p| p.seq);
            }
            let hw = st.hw;
            drop(st);
            let mine = &seqs[..n];
            let dev = self.dev;
            let mut how = settle(
                dev,
                || {
                    mine.iter().any(|&s| {
                        // SAFETY: our queue, live until rdna2_fe_cq_free below.
                        let state = unsafe { sys::rdna2_fe_cq_state(dev.raw(), hw.as_ptr(), s) };
                        state == sys::RDNA2_FE_CQ_PENDING as c_int
                    })
                },
                |s| mine.contains(&s),
            );
            // A closing queue has left fe.queues: its own ownership of the head comes from
            // its snapshot, not charge_ring_head.
            if let Settled::Capped(Some(head)) = how {
                if mine.contains(&head) {
                    how = Settled::Stuck;
                } else {
                    let _ = charge_ring_head(dev, head);
                }
            }
            st = sx_xlock(&self.state);
            // SAFETY: from rdna2_fe_cq_new: stopped (its work landed, or the engine was
            // reset or halted), so the engine no longer reads its window; what landed is
            // signalled, the rest cancelled; then freed, only here.
            unsafe { sys::rdna2_fe_cq_stop(self.dev.raw(), st.hw.as_ptr(), how == Settled::Stuck) };
            st.retire(self.dev, &self.vm);
            st.fail_all(&self.vm, bindings::ECANCELED as c_int);
            // SAFETY: as above.
            unsafe { sys::rdna2_fe_cq_free(self.dev.raw(), st.hw.as_ptr()) };
        } else {
            // SAFETY: from rdna2_fe_q_new: stopped (drained, or its waves killed), so its
            // fence page no longer moves; what landed is signalled, the rest cancelled; then
            // freed, only here.
            unsafe { sys::rdna2_fe_q_stop(self.dev.raw(), st.hw.as_ptr()) };
            st.retire(self.dev, &self.vm);
            st.fail_all(&self.vm, bindings::ECANCELED as c_int);
            // SAFETY: stopped above, and nothing else holds it (we are its only owner).
            unsafe { sys::rdna2_fe_q_free(self.dev.raw(), st.hw.as_ptr()) };
        }
        drop(st);
        self.vm.idle();
    }
}

impl Queue {
    /// The service pass for this queue (see the file comment).
    pub fn service(&self, fault_vmids: u32) {
        let mut st = sx_xlock(&self.state);
        st.retire(self.dev, &self.vm);
        if st.lost || st.len == 0 {
            drop(st);
            self.vm.idle();
            return;
        }
        let vmid = self.vm.vmid();
        let head = st.head_seq().unwrap_or(0);
        // SAFETY: our live compute or graphics queue.
        let waiting = !st.copy && unsafe { sys::rdna2_fe_q_waiting(self.dev.raw(), st.hw.as_ptr(), head) };
        // SAFETY: as above.
        let overrun = !st.copy && unsafe { sys::rdna2_fe_q_overrun(self.dev.raw(), st.hw.as_ptr()) };
        if waiting {
            // Its turn has not come (rdna2_turn.c): the hang clock starts when it does.
            st.head_since = ticks();
        }
        if !st.copy && fault_vmids & (1u32 << (vmid & 31)) != 0 {
            st.lose(self.dev, &self.vm, "its VM faulted");
        } else if ticks().wrapping_sub(st.head_since) > hang_ticks() {
            // A copy queue waiting behind another queue's hung work is not the one
            // stuck (EBUSY): it waits for that queue's check to reset the engine.
            // SAFETY: our live copy queue.
            let r = if st.copy { unsafe { sys::rdna2_fe_cq_hang(self.dev.raw(), st.hw.as_ptr(), head) } } else { 0 };
            if r == 0 {
                st.retire(self.dev, &self.vm); // a copy queue: it landed, its trap unseen
            }
            if r != EBUSY.as_c_type() && !st.lost && st.len != 0 {
                if !st.copy {
                    // SAFETY: our live compute or graphics queue.
                    unsafe { sys::rdna2_fe_q_hung(self.dev.raw(), st.hw.as_ptr()) };
                }
                st.lose(self.dev, &self.vm, "its oldest work hung");
            }
        } else if overrun {
            st.lose(self.dev, &self.vm, "its work ran past its turn while others waited");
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
        let copy = self.copy;
        let mut ops = [sys::atrium_gpu_copy_op { op: 0, value: 0, src_va: 0, dst_va: 0, size: 0 }; COPY_MAX_OPS];
        let mut nops = 0usize;
        if copy {
            nops = read_copy_ops(a.blob_va, a.blob_size, &mut ops)?;
        } else if a.blob_size == 0 || a.blob_size % 4 != 0 || a.blob_size / 4 > IB_MAX_DW || a.blob_va & 3 != 0 {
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
        let bytes: u64 = ops[..nops].iter().map(|o| o.size).sum();
        let mut p = Pending { seq: 0, bytes, n: 0, outs: [const { None }; MAX_DEPS], vals: [0; MAX_DEPS] };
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
        st.retire(self.dev, &self.vm);
        if st.lost {
            return Err(EIO);
        }
        if st.len == MAX_PENDING || st.inflight + bytes > COPY_QUEUE_INFLIGHT {
            return Err(EAGAIN);
        }
        let mut seq: u32 = 0;
        let r = if copy {
            let hw = st.hw.as_ptr();
            let (dev, vmid) = (self.dev, self.vm.vmid());
            // Every range is checked against the VM's bindings and held, under one lock.
            let claim = self.vm.copy_claim(&ops[..nops], hw as usize, || {
                let mut s: u32 = 0;
                // SAFETY: our live copy queue; `ops[..nops]` were checked by read_copy_ops
                // and lie in the VM's bindings, and the packets made from them run under
                // our VM's VMID.
                let r = unsafe { sys::rdna2_fe_cq_submit(dev.raw(), hw, ops.as_ptr(), nops as u32, vmid, &mut s) };
                check(r).map(|()| s)
            });
            match claim {
                Ok(s) => {
                    seq = s;
                    0
                }
                Err(e) => e.as_c_type(),
            }
        } else {
            // SAFETY: our live queue; the IB runs under our VM's VMID.
            unsafe {
                sys::rdna2_fe_q_submit(
                    self.dev.raw(),
                    st.hw.as_ptr(),
                    a.blob_va,
                    (a.blob_size / 4) as u32,
                    self.vm.vmid(),
                    &mut seq,
                )
            }
        };
        check(r).map_err(|e| if e == ENOSPC { EAGAIN } else { e })?;
        p.seq = seq;
        if st.len == 0 {
            st.head_since = ticks();
        }
        let tail = (st.head + st.len) % MAX_PENDING;
        st.ring[tail] = Some(p);
        st.len += 1;
        st.inflight += bytes;
        self.vm.busy.fetch_add(1, Ordering::AcqRel);
        st.seqno += 1;
        a.out_seqno = st.seqno;
        Ok(())
    }
}

/// A copy queue's submission: `size` bytes at user address `va`, a list of
/// atrium_gpu_copy_op. Every request is checked here, before the kernel writes a packet
/// from it: a known op, no stray fields, a non-zero size, every byte it touches inside
/// the client arena, fills in whole dwords, and the list and its bytes within the ABI's
/// limits. Returns the number of requests.
fn read_copy_ops(va: u64, size: u64, ops: &mut [sys::atrium_gpu_copy_op; COPY_MAX_OPS]) -> Result<usize> {
    if size == 0 || size % COPY_OP_SIZE as u64 != 0 || size / COPY_OP_SIZE as u64 > COPY_MAX_OPS as u64 {
        return Err(EINVAL);
    }
    let n = (size / COPY_OP_SIZE as u64) as usize;
    let (lo, hi) = (sys::RDNA2_FE_VA_BASE as u64, sys::RDNA2_FE_VA_BASE as u64 + sys::RDNA2_FE_VA_SIZE as u64);
    let inside = |a: u64, len: u64| a >= lo && a.checked_add(len).is_some_and(|end| end <= hi);
    let mut total: u64 = 0;
    for (i, slot) in ops.iter_mut().enumerate().take(n) {
        let addr = va.checked_add((i * COPY_OP_SIZE) as u64).ok_or(EINVAL)?;
        let o: sys::atrium_gpu_copy_op = UserSlice::new(addr, COPY_OP_SIZE).read_obj()?;
        if o.size == 0 || !inside(o.dst_va, o.size) {
            return Err(EINVAL);
        }
        match o.op {
            x if x == sys::ATRIUM_GPU_COPY_OP_COPY as u32 => {
                if o.value != 0 || !inside(o.src_va, o.size) {
                    return Err(EINVAL);
                }
            }
            x if x == sys::ATRIUM_GPU_COPY_OP_FILL as u32 => {
                if o.src_va != 0 || o.dst_va % 4 != 0 || o.size % 4 != 0 {
                    return Err(EINVAL);
                }
            }
            _ => return Err(EINVAL),
        }
        total = total.checked_add(o.size).ok_or(EINVAL)?;
        if total > COPY_MAX_BYTES {
            return Err(EINVAL);
        }
        *slot = o;
    }
    Ok(n)
}

/// QUEUE_CREATE on a VM fd.
fn create(vm_fp: *mut file, a: &mut sys::atrium_gpu_queue_create) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_queue_create>() || a._pad != 0 {
        return Err(EINVAL);
    }
    let copy = a.family_id == sys::ATRIUM_GPU_QUEUE_FAMILY_COPY as u32;
    // The graphics queue runs IBs and fences as a compute queue does; only its HQD differs.
    let gfx = a.family_id == sys::ATRIUM_GPU_QUEUE_FAMILY_GFX as u32;
    if a.family_id != sys::ATRIUM_GPU_QUEUE_FAMILY_COMPUTE as u32 && !copy && !gfx {
        return Err(EINVAL);
    }
    if a.flags & sys::ATRIUM_GPU_QUEUE_FLAG_USER_MODE as u32 != 0 {
        return Err(EOPNOTSUPP); // no MES: kernel-mode queues only
    }
    let explicit_prio = (a.flags & sys::ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO as u32) != 0;
    let allowed_flags = (sys::ATRIUM_GPU_QUEUE_FLAG_EXPLICIT_PRIO
        | sys::ATRIUM_GPU_QUEUE_FLAG_LONG_RUNNING) as u32;
    if (a.flags & !allowed_flags) != 0 {
        return Err(EINVAL);
    }
    // SAFETY: the kernel holds the VM file for the call.
    let vm = unsafe { FileRef::<Vm>::from_file(vm_fp) }?;
    let dev = vm.dev();
    let is_compositor = vm.account().is_some_and(|ac| ac.is_compositor.load(Ordering::Acquire));
    let is_critical = if explicit_prio {
        if a.priority == sys::ATRIUM_GPU_PRIORITY_CRITICAL as u32 {
            // SAFETY: plain cred checks on curthread.
            let privileged = unsafe { sys::rdna2_fe_priv_driver() } == 0;
            let comp_ok = is_compositor
                && unsafe { sys::rdna2_fe_compositor_lease_check_cur(dev.raw()) } == 0;
            if !privileged && !comp_ok {
                return Err(EPERM);
            }
            true
        } else if a.priority < sys::ATRIUM_GPU_PRIORITY_CRITICAL as u32 {
            false
        } else {
            return Err(EINVAL);
        }
    } else {
        if a.priority != 0 {
            return Err(EINVAL);
        }
        false
    };
    // SAFETY: plain read of a device flag.
    if copy && !unsafe { sys::rdna2_fe_copy_on(dev.raw()) } {
        return Err(EINVAL); // not offered on this device (QUERY_CAPS does not list it)
    }
    // SAFETY: plain read of a device flag.
    if gfx && !unsafe { sys::rdna2_fe_gfx_on(dev.raw()) } {
        return Err(EINVAL); // likewise
    }
    let charge = Charge::take(vm.account(), Cost { bytes: 0, queues: 1, vms: 0, objs: 1 })?;
    // A reset this queue's work causes is charged to its app (rdna2_recover.c).
    let (blame, uid) = vm.account().map_or((0, super::account::NO_UID), |a| (a.blame, a.uid));
    let mut err: c_int = 0;
    // SAFETY: plain read of a counter, before the queue can run anything.
    let faults0 = unsafe { sys::rdna2_fe_vmid_faults(dev.raw(), vm.vmid()) };
    // SAFETY: plain calls, `vm` held for the queue's life; NULL with err set on failure.
    let hw = NonNull::new(unsafe {
        if copy { sys::rdna2_fe_cq_new(dev.raw(), vm.hw(), blame, uid, &mut err) } else { sys::rdna2_fe_q_new(dev.raw(), gfx, vm.vmid(), blame, uid, vm.owner.0, vm.owner.1, &mut err) }
    })
    .ok_or_else(|| ErrCode::from(if err != 0 { err } else { bindings::ENOMEM as c_int }))?;
    let q = Box::new(
        Queue {
            dev,
            copy,
            is_critical,
            is_compositor,
            vm,
            state: SxLock::new(QState {
                hw,
                copy,
                faults0,
                ring: [const { None }; MAX_PENDING],
                inflight: 0,
                head: 0,
                len: 0,
                head_since: 0,
                lost: false,
                seqno: 0,
            }),
            _charge: charge,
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
        sys::RDNA2_RS_IOC_QUEUE_SUBMIT => {
            if q.is_critical {
                // SAFETY: plain cred checks on curthread.
                let privileged = unsafe { sys::rdna2_fe_priv_driver() } == 0;
                let comp_ok = q.is_compositor
                    && unsafe { sys::rdna2_fe_compositor_lease_check_cur(q.dev.raw()) } == 0;
                if !privileged && !comp_ok {
                    return EPERM.as_c_type();
                }
            }
            super::ioctl::with_arg(&mut d, |a| errno(q.submit(a)))
        }
        sys::RDNA2_RS_IOC_QUEUE_MAP2 => EOPNOTSUPP.as_c_type(), // kernel-mode queues only
        _ => ENOTTY.as_c_type(),
    }
}

/// How a settle wait ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// Nothing it waited for is outstanding.
    Landed,
    /// The engine made no progress for RDNA2_FE_STALL_MS, stuck on work of `ours`:
    /// stop and charge.
    Stuck,
    /// RDNA2_FE_SETTLE_MS passed with the engine still moving, or stuck on another
    /// app's work whose own hang check did not reset it. `Some(head)`: one
    /// submission, `head`, has been the oldest not landed for RDNA2_FE_HEAD_MS: its
    /// owner is charged. None: the head kept changing; the reset is uncharged.
    Capped(Option<u32>),
}

/// Wait, holding no lock (the service pass retires work and runs each queue's hang
/// check meanwhile), while `pending()`. The engine stuck on another app's work is not
/// this caller's to charge: that queue's own hang check resets it (fe_cq_hang), and
/// the wait goes on.
pub fn settle(dev: Dev, mut pending: impl FnMut() -> bool, ours: impl Fn(u32) -> bool) -> Settled {
    let mut w = sys::rdna2_fe_wait { last: 0, stall_ms: 0, total_ms: 0 };
    // SAFETY: plain call on our device with our own wait state.
    unsafe { sys::rdna2_fe_wait_begin(dev.raw(), &mut w) };
    // SAFETY: plain reads of the device's settings and the engine's fence.
    let head_ms = unsafe { sys::rdna2_fe_head_ms(dev.raw()) };
    // SAFETY: as above.
    let mut head = unsafe { sys::rdna2_fe_sdma_stuck(dev.raw()) };
    let mut head_since = 0u32;
    loop {
        if !pending() {
            return Settled::Landed;
        }
        // SAFETY: plain read of the engine's fence.
        let h = unsafe { sys::rdna2_fe_sdma_stuck(dev.raw()) };
        if h != head {
            head = h;
            head_since = w.total_ms;
        }
        if w.stall_ms >= sys::RDNA2_FE_STALL_MS as u32 && ours(h) {
            return Settled::Stuck;
        }
        // SAFETY: as above.
        if !unsafe { sys::rdna2_fe_wait_tick(dev.raw(), &mut w) } {
            let aged = w.total_ms - head_since >= head_ms;
            return Settled::Capped(aged.then_some(head));
        }
    }
}

/// The settle cap passed with the engine on submission `head`: reset it charged to
/// the queue whose work that is, if it is a live one (a closing queue's own settle
/// charges itself). Its work and everyone's on the engine is dropped. false: no
/// live queue owns `head` (the caller's stop resets, uncharged).
pub fn charge_ring_head(dev: Dev, head: u32) -> bool {
    let list = sx_xlock(&dev.fe().queues);
    for p in list.iter().flatten() {
        // SAFETY: registered queues are live until they take themselves out, under this lock.
        let q = unsafe { p.as_ref() };
        if !q.copy {
            continue;
        }
        let mut st = sx_xlock(&q.state);
        let owns = (0..st.len).any(|i| st.ring[(st.head + i) % MAX_PENDING].as_ref().is_some_and(|p| p.seq == head));
        if owns {
            // SAFETY: our live copy queue; stop does not wait.
            unsafe { sys::rdna2_fe_cq_stop(q.dev.raw(), st.hw.as_ptr(), true) };
            st.retire(q.dev, &q.vm);
            if st.len != 0 && !st.lost {
                st.lose(q.dev, &q.vm, "its work held the copy engine past the settle cap");
            }
            return true;
        }
    }
    false
}

/// Stop every copy queue of `vm` (teardown of a binding whose copies did not land:
/// the caller has settled). No wait: work still on the engine is dropped by a reset,
/// charged to this VM's app only if `charge`; what did not land fails, and the queue
/// is lost. Then no copy of this VM reads or writes the binding when its PTEs go.
pub fn stop_copy_queues(vm: &Vm, charge: bool) {
    let list = sx_xlock(&vm.dev().fe().queues);
    for p in list.iter().flatten() {
        // SAFETY: registered queues are live until they take themselves out, under this lock.
        let q = unsafe { p.as_ref() };
        if !q.copy || !core::ptr::eq(q.vm.as_ptr(), core::ptr::from_ref(vm)) {
            continue;
        }
        let mut st = sx_xlock(&q.state);
        // SAFETY: our live copy queue (stop does not wait, and is idempotent).
        unsafe { sys::rdna2_fe_cq_stop(q.dev.raw(), st.hw.as_ptr(), charge) };
        st.retire(q.dev, &q.vm);
        if st.len != 0 && !st.lost {
            st.lose(q.dev, &q.vm, "a binding its work used was closed");
        }
    }
}
