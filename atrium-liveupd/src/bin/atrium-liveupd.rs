//! CLI and read-only status daemon (`atrium-liveupd`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use atrium_ksig::BootKey;
use atrium_liveupd::ab_boot::{
    collect_ab_status, commit_ab, commit_ab_with_fde_backend, reboot_ab_with_kexec_options,
    rollback_ab, stage_ab, AbBootError, CommitAbOutcome, CommitAbRequest, RebootAbRequest,
    RollbackAbRequest, StageAbRequest, SysctlHealthChecker, TpmTier, DEFAULT_AB_STATE_PATH,
    DEFAULT_BOOT_DIR, DEFAULT_TPM_DEV_PATH, MAX_BUNDLE_TOTAL_BYTES, MAX_ROOTFS_IMAGE_BYTES,
};
use atrium_liveupd::collect_live_update_status;
use atrium_liveupd::fde::{
    format_inactive_sealed_slot, format_slot_device_only, refresh_fde_boot_metadata,
    update_fde_slot_hdr, RealFdeUpdateBackend, TESSERA_FDE_ROLE_DATA, TESSERA_FDE_ROLE_ROOT,
    TESSERA_FDE_ROLE_ROOT_A, TESSERA_FDE_ROLE_ROOT_B,
};
use atrium_liveupd::game_mode::{
    check_and_record_deferral, now_unix_secs, status_socket_path, DeferralDecision, UpdateKind,
};
use atrium_liveupd::gpu_drain::GpuHotswapDrainOps;
use atrium_liveupd::kexec::MAX_PHYS_SEGS_SYSCTL_BYTES;
use atrium_liveupd::klp_driver::{DevKlpBackend, KlpCoordinator, KLP_TIMEOUT_DEFAULT_MS};
use atrium_liveupd::kmod_hotswap::{
    DrainOps, FreeBsdDrainOps, FreeBsdKmodOps, HotSwapError, HotSwapOutcome,
    KmodHotSwapOrchestrator, KmodPolicyRegistry, SwapRequest, DEFAULT_STAGING_DIR,
};
use atrium_liveupd::service_reload::{
    reload_service_via_socket, DEFAULT_SUPERVISOR_SOCKET_PATH, SERVICE_RELOAD_DEFAULT_TIMEOUT_MS,
};
use atrium_liveupd::sig::{
    parse_root_toml_boot_keys, parse_spki_pem_keys, read_file_bounded, MAX_KEY_FILE_BYTES,
};
use atrium_liveupd::status::{
    serve_status_socket, write_status_snapshot, ActivePatchStatus, HotswappedKmodStatus,
    OrchestratorState, DEFAULT_STATE_PATH, DEFAULT_STATUS_SNAPSHOT_PATH,
    DEFAULT_STATUS_SOCKET_PATH,
};
use opifex_catalog::cas::{pack_file_to_store, ChunkEncoding};
use opifex_catalog::Root;

const DEFAULT_BOOT_KEY_PEM_PATH: &str = "/etc/atrium/boot-keys.pem";
const DEFAULT_ROOT_TOML_PATH: &str = "/etc/atrium/opifex/root.toml";

