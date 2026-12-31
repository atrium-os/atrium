// Device-scoped scheduling leases (`SCHED_JAIL`) and responsiveness lease (`RESP_LEASE`).
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §§2.3, 4.6; gpu-brokerd.md.
// Lock level: `leases_sx` (level 2, strictly inside `accounts_sx`).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use super::abi::{
    AtriumGpuRespLease, AtriumGpuSchedJail, Errno, ATRIUM_GPU_PRIORITY_CRITICAL,
    ATRIUM_GPU_PRIORITY_HIGH, ATRIUM_GPU_PRIORITY_NORMAL, ATRIUM_GPU_RESP_LEASE_MAX_MS,
    ATRIUM_GPU_RESP_LEASE_MIN_MS, ATRIUM_GPU_RESP_LEASE_RELEASE, ATRIUM_GPU_SCHED_JAIL_RELEASE,
    ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED, ATRIUM_GPU_SCHED_JAIL_VALID_MASK,
};
use super::sync::FeSx;

pub const SCHED_JAIL_MIN_TTL_MS: u32 = 5_000;
pub const SCHED_JAIL_MAX_TTL_MS: u32 = 10_000;
pub const SCHED_JAIL_MIN_WEIGHT: u32 = 1;
pub const SCHED_JAIL_MAX_WEIGHT: u32 = 10_000;
pub const SCHED_JAIL_DEFAULT_WEIGHT: u32 = 100;
/// Maximum simultaneous `SCHED_JAIL` lease slots (matches live RDNA2/RDNA4 drivers).
pub const MAX_JAIL_SCHED_LEASES: usize = 128;

