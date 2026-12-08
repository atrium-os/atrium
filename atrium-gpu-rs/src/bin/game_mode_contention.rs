//! game_mode_contention — Phase 3 Game Mode GPU arbitration, adaptive SMU,
//! hung-VM GfxOff release, and VRAM eviction acceptance suite
//! (docs/spec/game-mode.md §§4, 6, 12).
//!
//! Run `game_mode_contention --dry-run` on non-GPU hosts to exercise the
//! harness math, CLI validation, pass/fail thresholds, and JSON output; run
//! against live `/dev/atrium-gpu0` + `/dev/atrium-gpu0sched` (or `gpu0ctl`) on
//! FreeBSD/R9700/gpusim.

#[cfg(target_os = "freebsd")]
use std::ffi::CString;
use std::fmt::Write as _;
use std::io;
use std::os::unix::io::{AsRawFd, OwnedFd, RawFd};
use std::ptr;
use std::time::{Duration, Instant};

use atrium_gpu::amd::{
    Bo, Gpu, GpuCtl, GpuSched, Vm, BO_CPU_ACCESS, BO_VRAM, ENGINE_COMPUTE, PRIORITY_CRITICAL,
    PRIORITY_HIGH, PRIORITY_LOW, PRIORITY_NORMAL, QUEUE_FLAG_EXPLICIT_PRIO, RESP_LEASE_MAX_MS,
    RESP_LEASE_MIN_MS,
};

const MIN_ARM_RUNS: usize = 3;
const DEFAULT_FRAMES_PER_RUN: usize = 16;
const COMP_DEADLINE_MS: f64 = 16.6;
const GAME_P99_LIMIT_MS: f64 = 16.6;
const COMP_HIT_MIN_PCT: f64 = 99.0;
const HUNG_WAIT_MS: u64 = 2_200;

const PM4_TYPE3: u32 = 3;
const IT_NOP: u32 = 0x10;
const IT_RELEASE_MEM: u32 = 0x49;
const IT_DISPATCH_DIRECT: u32 = 0x15;
const IT_SET_SH_REG: u32 = 0x76;
const SIM_COMPUTE_KERNEL: u32 = 0x200;
const KERNEL_INC: u32 = 2;
const FENCE_MAGIC: u64 = 0xcafef00d_deadbeef;
const SILICON_NOP_PKT_DW: usize = 8;
const SILICON_MAX_NOP_PKTS: usize = 4096 / (SILICON_NOP_PKT_DW * 4);

const WL_DEFAULT: u32 = 0x01;
const WL_COMPUTE: u32 = 0x20;
const WL_FULL_SCREEN_3D: u32 = 0x02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    All,
    Contention,
    Adaptive,
    Evict,
    HungVm,
}

impl Scenario {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "all" => Ok(Self::All),
            "contention" => Ok(Self::Contention),
            "adaptive" => Ok(Self::Adaptive),
            "evict" => Ok(Self::Evict),
            "hung-vm" => Ok(Self::HungVm),
            other => Err(format!("unknown --scenario '{other}' (expected all|contention|adaptive|evict|hung-vm)")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Contention => "contention",
            Self::Adaptive => "adaptive",
            Self::Evict => "evict",
            Self::HungVm => "hung-vm",
        }
    }

    fn includes(self, target: Self) -> bool {
        self == Self::All || self == target
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliConfig {
    runs: usize,
    frames_per_run: usize,
    scenario: Scenario,
    json: bool,
    dry_run: bool,
    force_ctl: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            runs: MIN_ARM_RUNS,
            frames_per_run: DEFAULT_FRAMES_PER_RUN,
            scenario: Scenario::All,
            json: false,
            dry_run: false,
            force_ctl: false,
        }
    }
}

fn validate_cli(cfg: &CliConfig) -> Result<(), String> {
    if cfg.runs < MIN_ARM_RUNS {
        return Err(format!("--runs must be >= {MIN_ARM_RUNS} per arm (got {})", cfg.runs));
    }
    if cfg.frames_per_run == 0 || cfg.frames_per_run > 4096 {
        return Err(format!(
            "--frames must be inside 1..=4096 (got {})",
            cfg.frames_per_run
        ));
    }
    Ok(())
}

fn parse_args<I, S>(args: I) -> Result<CliConfig, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cfg = CliConfig::default();
    let mut it = args.into_iter();
    let _prog = it.next();
    while let Some(arg) = it.next() {
        match arg.as_ref() {
            "--runs" => {
                let v = it
                    .next()
                    .ok_or_else(|| "--runs requires a positive integer".to_string())?;
                cfg.runs = v
                    .as_ref()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --runs '{}'", v.as_ref()))?;
            }
            "--frames" => {
                let v = it
                    .next()
                    .ok_or_else(|| "--frames requires a positive integer".to_string())?;
                cfg.frames_per_run = v
                    .as_ref()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --frames '{}'", v.as_ref()))?;
            }
            "--scenario" => {
                let v = it
                    .next()
                    .ok_or_else(|| "--scenario requires a value".to_string())?;
                cfg.scenario = Scenario::parse(v.as_ref())?;
            }
            "--json" => cfg.json = true,
            "--dry-run" => cfg.dry_run = true,
            "--ctl" => cfg.force_ctl = true,
            "--help" | "-h" => return Err("HELP".to_string()),
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    validate_cli(&cfg)?;
    Ok(cfg)
}

#[derive(Debug, Clone, PartialEq)]
struct LatencyStats {
    count: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    p999_ms: f64,
    max_ms: f64,
}

fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx_f = ((sorted.len() - 1) as f64) * q.clamp(0.0, 1.0);
    let lo = idx_f.floor() as usize;
    let hi = idx_f.ceil() as usize;
    let frac = idx_f - (lo as f64);
    let a = sorted[lo];
    let b = sorted[hi];
    a + (b - a) * frac
}

