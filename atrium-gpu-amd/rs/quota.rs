/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * quota.rs — per-uid BO accounting (kmod audit 2026-11-07, G2).
 *
 * Without it, anyone holding a GPU fd could allocate VRAM (or wired System
 * memory, which bus_dma BOs are) until every other client's BO_ALLOC failed.
 * Now every BO is charged to the real uid of the thread that allocated it, and
 * an allocation that would take that uid over its cap fails with EDQUOT. The
 * caps are a share of the device's VRAM and of RAM: sysctls
 * dev.atrium_gpu_amd.N.isolation.vram_limit_pct (default 75) and
 * sys_limit_pct (default 50), read at each allocation. Live queue fds are
 * counted the same way (isolation.queue_limit, default 32, ABI §4.2): on
 * silicon each is a MES user queue from a small device-wide table, so one
 * uid must not hold them all.
 *
 * Why the uid and not the open: a client can open the node as often as it
 * likes, so a per-open cap is no cap. The uid is what separates the parties
 * that matter: frescod (_frescod) and the renderers (_fresco-render) hold
 * their budgets apart, so app renderers together can never starve the
 * compositor. A BO fd may be passed to another process; it stays charged to
 * the uid that allocated it until its backing is freed, which for a BO a
 * queue may still be using is when the deferred free reaps it (defer.rs).
 */

use crate::backend::Dev;
use crate::sys;
use core::pin::Pin;
use kpi::boxed::Box;
use kpi::prelude::*;
use kpi::sync::sx::{SxLock, sx_init, sx_xlock};

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum AccountKey {
    Uid(u32),
    Jail(i32),
}

#[derive(Copy, Clone, Default)]
pub struct Limits {
    pub vram_bytes: Option<u64>,
    pub sys_bytes: Option<u64>,
    pub max_queues: Option<u64>,
    pub max_inflight: Option<u32>,
}

/// One uid or jail's charges, in bytes (whole pages) / queue counts.
struct Account {
    key: AccountKey,
    owner_uid: u32,
    vram: u64,
    sys: u64,
    queues: u64,
    limits: Limits,
    next: Option<Box<Account>>,
}

/// The accounts with something charged (or explicit limits set).
pub struct Quotas(SxLock<Option<Box<Account>>>);

/// What a charge is against.
#[derive(Copy, Clone, PartialEq)]
enum Kind {
    Vram,
    Sys,
    Queue,
}

/// What a BO (or a queue) holds against its owner's account; given back by `uncharge`.
#[derive(Copy, Clone)]
pub struct Charge {
    key: AccountKey,
    kind: Kind,
    bytes: u64,
}

impl Account {
    fn used(&mut self, kind: Kind) -> &mut u64 {
        match kind {
            Kind::Vram => &mut self.vram,
            Kind::Sys => &mut self.sys,
            Kind::Queue => &mut self.queues,
        }
    }

    fn has_limits(&self) -> bool {
        self.limits.vram_bytes.is_some()
            || self.limits.sys_bytes.is_some()
            || self.limits.max_queues.is_some()
            || self.limits.max_inflight.is_some()
    }

    fn effective_limit(&self, dev: Dev, kind: Kind) -> u64 {
        match kind {
            Kind::Vram => self.limits.vram_bytes.unwrap_or_else(|| dev.quota_limit(true)),
            Kind::Sys => self.limits.sys_bytes.unwrap_or_else(|| dev.quota_limit(false)),
            Kind::Queue => self.limits.max_queues.unwrap_or_else(|| dev.queue_limit()),
        }
    }
}

impl Quotas {
    pub fn new() -> Self {
        Quotas(SxLock::new(None))
    }

    /// # Safety
    ///
    /// `self` does not move again.
    pub unsafe fn init(&self) {
        unsafe { sx_init(Pin::new_unchecked(&self.0), c"amd_quota") };
    }

    /// Charge `bytes` of VRAM or System memory to the calling thread's uid, or EDQUOT if
    /// that would take it over its cap.
    pub fn charge(&self, dev: Dev, vram: bool, bytes: u64) -> Result<Charge> {
        self.charge_for(dev, AccountKey::Uid(dev.cur_ruid()), vram, bytes)
    }

