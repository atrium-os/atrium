/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * power.rs — the vendor-neutral half of GPU power management
 * (docs/spec/gpu-power-management.md §2–§4). Nothing here knows about AMD,
 * Intel or any firmware: a backend (AMD: the SMU generation tables in
 * smu.c + smu_metrics.rs) turns its controller's readings into `Telemetry`
 * and carries out `Levers`; this file owns what every backend must obey:
 *
 * - the telemetry record and its units, and the plausibility rules every
 *   backend's readings pass before anyone sees them;
 * - the posture/grant → lever mapping, clamped so a request can only ever
 *   lower a limit the firmware reported (rule 3);
 * - the idle check: a card that reads busy and hot while no work is queued
 *   is reported, because the 2026-11-12 R9700 run left one at its power
 *   limit with nothing running.
 */

/// A reading the backend's controller does not provide.
pub const UNKNOWN: u16 = 0xffff;

/// Throttle classes, vendor-neutral. A backend maps its own throttler ids
/// onto these; `Telemetry::vendor_throttle` keeps the raw ids for logs.
pub mod throttle {
    /// A temperature limit (die, hotspot, memory, VR, board).
    pub const THERMAL: u32 = 1 << 0;
    /// A power limit (PPT / PL1 / PL2 / TDP).
    pub const POWER: u32 = 1 << 1;
    /// A current limit (TDC / EDC / Iccmax).
    pub const CURRENT: u32 = 1 << 2;
    /// Anything else the firmware reports (reliability, voltage, ...).
    pub const OTHER: u32 = 1 << 3;
}

/// One telemetry sample, C layout (atrium_gpu_amd.h struct
/// atrium_gpu_power_telemetry). Units are in the names; UNKNOWN where the
/// controller has no such sensor.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Telemetry {
    pub edge_c: u16,
    pub hotspot_c: u16,
    pub mem_c: u16,
    pub vr_c: u16,
    /// Package (socket / GPU chip) power, averaged by the controller.
    pub power_w: u16,
    pub board_power_w: u16,
    /// The power limit the controller is enforcing now, UNKNOWN if not
    /// reported.
    pub power_limit_w: u16,
    pub fan_rpm: u16,
    pub fan_pct: u8,
    pub gfx_busy_pct: u8,
    pub gfx_target_mhz: u16,
    pub gfx_mhz: u16,
    pub mem_mhz: u16,
    /// `throttle::*` classes active in this sample.
    pub throttle: u32,
    /// The backend's own throttler ids that are active (bit n = id n).
    pub vendor_throttle: u32,
    /// The controller's sample counter, informational only (not every
    /// controller advances it per read).
    pub sample: u32,
    pub gfx_preds_mhz: u16,
    pub _pad1: u16,
}

impl Default for Telemetry {
    fn default() -> Self {
        Telemetry {
            edge_c: UNKNOWN,
            hotspot_c: UNKNOWN,
            mem_c: UNKNOWN,
            vr_c: UNKNOWN,
            power_w: UNKNOWN,
            board_power_w: UNKNOWN,
            power_limit_w: UNKNOWN,
            fan_rpm: UNKNOWN,
            fan_pct: 0xff,
            gfx_busy_pct: 0xff,
            gfx_target_mhz: UNKNOWN,
            gfx_mhz: UNKNOWN,
            mem_mhz: UNKNOWN,
            throttle: 0,
            vendor_throttle: 0,
            sample: 0,
            gfx_preds_mhz: UNKNOWN,
            _pad1: 0,
        }
    }
}

/// Which field failed the plausibility check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Edge,
    Hotspot,
    Mem,
    Vr,
    Power,
    PowerLimit,
    Fan,
    Busy,
    Clock,
}

pub const TEMP_MAX_C: u16 = 150;
pub const POWER_MAX_W: u16 = 1500;
pub const FAN_MAX_RPM: u16 = 10_000;
pub const CLK_MAX_MHZ: u16 = 10_000;

