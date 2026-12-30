//! `FRESCOD_FRAME_STATS=<seconds>`: every that many seconds, log how often
//! frescod composed and, per window, how often a new drawing of it reached
//! the screen and the longest gaps between them. For the noisy-neighbour
//! gate (scripts/fresco-noisy-neighbour.sh, officina.md §10.5): an animating
//! window must keep reaching the screen while other clients send huge or
//! very costly scenes. Off unless set; costs a hash lookup per window per
//! frame when on.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_TIMING_SAMPLES: usize = 2048;

/// Default path for throttled atomic `StutterAttributionSnapshot` JSON export.
pub const DEFAULT_FRAME_STATS_JSON_PATH: &str = "/var/run/atrium/fresco-stats/stutter.json";

/// Maximum size in bytes of exported stutter JSON (`16 KiB`).
pub const MAX_FRAME_STATS_EXPORT_BYTES: usize = 16 * 1024;

/// Minimum cadence between automatic JSON exports (`>= 1 s`).
pub const EXPORT_THROTTLE: Duration = Duration::from_secs(1);

static LAST_EXPORT: Mutex<Option<Instant>> = Mutex::new(None);
static EXPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Win {
    title: String,
    key: u64,
    last_new: Instant,
    new: u32,
    gaps: Vec<f32>,
}

struct Stats {
    every: Duration,
    since: Instant,
    last: Option<Instant>,
    frames: Vec<f32>,
    wins: HashMap<u32, Win>,
}

/// Live stutter-attribution frame timing snapshot (`docs/spec/game-mode.md` §10)
/// exported for `atrium-inspect` and optional lightweight telemetry overlays.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StutterAttributionSnapshot {
    pub total_frames: u64,
    pub missed_vblanks: u64,
    pub direct_scanout_frames: u64,
    pub composed_frames: u64,
    pub target_period_us: u64,
    pub p50_ms: f32,
    pub p95_ms: f32,
    pub p99_ms: f32,
    pub p99_9_ms: f32,
    pub max_ms: f32,
    pub last_frame_ms: f32,
    pub sample_count: usize,
}

impl StutterAttributionSnapshot {
    /// Missed-vblank ratio (`0.0..=1.0`).
    pub fn missed_vblank_rate(&self) -> f32 {
        if self.total_frames == 0 {
            0.0
        } else {
            self.missed_vblanks as f32 / self.total_frames as f32
        }
    }

    /// Encode snapshot as a compact JSON object (zero external crate deps).
    pub fn to_json(&self) -> String {
        format!(
            "{{\"total_frames\":{},\"missed_vblanks\":{},\"direct_scanout_frames\":{},\"composed_frames\":{},\"target_period_us\":{},\"p50_ms\":{:.3},\"p95_ms\":{:.3},\"p99_ms\":{:.3},\"p99_9_ms\":{:.3},\"max_ms\":{:.3},\"last_frame_ms\":{:.3},\"sample_count\":{}}}",
            self.total_frames,
            self.missed_vblanks,
            self.direct_scanout_frames,
            self.composed_frames,
            self.target_period_us,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.p99_9_ms,
            self.max_ms,
            self.last_frame_ms,
            self.sample_count
        )
    }
}

#[derive(Default)]
struct StutterWindow {
    samples_ms: VecDeque<f32>,
    total_frames: u64,
    missed_vblanks: u64,
    direct_scanout_frames: u64,
    composed_frames: u64,
    target_period_us: u64,
    max_ms: f32,
    last_frame_ms: f32,
}

static STATS: Mutex<Option<Stats>> = Mutex::new(None);
static STUTTER: Mutex<Option<StutterWindow>> = Mutex::new(None);

/// Read `FRESCOD_FRAME_STATS` (once, at start).
pub fn init() {
    let every = std::env::var("FRESCOD_FRAME_STATS").ok().and_then(|v| v.parse::<f32>().ok()).filter(|s| *s > 0.0);
    if let Some(s) = every {
        *STATS.lock().unwrap() = Some(Stats {
            every: Duration::from_secs_f32(s),
            since: Instant::now(),
            last: None,
            frames: Vec::new(),
            wins: HashMap::new(),
        });
    }
}