fn compute_stats(samples_ms: &[f64]) -> LatencyStats {
    let mut clean: Vec<f64> = samples_ms
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .collect();
    if clean.is_empty() {
        return LatencyStats {
            count: 0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            p999_ms: 0.0,
            max_ms: 0.0,
        };
    }
    clean.sort_by(|a, b| a.total_cmp(b));
    LatencyStats {
        count: clean.len(),
        p50_ms: quantile_sorted(&clean, 0.50),
        p95_ms: quantile_sorted(&clean, 0.95),
        p99_ms: quantile_sorted(&clean, 0.99),
        p999_ms: quantile_sorted(&clean, 0.999),
        max_ms: *clean.last().unwrap_or(&0.0),
    }
}

#[derive(Debug, Clone)]
struct ArmOutcome {
    arm: &'static str,
    runs: usize,
    compositor: LatencyStats,
    game: LatencyStats,
    hog: LatencyStats,
    compositor_hit_pct: f64,
    hog_completed: usize,
    passed: bool,
    detail: String,
}

fn evaluate_contention_arm(
    arm: &'static str,
    runs: usize,
    comp_ms: &[f64],
    game_ms: &[f64],
    hog_ms: &[f64],
    require_pass: bool,
) -> ArmOutcome {
    let comp_stats = compute_stats(comp_ms);
    let game_stats = compute_stats(game_ms);
    let hog_stats = compute_stats(hog_ms);
    let hits = comp_ms
        .iter()
        .filter(|v| v.is_finite() && **v <= COMP_DEADLINE_MS)
        .count();
    let hit_pct = if comp_ms.is_empty() {
        0.0
    } else {
        (hits as f64) * 100.0 / (comp_ms.len() as f64)
    };
    let ok = runs >= MIN_ARM_RUNS
        && !comp_ms.is_empty()
        && !game_ms.is_empty()
        && hit_pct >= COMP_HIT_MIN_PCT
        && game_stats.p99_ms < GAME_P99_LIMIT_MS
        && hog_stats.count > 0;
    let detail = if !require_pass {
        format!(
            "baseline recorded (comp_hit={hit_pct:.1}%, game_p99={:.2}ms, hog_done={})",
            game_stats.p99_ms, hog_stats.count
        )
    } else if ok {
        format!(
            "comp_hit={hit_pct:.2}% (>= {COMP_HIT_MIN_PCT}%), game_p99={:.2}ms (< {GAME_P99_LIMIT_MS}ms), hog_done={}",
            game_stats.p99_ms, hog_stats.count
        )
    } else {
        format!(
            "FAILED threshold: comp_hit={hit_pct:.2}%, game_p99={:.2}ms, hog_done={}",
            game_stats.p99_ms, hog_stats.count
        )
    };
    let hog_completed = hog_stats.count;
    ArmOutcome {
        arm,
        runs,
        compositor: comp_stats,
        game: game_stats,
        hog: hog_stats,
        compositor_hit_pct: hit_pct,
        hog_completed,
        passed: !require_pass || ok,
        detail,
    }
}

#[derive(Debug, Clone)]
struct ScenarioCheck {
    name: &'static str,
    passed: bool,
    skipped_hw: bool,
    detail: String,
}

#[derive(Debug, Clone)]
struct SuiteReport {
    dry_run: bool,
    node: String,
    runs_per_arm: usize,
    arms: Vec<ArmOutcome>,
    checks: Vec<ScenarioCheck>,
}

impl SuiteReport {
    fn all_passed(&self) -> bool {
        self.arms.iter().all(|a| a.passed) && self.checks.iter().all(|c| c.passed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PowerSnapshot {
    gfx_mhz: u32,
    gfx_min_mhz: u32,
    gfx_max_mhz: u32,
    active_soft_min_gfx_mhz: u32,
    workload_mask: u32,
    gfx_busy_pct: u32,
    gfx_holds: u32,
}

fn evaluate_adaptive_snapshot(snap: &PowerSnapshot) -> Result<(), String> {
    if snap.workload_mask & WL_FULL_SCREEN_3D != 0 {
        return Err(format!(
            "workload_mask {:#x} unexpectedly includes FULL_SCREEN_3D (0x02)",
            snap.workload_mask
        ));
    }
    if snap.workload_mask != WL_COMPUTE {
        return Err(format!(
            "light-2D lease expected COMPUTE (0x20) workload_mask, got {:#x}",
            snap.workload_mask
        ));
    }
    if snap.gfx_max_mhz > snap.gfx_min_mhz && snap.active_soft_min_gfx_mhz >= snap.gfx_max_mhz {
        return Err(format!(
            "soft_min ({}) pinned at gfx_max ({}) under light load",
            snap.active_soft_min_gfx_mhz, snap.gfx_max_mhz
        ));
    }
    Ok(())
}

fn evaluate_hung_vm_snapshot(snap: &PowerSnapshot) -> Result<(), String> {
    if snap.active_soft_min_gfx_mhz > snap.gfx_min_mhz && snap.active_soft_min_gfx_mhz != 0 {
        return Err(format!(
            "soft_min ({}) did not drop to baseline/min ({}) after >2s inactivity",
            snap.active_soft_min_gfx_mhz, snap.gfx_min_mhz
        ));
    }
    if snap.workload_mask != WL_DEFAULT {
        return Err(format!(
            "workload_mask ({:#x}) did not revert to DEFAULT ({WL_DEFAULT:#x}) after >2s inactivity",
            snap.workload_mask
        ));
    }
    Ok(())
}

fn evaluate_evict_results(
    low_ok: bool,
    normal_err: Option<i32>,
    high_err: Option<i32>,
    crit_err: Option<i32>,
    invalid_err: Option<i32>,
) -> Result<(), String> {
    if !low_ok {
        return Err("VRAM_EVICT(PRIO_LOW) failed".to_string());
    }
    for (label, err) in [
        ("PRIO_NORMAL", normal_err),
        ("PRIO_HIGH", high_err),
        ("PRIO_CRITICAL", crit_err),
    ] {
        if err != Some(libc::EPERM) {
            return Err(format!(
                "VRAM_EVICT({label}) expected EPERM ({}), got {err:?}",
                libc::EPERM
            ));
        }
    }
    if invalid_err != Some(libc::EINVAL) {
        return Err(format!(
            "VRAM_EVICT(invalid=99) expected EINVAL ({}), got {invalid_err:?}",
            libc::EINVAL
        ));
    }
    Ok(())
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn push_stats_json(out: &mut String, s: &LatencyStats) {
    let _ = write!(
        out,
        "{{\"count\":{},\"p50_ms\":{:.3},\"p95_ms\":{:.3},\"p99_ms\":{:.3},\"p999_ms\":{:.3},\"max_ms\":{:.3}}}",
        s.count, s.p50_ms, s.p95_ms, s.p99_ms, s.p999_ms, s.max_ms
    );
}

fn format_json(report: &SuiteReport) -> String {
    let mut out = String::with_capacity(2048);
    let _ = write!(
        out,
        "{{\"dry_run\":{},\"node\":{},\"runs_per_arm\":{},\"passed\":{},\"arms\":[",
        report.dry_run,
        json_escape(&report.node),
        report.runs_per_arm,
        report.all_passed()
    );
    for (i, arm) in report.arms.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"arm\":{},\"runs\":{},\"passed\":{},\"compositor_hit_pct\":{:.3},\"hog_completed\":{},\"detail\":{},\"compositor\":",
            json_escape(arm.arm),
            arm.runs,
            arm.passed,
            arm.compositor_hit_pct,
            arm.hog_completed,
            json_escape(&arm.detail)
        );
        push_stats_json(&mut out, &arm.compositor);
        out.push_str(",\"game\":");
        push_stats_json(&mut out, &arm.game);
        out.push_str(",\"hog\":");
        push_stats_json(&mut out, &arm.hog);
        out.push('}');
    }
    out.push_str("],\"checks\":[");
    for (i, c) in report.checks.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"name\":{},\"passed\":{},\"skipped_hw\":{},\"detail\":{}}}",
            json_escape(c.name),
            c.passed,
            c.skipped_hw,
            json_escape(&c.detail)
        );
    }
    out.push_str("]}");
    out
}

