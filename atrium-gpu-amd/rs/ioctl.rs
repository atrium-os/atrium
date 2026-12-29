/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * ioctl.rs — the /dev/atrium-gpuN client node and the /dev/atrium-gpuNctl
 * control node. Was ioctl.c.
 *
 * The user-space ABI is atrium_gpu_amd_abi.h: create VMs, BOs and syncobjs
 * (each an fd), bind BOs into VMs, copy data in and out of System BOs, submit
 * a PM4 ring, map a queue's doorbell. Everything device-specific goes through
 * the backend vtable (sc->backend); this file is transport-neutral.
 *
 * Every argument comes from an unprivileged, possibly hostile client, so each
 * is read as a value with its size checked against the ioctl number, every fd
 * is resolved to a typed, held reference (released on every path by drop),
 * and every length or offset is checked before it touches memory.
 */

use crate::backend::Dev;
use crate::bo::{self, BoFile};
use crate::quota::AccountKey;
use crate::sched_policy::{
    mes_params_for, validate_control_priority, validate_reset_budget, validate_resp_lease,
    validate_vram_evict_priority, validate_weight, PriorityTier,
};
use crate::syncobj::{self, SyncObj};
use crate::sys;
use crate::uqueue::Queue;
use crate::vm::{self, Vm};
use core::ffi::{CStr, c_int, c_void};
use core::mem::size_of;
use core::pin::Pin;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use kpi::bindings::{self, caddr_t, cdev, file, thread, u_long, ucred, vm_object_t, vm_ooffset_t, vm_size_t};
use kpi::boxed::Box;
use kpi::cdev::{CdevPriv, set_cdevpriv, with_cdevpriv};
use kpi::file::{self as kfile, FileRef};
use kpi::kobj::AsCType;
use kpi::prelude::*;
use kpi::sync::sx::{SxLock, sx_init, sx_xlock};
use kpi::usercopy::{AsBytes, FromBytes, IoctlData, UserSlice};
use kpi::ErrCode;

/// The ioctl argument structs: plain integers with no padding, so any bytes are a valid
/// value and a copy back out leaks nothing. The sizes are the ABI's, checked at build time.
macro_rules! abi_structs {
    ($($t:ident = $size:expr;)*) => {
        $(
            const _: () = assert!(core::mem::size_of::<sys::$t>() == $size);
            // SAFETY: integer fields only, and the size assert above shows no padding (each
            // struct's fields add up to $size).
            unsafe impl FromBytes for sys::$t {}
            unsafe impl AsBytes for sys::$t {}
        )*
    };
}
abi_structs! {
    atrium_gpu_bo_alloc = 16;
    atrium_gpu_bo_xfer = 32;
    atrium_gpu_irqs = 16;
    atrium_gpu_syncobj_create = 8;
    atrium_gpu_syncobj_op = 16;
    atrium_gpu_syncobj_wait = 16;
    atrium_gpu_vm_create = 8;
    atrium_gpu_vm_bind = 16;
    atrium_gpu_vm_bind2 = 24;
    atrium_gpu_vm_unbind = 16;
    atrium_gpu_queue_map = 32;
    atrium_gpu_caps_query = 16;
    atrium_gpu_sched = 40;
    atrium_gpu_powergate = 24;
    atrium_gpu_queue_create = 24;
    atrium_gpu_queue_submit = 64;
    atrium_gpu_syncobj_point = 16;
    atrium_gpu_queue_map2 = 56;
    atrium_gpu_queue_family_info = 16;
    atrium_gpu_quota = 40;
    atrium_gpu_client_open = 64;
    atrium_gpu_set_quota = 48;
    atrium_gpu_query_usage = 88;
    atrium_gpu_bo_mmap_info = 24;
    atrium_gpu_bo_query = 24;
    atrium_gpu_bo_seal = 24;
    atrium_gpu_bo_export_share = 16;
    atrium_gpu_bo_import_share = 16;
    atrium_gpu_sched_ctl = 24;
    atrium_gpu_resp_lease = 16;
    atrium_gpu_vram_evict = 32;
    atrium_gpu_sched_jail = 24;
    atrium_gpu_usage_entry = 56;
    atrium_gpu_enum_usage = 24;
    atrium_gpu_vram_evict_jail = 40;
}

static NEXT_LEASE_ID: AtomicU64 = AtomicU64::new(1);

/// Per-open `cdevpriv` on `/dev/atrium-gpuNctl` holding transient GPU
/// responsiveness and per-jail scheduling leases that automatically revert on
/// fd close (`SIGKILL`) or watchdog TTL expiry (`SIGSTOP`).
pub struct BrokerPriv {
    dev: Dev,
    lease_id: u64,
    /// Who opened the node, and whether for writing. Opening it is devfs's
    /// own owner/mode check, so the opener is the node's owner (or root):
    /// that uid may mint clients through this fd (ABI §4.1, minted profile).
    opener_ruid: u32,
    opened_rw: bool,
}

unsafe impl Send for BrokerPriv {}
unsafe impl Sync for BrokerPriv {}
unsafe impl CdevPriv for BrokerPriv {}

impl BrokerPriv {
    fn new_boxed(dev: Dev, lease_id: u64, opener_ruid: u32, opened_rw: bool) -> Box<Self> {
        Box::new(
            BrokerPriv {
                dev,
                lease_id,
                opener_ruid,
                opened_rw,
            },
            M_WAITOK,
        )
    }
}

fn revert_jail_sched(dev: Dev, jail_id: i32) {
    let baseline = mes_params_for(PriorityTier::Normal, 100);
    let _ = dev.uq_set_jail_sched(
        jail_id,
        PriorityTier::Normal.as_u32(),
        baseline.mes_prio,
        baseline.proc_quantum_100ns,
        baseline.gang_quantum_100ns,
        100,
        false,
    );
}

