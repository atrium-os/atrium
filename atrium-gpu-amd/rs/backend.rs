/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * backend.rs — the one place the front-end calls into C.
 *
 * `Dev` is a device (its C softc) seen from the front-end: the backend vtable
 * (`sc->backend`, the per-architecture hardware seam: amd = GPUVM + PM4 over
 * gpusim or silicon) and the few C helpers the front-end needs from queue.c,
 * irq.c and glue.c. Each call here is an FFI call and so `unsafe` inside; the
 * methods are safe because their arguments are live objects the front-end
 * owns, and because the C side honours the contracts written next to each op
 * in atrium_gpu_amd.h. That trust in the C backend is where the port's safety
 * ends, by design: the hardware half stays C for now.
 */

use crate::defer::{BusyAt, DevState};
use crate::sys;
use core::ffi::{c_int, c_void};
use kpi::prelude::*;
use kpi::ErrCode;

/// A VM id's bit in the free rule's masks (si_client.c SI_VM_BIT): exact for ids below 64,
/// shared above, where a shared bit only preempts more queues or waits longer (never less).
pub fn vm_bit(id: u16) -> u64 {
    1u64 << (id % 64)
}

/// A GPU device. The softc outlives every object made from it: module detach waits until the
/// BO, VM and syncobj counts are zero and the cdevs are destroyed.
#[derive(Copy, Clone)]
pub struct Dev(*mut sys::atrium_amd_softc);

// SAFETY: the softc is shared device state with its own locks.
unsafe impl Send for Dev {}
unsafe impl Sync for Dev {}

fn check(err: c_int) -> Result<()> {
    if err == 0 { Ok(()) } else { Err(ErrCode::from(err)) }
}

impl Dev {
    /// # Safety
    ///
    /// `sc` is an attached device's softc (a cdev's si_drv1).
    pub unsafe fn from_raw(sc: *mut sys::atrium_amd_softc) -> Self {
        Dev(sc)
    }

    /// The device behind one of its cdevs.
    ///
    /// # Safety
    ///
    /// `dev` is a cdev this module created (si_drv1 is the softc).
    pub unsafe fn from_cdev(dev: *mut kpi::bindings::cdev) -> Self {
        Dev(unsafe { sys::amd_rs_cdev_softc(dev) })
    }

    pub fn raw(self) -> *mut sys::atrium_amd_softc {
        self.0
    }