fn known(v: u16) -> bool {
    v != UNKNOWN
}

/// The rules every backend's sample passes before it is shown or used
/// (spec §4). A failure means a wrong layout or garbage: the sample is
/// dropped, never guessed at. Edge temperature is required: every discrete
/// GPU senses it, so a missing one means we are not reading the controller.
pub fn check(t: &Telemetry) -> Result<(), Field> {
    if !known(t.edge_c) || t.edge_c == 0 || t.edge_c > TEMP_MAX_C {
        return Err(Field::Edge);
    }
    if known(t.hotspot_c) && (t.hotspot_c == 0 || t.hotspot_c > TEMP_MAX_C || t.hotspot_c < t.edge_c) {
        return Err(Field::Hotspot);
    }
    if known(t.mem_c) && (t.mem_c == 0 || t.mem_c > TEMP_MAX_C) {
        return Err(Field::Mem);
    }
    if known(t.vr_c) && t.vr_c > TEMP_MAX_C {
        return Err(Field::Vr);
    }
    for p in [t.power_w, t.board_power_w] {
        if known(p) && p > POWER_MAX_W {
            return Err(Field::Power);
        }
    }
    if known(t.power_limit_w) && (t.power_limit_w == 0 || t.power_limit_w > POWER_MAX_W) {
        return Err(Field::PowerLimit);
    }
    if known(t.fan_rpm) && t.fan_rpm > FAN_MAX_RPM || t.fan_pct != 0xff && t.fan_pct > 100 {
        return Err(Field::Fan);
    }
    if t.gfx_busy_pct != 0xff && t.gfx_busy_pct > 100 {
        return Err(Field::Busy);
    }
    for c in [t.gfx_target_mhz, t.gfx_preds_mhz, t.gfx_mhz, t.mem_mhz] {
        if known(c) && c > CLK_MAX_MHZ {
            return Err(Field::Clock);
        }
    }
    Ok(())
}

/// Busy above this with no work queued means the card is not idling.
pub const IDLE_BUSY_MAX_PCT: u8 = 20;
/// Package power above this share of the enforced limit with no work queued
/// means the same (an idle discrete GPU sits far below a quarter of it).
pub const IDLE_POWER_MAX_PCT: u32 = 25;

/// Is the card working hard while the driver has no work queued? The driver
/// logs it and raises a note; it does not try to fight the firmware.
pub fn idle_suspicious(t: &Telemetry) -> bool {
    let busy = t.gfx_busy_pct != 0xff && t.gfx_busy_pct > IDLE_BUSY_MAX_PCT;
    let power = known(t.power_w)
        && known(t.power_limit_w)
        && (t.power_w as u32) * 100 > (t.power_limit_w as u32) * IDLE_POWER_MAX_PCT;
    busy || power || t.throttle & (throttle::POWER | throttle::CURRENT) != 0
}

/// What the controller reported as the envelope, read once at start.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub cap_min_w: u32,
    pub cap_default_w: u32,
    /// The default maximum gfx clock (the controller's top DPM level).
    pub gfx_max_mhz: u32,
}

/// Idle policy request.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Idle {
    /// The firmware may power the graphics core off when idle (default).
    Allowed = 0,
    /// Held on only while work is queued (posture performance).
    HeldWhileQueued = 1,
}

/// Workload profile, vendor-neutral; a backend maps it to its own
/// (AMD: SetWorkloadMask bits).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    PowerSaving = 0,
    Default = 1,
    Active3dCompute = 2,
}

/// Default and upper bound for bounded GfxOff release hysteresis (ms).
pub const GFXOFF_DELAY_DEFAULT_MS: u32 = 250;
pub const GFXOFF_DELAY_MAX_MS: u32 = 1000;

/// Clamp user/policy GfxOff release hysteresis into the safe envelope.
pub const fn clamp_gfxoff_delay_ms(ms: u32) -> u32 {
    if ms > GFXOFF_DELAY_MAX_MS {
        GFXOFF_DELAY_MAX_MS
    } else {
        ms
    }
}