/// Compute percentile `q` (`0.0..=1.0`, e.g. `0.50`, `0.95`, `0.999`) over `v`.
pub fn percentile(v: &mut [f32], q: f64) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let clamped = q.clamp(0.0, 1.0);
    let idx = (((v.len() - 1) as f64) * clamped).round() as usize;
    v[idx.min(v.len() - 1)]
}

fn p99(v: &mut [f32]) -> f32 {
    percentile(v, 0.99)
}

/// Record one present cycle for stutter-attribution telemetry (`p50`/`p95`/`p99.9`
/// and missed-vblank accounting, bounded to the latest [`MAX_TIMING_SAMPLES`]).
pub fn record_present_timing(
    frame_ms: f32,
    target_period_us: u64,
    missed_vblank: bool,
    direct_scanout: bool,
) {
    let ms = if frame_ms.is_finite() && frame_ms >= 0.0 {
        frame_ms
    } else {
        0.0
    };
    let mut g = STUTTER.lock().unwrap();
    let w = g.get_or_insert_with(StutterWindow::default);
    if w.samples_ms.len() >= MAX_TIMING_SAMPLES {
        w.samples_ms.pop_front();
    }
    w.samples_ms.push_back(ms);
    w.total_frames = w.total_frames.saturating_add(1);
    if missed_vblank {
        w.missed_vblanks = w.missed_vblanks.saturating_add(1);
    }
    if direct_scanout {
        w.direct_scanout_frames = w.direct_scanout_frames.saturating_add(1);
    } else {
        w.composed_frames = w.composed_frames.saturating_add(1);
    }
    if target_period_us > 0 {
        w.target_period_us = target_period_us;
    }
    w.last_frame_ms = ms;
    if ms > w.max_ms {
        w.max_ms = ms;
    }
    drop(g);
    let _ = maybe_export_json();
}

/// Snapshot current stutter-attribution percentiles and counters.
pub fn snapshot() -> StutterAttributionSnapshot {
    let g = STUTTER.lock().unwrap();
    let Some(w) = g.as_ref() else {
        return StutterAttributionSnapshot::default();
    };
    let mut buf: Vec<f32> = w.samples_ms.iter().copied().collect();
    let p50_ms = percentile(&mut buf, 0.50);
    let p95_ms = percentile(&mut buf, 0.95);
    let p99_ms = percentile(&mut buf, 0.99);
    let p99_9_ms = percentile(&mut buf, 0.999);
    StutterAttributionSnapshot {
        total_frames: w.total_frames,
        missed_vblanks: w.missed_vblanks,
        direct_scanout_frames: w.direct_scanout_frames,
        composed_frames: w.composed_frames,
        target_period_us: w.target_period_us,
        p50_ms,
        p95_ms,
        p99_ms,
        p99_9_ms,
        max_ms: w.max_ms,
        last_frame_ms: w.last_frame_ms,
        sample_count: buf.len(),
    }
}

/// Reset stutter-attribution counters and sample ring (primarily for tests).
pub fn reset_snapshot() {
    *STUTTER.lock().unwrap() = None;
}

/// Resolve `$FRESCOD_FRAME_STATS_JSON` (default `/var/run/atrium/fresco-stats/stutter.json`).
pub fn export_json_path() -> PathBuf {
    if let Ok(p) = std::env::var("FRESCOD_FRAME_STATS_JSON") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(DEFAULT_FRAME_STATS_JSON_PATH)
}