fn print_usage() {
    eprintln!(
        "Usage:\n  \
         atrium-liveupd status [--json]\n  \
         atrium-liveupd swap-kmod <name> <new.ko> <new.sig> [--boot-key <pem>] [--root-toml <toml>] [--min-epoch N] [--timeout-ms N] [--gpu-hotswap-sock <path>] [--dry-run]\n  \
         atrium-liveupd reload-service <name> [--timeout-ms N] [--socket <path>]\n  \
         atrium-liveupd apply-klp <patch.klp.ko> <patch.sig> [--boot-key <pem>] [--timeout-ms N]\n  \
         atrium-liveupd revert-klp <name> [--timeout-ms N]\n  \
         atrium-liveupd stage-ab --bundle-dir <dir> --manifest <boot.manifest> --sig <boot.manifest.sig> [--boot-key <pem>] [--root-toml <toml>] [--rootfs-image <path> | --rootfs-chunks-dir <dir> | (--rootfs-cas-index <path> --rootfs-cas-store <dir> [--rootfs-seed <path>]) | --fde-slot-rootfs] [--slot-a-root <dev> --slot-b-root <dev>] [--fsck-bin <path>] [--reason <str>] [--tpm-tier T|M|N] [--json]\n  \
         atrium-liveupd format-fde-slot [--boot-dir <dir>] --role <root|root-a|root-b|data> --dev <path> --label <gpt_label> --uuid-hex <32hex> --key-id-hex <32hex> [--total-sectors N] [--journal-sectors 256] [--hash-alg blake3|sha256] [--format-only]\n  \
         atrium-liveupd update-fde-slot-hdr [--boot-dir <dir>] --role <root|root-a|root-b|data> --label <gpt_label> --uuid-hex <32hex> --key-id-hex <32hex>\n  \
         atrium-liveupd commit-fde-hwm [--boot-dir <dir>] [--bump-nv]\n  \
         atrium-liveupd cas-pack <input> --index-out <path> --store-dir <dir> [--encoding raw|deflate]\n  \
         atrium-liveupd commit-ab [--boot-dir <dir>] [--bootfile <path>] [--health-cmd <path>] [--opifex-bin <path>] [--skip-refresh-base] [--skip-fde-hwm]\n  \
         atrium-liveupd rollback-ab [--boot-dir <dir>] [--bootfile <path>]\n  \
         atrium-liveupd reboot-ab [--tier-aware] [--dry-run] [--kexec] [--stage-only] [--tpm-dev <path>] [--tpm-tier T|M|N] [--phys-segs-file <path>] [--boot-dir <dir>] [--json]\n  \
         atrium-liveupd ab-status [--json] [--boot-dir <dir>] [--bootfile <path>]\n  \
         atrium-liveupd serve [--socket <path>] [--snapshot <path>]"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print_usage();
        return if args.is_empty() {
            ExitCode::from(2)
        } else {
            ExitCode::SUCCESS
        };
    }

    let res = match args[0].as_str() {
        "status" => cmd_status(&args[1..]),
        "swap-kmod" => cmd_swap_kmod(&args[1..]),
        "reload-service" => cmd_reload_service(&args[1..]),
        "apply-klp" => cmd_apply_klp(&args[1..]),
        "revert-klp" => cmd_revert_klp(&args[1..]),
        "stage-ab" => cmd_stage_ab(&args[1..]),
        "format-fde-slot" => cmd_format_fde_slot(&args[1..]),
        "update-fde-slot-hdr" => cmd_update_fde_slot_hdr(&args[1..]),
        "commit-fde-hwm" => cmd_commit_fde_hwm(&args[1..]),
        "cas-pack" => cmd_cas_pack(&args[1..]),
        "commit-ab" => cmd_commit_ab(&args[1..]),
        "rollback-ab" => cmd_rollback_ab(&args[1..]),
        "reboot-ab" => cmd_reboot_ab(&args[1..]),
        "ab-status" => cmd_ab_status(&args[1..]),
        "serve" => cmd_serve(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'")),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("atrium-liveupd: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn load_boot_keys(
    boot_key_pem: Option<&Path>,
    root_toml: Option<&Path>,
) -> Result<Vec<BootKey>, String> {
    if let Some(p) = boot_key_pem {
        let bytes = read_file_bounded(p, 1, MAX_KEY_FILE_BYTES, "boot key PEM")
            .map_err(|e| e.to_string())?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| "boot key PEM is not valid UTF-8".to_owned())?;
        return parse_spki_pem_keys(text).map_err(|e| e.to_string());
    }
    if let Some(p) = root_toml {
        let bytes =
            read_file_bounded(p, 1, MAX_KEY_FILE_BYTES, "root.toml").map_err(|e| e.to_string())?;
        let text =
            std::str::from_utf8(&bytes).map_err(|_| "root.toml is not valid UTF-8".to_owned())?;
        return parse_root_toml_boot_keys(text).map_err(|e| e.to_string());
    }
    let default_pem = Path::new(DEFAULT_BOOT_KEY_PEM_PATH);
    if default_pem.exists() {
        let bytes = read_file_bounded(default_pem, 1, MAX_KEY_FILE_BYTES, "boot key PEM")
            .map_err(|e| e.to_string())?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| "default boot key PEM is not valid UTF-8".to_owned())?;
        return parse_spki_pem_keys(text).map_err(|e| e.to_string());
    }
    let default_root = Path::new(DEFAULT_ROOT_TOML_PATH);
    if default_root.exists() {
        let bytes = read_file_bounded(default_root, 1, MAX_KEY_FILE_BYTES, "root.toml")
            .map_err(|e| e.to_string())?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| "default root.toml is not valid UTF-8".to_owned())?;
        return parse_root_toml_boot_keys(text).map_err(|e| e.to_string());
    }
    Err(format!(
        "no boot keys configured (pass --boot-key <pem>, --root-toml <toml>, or install {DEFAULT_BOOT_KEY_PEM_PATH})"
    ))
}

fn refresh_snapshot(state: &OrchestratorState, snapshot_path: &Path) {
    let status = collect_live_update_status(&DevKlpBackend, state);
    let _ = write_status_snapshot(snapshot_path, &status);
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let mut json = false;
    let mut state_path = PathBuf::from(DEFAULT_STATE_PATH);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--state" if i + 1 < args.len() => {
                state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let state = OrchestratorState::load_bounded(&state_path).map_err(|e| e.to_string())?;
    let status = collect_live_update_status(&DevKlpBackend, &state);
    if json {
        let line = status.to_json_line_bounded().map_err(|e| e.to_string())?;
        print!("{line}");
    } else {
        println!("klp_enabled: {}", status.klp_enabled);
        println!("verifier_registered: {}", status.verifier_registered);
        println!("require_sig: {}", status.require_sig);
        println!("klp_active: {}", status.klp_active);
        println!("active_count: {}", status.active_count);
        println!("min_epoch: {}", status.min_epoch);
        println!("active_epoch: {}", status.active_epoch);
        println!("active_patches: {}", status.active_patches.len());
        println!("hotswapped_kmods: {}", status.hotswapped_kmods.len());
        println!("reloaded_services: {}", status.reloaded_services.len());
        println!("reboot_required: {}", status.reboot_required);
        if !status.reboot_reason.is_empty() {
            println!("reboot_reason: {}", status.reboot_reason);
        }
        if let Some(ref s) = status.ab_active_slot {
            println!("ab_active_slot: {s}");
        }
        if let Some(ref s) = status.ab_pending_slot {
            println!("ab_pending_slot: {s}");
        }
        if let Some(ref s) = status.ab_last_failed_slot {
            println!("ab_last_failed_slot: {s}");
        }
    }
    Ok(())
}

