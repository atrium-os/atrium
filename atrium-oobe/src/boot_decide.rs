//! Mode 1 — RC-Stage Boot Decision CLI (`atrium-oobe --gpu-boot-decide`).
//!
//! Calls `ostiarius::gpu_trial::decide_gpu_boot` on `/var/db/atrium/gpu-trial.state`
//! (or `--state PATH`) and formats a strict, single-line, allowlist-validated
//! key-value token for `atrium-oobe/etc/rc.d/atrium-gpu-trial`:
//!
//! - `ACTION=load_trial DRIVER=<drv>`
//! - `ACTION=load_confirmed DRIVER=<drv>`
//! - `ACTION=fallback_safe REVERTED=<drv>`
//! - `ACTION=safe_graphics`
//!
//! Refuses any unvalidated driver token (failing closed to `ACTION=safe_graphics`)
//! so the POSIX `/bin/sh` rc.d script can safely parse tokens without `eval` or
//! shell injection. Never touches signed `loader.conf` or `nextboot.conf`.

use std::path::Path;

use ostiarius::gpu_trial::{
    decide_gpu_boot, is_valid_driver_token, GpuBootDecision, GpuTrialLatch,
};

/// Format a [`GpuBootDecision`] into a strict single-line key-value token.
///
/// Fails closed to `"ACTION=safe_graphics"` if any driver token violates
/// `^[a-z0-9_]{1,64}$` (refusing unvalidated text rather than escaping).
pub fn format_boot_decision(decision: &GpuBootDecision) -> String {
    match decision {
        GpuBootDecision::LoadTrial { driver } => {
            if is_valid_driver_token(driver) {
                format!("ACTION=load_trial DRIVER={driver}")
            } else {
                "ACTION=safe_graphics".to_string()
            }
        }
        GpuBootDecision::LoadConfirmed { driver } => {
            if is_valid_driver_token(driver) {
                format!("ACTION=load_confirmed DRIVER={driver}")
            } else {
                "ACTION=safe_graphics".to_string()
            }
        }
        GpuBootDecision::FallbackSafeGraphics { reverted_driver } => {
            if is_valid_driver_token(reverted_driver) {
                format!("ACTION=fallback_safe REVERTED={reverted_driver}")
            } else {
                "ACTION=safe_graphics".to_string()
            }
        }
        GpuBootDecision::UseSafeGraphics => "ACTION=safe_graphics".to_string(),
    }
}

/// Evaluate the durable GPU trial latch at `state_path` and return both the
/// structured decision and its single-line validated rc.d output line.
pub fn run_gpu_boot_decide(state_path: &Path) -> (GpuBootDecision, String) {
    let latch = GpuTrialLatch::new(state_path);
    let decision = decide_gpu_boot(&latch);
    let line = format_boot_decision(&decision);
    debug_assert!(!line.contains('\n') && !line.contains('\r'));
    (decision, line)
}