/// Sweep expired `SCHED_JAIL` leases from `amd_rs_watchdog` (B3: guarantees
/// auto-revert within `<= TTL` even if `gpu-brokerd` is `SIGSTOP`ped).
/// Returns `true` if any active lease remains so the watchdog stays armed.
pub fn sweep_expired_sched_leases(dev: Dev) -> bool {
    let now_ns = Dev::monotonic_ns();
    let mut expired = [0i32; crate::defer::MAX_SCHED_JAIL_LEASES];
    let mut n_expired = 0usize;
    let mut any_left = false;
    {
        let mut leases = sx_xlock(&dev.state().sched_leases);
        for slot in leases.iter_mut() {
            if let Some((jid, _owner, exp)) = *slot {
                if now_ns >= exp {
                    expired[n_expired] = jid;
                    n_expired += 1;
                    *slot = None;
                } else {
                    any_left = true;
                }
            }
        }
    }
    for &jid in &expired[..n_expired] {
        revert_jail_sched(dev, jid);
    }
    any_left
}

impl Drop for BrokerPriv {
    fn drop(&mut self) {
        self.dev.power_lease_release(self.lease_id);
        let mut owned = [0i32; crate::defer::MAX_SCHED_JAIL_LEASES];
        let mut n_owned = 0usize;
        {
            let mut leases = sx_xlock(&self.dev.state().sched_leases);
            for slot in leases.iter_mut() {
                if let Some((jid, owner, _)) = *slot {
                    if owner == self.lease_id {
                        owned[n_owned] = jid;
                        n_owned += 1;
                        *slot = None;
                    }
                }
            }
        }
        for &jid in &owned[..n_owned] {
            revert_jail_sched(self.dev, jid);
        }
    }
}

/// One open of the client node. Queue ownership and doorbell grants (queue.c) are keyed by
/// its address, and are given back when its last fd closes.
pub struct Client {
    dev: Dev,
}

// SAFETY: the client has no state of its own.
unsafe impl Send for Client {}
unsafe impl Sync for Client {}

// SAFETY: amd_rs_open is the only d_open of the client node and sets a Client.
unsafe impl CdevPriv for Client {}

impl Client {
    fn as_c(&self) -> *mut sys::atrium_amd_client {
        core::ptr::from_ref(self).cast_mut().cast()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Give back any queue this client owns and revoke its doorbell mappings.
        self.dev.client_close(self.as_c());
    }
}

fn errno(r: Result<()>) -> c_int {
    match r {
        Ok(()) => 0,
        Err(e) => e.as_c_type(),
    }
}