enum SchedNode {
    Sched(GpuSched),
    Ctl(GpuCtl),
}

impl SchedNode {
    fn open(force_ctl: bool) -> io::Result<(Self, &'static str)> {
        if !force_ctl {
            match GpuSched::open() {
                Ok(s) => return Ok((Self::Sched(s), "/dev/atrium-gpu0sched")),
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOENT | libc::EACCES | libc::EPERM)
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        let ctl = GpuCtl::open()?;
        Ok((Self::Ctl(ctl), "/dev/atrium-gpu0ctl"))
    }

    fn set_priority(&self, queue_fd: RawFd, priority: u32) -> io::Result<()> {
        match self {
            Self::Sched(s) => s.set_priority(queue_fd, priority),
            Self::Ctl(c) => c.set_priority(queue_fd, priority),
        }
    }

    fn set_deadline_window(&self, window_ns: u64) -> io::Result<()> {
        match self {
            Self::Sched(s) => s.set_deadline_window(window_ns),
            Self::Ctl(c) => c.set_deadline_window(window_ns),
        }
    }

    fn acquire_resp_lease(&self, ttl_ms: u32) -> io::Result<()> {
        match self {
            Self::Sched(s) => s.acquire_resp_lease(ttl_ms),
            Self::Ctl(c) => c.acquire_resp_lease(ttl_ms),
        }
    }

    fn release_resp_lease(&self) -> io::Result<()> {
        match self {
            Self::Sched(s) => s.release_resp_lease(),
            Self::Ctl(c) => c.release_resp_lease(),
        }
    }

    fn vram_evict(&self, max_priority: u32, target_bytes: u64) -> io::Result<(u64, u32, u32)> {
        let st = match self {
            Self::Sched(s) => s.vram_evict(max_priority, target_bytes)?,
            Self::Ctl(c) => c.vram_evict(max_priority, target_bytes)?,
        };
        Ok((st.freed_bytes, st.evicted_bos, st.suspended_queues))
    }
}

struct KqGuard(RawFd);

impl KqGuard {
    fn new() -> io::Result<Self> {
        // SAFETY: opening a kqueue descriptor owned by `KqGuard` until `Drop`.
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(kq))
    }

