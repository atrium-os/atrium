//! `/dev/laminar-ctl` `cdevpriv` lease client (`docs/spec/game-mode.md` §§2.1, 3, 4.1–4.4).
//!
//! ABI mirror of `include/atrium/laminar_ctl_abi.h`. All jail leases are keyed
//! by immutable `(jail_name, jail_gen)`, bound to an open `/dev/laminar-ctl`
//! `OwnedFd` (`cdevpriv` dtor reverts on `SIGKILL`/close) AND a `5–10 s` kernel
//! TTL (`SIGSTOP` safety).
//!
//! Enforces:
//! - Tier weights: `S1 = 8192` (protected), `U0 = 4096`, `U1 = 1024`, `U2 = 64`
//! - Battery Saver guard (§4.4): when `kern.sched.power_policy <= 2` (or
//!   unavailable), `ActivationSource::Auto` cannot elevate posture; only
//!   explicit `ActivationSource::Manual` may request `LAMINAR_POSTURE_GAME (9)`.
//! - Graceful Phase 1 fallback: when `/dev/laminar-ctl` is absent (`ENOENT`),
//!   operations succeed as a clean no-op without spamming logs.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use crate::downstream::DownstreamSink;
use crate::identity::{is_protected_s1, JailInstanceInfo};
use crate::proto::{
    valid_jail_ref, ActivationSource, FocusLease, JailRef, LeaseProfile,
};

pub const LAMINAR_CTL_DEV_PATH: &str = "/dev/laminar-ctl";
pub const LAMINAR_JAIL_NAME_MAX: usize = 128;

pub const LAMINAR_WEIGHT_MIN: u32 = 16;
pub const LAMINAR_WEIGHT_DEFAULT: u32 = 1024;
pub const LAMINAR_WEIGHT_MAX: u32 = 8192;

pub const LAMINAR_WEIGHT_TIER_S1: u32 = 8192;
pub const LAMINAR_WEIGHT_TIER_U0: u32 = 4096;
pub const LAMINAR_WEIGHT_TIER_U1: u32 = 1024;
pub const LAMINAR_WEIGHT_TIER_U2: u32 = 64;

pub const LAMINAR_POSTURE_BATTERY_SAVER_MAX: i32 = 2;
pub const LAMINAR_POSTURE_GAME: u32 = 9;
pub const LAMINAR_POSTURE_MEDIA: u32 = 6;
pub const LAMINAR_TTL_MIN_MS: u64 = 5_000;
pub const LAMINAR_TTL_MAX_MS: u64 = 10_000;

pub const LAM_JAIL_REQ_CLEAR: u32 = 0x0000_0001;
pub const LAM_POSTURE_FLAG_RELEASE: u32 = 0x0000_0001;

pub const LAMINAR_ACTIVATION_AUTO: u32 = 0;
pub const LAMINAR_ACTIVATION_MANUAL: u32 = 1;

/// Soft placement bias (`include/atrium/laminar_ctl_abi.h`).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuBias {
    Default = 0,
    PreferPerformance = 1,
    PreferHousekeeping = 2,
}

/// Mirror of `struct lam_lane_req_for` (`include/atrium/laminar_ctl_abi.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LamLaneReqFor {
    pub pid: i32,
    pub tid: i32,
    pub q_us: u64,
    pub t_us: u64,
    pub anchor_ns: u64,
}

/// Mirror of `struct lam_jail_weight_req` (`include/atrium/laminar_ctl_abi.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LamJailWeightReq {
    pub struct_size: u32,
    pub flags: u32,
    pub jail_gen: u64,
    pub weight: u32,
    pub ttl_ms: u32,
    pub _reserved: u32,
    pub jid_hint: i32,
    pub jail_name: [u8; LAMINAR_JAIL_NAME_MAX],
}

/// Mirror of `struct lam_jail_cpubias_req` (`include/atrium/laminar_ctl_abi.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LamJailCpubiasReq {
    pub struct_size: u32,
    pub flags: u32,
    pub jail_gen: u64,
    pub cpubias: u32,
    pub ttl_ms: u32,
    pub _reserved: u32,
    pub jid_hint: i32,
    pub jail_name: [u8; LAMINAR_JAIL_NAME_MAX],
}

/// Mirror of `struct lam_posture_lease_req` (`include/atrium/laminar_ctl_abi.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LamPostureLeaseReq {
    pub struct_size: u32,
    pub flags: u32,
    pub posture: u32,
    pub activation_source: u32,
    pub ttl_ms: u32,
    pub _reserved: u32,
}

const IOC_IN: libc::c_ulong = 0x8000_0000;
const fn iow<T>(group: u8, num: u8) -> libc::c_ulong {
    let sz = std::mem::size_of::<T>();
    IOC_IN | (((sz & 0x1fff) as libc::c_ulong) << 16) | ((group as libc::c_ulong) << 8) | (num as libc::c_ulong)
}

