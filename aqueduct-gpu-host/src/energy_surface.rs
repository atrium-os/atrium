//! Read-only kernel energy surface and host hardware profile auto-probing
//! (`docs/spec/energy-policy.md`, `docs/spec/power-and-sleep.md` Decision D4).
//!
//! Replaces static `CpuProfile::apple_m4_max()` / `DeviceProfile::uma_apple_m4_max()`
//! / `RouteMode::Perf` defaults with:
//! 1. Pure, deterministic mappers from kernel `power_policy` (`0..=10`) and
//!    GPU silicon telemetry (`gfx_holds`, `gfx_busy_pct`, `gfx_mhz`) to
//!    [`RouteMode`] and [`GpuPowerState`].
//! 2. An injectable [`EnergySurface`] trait plus [`SysctlEnergySurface`] reading
//!    FreeBSD's `kern.sched.effective_power_policy` (fallback
//!    `kern.sched.power_policy`) and `dev.atrium_gpu_amd_pci.0.power.*`.
//! 3. Host CPU and GPU profile auto-detection from OS topology/frequency/GPU
//!    capabilities without hardcoding a specific workstation CPU/GPU model.

use aqueduct_gpu::backends::{BackendId, GpuVendor};

use crate::cost_model::{DeviceProfile, HostVisible, ScanoutDomain, Topology};
use crate::router::{CpuProfile, GpuPowerModel, GpuPowerState, RouteMode};

/// Point-in-time read-only sample of system energy intent and GPU residency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnergySnapshot {
    /// Active system-wide routing mode mapped from kernel `power_policy`.
    pub mode: RouteMode,
    /// Live GPU compute residency observed from silicon telemetry, if present.
    pub live_gpu_state: Option<GpuPowerState>,
}

/// Source of slow, read-only system energy signals (`energy-policy.md`).
pub trait EnergySurface: Send + Sync {
    /// Sample the current policy mode and optional live GPU residency state.
    ///
    /// Returns `None` when the host does not publish a kernel energy surface.
    fn sample(&self) -> Option<EnergySnapshot>;
}

/// Map Atrium's `kern.sched.{effective_,}power_policy` (`0..=10`) to [`RouteMode`].
pub fn route_mode_from_power_policy(policy: u32) -> RouteMode {
    match policy {
        0..=2 => RouteMode::Battery,
        3..=7 => RouteMode::Balanced,
        _ => RouteMode::Perf,
    }
}

/// Derive observed [`GpuPowerState`] from silicon telemetry counters.
///
/// Returns `None` when all three metrics are absent (e.g., virtual/moltenvk/software
/// backends without `dev.atrium_gpu_amd_pci.0.power.*`), `Some(Active)` when any
/// counter is non-zero, and `Some(Asleep)` when at least one metric reads `0` and
/// none are non-zero.
pub fn gpu_state_from_telemetry(
    gfx_holds: Option<u32>,
    gfx_busy_pct: Option<u32>,
    gfx_mhz: Option<u32>,
) -> Option<GpuPowerState> {
    if gfx_holds.is_none() && gfx_busy_pct.is_none() && gfx_mhz.is_none() {
        return None;
    }
    let active = [gfx_holds, gfx_busy_pct, gfx_mhz]
        .into_iter()
        .flatten()
        .any(|v| v > 0);
    if active {
        Some(GpuPowerState::Active)
    } else {
        Some(GpuPowerState::Asleep)
    }
}

/// Production [`EnergySurface`] reading FreeBSD kernel sysctls.
#[derive(Debug, Default, Clone, Copy)]
pub struct SysctlEnergySurface {
    _private: (),
}

impl SysctlEnergySurface {
    /// Construct a handle to the host kernel's read-only sysctl energy surface.
    pub fn system() -> Self {
        Self { _private: () }
    }
}