/// An fd field from the ABI: u32 on the wire, an int to the kernel.
fn fd(v: u32) -> c_int {
    v as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_open(
    dev: *mut cdev,
    _oflags: c_int,
    _devtype: c_int,
    _td: *mut thread,
) -> c_int {
    let dev = unsafe { Dev::from_cdev(dev) };
    errno(set_cdevpriv(Box::new(Client { dev }, M_WAITOK)))
}

/// mmap of the client node: only a doorbell page of a queue this client owns, as a revocable
/// managed pager object (queue.c). Anything else is refused there.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_mmap_single(
    dev: *mut cdev,
    offset: *mut vm_ooffset_t,
    size: vm_size_t,
    object: *mut vm_object_t,
    nprot: c_int,
) -> c_int {
    let dev = unsafe { Dev::from_cdev(dev) };
    match with_cdevpriv(|c: &Client| unsafe { dev.mmap_single(c.as_c(), offset, size, object, nprot) }) {
        Ok(e) => e,
        Err(e) => e.as_c_type(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_ioctl(
    dev: *mut cdev,
    cmd: u_long,
    data: caddr_t,
    _fflag: c_int,
    _td: *mut thread,
) -> c_int {
    let dev = unsafe { Dev::from_cdev(dev) };
    // SAFETY: the kernel's argument buffer for this command.
    let mut data = unsafe { IoctlData::from_raw(cmd, data) };
    match with_cdevpriv(|c: &Client| client_ioctl(dev, c, cmd, &mut data)) {
        Ok(e) => e,
        Err(e) => e.as_c_type(),
    }
}

/// Read the argument, run `f` on it, write it back (for IOC_OUT commands the kernel then
/// copies it out). `f` returns an errno so a raw ERESTART can pass through.
fn with_arg<T: FromBytes + AsBytes>(data: &mut IoctlData<'_>, f: impl FnOnce(&mut T) -> c_int) -> c_int {
    let mut a = match data.read::<T>() {
        Ok(a) => a,
        Err(e) => return e.as_c_type(),
    };
    let e = f(&mut a);
    if e == 0 {
        if let Err(e) = data.write(&a) {
            return e.as_c_type();
        }
    }
    e
}

/// A minted unprivileged `device_fd` created via `CLIENT_OPEN` on `/dev/atrium-gpuNctl`.
pub struct ClientFile {
    dev: Dev,
    jail_id: i32,
    allow_user_queues: bool,
    allow_perf: bool,
    is_compositor: bool,
    sched_weight: AtomicU32,
}

unsafe impl Send for ClientFile {}
unsafe impl Sync for ClientFile {}

kpi::file_ops!(ClientFile, |ops| {
    ops.fo_ioctl = Some(client_file_ioctl);
});

enum Caller<'a> {
    DevNode(&'a Client),
    Minted(&'a ClientFile),
}

fn device_ioctl(dev: Dev, caller: Caller<'_>, cmd: u_long, data: &mut IoctlData<'_>) -> c_int {
    let account = match caller {
        Caller::DevNode(_) => AccountKey::Uid(dev.cur_ruid()),
        Caller::Minted(cf) => AccountKey::Jail(cf.jail_id),
    };
    let (minted, allow_uq, is_compositor, weight) = match caller {
        Caller::DevNode(_) => (false, false, false, 100u32),
        Caller::Minted(cf) => (
            true,
            cf.allow_user_queues,
            cf.is_compositor,
            cf.sched_weight.load(Ordering::Relaxed),
        ),
    };
    match cmd {
        sys::ATRIUM_RS_IOC_VM_CREATE => with_arg(data, |a: &mut sys::atrium_gpu_vm_create| {
            errno(
                vm::create_fd_with_profile(dev, account, minted, allow_uq, is_compositor, weight)
                    .map(|fd| a.out_fd = fd as u32),
            )
        }),

        sys::ATRIUM_RS_IOC_BO_ALLOC => with_arg(data, |a: &mut sys::atrium_gpu_bo_alloc| {
            errno(
                bo::create_fd_with_account(dev, account, a.size, a.flags)
                    .map(|fd| a.bo_fd = fd as u32),
            )
        }),

        sys::ATRIUM_RS_IOC_BO_IMPORT_SHARE => {
            with_arg(data, |a: &mut sys::atrium_gpu_bo_import_share| {
                if a.struct_size as usize != size_of::<sys::atrium_gpu_bo_import_share>() || a.flags != 0 {
                    return EINVAL.as_c_type();
                }
                errno(bo::import_share_fd(dev, a.share_fd).map(|fd| a.out_bo_fd = fd))
            })
        }

        sys::ATRIUM_RS_IOC_VM_BIND => with_arg(data, |a: &mut sys::atrium_gpu_vm_bind| {
            errno(vm_bind(a.vm_fd, a.bo_fd, a.va, 0).map(|va| a.va = va))
        }),

        sys::ATRIUM_RS_IOC_VM_BIND2 => with_arg(data, |a: &mut sys::atrium_gpu_vm_bind2| {
            if a.pad != 0 {
                return EINVAL.as_c_type();
            }
            errno(vm_bind(a.vm_fd, a.bo_fd, a.va, a.flags).map(|va| a.va = va))
        }),

        sys::ATRIUM_RS_IOC_VM_UNBIND => with_arg(data, |a: &mut sys::atrium_gpu_vm_unbind| {
            if a.flags != 0 || a.pad != 0 {
                return EINVAL.as_c_type();
            }
            errno(vm_unbind(a.vm_fd, a.bo_fd))
        }),

        sys::ATRIUM_RS_IOC_QUEUE_MAP => with_arg(data, |a: &mut sys::atrium_gpu_queue_map| match caller {
            Caller::DevNode(client) => errno(queue_map(dev, client, a)),
            Caller::Minted(_) => EPERM.as_c_type(),
        }),

        sys::ATRIUM_RS_IOC_BO_WRITE => with_arg(data, |a: &mut sys::atrium_gpu_bo_xfer| {
            errno(bo_xfer(dev, a, true))
        }),

        sys::ATRIUM_RS_IOC_BO_READ => with_arg(data, |a: &mut sys::atrium_gpu_bo_xfer| {
            errno(bo_xfer(dev, a, false))
        }),

        sys::ATRIUM_RS_IOC_SYNCOBJ_CREATE => {
            with_arg(data, |a: &mut sys::atrium_gpu_syncobj_create| {
                errno(syncobj::create_fd(dev).map(|fd| a.out_fd = fd as u32))
            })
        }

        sys::ATRIUM_RS_IOC_SYNCOBJ_SIGNAL => with_arg(data, |a: &mut sys::atrium_gpu_syncobj_op| {
            errno(FileRef::<SyncObj>::get(fd(a.syncobj_fd)).map(|so| so.signal(a.value)))
        }),

        sys::ATRIUM_RS_IOC_SYNCOBJ_QUERY => with_arg(data, |a: &mut sys::atrium_gpu_syncobj_op| {
            errno(FileRef::<SyncObj>::get(fd(a.syncobj_fd)).map(|so| a.value = so.value()))
        }),

        sys::ATRIUM_RS_IOC_SYNCOBJ_WAIT => with_arg(data, |a: &mut sys::atrium_gpu_syncobj_wait| {
            match FileRef::<SyncObj>::get(fd(a.syncobj_fd)) {
                Ok(so) => so.wait(a.value, a.timeout_ms),
                Err(e) => e.as_c_type(),
            }
        }),

        sys::ATRIUM_RS_IOC_GET_IRQS => with_arg(data, |a: &mut sys::atrium_gpu_irqs| {
            (a.count, a.msix_enabled) = dev.irqs();
            0
        }),

        sys::ATRIUM_RS_IOC_QUERY_CAPS => with_arg(data, |a: &mut sys::atrium_gpu_caps_query| {
            errno(query_caps(dev, a))
        }),

        sys::ATRIUM_RS_IOC_QUERY_USAGE => with_arg(data, |a: &mut sys::atrium_gpu_query_usage| {
            if a.struct_size as usize != size_of::<sys::atrium_gpu_query_usage>() {
                return EINVAL.as_c_type();
            }
            let (used, limit) = dev.state().quotas.query_usage(dev, account);
            a.out_used = used;
            a.out_limit = limit;
            0
        }),

        // Control-only ioctls never belong on client device_fds (ABI 2.3 §4.1).
        sys::ATRIUM_RS_IOC_GPU_RESET
        | sys::ATRIUM_RS_IOC_SCHED
        | sys::ATRIUM_RS_IOC_SCHED_V2
        | sys::ATRIUM_RS_IOC_SCHED_JAIL
        | sys::ATRIUM_RS_IOC_ENUM_USAGE
        | sys::ATRIUM_RS_IOC_RESP_LEASE
        | sys::ATRIUM_RS_IOC_VRAM_EVICT
        | sys::ATRIUM_RS_IOC_VRAM_EVICT_JAIL
        | sys::ATRIUM_RS_IOC_POWERGATE
        | sys::ATRIUM_RS_IOC_CLIENT_OPEN
        | sys::ATRIUM_RS_IOC_SET_QUOTA => EPERM.as_c_type(),

        // Display ioctls are /dev/atrium-display0's (atrium_gpu_amd_display.ko).
        _ => ENOTTY.as_c_type(),
    }
}

fn client_ioctl(dev: Dev, client: &Client, cmd: u_long, data: &mut IoctlData<'_>) -> c_int {
    device_ioctl(dev, Caller::DevNode(client), cmd, data)
}

unsafe extern "C" fn client_file_ioctl(
    fp: *mut file,
    com: u_long,
    data: *mut c_void,
    _cred: *mut ucred,
    _td: *mut thread,
) -> c_int {
    let cf = unsafe { &*(*fp).f_data.cast::<ClientFile>() };
    let _ = cf.allow_perf;
    let mut idata = unsafe { IoctlData::from_raw(com, data.cast()) };
    device_ioctl(cf.dev, Caller::Minted(cf), com, &mut idata)
}

fn vm_bind(vm_fd: u32, bo_fd: u32, va: u64, flags: u32) -> Result<u64> {
    let vm = FileRef::<Vm>::get(fd(vm_fd))?;
    let bo = FileRef::<BoFile>::get(fd(bo_fd))?;
    bo.bind(&vm, va, flags)
}

fn vm_unbind(vm_fd: u32, bo_fd: u32) -> Result<()> {
    let vm = FileRef::<Vm>::get(fd(vm_fd))?;
    let bo = FileRef::<BoFile>::get(fd(bo_fd))?;
    bo.unbind(&vm)
}

fn queue_map(dev: Dev, client: &Client, a: &mut sys::atrium_gpu_queue_map) -> Result<()> {
    let vm = FileRef::<Vm>::get(fd(a.vm_fd))?;
    let ring = FileRef::<BoFile>::get(fd(a.ring_fd))?;
    // The ring must be bound in THIS vm, for a GPU-VA.
    let ring_va = ring.gpu_va(&vm).ok_or(EINVAL)?;
    // Exclusive: EBUSY if another client owns the queue; EOPNOTSUPP without user queues.
    let doorbell_off = dev.queue_map(client.as_c(), vm.as_c(), ring_va, a.engine)?;
    // doorbell_off is page-aligned (one page per queue), so it IS the mmap offset of this
    // queue's own doorbell page; the doorbell word is at its start. Only this client can
    // mmap it, and only while it owns the queue.
    a.doorbell_mmap_offset = doorbell_off as u64;
    a.doorbell_size = bindings::PAGE_SIZE as u64;
    a.doorbell_word_offset = 0;
    Ok(())
}

/// BO_WRITE / BO_READ: copy between user memory and a scatter-gather System BO.
fn bo_xfer(dev: Dev, a: &sys::atrium_gpu_bo_xfer, write: bool) -> Result<()> {
    let bo = FileRef::<BoFile>::get(fd(a.bo_fd))?;
    if bo.dev().raw() != dev.raw() {
        return Err(EXDEV);
    }
    if write && bo.is_sealed() {
        return Err(EPERM);
    }
    let _eb = sx_xlock(&bo.evict_binds);
    dev.bo_xfer_user(bo.as_c(), a.offset, a.user_ptr, a.len, write)
}

/// A TLV writer over a fixed buffer: every record is bounds-checked.
struct Caps {
    buf: [u8; 512],
    off: usize,
}

impl Caps {
    /// Append a record (header + data), padded to 4 bytes.
    fn put(&mut self, id: u32, data: &[u8]) -> Result<()> {
        let size = u32::try_from(data.len()).map_err(|_| EINVAL)?;
        let end = self.off + 8 + data.len();
        let padded = (end + 3) & !3;
        let rec = self.buf.get_mut(self.off..padded).ok_or(ENOMEM)?;
        rec[0..4].copy_from_slice(&id.to_ne_bytes());
        rec[4..8].copy_from_slice(&size.to_ne_bytes());
        rec[8..8 + data.len()].copy_from_slice(data);
        rec[8 + data.len()..].fill(0);
        self.off = padded;
        Ok(())
    }

    fn put_obj<T: AsBytes>(&mut self, id: u32, v: &T) -> Result<()> {
        // SAFETY: T: AsBytes has no uninitialised bytes.
        let b = unsafe { core::slice::from_raw_parts(core::ptr::from_ref(v).cast::<u8>(), core::mem::size_of::<T>()) };
        self.put(id, b)
    }
}

/// The capability records the ABI sends. Sizes as in atrium_gpu_amd_abi.h.
#[repr(C)]
struct CapIsa {
    family: u32,
    revision: u32,
    name: [u8; 24],
}
#[repr(C)]
struct CapAddressSpace {
    va_base: u64,
    va_size: u64,
    va_align: u64,
}
#[repr(C)]
struct CapHeap {
    kind: u32,
    flags: u32,
    size: u64,
}
#[repr(C)]
struct CapQueueFamily {
    family_id: u32,
    engine: u32,
    flags: u32,
    priority_levels: u32,
}
const _: () = assert!(core::mem::size_of::<CapIsa>() == core::mem::size_of::<sys::atrium_gpu_isa_info>());
const _: () = assert!(core::mem::size_of::<CapAddressSpace>() == core::mem::size_of::<sys::atrium_gpu_cap_address_space>());
const _: () = assert!(core::mem::size_of::<CapHeap>() == core::mem::size_of::<sys::atrium_gpu_heap_info>());
const _: () = assert!(core::mem::size_of::<CapQueueFamily>() == core::mem::size_of::<sys::atrium_gpu_queue_family_info>());
// SAFETY: integer fields, sizes above show no padding.
unsafe impl AsBytes for CapIsa {}
unsafe impl AsBytes for CapAddressSpace {}
unsafe impl AsBytes for CapHeap {}
unsafe impl AsBytes for CapQueueFamily {}

fn query_caps(dev: Dev, q: &mut sys::atrium_gpu_caps_query) -> Result<()> {
    // The backend supplies the device-specific values; the front-end assembles the
    // (forward-compatible) TLV.
    let bc = dev.caps();
    let mut c = Caps { buf: [0; 512], off: 0 };

    let ver: [u32; 2] = [2, 3]; // ABI major.minor (ABI v2.3)
    c.put_obj(sys::ATRIUM_GPU_CAP_ABI_VERSION as u32, &ver)?;
    let vendor = if bc.vendor.is_null() { c"" } else { unsafe { CStr::from_ptr(bc.vendor) } };
    c.put(sys::ATRIUM_GPU_CAP_VENDOR as u32, vendor.to_bytes_with_nul())?;
    c.put_obj(sys::ATRIUM_GPU_CAP_FEATURES_V1 as u32, &bc.features)?;
    c.put_obj(
        sys::ATRIUM_GPU_CAP_ADDRESS_SPACE as u32,
        &CapAddressSpace { va_base: bc.va_base, va_size: bc.va_size, va_align: bc.va_align },
    )?;
    let heaps = [
        CapHeap { kind: sys::ATRIUM_GPU_HEAP_DEVICE as u32, flags: 0, size: bc.vram_bytes },
        CapHeap { kind: sys::ATRIUM_GPU_HEAP_SYSTEM as u32, flags: 0, size: 0 },
    ];
    c.put_obj(sys::ATRIUM_GPU_CAP_HEAPS as u32, &heaps)?;
    let si = unsafe { sys::amd_rs_is_si(dev.raw()) } != 0;
    let qfam_flags = if si {
        (sys::ATRIUM_GPU_QFAM_USER_MODE | sys::ATRIUM_GPU_QFAM_TIMESTAMPS | sys::ATRIUM_GPU_QFAM_PREEMPT_MID) as u32
    } else {
        sys::ATRIUM_GPU_QFAM_TIMESTAMPS as u32
    };
    let have_gfx = !si || unsafe { sys::amd_rs_gfx_queues(dev.raw()) } != 0;
    let fams = [
        CapQueueFamily {
            family_id: sys::ATRIUM_GPU_QUEUE_FAMILY_COMPUTE as u32,
            engine: sys::ATRIUM_GPU_ENGINE_COMPUTE as u32,
            flags: qfam_flags,
            priority_levels: sys::ATRIUM_GPU_PRIORITY_LEVELS as u32,
        },
        CapQueueFamily {
            family_id: sys::ATRIUM_GPU_QUEUE_FAMILY_GFX as u32,
            engine: sys::ATRIUM_GPU_ENGINE_GFX as u32,
            flags: sys::ATRIUM_GPU_QFAM_TIMESTAMPS as u32,
            priority_levels: 1,
        },
    ];
    let n_fams = if have_gfx { 2 } else { 1 };
    let fams_bytes = unsafe {
        core::slice::from_raw_parts(
            fams.as_ptr().cast::<u8>(),
            n_fams * core::mem::size_of::<CapQueueFamily>(),
        )
    };
    c.put(sys::ATRIUM_GPU_CAP_QUEUE_FAMILIES as u32, fams_bytes)?;
    c.put_obj(sys::ATRIUM_GPU_CAP_BIND_FEATURES as u32, &bc.bind_features)?;
    let mut isa = CapIsa { family: bc.isa_family, revision: bc.isa_revision, name: [0; 24] };
    if !bc.isa_name.is_null() {
        // strlcpy: at most 23 bytes and a NUL.
        let n = unsafe { CStr::from_ptr(bc.isa_name) }.to_bytes();
        let k = n.len().min(isa.name.len() - 1);
        isa.name[..k].copy_from_slice(&n[..k]);
    }
    c.put_obj(sys::ATRIUM_GPU_CAP_ISA as u32, &isa)?;

    if q.caps_size < c.off as u64 {
        q.caps_size = c.off as u64; // tell user space the size it needs
        return Err(ENOMEM);
    }
    UserSlice::new(q.caps_ptr, c.off).copy_out(&c.buf[..c.off])?;
    q.caps_size = c.off as u64;
    Ok(())
}

fn sched_v2(dev: Dev, a: &sys::atrium_gpu_sched_ctl) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_sched_ctl>() || a._pad != 0 {
        return Err(EINVAL);
    }
    match a.op as u32 {
        op if op == sys::ATRIUM_GPU_SCHED_SET_WEIGHT as u32 => {
            let weight = validate_weight(a.value).map_err(ErrCode::from)?;
            if let Ok(q) = FileRef::<Queue>::get(a.target_fd) {
                if q.dev().raw() != dev.raw() {
                    return Err(EXDEV);
                }
                q.set_sched(None, Some(weight))
            } else if let Ok(vm) = FileRef::<Vm>::get(a.target_fd) {
                if vm.dev().raw() != dev.raw() {
                    return Err(EXDEV);
                }
                vm.sched_weight.store(weight, Ordering::Relaxed);
                Ok(())
            } else if let Ok(cf) = FileRef::<ClientFile>::get(a.target_fd) {
                if cf.dev.raw() != dev.raw() {
                    return Err(EXDEV);
                }
                cf.sched_weight.store(weight, Ordering::Relaxed);
                Ok(())
            } else {
                Err(EINVAL)
            }
        }
        op if op == sys::ATRIUM_GPU_SCHED_SET_PRIORITY as u32 => {
            let tier = validate_control_priority(a.value).map_err(ErrCode::from)?;
            let q = FileRef::<Queue>::get(a.target_fd)?;
            if q.dev().raw() != dev.raw() {
                return Err(EXDEV);
            }
            q.set_sched(Some(tier), None)
        }
        op if op == sys::ATRIUM_GPU_SCHED_DEADLINE_WINDOW as u32 => {
            if a.target_fd != -1 {
                return Err(EINVAL);
            }
            if unsafe { sys::amd_rs_is_si(dev.raw()) } != 0 {
                dev.uq_set_deadline_window(a.value)
            } else {
                let mut s = sys::atrium_gpu_sched {
                    op: 3,
                    arg: a.value.min(u32::MAX as u64) as u32,
                    ops: 0,
                    bytes: 0,
                    level: 0,
                    energy_uj: 0,
                    runs: 0,
                    busy_us: 0,
                    count: 0,
                    deadline_ns: 0,
                };
                dev.sched(&mut s)
            }
        }
        op if op == sys::ATRIUM_GPU_SCHED_WATCHDOG as u32 => {
            let q = FileRef::<Queue>::get(a.target_fd)?;
            if q.dev().raw() != dev.raw() {
                return Err(EXDEV);
            }
            q.set_watchdog(a.value)
        }
        op if op == sys::ATRIUM_GPU_SCHED_RESET_BUDGET as u32 => {
            if a.target_fd != -1 {
                return Err(EINVAL);
            }
            let (count, window_s) = validate_reset_budget(a.value).map_err(ErrCode::from)?;
            if unsafe { sys::amd_rs_is_si(dev.raw()) } != 0 {
                dev.set_reset_budget(count, window_s)
            } else {
                Ok(())
            }
        }
        _ => Err(EINVAL),
    }
}

fn resp_lease_ioctl(dev: Dev, bp: &BrokerPriv, a: &sys::atrium_gpu_resp_lease) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_resp_lease>() || a._pad != 0 {
        return Err(EINVAL);
    }
    match validate_resp_lease(a.flags, a.ttl_ms).map_err(ErrCode::from)? {
        Some(ttl_ms) => dev.power_lease_acquire(bp.lease_id, ttl_ms),
        None => {
            dev.power_lease_release(bp.lease_id);
            Ok(())
        }
    }
}

fn vram_evict_ioctl(dev: Dev, a: &mut sys::atrium_gpu_vram_evict) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_vram_evict>() {
        return Err(EINVAL);
    }
    let _tier = validate_vram_evict_priority(a.max_priority).map_err(ErrCode::from)?;
    let (freed, bos, suspended) = crate::bo::evict_low_vram(dev, a.max_priority, a.target_bytes)?;
    a.out_freed_bytes = freed;
    a.out_evicted_bos = bos;
    a.out_suspended_queues = suspended;
    Ok(())
}

fn vram_evict_jail_ioctl(dev: Dev, a: &mut sys::atrium_gpu_vram_evict_jail) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_vram_evict_jail>()
        || a._pad2 != 0
        || a.target_jail < -1
    {
        return Err(EINVAL);
    }
    if a.target_jail >= 0 && dev.is_compositor_jail(a.target_jail) {
        return Err(EPERM);
    }
    let _tier = validate_vram_evict_priority(a.max_priority).map_err(ErrCode::from)?;
    let (freed, bos, suspended) =
        crate::bo::evict_low_vram_for_jail(dev, a.max_priority, a.target_bytes, a.target_jail)?;
    a.out_freed_bytes = freed;
    a.out_evicted_bos = bos;
    a.out_suspended_queues = suspended;
    Ok(())
}

