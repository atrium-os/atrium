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

#[cfg(kani)]
mod verification {
    use crate::game_mode::{
        evaluate_deferral_policy, DeferralDecision, ProceedReason, UpdateKind,
        MAX_DEFERRAL_CAP_SECS,
    };
    use crate::kexec::{phys_interval_fits_any, PhysMemRange};
    use crate::sig::{
        is_valid_ident_token_bytes, is_valid_kmod_token_bytes, parse_gnu_build_id_note_slice,
    };

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_gnu_build_id_note_slice_total_and_bounds() {
        let len: usize = kani::any();
        kani::assume(len <= 40);
        let buf: [u8; 40] = kani::any();
        if let Some(desc) = parse_gnu_build_id_note_slice(&buf[..len]) {
            assert!(desc.len() <= len);
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_token_validators_total_and_reject_traversal() {
        let len: usize = kani::any();
        kani::assume(len <= 8);
        let max_len: usize = kani::any();
        let bytes: [u8; 8] = kani::any();
        let slice = &bytes[..len];
        if is_valid_kmod_token_bytes(slice) {
            assert!(!slice.is_empty() && slice.len() <= 64);
            assert!(slice[0].is_ascii_alphanumeric());
        }
        if is_valid_ident_token_bytes(slice, max_len) {
            assert!(!slice.is_empty() && slice.len() <= max_len);
            assert!(slice[0].is_ascii_alphanumeric());
            assert!(!slice.windows(2).any(|w| w == b".."));
        }
    }

    #[kani::proof]
    fn prove_evaluate_deferral_policy_24h_cap_and_bounds() {
        let active: bool = kani::any();
        let now_unix_s: u64 = kani::any();
        let kind = if kani::any() {
            UpdateKind::Standard
        } else {
            UpdateKind::Security
        };
        let unattended: bool = kani::any();
        let since: Option<u64> = kani::any();
        let decision = evaluate_deferral_policy(active, now_unix_s, kind, unattended, since);
        if !unattended {
            assert_eq!(
                decision,
                DeferralDecision::Proceed(ProceedReason::InteractiveImmediate)
            );
        } else if !active {
            assert_eq!(
                decision,
                DeferralDecision::Proceed(ProceedReason::GameModeInactive)
            );
        } else {
            match decision {
                DeferralDecision::Proceed(ProceedReason::Cap24hReached { elapsed_secs }) => {
                    assert!(elapsed_secs >= MAX_DEFERRAL_CAP_SECS);
                }
                DeferralDecision::Defer {
                    first_deferred_unix_s,
                    remaining_secs,
                    kind: out_kind,
                } => {
                    assert_eq!(out_kind, kind);
                    assert!(first_deferred_unix_s <= now_unix_s);
                    assert!(remaining_secs >= 1 && remaining_secs <= MAX_DEFERRAL_CAP_SECS);
                }
                _ => panic!("unexpected deferral decision variant"),
            }
        }
    }

    #[kani::proof]
    fn prove_phys_interval_fits_any_containment() {
        let s0: u64 = kani::any();
        let e0: u64 = kani::any();
        let s1: u64 = kani::any();
        let e1: u64 = kani::any();
        let seg_start: u64 = kani::any();
        let seg_end: u64 = kani::any();
        let phys = [
            PhysMemRange { start: s0, end: e0 },
            PhysMemRange { start: s1, end: e1 },
        ];
        let fits = phys_interval_fits_any(seg_start, seg_end, &phys);
        if fits {
            assert!(seg_start <= seg_end);
            assert!(
                (s0 <= e0 && seg_start >= s0 && seg_end <= e0)
                    || (s1 <= e1 && seg_start >= s1 && seg_end <= e1)
            );
        }
        // Adjacent touching ranges [0x1000, 0x2000) and [0x2000, 0x3000) must not
        // accept a single spanning interval [0x1800, 0x2800).
        let split = [
            PhysMemRange {
                start: 0x1000,
                end: 0x2000,
            },
            PhysMemRange {
                start: 0x2000,
                end: 0x3000,
            },
        ];
        assert!(!phys_interval_fits_any(0x1800, 0x2800, &split));
    }
}