#[cfg(target_os = "freebsd")]
fn read_sysctl_u32(name: &str) -> Option<u32> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut raw: [u8; 8] = [0; 8];
    let mut len: usize = raw.len();
    // SAFETY: `cname` is NUL-terminated and `raw` / `len` point to valid
    // stack storage for the synchronous `sysctlbyname` read.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            raw.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    match len {
        4 => {
            let signed = i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
            u32::try_from(signed.max(0)).ok()
        }
        8 => {
            let val = u64::from_ne_bytes(raw);
            u32::try_from(val.min(u32::MAX as u64)).ok()
        }
        _ => None,
    }
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
#[allow(dead_code)]
fn read_sysctl_u64(name: &str) -> Option<u64> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut val: u64 = 0;
    let mut len: usize = std::mem::size_of::<u64>();
    // SAFETY: `cname` is NUL-terminated and `val` / `len` point to valid
    // stack storage for the synchronous `sysctlbyname` read.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            (&mut val as *mut u64).cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && len == std::mem::size_of::<u64>() {
        Some(val)
    } else {
        None
    }
}

#[cfg(target_os = "freebsd")]
fn read_sysctl_string(name: &str) -> Option<String> {
    const MAX_SYSCTL_STR: usize = 2048;
    let cname = std::ffi::CString::new(name).ok()?;
    let mut len: usize = 0;
    // SAFETY: query byte length with `oldp = NULL`.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 || len > MAX_SYSCTL_STR {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` is allocated to the probed bounded length `len <= MAX_SYSCTL_STR`.
    let rc2 = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc2 != 0 || len > buf.len() {
        return None;
    }
    buf.truncate(len);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

impl EnergySurface for SysctlEnergySurface {
    fn sample(&self) -> Option<EnergySnapshot> {
        #[cfg(target_os = "freebsd")]
        {
            let policy = read_sysctl_u32("kern.sched.effective_power_policy")
                .or_else(|| read_sysctl_u32("kern.sched.power_policy"))?;
            let gfx_holds = read_sysctl_u32("dev.atrium_gpu_amd_pci.0.power.gfx_holds");
            let gfx_busy_pct = read_sysctl_u32("dev.atrium_gpu_amd_pci.0.power.gfx_busy_pct");
            let gfx_mhz = read_sysctl_u32("dev.atrium_gpu_amd_pci.0.power.gfx_mhz");
            Some(EnergySnapshot {
                mode: route_mode_from_power_policy(policy),
                live_gpu_state: gpu_state_from_telemetry(gfx_holds, gfx_busy_pct, gfx_mhz),
            })
        }
        #[cfg(not(target_os = "freebsd"))]
        {
            None
        }
    }
}

/// Optional hardware capabilities discovered from live GPU power sysctls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuTelemetryCaps {
    /// Maximum reported GFX engine clock in MHz.
    pub gfx_max_mhz: Option<u32>,
    /// Maximum reported memory controller (UCLK) clock in MHz.
    pub uclk_max_mhz: Option<u32>,
    /// Driver idle delay before GPU GfxOff entry, in milliseconds.
    pub gfxoff_delay_ms: Option<u32>,
    /// Firmware package power limit in Watts.
    pub power_limit_w: Option<u32>,
}

/// Build a bounded [`CpuProfile`] from probed core count, clock, and SIMD width.
pub fn cpu_profile_from_probe(
    cores: usize,
    max_freq_mhz: Option<u32>,
    simd_lanes: u32,
) -> CpuProfile {
    let clamped_cores = cores.clamp(1, 256) as f64;
    let clamped_mhz = max_freq_mhz.unwrap_or(3000).clamp(500, 8000) as f64;
    let clamped_lanes = simd_lanes.clamp(1, 16) as f64;
    // Rough memory-bandwidth floor scaling with core count, bounded in GB/s.
    let mem_bw = (clamped_cores * 24.0e9).clamp(32.0e9, 600.0e9);
    CpuProfile {
        name: "host-probed-cpu",
        cores: clamped_cores,
        simd_lanes: clamped_lanes,
        clock_hz: clamped_mhz * 1.0e6,
        mem_bw,
        pj_per_flop: 28.0,
        pj_per_byte: 12.0,
    }
}

/// Probe the local host CPU topology and max frequency to construct a [`CpuProfile`].
pub fn detect_cpu_profile() -> CpuProfile {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let simd_lanes = if cfg!(target_arch = "x86_64") {
        8
    } else {
        4
    };
    let max_freq_mhz = probe_cpu_max_freq_mhz();
    cpu_profile_from_probe(cores, max_freq_mhz, simd_lanes)
}

