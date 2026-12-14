//! Deadline-broker client for `/dev/laminar` (Laminar scheduler, phase J).
//!
//! frescod is a *deadline broker* (scheduler federation doc §1): it owns
//! the hardware timing fact (vblank) and sponsors its clients' frame
//! threads into the kernel's declared-deadline lane. The kernel side is
//! `sched_laminar.c`: `LAMIOC_SPONSOR_FOR` admits a (Q,T) reservation
//! for a target thread with the period grid phase-aligned to
//! `anchor_ns` (our last-vblank timestamp); a missed deadline comes
//! back on this fd as a `LamMissEvent` record (EVFILT_READ / read(2)).
//!
//! Entity lifetime is tied to THIS fd: if frescod crashes or closes it,
//! the kernel sweeps every sponsorship we made. Per-client withdrawal
//! happens on disconnect via `client_gone`.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Mirror of the kernel's `struct lam_lane_req_for` (sched_laminar.c).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LamLaneReqFor {
    pid: i32,
    tid: i32,
    q_us: u64,
    t_us: u64,
    anchor_ns: u64,
}

/// Mirror of the kernel's `struct lam_miss_event`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct LamMissEvent {
    pub pid: i32,
    pub tid: i32,
    pub periods: u64,
    pub misses: u64,
}

/* FreeBSD ioctl encoding: _IOW('L', n, T) = IOC_IN | sizeof(T)<<16 |
 * 'L'<<8 | n. */
const IOC_IN: u64 = 0x8000_0000;
const fn iow(group: u8, num: u8, len: usize) -> u64 {
    IOC_IN | (((len & 0x1fff) as u64) << 16) | ((group as u64) << 8) | num as u64
}
const LAMIOC_SPONSOR_FOR: u64 =
    iow(b'L', 5, std::mem::size_of::<LamLaneReqFor>());
const LAMIOC_WITHDRAW_FOR: u64 =
    iow(b'L', 6, std::mem::size_of::<LamLaneReqFor>());
const LAMIOC_ADOPT: u64 = iow(b'L', 7, std::mem::size_of::<LamLaneReqFor>());
const IOC_VOID: u64 = 0x2000_0000;
const LAMIOC_DROP: u64 = IOC_VOID | (b'L' as u64) << 8 | 8;
/// Live `(Q, T, anchor_ns)` period update on `/dev/laminar` (`docs/spec/game-mode.md` §4.3;
/// matches `include/atrium/laminar_ctl_abi.h`). Avoids withdraw/re-admit gaps on VRR or
/// display refresh switches.
pub const LAMIOC_UPDATE_FOR: u64 =
    iow(b'L', 9, std::mem::size_of::<LamLaneReqFor>());

pub struct LaneBroker {
    fd: OwnedFd,
    /// CLOCK_MONOTONIC ns of the most recent vblank; sponsorship grids
    /// phase-align to this.
    anchor_ns: AtomicU64,
    /// Frame period from the connector mode (1e9 / refresh_mhz), µs.
    t_us: AtomicU64,
    /// client_id → sponsored (pid, tid, q_us)s, for in-place period updates & disconnect withdrawal.
    clients: Mutex<HashMap<u8, Vec<(i32, i32, u64)>>>,
}

impl LaneBroker {
    /// Open the broker fd. Fails (cleanly) when /dev/laminar is absent
    /// or the scheduler is not Laminar — frescod then runs without a
    /// deadline lane, which is fine.
    pub fn open(t_us: u64) -> io::Result<Self> {
        // SAFETY: `c"/dev/laminar"` is NUL-terminated; `open` without `O_CREAT` takes 2 args.
        let fd = unsafe {
            libc::open(
                c"/dev/laminar".as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            // SAFETY: `fd` was just returned >= 0 by `open` and is uniquely owned here.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            anchor_ns: AtomicU64::new(0),
            t_us: AtomicU64::new(t_us),
            clients: Mutex::new(HashMap::new()),
        })
    }

    pub fn t_us(&self) -> u64 {
        self.t_us.load(Ordering::Relaxed)
    }

    pub fn anchor_ns(&self) -> u64 {
        self.anchor_ns.load(Ordering::Relaxed)
    }

