//! Bounded per-frame timing collector and statistical report writer.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use bevy::app::AppExit;
use bevy::prelude::*;

use crate::config::BenchConfig;
use crate::scene::SceneStats;

/// Hard upper bound on stored frame samples so unbounded windowed sessions
/// never grow memory without limit (rolling ring buffer after cap).
const MAX_STORED_SAMPLES: usize = 60_000;

/// Hardware GPU pass durations in microseconds: `(count, [p10, median, p90])`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPassSummary {
    pub shadow: (usize, [u64; 3]),
    pub depth_prepass: (usize, [u64; 3]),
    pub scene_colour: (usize, [u64; 3]),
    pub show: (usize, [u64; 3]),
}

#[derive(Resource)]
pub struct BenchMetrics {
    pub backend_name: String,
    pub adapter_name: String,
    pub total_frames: u32,
    pub warmup_frames: u32,
    pub target_measured_frames: u32,
    pub last_tick: Option<Instant>,
    pub frame_us: Vec<u64>,
    pub ring_cursor: usize,
    pub defer_report: bool,
    pub ready_to_report: bool,
    pub reported: bool,
    /// Effective depth pre-pass setting on `atrium-native` (includes env overrides).
    pub depth_prepass: Option<bool>,
    /// Effective Step 1.4 Visibility Buffer setting on `atrium-native`.
    pub visbuf: Option<bool>,
    /// Effective auto-instancing setting on `atrium-native`.
    pub auto_batch: Option<bool>,
    /// Auto-instancing stats from the final extracted frame (`(batches, batched_instances, draw_units)`).
    pub batch_stats: Option<(usize, usize, usize)>,
    /// True when full-frame readback ran on every measured frame (e.g. `--present`).
    pub per_frame_readback: bool,
    /// Whether `frescod` presentation negotiated shared memory (`Some(true/false)` when presenting).
    pub present_shared_memory: Option<bool>,
    /// CPU pass timings `[shadow, scene, copy, read]` as `(count, [p10, median, p90])` µs.
    pub cpu_parts: Option<[(usize, [u64; 3]); 4]>,
    /// Hardware GPU pass timings in µs, when available from the executor.
    pub gpu_parts: Option<GpuPassSummary>,
    /// `frescod` SHM hand-over timings `(count, [copy, messages, wait])` as `[p10, median, p90]` µs.
    pub present_hand_over: Option<(usize, [[u64; 3]; 3])>,
}

impl BenchMetrics {
    pub fn new(cfg: &BenchConfig, backend_name: impl Into<String>) -> Self {
        let cap = if cfg.frames > 0 {
            (cfg.frames as usize).min(MAX_STORED_SAMPLES)
        } else {
            4096
        };
        Self {
            backend_name: backend_name.into(),
            adapter_name: "unknown".to_string(),
            total_frames: 0,
            warmup_frames: cfg.warmup,
            target_measured_frames: cfg.frames,
            last_tick: None,
            frame_us: Vec::with_capacity(cap),
            ring_cursor: 0,
            defer_report: false,
            ready_to_report: false,
            reported: false,
            depth_prepass: None,
            visbuf: None,
            auto_batch: None,
            batch_stats: None,
            per_frame_readback: false,
            present_shared_memory: None,
            cpu_parts: None,
            gpu_parts: None,
            present_hand_over: None,
        }
    }

    pub fn record_sample_us(&mut self, us: u64) {
        if self.frame_us.len() < MAX_STORED_SAMPLES {
            self.frame_us.push(us);
        } else {
            self.frame_us[self.ring_cursor] = us;
            self.ring_cursor = (self.ring_cursor + 1) % MAX_STORED_SAMPLES;
        }
    }

    pub fn measured_count(&self) -> u32 {
        self.total_frames.saturating_sub(self.warmup_frames)
    }

