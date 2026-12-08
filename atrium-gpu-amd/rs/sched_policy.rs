/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * sched_policy.rs — pure-Rust Game Mode Phase 3 GPU scheduling, priority-tier,
 * lease validation, and in-flight quota math (no kernel KPI so rs-host-tests
 * exercises the exact policy code that ships inside atrium_gpu_amd.ko).
 */

pub const PRIO_LOW: u32 = 0;
pub const PRIO_NORMAL: u32 = 1;
pub const PRIO_HIGH: u32 = 2;
pub const PRIO_CRITICAL: u32 = 3;
pub const PRIO_LEVELS: u32 = 4;

pub const QFLAG_USER_MODE: u32 = 0x1;
pub const QFLAG_EXPLICIT_PRIO: u32 = 0x2;
pub const QFLAG_LONG_RUNNING: u32 = 0x4;

pub const RESP_LEASE_MIN_MS: u32 = 5000;
pub const RESP_LEASE_MAX_MS: u32 = 10_000;
pub const RESP_LEASE_RELEASE: u32 = 0x1;

pub const SI_DEFAULT_MAX_INFLIGHT: u32 = 16;
pub const RESET_BUDGET_MAX_COUNT: u32 = 64;
pub const RESET_BUDGET_MAX_WINDOW_S: u32 = 86_400;

pub const ERR_EINVAL: i32 = 22;
pub const ERR_EPERM: i32 = 1;

/// Four-tier MES GPU priority classes (docs/spec/game-mode.md §6.1).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PriorityTier {
    Low = 0,
    Normal = 1,
    High = 2,
    Critical = 3,
}

impl PriorityTier {
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            PRIO_LOW => Some(Self::Low),
            PRIO_NORMAL => Some(Self::Normal),
            PRIO_HIGH => Some(Self::High),
            PRIO_CRITICAL => Some(Self::Critical),
            _ => None,
        }
    }

    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn requires_control_plane(self) -> bool {
        matches!(self, Self::High | Self::Critical)
    }

    pub const fn needs_cwsr(self) -> bool {
        matches!(self, Self::Low | Self::Normal)
    }
}

/// Hardware MES priority + process/gang quanta (100 ns units).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MesScheduleParams {
    pub mes_prio: u32,
    pub proc_quantum_100ns: u64,
    pub gang_quantum_100ns: u64,
}

/// Map a priority tier + normalized weight (`1..=10000`, `0` -> default `100`) to MES
/// hardware priority and process/gang quanta per game-mode.md §6.1.
pub const fn mes_params_for(tier: PriorityTier, raw_weight: u32) -> MesScheduleParams {
    let w = if raw_weight == 0 {
        100u64
    } else if raw_weight > 10_000 {
        10_000u64
    } else {
        raw_weight as u64
    };
    match tier {
        PriorityTier::Low => {
            // Short 1–2 ms quantum for occluded background queues.
            let q = (20_000u64 * w) / 100;
            let pq = if q < 10_000 {
                10_000
            } else if q > 20_000 {
                20_000
            } else {
                q
            };
            MesScheduleParams {
                mes_prio: 0, // MES_PRIORITY_LEVEL_LOW
                proc_quantum_100ns: pq,
                gang_quantum_100ns: 10_000, // 1 ms
            }
        }
        PriorityTier::Normal => {
            // Default 10 ms process quantum scaled by weight inside 2..15 ms.
            let q = (100_000u64 * w) / 100;
            let pq = if q < 20_000 {
                20_000
            } else if q > 150_000 {
                150_000
            } else {
                q
            };
            MesScheduleParams {
                mes_prio: 1, // MES_PRIORITY_LEVEL_NORMAL
                proc_quantum_100ns: pq,
                gang_quantum_100ns: 10_000, // 1 ms
            }
        }
        PriorityTier::High => {
            // Generous 16–20 ms quantum for active Game Mode U0 queues.
            let q = (180_000u64 * w) / 100;
            let pq = if q < 160_000 {
                160_000
            } else if q > 200_000 {
                200_000
            } else {
                q
            };
            MesScheduleParams {
                mes_prio: 3, // MES_PRIORITY_LEVEL_HIGH
                proc_quantum_100ns: pq,
                gang_quantum_100ns: 20_000, // 2 ms
            }
        }
        PriorityTier::Critical => {
            // Highest/Realtime strictly reserved for frescod final composite/cursor queue.
            MesScheduleParams {
                mes_prio: 4, // MES_PRIORITY_LEVEL_REALTIME
                proc_quantum_100ns: 100_000, // 10 ms
                gang_quantum_100ns: 10_000,  // 1 ms
            }
        }
    }
}

