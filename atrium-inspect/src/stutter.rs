//! Stutter-attribution telemetry model, classifier, and formatters
//! (`docs/spec/game-mode.md` §10).
//!
//! Combines signals from:
//! - Compositor frame timing (`frescod/src/frame_stats.rs`: fps, p50/p95/p99.9, missed vblanks)
//! - Laminar scheduler (`LAMIOC_STATS`: deadline misses, CBS overruns, runqueue waits, `effective_power_policy`)
//! - Memory pressure (`kern.pressure.memory`: `some_avg10`, `full_avg10`, `full_delta_ns`, `nstalled`)
//! - GPU telemetry (`dev.atrium_gpu_amd_pci.N.power.*`: `gfx_busy_pct`, `gfx_mhz`, `throttle`, preemption wait)
//! - Storage RCTL I/O waits (`readbps`/`writebps`/`iops` throttling + I/O wait)
//!
//! Explicitly distinguishes **preventable contention** (CPU runqueue wait, Laminar
//! deadline/CBS faults, GPU preemption stalls, memory reclaim, RCTL I/O wait,
//! thermal/power throttling) from **GPU-bound workload saturation**
//! (`gfx_busy_pct >= 95%` with zero preemption/reclaim/CPU/I/O contention).

use serde::{Deserialize, Serialize};

pub const MAX_TELEMETRY_BYTES: usize = 16 * 1024;
pub const MAX_TELEMETRY_LINES: usize = 256;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameStatsSample {
    pub frames_per_sec: f32,
    pub frame_p50_ms: f32,
    pub frame_p95_ms: f32,
    pub frame_p99_9_ms: f32,
    pub max_gap_ms: f32,
    pub target_period_us: u64,
    pub missed_vblanks: u64,
    pub total_vblanks: u64,
}

impl FrameStatsSample {
    /// Compute percentile latencies cleanly from raw frame interval/gap samples (ms).
    pub fn from_frame_gaps_ms(
        target_period_us: u64,
        frames_per_sec: f32,
        missed_vblanks: u64,
        total_vblanks: u64,
        gaps_ms: &[f32],
    ) -> Self {
        let mut clean: Vec<f32> = gaps_ms
            .iter()
            .copied()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .collect();
        clean.sort_by(|a, b| a.total_cmp(b));
        let pct = |q: f32| -> f32 {
            if clean.is_empty() {
                return 0.0;
            }
            let max_idx = clean.len().saturating_sub(1);
            let idx = ((max_idx as f32) * q).round().clamp(0.0, max_idx as f32) as usize;
            clean[idx]
        };
        Self {
            frames_per_sec: if frames_per_sec.is_finite() && frames_per_sec >= 0.0 {
                frames_per_sec
            } else {
                0.0
            },
            frame_p50_ms: pct(0.50),
            frame_p95_ms: pct(0.95),
            frame_p99_9_ms: pct(0.999),
            max_gap_ms: clean.last().copied().unwrap_or(0.0),
            target_period_us,
            missed_vblanks,
            total_vblanks,
        }
    }

    pub fn target_period_ms(&self) -> f32 {
        (self.target_period_us as f32) / 1000.0
    }

    pub fn missed_vblank_pct(&self) -> f32 {
        if self.total_vblanks == 0 {
            0.0
        } else {
            (self.missed_vblanks as f32) * 100.0 / (self.total_vblanks as f32)
        }
    }

