/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fe/ioctl.rs — the RDNA2 client node's d_open and d_ioctl: the device-wide
 * calls (make a VM, BO or syncobj; bind; copy; caps). Queue calls are on VM
 * and queue fds (fe/queue.rs). What the node does not serve answers
 * EOPNOTSUPP if the ABI has it, ENOTTY otherwise; the control node's calls
 * (reset, scheduling, quotas, minted clients) are refused with EPERM, as on
 * RDNA4's client node. The control node (/dev/atrium-gpuNctl, root 0600,
 * PRIV_DRIVER on every call) mints a client: a device fd a broker hands to a
 * jailed executor, which then needs no device node of its own. A minted fd
 * answers exactly what the client node does.
 */

use super::account::{self, Account, Cost};
use super::syncobj::{self, SyncObj};
use super::vm::{self, BoFile, Vm};
use super::{Dev, ObjCount, sys};
use core::ffi::{c_int, c_void, CStr};
use core::mem::size_of;
use kpi::bindings::{self, caddr_t, cdev, file, thread, u_long, ucred};
use kpi::boxed::Box;
use kpi::file::{self as kfile, FileRef};
use kpi::kobj::AsCType;
use kpi::prelude::*;
use kpi::sync::arc::Arc;
use kpi::sync::sx::sx_xlock;
use kpi::usercopy::{AsBytes, FromBytes, IoctlData, UserSlice};