fn sched_jail_ioctl(dev: Dev, bp: &BrokerPriv, a: &sys::atrium_gpu_sched_jail) -> Result<()> {
    let allowed_flags = (sys::ATRIUM_GPU_SCHED_JAIL_RELEASE
        | sys::ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED) as u32;
    if a.struct_size as usize != size_of::<sys::atrium_gpu_sched_jail>()
        || (a.flags & !allowed_flags) != 0
        || a.jail_id <= 0
    {
        return Err(EINVAL);
    }
    // The compositor jail's CRITICAL queues are never demoted or suspended.
    if dev.is_compositor_jail(a.jail_id) {
        return Err(EPERM);
    }
    let now_ns = Dev::monotonic_ns();
    let baseline = mes_params_for(PriorityTier::Normal, 100);
    let release = (a.flags & sys::ATRIUM_GPU_SCHED_JAIL_RELEASE as u32) != 0;
    if release {
        if a.ttl_ms != 0 {
            return Err(EINVAL);
        }
        {
            let mut leases = sx_xlock(&dev.state().sched_leases);
            for slot in leases.iter_mut() {
                if slot.is_some_and(|(jid, _, _)| jid == a.jail_id) {
                    *slot = None;
                }
            }
        }
        let baseline = mes_params_for(PriorityTier::Normal, 100);
        return dev.uq_set_jail_sched(
            a.jail_id,
            PriorityTier::Normal.as_u32(),
            baseline.mes_prio,
            baseline.proc_quantum_100ns,
            baseline.gang_quantum_100ns,
            100,
            false,
        );
    }
    if a.priority == sys::ATRIUM_GPU_PRIORITY_CRITICAL as u32 {
        return Err(EPERM);
    }
    let tier = PriorityTier::from_u32(a.priority).ok_or(EINVAL)?;
    if a.ttl_ms < sys::ATRIUM_GPU_RESP_LEASE_MIN_MS as u32
        || a.ttl_ms > sys::ATRIUM_GPU_RESP_LEASE_MAX_MS as u32
    {
        return Err(EINVAL);
    }
    let weight = if a.weight == 0 {
        100
    } else {
        validate_weight(a.weight as u64).map_err(ErrCode::from)?
    };
    let suspend_occluded = (a.flags & sys::ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED as u32) != 0;
    let expires_ns = now_ns.saturating_add(a.ttl_ms as u64 * 1_000_000);
    let mut expired_jails = [0i32; crate::defer::MAX_SCHED_JAIL_LEASES];
    let mut n_expired = 0usize;
    {
        let mut leases = sx_xlock(&dev.state().sched_leases);
        let mut found = false;
        let mut free_idx: Option<usize> = None;
        for (idx, slot) in leases.iter_mut().enumerate() {
            if let Some((jid, _owner, exp)) = *slot {
                if jid == a.jail_id {
                    *slot = Some((a.jail_id, bp.lease_id, expires_ns));
                    found = true;
                } else if now_ns >= exp {
                    expired_jails[n_expired] = jid;
                    n_expired += 1;
                    *slot = None;
                    if free_idx.is_none() {
                        free_idx = Some(idx);
                    }
                }
            } else if free_idx.is_none() {
                free_idx = Some(idx);
            }
        }
        if !found {
            let idx = free_idx.ok_or(ENOSPC)?;
            leases[idx] = Some((a.jail_id, bp.lease_id, expires_ns));
        }
    }
    for &jid in &expired_jails[..n_expired] {
        revert_jail_sched(dev, jid);
    }
    // Arm the watchdog task so expired leases auto-revert even if userspace is SIGSTOPped.
    dev.watchdog_arm();
    let params = mes_params_for(tier, weight);
    dev.uq_set_jail_sched(
        a.jail_id,
        tier.as_u32(),
        params.mes_prio,
        params.proc_quantum_100ns,
        params.gang_quantum_100ns,
        weight,
        suspend_occluded,
    )
}