    fn arm_oneshot(&self, fds: &[RawFd], threshold: u64) -> io::Result<()> {
        for &fd in fds {
            // SAFETY: zero-initialized `libc::kevent` is portable across FreeBSD and macOS layouts.
            let mut chg: libc::kevent = unsafe { std::mem::zeroed() };
            chg.ident = fd as libc::uintptr_t;
            chg.filter = libc::EVFILT_READ;
            chg.flags = libc::EV_ADD | libc::EV_ONESHOT;
            chg.data = (threshold.min(i64::MAX as u64)) as _;
            // SAFETY: valid kevent change struct and live kqueue fd.
            if unsafe { libc::kevent(self.0, &chg, 1, ptr::null_mut(), 0, ptr::null()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn wait_one(&self, timeout_secs: libc::time_t) -> io::Result<RawFd> {
        // SAFETY: `libc::kevent` is a plain C struct where zero-initialization is valid; kernel overwrites it.
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        let ts = libc::timespec {
            tv_sec: timeout_secs,
            tv_nsec: 0,
        };
        // SAFETY: polling single event with bounded timeout on live kqueue fd.
        let rc = unsafe { libc::kevent(self.0, ptr::null(), 0, &mut ev, 1, &ts) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if rc == 0 {
            return Err(io::Error::other("syncobj fence timed out waiting on kqueue"));
        }
        if ev.flags & libc::EV_ERROR != 0 {
            return Err(io::Error::from_raw_os_error(ev.data as i32));
        }
        if ev.flags & libc::EV_EOF != 0 {
            let code = if ev.fflags != 0 { ev.fflags as i32 } else { libc::EIO };
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(ev.ident as RawFd)
    }
}

impl Drop for KqGuard {
    fn drop(&mut self) {
        // SAFETY: owns the kqueue descriptor opened in `KqGuard::new`.
        unsafe { libc::close(self.0) };
    }
}

fn type3(op: u32, body: u32) -> u32 {
    (PM4_TYPE3 << 30) | (((body - 1) & 0x3fff) << 16) | (op << 8)
}

fn words_to_bytes(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn build_sim_dispatch_ring<'a>(
    vm: &'a Vm<'a>,
    x: u32,
    y: u32,
    z: u32,
    keep: &mut Vec<Bo<'a>>,
) -> io::Result<(Bo<'a>, u32)> {
    let src = vm.alloc(4096, 0)?;
    let dst = vm.alloc(4096, 0)?;
    let ring = vm.alloc(4096, 0)?;
    let fence = vm.alloc(4096, 0)?;
    let fva = fence.gpu_va();
    let r: Vec<u32> = vec![
        type3(IT_SET_SH_REG, 6),
        SIM_COMPUTE_KERNEL,
        KERNEL_INC,
        (src.gpu_va() & 0xffff_ffff) as u32,
        (src.gpu_va() >> 32) as u32,
        (dst.gpu_va() & 0xffff_ffff) as u32,
        (dst.gpu_va() >> 32) as u32,
        type3(IT_DISPATCH_DIRECT, 3),
        x,
        y,
        z,
        type3(IT_RELEASE_MEM, 6),
        5u32 << 8,
        (2u32 << 29) | (2u32 << 24),
        (fva & 0xffff_ffff) as u32,
        (fva >> 32) as u32,
        (FENCE_MAGIC & 0xffff_ffff) as u32,
        (FENCE_MAGIC >> 32) as u32,
    ];
    ring.write(0, &words_to_bytes(&r))?;
    let n = r.len() as u32;
    keep.push(src);
    keep.push(dst);
    keep.push(fence);
    Ok((ring, n))
}

fn build_silicon_nop_dwords(nop_packets: usize) -> io::Result<Vec<u32>> {
    if nop_packets == 0 || nop_packets > SILICON_MAX_NOP_PKTS {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // PM4 Type-3 compute NOP packet of 8 dwords (header + 7 zero payload dwords),
    // matching `rdna4_v23_smoke.rs`: shader_type=1 (compute bit 1 = 0x2).
    let header = type3(IT_NOP, (SILICON_NOP_PKT_DW - 1) as u32) | 0x2u32;
    let mut words = Vec::with_capacity(nop_packets * SILICON_NOP_PKT_DW);
    for _ in 0..nop_packets {
        words.push(header);
        words.extend_from_slice(&[0u32; SILICON_NOP_PKT_DW - 1]);
    }
    Ok(words)
}

fn build_silicon_nop_ring<'a>(vm: &'a Vm<'a>, nop_packets: usize) -> io::Result<(Bo<'a>, u32)> {
    let words = build_silicon_nop_dwords(nop_packets)?;
    let bytes = words_to_bytes(&words);
    let bo = vm.alloc_exec(4096, BO_VRAM | BO_CPU_ACCESS)?;
    {
        let mut map = bo.mmap(true)?;
        map.as_mut_slice()[..bytes.len()].copy_from_slice(&bytes);
    }
    Ok((bo, words.len() as u32))
}

fn build_work_ring<'a>(
    gpu: &Gpu,
    vm: &'a Vm<'a>,
    nop_packets: usize,
    sim_grid: (u32, u32, u32),
    keep: &mut Vec<Bo<'a>>,
) -> io::Result<(Bo<'a>, u32)> {
    if gpu.is_gpusim() {
        build_sim_dispatch_ring(vm, sim_grid.0, sim_grid.1, sim_grid.2, keep)
    } else {
        build_silicon_nop_ring(vm, nop_packets)
    }
}

#[cfg(target_os = "freebsd")]
fn read_sysctl_u32(name: &str) -> Option<u32> {
    let cname = CString::new(name).ok()?;
    let mut val = 0u32;
    let mut len = std::mem::size_of::<u32>();
    // SAFETY: valid NUL-terminated sysctl name and output buffer of exact u32 size.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            (&mut val as *mut u32).cast::<libc::c_void>(),
            &mut len,
            ptr::null(),
            0,
        )
    };
    if rc == 0 && len == std::mem::size_of::<u32>() {
        Some(val)
    } else {
        None
    }
}

#[cfg(not(target_os = "freebsd"))]
fn read_sysctl_u32(_name: &str) -> Option<u32> {
    None
}

fn read_power_snapshot() -> Option<PowerSnapshot> {
    let p = "dev.atrium_gpu_amd_pci.0.power";
    Some(PowerSnapshot {
        gfx_mhz: read_sysctl_u32(&format!("{p}.gfx_mhz"))?,
        gfx_min_mhz: read_sysctl_u32(&format!("{p}.gfx_min_mhz"))?,
        gfx_max_mhz: read_sysctl_u32(&format!("{p}.gfx_max_mhz"))?,
        active_soft_min_gfx_mhz: read_sysctl_u32(&format!("{p}.active_soft_min_gfx_mhz"))?,
        workload_mask: read_sysctl_u32(&format!("{p}.workload_mask"))?,
        gfx_busy_pct: read_sysctl_u32(&format!("{p}.gfx_busy_pct"))?,
        gfx_holds: read_sysctl_u32(&format!("{p}.gfx_holds"))?,
    })
}

fn wait_fences_for_round(
    kq: &KqGuard,
    comp_fd: RawFd,
    game_fd: RawFd,
    hog_fd: RawFd,
    t0: Instant,
) -> io::Result<(f64, f64, f64)> {
    let (mut c_ms, mut g_ms, mut h_ms) = (None, None, None);
    for _ in 0..3 {
        let fd = kq.wait_one(5)?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if fd == comp_fd && c_ms.is_none() {
            c_ms = Some(ms);
        } else if fd == game_fd && g_ms.is_none() {
            g_ms = Some(ms);
        } else if fd == hog_fd && h_ms.is_none() {
            h_ms = Some(ms);
        }
    }
    Ok((
        c_ms.ok_or_else(|| io::Error::other("compositor fence missing"))?,
        g_ms.ok_or_else(|| io::Error::other("game fence missing"))?,
        h_ms.ok_or_else(|| io::Error::other("hog fence missing"))?,
    ))
}

fn run_contention_arm(
    gpu: &Gpu,
    sched: &SchedNode,
    arm: &'static str,
    runs: usize,
    frames_per_run: usize,
    game_mode_on: bool,
) -> io::Result<ArmOutcome> {
    let mut comp_samples = Vec::with_capacity(runs * frames_per_run);
    let mut game_samples = Vec::with_capacity(runs * frames_per_run);
    let mut hog_samples = Vec::with_capacity(runs * frames_per_run);

    sched.set_deadline_window(if game_mode_on { 16_666_667 } else { 0 })?;

    for _run_idx in 0..runs {
        let comp_vm = gpu.create_vm()?;
        let game_vm = gpu.create_vm()?;
        let hog_vm = gpu.create_vm()?;

        let comp_q: OwnedFd = comp_vm.create_queue_fd(ENGINE_COMPUTE, PRIORITY_NORMAL, 0)?;
        let game_q: OwnedFd = game_vm.create_queue_fd(ENGINE_COMPUTE, PRIORITY_NORMAL, 0)?;
        let hog_q: OwnedFd = hog_vm.create_queue_fd(ENGINE_COMPUTE, PRIORITY_NORMAL, 0)?;

        if game_mode_on {
            sched.set_priority(comp_q.as_raw_fd(), PRIORITY_CRITICAL)?;
            sched.set_priority(game_q.as_raw_fd(), PRIORITY_HIGH)?;
            sched.set_priority(hog_q.as_raw_fd(), PRIORITY_LOW)?;
        }

        let so_comp = gpu.create_syncobj()?;
        let so_game = gpu.create_syncobj()?;
        let so_hog = gpu.create_syncobj()?;

        let mut keep_comp = Vec::new();
        let mut keep_game = Vec::new();
        let mut keep_hog = Vec::new();
        let (ring_comp, n_comp) = build_work_ring(gpu, &comp_vm, 1, (1, 1, 1), &mut keep_comp)?;
        let (ring_game, n_game) = build_work_ring(gpu, &game_vm, 32, (2, 1000, 8000), &mut keep_game)?;
        let (ring_hog, n_hog) = build_work_ring(gpu, &hog_vm, 120, (5, 1000, 20000), &mut keep_hog)?;

        let kq = KqGuard::new()?;
        let fds = [so_comp.as_raw_fd(), so_game.as_raw_fd(), so_hog.as_raw_fd()];

        for f in 1..=(frames_per_run as u64) {
            kq.arm_oneshot(&fds, f)?;
            let t0 = Instant::now();
            hog_vm.submit_on_fd(
                hog_q.as_raw_fd(),
                &ring_hog,
                n_hog,
                Some((&so_hog, f)),
                if game_mode_on { 50_000_000 } else { 0 },
            )?;
            game_vm.submit_on_fd(
                game_q.as_raw_fd(),
                &ring_game,
                n_game,
                Some((&so_game, f)),
                if game_mode_on { 12_000_000 } else { 0 },
            )?;
            comp_vm.submit_on_fd(
                comp_q.as_raw_fd(),
                &ring_comp,
                n_comp,
                Some((&so_comp, f)),
                if game_mode_on { 4_000_000 } else { 0 },
            )?;
            let (c, g, h) = wait_fences_for_round(
                &kq,
                so_comp.as_raw_fd(),
                so_game.as_raw_fd(),
                so_hog.as_raw_fd(),
                t0,
            )?;
            comp_samples.push(c);
            game_samples.push(g);
            hog_samples.push(h);
        }
    }

    sched.set_deadline_window(0)?;
    Ok(evaluate_contention_arm(
        arm,
        runs,
        &comp_samples,
        &game_samples,
        &hog_samples,
        game_mode_on,
    ))
}

fn run_adaptive_check(gpu: &Gpu, sched: &SchedNode) -> io::Result<ScenarioCheck> {
    // Negative control: out-of-bounds TTL must be rejected before hardware touch.
    if let Err(e) = sched.acquire_resp_lease(RESP_LEASE_MIN_MS - 1) {
        if e.raw_os_error() != Some(libc::EINVAL) {
            return Ok(ScenarioCheck {
                name: "adaptive",
                passed: false,
                skipped_hw: false,
                detail: format!("short TTL expected EINVAL, got {e}"),
            });
        }
    } else {
        return Ok(ScenarioCheck {
            name: "adaptive",
            passed: false,
            skipped_hw: false,
            detail: "short TTL (<5000ms) was unexpectedly accepted".to_string(),
        });
    }

    let vm = gpu.create_vm()?;
    let q = vm.create_queue_fd(ENGINE_COMPUTE, PRIORITY_NORMAL, 0)?;
    let so = gpu.create_syncobj()?;
    let mut keep = Vec::new();
    let (ring, n) = build_work_ring(gpu, &vm, 1, (1, 1, 1), &mut keep)?;

    sched.acquire_resp_lease((RESP_LEASE_MIN_MS + RESP_LEASE_MAX_MS) / 2)?;
    vm.submit_on_fd(q.as_raw_fd(), &ring, n, Some((&so, 1)), 0)?;
    so.wait(1, 3_000)?;

    let snap = read_power_snapshot();
    sched.release_resp_lease()?;

    match snap {
        Some(s) => match evaluate_adaptive_snapshot(&s) {
            Ok(()) => Ok(ScenarioCheck {
                name: "adaptive",
                passed: true,
                skipped_hw: false,
                detail: format!(
                    "light-2D adaptive ok: gfx={}MHz soft_min={}MHz (min={} max={}), mask={:#x}",
                    s.gfx_mhz, s.active_soft_min_gfx_mhz, s.gfx_min_mhz, s.gfx_max_mhz, s.workload_mask
                ),
            }),
            Err(reason) => Ok(ScenarioCheck {
                name: "adaptive",
                passed: false,
                skipped_hw: false,
                detail: reason,
            }),
        },
        None => Ok(ScenarioCheck {
            name: "adaptive",
            passed: true,
            skipped_hw: true,
            detail: "RESP_LEASE acquire/release + light submit ok (SMU power sysctl absent on gpusim)".to_string(),
        }),
    }
}

fn run_hung_vm_check(gpu: &Gpu, sched: &SchedNode) -> io::Result<ScenarioCheck> {
    let vm = gpu.create_vm()?;
    let q = vm.create_queue_fd(ENGINE_COMPUTE, PRIORITY_NORMAL, 0)?;
    let so = gpu.create_syncobj()?;
    let mut keep = Vec::new();
    let (ring, n) = build_work_ring(gpu, &vm, 1, (1, 1, 1), &mut keep)?;

    // Acquire a 10 s responsiveness lease and perform one submit, then simulate
    // a hung process holding its VM/queue open without any further submissions.
    sched.acquire_resp_lease(RESP_LEASE_MAX_MS)?;
    vm.submit_on_fd(q.as_raw_fd(), &ring, n, Some((&so, 1)), 0)?;
    so.wait(1, 3_000)?;

    std::thread::sleep(Duration::from_millis(HUNG_WAIT_MS));
    let snap = read_power_snapshot();
    sched.release_resp_lease()?;
    drop(ring);
    drop(keep);
    drop(so);
    drop(q);
    drop(vm);

    match snap {
        Some(s) => match evaluate_hung_vm_snapshot(&s) {
            Ok(()) => Ok(ScenarioCheck {
                name: "hung-vm",
                passed: true,
                skipped_hw: false,
                detail: format!(
                    "hung VM dropped clocks within <=2s despite open VM: soft_min={}MHz mask={:#x}",
                    s.active_soft_min_gfx_mhz, s.workload_mask
                ),
            }),
            Err(reason) => Ok(ScenarioCheck {
                name: "hung-vm",
                passed: false,
                skipped_hw: false,
                detail: reason,
            }),
        },
        None => Ok(ScenarioCheck {
            name: "hung-vm",
            passed: true,
            skipped_hw: true,
            detail: "hung-VM >2s inactivity + open-VM lease release ok (SMU power sysctl absent on gpusim)".to_string(),
        }),
    }
}

fn run_evict_check(gpu: &Gpu, sched: &SchedNode) -> io::Result<ScenarioCheck> {
    let vm = gpu.create_vm()?;
    let q_low = vm.create_queue_fd(ENGINE_COMPUTE, PRIORITY_LOW, QUEUE_FLAG_EXPLICIT_PRIO)?;
    let _vram_bo = vm.alloc(64 * 1024, BO_VRAM)?;
    let _keep_q = q_low;

    let low_res = sched.vram_evict(PRIORITY_LOW, 0);
    let norm_err = sched.vram_evict(PRIORITY_NORMAL, 0).err().and_then(|e| e.raw_os_error());
    let high_err = sched.vram_evict(PRIORITY_HIGH, 0).err().and_then(|e| e.raw_os_error());
    let crit_err = sched.vram_evict(PRIORITY_CRITICAL, 0).err().and_then(|e| e.raw_os_error());
    let inv_err = sched.vram_evict(99, 0).err().and_then(|e| e.raw_os_error());

    let detail_stats = match &low_res {
        Ok((freed, bos, susp)) => format!("freed={freed}B bos={bos} suspended_q={susp}"),
        Err(e) => format!("low_evict_err={e}"),
    };
    match evaluate_evict_results(low_res.is_ok(), norm_err, high_err, crit_err, inv_err) {
        Ok(()) => Ok(ScenarioCheck {
            name: "evict",
            passed: true,
            skipped_hw: false,
            detail: format!("{detail_stats}; >LOW refused with EPERM, invalid=99 EINVAL"),
        }),
        Err(reason) => Ok(ScenarioCheck {
            name: "evict",
            passed: false,
            skipped_hw: false,
            detail: format!("{reason} ({detail_stats})"),
        }),
    }
}

fn run_dry_run(cfg: &CliConfig) -> SuiteReport {
    let mut arms = Vec::new();
    let mut checks = Vec::new();

    if cfg.scenario.includes(Scenario::Contention) {
        let mut base_comp = Vec::new();
        let mut base_game = Vec::new();
        let mut base_hog = Vec::new();
        let mut gm_comp = Vec::new();
        let mut gm_game = Vec::new();
        let mut gm_hog = Vec::new();
        for r in 0..cfg.runs {
            for f in 0..cfg.frames_per_run {
                let jitter = ((r * 7 + f * 3) % 5) as f64 * 0.1;
                base_comp.push(28.0 + jitter);
                base_game.push(34.0 + jitter);
                base_hog.push(30.0 + jitter);

                gm_comp.push(1.4 + jitter * 0.25);
                gm_game.push(9.2 + jitter * 0.4);
                gm_hog.push(31.0 + jitter);
            }
        }
        arms.push(evaluate_contention_arm(
            "baseline",
            cfg.runs,
            &base_comp,
            &base_game,
            &base_hog,
            false,
        ));
        arms.push(evaluate_contention_arm(
            "game_mode",
            cfg.runs,
            &gm_comp,
            &gm_game,
            &gm_hog,
            true,
        ));
    }

    if cfg.scenario.includes(Scenario::Adaptive) {
        let snap = PowerSnapshot {
            gfx_mhz: 450,
            gfx_min_mhz: 400,
            gfx_max_mhz: 3100,
            active_soft_min_gfx_mhz: 400,
            workload_mask: WL_COMPUTE,
            gfx_busy_pct: 14,
            gfx_holds: 0,
        };
        let res = evaluate_adaptive_snapshot(&snap);
        checks.push(ScenarioCheck {
            name: "adaptive",
            passed: res.is_ok(),
            skipped_hw: true,
            detail: res
                .err()
                .unwrap_or_else(|| "dry-run adaptive light-2D policy check passed".to_string()),
        });
    }

    if cfg.scenario.includes(Scenario::HungVm) {
        let snap = PowerSnapshot {
            gfx_mhz: 400,
            gfx_min_mhz: 400,
            gfx_max_mhz: 3100,
            active_soft_min_gfx_mhz: 0,
            workload_mask: WL_DEFAULT,
            gfx_busy_pct: 0,
            gfx_holds: 0,
        };
        let res = evaluate_hung_vm_snapshot(&snap);
        checks.push(ScenarioCheck {
            name: "hung-vm",
            passed: res.is_ok(),
            skipped_hw: true,
            detail: res
                .err()
                .unwrap_or_else(|| "dry-run hung-VM <=2s release policy check passed".to_string()),
        });
    }

    if cfg.scenario.includes(Scenario::Evict) {
        let res = evaluate_evict_results(
            true,
            Some(libc::EPERM),
            Some(libc::EPERM),
            Some(libc::EPERM),
            Some(libc::EINVAL),
        );
        checks.push(ScenarioCheck {
            name: "evict",
            passed: res.is_ok(),
            skipped_hw: true,
            detail: res
                .err()
                .unwrap_or_else(|| "dry-run VRAM_EVICT priority cap policy check passed".to_string()),
        });
    }

    SuiteReport {
        dry_run: true,
        node: "dry-run".to_string(),
        runs_per_arm: cfg.runs,
        arms,
        checks,
    }
}

fn run_live(cfg: &CliConfig) -> io::Result<SuiteReport> {
    let gpu = Gpu::open()?;
    let (sched, node_name) = SchedNode::open(cfg.force_ctl)?;
    let mut arms = Vec::new();
    let mut checks = Vec::new();

    if cfg.scenario.includes(Scenario::Contention) {
        arms.push(run_contention_arm(
            &gpu,
            &sched,
            "baseline",
            cfg.runs,
            cfg.frames_per_run,
            false,
        )?);
        arms.push(run_contention_arm(
            &gpu,
            &sched,
            "game_mode",
            cfg.runs,
            cfg.frames_per_run,
            true,
        )?);
    }
    if cfg.scenario.includes(Scenario::Adaptive) {
        checks.push(run_adaptive_check(&gpu, &sched)?);
    }
    if cfg.scenario.includes(Scenario::HungVm) {
        checks.push(run_hung_vm_check(&gpu, &sched)?);
    }
    if cfg.scenario.includes(Scenario::Evict) {
        checks.push(run_evict_check(&gpu, &sched)?);
    }

    Ok(SuiteReport {
        dry_run: false,
        node: node_name.to_string(),
        runs_per_arm: cfg.runs,
        arms,
        checks,
    })
}

fn main() {
    let cfg = match parse_args(std::env::args()) {
        Ok(c) => c,
        Err(msg) if msg == "HELP" => {
            println!("usage: game_mode_contention [--runs N>=3] [--frames N] [--scenario all|contention|adaptive|evict|hung-vm] [--json] [--dry-run] [--ctl]");
            return;
        }
        Err(msg) => {
            eprintln!("error: {msg}");
            std::process::exit(2);
        }
    };

    let report = if cfg.dry_run {
        run_dry_run(&cfg)
    } else {
        match run_live(&cfg) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("FAILED ({}): {e}", cfg.scenario.as_str());
                std::process::exit(1);
            }
        }
    };

    if cfg.json {
        println!("{}", format_json(&report));
    } else {
        println!(
            "game_mode_contention: node={} dry_run={} runs_per_arm={}",
            report.node, report.dry_run, report.runs_per_arm
        );
        for arm in &report.arms {
            println!(
                "  arm={:<9} passed={} comp_p50={:.2}ms comp_p99={:.2}ms comp_p99.9={:.2}ms game_p99={:.2}ms hog_done={} ({})",
                arm.arm,
                arm.passed,
                arm.compositor.p50_ms,
                arm.compositor.p99_ms,
                arm.compositor.p999_ms,
                arm.game.p99_ms,
                arm.hog_completed,
                arm.detail
            );
        }
        for c in &report.checks {
            println!(
                "  check={:<8} passed={} skipped_hw={} ({})",
                c.name, c.passed, c.skipped_hw, c.detail
            );
        }
    }

    if !report.all_passed() {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_validation_enforces_three_runs_and_known_scenarios() {
        let def = parse_args(["game_mode_contention"]).unwrap();
        assert_eq!(def.runs, 3);
        assert_eq!(def.scenario, Scenario::All);
        assert!(!def.json && !def.dry_run);

        let err_runs = parse_args(["game_mode_contention", "--runs", "2"]).unwrap_err();
        assert!(err_runs.contains(">= 3"));
        assert!(parse_args(["game_mode_contention", "--runs", "0"]).is_err());
        assert!(parse_args(["game_mode_contention", "--frames", "0"]).is_err());
        assert!(parse_args(["game_mode_contention", "--scenario", "bogus"]).is_err());
        assert!(parse_args(["game_mode_contention", "--unknown"]).is_err());

        let parsed = parse_args([
            "game_mode_contention",
            "--runs",
            "5",
            "--frames",
            "32",
            "--scenario",
            "hung-vm",
            "--json",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(parsed.runs, 5);
        assert_eq!(parsed.frames_per_run, 32);
        assert_eq!(parsed.scenario, Scenario::HungVm);
        assert!(parsed.json && parsed.dry_run);
    }

    #[test]
    fn percentile_math_and_non_finite_filtering() {
        let empty = compute_stats(&[]);
        assert_eq!(empty.count, 0);
        assert_eq!(empty.p99_ms, 0.0);

        let single = compute_stats(&[4.5]);
        assert_eq!(single.count, 1);
        assert!((single.p50_ms - 4.5).abs() < 1e-9);
        assert!((single.p999_ms - 4.5).abs() < 1e-9);

        let mut samples: Vec<f64> = (1..=100).rev().map(|v| v as f64).collect();
        samples.push(f64::NAN);
        samples.push(-3.0);
        let st = compute_stats(&samples);
        assert_eq!(st.count, 100);
        assert!((st.p50_ms - 50.5).abs() < 1e-6);
        assert!((st.p95_ms - 95.05).abs() < 1e-6);
        assert!((st.p99_ms - 99.01).abs() < 1e-6);
        assert!((st.p999_ms - 99.901).abs() < 1e-6);
        assert!((st.max_ms - 100.0).abs() < 1e-6);
    }

    #[test]
    fn contention_pass_fail_thresholds_catch_regressions() {
        let comp_ok = vec![1.5; 200];
        let game_ok = vec![10.0; 200];
        let hog_ok = vec![30.0; 200];
        let pass = evaluate_contention_arm("game_mode", 3, &comp_ok, &game_ok, &hog_ok, true);
        assert!(pass.passed);
        assert_eq!(pass.compositor_hit_pct, 100.0);

        // Compositor hit < 99% must fail Game Mode arm.
        let mut comp_slip = vec![1.5; 100];
        comp_slip[0] = 17.5;
        comp_slip[1] = 18.0; // 98.0% < 99%
        let fail_comp = evaluate_contention_arm("game_mode", 3, &comp_slip, &game_ok, &hog_ok, true);
        assert!(!fail_comp.passed);

        // Game p99 >= 16.6 ms must fail.
        let game_slow = vec![16.7; 50];
        let fail_game = evaluate_contention_arm("game_mode", 3, &comp_ok, &game_slow, &hog_ok, true);
        assert!(!fail_game.passed);

        // Zero hog progress (starvation) must fail.
        let fail_starve = evaluate_contention_arm("game_mode", 3, &comp_ok, &game_ok, &[], true);
        assert!(!fail_starve.passed);

        // Fewer than 3 runs must fail even with good frame latencies.
        let fail_runs = evaluate_contention_arm("game_mode", 2, &comp_ok, &game_ok, &hog_ok, true);
        assert!(!fail_runs.passed);
    }

    #[test]
    fn adaptive_hung_vm_and_evict_negative_controls() {
        let good_light = PowerSnapshot {
            gfx_mhz: 500,
            gfx_min_mhz: 400,
            gfx_max_mhz: 3100,
            active_soft_min_gfx_mhz: 400,
            workload_mask: WL_COMPUTE,
            gfx_busy_pct: 12,
            gfx_holds: 0,
        };
        assert!(evaluate_adaptive_snapshot(&good_light).is_ok());

        // Pinned max P-state or FULL_SCREEN_3D must fail adaptive check.
        assert!(evaluate_adaptive_snapshot(&PowerSnapshot {
            active_soft_min_gfx_mhz: 3100,
            ..good_light
        })
        .is_err());
        assert!(evaluate_adaptive_snapshot(&PowerSnapshot {
            workload_mask: WL_COMPUTE | WL_FULL_SCREEN_3D,
            ..good_light
        })
        .is_err());

        // Hung-VM must revert both soft_min and workload_mask.
        let good_hung = PowerSnapshot {
            gfx_mhz: 400,
            gfx_min_mhz: 400,
            gfx_max_mhz: 3100,
            active_soft_min_gfx_mhz: 0,
            workload_mask: WL_DEFAULT,
            gfx_busy_pct: 0,
            gfx_holds: 0,
        };
        assert!(evaluate_hung_vm_snapshot(&good_hung).is_ok());
        assert!(evaluate_hung_vm_snapshot(&PowerSnapshot {
            active_soft_min_gfx_mhz: 2000,
            ..good_hung
        })
        .is_err());
        assert!(evaluate_hung_vm_snapshot(&PowerSnapshot {
            workload_mask: WL_COMPUTE,
            ..good_hung
        })
        .is_err());

        // Evict negative controls: EPERM for > LOW, EINVAL for out-of-range.
        assert!(evaluate_evict_results(
            true,
            Some(libc::EPERM),
            Some(libc::EPERM),
            Some(libc::EPERM),
            Some(libc::EINVAL)
        )
        .is_ok());
        assert!(evaluate_evict_results(
            true,
            None, // unexpectedly succeeded on NORMAL
            Some(libc::EPERM),
            Some(libc::EPERM),
            Some(libc::EINVAL)
        )
        .is_err());
        assert!(evaluate_evict_results(
            false,
            Some(libc::EPERM),
            Some(libc::EPERM),
            Some(libc::EPERM),
            Some(libc::EINVAL)
        )
        .is_err());
    }

    #[test]
    fn dry_run_and_json_output_well_formed_and_bounded() {
        let cfg = parse_args(["game_mode_contention", "--dry-run", "--json"]).unwrap();
        let rep = run_dry_run(&cfg);
        assert!(rep.all_passed());
        assert_eq!(rep.arms.len(), 2);
        assert_eq!(rep.checks.len(), 3);
        let j = format_json(&rep);
        assert!(j.starts_with('{') && j.ends_with('}'));
        assert!(j.len() < 8192);
        assert!(j.contains("\"dry_run\":true"));
        assert!(j.contains("\"runs_per_arm\":3"));
        assert!(j.contains("\"passed\":true"));
        assert!(j.contains("\"p999_ms\""));

        // Escaping prevents malformed JSON on special characters.
        let esc = json_escape("a\"b\\c\n");
        assert_eq!(esc, "\"a\\\"b\\\\c\\n\"");
    }

    #[test]
    fn silicon_nop_packet_builder_bounds_and_encoding() {
        let one = build_silicon_nop_dwords(1).unwrap();
        assert_eq!(one.len(), SILICON_NOP_PKT_DW);
        assert_eq!(one[0], 0xc006_1002);
        assert!(!one.contains(&SIM_COMPUTE_KERNEL));

        let hog = build_silicon_nop_dwords(120).unwrap();
        assert_eq!(hog.len(), 120 * SILICON_NOP_PKT_DW);
        assert!(hog.len() * 4 <= 4096);

        assert!(build_silicon_nop_dwords(0).is_err());
        assert!(build_silicon_nop_dwords(SILICON_MAX_NOP_PKTS + 1).is_err());
    }
}