    /// Stamp "a vblank just happened" — called from the compositor
    /// loop right after `wait_vblank` returns.
    pub fn set_anchor_now(&self) {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `ts` is a live `timespec` out-parameter on the stack.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        let ns = ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64;
        self.anchor_ns.store(ns, Ordering::Relaxed);
    }

    /// Build a `LamLaneReqFor` for an in-place `LAMIOC_UPDATE_FOR` call.
    pub fn build_update_req(pid: i32, tid: i32, q_us: u64, t_us: u64, anchor_ns: u64) -> [u8; 32] {
        let mut buf = [0u8; 32];
        buf[0..4].copy_from_slice(&pid.to_ne_bytes());
        buf[4..8].copy_from_slice(&tid.to_ne_bytes());
        buf[8..16].copy_from_slice(&q_us.to_ne_bytes());
        buf[16..24].copy_from_slice(&t_us.to_ne_bytes());
        buf[24..32].copy_from_slice(&anchor_ns.to_ne_bytes());
        buf
    }

    /// Sponsor `tid` of `pid` with budget `q_us` per frame period,
    /// grid-aligned to the latest vblank. Records the sponsorship
    /// against `client_id` for disconnect cleanup.
    pub fn sponsor(
        &self,
        client_id: u8,
        pid: i32,
        tid: i32,
        q_us: u64,
    ) -> io::Result<()> {
        let req = LamLaneReqFor {
            pid,
            tid,
            q_us,
            t_us: self.t_us(),
            anchor_ns: self.anchor_ns.load(Ordering::Relaxed),
        };
        // SAFETY: `self.fd` is an open `/dev/laminar` descriptor and `req` matches `LAMIOC_SPONSOR_FOR`.
        let r = unsafe {
            libc::ioctl(self.fd.as_raw_fd(), LAMIOC_SPONSOR_FOR, &req)
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        self.clients
            .lock()
            .unwrap()
            .entry(client_id)
            .or_default()
            .push((pid, tid, q_us));
        Ok(())
    }

    /// Update `(Q, T, anchor_ns)` in place via `LAMIOC_UPDATE_FOR` (`_IOW('L', 9, LamLaneReqFor)`).
    pub fn update_for(
        &self,
        pid: i32,
        tid: i32,
        q_us: u64,
        t_us: u64,
        anchor_ns: u64,
    ) -> io::Result<()> {
        if pid <= 0 || tid <= 0 || q_us == 0 || t_us == 0 || q_us > t_us {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let req = LamLaneReqFor {
            pid,
            tid,
            q_us,
            t_us,
            anchor_ns,
        };
        // SAFETY: `self.fd` is an open `/dev/laminar` descriptor and `req` matches
        // `struct lam_lane_req_for` expected by `LAMIOC_UPDATE_FOR`.
        let r = unsafe { libc::ioctl(self.fd.as_raw_fd(), LAMIOC_UPDATE_FOR, &req) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Update the live period `T` (and optional `anchor_ns`) for every currently
    /// sponsored thread via `LAMIOC_UPDATE_FOR`, avoiding withdraw/re-admit gaps
    /// when VRR cadence or display mode changes.
    pub fn update_period(&self, new_t_us: u64, anchor_ns: Option<u64>) -> io::Result<()> {
        if new_t_us == 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        if let Some(a) = anchor_ns {
            self.anchor_ns.store(a, Ordering::Relaxed);
        }
        let cur_anchor = self.anchor_ns.load(Ordering::Relaxed);
        self.t_us.store(new_t_us, Ordering::Relaxed);
        let ents: Vec<(i32, i32, u64)> = self
            .clients
            .lock()
            .unwrap()
            .values()
            .flat_map(|v| v.iter().copied())
            .collect();
        let mut first_err = None;
        for (pid, tid, q_us) in ents {
            let clamped_q = q_us.min(new_t_us).max(1);
            if let Err(e) = self.update_for(pid, tid, clamped_q, new_t_us, cur_anchor) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(())
    }

    /// Withdraw every sponsorship made for `client_id` (disconnect).
    pub fn client_gone(&self, client_id: u8) {
        let ents = self.clients.lock().unwrap().remove(&client_id);
        for (pid, tid, _q_us) in ents.unwrap_or_default() {
            let req = LamLaneReqFor { pid, tid, ..Default::default() };
            // SAFETY: `self.fd` is an open `/dev/laminar` descriptor and `req` matches `LAMIOC_WITHDRAW_FOR`.
            let r = unsafe {
                libc::ioctl(self.fd.as_raw_fd(), LAMIOC_WITHDRAW_FOR, &req)
            };
            if r != 0 {
                /* ESRCH/ENOENT are normal if the client died first —
                 * the kernel's thread-dtor already reclaimed it. */
                log::debug!(
                    "lane: withdraw pid={pid} tid={tid}: {}",
                    io::Error::last_os_error()
                );
            }
        }
    }

    /// First sponsored (pid, tid) for a client, if any — the entity a
    /// server thread serving this client should adopt.
    pub fn sponsored_for(&self, client_id: u8) -> Option<(i32, i32)> {
        self.clients
            .lock()
            .unwrap()
            .get(&client_id)
            .and_then(|v| v.first().map(|&(pid, tid, _)| (pid, tid)))
    }

    /// K-b deadline lending: the CALLING thread adopts the client's
    /// entity — band priority for selection, runtime charged to the
    /// client's CBS budget. The per-client reader/writer threads call
    /// this when their client is sponsored, so request handling and
    /// event delivery run on the client's reservation (self-regulating:
    /// a heavy client throttles itself, not frescod).
    pub fn adopt_self(&self, pid: i32, tid: i32) -> io::Result<()> {
        let req = LamLaneReqFor { pid, tid, ..Default::default() };
        // SAFETY: `self.fd` is an open `/dev/laminar` descriptor and `req` matches `LAMIOC_ADOPT`.
        let r = unsafe {
            libc::ioctl(self.fd.as_raw_fd(), LAMIOC_ADOPT, &req)
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Undo `adopt_self` for the calling thread.
    pub fn drop_self(&self) {
        // SAFETY: `self.fd` is an open `/dev/laminar` descriptor and `LAMIOC_DROP` takes no pointer arg.
        unsafe { libc::ioctl(self.fd.as_raw_fd(), LAMIOC_DROP) };
    }

    /// Drain pending miss events (fd is O_NONBLOCK). Called once per
    /// compositor frame; policy reaction is the caller's.
    pub fn drain_misses(&self) -> Vec<LamMissEvent> {
        let mut out = Vec::new();
        loop {
            let mut ev = LamMissEvent::default();
            // SAFETY: `self.fd` is an open descriptor and `ev` provides `size_of::<LamMissEvent>()` writable bytes.
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    &mut ev as *mut _ as *mut libc::c_void,
                    std::mem::size_of::<LamMissEvent>(),
                )
            };
            if n != std::mem::size_of::<LamMissEvent>() as isize {
                break;
            }
            out.push(ev);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn laminar_update_for_ioctl_and_req_layout_match_abi() {
        assert_eq!(std::mem::size_of::<LamLaneReqFor>(), 32);
        // LAMIOC_UPDATE_FOR must match _IOW('L', 9, struct lam_lane_req_for) and stay
        // distinct from SPONSOR_FOR ('L', 5), WITHDRAW_FOR ('L', 6), ADOPT ('L', 7), DROP ('L', 8).
        assert_eq!(LAMIOC_UPDATE_FOR, iow(b'L', 9, 32));
        for other in [LAMIOC_SPONSOR_FOR, LAMIOC_WITHDRAW_FOR, LAMIOC_ADOPT, LAMIOC_DROP] {
            assert_ne!(LAMIOC_UPDATE_FOR, other);
        }
        let wire = LaneBroker::build_update_req(1234, 5678, 4_000, 8_333, 999_000_000);
        assert_eq!(i32::from_ne_bytes(wire[0..4].try_into().unwrap()), 1234);
        assert_eq!(i32::from_ne_bytes(wire[4..8].try_into().unwrap()), 5678);
        assert_eq!(u64::from_ne_bytes(wire[8..16].try_into().unwrap()), 4_000);
        assert_eq!(u64::from_ne_bytes(wire[16..24].try_into().unwrap()), 8_333);
        assert_eq!(u64::from_ne_bytes(wire[24..32].try_into().unwrap()), 999_000_000);
    }
}
