//! Kernel `/dev/atrium-gpu<N>ctl` device manager: discovery, `PROVEN_GPUS`
//! classification, startup `ENUM_USAGE` crash reconciliation (preserving 60 s
//! reset bans across broker restarts), client/compositor minting, and
//! federation actuation (`SCHED_JAIL`, `RESP_LEASE`, `SET_QUOTA`,
//! `VRAM_EVICT_JAIL`).

use std::collections::HashMap;
use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Mutex;

use atrium_gpu::amd::{
    Caps, GpuCtl, Quota, UsageEntry, CLIENT_ALLOW_USER_QUEUES, CLIENT_COMPOSITOR,
    PRIORITY_HIGH, PRIORITY_LOW, PRIORITY_NORMAL,
};
use log::{debug, info, warn};

use crate::policy::{choose_app_gpu, DevicePolicyInfo, GpuPreference};
use crate::proto::{CompositorGpuInfo, ThermalTier};

/// Maximum GPU units scanned (`/dev/atrium-gpu0ctl` .. `/dev/atrium-gpu3ctl`).
pub const MAX_GPU_UNITS: u32 = 4;

/// Structured outcome of a per-jail VRAM eviction pass across attached GPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EvictOutcome {
    pub freed_bytes: u64,
    pub unsupported: bool,
    pub had_error: bool,
}

/// Default per-app GPU quota (spec §7; kernel enforces `EDQUOT`).
pub fn default_app_quota(vram_bytes: u64) -> Quota {
    let vram_cap = if vram_bytes > 0 {
        vram_bytes / 2
    } else {
        0
    };
    Quota {
        vram_bytes: vram_cap,
        system_bytes: 1u64 << 30, // 1 GiB default GTT/APU pool cap
        va_bytes: 0,
        max_vms: 4,
        max_queues: 8,
        // Leave `max_syncobjs = 0` and `max_inflight = 0` so each kernel driver
        // applies its audited defaults (RDNA2 counts all BOs+syncobjs against
        // `max_objs` with DEF_OBJS=4096 and returns EOPNOTSUPP if max_inflight != 0).
        max_syncobjs: 0,
        max_inflight: 0,
    }
}

/// One discovered `/dev/atrium-gpu<N>ctl` control handle.
pub struct ManagedGpu {
    pub index: u32,
    pub path: String,
    pub ctl: GpuCtl,
    pub caps: Caps,
    pub info: DevicePolicyInfo,
}

/// Active reset-ban entry reconciled from kernel `ENUM_USAGE` (monotonic ns).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReconciledUsage {
    pub jail_id: i32,
    pub owner_uid: u32,
    pub vram_bytes: u64,
    pub system_bytes: u64,
    pub pinned_bytes: u64,
    pub reclaimable_bytes: u64,
    pub active_queues: u32,
    pub ban_until_monotonic_ns: u64,
}

/// Broker's live control-node registry.
pub struct GpuManager {
    gpus: Vec<ManagedGpu>,
    /// Reconciled bans (`(jail_id, owner_uid)` -> `ban_until_monotonic_ns`) so
    /// broker restarts cannot clear an active 60 s reset lockout (spec §5.2.2).
    bans: Mutex<HashMap<(i32, u32), u64>>,
    /// Active F6 legacy client count per uid (capped at <= 4, spec §3.2.3).
    f6_counts: Mutex<HashMap<u32, u32>>,
}

impl GpuManager {
    /// Scan `/dev/atrium-gpu0ctl..3ctl`, probe `QUERY_CAPS`, classify
    /// `PROVEN_GPUS` vs. compositor-only, and reconcile live accounting + bans
    /// via `ATRIUM_GPU_IOC_ENUM_USAGE`.
    pub fn discover() -> Self {
        let mut gpus = Vec::new();
        for unit in 0..MAX_GPU_UNITS {
            let path = format!("/dev/atrium-gpu{unit}ctl");
            if !Path::new(&path).exists() {
                continue;
            }
            match GpuCtl::open_path(&path) {
                Ok(ctl) => match ctl.caps_v3() {
                    Ok(caps) => {
                        let drives_display = unit == 0;
                        let info = DevicePolicyInfo::from_caps(unit, &caps, drives_display);
                        info!(
                            "gpu-brokerd: attached {path} abi={}.{} isa={} rev={:#x} vram={} MiB sec_floor={:?} proven={}",
                            caps.abi_major,
                            caps.abi_minor,
                            info.isa_name,
                            info.isa_revision,
                            info.vram_bytes >> 20,
                            info.security_floor.map(|v| format!("{v:#x}")),
                            info.proven_isolation
                        );
                        gpus.push(ManagedGpu {
                            index: unit,
                            path,
                            ctl,
                            caps,
                            info,
                        });
                    }
                    Err(e) => warn!("gpu-brokerd: QUERY_CAPS failed on {path}: {e}"),
                },
                Err(e) => warn!("gpu-brokerd: could not open {path}: {e}"),
            }
        }

        let mgr = Self {
            gpus,
            bans: Mutex::new(HashMap::new()),
            f6_counts: Mutex::new(HashMap::new()),
        };
        mgr.reconcile_on_startup();
        mgr
    }

