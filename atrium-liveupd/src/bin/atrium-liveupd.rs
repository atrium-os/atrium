//! CLI and read-only status daemon (`atrium-liveupd`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use atrium_ksig::BootKey;
use atrium_liveupd::collect_live_update_status;
use atrium_liveupd::klp_driver::{DevKlpBackend, KlpCoordinator, KLP_TIMEOUT_DEFAULT_MS};
use atrium_liveupd::kmod_hotswap::{
    FreeBsdDrainOps, FreeBsdKmodOps, HotSwapError, HotSwapOutcome, KmodHotSwapOrchestrator,
    KmodPolicyRegistry, SwapRequest, DEFAULT_STAGING_DIR,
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

const DEFAULT_BOOT_KEY_PEM_PATH: &str = "/etc/atrium/boot-keys.pem";
const DEFAULT_ROOT_TOML_PATH: &str = "/etc/atrium/opifex/root.toml";

fn print_usage() {
    eprintln!(
        "Usage:\n  \
         atrium-liveupd status [--json]\n  \
         atrium-liveupd swap-kmod <name> <new.ko> <new.sig> [--boot-key <pem>] [--root-toml <toml>] [--min-epoch N] [--timeout-ms N] [--dry-run]\n  \
         atrium-liveupd reload-service <name> [--timeout-ms N] [--socket <path>]\n  \
         atrium-liveupd apply-klp <patch.klp.ko> <patch.sig> [--boot-key <pem>] [--timeout-ms N]\n  \
         atrium-liveupd revert-klp <name> [--timeout-ms N]\n  \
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
    }
    Ok(())
}

fn cmd_swap_kmod(args: &[String]) -> Result<(), String> {
    if args.len() < 3 {
        return Err(
            "usage: atrium-liveupd swap-kmod <name> <new.ko> <new.sig> [--boot-key <pem>] [--root-toml <toml>] [--min-epoch N] [--timeout-ms N] [--dry-run]".into(),
        );
    }
    let module_name = &args[0];
    let ko_path = Path::new(&args[1]);
    let sig_path = Path::new(&args[2]);

    let mut boot_key_pem: Option<PathBuf> = None;
    let mut root_toml: Option<PathBuf> = None;
    let mut min_epoch = 0u64;
    let mut timeout_ms: Option<u32> = None;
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

    let orch = KmodHotSwapOrchestrator::new(
        KmodPolicyRegistry::with_defaults(),
        FreeBsdKmodOps,
        FreeBsdDrainOps,
        PathBuf::from(DEFAULT_STAGING_DIR),
    );

    let req = SwapRequest {
        module_name,
        candidate_ko_path: ko_path,
        candidate_sig_path: sig_path,
        min_epoch,
        boot_keys: &boot_keys,
        timeout_ms,
        dry_run,
    };

    match orch.swap(&req) {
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
            refresh_snapshot(&state, Path::new(DEFAULT_STATUS_SNAPSHOT_PATH));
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
                "kmod {module_name} swap and rollback failed: {reason}"
            ));
            let _ = state.save_root_only(state_path);
            refresh_snapshot(&state, Path::new(DEFAULT_STATUS_SNAPSHOT_PATH));
            Err(format!(
                "CRITICAL: swap failed ({reason}) and rollback failed ({rollback_err})"
            ))
        }
        Err(e) => Err(e.to_string()),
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
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let keys = match boot_key_pem.as_deref() {
        Some(p) => Some(load_boot_keys(Some(p), None)?),
        None => None,
    };

    let coord = KlpCoordinator::new(DevKlpBackend);
    let outcome = coord
        .apply_files(elf_path, sig_path, keys.as_deref(), timeout_ms)
        .map_err(|e| e.to_string())?;

    let state_path = Path::new(DEFAULT_STATE_PATH);
    let mut state = OrchestratorState::load_bounded(state_path).map_err(|e| e.to_string())?;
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
