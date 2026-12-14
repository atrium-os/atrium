//! Atrium live-update orchestrator (`atrium-liveupd`).
//!
//! Coordinates bootless kernel/kmod live patching (`/dev/klp`), fail-closed
//! kernel module hot-swap (`kldunload`/`kldload` with pre-load P-256
//! `atrium-klp-sig/1` verification and drain/quiesce/certify/rollback), and
//! zero-drop jailed service reloads (`portcullisd`).

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

pub mod ab_boot;
pub mod fde;
pub mod game_mode;
pub mod gpu_drain;
pub mod kexec;
pub mod kexec_stub;
pub mod klp_driver;
pub mod kmod_hotswap;
pub mod service_reload;
pub mod sig;
pub mod status;

use klp_driver::{KlpBackend, KlpError};
use status::{ActivePatchStatus, LiveUpdateStatus, OrchestratorState, STATUS_SCHEMA_VERSION};

/// Merge live `/dev/klp` kernel telemetry with persistent orchestrator state
/// into the canonical `LiveUpdateStatus` response. Degrades gracefully when
/// `/dev/klp` is absent (e.g. non-KLP kernels or macOS dev hosts).
pub fn collect_live_update_status<B: KlpBackend>(
    klp: &B,
    state: &OrchestratorState,
) -> LiveUpdateStatus {
    match klp.status() {
        Ok(k) => {
            let mut active_patches = state.active_patches.clone();
            if k.active_count > 0 && active_patches.is_empty() && !k.active_name.is_empty() {
                active_patches.push(ActivePatchStatus {
                    name: k.active_name.clone(),
                    target: "kernel".to_owned(),
                    epoch: k.active_epoch,
                    key_id: String::new(),
                    key_role: "boot".to_owned(),
                });
            } else if k.active_count == 0 {
                active_patches.clear();
            }
            LiveUpdateStatus {
                schema_version: STATUS_SCHEMA_VERSION,
                klp_enabled: true,
                verifier_registered: k.verifier_registered,
                require_sig: k.require_sig,
                klp_active: k.active_count > 0 || !state.hotswapped_kmods.is_empty(),
                active_count: k.active_count,
                min_epoch: k.min_epoch,
                active_epoch: k.active_epoch,
                transitions_ok: k.transitions_ok,
                transitions_timeout: k.transitions_timeout,
                active_patches,
                hotswapped_kmods: state.hotswapped_kmods.clone(),
                reloaded_services: state.reloaded_services.clone(),
                reboot_required: state.reboot_required,
                reboot_reason: state.reboot_reason.clone(),
                ab_active_slot: state.ab_active_slot.clone(),
                ab_pending_slot: state.ab_pending_slot.clone(),
                ab_last_failed_slot: state.ab_last_failed_slot.clone(),
                ab_staged_release: state.ab_staged_release.clone(),
                cas_delta_target_bytes: state.cas_delta_target_bytes,
                cas_delta_reused_bytes: state.cas_delta_reused_bytes,
                cas_delta_wire_bytes: state.cas_delta_wire_bytes,
            }
        }
        Err(KlpError::DeviceUnavailable(_)) | Err(_) => LiveUpdateStatus {
            schema_version: STATUS_SCHEMA_VERSION,
            klp_enabled: false,
            verifier_registered: false,
            require_sig: true,
            klp_active: !state.hotswapped_kmods.is_empty(),
            active_count: 0,
            min_epoch: 0,
            active_epoch: 0,
            transitions_ok: 0,
            transitions_timeout: 0,
            active_patches: Vec::new(),
            hotswapped_kmods: state.hotswapped_kmods.clone(),
            reloaded_services: state.reloaded_services.clone(),
            reboot_required: state.reboot_required,
            reboot_reason: state.reboot_reason.clone(),
            ab_active_slot: state.ab_active_slot.clone(),
            ab_pending_slot: state.ab_pending_slot.clone(),
            ab_last_failed_slot: state.ab_last_failed_slot.clone(),
            ab_staged_release: state.ab_staged_release.clone(),
            cas_delta_target_bytes: state.cas_delta_target_bytes,
            cas_delta_reused_bytes: state.cas_delta_reused_bytes,
            cas_delta_wire_bytes: state.cas_delta_wire_bytes,
        },
    }
}