/// Validate `QUEUE_CREATE` priority + flags and enforce unprivileged queue-tier limits.
pub const fn resolve_create_priority(
    raw_prio: u32,
    flags: u32,
    is_privileged: bool,
) -> Result<(PriorityTier, bool), i32> {
    let valid_flags = QFLAG_USER_MODE | QFLAG_EXPLICIT_PRIO | QFLAG_LONG_RUNNING;
    if flags & !valid_flags != 0 {
        return Err(ERR_EINVAL);
    }
    let Some(parsed) = PriorityTier::from_u32(raw_prio) else {
        return Err(ERR_EINVAL);
    };
    let long_running = flags & QFLAG_LONG_RUNNING != 0;
    let tier = if flags & QFLAG_EXPLICIT_PRIO != 0 {
        parsed
    } else if raw_prio == 0 {
        if long_running {
            PriorityTier::Low
        } else {
            PriorityTier::Normal
        }
    } else {
        parsed
    };
    if tier.requires_control_plane() && !is_privileged {
        return Err(ERR_EPERM);
    }
    // Long-running compute exemption trades off priority unless elevated by control plane.
    if long_running && !is_privileged && !matches!(tier, PriorityTier::Low) {
        return Err(ERR_EPERM);
    }
    Ok((tier, long_running))
}

/// Validate `SET_PRIORITY` on the control/sched node (`CRITICAL` is allowed here, `> 3` -> `EINVAL`).
pub const fn validate_control_priority(raw_prio: u64) -> Result<PriorityTier, i32> {
    if raw_prio > PRIO_CRITICAL as u64 {
        return Err(ERR_EINVAL);
    }
    match PriorityTier::from_u32(raw_prio as u32) {
        Some(t) => Ok(t),
        None => Err(ERR_EINVAL),
    }
}

/// Clamp `SET_WEIGHT` (`1..=10000`).
pub const fn validate_weight(raw_weight: u64) -> Result<u32, i32> {
    if raw_weight == 0 || raw_weight > 10_000 {
        return Err(ERR_EINVAL);
    }
    Ok(raw_weight as u32)
}

/// Validate `ATRIUM_GPU_IOC_RESP_LEASE` arguments (`None` = release, `Some(ttl_ms)` = acquire/renew).
pub const fn validate_resp_lease(flags: u32, ttl_ms: u32) -> Result<Option<u32>, i32> {
    match flags {
        0 => {
            if ttl_ms < RESP_LEASE_MIN_MS || ttl_ms > RESP_LEASE_MAX_MS {
                Err(ERR_EINVAL)
            } else {
                Ok(Some(ttl_ms))
            }
        }
        RESP_LEASE_RELEASE => {
            if ttl_ms != 0 {
                Err(ERR_EINVAL)
            } else {
                Ok(None)
            }
        }
        _ => Err(ERR_EINVAL),
    }
}

/// Effective silicon per-queue in-flight submission cap (`Gap 8`).
pub const fn effective_max_inflight(quota_max_inflight: u32, hw_max_pending: u32) -> u32 {
    if hw_max_pending == 0 {
        return 0;
    }
    if quota_max_inflight == 0 {
        if SI_DEFAULT_MAX_INFLIGHT < hw_max_pending {
            SI_DEFAULT_MAX_INFLIGHT
        } else {
            hw_max_pending
        }
    } else if quota_max_inflight > hw_max_pending {
        hw_max_pending
    } else {
        quota_max_inflight
    }
}

/// CWSR VRAM reservation size in bytes (Gap 3): only charge client VRAM quota
/// when silicon HW CWSR is actually armed (`cwsr_ready == true`) on a compute
/// queue at `Low` or `Normal` priority.
pub const fn cwsr_reserve_bytes(
    si: bool,
    gfx: bool,
    vram_bytes: u64,
    cwsr_ready: bool,
    tier: PriorityTier,
    cwsr_bytes: u64,
) -> u64 {
    if si && !gfx && vram_bytes != 0 && cwsr_ready && tier.needs_cwsr() {
        cwsr_bytes
    } else {
        0
    }
}

/// Validate `ATRIUM_GPU_IOC_VRAM_EVICT.max_priority`: only `PRIO_LOW` (Tier U2)
/// background contexts may be proactively evicted (`> CRITICAL` -> `EINVAL`,
/// `NORMAL`/`HIGH`/`CRITICAL` -> `EPERM`).
pub const fn validate_vram_evict_priority(max_prio: u32) -> Result<PriorityTier, i32> {
    if max_prio > PRIO_CRITICAL {
        return Err(ERR_EINVAL);
    }
    if max_prio > PRIO_LOW {
        return Err(ERR_EPERM);
    }
    Ok(PriorityTier::Low)
}

/// Decode and validate `ATRIUM_GPU_SCHED_RESET_BUDGET`: `(count << 32) | window_s`.
pub const fn validate_reset_budget(val: u64) -> Result<(u32, u32), i32> {
    let count = (val >> 32) as u32;
    let window_s = (val & 0xffff_ffff) as u32;
    if count == 0
        || window_s == 0
        || count > RESET_BUDGET_MAX_COUNT
        || window_s > RESET_BUDGET_MAX_WINDOW_S
    {
        return Err(ERR_EINVAL);
    }
    Ok((count, window_s))
}

/// Whether a silicon submit qualifies for transient deadline-window elevation
/// (`Normal` -> `High`, never promoting `Low` or exceeding `High`).
pub const fn should_deadline_boost(tier: PriorityTier, window_ns: u64, deadline_ns: u64) -> bool {
    matches!(tier, PriorityTier::Normal)
        && window_ns != 0
        && deadline_ns != 0
        && deadline_ns <= window_ns
}