/// The ioctl argument structs: plain integers with no padding, so any bytes are a valid
/// value and a copy back out leaks nothing. The sizes are the ABI's, checked at build time.
macro_rules! abi_structs {
    ($($t:ident = $size:expr;)*) => {
        $(
            const _: () = assert!(core::mem::size_of::<sys::$t>() == $size);
            // SAFETY: integer fields only, and the size assert above shows no padding.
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
    atrium_gpu_caps_query = 16;
    atrium_gpu_copy_op = 32;
    atrium_gpu_queue_create = 24;
    atrium_gpu_queue_submit = 64;
    atrium_gpu_syncobj_point = 16;
    atrium_gpu_client_open = 64;
    atrium_gpu_bo_import_share = 16;
}

/// Read the argument, run `f` on it, write it back (for IOC_OUT commands the kernel then
/// copies it out). `f` returns an errno so a raw ERESTART can pass through.
pub(crate) fn with_arg<T: FromBytes + AsBytes>(data: &mut IoctlData<'_>, f: impl FnOnce(&mut T) -> c_int) -> c_int {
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

fn errno(r: Result<()>) -> c_int {
    match r {
        Ok(()) => 0,
        Err(e) => e.as_c_type(),
    }
}

/// An fd field from the ABI: u32 on the wire, an int to the kernel (a huge value is just a
/// descriptor that is not open).
fn fd(v: u32) -> c_int {
    v as c_int
}

fn new_fd(r: Result<c_int>, out: &mut u32) -> c_int {
    match r {
        Ok(f) => {
            *out = f as u32;
            0
        }
        Err(e) => e.as_c_type(),
    }
}

/// # Safety
/// Called by the kernel only (the cdevsw's d_open).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rdna2_rs_open(_dev: *mut cdev, _oflags: c_int, _devtype: c_int, _td: *mut thread) -> c_int {
    // Nothing per open: every object is an fd of its own.
    0
}

/// # Safety
/// Called by the kernel only (the cdevsw's d_ioctl), with the argument copied in.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rdna2_rs_ioctl(
    cdev: *mut cdev,
    cmd: u_long,
    data: caddr_t,
    _fflag: c_int,
    _td: *mut thread,
) -> c_int {
    // SAFETY: a cdev this module made (si_drv1 is the softc).
    let dev = Dev(unsafe { sys::rdna2_fe_cdev_softc(cdev) });
    // SAFETY: the kernel's argument buffer for this command.
    let mut d = unsafe { IoctlData::from_raw(cmd, data) };
    device_ioctl(dev, None, cmd, &mut d)
}

/// A minted client: the device, for whoever holds the fd, with what it may
/// hold at once (`acct`). It counts as an open object, so the module will not
/// detach under it.
pub struct ClientFile {
    dev: Dev,
    acct: Arc<Account>,
    _count: ObjCount,
}

// SAFETY: `dev` is the softc pointer, reached only through rdna2_fe.c; nothing else.
unsafe impl Send for ClientFile {}
unsafe impl Sync for ClientFile {}

impl Drop for ClientFile {
    fn drop(&mut self) {
        self.acct.mints.fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
    }
}

kpi::file_ops!(ClientFile, |ops| {
    ops.fo_ioctl = Some(client_file_ioctl);
});

/// # Safety
/// Called by the kernel only, with a held minted client file and the argument copied in.
unsafe extern "C" fn client_file_ioctl(
    fp: *mut file,
    com: u_long,
    data: *mut c_void,
    _cred: *mut ucred,
    _td: *mut thread,
) -> c_int {
    // SAFETY: f_data of a file this module installed as a ClientFile, alive while held.
    let cf = unsafe { &*(*fp).f_data.cast::<ClientFile>() };
    // SAFETY: the kernel's argument buffer for this command.
    let mut d = unsafe { IoctlData::from_raw(com, data.cast()) };
    device_ioctl(cf.dev, Some(&cf.acct), com, &mut d)
}

/// # Safety
/// Called by the kernel only (the control node's d_ioctl), with the argument copied in.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rdna2_rs_ctl_ioctl(
    cdev: *mut cdev,
    cmd: u_long,
    data: caddr_t,
    _fflag: c_int,
    _td: *mut thread,
) -> c_int {
    // An open fd can be passed on: every call checks the caller, so a ctl fd handed
    // to another process carries nothing (ABI §4.1). Minting a client is the
    // broker's, the node's owner: the uid that opened this fd for writing (devfs
    // checked it against the node's owner and mode then) may CLIENT_OPEN. Every
    // other control call needs PRIV_DRIVER, except QUERY_CAPS: read-only, so
    // the owner reads the feature bits before it asks for a descriptor.
    // SAFETY: plain calls on curthread.
    let e = unsafe { sys::rdna2_fe_priv_driver() };
    let owners = cmd == sys::RDNA2_RS_IOC_CLIENT_OPEN || cmd == sys::RDNA2_RS_IOC_QUERY_CAPS;
    if e != 0 && !(owners && unsafe { sys::rdna2_fe_caller_opened_rw() } != 0) {
        return e;
    }
    // SAFETY: a cdev this module made (si_drv1 is the softc).
    let dev = Dev(unsafe { sys::rdna2_fe_cdev_softc(cdev) });
    // SAFETY: the kernel's argument buffer for this command.
    let mut d = unsafe { IoctlData::from_raw(cmd, data) };
    match cmd {
        sys::RDNA2_RS_IOC_CLIENT_OPEN => with_arg(&mut d, |a: &mut sys::atrium_gpu_client_open| {
            errno(client_open(dev, a))
        }),
        sys::RDNA2_RS_IOC_QUERY_CAPS => with_arg(&mut d, |a: &mut sys::atrium_gpu_caps_query| errno(query_caps(dev, a))),
        // In the ABI, not served by this module yet.
        sys::RDNA2_RS_IOC_GPU_RESET
        | sys::RDNA2_RS_IOC_SCHED
        | sys::RDNA2_RS_IOC_SCHED_V2
        | sys::RDNA2_RS_IOC_POWERGATE
        | sys::RDNA2_RS_IOC_SET_QUOTA
        | sys::RDNA2_RS_IOC_QUERY_USAGE
        | sys::RDNA2_RS_IOC_RESP_LEASE
        | sys::RDNA2_RS_IOC_VRAM_EVICT => EOPNOTSUPP.as_c_type(),
        _ => ENOTTY.as_c_type(),
    }
}