fn enum_usage_ioctl(dev: Dev, a: &mut sys::atrium_gpu_enum_usage) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_enum_usage>()
        || a.flags != 0
        || a.capacity > sys::ATRIUM_GPU_ENUM_USAGE_MAX as u32
    {
        return Err(EINVAL);
    }
    if a.capacity == 0 {
        a.out_count = 0;
        return Ok(());
    }
    // Copy out in 16-entry (896 B) batches so stack usage stays well below 1 KiB.
    const BATCH: usize = 16;
    let zero_entry = sys::atrium_gpu_usage_entry {
        jail_id: 0,
        owner_uid: 0,
        vram_bytes: 0,
        system_bytes: 0,
        pinned_bytes: 0,
        reclaimable_bytes: 0,
        active_queues: 0,
        _pad: 0,
        ban_until_monotonic_ns: 0,
    };
    let mut batch = [zero_entry; BATCH];
    let entry_sz = size_of::<sys::atrium_gpu_usage_entry>();
    let cap = a.capacity as usize;
    let mut written = 0usize;
    while written < cap {
        let want = (cap - written).min(BATCH);
        let got = dev.state().quotas.enum_usage_chunk(dev, written, &mut batch[..want]);
        if got == 0 {
            break;
        }
        let nbytes = got * entry_sz;
        let dst_off = (written * entry_sz) as u64;
        let dst_ptr = a.entries_ptr.checked_add(dst_off).ok_or(EINVAL)?;
        // SAFETY: `atrium_gpu_usage_entry` is `AsBytes` (56 bytes, zero implicit padding).
        let bytes = unsafe { core::slice::from_raw_parts(batch.as_ptr().cast::<u8>(), nbytes) };
        UserSlice::new(dst_ptr, nbytes).copy_out(bytes)?;
        written += got;
        if got < want {
            break;
        }
    }
    a.out_count = written as u32;
    Ok(())
}