fn probe_cpu_max_freq_mhz() -> Option<u32> {
    #[cfg(target_os = "freebsd")]
    {
        if let Some(levels) = read_sysctl_string("dev.cpu.0.freq_levels") {
            let mut best: Option<u32> = None;
            for tok in levels.split_whitespace() {
                if let Some((mhz_s, _mw)) = tok.split_once('/') {
                    if let Ok(mhz) = mhz_s.parse::<u32>() {
                        if mhz > 0 {
                            best = Some(best.map_or(mhz, |cur| cur.max(mhz)));
                        }
                    }
                }
            }
            if best.is_some() {
                return best;
            }
        }
        return read_sysctl_u32("dev.cpu.0.freq");
    }
    #[cfg(target_os = "macos")]
    {
        let hz = read_sysctl_u64("hw.cpufrequency_max")
            .or_else(|| read_sysctl_u64("hw.cpufrequency"))?;
        let mhz = u32::try_from(hz / 1_000_000).ok()?;
        return (mhz > 0).then_some(mhz);
    }
    #[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
    {
        None
    }
}

/// Build a bounded [`DeviceProfile`] from the Tier-3 backend identity and
/// probed silicon power capabilities (with generic fallbacks when absent).
pub fn device_profile_from_probe(
    t3_identity: BackendId,
    caps: GpuTelemetryCaps,
) -> DeviceProfile {
    if t3_identity.vendor == GpuVendor::Amd || caps.gfx_max_mhz.is_some() {
        let mut prof = DeviceProfile::discrete_rdna3_pcie4x16();
        prof.name = "probed-discrete-amd";
        if let Some(gfx_mhz) = caps.gfx_max_mhz {
            prof.clock_hz = (gfx_mhz.clamp(300, 4500) as f64) * 1.0e6;
        }
        if let Some(uclk_mhz) = caps.uclk_max_mhz {
            let ratio = (uclk_mhz.clamp(200, 3000) as f64) / 1200.0;
            prof.mem_bw = (640.0e9 * ratio).clamp(128.0e9, 1280.0e9);
        }
        prof.topology = Topology::Discrete;
        prof.host_visible = HostVisible::Full;
        prof.scanout_domain = ScanoutDomain::Device;
        return prof;
    }

    if t3_identity.vendor == GpuVendor::Apple {
        return DeviceProfile::uma_apple_m4_max();
    }

    DeviceProfile {
        name: "probed-generic-uma",
        passthrough: false,
        topology: Topology::Unified,
        mem_bw: 120.0e9,
        mem_latency: 150.0e-9,
        host_link_bw: 0.0,
        host_link_lat: 0.0,
        host_visible: HostVisible::Full,
        pj_per_byte_link: 0.0,
        pj_per_byte_mem: 10.0,
        alu_lanes: 1024.0,
        clock_hz: 1.0e9,
        scanout_domain: ScanoutDomain::Host,
    }
}

/// Build a [`GpuPowerModel`] matching the device profile and probed capabilities.
pub fn gpu_power_model_from_probe(
    profile: &DeviceProfile,
    caps: GpuTelemetryCaps,
) -> GpuPowerModel {
    let base = if profile.topology == Topology::Discrete {
        GpuPowerModel::discrete_rdna3()
    } else {
        GpuPowerModel::apple_m4_max()
    };
    if let Some(delay_ms) = caps.gfxoff_delay_ms {
        let clamped_s = (delay_ms.clamp(20, 5000) as f64) / 1000.0;
        base.with_idle_timeout_s(clamped_s)
    } else {
        base
    }
}

/// Probe host GPU telemetry sysctls (when on FreeBSD) and synthesize a matched
/// `(`[`DeviceProfile`]`, `[`GpuPowerModel`]`)` pair for `t3_identity`.
pub fn detect_device_profile(t3_identity: BackendId) -> (DeviceProfile, GpuPowerModel) {
    let caps = probe_gpu_telemetry_caps();
    let profile = device_profile_from_probe(t3_identity, caps);
    let power = gpu_power_model_from_probe(&profile, caps);
    (profile, power)
}

