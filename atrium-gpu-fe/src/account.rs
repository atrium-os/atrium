// Per-jail resource accounting (`Account`), RAII `Charge`, reset-ban ladder,
// and bounded `ENUM_USAGE` snapshots.
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §§2.3, 3.1, 4.6.
// Lock level: `accounts_sx` (level 1, outermost).

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::abi::{
    AtriumGpuQuota, AtriumGpuUsageEntry, Errno, ATRIUM_GPU_ENUM_USAGE_MAX,
    ATRIUM_GPU_MAX_LONG_RUNNING_PER_JAIL,
};
use super::sync::{FeMtx, FeSx};

/// Reset escalation window and ban duration (60 seconds in nanoseconds).
pub const RESET_WINDOW_NS: u64 = 60_000_000_000;
pub const RESET_BAN_THRESHOLD: usize = 3;
pub const RESET_BAN_DURATION_NS: u64 = 60_000_000_000;

/// Kind of quota resource tracked by an RAII `Charge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    VramBytes(u64),
    SystemBytes(u64),
    VaBytes(u64),
    Vm,
    Queue { long_running: bool },
    Syncobj,
    Inflight,
}

#[derive(Debug, Clone)]
struct AccountState {
    owner_uid: u32,
    is_compositor: bool,
    sched_weight: u32,
    limit: AtriumGpuQuota,
    used: AtriumGpuQuota,
    pinned_bytes: u64,
    reclaimable_bytes: u64,
    active_long_running: u32,
    busy_ns: u64,
    /// Fixed-size ring of recent reset timestamps (zero heap allocation inside FeMtx).
    reset_times: [u64; RESET_BAN_THRESHOLD],
    reset_count: usize,
    ban_until_ns: u64,
}

/// Shared per-jail GPU accounting state.
/// All `CLIENT_OPEN` fds for the same `jail_id` share one `Arc<Account>`.
#[derive(Debug)]
pub struct Account {
    jail_id: i32,
    state: FeMtx<AccountState>,
}

impl Account {
    pub fn new(
        jail_id: i32,
        owner_uid: u32,
        is_compositor: bool,
        sched_weight: u32,
        limit: AtriumGpuQuota,
    ) -> Arc<Self> {
        Arc::new(Self {
            jail_id,
            state: FeMtx::new(AccountState {
                owner_uid,
                is_compositor,
                sched_weight: if sched_weight == 0 { 100 } else { sched_weight },
                limit,
                used: AtriumGpuQuota::default(),
                pinned_bytes: 0,
                reclaimable_bytes: 0,
                active_long_running: 0,
                busy_ns: 0,
                reset_times: [0; RESET_BAN_THRESHOLD],
                reset_count: 0,
                ban_until_ns: 0,
            }),
        })
    }

    pub fn jail_id(&self) -> i32 {
        self.jail_id
    }

    pub fn owner_uid(&self) -> u32 {
        self.state.lock().owner_uid
    }

    pub fn is_compositor(&self) -> bool {
        self.state.lock().is_compositor
    }

    pub fn sched_weight(&self) -> u32 {
        self.state.lock().sched_weight
    }

    pub fn set_compositor(&self, val: bool) {
        self.state.lock().is_compositor = val;
    }

    pub fn set_quota(&self, quota: AtriumGpuQuota) {
        self.state.lock().limit = quota;
    }

    pub fn query_usage(&self) -> (AtriumGpuQuota, AtriumGpuQuota) {
        let s = self.state.lock();
        (s.used, s.limit)
    }

    pub fn add_busy_ns(&self, delta_ns: u64) {
        let mut s = self.state.lock();
        s.busy_ns = s.busy_ns.saturating_add(delta_ns);
    }

    pub fn busy_ns(&self) -> u64 {
        self.state.lock().busy_ns
    }

    pub fn adjust_pinned_bytes(&self, add: bool, bytes: u64) {
        let mut s = self.state.lock();
        if add {
            s.pinned_bytes = s.pinned_bytes.saturating_add(bytes);
        } else {
            s.pinned_bytes = s.pinned_bytes.saturating_sub(bytes);
        }
    }

    pub fn adjust_reclaimable_bytes(&self, add: bool, bytes: u64) {
        let mut s = self.state.lock();
        if add {
            s.reclaimable_bytes = s.reclaimable_bytes.saturating_add(bytes);
        } else {
            s.reclaimable_bytes = s.reclaimable_bytes.saturating_sub(bytes);
        }
    }