fn ensure_non_symlink_regular_parent(target: &Path) -> io::Result<(&Path, &str)> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "target missing parent directory"))?;
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "invalid target filename"))?;

    let pmeta = fs::symlink_metadata(parent)?;
    if pmeta.file_type().is_symlink() || !pmeta.file_type().is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "refusing symlink or non-directory parent",
        ));
    }

    match fs::symlink_metadata(target) {
        Ok(tmeta) => {
            if tmeta.file_type().is_symlink() || !tmeta.file_type().is_file() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "refusing symlink or non-regular export target",
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok((parent, name))
}

/// Atomically export `snap` JSON (`<= 16 KiB`) to `target` using an `O_EXCL` `0644`
/// temp file + `rename` inside `target`'s parent directory, refusing symlinks on
/// both parent and target and failing non-fatally if the parent directory is absent.
pub fn export_json_to(target: &Path, snap: &StutterAttributionSnapshot) -> io::Result<()> {
    let json = snap.to_json();
    if json.len() > MAX_FRAME_STATS_EXPORT_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "stutter snapshot JSON ({} bytes) exceeds {} byte cap",
                json.len(),
                MAX_FRAME_STATS_EXPORT_BYTES
            ),
        ));
    }
    let (parent, name) = ensure_non_symlink_regular_parent(target)?;
    let seq = EXPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp_path)?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(json.as_bytes())?;
        file.flush()?;
        drop(file);
        match fs::symlink_metadata(target) {
            Ok(tmeta) if tmeta.file_type().is_symlink() || !tmeta.file_type().is_file() => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "refusing symlink or non-regular export target",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        fs::rename(&tmp_path, target)
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn maybe_export_json_with_clock(
    target: &Path,
    now: Instant,
    last_slot: &Mutex<Option<Instant>>,
) -> io::Result<bool> {
    {
        let mut last = last_slot.lock().unwrap();
        if let Some(prev) = *last {
            if now.saturating_duration_since(prev) < EXPORT_THROTTLE {
                return Ok(false);
            }
        }
        *last = Some(now);
    }
    let snap = snapshot();
    export_json_to(target, &snap)?;
    Ok(true)
}

/// Throttled (`>= 1 s` cadence) atomic JSON export to `target`.
pub fn maybe_export_json_to(target: &Path, now: Instant) -> io::Result<bool> {
    maybe_export_json_with_clock(target, now, &LAST_EXPORT)
}

/// Throttled (`>= 1 s` cadence) atomic JSON export to `$FRESCOD_FRAME_STATS_JSON`
/// (default `/var/run/atrium/fresco-stats/stutter.json`).
pub fn maybe_export_json() -> io::Result<bool> {
    let target = export_json_path();
    maybe_export_json_to(&target, Instant::now())
}

/// One composed frame: each window shown, with a key that changes with
/// every new drawing of it, and its title. `passed_over` counts, since the
/// start, the shared frames a newer one replaced before they were drawn.
pub fn frame(passed_over: u64, windows: impl Iterator<Item = (u32, u64, String)>) {
    let mut g = STATS.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    let now = Instant::now();
    if let Some(l) = s.last {
        s.frames.push((now - l).as_secs_f32() * 1000.0);
    }
    s.last = Some(now);
    for (id, key, title) in windows {
        let w = s.wins.entry(id).or_insert_with(|| Win { title: title.clone(), key, last_new: now, new: 0, gaps: Vec::new() });
        w.title = title;
        if w.key != key {
            w.gaps.push((now - w.last_new).as_secs_f32() * 1000.0);
            w.key = key;
            w.last_new = now;
            w.new += 1;
        }
    }
    let span = now - s.since;
    if span < s.every {
        return;
    }
    let secs = span.as_secs_f32();
    let n = s.frames.len();
    let max = s.frames.iter().copied().fold(0.0, f32::max);
    let st = snapshot();
    let mut line = format!(
        "frescod: stats: {:.1} frames/s p50 {:.1} ms p95 {:.1} ms p99 {:.1} ms p99.9 {:.1} ms max {:.1} ms missed={} direct={} passed-over={passed_over}",
        n as f32 / secs,
        percentile(&mut s.frames, 0.50),
        percentile(&mut s.frames, 0.95),
        p99(&mut s.frames),
        st.p99_9_ms,
        max,
        st.missed_vblanks,
        st.direct_scanout_frames,
    );
    let mut ids: Vec<u32> = s.wins.keys().copied().collect();
    ids.sort();
    for id in ids {
        let w = s.wins.get_mut(&id).expect("listed");
        let max = w.gaps.iter().copied().fold(0.0, f32::max);
        line += &format!(" | window {id} {:?}: {:.1} new/s gap p99 {:.1} ms max {:.1} ms", w.title, w.new as f32 / secs, p99(&mut w.gaps), max);
        w.new = 0;
        w.gaps.clear();
    }
    eprintln!("{line}");
    s.frames.clear();
    s.since = now;
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn stutter_attribution_snapshot_tracks_percentiles_and_missed_vblanks() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_snapshot();
        // 100 frames at 60 Hz (16_667 us): 94 normal (16 ms), 5 slow (20 ms), 1 spike (35 ms).
        for _ in 0..94 {
            record_present_timing(16.0, 16_667, false, true);
        }
        for _ in 0..5 {
            record_present_timing(20.0, 16_667, true, false);
        }
        record_present_timing(35.0, 16_667, true, false);

        let snap = snapshot();
        assert_eq!(snap.total_frames, 100);
        assert_eq!(snap.missed_vblanks, 6);
        assert_eq!(snap.direct_scanout_frames, 94);
        assert_eq!(snap.composed_frames, 6);
        assert_eq!(snap.target_period_us, 16_667);
        assert!((snap.p50_ms - 16.0).abs() < 0.01);
        assert!((snap.p95_ms - 20.0).abs() < 0.01);
        assert!((snap.p99_9_ms - 35.0).abs() < 0.01);
        assert!((snap.max_ms - 35.0).abs() < 0.01);
        assert!((snap.missed_vblank_rate() - 0.06).abs() < 0.001);
        assert!(snap.to_json().contains("\"p99_9_ms\":35.000"));
        // Bounded ring window under > MAX_TIMING_SAMPLES entries.
        for _ in 0..(MAX_TIMING_SAMPLES + 50) {
            record_present_timing(8.0, 8_333, false, true);
        }
        assert_eq!(snapshot().sample_count, MAX_TIMING_SAMPLES);
        reset_snapshot();
    }

    #[test]
    fn atomic_throttled_export_refuses_symlinks_handles_missing_parent_and_keeps_schema() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_snapshot();
        for _ in 0..10 {
            record_present_timing(8.333, 8_333, false, true);
        }
        let snap = snapshot();

        let dir = std::env::temp_dir().join(format!("frescod-frame-stats-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Missing parent directory fails non-fatally.
        let missing_parent = dir.join("no-such-dir").join("stutter.json");
        assert!(export_json_to(&missing_parent, &snap).is_err());

        // Atomic write creates regular file with 0644 mode and exact schema fields.
        let out = dir.join("stutter.json");
        let t0 = Instant::now();
        let throttle = Mutex::new(None);
        assert_eq!(maybe_export_json_with_clock(&out, t0, &throttle).unwrap(), true);
        let meta = fs::symlink_metadata(&out).unwrap();
        assert!(meta.file_type().is_file() && !meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o777, 0o644);
        assert!(meta.len() as usize <= MAX_FRAME_STATS_EXPORT_BYTES);

        let body = fs::read_to_string(&out).unwrap();
        assert_eq!(body, snap.to_json());
        for key in [
            "\"total_frames\":",
            "\"missed_vblanks\":",
            "\"direct_scanout_frames\":",
            "\"composed_frames\":",
            "\"target_period_us\":",
            "\"p50_ms\":",
            "\"p95_ms\":",
            "\"p99_ms\":",
            "\"p99_9_ms\":",
            "\"max_ms\":",
            "\"last_frame_ms\":",
            "\"sample_count\":",
        ] {
            assert!(body.contains(key), "missing key {key} in {body}");
        }
        // No leftover tmp files in parent directory.
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["stutter.json".to_string()]);

        // Throttle suppresses calls within < 1 s and exports again at >= 1 s.
        assert_eq!(
            maybe_export_json_with_clock(&out, t0 + Duration::from_millis(500), &throttle).unwrap(),
            false
        );
        record_present_timing(12.0, 8_333, true, false);
        assert_eq!(
            maybe_export_json_with_clock(&out, t0 + EXPORT_THROTTLE, &throttle).unwrap(),
            true
        );
        let body2 = fs::read_to_string(&out).unwrap();
        assert!(body2.contains("\"missed_vblanks\":1"));

        // Symlink target is refused and target remains untouched.
        let real_target = dir.join("real.json");
        fs::write(&real_target, "sentinel").unwrap();
        let sym_target = dir.join("link.json");
        symlink(&real_target, &sym_target).unwrap();
        assert!(export_json_to(&sym_target, &snap).is_err());
        assert_eq!(fs::read_to_string(&real_target).unwrap(), "sentinel");

        // Symlink parent directory is also refused.
        let real_dir = dir.join("real_dir");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_dir = dir.join("sym_dir");
        symlink(&real_dir, &sym_dir).unwrap();
        assert!(export_json_to(&sym_dir.join("stutter.json"), &snap).is_err());

        let _ = fs::remove_dir_all(&dir);
        reset_snapshot();
    }
}