/// CLIENT_OPEN: a new minted device fd on its app's account (fe/account.rs):
/// every mint for one `jail_id` shares it. The first mint's quota sets the
/// limits (defaults where a field is 0); a later one may only lower a field.
/// `owner_uid` (with CLIENT_OWNER_UID) is the uid the app runs as (its
/// own, one per app and person: portcullis, checked by jaild): a reset the app
/// causes, or the fourth time in a minute its hung queues are killed, bans its jail and that
/// uid for a minute (rdna2_recover.c). A banned jail or uid, or a pause after
/// too many such resets, gets EBUSY.
/// Scheduler weights, VA and in-flight caps are not kept here yet, so a
/// request for them is refused rather than ignored.
fn client_open(dev: Dev, a: &mut sys::atrium_gpu_client_open) -> Result<()> {
    let has_uid = a.flags & sys::ATRIUM_GPU_CLIENT_OWNER_UID as u32 != 0;
    if a.struct_size as usize != size_of::<sys::atrium_gpu_client_open>()
        || a.jail_id < 0
        || (!has_uid && a.owner_uid != 0)
        || (has_uid && a.owner_uid == account::NO_UID)
    {
        return Err(EINVAL);
    }
    let allow = (sys::ATRIUM_GPU_CLIENT_ALLOW_USER_QUEUES
        | sys::ATRIUM_GPU_CLIENT_ALLOW_PERF
        | sys::ATRIUM_GPU_CLIENT_OWNER_UID) as u32;
    if a.flags & !allow != 0 {
        return Err(EINVAL);
    }
    let q = &a.quota;
    // No user-mode queues or perf counters here; the default weight (0 or 100) only.
    let others = a.flags & !(sys::ATRIUM_GPU_CLIENT_OWNER_UID as u32);
    if others != 0 || q.va_bytes != 0 || q.max_inflight != 0 || (a.sched_weight != 0 && a.sched_weight != 100) {
        return Err(EOPNOTSUPP);
    }
    // Device memory is system memory on this APU: the two byte caps are one pool.
    let bytes = q.vram_bytes.checked_add(q.system_bytes).ok_or(EINVAL)?;
    let asked = Cost { bytes, queues: q.max_queues as u64, vms: q.max_vms as u64, objs: q.max_syncobjs as u64 };
    let or = |v: u64, def: u64| if v == 0 { def } else { v };
    let max = Cost {
        bytes: or(asked.bytes, account::DEF_BYTES),
        queues: or(asked.queues, account::DEF_QUEUES),
        vms: or(asked.vms, account::DEF_VMS),
        objs: or(asked.objs, account::DEF_OBJS),
    };
    if max.queues > account::MAX_QUEUES || max.vms > account::MAX_VMS || max.objs > account::MAX_OBJS {
        return Err(EINVAL);
    }
    let uid = if has_uid { a.owner_uid } else { account::NO_UID };
    // SAFETY: plain call; reads the ban list under its lock.
    if unsafe { sys::rdna2_fe_banned(dev.raw(), a.jail_id, uid, true) } {
        return Err(EBUSY); // it owed a GPU reset in the last minute, or minting waits
    }
    let acct = account_for(dev, a.jail_id, uid, max, asked)?;
    let cf = Box::new(ClientFile { dev, acct, _count: ObjCount::new(dev, sys::RDNA2_FE_CLIENT as u32) }, M_WAITOK);
    a.out_device_fd = kfile::install(cf, (bindings::FREAD | bindings::FWRITE) as c_int)?;
    Ok(())
}

/// The account for a mint, with its mint counted: the jail's shared one
/// (made on its first mint), or a fresh one for jail_id 0. Idle entries
/// (no mint open, nothing charged) are freed first, so a jail id the
/// kernel hands out again starts clean; bans are kept apart (rdna2_recover.c)
/// and outlive the entry. A jail's mints must name one uid (EPERM). ENOSPC
/// past MAX_ACCOUNTS apps, or MAX_PER_UID for one person.
fn account_for(dev: Dev, jail_id: i32, uid: u32, max: Cost, asked: Cost) -> Result<Arc<Account>> {
    use core::sync::atomic::Ordering;
    if jail_id == 0 {
        let a = Arc::new(Account::new(max, 0, uid), M_WAITOK);
        a.mints.fetch_add(1, Ordering::AcqRel);
        return Ok(a);
    }
    let mut t = sx_xlock(&dev.fe().accounts);
    for e in t.iter_mut() {
        if e.as_ref().is_some_and(|(_, a)| a.idle()) {
            *e = None;
        }
    }
    if let Some((_, a)) = t.iter().flatten().find(|(j, _)| *j == jail_id) {
        if a.uid != uid {
            return Err(EPERM);
        }
        a.lower(asked);
        a.mints.fetch_add(1, Ordering::AcqRel);
        return Ok(a.clone());
    }
    if uid != account::NO_UID && t.iter().flatten().filter(|(_, a)| a.uid == uid).count() >= account::MAX_PER_UID {
        return Err(ENOSPC);
    }
    let slot = t.iter().position(|e| e.is_none()).ok_or(ENOSPC)?;
    let a = Arc::new(Account::new(max, jail_id, uid), M_WAITOK);
    a.mints.fetch_add(1, Ordering::AcqRel);
    t[slot] = Some((jail_id, a.clone()));
    Ok(a)
}

