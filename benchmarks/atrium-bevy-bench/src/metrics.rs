//! Bounded per-frame timing collector and statistical report writer.

use std::fs;
use std::path::Path;
use std::time::Instant;

use bevy::app::AppExit;
use bevy::prelude::*;

use crate::config::BenchConfig;
use crate::scene::SceneStats;

/// Hard upper bound on stored frame samples so unbounded windowed sessions
/// never grow memory without limit (rolling ring buffer after cap).
const MAX_STORED_SAMPLES: usize = 60_000;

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
    pub reported: bool,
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
            reported: false,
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

pub fn format_json_report(
    cfg: &BenchConfig,
    stats: &SceneStats,
    metrics: &BenchMetrics,
    summary: &FrameSummary,
) -> String {
    format!(
        "{{\n\
         \x20 \"backend\": \"{}\",\n\
         \x20 \"adapter\": \"{}\",\n\
         \x20 \"preset\": \"{}\",\n\
         \x20 \"mode\": \"{}\",\n\
         \x20 \"headless\": {},\n\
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
         \x20 }}\n\
         }}\n",
        json_escape(&metrics.backend_name),
        json_escape(&metrics.adapter_name),
        cfg.preset.as_str(),
        cfg.mode.as_str(),
        cfg.headless,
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
    )
}

pub fn emit_report(cfg: &BenchConfig, stats: &SceneStats, metrics: &mut BenchMetrics) {
    if metrics.reported {
        return;
    }
    metrics.reported = true;
    println!("atrium-bevy-bench: backend: {}", metrics.backend_name);
    println!("atrium-bevy-bench: adapter: {}", metrics.adapter_name);
    println!(
        "atrium-bevy-bench: scene preset={} extent={}x{} opaque={} cutout={} translucent={} materials={} lights={}+{} tris~={}",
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
            if let Some(ref path) = cfg.json_out {
                let json = format_json_report(cfg, stats, metrics, &s);
                if let Err(e) = write_json_atomic(path, &json) {
                    eprintln!(
                        "atrium-bevy-bench: failed writing JSON report {}: {e}",
                        path.display()
                    );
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
}

fn write_json_atomic(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create_dir_all({}): {e}", parent.display()))?;
        }
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, content).map_err(|e| format!("write({}): {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("rename({} -> {}): {e}", tmp.display(), path.display()))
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
        emit_report(&cfg, &stats, &mut metrics);
        exit.write(AppExit::Success);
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
    fn json_report_escapes_adapter_quotes_and_backslashes() {
        let cfg = BenchConfig::default();
        let stats = SceneStats::default();
        let mut metrics = BenchMetrics::new(&cfg, "desktop-wgpu");
        metrics.adapter_name = "AMD \"RDNA2\" \\ test".into();
        let summary = summarize_samples(&[1000, 2000, 3000]).unwrap();
        let json = format_json_report(&cfg, &stats, &metrics, &summary);
        assert!(json.contains(r#"AMD \"RDNA2\" \\ test"#));
        assert!(json.contains(r#""median": 2000"#));
    }
}