    /// Record a GPU hang/fault reset blamed on this jail.
    /// 3 resets within 60 s trigger a 60 s submission ban (`EPERM`).
    /// Zero heap allocations occur while holding `Account::state` (`FeMtx`).
    pub fn record_reset(&self, now_ns: u64) -> bool {
        let mut s = self.state.lock();
        let cutoff = now_ns.saturating_sub(RESET_WINDOW_NS);
        let mut kept = [0u64; RESET_BAN_THRESHOLD];
        let mut n = 0usize;
        for i in 0..s.reset_count.min(RESET_BAN_THRESHOLD) {
            let ts = s.reset_times[i];
            if ts >= cutoff {
                kept[n] = ts;
                n += 1;
            }
        }
        if n < RESET_BAN_THRESHOLD {
            kept[n] = now_ns;
            n += 1;
        } else {
            kept.copy_within(1..RESET_BAN_THRESHOLD, 0);
            kept[RESET_BAN_THRESHOLD - 1] = now_ns;
        }
        s.reset_times = kept;
        s.reset_count = n;
        if n >= RESET_BAN_THRESHOLD {
            let until = now_ns.saturating_add(RESET_BAN_DURATION_NS);
            if until > s.ban_until_ns {
                s.ban_until_ns = until;
            }
            true
        } else {
            false
        }
    }

    pub fn ban_until_ns(&self) -> u64 {
        self.state.lock().ban_until_ns
    }

    pub fn is_banned(&self, now_ns: u64) -> bool {
        let s = self.state.lock();
        s.ban_until_ns != 0 && now_ns < s.ban_until_ns
    }

    pub fn usage_entry(&self) -> AtriumGpuUsageEntry {
        let s = self.state.lock();
        AtriumGpuUsageEntry {
            jail_id: self.jail_id,
            owner_uid: s.owner_uid,
            vram_bytes: s.used.vram_bytes,
            system_bytes: s.used.system_bytes,
            pinned_bytes: s.pinned_bytes,
            reclaimable_bytes: s.reclaimable_bytes,
            active_queues: s.used.max_queues,
            _pad: 0,
            ban_until_monotonic_ns: s.ban_until_ns,
        }
    }

    /// Atomically take quota for `kind` or return `Err(Errno::Edquot)` without side effects.
    pub fn try_charge(self: &Arc<Self>, kind: ResourceKind) -> Result<Charge, Errno> {
        let mut s = self.state.lock();
        match kind {
            ResourceKind::VramBytes(n) => {
                let next = s.used.vram_bytes.checked_add(n).ok_or(Errno::Edquot)?;
                if next > s.limit.vram_bytes {
                    return Err(Errno::Edquot);
                }
                s.used.vram_bytes = next;
            }
            ResourceKind::SystemBytes(n) => {
                let next = s.used.system_bytes.checked_add(n).ok_or(Errno::Edquot)?;
                if next > s.limit.system_bytes {
                    return Err(Errno::Edquot);
                }
                s.used.system_bytes = next;
            }
            ResourceKind::VaBytes(n) => {
                let next = s.used.va_bytes.checked_add(n).ok_or(Errno::Edquot)?;
                if next > s.limit.va_bytes {
                    return Err(Errno::Edquot);
                }
                s.used.va_bytes = next;
            }
            ResourceKind::Vm => {
                let next = s.used.max_vms.checked_add(1).ok_or(Errno::Edquot)?;
                if next > s.limit.max_vms {
                    return Err(Errno::Edquot);
                }
                s.used.max_vms = next;
            }
            ResourceKind::Queue { long_running } => {
                let next_q = s.used.max_queues.checked_add(1).ok_or(Errno::Edquot)?;
                if next_q > s.limit.max_queues {
                    return Err(Errno::Edquot);
                }
                if long_running {
                    if s.active_long_running >= ATRIUM_GPU_MAX_LONG_RUNNING_PER_JAIL {
                        return Err(Errno::Edquot);
                    }
                    s.active_long_running += 1;
                }
                s.used.max_queues = next_q;
            }
            ResourceKind::Syncobj => {
                let next = s.used.max_syncobjs.checked_add(1).ok_or(Errno::Edquot)?;
                if next > s.limit.max_syncobjs {
                    return Err(Errno::Edquot);
                }
                s.used.max_syncobjs = next;
            }
            ResourceKind::Inflight => {
                let next = s.used.max_inflight.checked_add(1).ok_or(Errno::Edquot)?;
                if next > s.limit.max_inflight {
                    return Err(Errno::Edquot);
                }
                s.used.max_inflight = next;
            }
        }
        Ok(Charge {
            account: Arc::clone(self),
            kind,
            active: true,
        })
    }