/// The client node's calls, for the node itself and for a minted client fd.
fn device_ioctl(dev: Dev, acct: Option<&Arc<Account>>, cmd: u_long, d: &mut IoctlData<'_>) -> c_int {
    match cmd {
        sys::RDNA2_RS_IOC_VM_CREATE => with_arg(d, |a: &mut sys::atrium_gpu_vm_create| {
            if a.pad != 0 {
                return EINVAL.as_c_type();
            }
            new_fd(vm::create_fd(dev, acct), &mut a.out_fd)
        }),
        sys::RDNA2_RS_IOC_BO_ALLOC => with_arg(d, |a: &mut sys::atrium_gpu_bo_alloc| {
            new_fd(vm::bo_create_fd(dev, acct, a.size, a.flags), &mut a.bo_fd)
        }),
        sys::RDNA2_RS_IOC_BO_IMPORT_SHARE => with_arg(d, |a: &mut sys::atrium_gpu_bo_import_share| {
            if a.struct_size as usize != core::mem::size_of::<sys::atrium_gpu_bo_import_share>() || a.flags != 0 {
                return EINVAL.as_c_type();
            }
            let mut out = 0u32;
            let r = new_fd(vm::import_share_fd(dev, acct, a.share_fd), &mut out);
            a.out_bo_fd = out as i32;
            r
        }),
        sys::RDNA2_RS_IOC_VM_BIND => with_arg(d, |a: &mut sys::atrium_gpu_vm_bind| {
            errno(bind(dev, a.vm_fd, a.bo_fd, a.va, 0).map(|va| a.va = va))
        }),
        sys::RDNA2_RS_IOC_VM_BIND2 => with_arg(d, |a: &mut sys::atrium_gpu_vm_bind2| {
            if a.pad != 0 {
                return EINVAL.as_c_type();
            }
            errno(bind(dev, a.vm_fd, a.bo_fd, a.va, a.flags).map(|va| a.va = va))
        }),
        sys::RDNA2_RS_IOC_VM_UNBIND => with_arg(d, |a: &mut sys::atrium_gpu_vm_unbind| {
            if a.flags != 0 || a.pad != 0 {
                return EINVAL.as_c_type();
            }
            errno(unbind(a.vm_fd, a.bo_fd))
        }),
        sys::RDNA2_RS_IOC_BO_WRITE => with_arg(d, |a: &mut sys::atrium_gpu_bo_xfer| errno(xfer(dev, a, true))),
        sys::RDNA2_RS_IOC_BO_READ => with_arg(d, |a: &mut sys::atrium_gpu_bo_xfer| errno(xfer(dev, a, false))),
        sys::RDNA2_RS_IOC_SYNCOBJ_CREATE => with_arg(d, |a: &mut sys::atrium_gpu_syncobj_create| {
            new_fd(syncobj::create_fd(dev, acct), &mut a.out_fd)
        }),
        sys::RDNA2_RS_IOC_SYNCOBJ_SIGNAL => with_arg(d, |a: &mut sys::atrium_gpu_syncobj_op| {
            errno(syncobj_get(dev, a.syncobj_fd).map(|so| so.signal(a.value)))
        }),
        sys::RDNA2_RS_IOC_SYNCOBJ_QUERY => with_arg(d, |a: &mut sys::atrium_gpu_syncobj_op| {
            errno(syncobj_get(dev, a.syncobj_fd).map(|so| a.value = so.value()))
        }),
        sys::RDNA2_RS_IOC_SYNCOBJ_WAIT => with_arg(d, |a: &mut sys::atrium_gpu_syncobj_wait| {
            match syncobj_get(dev, a.syncobj_fd) {
                Ok(so) => so.wait(a.value, a.timeout_ms),
                Err(e) => e.as_c_type(),
            }
        }),
        sys::RDNA2_RS_IOC_GET_IRQS => with_arg(d, |a: &mut sys::atrium_gpu_irqs| {
            let mut msi: c_int = 0;
            // SAFETY: plain read of the softc's counters.
            a.count = unsafe { sys::rdna2_fe_irqs(dev.raw(), &mut msi) };
            a.msix_enabled = (msi != 0) as u32;
            a.pad = 0;
            0
        }),
        sys::RDNA2_RS_IOC_QUERY_CAPS => with_arg(d, |a: &mut sys::atrium_gpu_caps_query| errno(query_caps(dev, a))),
        // Queues are made on a VM fd and fed on their own fd.
        sys::RDNA2_RS_IOC_QUEUE_CREATE | sys::RDNA2_RS_IOC_QUEUE_SUBMIT => ENOTTY.as_c_type(),
        // The control node's (RDNA4's /dev/atrium-gpuNctl); this module has none yet.
        sys::RDNA2_RS_IOC_GPU_RESET
        | sys::RDNA2_RS_IOC_SCHED
        | sys::RDNA2_RS_IOC_SCHED_V2
        | sys::RDNA2_RS_IOC_POWERGATE
        | sys::RDNA2_RS_IOC_CLIENT_OPEN
        | sys::RDNA2_RS_IOC_SET_QUOTA
        | sys::RDNA2_RS_IOC_QUERY_USAGE
        | sys::RDNA2_RS_IOC_RESP_LEASE
        | sys::RDNA2_RS_IOC_VRAM_EVICT => EPERM.as_c_type(),
        // In the ABI, not served here (no doorbells or CPU mappings yet). Before QUEUE_MAP
        // is: a kill is put down to the process that submitted, which is the ioctl's caller
        // (rdna2_own_ran in rdna2_recover.c); with a doorbell or a user ring it is not.
        sys::RDNA2_RS_IOC_QUEUE_MAP
        | sys::RDNA2_RS_IOC_QUEUE_MAP2
        | sys::RDNA2_RS_IOC_BO_MMAP_INFO
        | sys::RDNA2_RS_IOC_BO_QUERY
        | sys::RDNA2_RS_IOC_BO_SEAL => EOPNOTSUPP.as_c_type(),
        // Exports are on the BO fd itself (fe/vm.rs bo_ioctl).
        sys::RDNA2_RS_IOC_BO_EXPORT_SHARE | sys::RDNA2_RS_IOC_BO_EXPORT_MAP => ENOTTY.as_c_type(),
        _ => ENOTTY.as_c_type(),
    }
}