fn execute_kmod_swap<D: DrainOps>(
    drain_ops: D,
    req: &SwapRequest<'_>,
    state_path: &Path,
    state: &mut OrchestratorState,
) -> Result<(), String> {
    let orch = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        FreeBsdKmodOps,
        drain_ops,
        PathBuf::from(DEFAULT_STAGING_DIR),
    );

    match orch.swap(req) {
        Ok(HotSwapOutcome::DryRunVerified { module, meta, .. }) => {
            println!(
                "dry-run verified {module} (epoch={}, key_id={})",
                meta.patch_epoch, meta.key_id
            );
            Ok(())
        }
        Ok(HotSwapOutcome::Swapped { module, meta, .. }) => {
            state.record_hotswapped_kmod(HotswappedKmodStatus {
                name: module.clone(),
                epoch: meta.patch_epoch,
                key_id: meta.key_id.clone(),
                key_role: "boot".to_owned(),
            });
            state.save_root_only(state_path).map_err(|e| e.to_string())?;
            refresh_snapshot(state, Path::new(DEFAULT_STATUS_SNAPSHOT_PATH));
            println!(
                "hot-swapped {module} (epoch={}, key_id={})",
                meta.patch_epoch, meta.key_id
            );
            Ok(())
        }
        Err(HotSwapError::RollbackFailed {
            reason,
            rollback_err,
        }) => {
            state.mark_reboot_required(format!(
                "kmod {} swap and rollback failed: {reason}",
                req.module_name
            ));
            let _ = state.save_root_only(state_path);
            refresh_snapshot(state, Path::new(DEFAULT_STATUS_SNAPSHOT_PATH));
            Err(format!(
                "CRITICAL: swap failed ({reason}) and rollback failed ({rollback_err})"
            ))
        }
        Err(e) => Err(e.to_string()),
    }
}

fn cmd_swap_kmod(args: &[String]) -> Result<(), String> {
    if args.len() < 3 {
        return Err(
            "usage: atrium-liveupd swap-kmod <name> <new.ko> <new.sig> [--boot-key <pem>] [--root-toml <toml>] [--min-epoch N] [--timeout-ms N] [--gpu-hotswap-sock <path>] [--dry-run]".into(),
        );
    }
    let module_name = &args[0];
    let ko_path = Path::new(&args[1]);
    let sig_path = Path::new(&args[2]);

    let mut boot_key_pem: Option<PathBuf> = None;
    let mut root_toml: Option<PathBuf> = None;
    let mut min_epoch = 0u64;
    let mut timeout_ms: Option<u32> = None;
    let mut gpu_hotswap_sock: Option<PathBuf> = None;
    let mut dry_run = false;

    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-key" if i + 1 < args.len() => {
                boot_key_pem = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--root-toml" if i + 1 < args.len() => {
                root_toml = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--min-epoch" if i + 1 < args.len() => {
                min_epoch = args[i + 1]
                    .parse()
                    .map_err(|e| format!("invalid --min-epoch: {e}"))?;
                i += 1;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                let v: u32 = args[i + 1]
                    .parse()
                    .map_err(|e| format!("invalid --timeout-ms: {e}"))?;
                timeout_ms = Some(v);
                i += 1;
            }
            "--gpu-hotswap-sock" if i + 1 < args.len() => {
                gpu_hotswap_sock = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--dry-run" => dry_run = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let boot_keys = load_boot_keys(boot_key_pem.as_deref(), root_toml.as_deref())?;
    let state_path = Path::new(DEFAULT_STATE_PATH);
    let mut state = OrchestratorState::load_bounded(state_path).map_err(|e| e.to_string())?;
    if let Some(prev) = state
        .hotswapped_kmods
        .iter()
        .find(|k| k.name == *module_name)
    {
        min_epoch = min_epoch.max(prev.epoch);
    }

    let req = SwapRequest {
        module_name,
        candidate_ko_path: ko_path,
        candidate_sig_path: sig_path,
        min_epoch,
        boot_keys: &boot_keys,
        timeout_ms,
        dry_run,
    };

    if let Some(sock_path) = gpu_hotswap_sock {
        let drain_ops = GpuHotswapDrainOps::new(sock_path).map_err(|e| e.to_string())?;
        execute_kmod_swap(drain_ops, &req, state_path, &mut state)
    } else {
        execute_kmod_swap(FreeBsdDrainOps, &req, state_path, &mut state)
    }
}

fn cmd_reload_service(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err(
            "usage: atrium-liveupd reload-service <name> [--timeout-ms N] [--socket <path>]".into(),
        );
    }
    let name = &args[0];
    let mut timeout_ms = SERVICE_RELOAD_DEFAULT_TIMEOUT_MS;
    let mut socket_path = PathBuf::from(DEFAULT_SUPERVISOR_SOCKET_PATH);

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout-ms" if i + 1 < args.len() => {
                timeout_ms = args[i + 1]
                    .parse()
                    .map_err(|e| format!("invalid --timeout-ms: {e}"))?;
                i += 1;
            }
            "--socket" if i + 1 < args.len() => {
                socket_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let outcome = reload_service_via_socket(&socket_path, name, timeout_ms)
        .map_err(|e| e.to_string())?;
    let state_path = Path::new(DEFAULT_STATE_PATH);
    let mut state = OrchestratorState::load_bounded(state_path).map_err(|e| e.to_string())?;
    if !outcome.rolled_back {
        state.record_reloaded_service(&outcome.name);
        state.save_root_only(state_path).map_err(|e| e.to_string())?;
        refresh_snapshot(&state, Path::new(DEFAULT_STATUS_SNAPSHOT_PATH));
        println!("reloaded service {} (zero-drop)", outcome.name);
        Ok(())
    } else {
        Err(format!(
            "service {} reload rolled back to prior revision: {}",
            outcome.name,
            outcome.reason.unwrap_or_else(|| "new revision failed".into())
        ))
    }
}

