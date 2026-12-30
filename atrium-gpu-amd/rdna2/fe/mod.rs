/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fe/ — the RDNA2 module's client front-end (stage 5c,
 * docs/spec/atrium-gpu-amd-rdna2.md): /dev/atrium-gpuN with the RDNA4
 * module's ABI (atrium_gpu_amd_abi.h), the subset a kernel-mode compute
 * queue serves: VMs, System BOs, syncobjs, queue fds (QUEUE_CREATE on a VM
 * fd, QUEUE_SUBMIT on the queue fd), QUERY_CAPS. Its own copy rather than a
 * crate shared with RDNA4 (design doc §3.3: a generation is its own
 * module); the parts it copies say so.
 *
 * The hardware half is C (rdna2_fe.c, rdna2_vm.c, rdna2_hq.c). Every
 * argument comes from an unprivileged, possibly hostile client: each is
 * read with its size checked against the ioctl number, every fd is resolved
 * to a typed, held reference, and every length or offset is checked before
 * it touches memory.
 */

pub mod account;
pub mod ioctl;
pub mod queue;
pub mod syncobj;
#[allow(dead_code)]
pub mod sys;
pub mod vm;

use core::ffi::{c_int, c_void};
use core::pin::Pin;
use core::ptr::NonNull;
use kpi::boxed::Box;
use kpi::prelude::*;
use kpi::sync::sx::{SxLock, sx_init, sx_xlock};
use kpi::ErrCode;

/// The device, as the front-end sees it.
#[derive(Copy, Clone)]
pub struct Dev(*mut sys::rdna2_softc);

// SAFETY: the softc is shared device state with its own locks; it outlives every object
// made from it (detach is refused while any is open, rdna2_fe_stop).
unsafe impl Send for Dev {}
unsafe impl Sync for Dev {}

impl Dev {
    pub fn raw(self) -> *mut sys::rdna2_softc {
        self.0
    }

    /// The front-end's per-device state.
    pub fn fe(self) -> &'static Fe {
        // SAFETY: set by rdna2_rs_fe_new before the cdev exists, freed after every object
        // is gone (rdna2_fe_stop).
        unsafe { &*sys::rdna2_fe_state(self.0).cast::<Fe>() }
    }
}

pub fn check(err: c_int) -> Result<()> {
    if err == 0 { Ok(()) } else { Err(ErrCode::from(err)) }
}

/// One live client object (VM, BO pages, queue, syncobj) in the softc's count; detach
/// refuses while it is above 0.
pub struct ObjCount(Dev, u32);

impl ObjCount {
    /// `kind`: RDNA2_FE_VM, _BO (pages), _QUEUE or _SYNCOBJ.
    pub fn new(dev: Dev, kind: u32) -> Self {
        // SAFETY: plain counter update.
        unsafe { sys::rdna2_fe_obj(dev.raw(), kind, 1) };
        ObjCount(dev, kind)
    }
}

impl Drop for ObjCount {
    fn drop(&mut self) {
        // SAFETY: as in new; the last touch of the softc.
        unsafe { sys::rdna2_fe_obj(self.0.raw(), self.1, -1) };
    }
}

/// Queue slots on MEC1 the front-end can hand out (4 pipes x 8, less pipe 0 queue 0).
pub const MAX_QUEUES: usize = 32;

/// Apps with a minted client at once (one account each, by jail id).
pub const MAX_ACCOUNTS: usize = 128;

pub const MAX_SCHED_JAIL_LEASES: usize = 128;

/// Allocate `[Option<T>; N]` directly on the kernel heap without staging an
/// N-element array on FreeBSD's 16 KiB kernel stack.
fn box_none_array<T, const N: usize>() -> Box<[Option<T>; N]> {
    use core::mem::{align_of, size_of};
    use kpi::malloc::Malloc;

    let raw = malloc_aligned(
        size_of::<[Option<T>; N]>(),
        align_of::<[Option<T>; N]>(),
        M_DEVBUF::malloc_type(),
        M_WAITOK,
    )
    .cast::<[Option<T>; N]>();
    assert!(!raw.is_null(), "M_WAITOK allocation returned NULL");
    // SAFETY: `raw` is a properly aligned, exclusive heap allocation for
    // `[Option<T>; N]`. Each element is initialized to `None` in place before
    // transferring ownership to `Box::from_raw`.
    unsafe {
        let elem_ptr = raw.cast::<Option<T>>();
        for i in 0..N {
            elem_ptr.add(i).write(None);
        }
        Box::from_raw(raw)
    }
}

pub struct Fe {
    /// The live queues, for the service task. A queue's drop takes itself out first.
    pub queues: SxLock<Box<[Option<NonNull<queue::Queue>>; MAX_QUEUES]>>,
    /// The accounts of jails with a minted client (jail id > 0), shared by
    /// every mint for that jail. An entry is reused once its account is idle.
    pub accounts: SxLock<Box<[Option<(i32, kpi::sync::arc::Arc<account::Account>)>; MAX_ACCOUNTS]>>,
    /// Active `(jail_id, owner_lease_id, expires_monotonic_ns)` overrides
    /// installed via `ATRIUM_GPU_IOC_SCHED_JAIL`, swept every 100 ms by
    /// `rdna2_rs_fe_service` (`SIGSTOP`) and on `BrokerPriv` drop (`SIGKILL`).
    pub sched_leases: SxLock<Box<[Option<(i32, u64, u64)>; MAX_SCHED_JAIL_LEASES]>>,
}

// SAFETY: the pointers are reached only under the lock, while the queues are live.
unsafe impl Send for Fe {}
unsafe impl Sync for Fe {}

#[unsafe(no_mangle)]
pub extern "C" fn rdna2_rs_fe_new(_sc: *mut sys::rdna2_softc) -> *mut c_void {
    let fe: Box<Fe> = Box::new(
        Fe {
            queues: SxLock::new(box_none_array()),
            accounts: SxLock::new(box_none_array()),
            sched_leases: SxLock::new(box_none_array()),
        },
        M_WAITOK,
    );
    // SAFETY: boxed, never moves again.
    unsafe {
        sx_init(Pin::new_unchecked(&fe.queues), c"rdna2fe queues");
        sx_init(Pin::new_unchecked(&fe.accounts), c"rdna2acct");
        sx_init(Pin::new_unchecked(&fe.sched_leases), c"rdna2sched");
    }
    Box::into_raw(fe).cast()
}

/// # Safety
/// `p` is from rdna2_rs_fe_new, and no queue is left.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rdna2_rs_fe_free(p: *mut c_void) {
    if !p.is_null() {
        // SAFETY: per the contract.
        drop(unsafe { Box::<Fe>::from_raw(p.cast::<Fe>()) });
    }
}

/// The service pass (rdna2_fe.c's task): retire landed work, lose faulted or hung queues,
/// and sweep expired `SCHED_JAIL` leases every 100 ms.
///
/// # Safety
/// `sc` is the attached device, its front-end started.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rdna2_rs_fe_service(sc: *mut sys::rdna2_softc, fault_vmids: u32) {
    let dev = Dev(sc);
    {
        let list = sx_xlock(&dev.fe().queues);
        for q in list.iter().flatten() {
            // SAFETY: registered queues are live until they take themselves out, under this lock.
            unsafe { q.as_ref() }.service(fault_vmids);
        }
    }
    ioctl::sweep_expired_sched_leases(dev);
}