/// Default and upper bound for SyncObj hardware-fence adaptive wait spin (us).
pub const SYNCOBJ_SPIN_DEFAULT_US: u32 = 250;
pub const SYNCOBJ_SPIN_MAX_US: u32 = 500;

/// Clamp SyncObj adaptive spin window strictly into `[0, 500]` microseconds.
pub const fn clamp_syncobj_spin_us(us: i32) -> u32 {
    if us <= 0 {
        0
    } else if (us as u32) > SYNCOBJ_SPIN_MAX_US {
        SYNCOBJ_SPIN_MAX_US
    } else {
        us as u32
    }
}

/// Map a neutral workload profile to SMU 14.0.x `SetWorkloadMask` bits
/// (MIT `smu14_driver_if_v14_0.h`: DEFAULT=0, FULL_SCREEN_3D=1, POWER_SAVING=2, COMPUTE=5).
/// SMU 14.0.3 boosts compute, graphics, and RT cleanly under `COMPUTE` (`0x20`);
/// ORing `FULL_SCREEN_3D` keeps conservative 3D DPM heuristics active.
pub const fn workload_mask_smu14(profile: Profile) -> u32 {
    match profile {
        Profile::PowerSaving => 1 << 2,
        Profile::Default => 1 << 0,
        Profile::Active3dCompute => 1 << 5,
    }
}

/// The requests a backend carries out. Every value is inside `Limits`, and
/// never above the controller's default (rule 3).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Levers {
    pub cap_w: u32,
    pub gfx_soft_max_mhz: u32,
    pub idle: Idle,
    pub profile: Profile,
}

/// Map a posture (0 powersave .. 10 performance, atrium-power-posture.md)
/// and the energy federation's grant (W, 0 = none given) to levers.
pub fn plan(posture: u32, grant_w: u32, l: &Limits) -> Levers {
    let floor = l.cap_min_w.min(l.cap_default_w);
    let want = if grant_w == 0 { l.cap_default_w } else { grant_w };
    let cap_w = want.clamp(floor, l.cap_default_w);
    let (soft, idle, profile) = match posture {
        0..=2 => (l.gfx_max_mhz * 7 / 10, Idle::Allowed, Profile::PowerSaving),
        3..=7 => (l.gfx_max_mhz, Idle::Allowed, Profile::Default),
        _ => (l.gfx_max_mhz, Idle::HeldWhileQueued, Profile::Active3dCompute),
    };
    Levers { cap_w, gfx_soft_max_mhz: soft, idle, profile }
}

/// Clamp a requested active DPM soft-min floor strictly into `[min_mhz, max_mhz]`
/// (`0` keeps firmware automatic floor; invalid bounds return `0`).
pub const fn clamp_soft_min_mhz(want: u32, min_mhz: u32, max_mhz: u32) -> u32 {
    if want == 0 || max_mhz == 0 || min_mhz > max_mhz {
        0
    } else if want < min_mhz {
        min_mhz
    } else if want > max_mhz {
        max_mhz
    } else {
        want
    }
}

/// The levers a backend restores on stop, detach or a thermal event: the
/// controller's own defaults (rule 6).
pub fn defaults(l: &Limits) -> Levers {
    Levers { cap_w: l.cap_default_w, gfx_soft_max_mhz: l.gfx_max_mhz, idle: Idle::Allowed, profile: Profile::Default }
}

/// Minimum time between two cap changes, and the smallest step worth one.
pub const CAP_MIN_INTERVAL_MS: u64 = 1000;
pub const CAP_HYSTERESIS_W: u32 = 5;

/// Should the cap move from `cur` to `want` now? Defaults always go through
/// (a restore is never delayed).
pub fn cap_change(cur: u32, want: u32, since_last_ms: u64, l: &Limits) -> bool {
    if want == cur {
        return false;
    }
    if want == l.cap_default_w {
        return true;
    }
    since_last_ms >= CAP_MIN_INTERVAL_MS && want.abs_diff(cur) >= CAP_HYSTERESIS_W
}

