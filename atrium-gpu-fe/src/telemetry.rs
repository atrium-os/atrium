// Rate-limited, side-channel-scrubbed `QUERY_TELEMETRY` ('A', 88) and
// `CLOCK_CALIBRATE` ('A', 89).
//
// Normative spec: docs/spec/atrium-gpu-abi-v3.md §4.5.
// Side-channel invariants:
//   - Control node (`gpu-brokerd`) or `CLIENT_ALLOW_PERF` fd: SMU telemetry cached at >= 100 ms.
//   - Standard app `device_fd`: ONLY coarse 2-bit `out_thermal_tier`, own-jail `out_busy_ns`,
//     and `out_sample_ns` — BOTH quantized/cached at >= 1 s (<= 1 Hz); clocks, power,
//     temperature, and throttler bitmask are ALWAYS zeroed.

use alloc::collections::BTreeMap;

use super::abi::{
    AtriumGpuClockCalibrate, AtriumGpuTelemetryV3, Errno, ATRIUM_GPU_ENUM_USAGE_MAX,
    ATRIUM_GPU_THERMAL_CRITICAL,
};
use super::backend::{GpuHwBackend, HwTelemetry};
use super::sync::FeSx;

/// Control / ALLOW_PERF SMU polling cache floor (100 ms).
pub const CONTROL_TELEMETRY_CACHE_NS: u64 = 100_000_000;
/// App device_fd quantization window (1 s = <= 1 Hz).
pub const APP_TELEMETRY_QUANTUM_NS: u64 = 1_000_000_000;

#[derive(Debug, Default)]
struct TelemetryCacheInner {
    last_hw_ns: u64,
    last_hw: Option<HwTelemetry>,
    /// Per-jail quantized app snapshot `(bucket_ns, thermal_tier, busy_ns)`,
    /// bounded to `ATRIUM_GPU_ENUM_USAGE_MAX` entries under sleepable `FeSx`.
    app_buckets: BTreeMap<i32, (u64, u32, u64)>,
}

#[derive(Debug)]
pub struct TelemetryCache {
    inner: FeSx<TelemetryCacheInner>,
}

impl TelemetryCache {
    pub const fn new() -> Self {
        Self {
            inner: FeSx::new(TelemetryCacheInner {
                last_hw_ns: 0,
                last_hw: None,
                app_buckets: BTreeMap::new(),
            }),
        }
    }

    fn fetch_hw_cached<B: GpuHwBackend>(&self, hw: &B, now_ns: u64) -> Result<HwTelemetry, Errno> {
        {
            let inner = self.inner.read();
            if let Some(sample) = inner.last_hw {
                if now_ns.saturating_sub(inner.last_hw_ns) < CONTROL_TELEMETRY_CACHE_NS {
                    return Ok(sample);
                }
            }
        }
        // Call hardware backend with ZERO locks held.
        let mut fresh = hw.read_telemetry()?;
        if fresh.sample_ns == 0 {
            fresh.sample_ns = now_ns;
        }
        if fresh.thermal_tier > ATRIUM_GPU_THERMAL_CRITICAL {
            fresh.thermal_tier = ATRIUM_GPU_THERMAL_CRITICAL;
        }
        let mut inner = self.inner.write();
        inner.last_hw_ns = now_ns;
        inner.last_hw = Some(fresh);
        Ok(fresh)
    }

    /// Execute `QUERY_TELEMETRY` ('A', 88).
    /// - `privileged == true`: `control_fd` or `CLIENT_ALLOW_PERF` fd.
    /// - `privileged == false`: standard app `device_fd` (1 Hz quantized, scrubbed).
    pub fn query<B: GpuHwBackend>(
        &self,
        hw: &B,
        privileged: bool,
        jail_id: i32,
        jail_busy_ns: u64,
        device_busy_ns: u64,
    ) -> Result<AtriumGpuTelemetryV3, Errno> {
        let now_ns = hw.monotonic_ns();
        let sample = self.fetch_hw_cached(hw, now_ns)?;
        let sz = core::mem::size_of::<AtriumGpuTelemetryV3>() as u32;

        if privileged {
            let busy = if sample.device_busy_ns != 0 {
                sample.device_busy_ns
            } else {
                device_busy_ns
            };
            return Ok(AtriumGpuTelemetryV3 {
                struct_size: sz,
                flags: 0,
                out_sample_ns: sample.sample_ns,
                out_busy_ns: busy,
                out_thermal_tier: sample.thermal_tier,
                out_throttle_mask: sample.throttle_mask,
                out_gfx_mhz: sample.gfx_mhz,
                out_mem_mhz: sample.mem_mhz,
                out_power_mw: sample.power_mw,
                out_temp_edge_mc: sample.temp_edge_mc,
            });
        }

        // Standard app fd: quantize BOTH out_sample_ns and out_busy_ns to >= 1 s buckets
        // and scrub all high-resolution clock/power/temp/throttler fields.
        let bucket_ns = (now_ns / APP_TELEMETRY_QUANTUM_NS) * APP_TELEMETRY_QUANTUM_NS;
        let (out_sample_ns, out_thermal_tier, out_busy_ns) = {
            let mut inner = self.inner.write();
            match inner.app_buckets.get(&jail_id).copied() {
                Some((cached_bucket, cached_tier, cached_busy)) if cached_bucket == bucket_ns => {
                    (cached_bucket, cached_tier, cached_busy)
                }
                _ => {
                    if inner.app_buckets.len() >= ATRIUM_GPU_ENUM_USAGE_MAX {
                        inner.app_buckets.retain(|_, (b, _, _)| *b == bucket_ns);
                        if inner.app_buckets.len() >= ATRIUM_GPU_ENUM_USAGE_MAX {
                            if let Some(&evict_key) = inner.app_buckets.keys().next() {
                                inner.app_buckets.remove(&evict_key);
                            }
                        }
                    }
                    let entry = (bucket_ns, sample.thermal_tier, jail_busy_ns);
                    inner.app_buckets.insert(jail_id, entry);
                    entry
                }
            }
        };

        Ok(AtriumGpuTelemetryV3 {
            struct_size: sz,
            flags: 0,
            out_sample_ns,
            out_busy_ns,
            out_thermal_tier,
            out_throttle_mask: 0,
            out_gfx_mhz: 0,
            out_mem_mhz: 0,
            out_power_mw: 0,
            out_temp_edge_mc: 0,
        })
    }

    /// Execute `CLOCK_CALIBRATE` ('A', 89).
    pub fn calibrate_clock<B: GpuHwBackend>(hw: &B) -> Result<AtriumGpuClockCalibrate, Errno> {
        let sample = hw.calibrate_clock()?;
        Ok(AtriumGpuClockCalibrate {
            struct_size: core::mem::size_of::<AtriumGpuClockCalibrate>() as u32,
            flags: 0,
            out_gpu_timestamp: sample.gpu_timestamp,
            out_cpu_ns: sample.cpu_ns,
            out_max_deviation_ns: sample.max_deviation_ns,
        })
    }
}