fn broker_sched_dispatch(
    dev: Dev,
    bp: &BrokerPriv,
    cmd: u_long,
    data: &mut IoctlData<'_>,
) -> Option<c_int> {
    match cmd {
        sys::ATRIUM_RS_IOC_SCHED => Some(with_arg(data, |a: &mut sys::atrium_gpu_sched| {
            if unsafe { sys::amd_rs_is_si(dev.raw()) } != 0 && a.op == 3 {
                errno(dev.uq_set_deadline_window(a.arg as u64))
            } else {
                errno(dev.sched(a))
            }
        })),
        sys::ATRIUM_RS_IOC_SCHED_V2 => Some(with_arg(data, |a: &mut sys::atrium_gpu_sched_ctl| {
            errno(sched_v2(dev, a))
        })),
        sys::ATRIUM_RS_IOC_RESP_LEASE => Some(with_arg(data, |a: &mut sys::atrium_gpu_resp_lease| {
            errno(resp_lease_ioctl(dev, bp, a))
        })),
        sys::ATRIUM_RS_IOC_VRAM_EVICT => Some(with_arg(data, |a: &mut sys::atrium_gpu_vram_evict| {
            errno(vram_evict_ioctl(dev, a))
        })),
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_ctl_open(
    dev: *mut cdev,
    oflags: c_int,
    _devtype: c_int,
    _td: *mut thread,
) -> c_int {
    let dev = unsafe { Dev::from_cdev(dev) };
    if dev.broker_lease_set() {
        if let Err(e) = dev.broker_lease_check() {
            return e.as_c_type();
        }
    }
    let lease_id = NEXT_LEASE_ID.fetch_add(1, Ordering::Relaxed);
    let opener_ruid = dev.cur_ruid();
    let opened_rw = oflags & bindings::FWRITE as c_int != 0;
    errno(set_cdevpriv(BrokerPriv::new_boxed(dev, lease_id, opener_ruid, opened_rw)))
}

/// May the caller mint a client through this control fd? With `PRIV_DRIVER`,
/// yes. Otherwise only the uid that opened the node for writing (its owner
/// by devfs's check): a ctl fd passed to another uid carries nothing.
fn may_mint(dev: Dev, bp: &BrokerPriv, priv_err: c_int) -> bool {
    priv_err == 0 || (bp.opened_rw && bp.opener_ruid == dev.cur_ruid())
}

/// The control node: reset, scheduler and power gating affect every client, so they are
/// here, gated by kernel-enforced `broker_lease` (or host `PRIV_DRIVER` when unleased).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn amd_rs_ctl_ioctl(
    dev: *mut cdev,
    cmd: u_long,
    data: caddr_t,
    _fflag: c_int,
    _td: *mut thread,
) -> c_int {
    let dev = unsafe { Dev::from_cdev(dev) };
    // Per-ioctl broker_lease check: when broker_lease is set, ONLY the leased
    // (jail_name, cr_uid, cr_ruid) passes — an open control_fd passed to any
    // other jail or uid carries zero authority (docs/spec/gpu-brokerd.md §2.3, §4.1).
    let leased = dev.broker_lease_set();
    let lease_res = dev.broker_lease_check();
    // SAFETY: plain call on curthread.
    let priv_err = unsafe { sys::amd_rs_priv_driver() };
    // SAFETY: the kernel's argument buffer for this command.
    let mut data = unsafe { IoctlData::from_raw(cmd, data) };
    match with_cdevpriv(|bp: &BrokerPriv| {
        if let Err(lease_err) = lease_res {
            if leased {
                return lease_err.as_c_type();
            }
            // Unleased bring-up fallback: devfs-owner minting for CLIENT_OPEN/QUERY_CAPS.
            if cmd == sys::ATRIUM_RS_IOC_CLIENT_OPEN || cmd == sys::ATRIUM_RS_IOC_QUERY_CAPS {
                if !may_mint(dev, bp, priv_err) {
                    return lease_err.as_c_type();
                }
            } else {
                return lease_err.as_c_type();
            }
        }
        match broker_sched_dispatch(dev, bp, cmd, &mut data) {
        Some(rc) => rc,
        None => match cmd {
            // Recover a wedged engine: the reset's prepare hook stops every queue, which fails
            // the completions they owed (waiters get EIO, not a timeout); GPUVM page tables
            // survive, so open VMs and BOs stay valid.
            sys::ATRIUM_RS_IOC_GPU_RESET => errno(dev.gpu_reset()),
            sys::ATRIUM_RS_IOC_QUERY_CAPS => with_arg(&mut data, |a: &mut sys::atrium_gpu_caps_query| {
                errno(query_caps(dev, a))
            }),
            sys::ATRIUM_RS_IOC_POWERGATE => {
                with_arg(&mut data, |a: &mut sys::atrium_gpu_powergate| errno(dev.powergate(a)))
            }
            sys::ATRIUM_RS_IOC_CLIENT_OPEN => {
                with_arg(&mut data, |a: &mut sys::atrium_gpu_client_open| {
                    errno(client_open(dev, a))
                })
            }
            sys::ATRIUM_RS_IOC_SET_QUOTA => {
                with_arg(&mut data, |a: &mut sys::atrium_gpu_set_quota| {
                    errno(set_quota(dev, a))
                })
            }
            sys::ATRIUM_RS_IOC_QUERY_USAGE => {
                with_arg(&mut data, |a: &mut sys::atrium_gpu_query_usage| {
                    if a.struct_size as usize != size_of::<sys::atrium_gpu_query_usage>() {
                        return EINVAL.as_c_type();
                    }
                    let (used, limit) = dev.state().quotas.query_usage(dev, AccountKey::Jail(a.jail_id));
                    a.out_used = used;
                    a.out_limit = limit;
                    0
                })
            }
            sys::ATRIUM_RS_IOC_SCHED_JAIL => {
                with_arg(&mut data, |a: &mut sys::atrium_gpu_sched_jail| {
                    errno(sched_jail_ioctl(dev, bp, a))
                })
            }
            sys::ATRIUM_RS_IOC_ENUM_USAGE => {
                with_arg(&mut data, |a: &mut sys::atrium_gpu_enum_usage| {
                    errno(enum_usage_ioctl(dev, a))
                })
            }
            sys::ATRIUM_RS_IOC_VRAM_EVICT_JAIL => {
                with_arg(&mut data, |a: &mut sys::atrium_gpu_vram_evict_jail| {
                    errno(vram_evict_jail_ioctl(dev, a))
                })
            }
            _ => ENOTTY.as_c_type(),
        },
        }
    }) {
        Ok(e) => e,
        Err(e) => e.as_c_type(),
    }
}

fn client_open(dev: Dev, a: &mut sys::atrium_gpu_client_open) -> Result<()> {
    let allow_mask = (sys::ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES
        | sys::ATRIUM_GPU_CLIENT_ALLOW_PERF
        | sys::ATRIUM_GPU_CLIENT_OWNER_UID
        | sys::ATRIUM_GPU_CLIENT_COMPOSITOR) as u32;
    let has_owner_uid = a.flags & (sys::ATRIUM_GPU_CLIENT_OWNER_UID as u32) != 0;
    let is_compositor = a.flags & (sys::ATRIUM_GPU_CLIENT_COMPOSITOR as u32) != 0;
    if a.struct_size as usize != size_of::<sys::atrium_gpu_client_open>()
        || a.flags & !allow_mask != 0
        || a.jail_id < 0
        || (!has_owner_uid && a.owner_uid != 0)
    {
        return Err(EINVAL);
    }
    if is_compositor {
        if !has_owner_uid {
            return Err(EINVAL);
        }
        // Kernel verifies target jail is alive and matches compositor_lease.
        dev.compositor_lease_check_target(a.jail_id, a.owner_uid)?;
    }
    let jail_id = if a.jail_id == 0 { dev.cur_jail_id() } else { a.jail_id };
    if has_owner_uid {
        dev.state().quotas.set_jail_owner_uid(jail_id, a.owner_uid);
    }
    if a.quota.vram_bytes != 0
        || a.quota.system_bytes != 0
        || a.quota.max_queues != 0
        || a.quota.max_inflight != 0
    {
        dev.state().quotas.set_jail_quota(jail_id, &a.quota);
    }
    let weight = if a.sched_weight == 0 { 100 } else { a.sched_weight.min(10_000) };
    let cf = Box::new(
        ClientFile {
            dev,
            jail_id,
            allow_user_queues: a.flags & (sys::ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES as u32) != 0,
            allow_perf: a.flags & (sys::ATRIUM_GPU_CLIENT_ALLOW_PERF as u32) != 0,
            is_compositor,
            sched_weight: AtomicU32::new(weight),
        },
        M_WAITOK,
    );
    a.out_device_fd = kfile::install(cf, (bindings::FREAD | bindings::FWRITE) as c_int)?;
    Ok(())
}

fn set_quota(dev: Dev, a: &sys::atrium_gpu_set_quota) -> Result<()> {
    if a.struct_size as usize != size_of::<sys::atrium_gpu_set_quota>() || a.jail_id < 0 {
        return Err(EINVAL);
    }
    dev.state().quotas.set_jail_quota(a.jail_id, &a.quota);
    Ok(())
}