pub const LAMIOC_UPDATE_FOR: libc::c_ulong = iow::<LamLaneReqFor>(b'L', 9);
pub const LAMIOC_SET_JAIL_WEIGHT: libc::c_ulong = iow::<LamJailWeightReq>(b'L', 10);
pub const LAMIOC_SET_JAIL_CPUBIAS: libc::c_ulong = iow::<LamJailCpubiasReq>(b'L', 11);
pub const LAMIOC_POSTURE_LEASE: libc::c_ulong = iow::<LamPostureLeaseReq>(b'L', 12);

const _: () = assert!(std::mem::size_of::<LamLaneReqFor>() == 32);
const _: () = assert!(std::mem::size_of::<LamJailWeightReq>() == 160);
const _: () = assert!(std::mem::size_of::<LamJailCpubiasReq>() == 160);
const _: () = assert!(std::mem::size_of::<LamPostureLeaseReq>() == 24);

fn encode_jail_name(name: &str) -> io::Result<[u8; LAMINAR_JAIL_NAME_MAX]> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= LAMINAR_JAIL_NAME_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "jail_name out of bounds for C ABI",
        ));
    }
    let mut out = [0u8; LAMINAR_JAIL_NAME_MAX];
    let dst = out
        .get_mut(..bytes.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "jail_name bounds"))?;
    dst.copy_from_slice(bytes);
    Ok(out)
}

fn clamp_ttl_ms(ttl_ms: u64) -> u32 {
    u32::try_from(ttl_ms.clamp(LAMINAR_TTL_MIN_MS, LAMINAR_TTL_MAX_MS))
        .unwrap_or(8_000)
}

fn is_protected_jail_name(name: &str) -> bool {
    let probe = JailInstanceInfo {
        uid: 0,
        owner: String::new(),
        app_id: String::new(),
        persona: None,
        jail_name: name.to_string(),
        jail_gen: 1,
        worker_jails: Vec::new(),
        tier_s1: false,
        batch_worker: false,
        interactive_realtime: false,
    };
    is_protected_s1(&probe)
}

/// Abstract backend for `/dev/laminar-ctl` `cdevpriv` ioctls and sysctl reads.
pub trait LaminarCtlBackend {
    fn set_jail_weight(&mut self, req: &LamJailWeightReq) -> io::Result<()>;
    fn set_jail_cpubias(&mut self, req: &LamJailCpubiasReq) -> io::Result<()>;
    fn set_posture_lease(&mut self, req: &LamPostureLeaseReq) -> io::Result<()>;
    fn close_lease_fd(&mut self);
    fn read_power_policy(&self) -> Option<i32>;
}

/// Real FreeBSD `/dev/laminar-ctl` `cdevpriv` backend.
pub struct DevLaminarCtl {
    dev_path: String,
    fd: Option<OwnedFd>,
    warned_missing: bool,
}

impl DevLaminarCtl {
    pub fn new(dev_path: impl Into<String>) -> Self {
        Self {
            dev_path: dev_path.into(),
            fd: None,
            warned_missing: false,
        }
    }

    fn ensure_fd(&mut self) -> io::Result<Option<&OwnedFd>> {
        if self.fd.is_none() {
            let cpath = CString::new(self.dev_path.as_str()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in device path")
            })?;
            // SAFETY: `cpath` is a valid NUL-terminated string. `O_CLOEXEC` prevents fd leaks.
            let raw = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
            if raw < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::NotFound {
                    if !self.warned_missing {
                        eprintln!(
                            "moderamend: {} absent (Phase 1 kernel mode; Laminar leases inactive)",
                            self.dev_path
                        );
                        self.warned_missing = true;
                    }
                    return Ok(None);
                }
                return Err(err);
            }
            // SAFETY: `raw` is a newly opened valid file descriptor owned exclusively here.
            self.fd = Some(unsafe { OwnedFd::from_raw_fd(raw) });
        }
        Ok(self.fd.as_ref())
    }
}

impl Default for DevLaminarCtl {
    fn default() -> Self {
        Self::new(LAMINAR_CTL_DEV_PATH)
    }
}