fn syncobj_get(dev: Dev, f: u32) -> Result<FileRef<SyncObj>> {
    let so = FileRef::<SyncObj>::get(fd(f))?;
    if so.dev().raw() != dev.raw() {
        return Err(EXDEV);
    }
    Ok(so)
}

fn bind(dev: Dev, vm_fd: u32, bo_fd: u32, va: u64, flags: u32) -> Result<u64> {
    let vm = FileRef::<Vm>::get(fd(vm_fd))?;
    let bo = FileRef::<BoFile>::get(fd(bo_fd))?;
    if bo.dev().raw() != dev.raw() || vm.dev().raw() != dev.raw() {
        return Err(EXDEV);
    }
    bo.bind(vm, va, flags)
}

fn unbind(vm_fd: u32, bo_fd: u32) -> Result<()> {
    let vm = FileRef::<Vm>::get(fd(vm_fd))?;
    let bo = FileRef::<BoFile>::get(fd(bo_fd))?;
    bo.unbind(&vm)
}

fn xfer(dev: Dev, a: &sys::atrium_gpu_bo_xfer, write: bool) -> Result<()> {
    if a.pad != 0 {
        return Err(EINVAL);
    }
    let bo = FileRef::<BoFile>::get(fd(a.bo_fd))?;
    if bo.dev().raw() != dev.raw() {
        return Err(EXDEV);
    }
    bo.xfer(a.offset, a.user_ptr, a.len, write)
}

/// A TLV writer over a fixed buffer: every record is bounds-checked (as RDNA4's).
struct Caps {
    buf: [u8; 256],
    off: usize,
}

impl Caps {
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

    fn put_words(&mut self, id: u32, w: &[u32]) -> Result<()> {
        let mut b = [0u8; 64];
        let n = w.len() * 4;
        let dst = b.get_mut(..n).ok_or(EINVAL)?;
        for (c, v) in dst.chunks_exact_mut(4).zip(w) {
            c.copy_from_slice(&v.to_ne_bytes());
        }
        self.put(id, &b[..n])
    }
}