    pub fn pacing_degraded(&self) -> bool {
        if self.target_period_us == 0 {
            return self.missed_vblanks > 0;
        }
        let target = self.target_period_ms();
        self.frame_p99_9_ms > target * 1.25 + 2.0
            || self.missed_vblank_pct() > 1.0
            || self.max_gap_ms > target * 2.0 + 4.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaminarStatsSample {
    pub deadline_misses: u64,
    pub cbs_overruns: u64,
    pub runqueue_wait_us: u64,
    pub effective_power_policy: u32,
    pub base_power_policy: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPressureSample {
    /// Basis points (10000 == 100%).
    pub some_avg10_bp: u32,
    /// Basis points (10000 == 100%).
    pub full_avg10_bp: u32,
    /// Direct reclaim / full stall delta (ns) during sample window.
    pub full_delta_ns: u64,
    pub nstalled: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuThrottleReason {
    #[default]
    None,
    Thermal,
    PowerCap,
    Edc,
    Combined(u32),
}

impl GpuThrottleReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Thermal => "thermal",
            Self::PowerCap => "power_cap",
            Self::Edc => "edc",
            Self::Combined(_) => "combined",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuPowerSample {
    pub gfx_busy_pct: u8,
    pub gfx_mhz: u32,
    pub throttle: GpuThrottleReason,
    pub preemption_wait_us: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RctlIoSample {
    pub readbps_throttle_ns: u64,
    pub writebps_throttle_ns: u64,
    pub iops_throttle_ns: u64,
    pub io_wait_us: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StutterSample {
    pub frame: FrameStatsSample,
    pub laminar: LaminarStatsSample,
    pub memory: MemoryPressureSample,
    pub gpu: GpuPowerSample,
    pub rctl_io: RctlIoSample,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionClass {
    /// Target frame pacing met with zero preventable contention stalls.
    Smooth,
    /// Frame stutter or latency caused by preventable system/background contention.
    PreventableContention,
    /// Workload saturates the GPU (`gfx_busy_pct >= 95%`) with zero contention/throttle stalls.
    GpuWorkloadBound,
    /// Pacing degraded without observed scheduler, GPU preemption, memory, or I/O contention.
    ApplicationOrDisplayStutter,
}

impl AttributionClass {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Smooth => "Smooth",
            Self::PreventableContention => "Preventable Contention",
            Self::GpuWorkloadBound => "GPU-Bound Saturation",
            Self::ApplicationOrDisplayStutter => "App / Display Stutter",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentionCause {
    CpuRunqueueWait,
    LaminarDeadlineMissOrOverrun,
    GpuPreemptionWait,
    MemoryReclaimStall,
    IoThrottleWait,
    ThermalOrPowerThrottle,
}

impl ContentionCause {
    pub const fn label(self) -> &'static str {
        match self {
            Self::CpuRunqueueWait => "CPU runqueue wait",
            Self::LaminarDeadlineMissOrOverrun => "Laminar deadline miss / CBS overrun",
            Self::GpuPreemptionWait => "GPU preemption / queue wait",
            Self::MemoryReclaimStall => "Memory reclaim stall",
            Self::IoThrottleWait => "Storage RCTL I/O wait",
            Self::ThermalOrPowerThrottle => "GPU thermal/power throttling",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentionFinding {
    pub cause: ContentionCause,
    /// Relative severity score (basis points `0..=10000`).
    pub score_bp: u32,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StutterAttribution {
    pub class: AttributionClass,
    pub pacing_degraded: bool,
    pub missed_vblank_pct: f32,
    pub findings: Vec<ContentionFinding>,
    pub headline: String,
}

pub(crate) fn io_throttle_score_bp(
    io_wait_us: u64,
    read_ns: u64,
    write_ns: u64,
    iops_ns: u64,
) -> Option<u32> {
    let io_throttle_ns = read_ns.saturating_add(write_ns).saturating_add(iops_ns);
    if io_wait_us >= 1_000 || io_throttle_ns >= 1_000_000 {
        let score = ((io_wait_us / 2)
            .max(io_throttle_ns / 100_000)
            .min(10_000)) as u32;
        Some(score.max(1_200))
    } else {
        None
    }
}

/// Classify a telemetry sample into preventable contention vs GPU-bound workload
/// saturation (`docs/spec/game-mode.md` §10).
pub fn classify_stutter(s: &StutterSample) -> StutterAttribution {
    let mut findings = Vec::new();
    let degraded = s.frame.pacing_degraded();
    let missed_pct = s.frame.missed_vblank_pct();

    if s.laminar.runqueue_wait_us >= 1_000 {
        let score = ((s.laminar.runqueue_wait_us / 2).min(10_000)) as u32;
        findings.push(ContentionFinding {
            cause: ContentionCause::CpuRunqueueWait,
            score_bp: score.max(1_000),
            detail: format!("{} us CPU runqueue delay", s.laminar.runqueue_wait_us),
        });
    }

    if s.laminar.deadline_misses > 0 || s.laminar.cbs_overruns > 0 {
        let total = s
            .laminar
            .deadline_misses
            .saturating_add(s.laminar.cbs_overruns);
        let score = (total.saturating_mul(1_500)).min(10_000) as u32;
        findings.push(ContentionFinding {
            cause: ContentionCause::LaminarDeadlineMissOrOverrun,
            score_bp: score.max(2_000),
            detail: format!(
                "{} deadline miss(es), {} CBS overrun(s)",
                s.laminar.deadline_misses, s.laminar.cbs_overruns
            ),
        });
    }

    if s.gpu.preemption_wait_us >= 500 {
        let score = s.gpu.preemption_wait_us.min(10_000) as u32;
        findings.push(ContentionFinding {
            cause: ContentionCause::GpuPreemptionWait,
            score_bp: score.max(1_500),
            detail: format!("{} us GPU queue preemption wait", s.gpu.preemption_wait_us),
        });
    }

    if s.memory.full_delta_ns > 0 || s.memory.full_avg10_bp >= 500 || s.memory.nstalled > 0 {
        let score = (s.memory.full_avg10_bp)
            .max((s.memory.full_delta_ns / 100_000).min(10_000) as u32)
            .max(if s.memory.nstalled > 0 { 2_500 } else { 0 });
        findings.push(ContentionFinding {
            cause: ContentionCause::MemoryReclaimStall,
            score_bp: score.max(1_500),
            detail: format!(
                "PSI full {} bp, delta {} ns, nstalled {}",
                s.memory.full_avg10_bp, s.memory.full_delta_ns, s.memory.nstalled
            ),
        });
    }

    let io_throttle_ns = s
        .rctl_io
        .readbps_throttle_ns
        .saturating_add(s.rctl_io.writebps_throttle_ns)
        .saturating_add(s.rctl_io.iops_throttle_ns);
    if let Some(score_bp) = io_throttle_score_bp(
        s.rctl_io.io_wait_us,
        s.rctl_io.readbps_throttle_ns,
        s.rctl_io.writebps_throttle_ns,
        s.rctl_io.iops_throttle_ns,
    ) {
        findings.push(ContentionFinding {
            cause: ContentionCause::IoThrottleWait,
            score_bp,
            detail: format!(
                "{} us I/O wait, {} ns RCTL throttle",
                s.rctl_io.io_wait_us, io_throttle_ns
            ),
        });
    }

    if !matches!(s.gpu.throttle, GpuThrottleReason::None) {
        findings.push(ContentionFinding {
            cause: ContentionCause::ThermalOrPowerThrottle,
            score_bp: 5_000,
            detail: format!(
                "GPU {} throttle at {} MHz",
                s.gpu.throttle.label(),
                s.gpu.gfx_mhz
            ),
        });
    }

    findings.sort_by(|a, b| b.score_bp.cmp(&a.score_bp).then_with(|| a.cause.cmp(&b.cause)));

    let class = if !findings.is_empty() && (degraded || findings[0].score_bp >= 2_500) {
        AttributionClass::PreventableContention
    } else if s.gpu.gfx_busy_pct >= 95 && findings.is_empty() {
        AttributionClass::GpuWorkloadBound
    } else if !degraded && findings.is_empty() {
        AttributionClass::Smooth
    } else if !findings.is_empty() {
        AttributionClass::PreventableContention
    } else {
        AttributionClass::ApplicationOrDisplayStutter
    };

    let headline = match class {
        AttributionClass::Smooth => format!(
            "Smooth {:.1} fps (p99.9 {:.2} ms, missed {:.2}%)",
            s.frame.frames_per_sec, s.frame.frame_p99_9_ms, missed_pct
        ),
        AttributionClass::GpuWorkloadBound => format!(
            "GPU workload saturation ({}% @ {} MHz, zero contention stalls)",
            s.gpu.gfx_busy_pct, s.gpu.gfx_mhz
        ),
        AttributionClass::PreventableContention => {
            if let Some(top) = findings.first() {
                format!(
                    "Preventable contention: {} ({})",
                    top.cause.label(),
                    top.detail
                )
            } else {
                "Preventable contention".to_string()
            }
        }
        AttributionClass::ApplicationOrDisplayStutter => format!(
            "Stutter without OS contention (p99.9 {:.2} ms, GPU {}% @ {} MHz)",
            s.frame.frame_p99_9_ms, s.gpu.gfx_busy_pct, s.gpu.gfx_mhz
        ),
    };

    StutterAttribution {
        class,
        pacing_degraded: degraded,
        missed_vblank_pct: missed_pct,
        findings,
        headline,
    }
}

/// Format a compact 1-line summary suitable for lightweight performance HUDs.
pub fn format_hud_line(s: &StutterSample, attr: &StutterAttribution) -> String {
    format!(
        "{} | {:.1} fps | p50 {:.1} / p95 {:.1} / p99.9 {:.1} ms | vblank miss {:.2}% | GPU {}% {} MHz | posture {}",
        attr.class.label(),
        s.frame.frames_per_sec,
        s.frame.frame_p50_ms,
        s.frame.frame_p95_ms,
        s.frame.frame_p99_9_ms,
        attr.missed_vblank_pct,
        s.gpu.gfx_busy_pct,
        s.gpu.gfx_mhz,
        s.laminar.effective_power_policy,
    )
}

/// Format a structured multi-line attribution report for `atrium-inspect` CLI dumps.
pub fn format_cli_report(s: &StutterSample, attr: &StutterAttribution) -> String {
    let mut out = String::new();
    out.push_str(&format!("Attribution: {} — {}\n", attr.class.label(), attr.headline));
    out.push_str(&format!(
        "  frame_stats: {:.1} fps, target {:.2} ms, p50 {:.2} / p95 {:.2} / p99.9 {:.2} ms, max {:.2} ms, missed_vblanks {}/{} ({:.2}%)\n",
        s.frame.frames_per_sec,
        s.frame.target_period_ms(),
        s.frame.frame_p50_ms,
        s.frame.frame_p95_ms,
        s.frame.frame_p99_9_ms,
        s.frame.max_gap_ms,
        s.frame.missed_vblanks,
        s.frame.total_vblanks,
        attr.missed_vblank_pct,
    ));
    out.push_str(&format!(
        "  laminar: misses={}, cbs_overruns={}, runqueue_wait={} us, effective_power_policy={}\n",
        s.laminar.deadline_misses,
        s.laminar.cbs_overruns,
        s.laminar.runqueue_wait_us,
        s.laminar.effective_power_policy,
    ));
    out.push_str(&format!(
        "  memory: some_avg10={} bp, full_avg10={} bp, full_delta={} ns, nstalled={}\n",
        s.memory.some_avg10_bp,
        s.memory.full_avg10_bp,
        s.memory.full_delta_ns,
        s.memory.nstalled,
    ));
    out.push_str(&format!(
        "  gpu: gfx_busy={}%, gfx_mhz={}, throttle={}, preemption_wait={} us\n",
        s.gpu.gfx_busy_pct,
        s.gpu.gfx_mhz,
        s.gpu.throttle.label(),
        s.gpu.preemption_wait_us,
    ));
    out.push_str(&format!(
        "  rctl_io: io_wait={} us, readbps_throttle={} ns, writebps_throttle={} ns, iops_throttle={} ns\n",
        s.rctl_io.io_wait_us,
        s.rctl_io.readbps_throttle_ns,
        s.rctl_io.writebps_throttle_ns,
        s.rctl_io.iops_throttle_ns,
    ));
    if !attr.findings.is_empty() {
        out.push_str("  contention_causes:\n");
        for f in &attr.findings {
            out.push_str(&format!(
                "    - {} (score {} bp): {}\n",
                f.cause.label(),
                f.score_bp,
                f.detail
            ));
        }
    }
    out
}

/// Strictly parse bounded `key=value` telemetry snapshots without `unwrap`/`expect`/`as`.
pub fn parse_telemetry_kv(text: &str) -> Result<StutterSample, String> {
    if text.len() > MAX_TELEMETRY_BYTES {
        return Err(format!("telemetry exceeds {MAX_TELEMETRY_BYTES} bytes"));
    }
    let mut s = StutterSample::default();
    let parse_f32 = |k: &str, v: &str| -> Result<f32, String> {
        let n = v
            .parse::<f32>()
            .map_err(|_| format!("invalid float for {k}: {v:?}"))?;
        if !n.is_finite() || n < 0.0 {
            return Err(format!("out-of-range float for {k}: {v:?}"));
        }
        Ok(n)
    };
    let parse_u64 = |k: &str, v: &str| -> Result<u64, String> {
        v.parse::<u64>()
            .map_err(|_| format!("invalid u64 for {k}: {v:?}"))
    };
    let parse_u32 = |k: &str, v: &str| -> Result<u32, String> {
        v.parse::<u32>()
            .map_err(|_| format!("invalid u32 for {k}: {v:?}"))
    };

    for (idx, raw) in text.lines().enumerate() {
        if idx >= MAX_TELEMETRY_LINES {
            return Err(format!("telemetry exceeds {MAX_TELEMETRY_LINES} lines"));
        }
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("control character in telemetry".into());
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("malformed telemetry line {line:?}"))?;
        let key = k.trim();
        let val = v.trim();
        match key {
            "frames_per_sec" => s.frame.frames_per_sec = parse_f32(key, val)?,
            "frame_p50_ms" => s.frame.frame_p50_ms = parse_f32(key, val)?,
            "frame_p95_ms" => s.frame.frame_p95_ms = parse_f32(key, val)?,
            "frame_p99_9_ms" => s.frame.frame_p99_9_ms = parse_f32(key, val)?,
            "max_gap_ms" => s.frame.max_gap_ms = parse_f32(key, val)?,
            "target_period_us" => s.frame.target_period_us = parse_u64(key, val)?,
            "missed_vblanks" => s.frame.missed_vblanks = parse_u64(key, val)?,
            "total_vblanks" => s.frame.total_vblanks = parse_u64(key, val)?,
            "deadline_misses" => s.laminar.deadline_misses = parse_u64(key, val)?,
            "cbs_overruns" => s.laminar.cbs_overruns = parse_u64(key, val)?,
            "runqueue_wait_us" => s.laminar.runqueue_wait_us = parse_u64(key, val)?,
            "effective_power_policy" => s.laminar.effective_power_policy = parse_u32(key, val)?,
            "base_power_policy" => s.laminar.base_power_policy = Some(parse_u32(key, val)?),
            "some_avg10_bp" => s.memory.some_avg10_bp = parse_u32(key, val)?,
            "full_avg10_bp" => s.memory.full_avg10_bp = parse_u32(key, val)?,
            "full_delta_ns" => s.memory.full_delta_ns = parse_u64(key, val)?,
            "nstalled" => {
                s.memory.nstalled = val
                    .parse::<i32>()
                    .map_err(|_| format!("invalid nstalled {val:?}"))?;
            }
            "gfx_busy_pct" => {
                let pct = val
                    .parse::<u8>()
                    .map_err(|_| format!("invalid gfx_busy_pct {val:?}"))?;
                if pct > 100 {
                    return Err(format!("gfx_busy_pct {pct} > 100"));
                }
                s.gpu.gfx_busy_pct = pct;
            }
            "gfx_mhz" => s.gpu.gfx_mhz = parse_u32(key, val)?,
            "throttle" => {
                s.gpu.throttle = match val {
                    "none" | "0" => GpuThrottleReason::None,
                    "thermal" => GpuThrottleReason::Thermal,
                    "power_cap" | "power" => GpuThrottleReason::PowerCap,
                    "edc" => GpuThrottleReason::Edc,
                    other => {
                        let bits = other
                            .parse::<u32>()
                            .map_err(|_| format!("invalid throttle token {other:?}"))?;
                        if bits == 0 {
                            GpuThrottleReason::None
                        } else {
                            GpuThrottleReason::Combined(bits)
                        }
                    }
                };
            }
            "preemption_wait_us" => s.gpu.preemption_wait_us = parse_u64(key, val)?,
            "readbps_throttle_ns" => s.rctl_io.readbps_throttle_ns = parse_u64(key, val)?,
            "writebps_throttle_ns" => s.rctl_io.writebps_throttle_ns = parse_u64(key, val)?,
            "iops_throttle_ns" => s.rctl_io.iops_throttle_ns = parse_u64(key, val)?,
            "io_wait_us" => s.rctl_io.io_wait_us = parse_u64(key, val)?,
            "total_frames" => s.frame.total_vblanks = parse_u64(key, val)?,
            "p50_ms" => s.frame.frame_p50_ms = parse_f32(key, val)?,
            "p95_ms" => s.frame.frame_p95_ms = parse_f32(key, val)?,
            "p99_9_ms" => s.frame.frame_p99_9_ms = parse_f32(key, val)?,
            "max_ms" => s.frame.max_gap_ms = parse_f32(key, val)?,
            other => return Err(format!("unknown telemetry key {other:?}")),
        }
    }
    Ok(s)
}

/// Strictly parse a compact flat JSON object emitted by `frescod::frame_stats::StutterAttributionSnapshot::to_json()`.
pub fn parse_frescod_snapshot_json(json: &str) -> Result<FrameStatsSample, String> {
    if json.len() > MAX_TELEMETRY_BYTES {
        return Err(format!("frescod snapshot exceeds {MAX_TELEMETRY_BYTES} bytes"));
    }
    let body = json
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| "frescod snapshot must be a flat JSON object".to_string())?;
    let mut f = FrameStatsSample::default();
    if body.trim().is_empty() {
        return Ok(f);
    }
    let parse_f32 = |k: &str, v: &str| -> Result<f32, String> {
        let n = v
            .parse::<f32>()
            .map_err(|_| format!("invalid float for {k}: {v:?}"))?;
        if !n.is_finite() || n < 0.0 {
            return Err(format!("out-of-range float for {k}: {v:?}"));
        }
        Ok(n)
    };
    let parse_u64 = |k: &str, v: &str| -> Result<u64, String> {
        v.parse::<u64>()
            .map_err(|_| format!("invalid u64 for {k}: {v:?}"))
    };
    for (idx, item) in body.split(',').enumerate() {
        if idx >= MAX_TELEMETRY_LINES {
            return Err("frescod snapshot exceeds field cap".into());
        }
        let (raw_k, raw_v) = item
            .split_once(':')
            .ok_or_else(|| format!("malformed JSON field {item:?}"))?;
        let key = raw_k
            .trim()
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .ok_or_else(|| format!("malformed JSON key {raw_k:?}"))?;
        let val = raw_v.trim();
        match key {
            "total_frames" => f.total_vblanks = parse_u64(key, val)?,
            "missed_vblanks" => f.missed_vblanks = parse_u64(key, val)?,
            "target_period_us" => f.target_period_us = parse_u64(key, val)?,
            "p50_ms" => f.frame_p50_ms = parse_f32(key, val)?,
            "p95_ms" => f.frame_p95_ms = parse_f32(key, val)?,
            "p99_9_ms" => f.frame_p99_9_ms = parse_f32(key, val)?,
            "max_ms" => f.max_gap_ms = parse_f32(key, val)?,
            "direct_scanout_frames" | "composed_frames" | "p99_ms" | "last_frame_ms"
            | "sample_count" => {
                let _ = parse_f32(key, val)?;
            }
            other => return Err(format!("unknown frescod snapshot field {other:?}")),
        }
    }
    if f.frame_p50_ms > 0.0 {
        f.frames_per_sec = 1000.0 / f.frame_p50_ms;
    } else if f.target_period_us > 0 {
        f.frames_per_sec = 1_000_000.0 / (f.target_period_us as f32);
    }
    Ok(f)
}

/// Default read-only status socket exposed by `moderamend`.
pub const DEFAULT_MODERAMEN_STATUS_SOCK: &str =
    "/var/run/atrium/moderamen-status/moderamend-status.sock";

/// Bounded live Game Mode status snapshot read from `moderamend-status.sock`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusSummary {
    pub reachable: bool,
    pub active: bool,
    pub owner: Option<String>,
    pub game_jail: Option<String>,
    pub game_jail_gen: Option<u64>,
}

pub(crate) fn valid_token_bytes(b: &[u8], max_len: usize) -> bool {
    !b.is_empty()
        && b.len() <= max_len
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b':'))
}

fn valid_token(s: &str, max_len: usize) -> bool {
    valid_token_bytes(s.as_bytes(), max_len)
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn take(&mut self, expected: u8) -> bool {
        self.skip_ws();
        if self.bytes.get(self.pos).copied() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_string(&mut self, max_len: usize) -> Option<String> {
        self.skip_ws();
        if self.bytes.get(self.pos).copied() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut raw = Vec::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if b == b'"' {
                let s = String::from_utf8(raw).ok()?;
                if s.bytes().any(|c| c < 0x20 || c == 0x7f) {
                    return None;
                }
                return Some(s);
            }
            if b == b'\\' {
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                let out = match esc {
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'/' => b'/',
                    b'b' | b'f' | b'n' | b'r' | b't' => b' ',
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return None;
                        }
                        self.pos += 4;
                        b'?'
                    }
                    _ => return None,
                };
                if raw.len() >= max_len {
                    return None;
                }
                raw.push(out);
            } else {
                if b < 0x20 || raw.len() >= max_len {
                    return None;
                }
                raw.push(b);
            }
        }
        None
    }

    fn parse_bool(&mut self) -> Option<bool> {
        self.skip_ws();
        let rest = &self.bytes[self.pos..];
        if rest.starts_with(b"true") {
            self.pos += 4;
            Some(true)
        } else if rest.starts_with(b"false") {
            self.pos += 5;
            Some(false)
        } else {
            None
        }
    }

    fn parse_u64(&mut self) -> Option<u64> {
        self.skip_ws();
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse::<u64>()
            .ok()
    }

    fn skip_value(&mut self, depth: usize) -> Option<()> {
        if depth > 8 {
            return None;
        }
        match self.peek()? {
            b'"' => {
                let _ = self.parse_string(MAX_TELEMETRY_BYTES)?;
                Some(())
            }
            b'{' => {
                self.pos += 1;
                if self.take(b'}') {
                    return Some(());
                }
                for _ in 0..MAX_TELEMETRY_LINES {
                    let _ = self.parse_string(256)?;
                    if !self.take(b':') {
                        return None;
                    }
                    self.skip_value(depth + 1)?;
                    if self.take(b',') {
                        continue;
                    }
                    return self.take(b'}').then_some(());
                }
                None
            }
            b'[' => {
                self.pos += 1;
                if self.take(b']') {
                    return Some(());
                }
                for _ in 0..MAX_TELEMETRY_LINES {
                    self.skip_value(depth + 1)?;
                    if self.take(b',') {
                        continue;
                    }
                    return self.take(b']').then_some(());
                }
                None
            }
            _ => {
                while let Some(&b) = self.bytes.get(self.pos) {
                    if b == b',' || b == b'}' || b == b']' || b.is_ascii_whitespace() {
                        break;
                    }
                    self.pos += 1;
                }
                Some(())
            }
        }
    }
}

/// Parse bounded `moderamend-status.sock` JSON snapshot cleanly.
pub fn parse_moderamen_status_json(text: &str) -> Result<StatusSummary, String> {
    if text.len() > MAX_TELEMETRY_BYTES {
        return Err(format!("status snapshot exceeds {MAX_TELEMETRY_BYTES} bytes"));
    }
    let mut cur = JsonCursor::new(text);
    if !cur.take(b'{') {
        return Err("status snapshot must be a JSON object".into());
    }
    if cur.take(b'}') {
        return Err("status snapshot missing active field".into());
    }
    let mut active = false;
    let mut saw_active = false;
    let mut owner: Option<String> = None;
    let mut game_jail: Option<String> = None;
    let mut game_jail_gen: Option<u64> = None;

    for _ in 0..MAX_TELEMETRY_LINES {
        let key = cur
            .parse_string(128)
            .ok_or_else(|| "invalid status JSON key".to_string())?;
        if !cur.take(b':') {
            return Err("missing colon in status JSON".into());
        }
        match key.as_str() {
            "active" => {
                active = cur
                    .parse_bool()
                    .ok_or_else(|| "invalid active boolean".to_string())?;
                saw_active = true;
            }
            "owner" => match cur.peek() {
                Some(b'"') => {
                    let s = cur
                        .parse_string(128)
                        .ok_or_else(|| "invalid owner string".to_string())?;
                    if valid_token(&s, 128) {
                        owner = Some(s);
                    }
                }
                Some(_) => {
                    cur.skip_value(0)
                        .ok_or_else(|| "invalid owner value".to_string())?;
                }
                None => return Err("truncated owner field".into()),
            },
            "game_jail" => match cur.peek() {
                Some(b'[') => {
                    cur.pos += 1;
                    if !cur.take(b']') {
                        if cur.peek() == Some(b'"') {
                            let jail = cur
                                .parse_string(128)
                                .ok_or_else(|| "invalid game_jail string".to_string())?;
                            if valid_token(&jail, 128) {
                                game_jail = Some(jail);
                            }
                        } else {
                            cur.skip_value(1)
                                .ok_or_else(|| "invalid game_jail entry".to_string())?;
                        }
                        if cur.take(b',') {
                            if let Some(gen) = cur.parse_u64() {
                                if game_jail.is_some() {
                                    game_jail_gen = Some(gen);
                                }
                            } else {
                                cur.skip_value(1)
                                    .ok_or_else(|| "invalid game_jail gen".to_string())?;
                            }
                            while cur.take(b',') {
                                cur.skip_value(1)
                                    .ok_or_else(|| "invalid game_jail trailing".to_string())?;
                            }
                        }
                        if !cur.take(b']') {
                            return Err("unclosed game_jail array".into());
                        }
                    }
                }
                Some(_) => {
                    cur.skip_value(0)
                        .ok_or_else(|| "invalid game_jail value".to_string())?;
                }
                None => return Err("truncated game_jail field".into()),
            },
            _ => {
                cur.skip_value(0)
                    .ok_or_else(|| "invalid status field value".to_string())?;
            }
        }
        if cur.take(b',') {
            continue;
        }
        if !cur.take(b'}') {
            return Err("unclosed status JSON object".into());
        }
        break;
    }

    if !saw_active {
        return Err("status snapshot missing active field".into());
    }
    if !active {
        return Ok(StatusSummary {
            reachable: true,
            active: false,
            owner: None,
            game_jail: None,
            game_jail_gen: None,
        });
    }
    Ok(StatusSummary {
        reachable: true,
        active: true,
        owner,
        game_jail,
        game_jail_gen,
    })
}

/// Fail-open query against `moderamend-status.sock` (`EOF`/`ECONNREFUSED` -> unreachable/inactive).
pub fn query_moderamen_status_fail_open(
    sock: &std::path::Path,
    timeout: std::time::Duration,
) -> StatusSummary {
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    let mut stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(_) => return StatusSummary::default(),
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let mut hdr = [0u8; 4];
    if stream.read_exact(&mut hdr).is_err() {
        return StatusSummary::default();
    }
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_TELEMETRY_BYTES {
        return StatusSummary::default();
    }
    let mut body = vec![0u8; len];
    if stream.read_exact(&mut body).is_err() {
        return StatusSummary::default();
    }
    let Ok(text) = std::str::from_utf8(&body) else {
        return StatusSummary::default();
    };
    parse_moderamen_status_json(text).unwrap_or_default()
}

/// Read a bounded regular file strictly (`O_NOFOLLOW | O_NONBLOCK` + fd `fstat` + size cap).
pub fn read_bounded_regular_file(path: &std::path::Path) -> Result<String, String> {
    use std::fs::OpenOptions;
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let fmeta = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !fmeta.file_type().is_file() {
        return Err(format!(
            "{}: must be a regular non-symlink file",
            path.display()
        ));
    }
    if fmeta.len() > MAX_TELEMETRY_BYTES as u64 {
        return Err(format!(
            "{}: exceeds {MAX_TELEMETRY_BYTES} byte cap",
            path.display()
        ));
    }
    let mut buf = Vec::with_capacity((fmeta.len() as usize).min(MAX_TELEMETRY_BYTES) + 1);
    let cap = (MAX_TELEMETRY_BYTES + 1) as u64;
    f.take(cap)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > MAX_TELEMETRY_BYTES {
        return Err(format!(
            "{}: exceeds {MAX_TELEMETRY_BYTES} byte cap",
            path.display()
        ));
    }
    String::from_utf8(buf).map_err(|_| format!("{}: invalid UTF-8", path.display()))
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn opt_json_str(out: &mut String, val: Option<&str>) {
    match val {
        Some(s) => push_json_escaped(out, s),
        None => out.push_str("null"),
    }
}

/// Format a structured JSON report for `atrium-stutter --json` (zero extra deps).
pub fn format_json_report(
    s: &StutterSample,
    attr: &StutterAttribution,
    status: Option<&StatusSummary>,
) -> String {
    let class_tok = match attr.class {
        AttributionClass::Smooth => "smooth",
        AttributionClass::PreventableContention => "preventable_contention",
        AttributionClass::GpuWorkloadBound => "gpu_workload_bound",
        AttributionClass::ApplicationOrDisplayStutter => "application_or_display_stutter",
    };
    let mut out = String::with_capacity(512);
    out.push_str("{\"class\":");
    push_json_escaped(&mut out, class_tok);
    out.push_str(",\"class_label\":");
    push_json_escaped(&mut out, attr.class.label());
    out.push_str(",\"pacing_degraded\":");
    out.push_str(if attr.pacing_degraded { "true" } else { "false" });
    out.push_str(&format!(
        ",\"missed_vblank_pct\":{:.3},\"headline\":",
        attr.missed_vblank_pct
    ));
    push_json_escaped(&mut out, &attr.headline);
    out.push_str(",\"findings\":[");
    for (idx, f) in attr.findings.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let cause_tok = match f.cause {
            ContentionCause::CpuRunqueueWait => "cpu_runqueue_wait",
            ContentionCause::LaminarDeadlineMissOrOverrun => "laminar_deadline_miss_or_overrun",
            ContentionCause::GpuPreemptionWait => "gpu_preemption_wait",
            ContentionCause::MemoryReclaimStall => "memory_reclaim_stall",
            ContentionCause::IoThrottleWait => "io_throttle_wait",
            ContentionCause::ThermalOrPowerThrottle => "thermal_or_power_throttle",
        };
        out.push_str("{\"cause\":");
        push_json_escaped(&mut out, cause_tok);
        out.push_str(",\"label\":");
        push_json_escaped(&mut out, f.cause.label());
        out.push_str(&format!(",\"score_bp\":{},\"detail\":", f.score_bp));
        push_json_escaped(&mut out, &f.detail);
        out.push('}');
    }
    out.push_str("],\"frame_stats\":{");
    out.push_str(&format!(
        "\"frames_per_sec\":{:.3},\"frame_p50_ms\":{:.3},\"frame_p95_ms\":{:.3},\"frame_p99_9_ms\":{:.3},\"max_gap_ms\":{:.3},\"target_period_us\":{},\"missed_vblanks\":{},\"total_vblanks\":{}",
        s.frame.frames_per_sec,
        s.frame.frame_p50_ms,
        s.frame.frame_p95_ms,
        s.frame.frame_p99_9_ms,
        s.frame.max_gap_ms,
        s.frame.target_period_us,
        s.frame.missed_vblanks,
        s.frame.total_vblanks,
    ));
    out.push_str("},\"laminar\":{");
    out.push_str(&format!(
        "\"deadline_misses\":{},\"cbs_overruns\":{},\"runqueue_wait_us\":{},\"effective_power_policy\":{}",
        s.laminar.deadline_misses,
        s.laminar.cbs_overruns,
        s.laminar.runqueue_wait_us,
        s.laminar.effective_power_policy,
    ));
    out.push_str("},\"memory\":{");
    out.push_str(&format!(
        "\"some_avg10_bp\":{},\"full_avg10_bp\":{},\"full_delta_ns\":{},\"nstalled\":{}",
        s.memory.some_avg10_bp,
        s.memory.full_avg10_bp,
        s.memory.full_delta_ns,
        s.memory.nstalled,
    ));
    out.push_str("},\"gpu\":{");
    out.push_str(&format!(
        "\"gfx_busy_pct\":{},\"gfx_mhz\":{},\"throttle\":",
        s.gpu.gfx_busy_pct, s.gpu.gfx_mhz,
    ));
    push_json_escaped(&mut out, s.gpu.throttle.label());
    out.push_str(&format!(",\"preemption_wait_us\":{}", s.gpu.preemption_wait_us));
    out.push_str("},\"rctl_io\":{");
    out.push_str(&format!(
        "\"readbps_throttle_ns\":{},\"writebps_throttle_ns\":{},\"iops_throttle_ns\":{},\"io_wait_us\":{}",
        s.rctl_io.readbps_throttle_ns,
        s.rctl_io.writebps_throttle_ns,
        s.rctl_io.iops_throttle_ns,
        s.rctl_io.io_wait_us,
    ));
    out.push('}');
    if let Some(st) = status {
        out.push_str(",\"game_mode_status\":{");
        out.push_str(&format!(
            "\"reachable\":{},\"active\":{},\"owner\":",
            st.reachable, st.active
        ));
        opt_json_str(&mut out, st.owner.as_deref());
        out.push_str(",\"game_jail\":");
        opt_json_str(&mut out, st.game_jail.as_deref());
        out.push_str(",\"game_jail_gen\":");
        match st.game_jail_gen {
            Some(g) => out.push_str(&g.to_string()),
            None => out.push_str("null"),
        }
        out.push('}');
    }
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smooth_120hz() -> StutterSample {
        StutterSample {
            frame: FrameStatsSample {
                frames_per_sec: 120.0,
                frame_p50_ms: 8.33,
                frame_p95_ms: 8.5,
                frame_p99_9_ms: 9.1,
                max_gap_ms: 9.8,
                target_period_us: 8_333,
                missed_vblanks: 0,
                total_vblanks: 1200,
            },
            laminar: LaminarStatsSample {
                effective_power_policy: 10,
                ..Default::default()
            },
            gpu: GpuPowerSample {
                gfx_busy_pct: 72,
                gfx_mhz: 2100,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn smooth_workload_and_gpu_saturation_are_distinct_from_contention() {
        let smooth = smooth_120hz();
        let a_smooth = classify_stutter(&smooth);
        assert_eq!(a_smooth.class, AttributionClass::Smooth);
        assert!(a_smooth.findings.is_empty());

        // Heavy shader load saturating GPU at 99% with zero preemption/reclaim/CPU/IO stalls:
        // must report GpuWorkloadBound, never PreventableContention.
        let mut gpu_bound = smooth_120hz();
        gpu_bound.frame.frames_per_sec = 74.0;
        gpu_bound.frame.frame_p99_9_ms = 14.5;
        gpu_bound.frame.missed_vblanks = 40;
        gpu_bound.gpu.gfx_busy_pct = 99;
        gpu_bound.gpu.gfx_mhz = 2650;
        let a_gpu = classify_stutter(&gpu_bound);
        assert_eq!(a_gpu.class, AttributionClass::GpuWorkloadBound);
        assert!(a_gpu.findings.is_empty());
        assert!(format_hud_line(&gpu_bound, &a_gpu).contains("GPU-Bound Saturation"));
    }

    #[test]
    fn preventable_contention_causes_are_classified_and_ranked() {
        // 1. CPU runqueue + Laminar deadline misses
        let mut cpu = smooth_120hz();
        cpu.frame.frame_p99_9_ms = 22.0;
        cpu.laminar.runqueue_wait_us = 12_000;
        cpu.laminar.deadline_misses = 3;
        let a_cpu = classify_stutter(&cpu);
        assert_eq!(a_cpu.class, AttributionClass::PreventableContention);
        assert!(a_cpu
            .findings
            .iter()
            .any(|f| f.cause == ContentionCause::CpuRunqueueWait));
        assert!(a_cpu
            .findings
            .iter()
            .any(|f| f.cause == ContentionCause::LaminarDeadlineMissOrOverrun));

        // 2. GPU preemption contention even when gfx_busy_pct is high
        let mut pre = smooth_120hz();
        pre.frame.frame_p99_9_ms = 19.0;
        pre.gpu.gfx_busy_pct = 96;
        pre.gpu.preemption_wait_us = 8_500;
        let a_pre = classify_stutter(&pre);
        assert_eq!(a_pre.class, AttributionClass::PreventableContention);
        assert_eq!(a_pre.findings[0].cause, ContentionCause::GpuPreemptionWait);

        // 3. Memory reclaim + RCTL I/O wait + thermal throttle
        let mut mem_io = smooth_120hz();
        mem_io.frame.missed_vblanks = 50;
        mem_io.memory.full_delta_ns = 40_000_000;
        mem_io.rctl_io.io_wait_us = 15_000;
        mem_io.gpu.throttle = GpuThrottleReason::Thermal;
        let a_mi = classify_stutter(&mem_io);
        assert_eq!(a_mi.class, AttributionClass::PreventableContention);
        let report = format_cli_report(&mem_io, &a_mi);
        assert!(report.contains("Memory reclaim stall"));
        assert!(report.contains("Storage RCTL I/O wait"));
        assert!(report.contains("GPU thermal/power throttling"));
    }

    #[test]
    fn frame_gaps_percentile_and_kv_parser_validate_bounds() {
        let f = FrameStatsSample::from_frame_gaps_ms(
            16_667,
            60.0,
            1,
            600,
            &[16.0, 16.5, 16.7, 32.0, f32::NAN, -1.0],
        );
        assert_eq!(f.max_gap_ms, 32.0);
        assert!(f.frame_p99_9_ms >= 16.7);

        let kv = "frames_per_sec = 119.5\nframe_p50_ms = 8.3\nframe_p99_9_ms = 18.2\ntarget_period_us = 8333\ngfx_busy_pct = 60\npreemption_wait_us = 4500\nthrottle = none\n";
        let parsed = parse_telemetry_kv(kv).unwrap();
        let attr = classify_stutter(&parsed);
        assert_eq!(attr.class, AttributionClass::PreventableContention);

        assert!(parse_telemetry_kv("gfx_busy_pct = 101\n").is_err());
        assert!(parse_telemetry_kv("frames_per_sec = -5.0\n").is_err());
        assert!(parse_telemetry_kv("unknown_key = 1\n").is_err());

        let frescod_json = r#"{"total_frames":100,"missed_vblanks":6,"direct_scanout_frames":94,"composed_frames":6,"target_period_us":16667,"p50_ms":16.000,"p95_ms":20.000,"p99_ms":20.000,"p99_9_ms":35.000,"max_ms":35.000,"last_frame_ms":35.000,"sample_count":100}"#;
        let parsed_snap = parse_frescod_snapshot_json(frescod_json).unwrap();
        assert_eq!(parsed_snap.total_vblanks, 100);
        assert_eq!(parsed_snap.missed_vblanks, 6);
        assert_eq!(parsed_snap.target_period_us, 16_667);
        assert!((parsed_snap.frame_p99_9_ms - 35.0).abs() < 0.01);
        assert!(parsed_snap.pacing_degraded());
        assert!(parse_frescod_snapshot_json(r#"{"unknown":1}"#).is_err());
    }

    #[test]
    fn bounded_regular_file_rejects_symlinks_and_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        use std::time::{Duration, Instant};

        let dir = std::env::temp_dir().join(format!("atrium-inspect-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let reg = dir.join("stutter.json");
        std::fs::write(&reg, "{}").unwrap();
        assert_eq!(read_bounded_regular_file(&reg).unwrap(), "{}");

        let sym = dir.join("stutter-sym.json");
        std::os::unix::fs::symlink(&reg, &sym).unwrap();
        assert!(read_bounded_regular_file(&sym).is_err());

        let fifo = dir.join("stutter.fifo");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside this test's temp directory.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let t0 = Instant::now();
        let err = read_bounded_regular_file(&fifo).unwrap_err();
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert!(err.contains("regular"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
