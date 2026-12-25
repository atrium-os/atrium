/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fe/syncobj.rs — the timeline syncobj (ABI-v2 §5.6) for the RDNA2 node: a
 * monotonic 64-bit counter as an fd, waited on with SYNCOBJ_WAIT or through
 * kqueue (EVFILT_READ, threshold in the kevent `data`). Copied from the
 * RDNA4 front-end (../../rs/syncobj.rs) without its MES spin-wait and its
 * display watcher, which this module does not have.
 *
 * A completion owed to a syncobj holds a file reference on it (a queue's
 * pending entry, fe/queue.rs), so a syncobj is never freed with one owed:
 * no pointer to it is kept anywhere else.
 */

use super::{Dev, sys};
use core::ffi::{c_int, c_long, c_void};
use core::pin::Pin;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use kpi::bindings::{self, file, knote};
use kpi::boxed::Box;
use kpi::event::{FilterOps, Knote, SelInfo};
use kpi::file as kfile;
use kpi::prelude::*;
use kpi::sync::mtx::{Mutex, MutexGuard, SBT_1MS, mtx_init, mtx_lock, mtx_sleep_sbt, sbinuptime};

struct State {
    value: u64,
    /// Sticky: a completion owed here was lost (EIO) or cancelled (ECANCELED). Waiters for
    /// a value not yet reached get it instead of sleeping to their timeout.
    error: c_int,
}

pub struct SyncObj {
    // Field order is drop order: the knote list goes first, while its lock still exists.
    sel: SelInfo,
    state: Mutex<State>,
    fast_value: AtomicU64,
    fast_error: AtomicI32,
    dev: Dev,
    _charge: super::account::Charge,
    _count: super::ObjCount,
}

// SAFETY: everything mutable is behind `state` or atomic.
unsafe impl Send for SyncObj {}
unsafe impl Sync for SyncObj {}

kpi::file_ops!(SyncObj, |ops| {
    ops.fo_kqfilter = Some(syncobj_kqfilter);
});

impl SyncObj {
    pub fn dev(&self) -> Dev {
        self.dev
    }

    fn chan(&self) -> *const c_void {
        core::ptr::from_ref(&self.state).cast()
    }

    /// Wake blocking waiters and kqueue knotes. Lock held.
    fn notify(&self, g: &MutexGuard<'_, State>) {
        // SAFETY: plain KPI call on our own channel.
        unsafe { bindings::wakeup(self.chan()) };
        self.sel.knote_locked(g, 0);
    }

    /// Advance the timeline to `value` (never backwards).
    pub fn signal(&self, value: u64) {
        let mut g = mtx_lock(&self.state);
        if value > g.value {
            g.value = value;
            self.fast_value.store(value, Ordering::Release);
        }
        self.notify(&g);
    }

    /// A completion owed here will never come.
    pub fn fail(&self, error: c_int) {
        let mut g = mtx_lock(&self.state);
        if g.error == 0 {
            g.error = error;
            self.fast_error.store(error, Ordering::Release);
        }
        self.notify(&g);
    }

    pub fn value(&self) -> u64 {
        mtx_lock(&self.state).value
    }

    /// Wait until the timeline reaches `value`, for at most `timeout_ms` (0: check once).
    /// Returns an errno: 0, the sticky error, EINTR/ERESTART on a signal, or EWOULDBLOCK.
    pub fn wait(&self, value: u64, timeout_ms: u32) -> c_int {
        if self.fast_value.load(Ordering::Acquire) >= value {
            return 0;
        }
        // An absolute deadline: no int-ticks overflow on long timeouts.
        let end = sbinuptime().saturating_add(timeout_ms as i64 * SBT_1MS);
        let mut g = mtx_lock(&self.state);
        let mut serr = 0;
        while g.value < value && g.error == 0 && timeout_ms != 0 {
            let (g2, r) = mtx_sleep_sbt(
                self.chan(),
                g,
                bindings::PCATCH as c_int,
                c"rdna2syw",
                end,
                0,
                bindings::C_ABSOLUTE as c_int,
            );
            g = g2;
            serr = r;
            if serr != 0 {
                break;
            }
        }
        if g.value >= value {
            0
        } else if g.error != 0 {
            g.error
        } else if serr == bindings::EINTR as c_int || serr == bindings::ERESTART {
            serr
        } else {
            bindings::EWOULDBLOCK as c_int
        }
    }
}