fn cmd_apply_klp(args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err(
            "usage: atrium-liveupd apply-klp <patch.klp.ko> <patch.sig> [--boot-key <pem>] [--timeout-ms N]".into(),
        );
    }
    let elf_path = Path::new(&args[0]);
    let sig_path = Path::new(&args[1]);
    let mut boot_key_pem: Option<PathBuf> = None;
    let mut timeout_ms = KLP_TIMEOUT_DEFAULT_MS;
    let mut unattended = false;
    let mut security = false;

    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-key" if i + 1 < args.len() => {
                boot_key_pem = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--timeout-ms" if i + 1 < args.len() => {
                timeout_ms = args[i + 1]
                    .parse()
                    .map_err(|e| format!("invalid --timeout-ms: {e}"))?;
                i += 1;
            }
            "--unattended" => unattended = true,
            "--security" => security = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let state_path = Path::new(DEFAULT_STATE_PATH);
    let mut state = OrchestratorState::load_bounded(state_path).map_err(|e| e.to_string())?;
    if unattended {
        let kind = if security {
            UpdateKind::Security
        } else {
            UpdateKind::Standard
        };
        if let DeferralDecision::Defer {
            first_deferred_unix_s,
            remaining_secs,
            ..
        } = check_and_record_deferral(
            &mut state,
            state_path,
            &status_socket_path(),
            now_unix_secs(),
            kind,
            true,
        )
        .map_err(|e| e.to_string())?
        {
            println!(
                "deferred unattended apply-klp during Game Mode (first_deferred={}, cap_remaining_s={})",
                first_deferred_unix_s, remaining_secs
            );
            return Ok(());
        }
    }

    let keys = match boot_key_pem.as_deref() {
        Some(p) => Some(load_boot_keys(Some(p), None)?),
        None => None,
    };

    let coord = KlpCoordinator::new(DevKlpBackend);
    let outcome = coord
        .apply_files(elf_path, sig_path, keys.as_deref(), timeout_ms)
        .map_err(|e| e.to_string())?;

    state.record_active_patch(ActivePatchStatus {
        name: outcome.patch_name.clone(),
        target: outcome.target_name.clone(),
        epoch: outcome.patch_epoch,
        key_id: outcome.key_id.clone(),
        key_role: "boot".to_owned(),
    });
    state.save_root_only(state_path).map_err(|e| e.to_string())?;
    refresh_snapshot(&state, Path::new(DEFAULT_STATUS_SNAPSHOT_PATH));

    println!(
        "applied KLP patch {} (target={}, epoch={})",
        outcome.patch_name, outcome.target_name, outcome.patch_epoch
    );
    Ok(())
}

fn cmd_revert_klp(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Err("usage: atrium-liveupd revert-klp <name> [--timeout-ms N]".into());
    }
    let name = &args[0];
    let mut timeout_ms = KLP_TIMEOUT_DEFAULT_MS;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout-ms" if i + 1 < args.len() => {
                timeout_ms = args[i + 1]
                    .parse()
                    .map_err(|e| format!("invalid --timeout-ms: {e}"))?;
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let coord = KlpCoordinator::new(DevKlpBackend);
    let _ = coord.revert(name, timeout_ms).map_err(|e| e.to_string())?;

    let state_path = Path::new(DEFAULT_STATE_PATH);
    let mut state = OrchestratorState::load_bounded(state_path).map_err(|e| e.to_string())?;
    state.remove_active_patch(name);
    state.save_root_only(state_path).map_err(|e| e.to_string())?;
    refresh_snapshot(&state, Path::new(DEFAULT_STATUS_SNAPSHOT_PATH));

    println!("reverted KLP patch {name}");
    Ok(())
}

