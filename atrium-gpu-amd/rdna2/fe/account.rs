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

use core::sync::atomic::{AtomicU64, Ordering};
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

pub struct Account {
    used: [AtomicU64; 4],
    max: [u64; 4],
}

impl Account {
    pub fn new(max: Cost) -> Account {
        Account {
            used: [const { AtomicU64::new(0) }; 4],
            max: [max.bytes, max.queues, max.vms, max.objs],
        }
    }

    /// Take `c`, all or nothing.
    fn take(&self, c: &Cost) -> Result<()> {
        for i in 0..4 {
            let n = c.get(i);
            let r = self.used[i].fetch_update(Ordering::AcqRel, Ordering::Acquire, |u| {
                u.checked_add(n).filter(|&t| t <= self.max[i])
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