    pub fn charge_for(&self, dev: Dev, key: AccountKey, vram: bool, bytes: u64) -> Result<Charge> {
        let kind = if vram { Kind::Vram } else { Kind::Sys };
        self.charge_kind(dev, key, kind, bytes)
    }

    /// Key for an existing charge.
    pub fn charge_key(c: &Charge) -> AccountKey {
        c.key
    }

    /// Charge one live queue to the calling thread's uid, or EDQUOT over its cap.
    pub fn charge_queue(&self, dev: Dev) -> Result<Charge> {
        self.charge_queue_for(dev, AccountKey::Uid(dev.cur_ruid()))
    }

    pub fn charge_queue_for(&self, dev: Dev, key: AccountKey) -> Result<Charge> {
        self.charge_kind(dev, key, Kind::Queue, 1)
    }

    pub fn set_jail_owner_uid(&self, jail_id: i32, owner_uid: u32) {
        let key = AccountKey::Jail(jail_id);
        let mut fresh = Some(Box::new(
            Account { key, owner_uid, vram: 0, sys: 0, queues: 0, limits: Limits::default(), next: None },
            M_WAITOK,
        ));
        let mut head = sx_xlock(&self.0);
        if find(&mut head, key).is_none() {
            let mut a = fresh.take().unwrap();
            a.next = head.take();
            *head = Some(a);
        }
        let acct = find(&mut head, key).unwrap();
        acct.owner_uid = owner_uid;
    }

    pub fn set_jail_quota(&self, jail_id: i32, q: &sys::atrium_gpu_quota) {
        let key = AccountKey::Jail(jail_id);
        let mut fresh = Some(Box::new(
            Account { key, owner_uid: u32::MAX, vram: 0, sys: 0, queues: 0, limits: Limits::default(), next: None },
            M_WAITOK,
        ));
        let mut head = sx_xlock(&self.0);
        if find(&mut head, key).is_none() {
            let mut a = fresh.take().unwrap();
            a.next = head.take();
            *head = Some(a);
        }
        let acct = find(&mut head, key).unwrap();
        acct.limits = Limits {
            vram_bytes: if q.vram_bytes > 0 { Some(q.vram_bytes) } else { None },
            sys_bytes: if q.system_bytes > 0 { Some(q.system_bytes) } else { None },
            max_queues: if q.max_queues > 0 { Some(q.max_queues as u64) } else { None },
            max_inflight: if q.max_inflight > 0 { Some(q.max_inflight) } else { None },
        };
        prune(&mut head);
    }

    /// Enumerate a bounded slice of live jail accounts starting at `skip` for
    /// batched `ATRIUM_GPU_IOC_ENUM_USAGE` copyout (stays <= 896 B on stack).
    pub fn enum_usage_chunk(
        &self,
        dev: Dev,
        skip: usize,
        out: &mut [sys::atrium_gpu_usage_entry],
    ) -> usize {
        let head = sx_xlock(&self.0);
        let mut seen = 0usize;
        let mut n = 0usize;
        let mut cur = head.as_deref();
        while let Some(a) = cur {
            if n >= out.len() {
                break;
            }
            if let AccountKey::Jail(jail_id) = a.key {
                if seen >= skip {
                    let owner_uid = if a.owner_uid == u32::MAX { 0 } else { a.owner_uid };
                    let ban_until = if a.owner_uid == u32::MAX { 0 } else { dev.ban_until_ns(a.owner_uid) };
                    out[n] = sys::atrium_gpu_usage_entry {
                        jail_id,
                        owner_uid,
                        vram_bytes: a.vram,
                        system_bytes: a.sys,
                        pinned_bytes: 0,
                        reclaimable_bytes: a.vram,
                        active_queues: a.queues.min(u32::MAX as u64) as u32,
                        _pad: 0,
                        ban_until_monotonic_ns: ban_until,
                    };
                    n += 1;
                }
                seen += 1;
            }
            cur = a.next.as_deref();
        }
        n
    }

    /// Effective per-queue in-flight submission cap for `key` (Gap 8).
    pub fn max_inflight_for(&self, key: AccountKey) -> u32 {
        let mut head = sx_xlock(&self.0);
        let q_cap = find(&mut head, key).and_then(|a| a.limits.max_inflight).unwrap_or(0);
        crate::sched_policy::effective_max_inflight(q_cap, sys::ATRIUM_AMD_MAX_PENDING as u32)
    }