/// Thermal trip threshold on R9700 / SMU 14.0.x (matches `SI_HOT_C` in `smu.c`).
pub const SI_HOT_C: u16 = 95;
/// Submission-inactivity drop threshold (ms) decoupled from open-VM `gfx_holds` (game-mode.md §6.4).
pub const SUBMIT_INACTIVITY_MS: u32 = 2000;

/// Inputs to the driver-internal adaptive SMU clock/workload policy (C layout matches
/// `struct atrium_gpu_adaptive_input` in `atrium_gpu_amd.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdaptiveInput {
    pub lease_active: u32,
    pub throttle_mask: u32,
    pub dpm_min_mhz: u32,
    pub dpm_max_mhz: u32,
    pub cfg_soft_min_mhz: u32,
    pub since_submit_ms: u32,
    pub in_flight_depth: u32,
    pub energy_cap_limited: u32,
    pub hotspot_c: u16,
    pub gfx_busy_pct: u8,
    pub _pad: u8,
}

/// Outputs from the driver-internal adaptive SMU clock/workload policy (C layout matches
/// `struct atrium_gpu_adaptive_output` in `atrium_gpu_amd.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveOutput {
    pub workload_mask: u32,
    pub soft_min_mhz: u32,
    pub allow_gfxoff: u32,
    pub demanding: u32,
}

/// Compute the demand-adaptive workload mask (`COMPUTE = 0x20` alone, never `FULL_SCREEN_3D = 0x02`),
/// bounded DPM soft-min floor inside `[dpm_min_mhz, dpm_max_mhz]`, and `AllowGfxOff` policy.
///
/// Safety invariants (game-mode.md §6.4):
/// - Thermal (`hotspot_c >= SI_HOT_C`), PPT/current throttle, or binding `energy_cap_limited`
///   unconditionally drop to `dpm_min_mhz`, `DEFAULT (0x01)`, and `allow_gfxoff = 1`.
/// - Missing/expired lease or `since_submit_ms >= 2000` drop cleanly regardless of open-VM holds.
/// - Light 2D demand keeps `soft_min_mhz == dpm_min_mhz` with `COMPUTE (0x20)`.
pub fn adaptive_step(input: &AdaptiveInput) -> AdaptiveOutput {
    let default_wl = workload_mask_smu14(Profile::Default);
    let min = input.dpm_min_mhz;
    let max = input.dpm_max_mhz;
    let valid_bounds = min != 0 && max >= min;

    let hot = input.hotspot_c != UNKNOWN && input.hotspot_c >= SI_HOT_C;
    let hw_throttled =
        input.throttle_mask & (throttle::THERMAL | throttle::POWER | throttle::CURRENT) != 0;
    let throttled = hot || hw_throttled || input.energy_cap_limited != 0;
    let active = input.lease_active != 0 && input.since_submit_ms < SUBMIT_INACTIVITY_MS && !throttled;

    if !active {
        return AdaptiveOutput {
            workload_mask: default_wl,
            soft_min_mhz: if valid_bounds { min } else { 0 },
            allow_gfxoff: 1,
            demanding: 0,
        };
    }

    let demanding =
        input.in_flight_depth >= 2 || (input.gfx_busy_pct != 0xff && input.gfx_busy_pct >= 50);
    let soft_min_mhz = if !valid_bounds {
        0
    } else if !demanding {
        min
    } else {
        let stepped = min + ((max - min) * 2) / 3;
        let capped = if input.cfg_soft_min_mhz >= min && input.cfg_soft_min_mhz <= max {
            stepped.min(input.cfg_soft_min_mhz)
        } else {
            stepped
        };
        clamp_soft_min_mhz(capped, min, max)
    };

    AdaptiveOutput {
        workload_mask: workload_mask_smu14(Profile::Active3dCompute),
        soft_min_mhz,
        allow_gfxoff: 0,
        demanding: demanding as u32,
    }
}