impl LaminarCtlBackend for DevLaminarCtl {
    fn set_jail_weight(&mut self, req: &LamJailWeightReq) -> io::Result<()> {
        let Some(fd) = self.ensure_fd()? else {
            return Ok(());
        };
        // SAFETY: `fd` is an open `/dev/laminar-ctl` descriptor and `req` is a valid
        // `repr(C)` `LamJailWeightReq` matching `LAMIOC_SET_JAIL_WEIGHT` (`_IOW`).
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), LAMIOC_SET_JAIL_WEIGHT as _, req) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn set_jail_cpubias(&mut self, req: &LamJailCpubiasReq) -> io::Result<()> {
        let Some(fd) = self.ensure_fd()? else {
            return Ok(());
        };
        // SAFETY: `fd` is an open `/dev/laminar-ctl` descriptor and `req` is a valid
        // `repr(C)` `LamJailCpubiasReq` matching `LAMIOC_SET_JAIL_CPUBIAS` (`_IOW`).
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), LAMIOC_SET_JAIL_CPUBIAS as _, req) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn set_posture_lease(&mut self, req: &LamPostureLeaseReq) -> io::Result<()> {
        let Some(fd) = self.ensure_fd()? else {
            return Ok(());
        };
        // SAFETY: `fd` is an open `/dev/laminar-ctl` descriptor and `req` is a valid
        // `repr(C)` `LamPostureLeaseReq` matching `LAMIOC_POSTURE_LEASE` (`_IOW`).
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), LAMIOC_POSTURE_LEASE as _, req) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn close_lease_fd(&mut self) {
        self.fd = None;
    }

    fn read_power_policy(&self) -> Option<i32> {
        let c = CString::new("kern.sched.power_policy").ok()?;
        let mut val: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        // SAFETY: `c` is NUL-terminated; `val` and `len` are valid stack pointers for `sysctlbyname`.
        let rc = unsafe {
            libc::sysctlbyname(
                c.as_ptr(),
                (&mut val as *mut i32).cast::<libc::c_void>(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && len == std::mem::size_of::<i32>() {
            Some(val)
        } else {
            None
        }
    }
}

/// `DownstreamSink` driving `/dev/laminar-ctl` weights, CPU placement bias, and
/// power posture overlay leases with Battery Saver safety and `cdevpriv` cleanup.
pub struct LaminarCtlClient<B: LaminarCtlBackend = DevLaminarCtl> {
    backend: B,
    active_jails: Vec<JailRef>,
    posture_active: bool,
}

impl<B: LaminarCtlBackend> LaminarCtlClient<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            active_jails: Vec::new(),
            posture_active: false,
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    fn build_weight_req(
        jail: &JailRef,
        weight: u32,
        ttl_ms: u64,
        flags: u32,
    ) -> io::Result<LamJailWeightReq> {
        if !valid_jail_ref(jail) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid (jail_name, jail_gen)",
            ));
        }
        let clamped = weight.clamp(LAMINAR_WEIGHT_MIN, LAMINAR_WEIGHT_MAX);
        Ok(LamJailWeightReq {
            struct_size: u32::try_from(std::mem::size_of::<LamJailWeightReq>()).unwrap_or(160),
            flags,
            jail_gen: jail.1,
            weight: clamped,
            ttl_ms: clamp_ttl_ms(ttl_ms),
            _reserved: 0,
            jid_hint: 0,
            jail_name: encode_jail_name(&jail.0)?,
        })
    }

    fn build_cpubias_req(
        jail: &JailRef,
        bias: CpuBias,
        ttl_ms: u64,
        flags: u32,
    ) -> io::Result<LamJailCpubiasReq> {
        if !valid_jail_ref(jail) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid (jail_name, jail_gen)",
            ));
        }
        Ok(LamJailCpubiasReq {
            struct_size: u32::try_from(std::mem::size_of::<LamJailCpubiasReq>()).unwrap_or(160),
            flags,
            jail_gen: jail.1,
            cpubias: bias as u32,
            ttl_ms: clamp_ttl_ms(ttl_ms),
            _reserved: 0,
            jid_hint: 0,
            jail_name: encode_jail_name(&jail.0)?,
        })
    }

    fn apply_tier(&mut self, jail: &JailRef, weight: u32, bias: CpuBias, ttl_ms: u64) -> bool {
        // Never allow Tier S1 jails to be lowered or housekeeping-fenced in userspace either.
        if is_protected_jail_name(&jail.0)
            && (weight < LAMINAR_WEIGHT_TIER_S1 || bias == CpuBias::PreferHousekeeping)
        {
            return false;
        }
        let Ok(wreq) = Self::build_weight_req(jail, weight, ttl_ms, 0) else {
            return false;
        };
        let Ok(creq) = Self::build_cpubias_req(jail, bias, ttl_ms, 0) else {
            return false;
        };
        let mut ok = true;
        if let Err(e) = self.backend.set_jail_weight(&wreq) {
            eprintln!("moderamend: laminar set_jail_weight {}: {e}", jail.0);
            ok = false;
        }
        if let Err(e) = self.backend.set_jail_cpubias(&creq) {
            eprintln!("moderamend: laminar set_jail_cpubias {}: {e}", jail.0);
            ok = false;
        }
        ok
    }

    fn clear_jail(&mut self, jail: &JailRef) {
        if let Ok(wreq) = Self::build_weight_req(jail, LAMINAR_WEIGHT_DEFAULT, LAMINAR_TTL_MIN_MS, LAM_JAIL_REQ_CLEAR) {
            let _ = self.backend.set_jail_weight(&wreq);
        }
        if let Ok(creq) = Self::build_cpubias_req(jail, CpuBias::Default, LAMINAR_TTL_MIN_MS, LAM_JAIL_REQ_CLEAR) {
            let _ = self.backend.set_jail_cpubias(&creq);
        }
    }

    fn release_posture(&mut self) {
        if self.posture_active {
            let req = LamPostureLeaseReq {
                struct_size: u32::try_from(std::mem::size_of::<LamPostureLeaseReq>()).unwrap_or(24),
                flags: LAM_POSTURE_FLAG_RELEASE,
                posture: 0,
                activation_source: LAMINAR_ACTIVATION_AUTO,
                ttl_ms: clamp_ttl_ms(LAMINAR_TTL_MIN_MS),
                _reserved: 0,
            };
            let _ = self.backend.set_posture_lease(&req);
            self.posture_active = false;
        }
    }

    fn apply_or_refresh(&mut self, lease: &FocusLease) {
        let mut next_jails = Vec::new();

        // Tier U0: Active game jail + its child [[workers]].
        for u0 in std::iter::once(&lease.game_jail).chain(lease.worker_jails.iter()) {
            if self.apply_tier(u0, LAMINAR_WEIGHT_TIER_U0, CpuBias::PreferPerformance, lease.ttl_ms) {
                next_jails.push(u0.clone());
            }
        }

        // Tier U1: Active companions (normal weight 1024, default bias).
        for u1 in &lease.companion_jails {
            if self.apply_tier(u1, LAMINAR_WEIGHT_TIER_U1, CpuBias::Default, lease.ttl_ms) {
                next_jails.push(u1.clone());
            }
        }

        // Tier U2: Background user jails & batch workers (weight 64, housekeeping bias).
        for u2 in &lease.background_jails {
            if self.apply_tier(u2, LAMINAR_WEIGHT_TIER_U2, CpuBias::PreferHousekeeping, lease.ttl_ms) {
                next_jails.push(u2.clone());
            }
        }

        // Clear any previously leased jails that dropped out of the active set.
        let prev = std::mem::take(&mut self.active_jails);
        for old in prev {
            if !next_jails.contains(&old) {
                self.clear_jail(&old);
            }
        }
        self.active_jails = next_jails;

        // Battery Saver guard (§4.4): block automatic elevation when power_policy <= 2
        // (or unreadable); manual `Super+G` / Curia override may request elevation.
        let power_policy = self.backend.read_power_policy();
        let allow_posture = match lease.activated_by {
            ActivationSource::Manual => true,
            ActivationSource::Auto => power_policy.is_some_and(|p| p > LAMINAR_POSTURE_BATTERY_SAVER_MAX),
        };

        if allow_posture {
            let posture = match lease.profile {
                LeaseProfile::InteractiveRealtime => LAMINAR_POSTURE_GAME,
                LeaseProfile::MediaPlayback => LAMINAR_POSTURE_MEDIA,
            };
            let source = match lease.activated_by {
                ActivationSource::Auto => LAMINAR_ACTIVATION_AUTO,
                ActivationSource::Manual => LAMINAR_ACTIVATION_MANUAL,
            };
            let req = LamPostureLeaseReq {
                struct_size: u32::try_from(std::mem::size_of::<LamPostureLeaseReq>()).unwrap_or(24),
                flags: 0,
                posture,
                activation_source: source,
                ttl_ms: clamp_ttl_ms(lease.ttl_ms),
                _reserved: 0,
            };
            if self.backend.set_posture_lease(&req).is_ok() {
                self.posture_active = true;
            }
        } else {
            self.release_posture();
        }
    }
}

impl<B: LaminarCtlBackend> DownstreamSink for LaminarCtlClient<B> {
    fn apply(&mut self, lease: &FocusLease) {
        self.apply_or_refresh(lease);
    }

    fn refresh(&mut self, lease: &FocusLease) {
        self.apply_or_refresh(lease);
    }

    fn revoke(&mut self, _lease: &FocusLease) {
        let prev = std::mem::take(&mut self.active_jails);
        for old in prev {
            self.clear_jail(&old);
        }
        self.release_posture();
        // Close `/dev/laminar-ctl` fd so kernel `cdevpriv` dtor also guarantees full revert.
        self.backend.close_lease_fd();
    }
}