    fn release(&self, kind: ResourceKind) {
        let mut s = self.state.lock();
        match kind {
            ResourceKind::VramBytes(n) => {
                s.used.vram_bytes = s.used.vram_bytes.saturating_sub(n);
            }
            ResourceKind::SystemBytes(n) => {
                s.used.system_bytes = s.used.system_bytes.saturating_sub(n);
            }
            ResourceKind::VaBytes(n) => {
                s.used.va_bytes = s.used.va_bytes.saturating_sub(n);
            }
            ResourceKind::Vm => {
                s.used.max_vms = s.used.max_vms.saturating_sub(1);
            }
            ResourceKind::Queue { long_running } => {
                s.used.max_queues = s.used.max_queues.saturating_sub(1);
                if long_running {
                    s.active_long_running = s.active_long_running.saturating_sub(1);
                }
            }
            ResourceKind::Syncobj => {
                s.used.max_syncobjs = s.used.max_syncobjs.saturating_sub(1);
            }
            ResourceKind::Inflight => {
                s.used.max_inflight = s.used.max_inflight.saturating_sub(1);
            }
        }
    }
}

/// RAII resource charge. Dropping automatically refunds the owning `Account`.
#[derive(Debug)]
pub struct Charge {
    account: Arc<Account>,
    kind: ResourceKind,
    active: bool,
}

impl Charge {
    pub fn account(&self) -> &Arc<Account> {
        &self.account
    }

    /// Explicitly refund early.
    pub fn refund(mut self) {
        if self.active {
            self.active = false;
            self.account.release(self.kind);
        }
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            self.account.release(self.kind);
        }
    }
}

/// Device-wide table of per-jail accounts (`accounts_sx`, lock level 1).
#[derive(Debug)]
pub struct AccountTable {
    accounts: FeSx<BTreeMap<i32, Arc<Account>>>,
}

impl AccountTable {
    pub const fn new() -> Self {
        Self {
            accounts: FeSx::new(BTreeMap::new()),
        }
    }

    /// Look up or create the shared `Account` for `jail_id`.
    /// Existing accounts preserve their current usage; quota/compositor flags are
    /// updated on broker `CLIENT_OPEN`.
    pub fn get_or_create(
        &self,
        jail_id: i32,
        owner_uid: u32,
        is_compositor: bool,
        sched_weight: u32,
        quota: AtriumGpuQuota,
    ) -> Arc<Account> {
        let mut map = self.accounts.write();
        if let Some(existing) = map.get(&jail_id) {
            existing.set_quota(quota);
            if is_compositor {
                existing.set_compositor(true);
            }
            return Arc::clone(existing);
        }
        let acc = Account::new(jail_id, owner_uid, is_compositor, sched_weight, quota);
        map.insert(jail_id, Arc::clone(&acc));
        acc
    }

    pub fn get(&self, jail_id: i32) -> Option<Arc<Account>> {
        self.accounts.read().get(&jail_id).cloned()
    }

    pub fn set_quota(&self, jail_id: i32, quota: AtriumGpuQuota) -> Result<(), Errno> {
        let map = self.accounts.read();
        let acc = map.get(&jail_id).ok_or(Errno::Enoent)?;
        acc.set_quota(quota);
        Ok(())
    }

    /// Snapshot up to `min(capacity, ATRIUM_GPU_ENUM_USAGE_MAX)` accounts.
    /// Lock is dropped before returning so the caller copies out lock-free.
    pub fn snapshot_usage(&self, capacity: usize) -> Result<Vec<AtriumGpuUsageEntry>, Errno> {
        if capacity > ATRIUM_GPU_ENUM_USAGE_MAX {
            return Err(Errno::Einval);
        }
        let map = self.accounts.read();
        let mut out = Vec::with_capacity(map.len().min(capacity));
        for acc in map.values().take(capacity) {
            out.push(acc.usage_entry());
        }
        Ok(out)
    }

    pub fn total_device_busy_ns(&self) -> u64 {
        let map = self.accounts.read();
        let mut sum = 0u64;
        for acc in map.values() {
            sum = sum.saturating_add(acc.busy_ns());
        }
        sum
    }
}