    /// Empty manager for host unit tests without `/dev/atrium-gpu*ctl`.
    pub fn empty_for_test() -> Self {
        Self {
            gpus: Vec::new(),
            bans: Mutex::new(HashMap::new()),
            f6_counts: Mutex::new(HashMap::new()),
        }
    }

    /// Call `ATRIUM_GPU_IOC_ENUM_USAGE` across every attached control fd to
    /// rebuild live ban timestamps and verify there is zero amnesia on restart.
    pub fn reconcile_on_startup(&self) {
        let mut guard = self.bans.lock().unwrap_or_else(|e| e.into_inner());
        let mut total_entries = 0usize;
        let mut active_bans = 0usize;
        for g in &self.gpus {
            match g.ctl.enum_usage() {
                Ok(entries) => {
                    total_entries += entries.len();
                    for e in entries {
                        if e.ban_until_monotonic_ns > 0 {
                            guard.insert((e.jail_id, e.owner_uid), e.ban_until_monotonic_ns);
                            active_bans += 1;
                        }
                    }
                }
                Err(e) => warn!("gpu-brokerd: ENUM_USAGE on {} failed: {e}", g.path),
            }
        }
        info!(
            "gpu-brokerd: startup reconciliation complete: {} live jail accounts, {} active reset bans",
            total_entries, active_bans
        );
    }

    pub fn proven_gpu_count(&self) -> u32 {
        self.gpus.iter().filter(|g| g.info.proven_isolation).count() as u32
    }

    pub fn compositor_caps(&self) -> Vec<CompositorGpuInfo> {
        self.gpus
            .iter()
            .map(|g| CompositorGpuInfo {
                gpu_index: g.index,
                proven_isolation: g.info.proven_isolation,
                vram_bytes: g.info.vram_bytes,
                isa_name: g.info.isa_name.clone(),
            })
            .collect()
    }

    pub fn choose_for_app(
        &self,
        pref: GpuPreference,
        on_battery: bool,
        thermal: ThermalTier,
    ) -> Option<u32> {
        let infos: Vec<DevicePolicyInfo> = self.gpus.iter().map(|g| g.info.clone()).collect();
        choose_app_gpu(&infos, pref, on_battery, thermal)
    }

    pub fn isa_name(&self, gpu_index: u32) -> Option<&str> {
        self.gpus
            .iter()
            .find(|g| g.index == gpu_index)
            .map(|g| g.info.isa_name.as_str())
    }