    pub fn summarize(&self) -> Option<FrameSummary> {
        summarize_samples(&self.frame_us)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FrameSummary {
    pub samples: usize,
    pub min_us: u64,
    pub p10_us: u64,
    pub median_us: u64,
    pub p90_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub mean_us: f64,
    pub mean_fps: f64,
}

fn percentile_sorted(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let clamped = pct.clamp(0.0, 100.0);
    let idx = ((clamped / 100.0) * (sorted.len().saturating_sub(1) as f64)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

pub fn summarize_samples(samples: &[u64]) -> Option<FrameSummary> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let sum: u128 = sorted.iter().map(|&v| v as u128).sum();
    let mean_us = (sum as f64) / (sorted.len() as f64);
    let mean_fps = if mean_us > 0.0 {
        1_000_000.0 / mean_us
    } else {
        0.0
    };
    Some(FrameSummary {
        samples: sorted.len(),
        min_us: sorted[0],
        p10_us: percentile_sorted(&sorted, 10.0),
        median_us: percentile_sorted(&sorted, 50.0),
        p90_us: percentile_sorted(&sorted, 90.0),
        p95_us: percentile_sorted(&sorted, 95.0),
        p99_us: percentile_sorted(&sorted, 99.0),
        max_us: sorted[sorted.len() - 1],
        mean_us,
        mean_fps,
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn format_triple_json(count: usize, p: [u64; 3]) -> String {
    format!(
        "{{\"count\": {}, \"p10\": {}, \"median\": {}, \"p90\": {}}}",
        count, p[0], p[1], p[2]
    )
}

pub fn format_json_report(
    cfg: &BenchConfig,
    stats: &SceneStats,
    metrics: &BenchMetrics,
    summary: &FrameSummary,
) -> String {
    let mut extra = String::new();
    if let Some(dp) = metrics.depth_prepass {
        extra.push_str(&format!(",\n  \"depth_prepass\": {dp}"));
    }
    if let Some(vb) = metrics.visbuf {
        extra.push_str(&format!(",\n  \"visbuf\": {vb}"));
    }
    if let Some(ab) = metrics.auto_batch {
        extra.push_str(&format!(",\n  \"auto_batch\": {ab}"));
    }
    if let Some((batches, batched_instances, draw_units)) = metrics.batch_stats {
        extra.push_str(&format!(
            ",\n  \"batching\": {{\n\
             \x20   \"batches\": {batches},\n\
             \x20   \"batched_instances\": {batched_instances},\n\
             \x20   \"draw_units\": {draw_units}\n\
             \x20 }}"
        ));
    }
    if let Some(shm) = metrics.present_shared_memory {
        extra.push_str(&format!(",\n  \"present_shared_memory\": {shm}"));
    }
    if let Some(cpu) = metrics.cpu_parts {
        extra.push_str(&format!(
            ",\n  \"cpu_parts_us\": {{\n\
             \x20   \"shadow\": {},\n\
             \x20   \"scene\": {},\n\
             \x20   \"copy\": {},\n\
             \x20   \"read\": {}\n\
             \x20 }}",
            format_triple_json(cpu[0].0, cpu[0].1),
            format_triple_json(cpu[1].0, cpu[1].1),
            format_triple_json(cpu[2].0, cpu[2].1),
            format_triple_json(cpu[3].0, cpu[3].1),
        ));
    }
    if let Some(gpu) = metrics.gpu_parts {
        extra.push_str(&format!(
            ",\n  \"gpu_parts_us\": {{\n\
             \x20   \"shadow\": {},\n\
             \x20   \"depth_prepass\": {},\n\
             \x20   \"scene_colour\": {},\n\
             \x20   \"show\": {}\n\
             \x20 }}",
            format_triple_json(gpu.shadow.0, gpu.shadow.1),
            format_triple_json(gpu.depth_prepass.0, gpu.depth_prepass.1),
            format_triple_json(gpu.scene_colour.0, gpu.scene_colour.1),
            format_triple_json(gpu.show.0, gpu.show.1),
        ));
    }
    if let Some((count, ho)) = metrics.present_hand_over {
        extra.push_str(&format!(
            ",\n  \"present_hand_over_us\": {{\n\
             \x20   \"copy\": {},\n\
             \x20   \"messages\": {},\n\
             \x20   \"wait\": {}\n\
             \x20 }}",
            format_triple_json(count, ho[0]),
            format_triple_json(count, ho[1]),
            format_triple_json(count, ho[2]),
        ));
    }
    format!(
        "{{\n\
         \x20 \"backend\": \"{}\",\n\
         \x20 \"adapter\": \"{}\",\n\
         \x20 \"preset\": \"{}\",\n\
         \x20 \"mode\": \"{}\",\n\
         \x20 \"headless\": {},\n\
         \x20 \"per_frame_readback\": {},\n\
         \x20 \"extent\": [{}, {}],\n\
         \x20 \"warmup_frames\": {},\n\
         \x20 \"samples\": {},\n\
         \x20 \"frame_us\": {{\n\
         \x20   \"min\": {},\n\
         \x20   \"p10\": {},\n\
         \x20   \"median\": {},\n\
         \x20   \"p90\": {},\n\
         \x20   \"p95\": {},\n\
         \x20   \"p99\": {},\n\
         \x20   \"max\": {},\n\
         \x20   \"mean\": {:.2}\n\
         \x20 }},\n\
         \x20 \"mean_fps\": {:.2},\n\
         \x20 \"scene\": {{\n\
         \x20   \"opaque_meshes\": {},\n\
         \x20   \"cutout_meshes\": {},\n\
         \x20   \"translucent_meshes\": {},\n\
         \x20   \"unique_materials\": {},\n\
         \x20   \"point_lights\": {},\n\
         \x20   \"spot_lights\": {},\n\
         \x20   \"estimated_triangles\": {}\n\
         \x20 }}{}\n\
         }}\n",
        json_escape(&metrics.backend_name),
        json_escape(&metrics.adapter_name),
        cfg.preset.as_str(),
        cfg.mode.as_str(),
        cfg.headless,
        metrics.per_frame_readback,
        cfg.width,
        cfg.height,
        metrics.warmup_frames,
        summary.samples,
        summary.min_us,
        summary.p10_us,
        summary.median_us,
        summary.p90_us,
        summary.p95_us,
        summary.p99_us,
        summary.max_us,
        summary.mean_us,
        summary.mean_fps,
        stats.opaque_meshes,
        stats.cutout_meshes,
        stats.translucent_meshes,
        stats.unique_materials,
        stats.point_lights,
        stats.spot_lights,
        stats.estimated_triangles,
        extra,
    )
}

pub fn emit_report(
    cfg: &BenchConfig,
    stats: &SceneStats,
    metrics: &mut BenchMetrics,
) -> Result<(), String> {
    if metrics.reported {
        return Ok(());
    }
    metrics.reported = true;
    println!("atrium-bevy-bench: backend: {}", metrics.backend_name);
    println!("atrium-bevy-bench: adapter: {}", metrics.adapter_name);
    let dp_str = match metrics.depth_prepass {
        Some(true) => " depth_prepass=true",
        Some(false) => " depth_prepass=false",
        None => "",
    };
    let ab_str = match (metrics.auto_batch, metrics.batch_stats) {
        (Some(ab), Some((batches, inst, units))) => {
            format!(" auto_batch={ab} batches={batches} batched_instances={inst} draw_units={units}")
        }
        (Some(ab), None) => format!(" auto_batch={ab}"),
        _ => String::new(),
    };
    let shm_str = match metrics.present_shared_memory {
        Some(true) => " present_shm=true",
        Some(false) => " present_shm=false",
        None => "",
    };
    println!(
        "atrium-bevy-bench: scene preset={} extent={}x{} opaque={} cutout={} translucent={} materials={} lights={}+{} tris~={}{}{}{} per_frame_readback={}",
        cfg.preset.as_str(),
        cfg.width,
        cfg.height,
        stats.opaque_meshes,
        stats.cutout_meshes,
        stats.translucent_meshes,
        stats.unique_materials,
        stats.point_lights,
        stats.spot_lights,
        stats.estimated_triangles,
        dp_str,
        ab_str,
        shm_str,
        metrics.per_frame_readback,
    );
    match metrics.summarize() {
        Some(s) => {
            println!(
                "frame-us {} {} {} {} {}",
                s.samples, s.median_us, s.p10_us, s.p90_us, s.max_us
            );
            println!(
                "atrium-bevy-bench: samples={} median={:.2}ms p95={:.2}ms p99={:.2}ms min={:.2}ms max={:.2}ms fps={:.1}",
                s.samples,
                s.median_us as f64 / 1000.0,
                s.p95_us as f64 / 1000.0,
                s.p99_us as f64 / 1000.0,
                s.min_us as f64 / 1000.0,
                s.max_us as f64 / 1000.0,
                s.mean_fps,
            );
            if let Some(cpu) = metrics.cpu_parts {
                println!(
                    "atrium-bevy-bench: cpu-parts-us shadow={} scene={} copy={} read={}",
                    cpu[0].1[1], cpu[1].1[1], cpu[2].1[1], cpu[3].1[1]
                );
            }
            if let Some(gpu) = metrics.gpu_parts {
                println!(
                    "atrium-bevy-bench: gpu-parts-us shadow={} depth={} scene={} show={}",
                    gpu.shadow.1[1], gpu.depth_prepass.1[1], gpu.scene_colour.1[1], gpu.show.1[1]
                );
            }
            if let Some((count, ho)) = metrics.present_hand_over {
                if count > 0 {
                    println!(
                        "atrium-bevy-bench: present-hand-over-us count={} copy={} messages={} wait={}",
                        count, ho[0][1], ho[1][1], ho[2][1]
                    );
                }
            }
            if let Some(ref path) = cfg.json_out {
                let json = format_json_report(cfg, stats, metrics, &s);
                if let Err(e) = write_json_atomic(path, &json) {
                    let msg = format!("failed writing JSON report {}: {e}", path.display());
                    eprintln!("atrium-bevy-bench: {msg}");
                    return Err(msg);
                }
            }
        }
        None => {
            println!(
                "atrium-bevy-bench: 0 measured frames (total={}, warmup={})",
                metrics.total_frames, metrics.warmup_frames
            );
        }
    }
    Ok(())
}

fn write_json_atomic(path: &Path, content: &str) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)
        .map_err(|e| format!("create_dir_all({}): {e}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .ok_or_else(|| format!("invalid JSON path: {}", path.display()))?;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    const MAX_ATTEMPTS: usize = 64;
    let pid = std::process::id();
    let salt = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let (tmp_path, mut file) = {
        let mut created = None;
        for _ in 0..MAX_ATTEMPTS {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{salt:x}.{seq}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((candidate, f));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("open({}): {e}", candidate.display())),
            }
        }
        created.ok_or_else(|| "could not allocate unique temp file for JSON report".to_string())?
    };

    if let Err(e) = file.write_all(content.as_bytes()).and_then(|()| file.flush()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write({}): {e}", tmp_path.display()));
    }
    drop(file);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("rename({} -> {}): {e}", tmp_path.display(), path.display()));
    }
    Ok(())
}

pub fn tick_metrics_system(
    cfg: Res<BenchConfig>,
    stats: Res<SceneStats>,
    mut metrics: ResMut<BenchMetrics>,
    mut exit: MessageWriter<AppExit>,
) {
    let now = Instant::now();
    if let Some(prev) = metrics.last_tick {
        let dt_us = now.saturating_duration_since(prev).as_micros() as u64;
        metrics.total_frames = metrics.total_frames.saturating_add(1);
        if metrics.total_frames > metrics.warmup_frames {
            metrics.record_sample_us(dt_us);
        }
    }
    metrics.last_tick = Some(now);

    if metrics.target_measured_frames > 0
        && metrics.measured_count() >= metrics.target_measured_frames
    {
        if metrics.defer_report {
            metrics.ready_to_report = true;
            exit.write(AppExit::Success);
        } else if emit_report(&cfg, &stats, &mut metrics).is_err() {
            exit.write(AppExit::from_code(1));
        } else {
            exit.write(AppExit::Success);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_samples_computes_exact_percentiles() {
        let data: Vec<u64> = (1..=101).map(|v| v * 100).collect();
        let s = summarize_samples(&data).expect("summary");
        assert_eq!(s.samples, 101);
        assert_eq!(s.min_us, 100);
        assert_eq!(s.p10_us, 1100);
        assert_eq!(s.median_us, 5100);
        assert_eq!(s.p90_us, 9100);
        assert_eq!(s.p95_us, 9600);
        assert_eq!(s.p99_us, 10000);
        assert_eq!(s.max_us, 10100);
        assert!((s.mean_us - 5100.0).abs() < 1e-6);
    }

    #[test]
    fn json_report_escapes_adapter_quotes_and_backslashes_and_includes_pass_parts() {
        let cfg = BenchConfig::default();
        let stats = SceneStats::default();
        let mut metrics = BenchMetrics::new(&cfg, "atrium-native-frescod");
        metrics.adapter_name = "AMD \"RDNA2\" \\ test".into();
        metrics.depth_prepass = Some(true);
        metrics.per_frame_readback = false;
        metrics.present_shared_memory = Some(true);
        metrics.cpu_parts = Some([
            (10, [100, 150, 200]),
            (10, [500, 700, 900]),
            (10, [80, 110, 140]),
            (0, [0, 0, 0]),
        ]);
        metrics.gpu_parts = Some(GpuPassSummary {
            shadow: (10, [40, 55, 70]),
            depth_prepass: (10, [80, 110, 140]),
            scene_colour: (10, [1200, 1500, 1900]),
            show: (10, [90, 120, 160]),
        });
        metrics.present_hand_over = Some((
            9,
            [[10, 20, 30], [40, 50, 60], [70, 80, 90]],
        ));
        let summary = summarize_samples(&[1000, 2000, 3000]).unwrap();
        let json = format_json_report(&cfg, &stats, &metrics, &summary);
        assert!(json.contains(r#"AMD \"RDNA2\" \\ test"#));
        assert!(json.contains(r#""median": 2000"#));
        assert!(json.contains(r#""depth_prepass": true"#));
        assert!(json.contains(r#""per_frame_readback": false"#));
        assert!(json.contains(r#""present_shared_memory": true"#));
        assert!(json.contains(r#""gpu_parts_us""#));
        assert!(json.contains(r#""scene_colour": {"count": 10, "p10": 1200, "median": 1500, "p90": 1900}"#));
        assert!(json.contains(r#""cpu_parts_us""#));
        assert!(json.contains(r#""copy": {"count": 10, "p10": 80, "median": 110, "p90": 140}"#));
        assert!(json.contains(r#""read": {"count": 0, "p10": 0, "median": 0, "p90": 0}"#));
        assert!(json.contains(r#""present_hand_over_us""#));
        assert!(json.contains(r#""wait": {"count": 9, "p10": 70, "median": 80, "p90": 90}"#));
    }

    #[test]
    fn write_json_atomic_creates_0600_file_and_rejects_invalid_target() {
        let dir = std::env::temp_dir().join(format!(
            "atrium-bevy-json-atomic-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("report.json");
        write_json_atomic(&target, "{\"ok\": true}\n").expect("atomic write");
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"ok\": true}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "expected 0600 JSON report mode, got {mode:o}");
        }
        // Directory path fails closed instead of succeeding silently.
        assert!(write_json_atomic(&dir, "{}").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
