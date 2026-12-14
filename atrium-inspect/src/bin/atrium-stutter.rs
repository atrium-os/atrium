//! `atrium-stutter` — CLI stutter-attribution inspector (`docs/spec/game-mode.md` §10).
//!
//! Combines `frescod` `frame_stats` snapshots, FreeBSD Laminar/PSI/AMD GPU
//! sysctls, and `moderamend-status.sock` fail-open live status to classify
//! `PreventableContention` vs `GpuWorkloadBound` workload saturation.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use atrium_inspect::stutter::{
    classify_stutter, format_cli_report, format_json_report, parse_frescod_snapshot_json,
    parse_telemetry_kv, query_moderamen_status_fail_open, read_bounded_regular_file,
    GpuThrottleReason, StatusSummary, StutterSample, DEFAULT_MODERAMEN_STATUS_SOCK,
};

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOpts {
    json: bool,
    live: bool,
    help: bool,
    frame_stats: Option<PathBuf>,
    status_sock: Option<PathBuf>,
}

fn parse_args<I>(args: I) -> Result<CliOpts, String>
where
    I: IntoIterator<Item = String>,
{
    let mut opts = CliOpts::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                opts.help = true;
                return Ok(opts);
            }
            "--json" => opts.json = true,
            "--live" => opts.live = true,
            "--frame-stats" => {
                let val = it
                    .next()
                    .ok_or_else(|| "--frame-stats requires a file path".to_string())?;
                opts.frame_stats = Some(PathBuf::from(val));
            }
            "--status-sock" => {
                let val = it
                    .next()
                    .ok_or_else(|| "--status-sock requires a socket path".to_string())?;
                opts.status_sock = Some(PathBuf::from(val));
            }
            other => {
                if let Some(p) = other.strip_prefix("--frame-stats=") {
                    if p.is_empty() {
                        return Err("--frame-stats= requires a non-empty path".into());
                    }
                    opts.frame_stats = Some(PathBuf::from(p));
                } else if let Some(p) = other.strip_prefix("--status-sock=") {
                    if p.is_empty() {
                        return Err("--status-sock= requires a non-empty path".into());
                    }
                    opts.status_sock = Some(PathBuf::from(p));
                } else {
                    return Err(format!("unknown argument: {other}"));
                }
            }
        }
    }
    if !opts.live && opts.frame_stats.is_none() {
        opts.live = true;
    }
    Ok(opts)
}

#[cfg(target_os = "freebsd")]
fn sysctl_bytes<const N: usize>(name: &str) -> Option<[u8; N]> {
    let cname = CString::new(name).ok()?;
    let mut buf = [0u8; N];
    let mut len = N;
    // SAFETY: `cname` is NUL-terminated; `buf` is stack-allocated with exact byte length `N`.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && len == N {
        Some(buf)
    } else {
        None
    }
}

#[cfg(target_os = "freebsd")]
fn sysctl_i32(name: &str) -> Option<i32> {
    sysctl_bytes::<4>(name).map(i32::from_ne_bytes)
}

#[cfg(target_os = "freebsd")]
fn sysctl_u32(name: &str) -> Option<u32> {
    sysctl_bytes::<4>(name).map(u32::from_ne_bytes)
}

#[cfg(target_os = "freebsd")]
fn sysctl_u64(name: &str) -> Option<u64> {
    sysctl_bytes::<8>(name).map(u64::from_ne_bytes)
}

#[cfg(target_os = "freebsd")]
fn collect_live_sysctls(sample: &mut StutterSample) {
    if let Some(v) = sysctl_i32("kern.pressure.memory.avg10") {
        sample.memory.some_avg10_bp = v.clamp(0, 10_000) as u32;
    }
    if let Some(v) = sysctl_i32("kern.pressure.memory.full_avg10") {
        sample.memory.full_avg10_bp = v.clamp(0, 10_000) as u32;
    }
    if let Some(v) = sysctl_i32("kern.pressure.memory.nstalled") {
        sample.memory.nstalled = v;
    }
    if let Some(v) = sysctl_u32("dev.atrium_gpu_amd_pci.0.power.gfx_busy_pct") {
        sample.gpu.gfx_busy_pct = v.min(100) as u8;
    }
    if let Some(v) = sysctl_u32("dev.atrium_gpu_amd_pci.0.power.gfx_mhz") {
        sample.gpu.gfx_mhz = v;
    }
    if let Some(mask) = sysctl_u32("dev.atrium_gpu_amd_pci.0.power.throttle") {
        sample.gpu.throttle = match mask {
            0 => GpuThrottleReason::None,
            1 => GpuThrottleReason::Thermal,
            2 => GpuThrottleReason::PowerCap,
            4 => GpuThrottleReason::Edc,
            other => GpuThrottleReason::Combined(other),
        };
    }
    if let Some(v) = sysctl_i32("kern.sched.effective_power_policy")
        .or_else(|| sysctl_i32("kern.sched.power_policy"))
    {
        sample.laminar.effective_power_policy = v.clamp(0, 10) as u32;
    }
    if let Some(v) = sysctl_u64("kern.sched.lane_misses_total") {
        sample.laminar.deadline_misses = v;
    }
}

#[cfg(not(target_os = "freebsd"))]
fn collect_live_sysctls(_sample: &mut StutterSample) {
    // Live FreeBSD sysctls (`kern.pressure.memory`, `dev.atrium_gpu_amd_pci.0.power.*`,
    // `kern.sched.effective_power_policy`) are unavailable on non-FreeBSD dev hosts;
    // keep zeroed defaults unless supplied via `--frame-stats`.
    let _ = (GpuThrottleReason::None, std::mem::size_of::<CString>());
}