    fn ops(self) -> &'static sys::atrium_gpu_backend_ops {
        // SAFETY: a static vtable of this module, set before any cdev exists.
        unsafe { &*sys::amd_rs_backend(self.0) }
    }

    // --- address spaces (vm_setup self-cleans on failure; teardown undoes a setup) ---

    pub fn vm_setup(self, vm: &mut sys::atrium_amd_vm) -> Result<()> {
        check(unsafe { (self.ops().vm_setup.unwrap())(self.0, vm) })
    }

    pub fn vm_teardown(self, vm: &mut sys::atrium_amd_vm) {
        unsafe { (self.ops().vm_teardown.unwrap())(vm) }
    }

    /// Write one page's PTE in `vm`. The VA lies in the VM's window (the arena handed it out).
    /// `prot`: AMD_VM_WRITE and/or AMD_VM_EXEC (read is implied).
    pub fn map_page(self, vm: *mut sys::atrium_amd_vm, va: u64, phys: u64, vram: bool, prot: u32) -> Result<()> {
        check(unsafe { (self.ops().map_page.unwrap())(vm, va, phys as _, vram as c_int, prot as _) })
    }

    pub fn unmap_page(self, vm: *mut sys::atrium_amd_vm, va: u64) {
        unsafe { (self.ops().unmap_page.unwrap())(vm, va) }
    }

    pub fn vm_flush(self, vm: *mut sys::atrium_amd_vm) {
        if let Some(f) = self.ops().vm_flush {
            unsafe { f(vm) }
        }
    }

    pub fn bo_xfer_user(self, bo: *mut sys::atrium_amd_bo, offset: u64, user_ptr: u64, len: u64, write: bool) -> Result<()> {
        check(unsafe { sys::amd_bo_xfer_user(bo, offset, user_ptr, len, write as c_int) })
    }

    pub fn bo_seal_revoke_writes(self, bo: *mut sys::atrium_amd_bo) {
        unsafe { sys::amd_bo_seal_revoke_writes(bo) }
    }

    pub unsafe fn bo_mmap(
        self,
        bo: *mut sys::atrium_amd_bo,
        map: kpi::bindings::vm_map_t,
        addr: *mut kpi::bindings::vm_offset_t,
        size: kpi::bindings::vm_size_t,
        prot: kpi::bindings::vm_prot_t,
        cap_maxprot: kpi::bindings::vm_prot_t,
        flags: c_int,
        foff: kpi::bindings::vm_ooffset_t,
        td: *mut kpi::bindings::thread,
    ) -> c_int {
        unsafe { sys::amd_rs_bo_mmap(bo, map, addr, size, prot, cap_maxprot, flags, foff, td) }
    }

    // --- buffer objects ---

    /// Allocate the backing store into `bo` (self-cleaning on failure).
    pub fn bo_alloc(self, bo: &mut sys::atrium_amd_bo, size: u64, flags: u32) -> Result<()> {
        check(unsafe { (self.ops().bo_alloc.unwrap())(self.0, bo, size, flags) })
    }

    /// Release the backing store. Only once no queue can still reach it.
    pub fn bo_free(self, bo: &mut sys::atrium_amd_bo) {
        unsafe { (self.ops().bo_free.unwrap())(bo) }
    }

    /// Which hardware queues may still be running work under any of `vmids`, and each queue's
    /// generation now (queue.rs). Busy queues hold up a BO's free.
    pub fn busy_snapshot(self, vmids: &[u16]) -> BusyAt {
        let mut at = self.state().queues.snapshot(self, Some(vmids));
        let mine = vmids.iter().fold(0u64, |m, &v| m | vm_bit(v));
        at.uq = self.uq_vmids() & mine;
        at
    }

    /// Which queues are busy now (under any VM), and each queue's generation.
    pub fn queues_now(self) -> BusyAt {
        let mut at = self.state().queues.snapshot(self, None);
        at.uq = self.uq_vmids();
        at
    }

    /// The front-end's per-device state.
    pub fn state(self) -> &'static DevState {
        self.try_state().expect("rs_state set at attach")
    }

    /// The per-device state, if attach has set it up (and detach not yet torn it down).
    pub fn try_state(self) -> Option<&'static DevState> {
        let p = unsafe { sys::amd_rs_state(self.0) };
        // SAFETY: set at attach (amd_hwq_init) and freed at detach after every object made
        // from this device is gone.
        (!p.is_null()).then(|| unsafe { DevState::from_raw(p) })
    }

    /// Account deferred frees: `now` more (or fewer) waiting, `reaped` more completed.
    pub fn defer_count(self, now: c_int, reaped: c_int) {
        unsafe { sys::amd_rs_defer_count(self.0, now, reaped) }
    }

    /// Make sure the reaper runs soon.
    pub fn defer_kick(self) {
        unsafe { sys::amd_hwq_defer_kick(self.0) }
    }

    // --- submission (the backend op queue.rs implements for amd) ---

    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        self,
        client: *mut sys::atrium_amd_client,
        ring_va: u64,
        n_dwords: u32,
        engine: u32,
        vm: *mut sys::atrium_amd_vm,
        deadline_ns: u32,
        so: *mut sys::atrium_amd_syncobj,
        signal_value: u64,
    ) -> Result<()> {
        check(unsafe {
            (self.ops().submit.unwrap())(self.0, client, ring_va, n_dwords, engine, vm, deadline_ns, so, signal_value)
        })
    }

    /// Make `client` the exclusive owner of the queue for `engine`, running the ring at
    /// `ring_va` in `vm`. Returns the doorbell's page offset. `EOPNOTSUPP` without user queues.
    pub fn queue_map(self, client: *mut sys::atrium_amd_client, vm: *mut sys::atrium_amd_vm, ring_va: u64, engine: u32) -> Result<u32> {
        let f = self.ops().queue_map.ok_or(EOPNOTSUPP)?;
        let mut off = 0u32;
        check(unsafe { f(self.0, client, vm, ring_va, engine, &mut off) })?;
        Ok(off)
    }

    /// The doorbell mmap (queue.rs): checks the offset belongs to a queue `client` owns and
    /// returns a revocable pager object.
    ///
    /// # Safety
    ///
    /// The arguments are d_mmap_single's.
    pub unsafe fn mmap_single(
        self,
        client: *mut sys::atrium_amd_client,
        offset: *mut kpi::bindings::vm_ooffset_t,
        size: kpi::bindings::vm_size_t,
        object: *mut kpi::bindings::vm_object_t,
        nprot: c_int,
    ) -> c_int {
        unsafe { (self.ops().mmap_single.unwrap())(self.0, client, offset, size, object, nprot) }
    }

    /// Give back any queue `client` owns and revoke its doorbell mappings (queue.rs).
    pub fn client_close(self, client: *mut sys::atrium_amd_client) {
        unsafe { crate::queue::amd_hwq_client_close(self.0, client) }
    }

    // --- queue hardware and the completions a queue owes (queue.c helpers, cp.c) ---

    /// Program `engine`'s queue to run the ring at `ring_va` under `vmid`; the doorbell offset.
    pub fn queue_program(self, ring_va: u64, engine: u32, vmid: u16) -> Result<u32> {
        let mut off = 0u32;
        check(unsafe { sys::amd_queue_program(self.0, ring_va, engine, vmid, &mut off) })?;
        Ok(off)
    }

    /// Halt queue `qid`, dropping what it had queued.
    pub fn queue_stop(self, qid: u32) {
        unsafe { sys::amd_queue_stop(self.0, qid) }
    }

    /// The queue's read pointer.
    pub fn q_rptr(self, qid: u32) -> u32 {
        unsafe { sys::amd_rs_q_rptr(self.0, qid) }
    }

    /// Does the queue still owe a completion (an EOP not yet seen)?
    pub fn q_owes(self, qid: u32) -> bool {
        crate::pending::owes(self, qid)
    }

    /// Is there room on the queue's list for one more completion?
    pub fn q_room(self, qid: u32) -> bool {
        crate::pending::has_room(self, qid)
    }

    /// New work was programmed: register its completion (if `so`) and restart the hang clock.
    pub fn q_started(self, qid: u32, so: *mut sys::atrium_amd_syncobj, value: u64) {
        crate::pending::started(self, qid, so, value)
    }

    /// The queue was stopped: fail what it owed (EIO).
    pub fn q_stopped(self, qid: u32, was_busy: bool) {
        crate::pending::stopped(self, qid, was_busy)
    }

    /// Must this busy kernel-rung queue be stopped (it faulted, or made no progress for
    /// hang_ms)? Logs and counts the reason.
    pub fn q_hang(self, qid: u32, vmid: u16, rptr: u32) -> bool {
        crate::pending::hung(self, qid, vmid, rptr)
    }

    // --- sc->lock, for pending.rs's ScLocked ---

    pub fn sc_mtx_lock(self) {
        unsafe { sys::amd_rs_sc_lock(self.0) }
    }

    pub fn sc_mtx_unlock(self) {
        unsafe { sys::amd_rs_sc_unlock(self.0) }
    }

    pub fn sc_mtx_assert(self) {
        unsafe { sys::amd_rs_sc_assert(self.0) }
    }

    /// The kernel's tick counter (wraps; compare with wrapping_sub).
    pub fn ticks(self) -> c_int {
        unsafe { sys::amd_rs_ticks() }
    }

    /// hang_ms in ticks. sc->lock held.
    pub fn hang_ticks_locked(self) -> c_int {
        unsafe { sys::amd_rs_hang_ticks_locked(self.0) }
    }

    /// Add `n` to an isolation counter (AMD_RS_CNT_*). sc->lock held.
    pub fn count_locked(self, what: u32, n: u32) {
        unsafe { sys::amd_rs_count_locked(self.0, what as c_int, n) }
    }

    /// Log why the hang check stopped a queue (AMD_RS_STOP_*). Without sc->lock.
    pub fn q_report_stop(self, qid: u32, vmid: u16, what: u32) {
        unsafe { sys::amd_rs_q_report_stop(self.0, qid, vmid, what as c_int) }
    }

    pub fn q_count(self, what: u32) {
        unsafe { sys::amd_rs_q_count(self.0, what as c_int) }
    }

    pub fn q_deadline(self, ns: u32) {
        unsafe { sys::amd_rs_q_deadline(self.0, ns) }
    }

    /// Ring the doorbell. `signalled`: the submit put a completion on the queue's list, so
    /// silicon counts its fence against that list (gpusim ignores it).
    pub fn q_doorbell(self, off: u32, wptr: u32, signalled: bool) {
        unsafe { sys::amd_rs_q_doorbell(self.0, off, wptr, signalled as c_int) }
    }

    /// The doorbell BAR's base physical address, 0 if it cannot be mapped.
    pub fn doorbell_pa(self) -> u64 {
        unsafe { sys::amd_rs_doorbell_pa(self.0) }
    }

    /// Point `vmid` at the all-invalid page directory.
    pub fn vm_null_pd(self, vmid: u16) {
        unsafe { sys::amd_rs_vm_null_pd(self.0, vmid) }
    }

    /// Make sure the hang watchdog is running (there is kernel-rung work).
    pub fn watchdog_arm(self) {
        unsafe { sys::amd_rs_watchdog_arm(self.0) }
    }

    // --- syncobjs ---

    /// Forget every completion the ISR still owes `so` (it is about to be freed). Takes
    /// sc->lock, so the ISR is not using `so` once this returns.
    pub fn pending_scrub(self, so: *mut sys::atrium_amd_syncobj) {
        crate::pending::scrub(self, so);
        // ...and what the user queues owe it (si_client.c; a no-op elsewhere).
        unsafe { sys::amd_si_uq_scrub(self.0, so) }
    }

    // --- queue fds on MES user queues (uqueue.rs; si_client.c, 5c-2b) ---

    /// Add a user queue running in `vm`. Returns its slot. EOPNOTSUPP on a backend without.
    /// `gfx`: a gfx queue (stage 7a; kernel mode only). `user`: a user-mode queue on these
    /// pages (ring, writeback, EOP: kernel address and physical address of three contiguous
    /// pages that outlive the queue).
    pub fn uq_create(
        self,
        vm: *mut sys::atrium_amd_vm,
        prio: u32,
        gfx: bool,
        user: Option<(*mut u8, u64)>,
    ) -> Result<c_int> {
        let mut slot: c_int = -1;
        let (pg, pa) = user.unwrap_or((core::ptr::null_mut(), 0));
        check(unsafe { sys::amd_si_uq_create(self.0, vm, prio, gfx as c_int, pg, pa, &mut slot) })?;
        Ok(slot)
    }

    pub fn uq_create2(
        self,
        vm: *mut sys::atrium_amd_vm,
        tier: u32,
        mes_prio: u32,
        proc_quantum: u64,
        gang_quantum: u64,
        max_inflight: u32,
        long_running: bool,
        alloc_cwsr: bool,
        gfx: bool,
        user: Option<(*mut u8, u64)>,
    ) -> Result<c_int> {
        let mut slot: c_int = -1;
        let (pg, pa) = user.unwrap_or((core::ptr::null_mut(), 0));
        check(unsafe {
            sys::amd_si_uq_create2(
                self.0,
                vm,
                tier,
                mes_prio,
                proc_quantum,
                gang_quantum,
                max_inflight,
                long_running as c_int,
                alloc_cwsr as c_int,
                gfx as c_int,
                pg,
                pa,
                &mut slot,
            )
        })?;
        Ok(slot)
    }

    pub fn cwsr_ready(self) -> bool {
        unsafe { sys::amd_rs_cwsr_ready(self.0) != 0 }
    }

    pub fn uq_attach_cwsr(self, slot: c_int, cwsr_bytes: u64) -> Result<()> {
        check(unsafe { sys::amd_si_uq_attach_cwsr(self.0, slot, cwsr_bytes) })
    }

    pub fn uq_set_sched(
        self,
        slot: c_int,
        tier: u32,
        mes_prio: u32,
        proc_quantum: u64,
        gang_quantum: u64,
        weight: u32,
    ) -> Result<()> {
        check(unsafe {
            sys::amd_si_uq_set_sched(self.0, slot, tier, mes_prio, proc_quantum, gang_quantum, weight)
        })
    }

    pub fn uq_set_watchdog(self, slot: c_int, watchdog_ns: u64) -> Result<()> {
        check(unsafe { sys::amd_si_uq_set_watchdog(self.0, slot, watchdog_ns) })
    }

    pub fn uq_set_deadline_window(self, window_ns: u64) -> Result<()> {
        check(unsafe { sys::amd_si_uq_set_deadline_window(self.0, window_ns) })
    }

    pub fn set_reset_budget(self, count: u32, window_s: u32) -> Result<()> {
        check(unsafe { sys::amd_si_set_reset_budget(self.0, count, window_s) })
    }

    pub fn uq_evict_begin(self) {
        unsafe { sys::amd_si_uq_evict_begin(self.0) };
    }

    pub fn uq_evict_end(self) {
        unsafe { sys::amd_si_uq_evict_end(self.0) };
    }

    pub fn uq_suspend_low(self, max_tier: u32) -> Result<u32> {
        self.uq_suspend_low_jail(max_tier, -1)
    }

    pub fn uq_suspend_low_jail(self, max_tier: u32, target_jail: i32) -> Result<u32> {
        let mut n = 0u32;
        check(unsafe { sys::amd_si_uq_suspend_low_jail(self.0, max_tier, target_jail, &mut n) })?;
        Ok(n)
    }

    pub fn uq_set_jail_sched(
        self,
        jail_id: i32,
        tier: u32,
        mes_prio: u32,
        proc_quantum: u64,
        gang_quantum: u64,
        weight: u32,
        suspend_occluded: bool,
    ) -> Result<()> {
        check(unsafe {
            sys::amd_si_uq_set_jail_sched(
                self.0,
                jail_id,
                tier,
                mes_prio,
                proc_quantum,
                gang_quantum,
                weight,
                suspend_occluded as c_int,
            )
        })
    }

    pub fn ban_until_ns(self, uid: u32) -> u64 {
        unsafe { sys::amd_si_ban_until_ns(self.0, uid) }
    }

    pub fn broker_lease_set(self) -> bool {
        unsafe { sys::amd_rs_broker_lease_set(self.0) != 0 }
    }

    pub fn broker_lease_check(self) -> Result<()> {
        check(unsafe { sys::amd_rs_broker_lease_check(self.0) })
    }

    pub fn compositor_lease_check_cur(self) -> Result<()> {
        check(unsafe { sys::amd_rs_compositor_lease_check_cur(self.0) })
    }

    pub fn compositor_lease_check_target(self, jail_id: i32, owner_uid: u32) -> Result<()> {
        check(unsafe { sys::amd_rs_compositor_lease_check_target(self.0, jail_id, owner_uid) })
    }

    pub fn is_compositor_jail(self, jail_id: i32) -> bool {
        unsafe { sys::amd_rs_is_compositor_jail(self.0, jail_id) != 0 }
    }

    pub fn monotonic_ns() -> u64 {
        unsafe { sys::amd_rs_monotonic_ns() }
    }

    pub fn uq_vm_eligible_evict(self, vmid: u16, max_tier: u32) -> bool {
        unsafe { sys::amd_si_uq_vm_eligible_evict(self.0, vmid, max_tier) != 0 }
    }

    pub fn bo_migrate_prepare(self, bo: *mut sys::atrium_amd_bo) -> Result<sys::amd_bo_migrate> {
        let mut mig = unsafe { core::mem::MaybeUninit::<sys::amd_bo_migrate>::zeroed().assume_init() };
        check(unsafe { sys::amd_bo_migrate_prepare(self.0, bo, &mut mig) })?;
        Ok(mig)
    }

    pub fn bo_migrate_commit(
        self,
        bo: *mut sys::atrium_amd_bo,
        mig: &mut sys::amd_bo_migrate,
    ) -> u64 {
        let mut old_off = 0u64;
        unsafe { sys::amd_bo_migrate_commit(bo, mig, &mut old_off) };
        old_off
    }

    pub fn bo_migrate_abort(self, mig: &mut sys::amd_bo_migrate) {
        unsafe { sys::amd_bo_migrate_abort(mig) };
    }

    pub fn vram_free(self, off: u64, size: u64) {
        unsafe { sys::amd_vram_free(self.0, off, size) };
    }

    pub fn power_lease_acquire(self, lease_id: u64, ttl_ms: u32) -> Result<()> {
        check(unsafe { sys::amd_rs_power_lease_acquire(self.0, lease_id, ttl_ms) })
    }

    pub fn power_lease_release(self, lease_id: u64) {
        unsafe { sys::amd_rs_power_lease_release(self.0, lease_id) };
    }

    /// A user-mode queue's doorbell page (0 if none).
    pub fn uq_doorbell_pa(self, slot: c_int) -> u64 {
        unsafe { sys::amd_si_uq_doorbell_pa(self.0, slot) }
    }

    /// The GPU VA of a queue's fence (in its VM).
    pub fn uq_fence_va(self, slot: c_int) -> u64 {
        unsafe { sys::amd_si_uq_fence_va(self.0, slot) }
    }

    /// The queue runs (not lost, the card usable). Takes sc->lock.
    pub fn uq_alive(self, slot: c_int) -> bool {
        unsafe { sys::amd_si_uq_alive(self.0, slot) != 0 }
    }

    /// Take the queue off the GPU. Err: the hardware kept it, so its VM must never be freed.
    pub fn uq_destroy(self, slot: c_int) -> Result<()> {
        check(unsafe { sys::amd_si_uq_destroy(self.0, slot) })
    }

    /// Run `ib_dw` dwords at `ib` on the queue; on completion signal `so` (if non-NULL) to
    /// `value`. Returns the submit's number on the queue.
    pub fn uq_submit(self, slot: c_int, ib: u64, ib_dw: u32, so: *mut sys::atrium_amd_syncobj, value: u64) -> Result<u64> {
        let mut seqno = 0u64;
        check(unsafe { sys::amd_si_uq_submit(self.0, slot, ib, ib_dw, so, value, &mut seqno) })?;
        Ok(seqno)
    }

    pub fn uq_submit_multi(
        self,
        slot: c_int,
        ib: u64,
        ib_dw: u32,
        sos: &[*mut sys::atrium_amd_syncobj],
        values: &[u64],
        deadline_ns: u64,
    ) -> Result<u64> {
        let mut seqno = 0u64;
        check(unsafe {
            sys::amd_si_uq_submit_multi(
                self.0,
                slot,
                ib,
                ib_dw,
                sos.as_ptr(),
                values.as_ptr(),
                sos.len() as u32,
                deadline_ns,
                &mut seqno,
            )
        })?;
        Ok(seqno)
    }

    /// True if FreeBSD wants the current thread to yield the CPU.
    pub fn should_yield() -> bool {
        unsafe { sys::amd_rs_should_yield() != 0 }
    }

    /// Bounded adaptive syncobj wait spin window in microseconds (0..=500).
    pub fn syncobj_spin_us(self) -> u32 {
        let v = unsafe { sys::amd_rs_syncobj_spin_us(self.0) };
        if v <= 0 { 0 } else { (v as u32).min(500) }
    }

    /// Non-blocking check/retire of `slot` up to hardware sequence `seq`.
    pub fn uq_try_retire(self, slot: c_int, seq: u32) -> bool {
        unsafe { sys::amd_si_uq_try_retire(self.0, slot, seq) > 0 }
    }

    /// The free rule: preempt every user queue of the VMs in `mask` (`vm_bit`s) once.
    /// Returns the bits whose queues could not be (a BO of theirs waits for them to go).
    /// Sleeps (MES round trips).
    pub fn uq_preempt(self, mask: u64) -> u64 {
        unsafe { sys::amd_si_uq_preempt(self.0, mask) }
    }

    /// The VMs (`vm_bit`s of their ids) that have a user queue that may run.
    pub fn uq_vmids(self) -> u64 {
        unsafe { sys::amd_si_uq_vmids(self.0) }
    }

    pub fn syncobj_count(self, delta: c_int) {
        unsafe { sys::amd_rs_syncobj_count(self.0, delta) }
    }

    // --- doorbell grants ---

    /// Account a doorbell grant: `live` grant objects more (or fewer), and one more created.
    /// Live grants hold up module detach (amd_hwq_busy_refs).
    /// The calling thread's real uid: what its BOs are charged to (quota.rs).
    pub fn cur_ruid(self) -> u32 {
        unsafe { sys::amd_rs_cur_ruid() }
    }

    pub fn cur_jail_id(self) -> i32 {
        unsafe { sys::amd_rs_cur_jail_id() as i32 }
    }

    /// The per-uid cap in bytes, for VRAM or for System BOs.
    pub fn quota_limit(self, vram: bool) -> u64 {
        unsafe { sys::amd_rs_quota_limit(self.0, vram as c_int) }
    }

    /// The per-uid cap on live queue fds.
    pub fn queue_limit(self) -> u64 {
        unsafe { sys::amd_rs_queue_limit(self.0) }
    }

    pub fn quota_refused(self) {
        unsafe { sys::amd_rs_quota_refused(self.0) }
    }

    pub fn grant_count(self, live: c_int, created: bool) {
        unsafe { sys::amd_rs_grant_count(self.0, live, created as c_int) }
    }

    // --- device-wide ---

    pub fn caps(self) -> sys::atrium_gpu_backend_caps {
        // SAFETY: integers and string pointers; zero is "absent" for each.
        let mut c: sys::atrium_gpu_backend_caps = unsafe { core::mem::zeroed() };
        unsafe { (self.ops().get_caps.unwrap())(self.0, &mut c) };
        c
    }

    /// Interrupts serviced so far, and whether MSI-X is on.
    pub fn irqs(self) -> (u64, u32) {
        let (mut n, mut msix) = (0u64, 0u32);
        unsafe { sys::amd_rs_irqs(self.0, &mut n, &mut msix) };
        (n, msix)
    }

    pub fn gpu_reset(self) -> Result<()> {
        let f = self.ops().gpu_reset.ok_or(EOPNOTSUPP)?;
        check(unsafe { f(self.0) })
    }

    pub fn sched(self, s: &mut sys::atrium_gpu_sched) -> Result<()> {
        let f = self.ops().sched.ok_or(EOPNOTSUPP)?;
        unsafe { f(self.0, s) };
        Ok(())
    }

    pub fn powergate(self, p: &mut sys::atrium_gpu_powergate) -> Result<()> {
        let f = self.ops().powergate.ok_or(EOPNOTSUPP)?;
        check(unsafe { f(self.0, p) })
    }
}

/// A watcher callback C code installs on a syncobj.
pub type WatchFn = unsafe extern "C" fn(*mut c_void);