    pub fn query_usage(&self, dev: Dev, key: AccountKey) -> (sys::atrium_gpu_quota, sys::atrium_gpu_quota) {
        let mut head = sx_xlock(&self.0);
        let (vram, sys, queues, lim) = match find(&mut head, key) {
            Some(a) => (
                a.vram,
                a.sys,
                a.queues,
                Limits {
                    vram_bytes: Some(a.effective_limit(dev, Kind::Vram)),
                    sys_bytes: Some(a.effective_limit(dev, Kind::Sys)),
                    max_queues: Some(a.effective_limit(dev, Kind::Queue)),
                    max_inflight: a.limits.max_inflight,
                },
            ),
            None => (
                0,
                0,
                0,
                Limits {
                    vram_bytes: Some(dev.quota_limit(true)),
                    sys_bytes: Some(dev.quota_limit(false)),
                    max_queues: Some(dev.queue_limit()),
                    max_inflight: None,
                },
            ),
        };
        let used = sys::atrium_gpu_quota {
            vram_bytes: vram,
            system_bytes: sys,
            va_bytes: 0,
            max_vms: 0,
            max_queues: queues as u32,
            max_syncobjs: 0,
            max_inflight: 0,
        };
        let limit = sys::atrium_gpu_quota {
            vram_bytes: lim.vram_bytes.unwrap_or(0),
            system_bytes: lim.sys_bytes.unwrap_or(0),
            va_bytes: dev.caps().va_size,
            max_vms: 0,
            max_queues: lim.max_queues.unwrap_or(0) as u32,
            max_syncobjs: 0,
            max_inflight: crate::sched_policy::effective_max_inflight(
                lim.max_inflight.unwrap_or(0),
                sys::ATRIUM_AMD_MAX_PENDING as u32,
            ),
        };
        (used, limit)
    }

    fn charge_kind(&self, dev: Dev, key: AccountKey, kind: Kind, bytes: u64) -> Result<Charge> {
        // Allocated before the lock (M_WAITOK); dropped unused if the account exists.
        let mut fresh = Some(Box::new(
            Account { key, owner_uid: u32::MAX, vram: 0, sys: 0, queues: 0, limits: Limits::default(), next: None },
            M_WAITOK,
        ));
        let mut head = sx_xlock(&self.0);
        if find(&mut head, key).is_none() {
            let mut a = fresh.take().unwrap();
            a.next = head.take();
            *head = Some(a);
        }
        let acct = find(&mut head, key).unwrap();
        let limit = acct.effective_limit(dev, kind);
        let used = acct.used(kind);
        match used.checked_add(bytes) {
            Some(n) if n <= limit => {
                *used = n;
                Ok(Charge { key, kind, bytes })
            }
            _ => {
                prune(&mut head);
                drop(head);
                dev.quota_refused();
                Err(EDQUOT)
            }
        }
    }

    /// Give a charge back (the BO's backing has been freed, or the queue is gone).
    pub fn uncharge(&self, c: Charge) {
        let mut head = sx_xlock(&self.0);
        if let Some(a) = find(&mut *head, c.key) {
            let used = a.used(c.kind);
            debug_assert!(*used >= c.bytes);
            *used = used.saturating_sub(c.bytes);
        } else {
            debug_assert!(false, "uncharge without an account");
        }
        prune(&mut head);
    }
}

impl Drop for Quotas {
    fn drop(&mut self) {
        // Detach waits for every BO to be freed (modulo reset_quota cleared below).
        let _ = self.0.get_mut().take();
    }
}

fn find(head: &mut Option<Box<Account>>, key: AccountKey) -> Option<&mut Account> {
    let mut cur = head.as_deref_mut();
    while let Some(a) = cur {
        if a.key == key {
            return Some(a);
        }
        cur = a.next.as_deref_mut();
    }
    None
}

/// Drop the accounts that are back to zero and carry no explicit limits.
fn prune(head: &mut Option<Box<Account>>) {
    let mut keep: Option<Box<Account>> = None;
    let mut cur = head.take();
    while let Some(mut a) = cur {
        cur = a.next.take();
        if a.vram != 0 || a.sys != 0 || a.queues != 0 || a.has_limits() {
            a.next = keep.take();
            keep = Some(a);
        }
    }
    *head = keep;
}