fn probe_gpu_telemetry_caps() -> GpuTelemetryCaps {
    #[cfg(target_os = "freebsd")]
    {
        GpuTelemetryCaps {
            gfx_max_mhz: read_sysctl_u32("dev.atrium_gpu_amd_pci.0.power.gfx_max_mhz"),
            uclk_max_mhz: read_sysctl_u32("dev.atrium_gpu_amd_pci.0.power.uclk_max_mhz"),
            gfxoff_delay_ms: read_sysctl_u32("dev.atrium_gpu_amd_pci.0.power.gfxoff_delay_ms"),
            power_limit_w: read_sysctl_u32("dev.atrium_gpu_amd_pci.0.power.power_limit_w"),
        }
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        GpuTelemetryCaps::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_mode_maps_power_policy_bands() {
        assert_eq!(route_mode_from_power_policy(0), RouteMode::Battery);
        assert_eq!(route_mode_from_power_policy(2), RouteMode::Battery);
        assert_eq!(route_mode_from_power_policy(3), RouteMode::Balanced);
        assert_eq!(route_mode_from_power_policy(5), RouteMode::Balanced);
        assert_eq!(route_mode_from_power_policy(7), RouteMode::Balanced);
        assert_eq!(route_mode_from_power_policy(8), RouteMode::Perf);
        assert_eq!(route_mode_from_power_policy(10), RouteMode::Perf);
        assert_eq!(route_mode_from_power_policy(99), RouteMode::Perf);
    }

    #[test]
    fn gpu_state_maps_telemetry_safely() {
        assert_eq!(gpu_state_from_telemetry(None, None, None), None);
        assert_eq!(
            gpu_state_from_telemetry(Some(0), Some(0), Some(0)),
            Some(GpuPowerState::Asleep)
        );
        assert_eq!(
            gpu_state_from_telemetry(Some(0), None, None),
            Some(GpuPowerState::Asleep)
        );
        assert_eq!(
            gpu_state_from_telemetry(Some(1), Some(0), Some(0)),
            Some(GpuPowerState::Active)
        );
        assert_eq!(
            gpu_state_from_telemetry(Some(0), Some(15), Some(0)),
            Some(GpuPowerState::Active)
        );
        assert_eq!(
            gpu_state_from_telemetry(Some(0), Some(0), Some(1400)),
            Some(GpuPowerState::Active)
        );
    }

    #[test]
    fn cpu_profile_probe_clamps_bounds() {
        let low = cpu_profile_from_probe(0, Some(100), 0);
        assert_eq!(low.cores, 1.0);
        assert_eq!(low.simd_lanes, 1.0);
        assert_eq!(low.clock_hz, 500.0e6);

        let high = cpu_profile_from_probe(1024, Some(20_000), 64);
        assert_eq!(high.cores, 256.0);
        assert_eq!(high.simd_lanes, 16.0);
        assert_eq!(high.clock_hz, 8000.0e6);
    }

    #[test]
    fn device_profile_probe_handles_amd_apple_and_generic() {
        let amd_caps = GpuTelemetryCaps {
            gfx_max_mhz: Some(2600),
            uclk_max_mhz: Some(1200),
            gfxoff_delay_ms: Some(250),
            power_limit_w: Some(260),
        };
        let amd = device_profile_from_probe(BackendId::new(GpuVendor::Amd, 0x1201), amd_caps);
        assert_eq!(amd.topology, Topology::Discrete);
        assert_eq!(amd.scanout_domain, ScanoutDomain::Device);
        assert!((amd.clock_hz - 2.6e9).abs() < 1.0);
        assert_eq!(amd.name, "probed-discrete-amd");

        let amd_pm = gpu_power_model_from_probe(&amd, amd_caps);
        assert!((amd_pm.idle_timeout_s() - 0.25).abs() < 1e-6);

        let apple = device_profile_from_probe(
            BackendId::new(GpuVendor::Apple, 1),
            GpuTelemetryCaps::default(),
        );
        assert_eq!(apple.topology, Topology::Unified);
        assert_eq!(apple.name, "uma-apple-m4-max");

        let generic = device_profile_from_probe(
            BackendId::new(GpuVendor::Software, 0),
            GpuTelemetryCaps::default(),
        );
        assert_eq!(generic.topology, Topology::Unified);
        assert_eq!(generic.name, "probed-generic-uma");
    }
}