fn cmd_serve(args: &[String]) -> Result<(), String> {
    let mut socket_path = PathBuf::from(DEFAULT_STATUS_SOCKET_PATH);
    let mut snapshot_path = PathBuf::from(DEFAULT_STATUS_SNAPSHOT_PATH);
    let mut state_path = PathBuf::from(DEFAULT_STATE_PATH);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => {
                socket_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--snapshot" if i + 1 < args.len() => {
                snapshot_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--state" if i + 1 < args.len() => {
                state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let initial_state = OrchestratorState::load_bounded(&state_path).unwrap_or_default();
    refresh_snapshot(&initial_state, &snapshot_path);

    let state_path_ref = state_path.clone();
    let snapshot_path_ref = snapshot_path.clone();
    serve_status_socket(&socket_path, None, move || {
        let state = OrchestratorState::load_bounded(&state_path_ref).unwrap_or_default();
        let status = collect_live_update_status(&DevKlpBackend, &state);
        let _ = write_status_snapshot(&snapshot_path_ref, &status);
        status
    })
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn load_optional_root(root_toml: Option<&Path>) -> Result<Option<Root>, String> {
    let target = match root_toml {
        Some(p) => Some(p),
        None => {
            let def = Path::new(DEFAULT_ROOT_TOML_PATH);
            if def.exists() {
                Some(def)
            } else {
                None
            }
        }
    };
    let Some(p) = target else {
        return Ok(None);
    };
    let bytes =
        read_file_bounded(p, 1, MAX_KEY_FILE_BYTES, "root.toml").map_err(|e| e.to_string())?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| "root.toml is not valid UTF-8".to_owned())?;
    let root = Root::parse(text).map_err(|e| format!("invalid root.toml: {e}"))?;
    Ok(Some(root))
}

fn cmd_stage_ab(args: &[String]) -> Result<(), String> {
    let mut bundle_dir: Option<PathBuf> = None;
    let mut manifest_path: Option<PathBuf> = None;
    let mut sig_path: Option<PathBuf> = None;
    let mut boot_key_pem: Option<PathBuf> = None;
    let mut root_toml: Option<PathBuf> = None;
    let mut reason: Option<String> = None;
    let mut tpm_tier = TpmTier::T;
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut ab_state_path = PathBuf::from(DEFAULT_AB_STATE_PATH);
    let mut state_path = PathBuf::from(DEFAULT_STATE_PATH);
    let mut snapshot_path = PathBuf::from(DEFAULT_STATUS_SNAPSHOT_PATH);
    let mut bootfile: Option<String> = None;
    let mut rootfs_image: Option<PathBuf> = None;
    let mut rootfs_chunks_dir: Option<PathBuf> = None;
    let mut rootfs_cas_index: Option<PathBuf> = None;
    let mut rootfs_cas_store: Option<PathBuf> = None;
    let mut rootfs_seed: Option<PathBuf> = None;
    let mut slot_a_root: Option<String> = None;
    let mut slot_b_root: Option<String> = None;
    let mut fsck_bin: Option<PathBuf> = None;
    let mut json_out = false;
    let mut unattended = false;
    let mut security = false;
    let mut staged_fde_rootfs = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle-dir" if i + 1 < args.len() => {
                bundle_dir = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--manifest" if i + 1 < args.len() => {
                manifest_path = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--sig" if i + 1 < args.len() => {
                sig_path = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--boot-key" if i + 1 < args.len() => {
                boot_key_pem = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--root-toml" if i + 1 < args.len() => {
                root_toml = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--reason" if i + 1 < args.len() => {
                reason = Some(args[i + 1].clone());
                i += 1;
            }
            "--tpm-tier" if i + 1 < args.len() => {
                tpm_tier = TpmTier::parse(&args[i + 1]).map_err(|e| e.to_string())?;
                i += 1;
            }
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--ab-state" if i + 1 < args.len() => {
                ab_state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--state" if i + 1 < args.len() => {
                state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--snapshot" if i + 1 < args.len() => {
                snapshot_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--bootfile" if i + 1 < args.len() => {
                bootfile = Some(args[i + 1].clone());
                i += 1;
            }
            "--rootfs-image" if i + 1 < args.len() => {
                rootfs_image = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--rootfs-chunks-dir" if i + 1 < args.len() => {
                rootfs_chunks_dir = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--rootfs-cas-index" if i + 1 < args.len() => {
                rootfs_cas_index = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--rootfs-cas-store" if i + 1 < args.len() => {
                rootfs_cas_store = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--rootfs-seed" if i + 1 < args.len() => {
                rootfs_seed = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--json" => json_out = true,
            "--slot-a-root" if i + 1 < args.len() => {
                slot_a_root = Some(args[i + 1].clone());
                i += 1;
            }
            "--slot-b-root" if i + 1 < args.len() => {
                slot_b_root = Some(args[i + 1].clone());
                i += 1;
            }
            "--fsck-bin" if i + 1 < args.len() => {
                fsck_bin = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--fde-slot-rootfs" => staged_fde_rootfs = true,
            "--unattended" => unattended = true,
            "--security" => security = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let bundle_dir = bundle_dir.ok_or("stage-ab requires --bundle-dir <dir>")?;
    let manifest_path = manifest_path.ok_or("stage-ab requires --manifest <boot.manifest>")?;
    let sig_path = sig_path.ok_or("stage-ab requires --sig <boot.manifest.sig>")?;

    if unattended {
        let mut st = OrchestratorState::load_bounded(&state_path).map_err(|e| e.to_string())?;
        let kind = if security {
            UpdateKind::Security
        } else {
            UpdateKind::Standard
        };
        if let DeferralDecision::Defer {
            first_deferred_unix_s,
            remaining_secs,
            ..
        } = check_and_record_deferral(
            &mut st,
            &state_path,
            &status_socket_path(),
            now_unix_secs(),
            kind,
            true,
        )
        .map_err(|e| e.to_string())?
        {
            if json_out {
                println!(
                    "{{\"deferred\":true,\"first_deferred_unix_s\":{},\"remaining_secs\":{}}}",
                    first_deferred_unix_s, remaining_secs
                );
            } else {
                println!(
                    "deferred unattended stage-ab during Game Mode (first_deferred={}, cap_remaining_s={})",
                    first_deferred_unix_s, remaining_secs
                );
            }
            return Ok(());
        }
    }

    let boot_keys = load_boot_keys(boot_key_pem.as_deref(), root_toml.as_deref())?;
    let root = if boot_key_pem.is_some()
        || (root_toml.is_none() && Path::new(DEFAULT_BOOT_KEY_PEM_PATH).exists())
    {
        None
    } else {
        load_optional_root(root_toml.as_deref())?
    };

    let req = StageAbRequest {
        bundle_dir: &bundle_dir,
        manifest_path: &manifest_path,
        sig_path: &sig_path,
        boot_keys: &boot_keys,
        root: root.as_ref(),
        boot_dir: &boot_dir,
        ab_state_path: &ab_state_path,
        state_path: &state_path,
        snapshot_path: &snapshot_path,
        bootfile_override: bootfile.as_deref(),
        reason: reason.as_deref(),
        tpm_tier,
        max_bundle_bytes: MAX_BUNDLE_TOTAL_BYTES,
        rootfs_image: rootfs_image.as_deref(),
        rootfs_chunks_dir: rootfs_chunks_dir.as_deref(),
        rootfs_cas_index: rootfs_cas_index.as_deref(),
        rootfs_cas_store: rootfs_cas_store.as_deref(),
        rootfs_seed: rootfs_seed.as_deref(),
        slot_a_root: slot_a_root.as_deref(),
        slot_b_root: slot_b_root.as_deref(),
        fsck_bin: fsck_bin.as_deref(),
        mountfrom_override: None,
        allow_file_target: false,
        staged_fde_rootfs,
    };

    let out = stage_ab(&req, &DevKlpBackend).map_err(|e| e.to_string())?;
    if json_out {
        let obj = serde_json::json!({
            "staged_slot": out.staged_slot.as_str(),
            "release": out.release,
            "file_count": out.file_count,
            "total_bytes": out.total_bytes,
            "pcr9_digest": out.pcr9_digest,
            "reboot_mode": out.reboot_mode.description(),
            "delta_stats": out.delta_stats,
        });
        println!("{obj}");
    } else if let Some(ds) = &out.delta_stats {
        println!(
            "staged A/B slot {} (release={}, files={}, bytes={}, pcr9={}, mode={}, cas_reused={}/{}, cas_remote_wire={})",
            out.staged_slot,
            out.release,
            out.file_count,
            out.total_bytes,
            out.pcr9_digest,
            out.reboot_mode.description(),
            ds.reused_seed_bytes + ds.reused_cache_bytes,
            ds.target_bytes,
            ds.remote_wire_bytes
        );
    } else {
        println!(
            "staged A/B slot {} (release={}, files={}, bytes={}, pcr9={}, mode={})",
            out.staged_slot,
            out.release,
            out.file_count,
            out.total_bytes,
            out.pcr9_digest,
            out.reboot_mode.description()
        );
    }
    Ok(())
}

fn cmd_cas_pack(args: &[String]) -> Result<(), String> {
    let mut input: Option<PathBuf> = None;
    let mut index_out: Option<PathBuf> = None;
    let mut store_dir: Option<PathBuf> = None;
    let mut encoding = ChunkEncoding::Deflate;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index-out" if i + 1 < args.len() => {
                index_out = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--store-dir" if i + 1 < args.len() => {
                store_dir = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--encoding" if i + 1 < args.len() => {
                encoding = ChunkEncoding::parse(&args[i + 1])?;
                i += 1;
            }
            s if !s.starts_with('-') && input.is_none() => {
                input = Some(PathBuf::from(s));
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let input = input.ok_or("cas-pack requires <input>")?;
    let index_out = index_out.ok_or("cas-pack requires --index-out <path>")?;
    let store_dir = store_dir.ok_or("cas-pack requires --store-dir <dir>")?;
    let summary = pack_file_to_store(&input, &index_out, &store_dir, encoding, MAX_ROOTFS_IMAGE_BYTES)?;
    println!("{}", serde_json::to_string(&summary).map_err(|e| e.to_string())?);
    Ok(())
}

fn cmd_commit_ab(args: &[String]) -> Result<(), String> {
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut ab_state_path = PathBuf::from(DEFAULT_AB_STATE_PATH);
    let mut state_path = PathBuf::from(DEFAULT_STATE_PATH);
    let mut snapshot_path = PathBuf::from(DEFAULT_STATUS_SNAPSHOT_PATH);
    let mut bootfile: Option<String> = None;
    let mut health_cmd: Option<PathBuf> = None;
    let mut mountfrom: Option<String> = None;
    let mut opifex_bin: Option<PathBuf> = None;
    let mut skip_refresh_base = false;
    let mut skip_fde_hwm = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--ab-state" if i + 1 < args.len() => {
                ab_state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--state" if i + 1 < args.len() => {
                state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--snapshot" if i + 1 < args.len() => {
                snapshot_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--bootfile" if i + 1 < args.len() => {
                bootfile = Some(args[i + 1].clone());
                i += 1;
            }
            "--health-cmd" if i + 1 < args.len() => {
                health_cmd = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--mountfrom" if i + 1 < args.len() => {
                mountfrom = Some(args[i + 1].clone());
                i += 1;
            }
            "--opifex-bin" if i + 1 < args.len() => {
                opifex_bin = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--skip-refresh-base" => skip_refresh_base = true,
            "--skip-fde-hwm" => skip_fde_hwm = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let req = CommitAbRequest {
        boot_dir: &boot_dir,
        ab_state_path: &ab_state_path,
        state_path: &state_path,
        snapshot_path: &snapshot_path,
        bootfile_override: bootfile.as_deref(),
        health_cmd: health_cmd.as_deref(),
        mountfrom_override: mountfrom.as_deref(),
        opifex_bin: opifex_bin.as_deref(),
        skip_refresh_base,
    };
    let outcome = if skip_fde_hwm {
        commit_ab_with_fde_backend(&req, &DevKlpBackend, &SysctlHealthChecker, None)
    } else {
        commit_ab(&req, &DevKlpBackend, &SysctlHealthChecker)
    }
    .map_err(|e| e.to_string())?;
    match outcome {
        CommitAbOutcome::Committed {
            slot,
            release,
            base_refreshed,
        } => {
            println!(
                "committed A/B slot {} (release={}, base_refreshed={})",
                slot,
                release.as_deref().unwrap_or("unknown"),
                base_refreshed
            );
        }
        CommitAbOutcome::FallbackDetected {
            active_slot,
            skipped_pending_slot,
        } => {
            println!(
                "detected A/B fallback from pending slot {} (active={})",
                skipped_pending_slot,
                active_slot.map_or("none".to_owned(), |s| s.to_string())
            );
        }
        CommitAbOutcome::NoPending => {
            println!("no pending A/B trial slot");
        }
    }
    Ok(())
}

fn cmd_rollback_ab(args: &[String]) -> Result<(), String> {
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut ab_state_path = PathBuf::from(DEFAULT_AB_STATE_PATH);
    let mut state_path = PathBuf::from(DEFAULT_STATE_PATH);
    let mut snapshot_path = PathBuf::from(DEFAULT_STATUS_SNAPSHOT_PATH);
    let mut bootfile: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--ab-state" if i + 1 < args.len() => {
                ab_state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--state" if i + 1 < args.len() => {
                state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--snapshot" if i + 1 < args.len() => {
                snapshot_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--bootfile" if i + 1 < args.len() => {
                bootfile = Some(args[i + 1].clone());
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let req = RollbackAbRequest {
        boot_dir: &boot_dir,
        ab_state_path: &ab_state_path,
        state_path: &state_path,
        snapshot_path: &snapshot_path,
        bootfile_override: bootfile.as_deref(),
    };
    let out = rollback_ab(&req, &DevKlpBackend).map_err(|e| e.to_string())?;
    if out.cancelled_pending_only {
        println!(
            "cancelled pending trial slot {}; active slot {} remains selected",
            out.previous_slot.map_or("none".to_owned(), |s| s.to_string()),
            out.target_slot
        );
    } else {
        println!(
            "rolled back A/B slot to {} (from {}; reboot_required={})",
            out.target_slot,
            out.previous_slot.map_or("none".to_owned(), |s| s.to_string()),
            out.reboot_required
        );
    }
    Ok(())
}

fn cmd_reboot_ab(args: &[String]) -> Result<(), String> {
    let mut tier_aware = true;
    let mut dry_run = false;
    let mut prefer_kexec = false;
    let mut stage_only = false;
    let mut json = false;
    let mut tpm_dev = PathBuf::from(DEFAULT_TPM_DEV_PATH);
    let mut tpm_tier: Option<TpmTier> = None;
    let mut phys_segs_file: Option<PathBuf> = None;
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut ab_state_path = PathBuf::from(DEFAULT_AB_STATE_PATH);
    let mut state_path = PathBuf::from(DEFAULT_STATE_PATH);
    let mut snapshot_path = PathBuf::from(DEFAULT_STATUS_SNAPSHOT_PATH);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tier-aware" => tier_aware = true,
            "--dry-run" => dry_run = true,
            "--kexec" => prefer_kexec = true,
            "--stage-only" => stage_only = true,
            "--json" => json = true,
            "--tpm-dev" if i + 1 < args.len() => {
                tpm_dev = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--tpm-tier" if i + 1 < args.len() => {
                tpm_tier = Some(TpmTier::parse(&args[i + 1]).map_err(|e| e.to_string())?);
                i += 1;
            }
            "--phys-segs-file" if i + 1 < args.len() => {
                phys_segs_file = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--ab-state" if i + 1 < args.len() => {
                ab_state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--state" if i + 1 < args.len() => {
                state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--snapshot" if i + 1 < args.len() => {
                snapshot_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let phys_segs_override = match phys_segs_file.as_deref() {
        Some(p) => {
            let bytes = read_file_bounded(p, 1, MAX_PHYS_SEGS_SYSCTL_BYTES, "vm.phys_segs file")
                .map_err(|e| e.to_string())?;
            let text = String::from_utf8(bytes)
                .map_err(|_| "vm.phys_segs file is not valid UTF-8".to_owned())?;
            Some(text)
        }
        None => None,
    };

    let req = RebootAbRequest {
        boot_dir: &boot_dir,
        ab_state_path: &ab_state_path,
        state_path: &state_path,
        snapshot_path: &snapshot_path,
        tpm_dev_path: &tpm_dev,
        tier_aware,
        prefer_kexec,
        dry_run,
    };
    let out = match reboot_ab_with_kexec_options(
        &req,
        &DevKlpBackend,
        tpm_tier,
        phys_segs_override.as_deref(),
        stage_only,
    ) {
        Ok(out) => out,
        Err(AbBootError::RefusedTpmRequiresColdReboot(msg)) => {
            if json {
                let refusal = serde_json::json!({
                    "action": "refused_tpm_requires_cold_reboot",
                    "tpm_present": true,
                    "reboot_mode": "cold_reboot",
                    "staged": false,
                    "error": msg,
                });
                println!("{refusal}");
            }
            return Err(msg);
        }
        Err(e) => return Err(e.to_string()),
    };
    if json {
        let encoded = serde_json::to_string(&out).map_err(|e| e.to_string())?;
        println!("{encoded}");
    } else {
        println!(
            "reboot_mode={} tpm_present={} kernel_staged={} staged={} dry_run={} executed={}",
            out.reboot_mode,
            out.tpm_present,
            out.kernel_staged,
            out.staged,
            out.dry_run,
            out.executed
        );
    }
    Ok(())
}

fn cmd_ab_status(args: &[String]) -> Result<(), String> {
    let mut json = false;
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut ab_state_path = PathBuf::from(DEFAULT_AB_STATE_PATH);
    let mut bootfile: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json = true,
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--ab-state" if i + 1 < args.len() => {
                ab_state_path = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--bootfile" if i + 1 < args.len() => {
                bootfile = Some(args[i + 1].clone());
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let report = collect_ab_status(&boot_dir, &ab_state_path, bootfile.as_deref())
        .map_err(|e| e.to_string())?;
    if json {
        let encoded = serde_json::to_string(&report).map_err(|e| e.to_string())?;
        println!("{encoded}");
    } else {
        println!("booted_kernel: {}", report.booted_kernel);
        println!(
            "booted_slot: {}",
            report.booted_slot.map_or("none".to_owned(), |s| s.to_string())
        );
        println!(
            "active_slot: {}",
            report.active_slot.map_or("none".to_owned(), |s| s.to_string())
        );
        println!(
            "pending_slot: {}",
            report.pending_slot.map_or("none".to_owned(), |s| s.to_string())
        );
        println!(
            "last_failed_slot: {}",
            report.last_failed_slot.map_or("none".to_owned(), |s| s.to_string())
        );
        println!("reboot_mode: {}", report.reboot_mode.description());
        println!("nextboot_present: {}", report.nextboot_present);
        println!("loader_ab_conf_present: {}", report.loader_ab_conf_present);
        println!("slot_a_present: {}", report.slot_a_present);
        println!("slot_b_present: {}", report.slot_b_present);
    }
    Ok(())
}

fn decode_hex_16(s: &str) -> Result<[u8; 16], String> {
    let bytes = hex::decode(s).map_err(|e| format!("invalid hex '{s}': {e}"))?;
    if bytes.len() != 16 {
        return Err(format!("expected 32 hex chars (16 bytes), got {}", bytes.len() * 2));
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn parse_fde_role(s: &str) -> Result<u8, String> {
    match s {
        "root" => Ok(TESSERA_FDE_ROLE_ROOT),
        "root-a" => Ok(TESSERA_FDE_ROLE_ROOT_A),
        "root-b" => Ok(TESSERA_FDE_ROLE_ROOT_B),
        "data" => Ok(TESSERA_FDE_ROLE_DATA),
        other => Err(format!("unknown FDE role '{other}'")),
    }
}

fn cmd_format_fde_slot(args: &[String]) -> Result<(), String> {
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut role: Option<u8> = None;
    let mut dev: Option<PathBuf> = None;
    let mut label: Option<String> = None;
    let mut uuid: Option<[u8; 16]> = None;
    let mut key_id: Option<[u8; 16]> = None;
    let mut total_sectors: u64 = 0;
    let mut journal_sectors: u64 = 256;
    let mut hash_alg: u32 = 1; // blake3 default
    let mut format_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--role" if i + 1 < args.len() => {
                role = Some(parse_fde_role(&args[i + 1])?);
                i += 1;
            }
            "--dev" if i + 1 < args.len() => {
                dev = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--label" if i + 1 < args.len() => {
                label = Some(args[i + 1].clone());
                i += 1;
            }
            "--uuid-hex" if i + 1 < args.len() => {
                uuid = Some(decode_hex_16(&args[i + 1])?);
                i += 1;
            }
            "--key-id-hex" if i + 1 < args.len() => {
                key_id = Some(decode_hex_16(&args[i + 1])?);
                i += 1;
            }
            "--total-sectors" if i + 1 < args.len() => {
                total_sectors = args[i + 1]
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --total-sectors: {e}"))?;
                i += 1;
            }
            "--journal-sectors" if i + 1 < args.len() => {
                journal_sectors = args[i + 1]
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --journal-sectors: {e}"))?;
                i += 1;
            }
            "--hash-alg" if i + 1 < args.len() => {
                hash_alg = match args[i + 1].as_str() {
                    "sha256" => 0,
                    "blake3" => 1,
                    other => return Err(format!("unknown --hash-alg '{other}'")),
                };
                i += 1;
            }
            "--format-only" => format_only = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let role = role.ok_or("--role is required")?;
    let dev = dev.ok_or("--dev is required")?;
    let uuid = uuid.ok_or("--uuid-hex is required")?;
    let key_id = key_id.ok_or("--key-id-hex is required")?;

    if format_only {
        format_slot_device_only(role, &dev, uuid, key_id, total_sectors, journal_sectors, 0, hash_alg)
            .map_err(|e| format!("format-fde-slot failed: {e}"))?;
        println!("formatted FDE slot device role={role}");
        return Ok(());
    }

    let label = label.ok_or("--label is required")?;
    let _boot_guard = atrium_fde::BootRwGuard::acquire_default(&boot_dir)
        .map_err(|e| format!("acquire /boot rw guard failed: {e}"))?;
    let nv = format_inactive_sealed_slot(
        &boot_dir,
        role,
        &dev,
        &label,
        uuid,
        key_id,
        total_sectors,
        journal_sectors,
        0,
        hash_alg,
        &RealFdeUpdateBackend,
    )
    .map_err(|e| format!("format-fde-slot failed: {e}"))?;
    println!("formatted FDE slot role={role} label={label} nv_counter={nv}");
    Ok(())
}

fn cmd_update_fde_slot_hdr(args: &[String]) -> Result<(), String> {
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut role: Option<u8> = None;
    let mut label: Option<String> = None;
    let mut uuid: Option<[u8; 16]> = None;
    let mut key_id: Option<[u8; 16]> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--role" if i + 1 < args.len() => {
                role = Some(parse_fde_role(&args[i + 1])?);
                i += 1;
            }
            "--label" if i + 1 < args.len() => {
                label = Some(args[i + 1].clone());
                i += 1;
            }
            "--uuid-hex" if i + 1 < args.len() => {
                uuid = Some(decode_hex_16(&args[i + 1])?);
                i += 1;
            }
            "--key-id-hex" if i + 1 < args.len() => {
                key_id = Some(decode_hex_16(&args[i + 1])?);
                i += 1;
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let role = role.ok_or("--role is required")?;
    let label = label.ok_or("--label is required")?;
    let uuid = uuid.ok_or("--uuid-hex is required")?;
    let key_id = key_id.ok_or("--key-id-hex is required")?;

    let _boot_guard = atrium_fde::BootRwGuard::acquire_default(&boot_dir)
        .map_err(|e| format!("acquire /boot rw guard failed: {e}"))?;
    let nv = update_fde_slot_hdr(&boot_dir, role, &label, uuid, key_id, &RealFdeUpdateBackend)
        .map_err(|e| format!("update-fde-slot-hdr failed: {e}"))?;
    println!("updated FDE header slot role={role} label={label} nv_counter={nv}");
    Ok(())
}

fn cmd_commit_fde_hwm(args: &[String]) -> Result<(), String> {
    let mut boot_dir = PathBuf::from(DEFAULT_BOOT_DIR);
    let mut bump_nv = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--boot-dir" if i + 1 < args.len() => {
                boot_dir = PathBuf::from(&args[i + 1]);
                i += 1;
            }
            "--bump-nv" => bump_nv = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let _boot_guard = atrium_fde::BootRwGuard::acquire_default(&boot_dir)
        .map_err(|e| format!("acquire /boot rw guard failed: {e}"))?;
    let nv = refresh_fde_boot_metadata(&boot_dir, bump_nv, &RealFdeUpdateBackend)
        .map_err(|e| format!("commit-fde-hwm failed: {e}"))?;
    println!("committed FDE HWM nv_counter={nv}");
    Ok(())
}
