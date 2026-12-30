/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * fe/account.rs — what one minted client may hold at once. A minted device
 * fd goes to a jailed executor that runs an app's work, so it is treated as
 * hostile: every BO page, queue, VM and other object made through it, or
 * through a VM made through it, is charged to its account and refunded when
 * that object is freed (which may be after the client fd is closed: the
 * charge holds the account). Over a limit the call fails with EDQUOT. The
 * client node itself (root or the compositor's jail) is not charged.
 */

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use kpi::prelude::*;
use kpi::sync::arc::Arc;

/// Defaults for a CLIENT_OPEN that leaves the quota at zero. One client may
/// not take more than a quarter of the 32 compute/copy queue slots, nor more
/// than 4 of the 15 VMIDs.
pub const DEF_BYTES: u64 = 1 << 30;
pub const DEF_QUEUES: u64 = 8;
pub const DEF_VMS: u64 = 4;
pub const DEF_OBJS: u64 = 4096;
/// Hard ceilings a broker's request may not pass.
pub const MAX_QUEUES: u64 = super::MAX_QUEUES as u64;
pub const MAX_VMS: u64 = 15;
pub const MAX_OBJS: u64 = 65536;
/// No uid given by the broker (rdna2.h RDNA2_NO_UID).
pub const NO_UID: u32 = u32::MAX;
/// Accounts one person may hold at once (the table is MAX_ACCOUNTS).
pub const MAX_PER_UID: usize = 16;

/// What is charged: bytes of BO pages, queues, VMs, and objects of any kind
/// (VMs, BOs, queues, syncobjs: each is kernel memory).
#[derive(Copy, Clone)]
pub struct Cost {
    pub bytes: u64,
    pub queues: u64,
    pub vms: u64,
    pub objs: u64,
}

impl Cost {
    pub const fn obj() -> Cost {
        Cost { bytes: 0, queues: 0, vms: 0, objs: 1 }
    }
    fn get(&self, i: usize) -> u64 {
        [self.bytes, self.queues, self.vms, self.objs][i]
    }
}

/// One app's account: every minted fd for the same jail shares it (the
/// table in `Fe`), so the limits are per app, not per descriptor.
pub struct Account {
    used: [AtomicU64; 4],
    max: [AtomicU64; 4],
    /// Who a GPU reset caused by its work is charged to (rdna2_recover.c):
    /// the jail id, or a negative tag for a mint with jail_id 0; and the
    /// person's uid (`NO_UID` when the broker gave none).
    pub blame: i32,
    pub uid: u32,
    /// True iff minted with ATRIUM_GPU_CLIENT_COMPOSITOR after compositor_lease verification.
    pub is_compositor: AtomicBool,
    /// Turn-managed scheduling priority tier (0=LOW, 1=NORMAL, 2=HIGH) and weight (1..=10000).
    pub sched_prio: AtomicU32,
    pub sched_weight: AtomicU32,
    /// Minted fds open on it; with none and nothing charged, its table entry
    /// may be reused.
    pub mints: AtomicU32,
}

static NEXT_TAG: AtomicI32 = AtomicI32::new(-1);

impl Account {
    pub fn new(max: Cost, jail_id: i32, uid: u32) -> Account {
        let blame = if jail_id > 0 { jail_id } else { NEXT_TAG.fetch_sub(1, Ordering::Relaxed).min(-1) };
        Account {
            used: [const { AtomicU64::new(0) }; 4],
            max: [max.bytes, max.queues, max.vms, max.objs].map(AtomicU64::new),
            blame,
            uid,
            is_compositor: AtomicBool::new(false),
            sched_prio: AtomicU32::new(1),
            sched_weight: AtomicU32::new(100),
            mints: AtomicU32::new(0),
        }
    }

    /// A later mint for the same jail may only lower a limit: each field it
    /// asks (non-zero) takes the lower of the two. A mint can't raise what
    /// the first one set.
    pub fn lower(&self, asked: Cost) {
        for (m, v) in self.max.iter().zip([asked.bytes, asked.queues, asked.vms, asked.objs]) {
            if v != 0 {
                m.fetch_min(v, Ordering::AcqRel);
            }
        }
    }

    /// Update limits from a privileged control-node `SET_QUOTA` (0 leaves a field unchanged).
    pub fn set_limits(&self, asked: Cost) {
        for (m, v) in self.max.iter().zip([asked.bytes, asked.queues, asked.vms, asked.objs]) {
            if v != 0 {
                m.store(v, Ordering::Release);
            }
        }
    }

    /// Snapshot current usage and limits.
    pub fn usage_and_limits(&self) -> (Cost, Cost) {
        let used = Cost {
            bytes: self.used[0].load(Ordering::Acquire),
            queues: self.used[1].load(Ordering::Acquire),
            vms: self.used[2].load(Ordering::Acquire),
            objs: self.used[3].load(Ordering::Acquire),
        };
        let max = Cost {
            bytes: self.max[0].load(Ordering::Acquire),
            queues: self.max[1].load(Ordering::Acquire),
            vms: self.max[2].load(Ordering::Acquire),
            objs: self.max[3].load(Ordering::Acquire),
        };
        (used, max)
    }

    /// Nothing open or charged on it.
    pub fn idle(&self) -> bool {
        self.mints.load(Ordering::Acquire) == 0 && self.used.iter().all(|u| u.load(Ordering::Acquire) == 0)
    }

    /// Take `c`, all or nothing.
    fn take(&self, c: &Cost) -> Result<()> {
        for i in 0..4 {
            let n = c.get(i);
            let max = self.max[i].load(Ordering::Acquire);
            let r = self.used[i].fetch_update(Ordering::AcqRel, Ordering::Acquire, |u| {
                u.checked_add(n).filter(|&t| t <= max)
            });
            if r.is_err() {
                for j in 0..i {
                    self.used[j].fetch_sub(c.get(j), Ordering::AcqRel);
                }
                return Err(EDQUOT);
            }
        }
        Ok(())
    }

    fn give(&self, c: &Cost) {
        for i in 0..4 {
            self.used[i].fetch_sub(c.get(i), Ordering::AcqRel);
        }
    }
}

/// A charge held by one object; dropping it refunds the account. `None`
/// account: an object made through the client node, not charged.
pub struct Charge(Option<(Arc<Account>, Cost)>);

impl Charge {
    /// No charge (the object's cost is carried elsewhere).
    pub const fn none() -> Charge {
        Charge(None)
    }

    pub fn take(acct: Option<&Arc<Account>>, c: Cost) -> Result<Charge> {
        match acct {
            None => Ok(Charge(None)),
            Some(a) => {
                a.take(&c)?;
                Ok(Charge(Some((a.clone(), c))))
            }
        }
    }

    /// The account this charge is on, for what a charged object makes in turn
    /// (a queue on a VM).
    pub fn account(&self) -> Option<&Arc<Account>> {
        self.0.as_ref().map(|(a, _)| a)
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if let Some((a, c)) = &self.0 {
            a.give(c);
        }
    }
}