/// SYNCOBJ_CREATE: a new syncobj fd at value 0.
pub fn create_fd(dev: Dev, acct: Option<&kpi::sync::arc::Arc<super::account::Account>>) -> Result<c_int> {
    let charge = super::account::Charge::take(acct, super::account::Cost::obj())?;
    let so = Box::new(
        SyncObj {
            sel: SelInfo::new(),
            state: Mutex::new(State { value: 0, error: 0 }),
            fast_value: AtomicU64::new(0),
            fast_error: AtomicI32::new(0),
            dev,
            _charge: charge,
            _count: super::ObjCount::new(dev, sys::RDNA2_FE_SYNCOBJ as u32),
        },
        M_WAITOK,
    );
    // SAFETY: the object is boxed and never moves again; the knote list is initialised with
    // the lock it lives beside and is dropped before it.
    unsafe {
        mtx_init(Pin::new_unchecked(&so.state), c"rdna2sync", None, None);
        so.sel.init_mtx(&so.state);
    }
    kfile::install(so, bindings::FREAD as c_int)
}

// --- kqueue: fire when value >= the threshold the knote carries ---

static SYNCOBJ_FILTOPS: FilterOps = FilterOps::fd(syncobj_filt_detach, syncobj_filt_event);

unsafe extern "C" fn syncobj_kqfilter(fp: *mut file, kn: *mut knote) -> c_int {
    // SAFETY: the kernel calls this with a held, live syncobj file (this table is SyncObj's).
    let so = unsafe { &*(*fp).f_data.cast::<SyncObj>() };
    // SAFETY: the kernel's knote, live for the call.
    let kn = unsafe { Knote::from_raw(kn) };
    if kn.filter() != bindings::EVFILT_READ as i16 {
        return bindings::EINVAL as c_int;
    }
    let _g = mtx_lock(&so.state);
    // SAFETY: the knote is detached (f_detach) before the file, and so the syncobj, goes away.
    unsafe {
        kn.set_ops(&SYNCOBJ_FILTOPS, core::ptr::from_ref(so).cast());
        so.sel.add(kn.as_ptr(), true);
    }
    0
}

unsafe extern "C" fn syncobj_filt_detach(kn: *mut knote) {
    // SAFETY: the kernel's knote, live for the call.
    let kn = unsafe { Knote::from_raw(kn) };
    // SAFETY: kn_hook was set to the live syncobj in syncobj_kqfilter.
    let so = unsafe { &*kn.hook::<SyncObj>() };
    let _g = mtx_lock(&so.state);
    // SAFETY: the knote was added to this list in syncobj_kqfilter; list lock held.
    unsafe { so.sel.remove(kn.as_ptr(), true) };
}

unsafe extern "C" fn syncobj_filt_event(kn: *mut knote, _hint: c_long) -> c_int {
    // SAFETY: the kernel's knote, live for the call.
    let kn = unsafe { Knote::from_raw(kn) };
    // SAFETY: the knlist calls f_event with the syncobj's lock held (knote_locked or the
    // kqueue's own scan, which takes the list lock), so the state can be read in place.
    let so = unsafe { &*kn.hook::<SyncObj>() };
    let st = unsafe { &*so.state.data_ptr() };
    kn.set_data(st.value as i64);
    // kn_sdata is the threshold from the kevent `data` field.
    if st.value >= kn.sdata() as u64 {
        return 1;
    }
    if st.error != 0 {
        // The work that would have reached the threshold is gone.
        kn.set_eof(st.error as u32);
        return 1;
    }
    0
}