    /// Check whether `(jail_id, owner_uid)` is currently under a reconciled 60 s reset ban.
    pub fn is_banned(&self, jail_id: i32, owner_uid: u32, now_monotonic_ns: u64) -> bool {
        let mut guard = self.bans.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, exp| *exp > now_monotonic_ns);
        guard
            .iter()
            .any(|(&(jid, uid), &exp)| {
                exp > now_monotonic_ns && (jid == jail_id || (owner_uid != 0 && uid == owner_uid))
            })
    }

    /// Record a reset ban timestamp (used in tests and on `EBUSY` reconciliation).
    pub fn record_ban(&self, jail_id: i32, owner_uid: u32, until_monotonic_ns: u64) {
        let mut guard = self.bans.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert((jail_id, owner_uid), until_monotonic_ns);
    }

    /// Mint a compositor-only `device_fd` (`ATRIUM_GPU_CLIENT_COMPOSITOR |
    /// ATRIUM_GPU_CLIENT_OWNER_UID`) for `atrium-frescod`. Works even if the
    /// GPU failed `PROVEN_GPUS` so Tier-2 desktop scanout stays alive (§3.2.2a).
    pub fn mint_compositor(
        &self,
        gpu_index: u32,
        frescod_jid: i32,
        frescod_uid: u32,
    ) -> io::Result<(OwnedFd, bool, String)> {
        let gpu = self
            .gpus
            .iter()
            .find(|g| g.index == gpu_index)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown gpu_index"))?;
        let quota = Quota::default();
        let dev = gpu.ctl.client_open_owned(
            frescod_jid,
            Some(frescod_uid),
            CLIENT_COMPOSITOR,
            100,
            quota,
        )?;
        Ok((
            dev.into_owned_fd(),
            gpu.info.proven_isolation,
            gpu.info.isa_name.clone(),
        ))
    }

    /// Mint a standard non-`CRITICAL` app `device_fd` on a proven GPU.
    /// Caller MUST immediately pass via `SCM_RIGHTS` and drop the returned `OwnedFd`.
    pub fn mint_app_client(
        &self,
        gpu_index: u32,
        jail_id: i32,
        owner_uid: u32,
        allow_user_queues: bool,
    ) -> io::Result<OwnedFd> {
        let now_ns = monotonic_ns();
        if self.is_banned(jail_id, owner_uid, now_ns) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "jail/uid under active GPU reset ban",
            ));
        }
        let gpu = self
            .gpus
            .iter()
            .find(|g| g.index == gpu_index)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown gpu_index"))?;
        if !gpu.info.proven_isolation {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "GPU is not on PROVEN_GPUS isolation allowlist",
            ));
        }
        let flags = if allow_user_queues && gpu.info.vram_bytes > (2u64 << 30) {
            CLIENT_ALLOW_USER_QUEUES
        } else {
            0
        };
        let quota = default_app_quota(gpu.info.vram_bytes);
        let dev = gpu
            .ctl
            .client_open_owned(jail_id, Some(owner_uid), flags, 100, quota)?;
        debug!(
            "gpu-brokerd: uid {owner_uid}: client minted for jail {jail_id} on gpu{gpu_index} ({} bytes, {} queues, {} address spaces)",
            quota.system_bytes, quota.max_queues, quota.max_vms
        );
        Ok(dev.into_owned_fd())
    }

    /// Transitional F6 minting on behalf of `frescod` (never sets
    /// `CLIENT_COMPOSITOR`, capped at `<= 4` active contexts per uid; spec §3.2.3).
    /// Reconciles against kernel `ENUM_USAGE` so closed F6 clients free their
    /// quota slots immediately rather than leaking until broker restart (H6).
    pub fn mint_f6_client(&self, app_jid: i32, app_uid: u32) -> io::Result<(OwnedFd, u32, String)> {
        let live_for_uid: u32 = self
            .enum_all_usage()
            .into_iter()
            .filter(|e| e.owner_uid == app_uid)
            .map(|e| e.active_queues.max(1))
            .sum();
        {
            let mut counts = self.f6_counts.lock().unwrap_or_else(|e| e.into_inner());
            let entry = counts.entry(app_uid).or_insert(0);
            // Reconcile downward when kernel reports fewer live entries for `app_uid`.
            if live_for_uid < *entry {
                *entry = live_for_uid;
            }
            if *entry >= 4 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "per-uid F6 GPU context cap (4) reached",
                ));
            }
            *entry += 1;
        }
        let Some(gpu_index) = self.choose_for_app(GpuPreference::Auto, false, ThermalTier::Nominal) else {
            let mut counts = self.f6_counts.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = counts.get_mut(&app_uid) {
                *c = c.saturating_sub(1);
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no isolation-proven GPU available",
            ));
        };
        match self.mint_app_client(gpu_index, app_jid, app_uid, false) {
            Ok(fd) => {
                let isa = self.isa_name(gpu_index).unwrap_or("unknown").to_string();
                Ok((fd, gpu_index, isa))
            }
            Err(e) => {
                let mut counts = self.f6_counts.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(c) = counts.get_mut(&app_uid) {
                    *c = c.saturating_sub(1);
                }
                Err(e)
            }
        }
    }

    /// Apply `FocusLease` scheduling tiers (`SCHED_JAIL` + `RESP_LEASE`) across
    /// all attached GPUs. Never touches `frescod_jid`. Logs every kernel failure
    /// rather than silently discarding it (Finding 8).
    pub fn apply_focus_tiers(
        &self,
        frescod_jid: Option<i32>,
        u0_jids: &[i32],
        u1_jids: &[i32],
        u2_jids: &[i32],
        ttl_ms: u32,
    ) {
        for g in &self.gpus {
            if let Err(e) = g.ctl.acquire_resp_lease(ttl_ms) {
                warn!(
                    "gpu-brokerd: gpu{} acquire_resp_lease({ttl_ms}ms) failed: {e}",
                    g.index
                );
            }
            for &jid in u0_jids {
                if Some(jid) == frescod_jid || jid <= 0 {
                    continue;
                }
                if let Err(e) = g.ctl.sched_jail(jid, PRIORITY_HIGH, 4096, ttl_ms, false) {
                    warn!("gpu-brokerd: gpu{} sched_jail(u0 jid={jid}) failed: {e}", g.index);
                }
            }
            for &jid in u1_jids {
                if Some(jid) == frescod_jid || jid <= 0 {
                    continue;
                }
                if let Err(e) = g.ctl.sched_jail(jid, PRIORITY_NORMAL, 1024, ttl_ms, false) {
                    warn!("gpu-brokerd: gpu{} sched_jail(u1 jid={jid}) failed: {e}", g.index);
                }
            }
            for &jid in u2_jids {
                if Some(jid) == frescod_jid || jid <= 0 {
                    continue;
                }
                if let Err(e) = g.ctl.sched_jail(jid, PRIORITY_LOW, 64, ttl_ms, true) {
                    warn!("gpu-brokerd: gpu{} sched_jail(u2 jid={jid}) failed: {e}", g.index);
                }
            }
        }
    }

    /// Release all `SCHED_JAIL` overrides for `jids` and drop `RESP_LEASE`.
    pub fn release_focus_tiers(&self, jids: &[i32]) {
        for g in &self.gpus {
            if let Err(e) = g.ctl.release_resp_lease() {
                if e.raw_os_error() != Some(libc::ENOENT) {
                    warn!("gpu-brokerd: gpu{} release_resp_lease failed: {e}", g.index);
                }
            }
            for &jid in jids {
                if jid > 0 {
                    if let Err(e) = g.ctl.release_sched_jail(jid) {
                        if e.raw_os_error() != Some(libc::ENOENT) {
                            warn!(
                                "gpu-brokerd: gpu{} release_sched_jail(jid={jid}) failed: {e}",
                                g.index
                            );
                        }
                    }
                }
            }
        }
    }

    /// Apply a soft `SET_QUOTA` cap from `memfed` / `memoryd` (never kills live mappings).
    pub fn set_jail_quota(&self, jail_id: i32, system_bytes_cap: u64, vram_bytes_cap: u64) -> io::Result<()> {
        let mut last_err = None;
        for g in &self.gpus {
            let q = Quota {
                vram_bytes: vram_bytes_cap,
                system_bytes: system_bytes_cap,
                ..Default::default()
            };
            if let Err(e) = g.ctl.set_quota(jail_id, q) {
                if e.raw_os_error() != Some(libc::ENOENT) {
                    warn!("gpu-brokerd: gpu{} set_quota(jid={jail_id}) failed: {e}", g.index);
                    last_err = Some(e);
                }
            }
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Trigger per-jail discrete VRAM eviction (`ATRIUM_GPU_IOC_VRAM_EVICT_JAIL`, `'A'`, 99).
    /// Reports actual freed bytes, whether all GPUs returned `EOPNOTSUPP`, and any hard error.
    pub fn evict_jail_vram(&self, jail_id: i32, target_bytes: u64) -> EvictOutcome {
        if self.gpus.is_empty() {
            return EvictOutcome {
                freed_bytes: 0,
                unsupported: true,
                had_error: false,
            };
        }
        let mut freed = 0u64;
        let mut supported_any = false;
        let mut had_error = false;
        for g in &self.gpus {
            match g.ctl.vram_evict_jail(PRIORITY_LOW, target_bytes, jail_id) {
                Ok(stats) => {
                    supported_any = true;
                    freed = freed.saturating_add(stats.freed_bytes);
                }
                Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                    warn!(
                        "gpu-brokerd: gpu{} vram_evict_jail(jid={jail_id}) unsupported (EOPNOTSUPP)",
                        g.index
                    );
                }
                Err(e) => {
                    supported_any = true;
                    had_error = true;
                    warn!(
                        "gpu-brokerd: gpu{} vram_evict_jail(jid={jail_id}) failed: {e}",
                        g.index
                    );
                }
            }
        }
        EvictOutcome {
            freed_bytes: freed,
            unsupported: !supported_any,
            had_error,
        }
    }

    /// Aggregate `ENUM_USAGE` across all attached GPUs by `jail_id`.
    pub fn enum_all_usage(&self) -> Vec<UsageEntry> {
        let mut by_jail: HashMap<i32, UsageEntry> = HashMap::new();
        for g in &self.gpus {
            let Ok(list) = g.ctl.enum_usage() else {
                continue;
            };
            for e in list {
                let slot = by_jail.entry(e.jail_id).or_insert(UsageEntry {
                    jail_id: e.jail_id,
                    owner_uid: e.owner_uid,
                    ..Default::default()
                });
                slot.vram_bytes = slot.vram_bytes.saturating_add(e.vram_bytes);
                slot.system_bytes = slot.system_bytes.saturating_add(e.system_bytes);
                slot.pinned_bytes = slot.pinned_bytes.saturating_add(e.pinned_bytes);
                slot.reclaimable_bytes = slot.reclaimable_bytes.saturating_add(e.reclaimable_bytes);
                slot.active_queues = slot.active_queues.saturating_add(e.active_queues);
                slot.ban_until_monotonic_ns = slot
                    .ban_until_monotonic_ns
                    .max(e.ban_until_monotonic_ns);
            }
        }
        by_jail.into_values().collect()
    }

    /// Poll ABI v3 `QUERY_TELEMETRY` (`'A', 88`) across all attached GPUs and return
    /// the worst (highest) `ThermalTier`. Returns `None` if no attached GPU implements
    /// `'A', 88` yet.
    pub fn poll_thermal_tier(&self) -> Option<ThermalTier> {
        let mut worst: Option<ThermalTier> = None;
        for g in &self.gpus {
            if let Ok(t) = g.ctl.query_telemetry() {
                let tier = thermal_tier_from_abi(t.out_thermal_tier);
                worst = Some(match worst {
                    Some(prev) => prev.max(tier),
                    None => tier,
                });
            }
        }
        worst
    }
}