fn load_frame_stats_file(path: &Path) -> Result<StutterSample, String> {
    let text = read_bounded_regular_file(path)?;
    if text.trim_start().starts_with('{') {
        let frame = parse_frescod_snapshot_json(&text)?;
        Ok(StutterSample {
            frame,
            ..Default::default()
        })
    } else {
        parse_telemetry_kv(&text)
    }
}

fn run(opts: &CliOpts) -> Result<String, String> {
    let mut sample = if let Some(ref path) = opts.frame_stats {
        load_frame_stats_file(path)?
    } else {
        StutterSample::default()
    };

    if opts.live {
        collect_live_sysctls(&mut sample);
    }

    let status: Option<StatusSummary> = if let Some(ref sock) = opts.status_sock {
        Some(query_moderamen_status_fail_open(
            sock,
            Duration::from_millis(120),
        ))
    } else if opts.live {
        Some(query_moderamen_status_fail_open(
            Path::new(DEFAULT_MODERAMEN_STATUS_SOCK),
            Duration::from_millis(120),
        ))
    } else {
        None
    };

    let attr = classify_stutter(&sample);
    if opts.json {
        return Ok(format_json_report(&sample, &attr, status.as_ref()));
    }

    let mut report = format_cli_report(&sample, &attr);
    if let Some(st) = status {
        if !st.reachable {
            report.push_str("  game_mode_status: unavailable (fail-open)\n");
        } else if st.active {
            report.push_str(&format!(
                "  game_mode_status: active (owner={}, jail={})\n",
                st.owner.as_deref().unwrap_or("-"),
                st.game_jail.as_deref().unwrap_or("-"),
            ));
        } else {
            report.push_str("  game_mode_status: inactive\n");
        }
    }
    Ok(report)
}

fn usage() -> &'static str {
    "Usage: atrium-stutter [--live] [--frame-stats <path>] [--status-sock <path>] [--json]"
}

fn main() -> ExitCode {
    let opts = match parse_args(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("atrium-stutter: {e}\n{}", usage());
            return ExitCode::from(2);
        }
    };
    if opts.help {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    match run(&opts) {
        Ok(out) => {
            print!("{out}");
            if !out.ends_with('\n') {
                println!();
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("atrium-stutter: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    #[test]
    fn cli_rejects_symlinks_and_oversized_frame_stats() {
        let dir = std::env::temp_dir().join(format!("atrium-stutter-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let real = dir.join("real.kv");
        fs::write(&real, "frames_per_sec = 60.0\n").unwrap();
        let link = dir.join("link.kv");
        symlink(&real, &link).unwrap();
        assert!(load_frame_stats_file(&link).is_err());

        let big = dir.join("big.kv");
        fs::write(&big, "a = 1\n".repeat(4096)).unwrap();
        assert!(load_frame_stats_file(&big).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_replays_kv_and_frescod_json_and_queries_status_sock_fail_open() {
        let dir =
            std::env::temp_dir().join(format!("atrium-stutter-run-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. Offline KV replay -> PreventableContention JSON
        let kv_path = dir.join("sample.kv");
        fs::write(
            &kv_path,
            "frames_per_sec = 80.0\nframe_p50_ms = 12.5\nframe_p95_ms = 19.0\nframe_p99_9_ms = 24.0\ntarget_period_us = 16667\nmissed_vblanks = 8\ntotal_vblanks = 200\ngfx_busy_pct = 97\ngfx_mhz = 2400\npreemption_wait_us = 6200\neffective_power_policy = 9\n",
        )
        .unwrap();

        let missing_sock = dir.join("missing.sock");
        let opts = parse_args([
            "--frame-stats".to_string(),
            kv_path.display().to_string(),
            "--status-sock".to_string(),
            missing_sock.display().to_string(),
            "--json".to_string(),
        ])
        .unwrap();
        let out = run(&opts).unwrap();
        assert!(out.contains("\"class\":\"preventable_contention\""));
        assert!(out.contains("\"cause\":\"gpu_preemption_wait\""));
        assert!(out.contains("\"reachable\":false"));

        // 2. Live status socket active payload + frescod StutterAttributionSnapshot JSON replay
        let json_path = dir.join("frescod.json");
        fs::write(
            &json_path,
            r#"{"total_frames":120,"missed_vblanks":0,"direct_scanout_frames":120,"composed_frames":0,"target_period_us":8333,"p50_ms":8.300,"p95_ms":8.600,"p99_ms":8.900,"p99_9_ms":9.100,"max_ms":9.500,"last_frame_ms":8.300,"sample_count":120}"#,
        )
        .unwrap();
        let sock_path = dir.join("status.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let t = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let payload =
                br#"{"active":true,"owner":"ada","game_jail":["app-racer--0",42]}"#;
            conn.write_all(&(payload.len() as u32).to_le_bytes())
                .unwrap();
            conn.write_all(payload).unwrap();
        });
        let opts2 = parse_args([
            format!("--frame-stats={}", json_path.display()),
            format!("--status-sock={}", sock_path.display()),
            "--json".to_string(),
        ])
        .unwrap();
        let out2 = run(&opts2).unwrap();
        t.join().unwrap();
        assert!(out2.contains("\"class\":\"smooth\""));
        assert!(out2.contains("\"active\":true"));
        assert!(out2.contains("\"owner\":\"ada\""));
        assert!(out2.contains("\"game_jail\":\"app-racer--0\""));
        assert!(out2.contains("\"game_jail_gen\":42"));

        assert!(parse_args(["--bogus".to_string()]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