/// Automatic responsiveness lease inactivity revert window (2 seconds).
pub const RESP_LEASE_INACTIVITY_NS: u64 = 2_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JailSchedLease {
    pub jail_id: i32,
    pub owner_id: u64,
    pub priority: u32,
    pub weight: u32,
    pub suspend_occluded: bool,
    pub expires_ns: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RespLeaseState {
    pub active: bool,
    pub owner_id: u64,
    pub expires_ns: u64,
    pub last_activity_ns: u64,
}

#[derive(Debug, Default)]
struct LeaseInner {
    jail_leases: BTreeMap<i32, JailSchedLease>,
    resp: RespLeaseState,
}

#[derive(Debug, Default)]
pub struct SweepResult {
    pub reverted_jails: Vec<i32>,
    pub resp_reverted: bool,
    pub any_active: bool,
}

#[derive(Debug)]
pub struct LeaseTable {
    inner: FeSx<LeaseInner>,
}

impl LeaseTable {
    pub const fn new() -> Self {
        Self {
            inner: FeSx::new(LeaseInner {
                jail_leases: BTreeMap::new(),
                resp: RespLeaseState {
                    active: false,
                    owner_id: 0,
                    expires_ns: 0,
                    last_activity_ns: 0,
                },
            }),
        }
    }

    /// Validate and apply or release a `SCHED_JAIL` ('A', 97) lease owned by `owner_id`.
    /// Returns `(jail_id, prio, weight, suspend_occluded, expired_reclaimed)` to program
    /// into hardware. Refuses `jail_id <= 0` (host) and caps active slots at
    /// [`MAX_JAIL_SCHED_LEASES`] (`ENOSPC`).
    pub fn apply_sched_jail(
        &self,
        req: &AtriumGpuSchedJail,
        owner_id: u64,
        now_ns: u64,
    ) -> Result<(i32, u32, u32, bool, Vec<i32>), Errno> {
        if req.jail_id <= 0 || owner_id == 0 {
            return Err(Errno::Einval);
        }
        if (req.flags & !ATRIUM_GPU_SCHED_JAIL_VALID_MASK) != 0 {
            return Err(Errno::Einval);
        }

        let release = (req.flags & ATRIUM_GPU_SCHED_JAIL_RELEASE) != 0;
        let suspend_occluded = (req.flags & ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED) != 0;

        if release {
            if suspend_occluded {
                return Err(Errno::Einval);
            }
            let mut inner = self.inner.write();
            inner.jail_leases.remove(&req.jail_id);
            return Ok((
                req.jail_id,
                ATRIUM_GPU_PRIORITY_NORMAL,
                SCHED_JAIL_DEFAULT_WEIGHT,
                false,
                Vec::new(),
            ));
        }

        // Priority must be LOW..=HIGH (never CRITICAL — CRITICAL is compositor-only).
        if req.priority >= ATRIUM_GPU_PRIORITY_CRITICAL || req.priority > ATRIUM_GPU_PRIORITY_HIGH {
            return Err(Errno::Einval);
        }
        let weight = if req.weight == 0 {
            SCHED_JAIL_DEFAULT_WEIGHT
        } else if req.weight > SCHED_JAIL_MAX_WEIGHT {
            return Err(Errno::Einval);
        } else {
            req.weight
        };
        if req.ttl_ms < SCHED_JAIL_MIN_TTL_MS || req.ttl_ms > SCHED_JAIL_MAX_TTL_MS {
            return Err(Errno::Einval);
        }

        let ttl_ns = (req.ttl_ms as u64)
            .checked_mul(1_000_000)
            .ok_or(Errno::Einval)?;
        let expires_ns = now_ns.saturating_add(ttl_ns);

        let lease = JailSchedLease {
            jail_id: req.jail_id,
            owner_id,
            priority: req.priority,
            weight,
            suspend_occluded,
            expires_ns,
        };
        let mut inner = self.inner.write();
        let mut expired_reclaimed = Vec::new();
        if !inner.jail_leases.contains_key(&req.jail_id)
            && inner.jail_leases.len() >= MAX_JAIL_SCHED_LEASES
        {
            let expired_jails: Vec<i32> = inner
                .jail_leases
                .iter()
                .filter(|(_, l)| now_ns >= l.expires_ns)
                .map(|(&jid, _)| jid)
                .collect();
            for jid in expired_jails {
                inner.jail_leases.remove(&jid);
                expired_reclaimed.push(jid);
            }
            if inner.jail_leases.len() >= MAX_JAIL_SCHED_LEASES {
                return Err(Errno::Enospc);
            }
        }
        inner.jail_leases.insert(req.jail_id, lease);
        Ok((
            req.jail_id,
            req.priority,
            weight,
            suspend_occluded,
            expired_reclaimed,
        ))
    }

    /// Validate and apply or release `RESP_LEASE` ('A', 94) owned by `owner_id`.
    /// Returns the new `active` boolean to push to hardware.
    pub fn apply_resp_lease(
        &self,
        req: &AtriumGpuRespLease,
        owner_id: u64,
        now_ns: u64,
    ) -> Result<bool, Errno> {
        if req._pad != 0 || owner_id == 0 {
            return Err(Errno::Einval);
        }
        if (req.flags & !ATRIUM_GPU_RESP_LEASE_RELEASE) != 0 {
            return Err(Errno::Einval);
        }

        let mut inner = self.inner.write();
        if (req.flags & ATRIUM_GPU_RESP_LEASE_RELEASE) != 0 {
            inner.resp.active = false;
            inner.resp.owner_id = 0;
            inner.resp.expires_ns = 0;
            return Ok(false);
        }

        if req.ttl_ms < ATRIUM_GPU_RESP_LEASE_MIN_MS || req.ttl_ms > ATRIUM_GPU_RESP_LEASE_MAX_MS {
            return Err(Errno::Einval);
        }
        let ttl_ns = (req.ttl_ms as u64)
            .checked_mul(1_000_000)
            .ok_or(Errno::Einval)?;
        inner.resp = RespLeaseState {
            active: true,
            owner_id,
            expires_ns: now_ns.saturating_add(ttl_ns),
            last_activity_ns: now_ns,
        };
        Ok(true)
    }

    /// Revert all `SCHED_JAIL` and `RESP_LEASE` overrides owned by `owner_id`
    /// (called when the control fd that installed them closes).
    pub fn revert_for_owner(&self, owner_id: u64) -> SweepResult {
        let mut inner = self.inner.write();
        let mut result = SweepResult::default();
        if owner_id == 0 {
            result.any_active = inner.resp.active || !inner.jail_leases.is_empty();
            return result;
        }

        let owned_jails: Vec<i32> = inner
            .jail_leases
            .iter()
            .filter(|(_, l)| l.owner_id == owner_id)
            .map(|(&jid, _)| jid)
            .collect();
        for jid in owned_jails {
            inner.jail_leases.remove(&jid);
            result.reverted_jails.push(jid);
        }

        if inner.resp.active && inner.resp.owner_id == owner_id {
            inner.resp.active = false;
            inner.resp.owner_id = 0;
            inner.resp.expires_ns = 0;
            result.resp_reverted = true;
        }

        result.any_active = inner.resp.active || !inner.jail_leases.is_empty();
        result
    }

    /// Record interactive GPU submission activity so `RESP_LEASE` does not auto-revert
    /// while the foreground workload is actively submitting.
    pub fn note_activity(&self, now_ns: u64) {
        let mut inner = self.inner.write();
        if inner.resp.active {
            inner.resp.last_activity_ns = now_ns;
        }
    }

    /// Returns true if `jail_id` is currently suspended via `ATRIUM_GPU_SCHED_JAIL_SUSPEND_OCCLUDED`
    /// (keeps U2 `LONG_RUNNING` compute queues suspended during an active `FocusLease`).
    pub fn is_jail_occluded_suspended(&self, jail_id: i32, now_ns: u64) -> bool {
        let inner = self.inner.read();
        match inner.jail_leases.get(&jail_id) {
            Some(l) if l.expires_ns > now_ns => l.suspend_occluded,
            _ => false,
        }
    }

    pub fn active_jail_lease(&self, jail_id: i32, now_ns: u64) -> Option<JailSchedLease> {
        let inner = self.inner.read();
        inner
            .jail_leases
            .get(&jail_id)
            .copied()
            .filter(|l| l.expires_ns > now_ns)
    }

    pub fn is_resp_active(&self) -> bool {
        self.inner.read().resp.active
    }

    /// Sweep expired `SCHED_JAIL` and `RESP_LEASE` entries (called on watchdog tick).
    pub fn sweep_expired(&self, now_ns: u64) -> SweepResult {
        let mut inner = self.inner.write();
        let mut result = SweepResult::default();

        let expired_jails: Vec<i32> = inner
            .jail_leases
            .iter()
            .filter(|(_, l)| now_ns >= l.expires_ns)
            .map(|(&jid, _)| jid)
            .collect();
        for jid in expired_jails {
            inner.jail_leases.remove(&jid);
            result.reverted_jails.push(jid);
        }

        if inner.resp.active {
            let ttl_expired = now_ns >= inner.resp.expires_ns;
            let inactive_expired =
                now_ns.saturating_sub(inner.resp.last_activity_ns) >= RESP_LEASE_INACTIVITY_NS;
            if ttl_expired || inactive_expired {
                inner.resp.active = false;
                inner.resp.owner_id = 0;
                inner.resp.expires_ns = 0;
                result.resp_reverted = true;
            }
        }

        result.any_active = inner.resp.active || !inner.jail_leases.is_empty();
        result
    }
}