/// Convert raw ABI v3 `ATRIUM_GPU_THERMAL_*` (`0..=3`) to [`ThermalTier`],
/// saturating unknown higher values to [`ThermalTier::Critical`] (fail-safe).
pub fn thermal_tier_from_abi(raw: u32) -> ThermalTier {
    match raw {
        0 => ThermalTier::Nominal,
        1 => ThermalTier::Warm,
        2 => ThermalTier::Throttling,
        _ => ThermalTier::Critical,
    }
}

/// Monotonic uptime in nanoseconds (matches kernel `getnanouptime`).
pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    #[cfg(target_os = "freebsd")]
    let clk = libc::CLOCK_UPTIME;
    #[cfg(not(target_os = "freebsd"))]
    let clk = libc::CLOCK_MONOTONIC;
    // SAFETY: `ts` is a valid mutable `libc::timespec`.
    if unsafe { libc::clock_gettime(clk, &mut ts) } == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconciled_ban_persists_until_expiry() {
        let mgr = GpuManager::empty_for_test();
        let now = 100_000_000_000u64;
        mgr.record_ban(42, 1001, now + 60_000_000_000);
        assert!(mgr.is_banned(42, 1001, now + 10_000_000_000));
        assert!(mgr.is_banned(99, 1001, now + 10_000_000_000)); // uid ban survives jail recreate
        assert!(!mgr.is_banned(42, 1001, now + 60_000_000_001));
    }

    #[test]
    fn thermal_tier_abi_mapping_saturates_fail_safe() {
        assert_eq!(thermal_tier_from_abi(0), ThermalTier::Nominal);
        assert_eq!(thermal_tier_from_abi(1), ThermalTier::Warm);
        assert_eq!(thermal_tier_from_abi(2), ThermalTier::Throttling);
        assert_eq!(thermal_tier_from_abi(3), ThermalTier::Critical);
        assert_eq!(thermal_tier_from_abi(99), ThermalTier::Critical);
    }
}