/// QUERY_CAPS: what this node serves.
fn query_caps(dev: super::Dev, q: &mut sys::atrium_gpu_caps_query) -> Result<()> {
    let mut c = Caps { buf: [0; 256], off: 0 };
    let lo = |v: u64| v as u32;
    let hi = |v: u64| (v >> 32) as u32;
    c.put_words(sys::ATRIUM_GPU_CAP_ABI_VERSION as u32, &[2, 3])?;
    let vendor: &CStr = c"AMD";
    c.put(sys::ATRIUM_GPU_CAP_VENDOR as u32, vendor.to_bytes_with_nul())?;
    let mut feat = sys::ATRIUM_GPU_FEAT_RESET_CHARGED | sys::ATRIUM_GPU_FEAT_ACCOUNT_PER_JAIL;
    // SAFETY: our device.
    if unsafe { sys::rdna2_fe_cache_isolated(dev.raw()) } {
        feat |= sys::ATRIUM_GPU_FEAT_CACHE_ISOLATED;
    }
    c.put_words(sys::ATRIUM_GPU_CAP_FEATURES_V1 as u32, &[feat as u32])?;
    // atrium_gpu_cap_address_space: va_base, va_size, va_align (u64 each).
    let (base, size, align) = (sys::RDNA2_FE_VA_BASE as u64, sys::RDNA2_FE_VA_SIZE as u64, 4096u64);
    c.put_words(sys::ATRIUM_GPU_CAP_ADDRESS_SPACE as u32, &[lo(base), hi(base), lo(size), hi(size), lo(align), hi(align)])?;
    // atrium_gpu_heap_info[1]: kind, flags (u32), size (u64; 0: system memory, unbounded).
    c.put_words(sys::ATRIUM_GPU_CAP_HEAPS as u32, &[sys::ATRIUM_GPU_HEAP_SYSTEM as u32, 0, 0, 0])?;
    // atrium_gpu_queue_family_info[]: compute, kernel-mode, one priority; then graphics and
    // copy, where the device offers them (rdna2_fe_gfx_on, rdna2_fe_copy_on).
    let compute = [sys::ATRIUM_GPU_QUEUE_FAMILY_COMPUTE as u32, sys::ATRIUM_GPU_ENGINE_COMPUTE as u32, 0, 1];
    let copy = [sys::ATRIUM_GPU_QUEUE_FAMILY_COPY as u32, sys::ATRIUM_GPU_ENGINE_COPY as u32, 0, 1];
    let gfx = [sys::ATRIUM_GPU_QUEUE_FAMILY_GFX as u32, sys::ATRIUM_GPU_ENGINE_GFX as u32, 0, 1];
    let mut fams = [0u32; 12];
    fams[..4].copy_from_slice(&compute);
    let mut n = 4;
    // SAFETY: plain reads of device flags.
    if unsafe { sys::rdna2_fe_gfx_on(dev.raw()) } {
        fams[n..n + 4].copy_from_slice(&gfx);
        n += 4;
    }
    // SAFETY: as above.
    if unsafe { sys::rdna2_fe_copy_on(dev.raw()) } {
        fams[n..n + 4].copy_from_slice(&copy);
        n += 4;
    }
    c.put_words(sys::ATRIUM_GPU_CAP_QUEUE_FAMILIES as u32, &fams[..n])?;
    let bf = (sys::ATRIUM_GPU_BIND_FEAT_READ_ONLY | sys::ATRIUM_GPU_BIND_FEAT_EXEC | sys::ATRIUM_GPU_BIND_FEAT_UNBIND) as u64;
    c.put_words(sys::ATRIUM_GPU_CAP_BIND_FEATURES as u32, &[lo(bf), hi(bf)])?;
    // atrium_gpu_isa_info: family, revision, name[24].
    let mut isa = [0u32; 8];
    isa[0] = sys::ATRIUM_GPU_ISA_AMD_RDNA2 as u32;
    isa[1] = 0x1036;
    isa[2] = u32::from_ne_bytes(*b"gfx1");
    isa[3] = u32::from_ne_bytes(*b"036\0");
    c.put_words(sys::ATRIUM_GPU_CAP_ISA as u32, &isa)?;

    if q.caps_size < c.off as u64 {
        q.caps_size = c.off as u64; // tell user space the size it needs
        return Err(ENOMEM);
    }
    UserSlice::new(q.caps_ptr, c.off).copy_out(&c.buf[..c.off])?;
    q.caps_size = c.off as u64;
    Ok(())
}
